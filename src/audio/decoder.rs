use std::io::Cursor;
use std::time::Duration;
use anyhow::{bail, format_err, Result};
use rodio::source::{self, SeekError, Source};
use symphonia::core::audio::{SampleBuffer, SignalSpec};
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, SeekedTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{self, Time};
use symphonia::default::get_probe;
use tracing::{debug, warn};

const MAX_DECODE_RETRIES: usize = 10;

/// Нативный декодер на базе Symphonia, работающий напрямую с Cursor<bytes::Bytes>.
/// В отличие от rodio::Decoder, он корректно сообщает byte_len в MediaSource,
/// что предотвращает ошибку SeekError(Unseekable) и последующий panic!("Seek errors should not occur...")
/// на контейнерах MP4/M4A/AAC и файлах с переменным битрейтом.
pub struct DirectSymphoniaDecoder {
    decoder: Box<dyn Decoder>,
    current_frame_offset: usize,
    format: Box<dyn FormatReader>,
    total_duration: Option<Duration>,
    buffer: SampleBuffer<i16>,
    spec: SignalSpec,
}

unsafe impl Send for DirectSymphoniaDecoder {}

impl DirectSymphoniaDecoder {
    pub fn new(cursor: Cursor<bytes::Bytes>, extension_hint: Option<&str>) -> Result<Self> {
        let mut hint = Hint::new();
        if let Some(ext) = extension_hint {
            hint.with_extension(ext);
        }
        let mss = MediaSourceStream::new(Box::new(cursor) as Box<dyn MediaSource>, Default::default());
        let format_opts = FormatOptions {
            enable_gapless: true,
            ..Default::default()
        };
        let metadata_opts: MetadataOptions = Default::default();
        let mut probed = get_probe()
            .format(&hint, mss, &format_opts, &metadata_opts)
            .map_err(|e| format_err!("Ошибка зондирования контейнера Symphonia: {:?}", e))?;

        let stream = probed
            .format
            .default_track()
            .ok_or_else(|| format_err!("Контейнер не содержит дефолтного аудиотрека"))?;

        let track_id = probed
            .format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| format_err!("Не найден трек с поддерживаемым кодеком"))?
            .id;

        let track = probed
            .format
            .tracks()
            .iter()
            .find(|t| t.id == track_id)
            .unwrap();

        let mut decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .map_err(|e| format_err!("Ошибка создания кодека Symphonia: {:?}", e))?;

        let total_duration = stream
            .codec_params
            .time_base
            .zip(stream.codec_params.n_frames)
            .map(|(base, frames)| base.calc_time(frames))
            .map(|Time { seconds, frac }| Duration::new(seconds, (1f64 / frac) as u32));

        let mut decode_errors: usize = 0;
        let decoded = loop {
            let current_frame = match probed.format.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(e)) => {
                    bail!("IoError при чтении первого пакета аудио: {:?}", e);
                }
                Err(e) => bail!("Ошибка чтения первого пакета аудио: {:?}", e),
            };

            if current_frame.track_id() != track_id {
                continue;
            }

            match decoder.decode(&current_frame) {
                Ok(decoded) => break decoded,
                Err(e) => match e {
                    Error::DecodeError(_) => {
                        decode_errors += 1;
                        if decode_errors > MAX_DECODE_RETRIES {
                            bail!("Превышено число попыток декодирования пакета: {:?}", e);
                        }
                    }
                    _ => bail!("Неустранимая ошибка декодирования первого пакета: {:?}", e),
                },
            }
        };

        let spec = decoded.spec().to_owned();
        let duration = units::Duration::from(decoded.capacity() as u64);
        let mut buffer = SampleBuffer::<i16>::new(duration, spec);
        buffer.copy_interleaved_ref(decoded);

        Ok(Self {
            decoder,
            current_frame_offset: 0,
            format: probed.format,
            total_duration,
            buffer,
            spec,
        })
    }

    fn refine_position(&mut self, seek_res: SeekedTo) -> Result<(), source::SeekError> {
        let mut samples_to_pass = seek_res.required_ts.saturating_sub(seek_res.actual_ts);
        let packet = loop {
            let candidate = self.format.next_packet().map_err(|_| SeekError::NotSupported {
                underlying_source: "refine_position next_packet",
            })?;
            if candidate.dur() > samples_to_pass {
                break candidate;
            } else {
                samples_to_pass -= candidate.dur();
            }
        };

        let mut decoded = self.decoder.decode(&packet);
        for _ in 0..MAX_DECODE_RETRIES {
            if decoded.is_err() {
                let packet = self.format.next_packet().map_err(|_| SeekError::NotSupported {
                    underlying_source: "refine_position retry",
                })?;
                decoded = self.decoder.decode(&packet);
            }
        }

        let decoded = decoded.map_err(|_| SeekError::NotSupported {
            underlying_source: "refine_position decode",
        })?;
        decoded.spec().clone_into(&mut self.spec);
        let duration = units::Duration::from(decoded.capacity() as u64);
        let mut buffer = SampleBuffer::<i16>::new(duration, self.spec);
        buffer.copy_interleaved_ref(decoded);
        self.buffer = buffer;
        self.current_frame_offset = samples_to_pass as usize * self.channels().max(1) as usize;
        Ok(())
    }
}

impl Source for DirectSymphoniaDecoder {
    #[inline]
    fn current_frame_len(&self) -> Option<usize> {
        Some(self.buffer.samples().len())
    }

    #[inline]
    fn channels(&self) -> u16 {
        self.spec.channels.count() as u16
    }

    #[inline]
    fn sample_rate(&self) -> u32 {
        self.spec.rate
    }

    #[inline]
    fn total_duration(&self) -> Option<Duration> {
        self.total_duration
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), source::SeekError> {
        let time = pos.as_secs_f64().into();
        let to_skip = self.current_frame_offset % self.channels().max(1) as usize;

        let seek_res = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: None,
                },
            )
            .map_err(|_| SeekError::NotSupported {
                underlying_source: "symphonia format seek",
            })?;

        self.refine_position(seek_res)?;
        self.current_frame_offset += to_skip;
        Ok(())
    }
}

impl Iterator for DirectSymphoniaDecoder {
    type Item = i16;

    #[inline]
    fn next(&mut self) -> Option<i16> {
        if self.current_frame_offset >= self.buffer.len() {
            let packet = self.format.next_packet().ok()?;
            let mut decoded = self.decoder.decode(&packet);
            for _ in 0..MAX_DECODE_RETRIES {
                if decoded.is_err() {
                    let packet = self.format.next_packet().ok()?;
                    decoded = self.decoder.decode(&packet);
                }
            }
            let decoded = decoded.ok()?;
            decoded.spec().clone_into(&mut self.spec);
            let duration = units::Duration::from(decoded.capacity() as u64);
            let mut buffer = SampleBuffer::<i16>::new(duration, self.spec);
            buffer.copy_interleaved_ref(decoded);
            self.buffer = buffer;
            self.current_frame_offset = 0;
        }

        let sample = *self.buffer.samples().get(self.current_frame_offset)?;
        self.current_frame_offset += 1;
        Some(sample)
    }
}

/// Отказоустойчивый аудиодекодер с многоуровневой защитой от сбоев:
/// 1. Сначала декодирует через собственный DirectSymphoniaDecoder (быстро, с точным byte_len).
/// 2. При сбое Symphonia переключается на rodio::Decoder, изолированный через catch_unwind
///    для предотвращения аварийного завершения приложения при панике внутри rodio.
pub enum AudioStreamDecoder {
    Symphonia(DirectSymphoniaDecoder),
    Rodio(rodio::Decoder<Cursor<bytes::Bytes>>),
}

unsafe impl Send for AudioStreamDecoder {}

impl AudioStreamDecoder {
    pub fn new(audio_bytes: bytes::Bytes, hint: Option<&str>) -> Result<Self> {
        let cursor = Cursor::new(audio_bytes.clone());
        match DirectSymphoniaDecoder::new(cursor, hint) {
            Ok(decoder) => {
                debug!("Аудиопоток успешно декодирован через DirectSymphoniaDecoder");
                Ok(AudioStreamDecoder::Symphonia(decoder))
            }
            Err(symphonia_err) => {
                warn!(
                    "DirectSymphoniaDecoder не смог распознать поток ({:#}), попытка через rodio::Decoder...",
                    symphonia_err
                );
                let catch_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    rodio::Decoder::new(Cursor::new(audio_bytes))
                }));
                match catch_res {
                    Ok(Ok(rodio_dec)) => {
                        debug!("Аудиопоток успешно декодирован через rodio::Decoder");
                        Ok(AudioStreamDecoder::Rodio(rodio_dec))
                    }
                    Ok(Err(rodio_err)) => {
                        bail!(
                            "Не удалось декодировать аудиопоток ни одним декодером: Symphonia: {:#}, Rodio: {:#}",
                            symphonia_err,
                            rodio_err
                        )
                    }
                    Err(_) => {
                        bail!(
                            "Критический сбой rodio::Decoder (panic) при попытке декодирования. Symphonia: {:#}",
                            symphonia_err
                        )
                    }
                }
            }
        }
    }
}

impl Iterator for AudioStreamDecoder {
    type Item = i16;

    #[inline]
    fn next(&mut self) -> Option<i16> {
        match self {
            AudioStreamDecoder::Symphonia(d) => d.next(),
            AudioStreamDecoder::Rodio(d) => d.next(),
        }
    }
}

impl Source for AudioStreamDecoder {
    #[inline]
    fn current_frame_len(&self) -> Option<usize> {
        match self {
            AudioStreamDecoder::Symphonia(d) => d.current_frame_len(),
            AudioStreamDecoder::Rodio(d) => d.current_frame_len(),
        }
    }

    #[inline]
    fn channels(&self) -> u16 {
        match self {
            AudioStreamDecoder::Symphonia(d) => d.channels(),
            AudioStreamDecoder::Rodio(d) => d.channels(),
        }
    }

    #[inline]
    fn sample_rate(&self) -> u32 {
        match self {
            AudioStreamDecoder::Symphonia(d) => d.sample_rate(),
            AudioStreamDecoder::Rodio(d) => d.sample_rate(),
        }
    }

    #[inline]
    fn total_duration(&self) -> Option<Duration> {
        match self {
            AudioStreamDecoder::Symphonia(d) => d.total_duration(),
            AudioStreamDecoder::Rodio(d) => d.total_duration(),
        }
    }

    #[inline]
    fn try_seek(&mut self, pos: Duration) -> Result<(), source::SeekError> {
        match self {
            AudioStreamDecoder::Symphonia(d) => d.try_seek(pos),
            AudioStreamDecoder::Rodio(d) => d.try_seek(pos),
        }
    }
}
