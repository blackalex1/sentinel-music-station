use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use anyhow::{Context, Result};
use rodio::{OutputStream, OutputStreamHandle, Sink, Source};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::audio::decoder::{AudioInput, AudioStreamDecoder};
use crate::audio::loader::TrackLoader;
use crate::audio::queue::PlaybackQueue;
use crate::audio::routing::{
    has_hardware_mixer, load_persisted_volume, probe_hardware_mixer, save_persisted_volume,
    set_hardware_volume, spawn_sync_hardware_routing,
};
use crate::audio::source::BufferedStreamSource;
use crate::config::StationConfig;
use crate::connect::protocol::{PlayerCommand, PlayerState, TrackMeta};

/// Обертка над rodio::OutputStream с маркером Send для переноса между асинхронными задачами Tokio
struct AudioOutputGuard(#[allow(dead_code)] OutputStream);
unsafe impl Send for AudioOutputGuard {}

fn open_configured_output_stream(
    preferred_device: &str,
) -> Result<(OutputStream, OutputStreamHandle)> {
    use rodio::cpal::traits::{DeviceTrait, HostTrait};

    let trimmed = preferred_device.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("default") {
        let host = rodio::cpal::default_host();
        if let Ok(devices) = host.output_devices() {
            let mut partial_match = None;
            for device in devices {
                if let Ok(name) = device.name() {
                    if name == trimmed {
                        match OutputStream::try_from_device(&device) {
                            Ok(pair) => {
                                info!("🎵 Выбрано аудиоустройство вывода: {}", name);
                                return Ok(pair);
                            }
                            Err(e) => {
                                warn!(
                                    "Не удалось открыть аудиоустройство '{}': {}, пробуем default",
                                    name, e
                                );
                            }
                        }
                    } else if partial_match.is_none()
                        && name.to_lowercase().contains(&trimmed.to_lowercase())
                    {
                        partial_match = Some((name, device));
                    }
                }
            }
            if let Some((name, device)) = partial_match {
                match OutputStream::try_from_device(&device) {
                    Ok(pair) => {
                        info!("🎵 Выбрано аудиоустройство вывода (по подстроке): {}", name);
                        return Ok(pair);
                    }
                    Err(e) => {
                        warn!(
                            "Не удалось открыть аудиоустройство '{}': {}, пробуем default",
                            name, e
                        );
                    }
                }
            } else {
                warn!(
                    "Аудиоустройство '{}' не найдено среди устройств вывода, используется устройство по умолчанию",
                    trimmed
                );
            }
        }
    }

    OutputStream::try_default().context("Не удалось открыть аудиоустройство ALSA/Audio по умолчанию")
}

struct PreparedAudio {
    gen_id: u64,
    track_id: Option<i64>,
    candidate_id: Option<String>,
    resolved_track: Option<TrackMeta>,
    is_flow: bool,
    fetched_queue: Option<Vec<TrackMeta>>,
    position_ms: u64,
    default_auto_play: bool,
    audio_input: Option<AudioInput>,
    stream_cancel: Option<Arc<AtomicBool>>,
    pump_task: Option<JoinHandle<()>>,
    buffered_source: Result<BufferedStreamSource>,
}

enum BackgroundEvent {
    AudioPrepared(Box<PreparedAudio>),
    QueueAppend(Vec<TrackMeta>),
}

enum LoadSourceKind {
    Cached {
        input: AudioInput,
        track_id: Option<i64>,
        candidate_id: Option<String>,
    },
    Track {
        track_id: i64,
    },
    Preview {
        candidate_id: String,
    },
    FlowNext {
        current_track_id: Option<i64>,
        recent_ids: Vec<i64>,
    },
    FetchQueueAndPlay {
        shuffle: bool,
        resume_pos_ms: u64,
    },
}

#[allow(clippy::too_many_arguments)]
async fn prepare_from_opened_stream(
    gen_id: u64,
    track_id: Option<i64>,
    candidate_id: Option<String>,
    resolved_track: Option<TrackMeta>,
    is_flow: bool,
    fetched_queue: Option<Vec<TrackMeta>>,
    position_ms: u64,
    default_auto_play: bool,
    load_cancel: Arc<AtomicBool>,
    opened: Result<crate::audio::loader::OpenedAudioStream>,
    sample_buffer: Arc<Mutex<Vec<f32>>>,
    visualizer_enabled: bool,
) -> PreparedAudio {
    match opened {
        Ok(stream) => {
            let cached_input = AudioInput::Stream(stream.source.duplicate_at_start());
            let decode_input = AudioInput::Stream(stream.source);
            let hint = stream.hint_ext;
            let decode_res = tokio::task::spawn_blocking(move || {
                prepare_decoder_and_buffer(
                    decode_input,
                    hint,
                    position_ms,
                    sample_buffer,
                    visualizer_enabled,
                )
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("Сбой задачи декодирования: {}", e)));

            PreparedAudio {
                gen_id,
                track_id,
                candidate_id,
                resolved_track,
                is_flow,
                fetched_queue,
                position_ms,
                default_auto_play,
                audio_input: Some(cached_input),
                stream_cancel: Some(load_cancel),
                pump_task: Some(stream.pump_task),
                buffered_source: decode_res,
            }
        }
        Err(e) => PreparedAudio {
            gen_id,
            track_id,
            candidate_id,
            resolved_track,
            is_flow,
            fetched_queue,
            position_ms,
            default_auto_play,
            audio_input: None,
            stream_cancel: None,
            pump_task: None,
            buffered_source: Err(e),
        },
    }
}

fn prepare_decoder_and_buffer(
    input: AudioInput,
    hint_ext: Option<&str>,
    position_ms: u64,
    sample_buffer: Arc<Mutex<Vec<f32>>>,
    visualizer_enabled: bool,
) -> Result<BufferedStreamSource> {
    let mut decoder = AudioStreamDecoder::from_input(input, hint_ext)
        .context("Не удалось декодировать аудиопоток (поддерживаются FLAC, MP3, AAC, M4A, WAV)")?;

    if position_ms > 0 {
        let seek_duration = Duration::from_millis(position_ms);
        if let Err(e) = decoder.try_seek(seek_duration) {
            tracing::debug!(
                "AudioStreamDecoder::try_seek вернул ({:?}), выполняем перемотку пропуском сэмплов...",
                e
            );
            let sample_rate = decoder.sample_rate();
            let channels = decoder.channels();
            let samples_to_skip =
                (position_ms * sample_rate as u64 * channels as u64) / 1000;
            for _ in 0..samples_to_skip {
                if decoder.next().is_none() {
                    break;
                }
            }
        }
    }

    BufferedStreamSource::new(
        decoder.convert_samples::<f32>(),
        sample_buffer,
        visualizer_enabled,
    )
}

/// Главный контроллер аудиовоспроизведения Станции
pub struct AudioPlayer {
    config: Arc<StationConfig>,
    command_rx: mpsc::Receiver<PlayerCommand>,
    state_tx: watch::Sender<PlayerState>,
    sample_buffer: Arc<Mutex<Vec<f32>>>,
    loader: TrackLoader,
    queue: PlaybackQueue,
    audio_stream: Option<AudioOutputGuard>,
    stream_handle: Option<OutputStreamHandle>,
    sink: Option<Arc<Mutex<Sink>>>,
    jack_state: Arc<Mutex<Option<bool>>>,
    current_audio_input: Option<AudioInput>,
    current_stream_cancel: Option<Arc<AtomicBool>>,
    active_pump_task: Option<JoinHandle<()>>,
    active_load_gen: u64,
    active_load_cancel: Option<Arc<AtomicBool>>,
    active_load_handle: Option<JoinHandle<()>>,
    pending_auto_play: Option<(u64, bool)>,
    bg_tx: mpsc::UnboundedSender<BackgroundEvent>,
    bg_rx: mpsc::UnboundedReceiver<BackgroundEvent>,
    current_track_id: Option<i64>,
    current_candidate_id: Option<String>,
    is_flow_active: bool,
    recent_flow_ids: Vec<i64>,
    is_ducked: bool,
    idle_since: Option<Instant>,
}

impl AudioPlayer {
    pub fn new(
        config: Arc<StationConfig>,
        command_rx: mpsc::Receiver<PlayerCommand>,
        state_tx: watch::Sender<PlayerState>,
        sample_buffer: Arc<Mutex<Vec<f32>>>,
    ) -> Result<Self> {
        let jack_state = Arc::new(Mutex::new(None));
        spawn_sync_hardware_routing(jack_state.clone(), config.audio_routing.clone());
        probe_hardware_mixer();

        let init_vol = load_persisted_volume().unwrap_or(config.initial_volume);
        set_hardware_volume(init_vol);
        {
            let mut state = state_tx.borrow().clone();
            state.volume = init_vol;
            let _ = state_tx.send(state);
        }

        let loader = TrackLoader::new(config.clone())?;
        let (bg_tx, bg_rx) = mpsc::unbounded_channel();

        Ok(Self {
            config,
            command_rx,
            state_tx,
            sample_buffer,
            loader,
            queue: PlaybackQueue::new(),
            audio_stream: None,
            stream_handle: None,
            sink: None,
            jack_state,
            current_audio_input: None,
            current_stream_cancel: None,
            active_pump_task: None,
            active_load_gen: 0,
            active_load_cancel: None,
            active_load_handle: None,
            pending_auto_play: None,
            bg_tx,
            bg_rx,
            current_track_id: None,
            current_candidate_id: None,
            is_flow_active: false,
            recent_flow_ids: Vec::new(),
            is_ducked: false,
            idle_since: Some(Instant::now()),
        })
    }

    fn effective_sink_volume(&self) -> f32 {
        let state = self.state_tx.borrow();
        if state.is_muted {
            return 0.0;
        }
        let duck = if self.is_ducked {
            self.config.ducking_volume
        } else {
            1.0
        };
        if has_hardware_mixer() {
            duck
        } else {
            state.volume.clamp(0.0, 1.0) * duck
        }
    }

    fn sync_state_queue(&self, state: &mut PlayerState) {
        state.queue = self.queue.ordered_tracks();
        state.queue_index = self.queue.current_order_index();
    }

    fn apply_sink_volume(&self) {
        let vol = self.effective_sink_volume();
        if let Some(ref sink) = self.sink {
            if let Ok(s) = sink.lock() {
                s.set_volume(vol);
            }
        }
    }

    fn cancel_in_flight_load(&mut self, cancel_active_stream_pump: bool) {
        self.active_load_gen = self.active_load_gen.wrapping_add(1);
        self.pending_auto_play = None;
        if let Some(flag) = self.active_load_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        if let Some(handle) = self.active_load_handle.take() {
            handle.abort();
        }
        if cancel_active_stream_pump {
            if let Some(flag) = self.current_stream_cancel.take() {
                flag.store(true, Ordering::Relaxed);
            }
            if let Some(handle) = self.active_pump_task.take() {
                handle.abort();
            }
            self.current_audio_input = None;
        }
    }

    fn spawn_shuffle_refill(&self, limit: usize, exclude_ids: Vec<i64>) {
        let loader = self.loader.clone();
        let bg_tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match loader.fetch_shuffled_tracks(limit, &exclude_ids).await {
                Ok(tracks) => {
                    if !tracks.is_empty() {
                        let _ = bg_tx.send(BackgroundEvent::QueueAppend(tracks));
                    }
                }
                Err(e) => {
                    warn!("Не удалось фоново подгрузить shuffle-треки: {:#}", e);
                }
            }
        });
    }

    fn spawn_load_job(
        &mut self,
        kind: LoadSourceKind,
        position_ms: u64,
        default_auto_play: bool,
        cancel_existing_pump: bool,
    ) {
        self.cancel_in_flight_load(cancel_existing_pump);
        let gen_id = self.active_load_gen;
        let load_cancel = Arc::new(AtomicBool::new(false));
        self.active_load_cancel = Some(load_cancel.clone());
        self.pending_auto_play = Some((gen_id, default_auto_play));

        let loader = self.loader.clone();
        let bg_tx = self.bg_tx.clone();
        let sample_buffer = self.sample_buffer.clone();
        let visualizer_enabled = self.config.visualizer_enabled;

        let handle = tokio::spawn(async move {
            let outcome: PreparedAudio = match kind {
                LoadSourceKind::Cached {
                    input,
                    track_id,
                    candidate_id,
                } => {
                    let decode_input = input.duplicate_at_start();
                    let decode_res = tokio::task::spawn_blocking(move || {
                        prepare_decoder_and_buffer(
                            decode_input,
                            None,
                            position_ms,
                            sample_buffer,
                            visualizer_enabled,
                        )
                    })
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("Сбой задачи декодирования: {}", e)));

                    PreparedAudio {
                        gen_id,
                        track_id,
                        candidate_id,
                        resolved_track: None,
                        is_flow: false,
                        fetched_queue: None,
                        position_ms,
                        default_auto_play,
                        audio_input: Some(input),
                        stream_cancel: None,
                        pump_task: None,
                        buffered_source: decode_res,
                    }
                }
                LoadSourceKind::Track { track_id } => {
                    let opened = loader.open_track_stream(track_id, load_cancel.clone()).await;
                    prepare_from_opened_stream(
                        gen_id,
                        Some(track_id),
                        None,
                        None,
                        false,
                        None,
                        position_ms,
                        default_auto_play,
                        load_cancel,
                        opened,
                        sample_buffer,
                        visualizer_enabled,
                    )
                    .await
                }
                LoadSourceKind::Preview { candidate_id } => {
                    let opened = loader
                        .open_candidate_preview_stream(&candidate_id, load_cancel.clone())
                        .await;
                    prepare_from_opened_stream(
                        gen_id,
                        None,
                        Some(candidate_id),
                        None,
                        false,
                        None,
                        position_ms,
                        default_auto_play,
                        load_cancel,
                        opened,
                        sample_buffer,
                        visualizer_enabled,
                    )
                    .await
                }
                LoadSourceKind::FlowNext {
                    current_track_id,
                    recent_ids,
                } => {
                    match loader
                        .fetch_next_stream_track(current_track_id, &recent_ids, "default")
                        .await
                    {
                        Ok(next_track) => {
                            let tid = next_track.id;
                            let opened = loader.open_track_stream(tid, load_cancel.clone()).await;
                            prepare_from_opened_stream(
                                gen_id,
                                Some(tid),
                                None,
                                Some(next_track),
                                true,
                                None,
                                position_ms,
                                default_auto_play,
                                load_cancel,
                                opened,
                                sample_buffer,
                                visualizer_enabled,
                            )
                            .await
                        }
                        Err(e) => prepare_from_opened_stream(
                            gen_id,
                            None,
                            None,
                            None,
                            true,
                            None,
                            position_ms,
                            default_auto_play,
                            load_cancel,
                            Err(e),
                            sample_buffer,
                            visualizer_enabled,
                        )
                        .await,
                    }
                }
                LoadSourceKind::FetchQueueAndPlay {
                    shuffle,
                    resume_pos_ms,
                } => {
                    let tracks_res = if shuffle {
                        loader.fetch_shuffled_tracks(50, &[]).await
                    } else {
                        loader.fetch_server_tracks().await
                    };
                    match tracks_res {
                        Ok(tracks) => {
                            if let Some(first) = tracks.first().cloned() {
                                let effective_pos = if resume_pos_ms > 0 { resume_pos_ms } else { position_ms };
                                let tid = first.id;
                                let opened = loader.open_track_stream(tid, load_cancel.clone()).await;
                                prepare_from_opened_stream(
                                    gen_id,
                                    Some(tid),
                                    None,
                                    Some(first),
                                    false,
                                    Some(tracks),
                                    effective_pos,
                                    default_auto_play,
                                    load_cancel,
                                    opened,
                                    sample_buffer,
                                    visualizer_enabled,
                                )
                                .await
                            } else {
                                prepare_from_opened_stream(
                                    gen_id,
                                    None,
                                    None,
                                    None,
                                    false,
                                    None,
                                    position_ms,
                                    default_auto_play,
                                    load_cancel,
                                    Err(anyhow::anyhow!("Сервер вернул пустой список треков")),
                                    sample_buffer,
                                    visualizer_enabled,
                                )
                                .await
                            }
                        }
                        Err(e) => prepare_from_opened_stream(
                            gen_id,
                            None,
                            None,
                            None,
                            false,
                            None,
                            position_ms,
                            default_auto_play,
                            load_cancel,
                            Err(e),
                            sample_buffer,
                            visualizer_enabled,
                        )
                        .await,
                    }
                }
            };

            let _ = bg_tx.send(BackgroundEvent::AudioPrepared(Box::new(outcome)));
        });

        self.active_load_handle = Some(handle);
    }

    fn spawn_load_for_meta(
        &mut self,
        track: &TrackMeta,
        position_ms: u64,
        auto_play: bool,
    ) {
        if track.is_preview {
            if let Some(ref cid) = track.candidate_id {
                self.spawn_load_job(
                    LoadSourceKind::Preview {
                        candidate_id: cid.clone(),
                    },
                    position_ms,
                    auto_play,
                    true,
                );
                return;
            }
        }
        self.spawn_load_job(
            LoadSourceKind::Track { track_id: track.id },
            position_ms,
            auto_play,
            true,
        );
    }

    fn spawn_resume_or_load(&mut self, track: &TrackMeta, resume_pos_ms: u64) {
        let dur_ms = track.duration.map(|d| (d * 1000.0) as u64).unwrap_or(0);
        let should_resume = resume_pos_ms > 0 && (dur_ms == 0 || resume_pos_ms + 2000 < dur_ms);
        let target_pos = if should_resume { resume_pos_ms } else { 0 };

        if should_resume {
            info!(
                "▶️ Возобновление трека '{}' с позиции {:.1} сек (после паузы)",
                track.title,
                target_pos as f64 / 1000.0
            );
            if let Some(ref cached) = self.current_audio_input {
                let same_track = (!track.is_preview && self.current_track_id == Some(track.id))
                    || (track.is_preview
                        && track.candidate_id.is_some()
                        && self.current_candidate_id == track.candidate_id);
                if same_track {
                    self.spawn_load_job(
                        LoadSourceKind::Cached {
                            input: cached.duplicate_at_start(),
                            track_id: self.current_track_id,
                            candidate_id: self.current_candidate_id.clone(),
                        },
                        target_pos,
                        true,
                        false,
                    );
                    return;
                }
            }
        }

        self.spawn_load_for_meta(track, target_pos, true);
    }

    fn start_prepared_source(
        &mut self,
        buffered_source: BufferedStreamSource,
        auto_play: bool,
    ) -> Result<()> {
        spawn_sync_hardware_routing(self.jack_state.clone(), self.config.audio_routing.clone());

        if let Ok(mut buf) = self.sample_buffer.lock() {
            buf.clear();
        }

        let handle = self.ensure_audio_stream()?;
        if let Some(old_sink) = self.sink.take() {
            if let Ok(s) = old_sink.lock() {
                s.stop();
            }
        }
        let new_sink = Sink::try_new(&handle).context("Не удалось пересоздать Sink")?;
        new_sink.set_volume(self.effective_sink_volume());
        new_sink.append(buffered_source);
        if auto_play {
            new_sink.play();
            self.idle_since = None;
        } else {
            new_sink.pause();
            self.idle_since = Some(Instant::now());
        }
        self.sink = Some(Arc::new(Mutex::new(new_sink)));
        Ok(())
    }

    /// Ленивая инициализация аудиоустройства только при фактическом воспроизведении
    fn ensure_audio_stream(&mut self) -> Result<OutputStreamHandle> {
        self.idle_since = None;
        if self.stream_handle.is_none() {
            info!("🎵 Открытие аудиоустройства для воспроизведения...");
            let (stream, handle) = open_configured_output_stream(&self.config.audio_device)?;
            self.audio_stream = Some(AudioOutputGuard(stream));
            self.stream_handle = Some(handle);
        }
        Ok(self.stream_handle.as_ref().unwrap().clone())
    }

    /// Освобождение аудиоустройства в режим сна/простоя (0% CPU, уступает ALSA Алисе)
    fn release_audio(&mut self) {
        if self.audio_stream.is_some() || self.sink.is_some() {
            info!("💤 Освобождение ALSA аудиоустройства в режим сна/простоя (0% CPU)");
            if let Some(sink) = self.sink.take() {
                if let Ok(s) = sink.lock() {
                    s.stop();
                }
            }
            self.sink = None;
            self.stream_handle = None;
            self.audio_stream = None;
        }
    }

    /// Главный цикл обработки команд воспроизведения и отслеживания прогресса
    pub async fn run_loop(&mut self) {
        let mut progress_ticker = tokio::time::interval(Duration::from_millis(500));
        let mut track_started_at: Option<Instant> = None;
        let mut accumulated_position = Duration::ZERO;
        let mut jack_check_counter = 0u32;

        loop {
            tokio::select! {
                // Обработка команд управления (Play, Pause, Seek, Volume, Queue)
                Some(cmd) = self.command_rx.recv() => {
                    match cmd {
                        PlayerCommand::PlayTrack {
                            track_id,
                            title,
                            artist,
                            duration_ms,
                            position_ms,
                            auto_play,
                            queue,
                            is_preview,
                            candidate_id,
                            cover_url,
                            is_liked,
                            is_disliked,
                        } => {
                            info!("Запуск трека ID: {} (preview: {}, like: {}) - '{}' / '{}' (позиция: {} мс, auto_play: {})", track_id, is_preview, is_liked, title, artist, position_ms, auto_play);
                            self.is_flow_active = false;
                            self.recent_flow_ids.clear();
                            self.queue.set_queue(queue, track_id);

                            // Если включен режим Shuffle и в очереди мало треков (например, запуск из поиска):
                            // сразу подтягиваем случайные треки со всего сервера в фоне
                            if self.queue.is_shuffle() && !is_preview && self.queue.remaining() < 5 {
                                self.spawn_shuffle_refill(50, vec![track_id]);
                            }

                            // Мгновенное оповещение о выбранном треке в сеть и на LED-экран (до скачивания потока)
                            let resolved_cover = cover_url.or_else(|| if track_id > 0 {
                                Some(self.config.cover_url(track_id))
                            } else {
                                None
                            });

                            let track_meta = TrackMeta {
                                id: track_id,
                                title,
                                artist,
                                album: None,
                                duration: Some(duration_ms as f64 / 1000.0),
                                cover_url: resolved_cover,
                                is_preview,
                                candidate_id: candidate_id.clone(),
                                is_liked,
                                is_disliked,
                            };

                            let mut pre_state = self.state_tx.borrow().clone();
                            pre_state.is_playing = auto_play;
                            pre_state.is_flow = false;
                            pre_state.position_ms = position_ms;
                            pre_state.duration_ms = duration_ms;
                            self.sync_state_queue(&mut pre_state);
                            pre_state.current_track = Some(track_meta);
                            let _ = self.state_tx.send(pre_state);

                            accumulated_position = Duration::from_millis(position_ms);
                            track_started_at = None;

                            if let (true, Some(cid)) = (is_preview, candidate_id) {
                                self.spawn_load_job(
                                    LoadSourceKind::Preview {
                                        candidate_id: cid,
                                    },
                                    position_ms,
                                    auto_play,
                                    true,
                                );
                            } else {
                                self.spawn_load_job(
                                    LoadSourceKind::Track { track_id },
                                    position_ms,
                                    auto_play,
                                    true,
                                );
                            }
                        }
                        PlayerCommand::SetQueue { queue, track_id } => {
                            info!("Получена обновленная очередь воспроизведения ({} треков, активный ID: {})", queue.len(), track_id);
                            let cur_id = if track_id > 0 {
                                track_id
                            } else {
                                self.state_tx.borrow().current_track.as_ref().map(|t| t.id).unwrap_or(0)
                            };
                            self.queue.set_queue(queue, cur_id);
                            let mut state = self.state_tx.borrow().clone();
                            self.sync_state_queue(&mut state);
                            let _ = self.state_tx.send(state);
                        }
                        PlayerCommand::SetReaction { track_id, is_liked, is_disliked } => {
                            info!("Обновление реакции для трека {}: like={}, dislike={}", track_id, is_liked, is_disliked);
                            self.queue.update_reaction(track_id, is_liked, is_disliked);
                            let mut state = self.state_tx.borrow().clone();
                            if let Some(ref mut cur) = state.current_track {
                                if track_id == 0 || cur.id == track_id {
                                    cur.is_liked = is_liked;
                                    cur.is_disliked = is_disliked;
                                }
                            }
                            self.sync_state_queue(&mut state);
                            let _ = self.state_tx.send(state);
                        }
                        PlayerCommand::Play => {
                            spawn_sync_hardware_routing(self.jack_state.clone(), self.config.audio_routing.clone());
                            if let Some((gen_id, _)) = self.pending_auto_play {
                                self.pending_auto_play = Some((gen_id, true));
                                let mut state = self.state_tx.borrow().clone();
                                state.is_playing = true;
                                let _ = self.state_tx.send(state);
                            } else {
                                let is_empty = self.sink.as_ref().and_then(|s| s.lock().ok()).map(|s| s.empty()).unwrap_or(true);
                                if is_empty {
                                    if let Some(track) = self.queue.current().cloned() {
                                        let resume_pos_ms = accumulated_position.as_millis() as u64;
                                        let dur_ms = track.duration.map(|d| (d * 1000.0) as u64).unwrap_or(0);
                                        let should_resume = resume_pos_ms > 0 && (dur_ms == 0 || resume_pos_ms + 2000 < dur_ms);
                                        if !should_resume {
                                            accumulated_position = Duration::ZERO;
                                        }
                                        let mut state = self.state_tx.borrow().clone();
                                        state.is_playing = true;
                                        state.position_ms = accumulated_position.as_millis() as u64;
                                        state.duration_ms = dur_ms;
                                        state.current_track = Some(track.clone());
                                        self.sync_state_queue(&mut state);
                                        let _ = self.state_tx.send(state);
                                        self.spawn_resume_or_load(&track, resume_pos_ms);
                                    } else {
                                        let mut state = self.state_tx.borrow().clone();
                                        state.is_playing = true;
                                        let _ = self.state_tx.send(state);
                                        let resume_pos_ms = accumulated_position.as_millis() as u64;
                                        self.spawn_load_job(
                                            LoadSourceKind::FetchQueueAndPlay {
                                                shuffle: self.queue.is_shuffle(),
                                                resume_pos_ms,
                                            },
                                            0,
                                            true,
                                            true,
                                        );
                                    }
                                } else {
                                    if let Some(ref sink) = self.sink {
                                        if let Ok(s) = sink.lock() {
                                            s.play();
                                        }
                                    }
                                    self.idle_since = None;
                                    if track_started_at.is_none() {
                                        track_started_at = Some(Instant::now());
                                    }
                                    let mut state = self.state_tx.borrow().clone();
                                    state.is_playing = true;
                                    let _ = self.state_tx.send(state);
                                }
                            }
                        }
                        PlayerCommand::Pause => {
                            if let Some((gen_id, _)) = self.pending_auto_play {
                                self.pending_auto_play = Some((gen_id, false));
                            }
                            if let Some(ref sink) = self.sink {
                                if let Ok(s) = sink.lock() {
                                    s.pause();
                                }
                            }
                            if self.idle_since.is_none() {
                                self.idle_since = Some(Instant::now());
                            }
                            if let Some(started) = track_started_at.take() {
                                accumulated_position += started.elapsed();
                            }
                            let mut state = self.state_tx.borrow().clone();
                            state.is_playing = false;
                            state.position_ms = accumulated_position.as_millis() as u64;
                            let _ = self.state_tx.send(state);
                        }
                        PlayerCommand::TogglePlay => {
                            spawn_sync_hardware_routing(self.jack_state.clone(), self.config.audio_routing.clone());
                            if let Some((gen_id, pending_play)) = self.pending_auto_play {
                                let next_play = !pending_play;
                                self.pending_auto_play = Some((gen_id, next_play));
                                let mut state = self.state_tx.borrow().clone();
                                state.is_playing = next_play;
                                let _ = self.state_tx.send(state);
                            } else {
                                let is_empty = self.sink.as_ref().and_then(|s| s.lock().ok()).map(|s| s.empty()).unwrap_or(true);
                                let is_paused = self.sink.as_ref().and_then(|s| s.lock().ok()).map(|s| s.is_paused()).unwrap_or(false);
                                let mut is_playing = false;

                                if is_empty {
                                    if let Some(track) = self.queue.current().cloned() {
                                        let dur_ms = track.duration.map(|d| (d * 1000.0) as u64).unwrap_or(0);
                                        let resume_pos_ms = accumulated_position.as_millis() as u64;
                                        let should_resume = resume_pos_ms > 0 && (dur_ms == 0 || resume_pos_ms + 2000 < dur_ms);
                                        if !should_resume {
                                            accumulated_position = Duration::ZERO;
                                        }
                                        let mut state = self.state_tx.borrow().clone();
                                        state.is_playing = true;
                                        state.position_ms = accumulated_position.as_millis() as u64;
                                        state.duration_ms = dur_ms;
                                        state.current_track = Some(track.clone());
                                        self.sync_state_queue(&mut state);
                                        let _ = self.state_tx.send(state);
                                        self.spawn_resume_or_load(&track, resume_pos_ms);
                                    } else {
                                        let mut state = self.state_tx.borrow().clone();
                                        state.is_playing = true;
                                        let _ = self.state_tx.send(state);
                                        let resume_pos_ms = accumulated_position.as_millis() as u64;
                                        self.spawn_load_job(
                                            LoadSourceKind::FetchQueueAndPlay {
                                                shuffle: self.queue.is_shuffle(),
                                                resume_pos_ms,
                                            },
                                            0,
                                            true,
                                            true,
                                        );
                                    }
                                } else if is_paused {
                                    if let Some(ref sink) = self.sink {
                                        if let Ok(s) = sink.lock() {
                                            s.play();
                                            is_playing = true;
                                        }
                                    }
                                    self.idle_since = None;
                                    if track_started_at.is_none() {
                                        track_started_at = Some(Instant::now());
                                    }
                                    let mut state = self.state_tx.borrow().clone();
                                    state.is_playing = is_playing;
                                    let _ = self.state_tx.send(state);
                                } else {
                                    if let Some(ref sink) = self.sink {
                                        if let Ok(s) = sink.lock() {
                                            s.pause();
                                        }
                                    }
                                    if self.idle_since.is_none() {
                                        self.idle_since = Some(Instant::now());
                                    }
                                    if let Some(started) = track_started_at.take() {
                                        accumulated_position += started.elapsed();
                                    }
                                    let mut state = self.state_tx.borrow().clone();
                                    state.is_playing = false;
                                    state.position_ms = accumulated_position.as_millis() as u64;
                                    let _ = self.state_tx.send(state);
                                }
                            }
                        }
                        PlayerCommand::Stop => {
                            self.cancel_in_flight_load(true);
                            self.release_audio();
                            track_started_at = None;
                            accumulated_position = Duration::ZERO;
                            self.current_track_id = None;
                            self.current_candidate_id = None;
                            let mut state = self.state_tx.borrow().clone();
                            state.is_playing = false;
                            state.position_ms = 0;
                            let _ = self.state_tx.send(state);
                        }
                        PlayerCommand::Seek { position_ms } => {
                            info!("Получена команда перемотки (SEEK) на {} мс ({:.1} сек)", position_ms, position_ms as f64 / 1000.0);
                            let was_playing = self.pending_auto_play.map(|(_, a)| a).unwrap_or_else(|| {
                                self.sink
                                    .as_ref()
                                    .and_then(|s| s.lock().ok())
                                    .map(|s| !s.is_paused() && !s.empty())
                                    .unwrap_or_else(|| self.state_tx.borrow().is_playing)
                            });

                            let cur_track = self.state_tx.borrow().current_track.clone();
                            if let Some(ref cached) = self.current_audio_input {
                                let input_clone = cached.duplicate_at_start();
                                let cur_id = self.current_track_id;
                                let cur_cid = self.current_candidate_id.clone();
                                accumulated_position = Duration::from_millis(position_ms);
                                track_started_at = None;
                                {
                                    let mut state = self.state_tx.borrow().clone();
                                    state.position_ms = position_ms;
                                    let _ = self.state_tx.send(state);
                                }
                                self.spawn_load_job(
                                    LoadSourceKind::Cached {
                                        input: input_clone,
                                        track_id: cur_id,
                                        candidate_id: cur_cid,
                                    },
                                    position_ms,
                                    was_playing,
                                    false,
                                );
                            } else if let Some(track) = cur_track {
                                accumulated_position = Duration::from_millis(position_ms);
                                track_started_at = None;
                                {
                                    let mut state = self.state_tx.borrow().clone();
                                    state.position_ms = position_ms;
                                    let _ = self.state_tx.send(state);
                                }
                                self.spawn_load_for_meta(&track, position_ms, was_playing);
                            } else {
                                error!("Нет активного трека для перемотки");
                            }
                        }
                        PlayerCommand::SetVolume { volume } => {
                            let clamped = volume.clamp(0.0, 1.0);
                            info!("🔊 Установка громкости: {:.0}%", clamped * 100.0);
                            set_hardware_volume(clamped);
                            save_persisted_volume(clamped);
                            {
                                let mut state = self.state_tx.borrow().clone();
                                state.volume = clamped;
                                if clamped > 0.0 {
                                    state.is_muted = false;
                                }
                                let _ = self.state_tx.send(state);
                            }
                            self.apply_sink_volume();
                        }
                        PlayerCommand::SetMute { muted } => {
                            let new_muted = {
                                let mut state = self.state_tx.borrow().clone();
                                let next_mute = muted.unwrap_or(!state.is_muted);
                                state.is_muted = next_mute;
                                let hw_vol = if next_mute { 0.0 } else { state.volume };
                                set_hardware_volume(hw_vol);
                                let _ = self.state_tx.send(state);
                                next_mute
                            };
                            info!("🔇 Состояние звука (Mute): {}", new_muted);
                            self.apply_sink_volume();
                        }
                        PlayerCommand::Duck { ducked } => {
                            self.is_ducked = ducked;
                            let eff = self.effective_sink_volume();
                            info!("🔉 Приглушение музыки для Алисы (Audio Ducking): ducked={}, eff_volume={:.0}%", ducked, eff * 100.0);
                            self.apply_sink_volume();
                        }
                        PlayerCommand::StartFlow => {
                            info!("🌊 Активация режима Поток (Flow / Vibe Stream)");
                            self.is_flow_active = true;

                            let cur_id = self.state_tx.borrow().current_track.as_ref().map(|t| t.id);
                            if let Some(id) = cur_id {
                                if !self.recent_flow_ids.contains(&id) {
                                    self.recent_flow_ids.push(id);
                                }
                            }
                            accumulated_position = Duration::ZERO;
                            track_started_at = None;
                            {
                                let mut state = self.state_tx.borrow().clone();
                                state.is_playing = true;
                                state.is_flow = true;
                                let _ = self.state_tx.send(state);
                            }
                            let recent = self.recent_flow_ids.clone();
                            self.spawn_load_job(
                                LoadSourceKind::FlowNext {
                                    current_track_id: cur_id,
                                    recent_ids: recent,
                                },
                                0,
                                true,
                                true,
                            );
                        }
                        PlayerCommand::Next => {
                            info!("Команда переключения на следующий трек (Next)");
                            accumulated_position = Duration::ZERO;
                            track_started_at = None;
                            if self.is_flow_active {
                                let cur_id = self.state_tx.borrow().current_track.as_ref().map(|t| t.id);
                                if let Some(id) = cur_id {
                                    if !self.recent_flow_ids.contains(&id) {
                                        self.recent_flow_ids.push(id);
                                    }
                                }
                                let recent = self.recent_flow_ids.clone();
                                self.spawn_load_job(
                                    LoadSourceKind::FlowNext {
                                        current_track_id: cur_id,
                                        recent_ids: recent,
                                    },
                                    0,
                                    true,
                                    true,
                                );
                            } else if self.queue.is_empty() {
                                let mut state = self.state_tx.borrow().clone();
                                state.is_playing = true;
                                let _ = self.state_tx.send(state);
                                self.spawn_load_job(
                                    LoadSourceKind::FetchQueueAndPlay {
                                        shuffle: self.queue.is_shuffle(),
                                        resume_pos_ms: 0,
                                    },
                                    0,
                                    true,
                                    true,
                                );
                            } else {
                                if self.queue.is_shuffle() && self.queue.remaining() <= 2 {
                                    let ids = self.queue.track_ids();
                                    self.spawn_shuffle_refill(30, ids);
                                }
                                if let Some(next_track) = self.queue.next() {
                                    let dur_ms = next_track.duration.map(|d| (d * 1000.0) as u64).unwrap_or(0);
                                    let mut state = self.state_tx.borrow().clone();
                                    state.is_playing = true;
                                    state.position_ms = 0;
                                    state.duration_ms = dur_ms;
                                    state.current_track = Some(next_track.clone());
                                    self.sync_state_queue(&mut state);
                                    let _ = self.state_tx.send(state);
                                    self.spawn_load_for_meta(&next_track, 0, true);
                                }
                            }
                        }
                        PlayerCommand::Prev => {
                            info!("Команда переключения на предыдущий трек (Prev)");
                            accumulated_position = Duration::ZERO;
                            track_started_at = None;
                            if self.queue.is_empty() {
                                let mut state = self.state_tx.borrow().clone();
                                state.is_playing = true;
                                let _ = self.state_tx.send(state);
                                self.spawn_load_job(
                                    LoadSourceKind::FetchQueueAndPlay {
                                        shuffle: false,
                                        resume_pos_ms: 0,
                                    },
                                    0,
                                    true,
                                    true,
                                );
                            } else if let Some(prev_track) = self.queue.prev() {
                                let dur_ms = prev_track.duration.map(|d| (d * 1000.0) as u64).unwrap_or(0);
                                let mut state = self.state_tx.borrow().clone();
                                state.is_playing = true;
                                state.position_ms = 0;
                                state.duration_ms = dur_ms;
                                state.current_track = Some(prev_track.clone());
                                state.queue = self.queue.tracks();
                                let _ = self.state_tx.send(state);
                                self.spawn_load_for_meta(&prev_track, 0, true);
                            }
                        }
                        PlayerCommand::ToggleShuffle => {
                            let new_shuffle = self.queue.toggle_shuffle();
                            if new_shuffle && self.queue.remaining() < 5 {
                                let cur_id = self.state_tx.borrow().current_track.as_ref().map(|t| t.id).unwrap_or(0);
                                self.spawn_shuffle_refill(50, vec![cur_id]);
                            }
                            let mut state = self.state_tx.borrow().clone();
                            state.is_shuffle = new_shuffle;
                            self.sync_state_queue(&mut state);
                            info!("🔀 Режим перемешивания (Shuffle): {}", new_shuffle);
                            let _ = self.state_tx.send(state);
                        }
                        PlayerCommand::SetShuffle { enabled } => {
                            self.queue.set_shuffle(enabled);
                            if enabled && self.queue.remaining() < 5 {
                                let cur_id = self.state_tx.borrow().current_track.as_ref().map(|t| t.id).unwrap_or(0);
                                self.spawn_shuffle_refill(50, vec![cur_id]);
                            }
                            let mut state = self.state_tx.borrow().clone();
                            state.is_shuffle = enabled;
                            self.sync_state_queue(&mut state);
                            info!("🔀 Установлен режим перемешивания (Shuffle): {}", enabled);
                            let _ = self.state_tx.send(state);
                        }
                        PlayerCommand::SetRepeat { mode } => {
                            let mut state = self.state_tx.borrow().clone();
                            info!("🔁 Установлен режим повтора (Repeat): {}", mode);
                            state.repeat_mode = mode;
                            let _ = self.state_tx.send(state);
                        }
                        PlayerCommand::NextRepeat => {
                            let mut state = self.state_tx.borrow().clone();
                            let next_mode = match state.repeat_mode.as_str() {
                                "off" => "all",
                                "all" | "context" => "one",
                                _ => "off",
                            };
                            info!("🔁 Переключение режима повтора (Repeat): {} -> {}", state.repeat_mode, next_mode);
                            state.repeat_mode = next_mode.to_string();
                            let _ = self.state_tx.send(state);
                        }
                        PlayerCommand::SetEqualizer { raw } => {
                            let mut state = self.state_tx.borrow().clone();
                            state.equalizer = Some(raw);
                            info!("🎛 Параметры эквалайзера сохранены в состоянии колонки");
                            let _ = self.state_tx.send(state);
                        }
                        PlayerCommand::SetLimiter { mode } => {
                            let mut state = self.state_tx.borrow().clone();
                            state.limiter = mode;
                            info!("🎚 Режим лимитера обновлен: {:?}", state.limiter);
                            let _ = self.state_tx.send(state);
                        }
                    }
                }

                // Обработка результатов фоновой загрузки/декодирования треков
                Some(bg_event) = self.bg_rx.recv() => {
                    match bg_event {
                        BackgroundEvent::QueueAppend(tracks) => {
                            info!("🔀 Очередь дополнена фоново загруженными треками (+{})", tracks.len());
                            self.queue.append_tracks(tracks);
                            let mut state = self.state_tx.borrow().clone();
                            self.sync_state_queue(&mut state);
                            let _ = self.state_tx.send(state);
                        }
                        BackgroundEvent::AudioPrepared(prepared) => {
                            if prepared.gen_id != self.active_load_gen {
                                if let Some(h) = prepared.pump_task {
                                    h.abort();
                                }
                                continue;
                            }
                            self.active_load_handle = None;
                            self.active_load_cancel = None;

                            let auto_play = self
                                .pending_auto_play
                                .take()
                                .filter(|(g, _)| *g == prepared.gen_id)
                                .map(|(_, a)| a)
                                .unwrap_or(prepared.default_auto_play);

                            if let Some(tracks) = prepared.fetched_queue {
                                self.queue.set_queue(tracks, 0);
                            }

                            if let Some(ref resolved_track) = prepared.resolved_track {
                                if prepared.is_flow {
                                    self.recent_flow_ids.push(resolved_track.id);
                                    if self.recent_flow_ids.len() > 40 {
                                        self.recent_flow_ids.remove(0);
                                    }
                                    let dur_ms = resolved_track.duration.map(|d| (d * 1000.0) as u64).unwrap_or(0);
                                    let mut state = self.state_tx.borrow().clone();
                                    state.is_flow = true;
                                    state.position_ms = prepared.position_ms;
                                    state.duration_ms = dur_ms;
                                    state.current_track = Some(resolved_track.clone());
                                    state.queue = vec![resolved_track.clone()];
                                    let _ = self.state_tx.send(state);
                                } else {
                                    let dur_ms = resolved_track.duration.map(|d| (d * 1000.0) as u64).unwrap_or(0);
                                    let mut state = self.state_tx.borrow().clone();
                                    state.position_ms = prepared.position_ms;
                                    state.duration_ms = dur_ms;
                                    state.current_track = Some(resolved_track.clone());
                                    self.sync_state_queue(&mut state);
                                    let _ = self.state_tx.send(state);
                                }
                            }

                            match prepared.buffered_source {
                                Ok(buffered) => {
                                    if let Some(input) = prepared.audio_input {
                                        self.current_audio_input = Some(input);
                                    }
                                    if let Some(pump) = prepared.pump_task {
                                        if let Some(old_cancel) = self.current_stream_cancel.take() {
                                            old_cancel.store(true, Ordering::Relaxed);
                                        }
                                        if let Some(old_pump) = self.active_pump_task.take() {
                                            old_pump.abort();
                                        }
                                        self.current_stream_cancel = prepared.stream_cancel;
                                        self.active_pump_task = Some(pump);
                                    }
                                    self.current_track_id = prepared.track_id;
                                    self.current_candidate_id = prepared.candidate_id;

                                    match self.start_prepared_source(buffered, auto_play) {
                                        Ok(()) => {
                                            accumulated_position = Duration::from_millis(prepared.position_ms);
                                            track_started_at = if auto_play { Some(Instant::now()) } else { None };
                                            let mut state = self.state_tx.borrow().clone();
                                            state.is_playing = auto_play;
                                            state.position_ms = prepared.position_ms;
                                            let _ = self.state_tx.send(state);
                                        }
                                        Err(e) => {
                                            error!("❌ Ошибка инициализации Sink: {:#}", e);
                                            track_started_at = None;
                                            self.idle_since = Some(Instant::now());
                                            let mut state = self.state_tx.borrow().clone();
                                            state.is_playing = false;
                                            let _ = self.state_tx.send(state);
                                        }
                                    }
                                }
                                Err(e) => {
                                    error!("❌ Ошибка загрузки/декодирования трека: {:#}", e);
                                    if let Some(pump) = prepared.pump_task {
                                        pump.abort();
                                    }
                                    track_started_at = None;
                                    self.idle_since = Some(Instant::now());
                                    let mut state = self.state_tx.borrow().clone();
                                    state.is_playing = false;
                                    let _ = self.state_tx.send(state);
                                }
                            }
                        }
                    }
                }

                // Таймер обновления текущей позиции воспроизведения, автоперехода и детекции AUX Jack
                _ = progress_ticker.tick() => {
                    // Периодическая проверка подключения кабеля 3.5мм (раз в 1.5 секунды) без блокировки event loop
                    jack_check_counter = (jack_check_counter + 1) % 3;
                    if jack_check_counter == 0 {
                        spawn_sync_hardware_routing(self.jack_state.clone(), self.config.audio_routing.clone());
                    }

                    // Если плеер на паузе более 15 секунд или трек завершился — освобождаем аудиоустройство для сна (0% CPU)
                    if let Some(idle_at) = self.idle_since {
                        if idle_at.elapsed() > Duration::from_secs(15)
                            && !self.state_tx.borrow().is_playing
                            && self.active_load_handle.is_none()
                        {
                            self.release_audio();
                        }
                    }

                    let is_empty;
                    let is_paused;
                    if let Some(ref sink) = self.sink {
                        if let Ok(s) = sink.lock() {
                            is_empty = s.empty();
                            is_paused = s.is_paused();
                        } else {
                            continue;
                        }
                    } else {
                        is_empty = true;
                        is_paused = false;
                    }

                    // Защита от ложного срабатывания empty() в первые 2 секунды после запуска трека и во время фоновой загрузки
                    let just_started = track_started_at
                        .map(|t| t.elapsed() < Duration::from_secs(2))
                        .unwrap_or(false);

                    if is_empty && !just_started && self.active_load_handle.is_none() {
                        let mut state = self.state_tx.borrow().clone();
                        if state.is_playing {
                            let repeat = state.repeat_mode.as_str().to_string();
                            if repeat == "one" || repeat == "track" {
                                if let Some(cur) = state.current_track.clone() {
                                    info!("🔁 Повтор текущего трека: '{}'", cur.title);
                                    let dur_ms = cur.duration.map(|d| (d * 1000.0) as u64).unwrap_or(0);
                                    accumulated_position = Duration::ZERO;
                                    track_started_at = None;
                                    state.position_ms = 0;
                                    state.duration_ms = dur_ms;
                                    let _ = self.state_tx.send(state);
                                    self.spawn_load_for_meta(&cur, 0, true);
                                    continue;
                                }
                            }

                            // Автоматический переход к следующему треку в бесконечном Потоке (Flow)
                            if self.is_flow_active {
                                let cur_id = state.current_track.as_ref().map(|t| t.id);
                                if let Some(id) = cur_id {
                                    if !self.recent_flow_ids.contains(&id) {
                                        self.recent_flow_ids.push(id);
                                    }
                                }
                                accumulated_position = Duration::ZERO;
                                track_started_at = None;
                                let recent = self.recent_flow_ids.clone();
                                self.spawn_load_job(
                                    LoadSourceKind::FlowNext {
                                        current_track_id: cur_id,
                                        recent_ids: recent,
                                    },
                                    0,
                                    true,
                                    true,
                                );
                                continue;
                            }

                            // Если включен режим Shuffle и очередь заканчивается — подгружаем новые треки в фоне
                            if self.queue.is_shuffle() && self.queue.remaining() <= 2 {
                                let ids = self.queue.track_ids();
                                self.spawn_shuffle_refill(30, ids);
                            }

                            // Трек завершился: при repeat == "off" не перематываемся на первый трек после конца очереди
                            let should_wrap = repeat != "off";
                            if let Some(next_track) = self.queue.next_with_repeat(should_wrap) {
                                info!("Автовоспроизведение следующего трека: '{}'", next_track.title);
                                let dur_ms = next_track.duration.map(|d| (d * 1000.0) as u64).unwrap_or(0);
                                accumulated_position = Duration::ZERO;
                                track_started_at = None;
                                state.is_playing = true;
                                state.position_ms = 0;
                                state.duration_ms = dur_ms;
                                state.current_track = Some(next_track.clone());
                                state.queue = self.queue.tracks();
                                let _ = self.state_tx.send(state);
                                self.spawn_load_for_meta(&next_track, 0, true);
                                continue;
                            }

                            state.is_playing = false;
                            state.position_ms = 0;
                            track_started_at = None;
                            accumulated_position = Duration::ZERO;
                            if self.idle_since.is_none() {
                                self.idle_since = Some(Instant::now());
                            }
                            let _ = self.state_tx.send(state);
                        }
                    } else if !is_empty && !is_paused && self.state_tx.borrow().is_playing {
                        let current_pos = accumulated_position + track_started_at.map_or(Duration::ZERO, |t| t.elapsed());
                        let mut state = self.state_tx.borrow().clone();
                        state.position_ms = current_pos.as_millis() as u64;
                        let _ = self.state_tx.send(state);
                    }
                }
            }
        }
    }
}
