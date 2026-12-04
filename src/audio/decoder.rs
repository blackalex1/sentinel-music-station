use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use anyhow::{bail, format_err, Result};
use rodio::source::{self, SeekError, Source};
use symphonia::core::audio::{SampleBuffer, SignalSpec};
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, SeekedTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{self, Time, TimeBase};
use symphonia::default::get_probe;
use tracing::{debug, warn};

const MAX_DECODE_RETRIES: usize = 10;
const STREAM_MAX_BYTES: usize = 192 * 1024 * 1024;
const STREAM_WAIT_TIMEOUT: Duration = Duration::from_secs(20);

/// Безопасно преобразует Symphonia `Time` (секунды + дробная часть) в `std::time::Duration`.
pub fn time_to_duration(time: Time) -> Duration {
    let frac = if time.frac.is_finite() {
        time.frac.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let nanos = (frac * 1_000_000_000.0).round() as u64;
    if nanos >= 1_000_000_000 {
        Duration::new(
            time.seconds.saturating_add(1),
            (nanos - 1_000_000_000) as u32,
        )
    } else {
        Duration::new(time.seconds, nanos as u32)
    }
}

struct ProgressiveState {
    data: Vec<u8>,
    total_len: Option<u64>,
    eof: bool,
    error: Option<String>,
}

struct ProgressiveShared {
    state: Mutex<ProgressiveState>,
    cv: Condvar,
    cancelled: Arc<AtomicBool>,
}

/// Записывающая сторона прогрессивного потокового буфера аудио.
pub struct StreamingAudioWriter {
    shared: Arc<ProgressiveShared>,
}

impl StreamingAudioWriter {
    pub fn push_chunk(&self, chunk: &[u8]) -> Result<()> {
        if self.shared.cancelled.load(Ordering::Relaxed) {
            bail!("Загрузка аудиопотока отменена");
        }
        let mut guard = self
            .shared
            .state
            .lock()
            .map_err(|_| format_err!("Ошибка блокировки потокового буфера"))?;
        if guard.data.len().saturating_add(chunk.len()) > STREAM_MAX_BYTES {
            let msg = format!(
                "Превышен лимит памяти аудиобуфера ({} МБ)",
                STREAM_MAX_BYTES / (1024 * 1024)
            );
            guard.error = Some(msg.clone());
            self.shared.cv.notify_all();
            bail!(msg);
        }
        guard.data.extend_from_slice(chunk);
        self.shared.cv.notify_all();
        Ok(())
    }

    pub fn finish(&self) {
        if let Ok(mut guard) = self.shared.state.lock() {
            if guard.total_len.is_none() {
                guard.total_len = Some(guard.data.len() as u64);
            }
            guard.eof = true;
            self.shared.cv.notify_all();
        }
    }

    pub fn fail(&self, message: impl Into<String>) {
        if let Ok(mut guard) = self.shared.state.lock() {
            guard.error = Some(message.into());
            guard.eof = true;
            self.shared.cv.notify_all();
        }
    }
}

/// Читающая сторона прогрессивного потокового буфера (поддерживает Read + Seek + MediaSource).
pub struct StreamingAudioSource {
    shared: Arc<ProgressiveShared>,
    pos: u64,
}

impl StreamingAudioSource {
    pub fn pair(total_len: Option<u64>, cancelled: Arc<AtomicBool>) -> (StreamingAudioWriter, Self) {
        let initial_cap = total_len
            .map(|len| (len as usize).min(STREAM_MAX_BYTES))
            .unwrap_or(256 * 1024);
        let shared = Arc::new(ProgressiveShared {
            state: Mutex::new(ProgressiveState {
                data: Vec::with_capacity(initial_cap),
                total_len,
                eof: false,
                error: None,
            }),
            cv: Condvar::new(),
            cancelled,
        });
        (
            StreamingAudioWriter {
                shared: Arc::clone(&shared),
            },
            Self { shared, pos: 0 },
        )
    }

    pub fn duplicate_at_start(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            pos: 0,
        }
    }

    fn wait_until_available_or_end(&self, needed_end: usize) -> io::Result<()> {
        let mut guard = self
            .shared
            .state
            .lock()
            .map_err(|_| io::Error::other("buffer mutex poisoned"))?;
        let deadline = Instant::now() + STREAM_WAIT_TIMEOUT;
        while guard.data.len() < needed_end && !guard.eof {
            if self.shared.cancelled.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "download cancelled"));
            }
            if let Some(ref err) = guard.error {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.clone()));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for audio stream chunk",
                ));
            }
            let (next_guard, wait_res) = self
                .shared
                .cv
                .wait_timeout(guard, remaining.min(Duration::from_millis(200)))
                .map_err(|_| io::Error::other("buffer condvar poisoned"))?;
            guard = next_guard;
            if wait_res.timed_out() && Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for audio stream chunk",
                ));
            }
        }
        if let Some(ref err) = guard.error {
            if guard.data.len() < needed_end {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.clone()));
            }
        }
        Ok(())
    }
}

impl Read for StreamingAudioSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let pos_usize = usize::try_from(self.pos)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        self.wait_until_available_or_end(pos_usize.saturating_add(1))?;

        let guard = self
            .shared
            .state
            .lock()
            .map_err(|_| io::Error::other("buffer mutex poisoned"))?;
        if let Some(ref err) = guard.error {
            if pos_usize >= guard.data.len() {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.clone()));
            }
        }
        if pos_usize >= guard.data.len() {
            return Ok(0);
        }
        let available = &guard.data[pos_usize..];
        let to_copy = available.len().min(buf.len());
        buf[..to_copy].copy_from_slice(&available[..to_copy]);
        self.pos = self.pos.saturating_add(to_copy as u64);
        Ok(to_copy)
    }
}

impl Seek for StreamingAudioSource {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let base_len: i128 = match style {
            SeekFrom::Start(_) | SeekFrom::Current(_) => 0,
            SeekFrom::End(_) => {
                let mut guard = self
                    .shared
                    .state
                    .lock()
                    .map_err(|_| io::Error::other("buffer mutex poisoned"))?;
                let deadline = Instant::now() + STREAM_WAIT_TIMEOUT;
                while guard.total_len.is_none() && !guard.eof {
                    if self.shared.cancelled.load(Ordering::Relaxed) {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "download cancelled"));
                    }
                    if let Some(ref err) = guard.error {
                        return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.clone()));
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out waiting for stream end offset",
                        ));
                    }
                    let (next_guard, _) = self
                        .shared
                        .cv
                        .wait_timeout(guard, remaining.min(Duration::from_millis(200)))
                        .map_err(|_| io::Error::other("buffer condvar poisoned"))?;
                    guard = next_guard;
                }
                let end = guard.total_len.unwrap_or(guard.data.len() as u64);
                end as i128
            }
        };

        let target: i128 = match style {
            SeekFrom::Start(offset) => offset as i128,
            SeekFrom::Current(delta) => (self.pos as i128).saturating_add(delta as i128),
            SeekFrom::End(delta) => base_len.saturating_add(delta as i128),
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to negative position",
            ));
        }
        self.pos = target as u64;
        Ok(self.pos)
    }
}

impl MediaSource for StreamingAudioSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.shared.state.lock().ok().and_then(|g| {
            g.total_len
                .or_else(|| if g.eof { Some(g.data.len() as u64) } else { None })
        })
    }
}

/// Унифицированный источник входных байтов для декодеров.
pub enum AudioInput {
    #[allow(dead_code)]
    Bytes(Cursor<bytes::Bytes>),
    Stream(StreamingAudioSource),
}

impl AudioInput {
    pub fn duplicate_at_start(&self) -> Self {
        match self {
            AudioInput::Bytes(c) => AudioInput::Bytes(Cursor::new(c.get_ref().clone())),
            AudioInput::Stream(s) => AudioInput::Stream(s.duplicate_at_start()),
        }
    }
}

impl Read for AudioInput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            AudioInput::Bytes(c) => c.read(buf),
            AudioInput::Stream(s) => s.read(buf),
        }
    }
}

impl Seek for AudioInput {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            AudioInput::Bytes(c) => c.seek(pos),
            AudioInput::Stream(s) => s.seek(pos),
        }
    }
}

impl MediaSource for AudioInput {
    fn is_seekable(&self) -> bool {
        match self {
            AudioInput::Bytes(c) => MediaSource::is_seekable(c),
            AudioInput::Stream(s) => s.is_seekable(),
        }
    }

    fn byte_len(&self) -> Option<u64> {
        match self {
            AudioInput::Bytes(c) => MediaSource::byte_len(c),
            AudioInput::Stream(s) => s.byte_len(),
        }
    }
}

/// Нативный декодер на базе Symphonia, работающий напрямую с Cursor<bytes::Bytes>.
/// В отличие от rodio::Decoder, он корректно сообщает byte_len в MediaSource,
/// что предотвращает ошибку SeekError(Unseekable) и последующий panic!("Seek errors should not occur...")
/// на контейнерах MP4/M4A/AAC и файлах с переменным битрейтом.
pub struct DirectSymphoniaDecoder {
    decoder: Box<dyn Decoder>,
    current_frame_offset: usize,
    format: Box<dyn FormatReader>,
    track_id: u32,
    time_base: Option<TimeBase>,
    total_duration: Option<Duration>,
    buffer: SampleBuffer<i16>,
    spec: SignalSpec,
}

unsafe impl Send for DirectSymphoniaDecoder {}

impl DirectSymphoniaDecoder {
    #[allow(dead_code)]
    pub fn new(cursor: Cursor<bytes::Bytes>, extension_hint: Option<&str>) -> Result<Self> {
        Self::from_input(AudioInput::Bytes(cursor), extension_hint)
    }

    pub fn from_input(input: AudioInput, extension_hint: Option<&str>) -> Result<Self> {
        let mut hint = Hint::new();
        if let Some(ext) = extension_hint {
            hint.with_extension(ext);
        }
        let mss = MediaSourceStream::new(Box::new(input) as Box<dyn MediaSource>, Default::default());
        let format_opts = FormatOptions {
            enable_gapless: true,
            ..Default::default()
        };
        let metadata_opts: MetadataOptions = Default::default();
        let mut probed = get_probe()
            .format(&hint, mss, &format_opts, &metadata_opts)
            .map_err(|e| format_err!("Ошибка зондирования контейнера Symphonia: {:?}", e))?;

        let track = probed
            .format
            .default_track()
            .filter(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .or_else(|| {
                probed
                    .format
                    .tracks()
                    .iter()
                    .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            })
            .ok_or_else(|| format_err!("Не найден аудиотрек с поддерживаемым кодеком"))?;

        let track_id = track.id;
        let time_base = track.codec_params.time_base;
        let total_duration = time_base
            .zip(track.codec_params.n_frames)
            .map(|(base, frames)| base.calc_time(frames))
            .map(time_to_duration);

        let mut decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .map_err(|e| format_err!("Ошибка создания кодека Symphonia: {:?}", e))?;

        let (buffer, spec) =
            Self::decode_next_packet_into(probed.format.as_mut(), decoder.as_mut(), track_id)?;





        Ok(Self {
            decoder,
            current_frame_offset: 0,
            format: probed.format,
            track_id,
            time_base,
            total_duration,
            buffer,
            spec,
        })
    }

    fn decode_next_packet_into(
        format: &mut dyn FormatReader,
        decoder: &mut dyn Decoder,
        track_id: u32,
    ) -> Result<(SampleBuffer<i16>, SignalSpec)> {
        let mut decode_errors: usize = 0;
        loop {
            let packet = match format.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(e)) => {
                    bail!("IoError при чтении аудиопакета: {:?}", e);
                }
                Err(e) => bail!("Ошибка чтения аудиопакета: {:?}", e),
            };

            if packet.track_id() != track_id {
                continue;
            }

            match decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = decoded.spec().to_owned();
                    let duration = units::Duration::from(decoded.capacity() as u64);
                    let mut buffer = SampleBuffer::<i16>::new(duration, spec);
                    buffer.copy_interleaved_ref(decoded);
                    return Ok((buffer, spec));
                }
                Err(Error::ResetRequired) => {
                    decoder.reset();
                    decode_errors += 1;
                    if decode_errors > MAX_DECODE_RETRIES {
                        bail!("Превышено число сбросов декодера при чтении пакета");
                    }
                }
                Err(e) => match e {
                    Error::DecodeError(_) => {
                        decode_errors += 1;
                        if decode_errors > MAX_DECODE_RETRIES {
                            bail!("Превышено число попыток декодирования пакета: {:?}", e);
                        }
                    }
                    _ => bail!("Неустранимая ошибка декодирования пакета: {:?}", e),
                },
            }
        }
    }

    fn decode_next_packet(&mut self) -> Result<()> {
        let (buffer, spec) = Self::decode_next_packet_into(
            self.format.as_mut(),
            self.decoder.as_mut(),
            self.track_id,
        )?;
        self.spec = spec;
        self.buffer = buffer;
        self.current_frame_offset = 0;
        Ok(())
    }

    fn refine_position(&mut self, seek_res: SeekedTo) -> Result<(), source::SeekError> {
        let delta_ts = seek_res.required_ts.saturating_sub(seek_res.actual_ts);
        let mut remaining_skip_frames = if let Some(tb) = self.time_base {
            let t = tb.calc_time(delta_ts);
            ((t.seconds as f64 + t.frac) * self.spec.rate as f64).round() as usize
        } else {
            delta_ts as usize
        };

        loop {
            self.decode_next_packet().map_err(|_| SeekError::NotSupported {
                underlying_source: "refine_position decode",
            })?;
            let channels = self.channels().max(1) as usize;
            let frames_in_buf = self.buffer.samples().len() / channels;
            if remaining_skip_frames < frames_in_buf {
                self.current_frame_offset = remaining_skip_frames * channels;
                return Ok(());
            }
            remaining_skip_frames = remaining_skip_frames.saturating_sub(frames_in_buf);
        }
    }
}

impl Source for DirectSymphoniaDecoder {
    #[inline]
    fn current_frame_len(&self) -> Option<usize> {
        Some(
            self.buffer
                .samples()
                .len()
                .saturating_sub(self.current_frame_offset),
        )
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
        let time = Time::new(
            pos.as_secs(),
            pos.subsec_nanos() as f64 / 1_000_000_000.0,
        );

        let seek_res = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|_| SeekError::NotSupported {
                underlying_source: "symphonia format seek",
            })?;

        self.decoder.reset();
        self.refine_position(seek_res)
    }
}

impl Iterator for DirectSymphoniaDecoder {
    type Item = i16;

    #[inline]
    fn next(&mut self) -> Option<i16> {
        while self.current_frame_offset >= self.buffer.samples().len() {
            self.decode_next_packet().ok()?;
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
    Rodio(rodio::Decoder<AudioInput>),
}

unsafe impl Send for AudioStreamDecoder {}

impl AudioStreamDecoder {
    #[allow(dead_code)]
    pub fn new(audio_bytes: bytes::Bytes, hint: Option<&str>) -> Result<Self> {
        Self::from_input(AudioInput::Bytes(Cursor::new(audio_bytes)), hint)
    }

    #[allow(dead_code)]
    pub fn from_stream(source: StreamingAudioSource, hint: Option<&str>) -> Result<Self> {
        Self::from_input(AudioInput::Stream(source), hint)
    }

    pub fn from_input(input: AudioInput, hint: Option<&str>) -> Result<Self> {
        let fallback_input = input.duplicate_at_start();
        match DirectSymphoniaDecoder::from_input(input, hint) {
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
                    rodio::Decoder::new(fallback_input)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pcm_wav(sample_rate: u32, num_samples: usize) -> bytes::Bytes {
        let data_len = (num_samples * 2) as u32;
        let riff_len = 36 + data_len;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_len.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..num_samples {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / (sample_rate as f32);
            let sample = (phase.sin() * 12000.0) as i16;
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        bytes::Bytes::from(wav)
    }

    #[test]
    fn test_time_to_duration_handles_zero_and_rounding() {
        assert_eq!(time_to_duration(Time::new(10, 0.0)), Duration::from_secs(10));
        assert_eq!(time_to_duration(Time::new(5, 0.25)), Duration::from_millis(5250));
        assert_eq!(time_to_duration(Time::new(7, 1.0)), Duration::from_secs(8));
        assert_eq!(time_to_duration(Time::new(3, f64::NAN)), Duration::from_secs(3));
    }

    #[test]
    fn test_symphonia_decoder_duration_frame_len_and_seek() {
        let wav = make_pcm_wav(16000, 16000); // 1.0s mono WAV
        let mut decoder = DirectSymphoniaDecoder::new(Cursor::new(wav), Some("wav"))
            .expect("WAV должен декодироваться через DirectSymphoniaDecoder");

        assert_eq!(decoder.sample_rate(), 16000);
        assert_eq!(decoder.channels(), 1);
        assert_eq!(decoder.total_duration(), Some(Duration::from_secs(1)));

        let initial_len = decoder.current_frame_len().expect("frame len");
        assert!(initial_len > 0);
        assert!(decoder.next().is_some());
        let after_one_len = decoder.current_frame_len().expect("frame len");
        assert_eq!(after_one_len, initial_len - 1);

        decoder
            .try_seek(Duration::from_millis(500))
            .expect("try_seek к 500мс должен выполняться без ошибок");
        let remaining_samples = decoder.count();
        assert!(
            (7000..=8600).contains(&remaining_samples),
            "ожидалось ~8000 сэмплов после seek(500мс), получено {}",
            remaining_samples
        );
    }

    #[test]
    fn test_streaming_audio_source_progressive_decode() {
        let wav = make_pcm_wav(16000, 16000);
        let cancel = Arc::new(AtomicBool::new(false));
        let (writer, source) = StreamingAudioSource::pair(Some(wav.len() as u64), cancel);

        let wav_clone = wav.clone();
        let writer_handle = std::thread::spawn(move || {
            for chunk in wav_clone.chunks(512) {
                writer.push_chunk(chunk).unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
            writer.finish();
        });

        let dec = AudioStreamDecoder::from_stream(source, Some("wav"))
            .expect("Потоковый WAV должен декодироваться по мере прихода чанков");
        assert_eq!(dec.total_duration(), Some(Duration::from_secs(1)));
        assert_eq!(dec.count(), 16000);
        writer_handle.join().unwrap();
    }
}
