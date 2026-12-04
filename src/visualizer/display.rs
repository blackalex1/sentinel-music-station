use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tracing::info;

use crate::connect::protocol::PlayerState;
use crate::visualizer::led_clock::{DisplayFrame, LedHardwareDriver, TrackAnimStyle};
use crate::visualizer::led_matrix::LedMatrixController;
use crate::visualizer::led_ring::{volume_to_color, LedRingDriver};
use crate::visualizer::SpectrumAnalyzer;

const EQUALIZER_INTRO_DURATION: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
enum RingCommand {
    Colors([(u8, u8, u8); 6]),
    Solid(u8, u8, u8),
    Off,
}

#[derive(Default)]
struct HardwareMailbox {
    invalidate_clock: bool,
    invalidate_ring: bool,
    clock: Option<(DisplayFrame, u8, bool)>,
    ring: Option<RingCommand>,
    matrix_bands: Option<Vec<f32>>,
    matrix_off: bool,
    shutdown: bool,
}

struct HardwareLedWorker {
    shared: Arc<(Mutex<HardwareMailbox>, Condvar)>,
}

impl HardwareLedWorker {
    fn spawn(led_matrix_path: Option<String>) -> Self {
        let shared = Arc::new((Mutex::new(HardwareMailbox::default()), Condvar::new()));
        let worker_shared = Arc::clone(&shared);

        let _ = std::thread::Builder::new()
            .name("sentinel-led-hw".to_string())
            .spawn(move || {
                let mut clock_driver = LedHardwareDriver::new();
                let mut ring_driver = LedRingDriver::new();
                let mut matrix_driver = LedMatrixController::new(led_matrix_path, 24, 8);
                let (lock, cv) = &*worker_shared;

                loop {
                    let batch = {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        while !guard.shutdown
                            && !guard.invalidate_clock
                            && !guard.invalidate_ring
                            && guard.clock.is_none()
                            && guard.ring.is_none()
                            && guard.matrix_bands.is_none()
                            && !guard.matrix_off
                        {
                            guard = match cv.wait(guard) {
                                Ok(g) => g,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                        }
                        if guard.shutdown {
                            return;
                        }
                        std::mem::take(&mut *guard)
                    };

                    if batch.invalidate_clock {
                        clock_driver.invalidate();
                    }
                    if batch.invalidate_ring {
                        ring_driver.invalidate();
                    }
                    if let Some((frame, brightness, force)) = batch.clock {
                        if force {
                            clock_driver.force_render(&frame, brightness);
                        } else {
                            clock_driver.render(&frame, brightness);
                        }
                    }
                    if let Some(ring_cmd) = batch.ring {
                        match ring_cmd {
                            RingCommand::Colors(c) => ring_driver.set_colors(&c),
                            RingCommand::Solid(r, g, b) => ring_driver.set_solid(r, g, b),
                            RingCommand::Off => ring_driver.turn_off(),
                        }
                    }
                    if let Some(bands) = batch.matrix_bands {
                        matrix_driver.render_frame(&bands);
                    } else if batch.matrix_off && matrix_driver.is_configured() {
                        matrix_driver.turn_off();
                    }
                }
            });

        Self { shared }
    }

    fn submit(&self, update: impl FnOnce(&mut HardwareMailbox)) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            update(&mut guard);
            cv.notify_one();
        }
    }
}

impl Drop for HardwareLedWorker {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            guard.shutdown = true;
            cv.notify_all();
        }
    }
}

/// Команды управления отображением на экране и подсветке Станции
#[derive(Debug, Clone, Copy)]
pub enum DisplayCommand {
    NextTrack,
    PrevTrack,
    Volume(f32),
    Pause,
    Play,
    Standby,
    Active,
    ActiveQuiet,
    Flow,
    PassThrough,
    PassThroughResume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTrackStyle {
    Curtain,
    Tape,
    Slot,
    Chevron,
}

enum TrackAnimation {
    Next { start: Instant, style: ActiveTrackStyle },
    Prev { start: Instant, style: ActiveTrackStyle },
}

#[derive(Debug, Clone, Copy)]
enum TransitionSequence {
    Activation(Instant),
    Deactivation(Instant),
    Flow(Instant),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EqualizerMode {
    Always,
    Intro,
    Off,
}

impl EqualizerMode {
    pub fn from_str_opt(s: &str) -> Self {
        match s.to_lowercase().trim() {
            "intro" => EqualizerMode::Intro,
            "off" | "false" | "none" => EqualizerMode::Off,
            _ => EqualizerMode::Always,
        }
    }
}

/// Менеджер экрана и кольца подсветки Яндекс Станции Мини 2:
/// - Эквалайзер частот (спектр FFT) во время воспроизведения на фронтальном экране
/// - Значок паузы || при постановке на паузу
/// - Индикация текущего уровня громкости (например " 70 ") на экране
/// - Аппаратная подсветка верхней кнопки (RGB-кольцо) цветом громкости (зеленый -> желтый -> оранжевый -> красный)
/// - Анимация перелистывания трека (шторка, бобины, барабан, шевроны, рандом)
/// - Цифровые часы HH:MM в режиме ожидания
pub struct DisplayManager {
    sample_buffer: Arc<Mutex<Vec<f32>>>,
    state_rx: watch::Receiver<PlayerState>,
    cmd_rx: mpsc::Receiver<DisplayCommand>,
    brightness: u8,
    timezone_offset_hours: i32,
    is_active_rx: watch::Receiver<bool>,
    track_style: TrackAnimStyle,
    equalizer_mode: EqualizerMode,
    led_matrix_path: Option<String>,
    random_counter: usize,
}

impl DisplayManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        sample_buffer: Arc<Mutex<Vec<f32>>>,
        state_rx: watch::Receiver<PlayerState>,
        cmd_rx: mpsc::Receiver<DisplayCommand>,
        brightness: u8,
        timezone_offset_hours: i32,
        is_active_rx: watch::Receiver<bool>,
        track_style: TrackAnimStyle,
        equalizer_mode: EqualizerMode,
    ) -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as usize;
        Self {
            sample_buffer,
            state_rx,
            cmd_rx,
            brightness,
            timezone_offset_hours,
            is_active_rx,
            track_style,
            equalizer_mode,
            led_matrix_path: None,
            random_counter: seed % 4,
        }
    }

    pub fn with_led_matrix_path(mut self, led_matrix_path: Option<String>) -> Self {
        self.led_matrix_path = led_matrix_path;
        self
    }

    fn pick_track_style(&mut self) -> ActiveTrackStyle {
        match self.track_style {
            TrackAnimStyle::Curtain => ActiveTrackStyle::Curtain,
            TrackAnimStyle::Tape => ActiveTrackStyle::Tape,
            TrackAnimStyle::Slot => ActiveTrackStyle::Slot,
            TrackAnimStyle::Chevron => ActiveTrackStyle::Chevron,
            TrackAnimStyle::Random => {
                let choice = self.random_counter % 4;
                self.random_counter = self.random_counter.wrapping_add(1);
                match choice {
                    0 => ActiveTrackStyle::Curtain,
                    1 => ActiveTrackStyle::Tape,
                    2 => ActiveTrackStyle::Slot,
                    _ => ActiveTrackStyle::Chevron,
                }
            }
        }
    }

    /// Запуск цикла отрисовки экрана и кольца подсветки (~30 FPS)
    pub async fn run_loop(mut self) {
        info!("📺 Запуск менеджера экрана и подсветки кнопки Станции Мини 2 (30 FPS, стиль треков: {:?})", self.track_style);

        let has_led_matrix = self.led_matrix_path.is_some();
        let led_worker = HardwareLedWorker::spawn(self.led_matrix_path.clone());
        let mut analyzer = SpectrumAnalyzer::new(1024, 4);
        let mut matrix_analyzer = has_led_matrix.then(|| SpectrumAnalyzer::new(1024, 24));

        let mut ticker = tokio::time::interval(Duration::from_millis(33)); // ~30 кадров/сек

        let mut transition_seq: Option<TransitionSequence> = None;
        let mut volume_overlay: Option<(u32, Instant)> = None;
        let mut volume_ring: Option<((u8, u8, u8), Instant)> = None;
        let mut track_anim: Option<TrackAnimation> = None;
        let mut last_track_id: Option<i64> = None;
        let mut last_volume: f32 = self.state_rx.borrow().volume;
        let mut last_is_playing = self.state_rx.borrow().is_playing;
        let mut last_is_flow = self.state_rx.borrow().is_flow;
        let mut paused_at: Option<Instant> = None;
        let mut action_ring_flash: Option<((u8, u8, u8), Instant)> = None;
        let mut equalizer_until: Option<Instant> = if last_is_playing {
            Some(Instant::now() + EQUALIZER_INTRO_DURATION)
        } else {
            None
        };
        let mut showing_equalizer = false;
        let mut frame_count: u32 = 0;
        let mut is_passthrough = false;

        loop {
            ticker.tick().await;

            let mut pending_invalidate_clock = false;
            let mut pending_invalidate_ring = false;
            let mut pending_clock: Option<(DisplayFrame, u8, bool)> = None;
            let mut pending_ring: Option<RingCommand> = None;
            let mut pending_matrix_bands: Option<Vec<f32>> = None;

            let is_active = *self.is_active_rx.borrow();

            // 1. Обработка прямых команд индикации (при активной Алисе passthrough сохраняется!)
            while let Ok(cmd) = self.cmd_rx.try_recv() {
                match cmd {
                    DisplayCommand::Volume(vol) => {
                        last_volume = vol;
                        if is_active && !is_passthrough {
                            pending_invalidate_clock = true;
                            let pct = (vol.clamp(0.0, 1.0) * 100.0).round() as u32;
                            let until = Instant::now() + Duration::from_millis(1800);
                            volume_overlay = Some((pct, until));
                            volume_ring = Some((volume_to_color(vol), until));
                        }
                    }
                    DisplayCommand::NextTrack => {
                        if is_active && !is_passthrough {
                            pending_invalidate_clock = true;
                            let style = self.pick_track_style();
                            track_anim = Some(TrackAnimation::Next { start: Instant::now(), style });
                        }
                    }
                    DisplayCommand::PrevTrack => {
                        if is_active && !is_passthrough {
                            pending_invalidate_clock = true;
                            let style = self.pick_track_style();
                            track_anim = Some(TrackAnimation::Prev { start: Instant::now(), style });
                        }
                    }
                    DisplayCommand::Pause => {
                        paused_at = Some(Instant::now());
                        equalizer_until = None;
                        if is_active && !is_passthrough {
                            pending_invalidate_clock = true;
                            action_ring_flash = Some(((0xE8, 0x00, 0xF3), Instant::now()));
                        }
                    }
                    DisplayCommand::Play => {
                        paused_at = None;
                        equalizer_until = Some(Instant::now() + EQUALIZER_INTRO_DURATION);
                        if is_active && !is_passthrough {
                            pending_invalidate_clock = true;
                            action_ring_flash = Some(((0x00, 0xEE, 0x80), Instant::now()));
                        }
                    }
                    DisplayCommand::Standby => {
                        is_passthrough = false;
                        pending_invalidate_clock = true;
                        transition_seq = Some(TransitionSequence::Deactivation(Instant::now()));
                        Self::play_feedback_sound("/data/opt/sentinel-station/sounds/alice_return.wav");
                    }
                    DisplayCommand::Active => {
                        is_passthrough = false;
                        pending_invalidate_clock = true;
                        transition_seq = Some(TransitionSequence::Activation(Instant::now()));
                        Self::play_feedback_sound("/data/opt/sentinel-station/sounds/sentinel_online.wav");
                    }
                    DisplayCommand::ActiveQuiet => {
                        is_passthrough = false;
                        pending_invalidate_clock = true;
                        transition_seq = Some(TransitionSequence::Activation(Instant::now()));
                    }
                    DisplayCommand::Flow => {
                        if is_active && !is_passthrough {
                            pending_invalidate_clock = true;
                            transition_seq = Some(TransitionSequence::Flow(Instant::now()));
                        }
                    }
                    DisplayCommand::PassThrough => {
                        is_passthrough = true;
                        transition_seq = None;
                        pending_invalidate_clock = true;
                        pending_invalidate_ring = true;
                    }
                    DisplayCommand::PassThroughResume => {
                        is_passthrough = false;
                        transition_seq = None;
                        pending_invalidate_clock = true;
                        pending_invalidate_ring = true;
                    }
                }
            }

            // 2. Отслеживание изменений состояния плеера
            let state = self.state_rx.borrow().clone();

            if state.is_flow && !last_is_flow && is_active && !is_passthrough {
                pending_invalidate_clock = true;
                transition_seq = Some(TransitionSequence::Flow(Instant::now()));
            }
            last_is_flow = state.is_flow;

            if state.is_playing != last_is_playing {
                if state.is_playing {
                    equalizer_until = Some(Instant::now() + EQUALIZER_INTRO_DURATION);
                    paused_at = None;
                    if is_active && !is_passthrough {
                        pending_invalidate_clock = true;
                        action_ring_flash = Some(((0x00, 0xEE, 0x80), Instant::now()));
                    }
                } else {
                    equalizer_until = None;
                    paused_at = Some(Instant::now());
                    if is_active && !is_passthrough {
                        pending_invalidate_clock = true;
                        action_ring_flash = Some(((0xE8, 0x00, 0xF3), Instant::now()));
                    }
                }
                last_is_playing = state.is_playing;
            }

            // Детекция изменения громкости (например, через слайдер в веб-интерфейсе или телефоне)
            if (state.volume - last_volume).abs() > 0.02 && volume_overlay.is_none() {
                last_volume = state.volume;
                if is_active && !is_passthrough {
                    pending_invalidate_clock = true;
                    let pct = (state.volume.clamp(0.0, 1.0) * 100.0).round() as u32;
                    let until = Instant::now() + Duration::from_millis(1800);
                    volume_overlay = Some((pct, until));
                    volume_ring = Some((volume_to_color(state.volume), until));
                }
            }

            // Детекция автоматической смены трека в очереди (эквалайзер режима "intro" = 10 сек)
            let current_track_id = state.current_track.as_ref().map(|t| t.id);
            if current_track_id != last_track_id {
                if last_track_id.is_some() && track_anim.is_none() && is_active && !is_passthrough {
                    pending_invalidate_clock = true;
                    let style = self.pick_track_style();
                    track_anim = Some(TrackAnimation::Next { start: Instant::now(), style });
                }
                if state.is_playing {
                    equalizer_until = Some(Instant::now() + EQUALIZER_INTRO_DURATION);
                }
                last_track_id = current_track_id;
            }

            // Обновление таймера паузы
            if !state.is_playing && paused_at.is_none() {
                if is_active && !is_passthrough {
                    pending_invalidate_clock = true;
                }
                paused_at = Some(Instant::now());
            } else if state.is_playing {
                paused_at = None;
            }

            // 3. Выбор кадра для отрисовки часов в зависимости от приоритета
            let is_active = *self.is_active_rx.borrow();
            let mut skip_render = false;
            let mut frame = DisplayFrame::default();
            let mut is_animating_track = false;
            let mut is_in_transition = false;

            if is_passthrough {
                skip_render = true;
            } else if let Some(trans) = transition_seq {
                match trans {
                    TransitionSequence::Activation(start) => {
                        let elapsed_ms = start.elapsed().as_millis();
                        if elapsed_ms < 1430 {
                            let step = ((elapsed_ms / 130) as usize).min(10);
                            frame = DisplayFrame::marquee("   SENTINEL   ", step);
                            is_in_transition = true;
                        } else if elapsed_ms < 3750 {
                            let eyes_ms = elapsed_ms - 1430;
                            frame = if eyes_ms < 520 {
                                DisplayFrame::open_eyes()
                            } else if eyes_ms < 670 {
                                DisplayFrame::blink_eyes()
                            } else if eyes_ms < 1070 {
                                DisplayFrame::look_left()
                            } else if eyes_ms < 1470 {
                                DisplayFrame::look_right()
                            } else if eyes_ms < 1820 {
                                DisplayFrame::wink_eyes()
                            } else {
                                DisplayFrame::happy_eyes()
                            };
                            is_in_transition = true;
                        } else {
                            transition_seq = None;
                            pending_invalidate_clock = true;
                        }
                    }
                    TransitionSequence::Deactivation(start) => {
                        let elapsed_ms = start.elapsed().as_millis();
                        if elapsed_ms < 1600 {
                            let stage = ((elapsed_ms / 400) as usize).min(3);
                            frame = DisplayFrame::sleepy_eyes(stage);
                            is_in_transition = true;
                        } else if elapsed_ms < 2720 {
                            let alice_ms = elapsed_ms - 1600;
                            let step = ((alice_ms / 140) as usize).min(7);
                            frame = DisplayFrame::marquee("   ALICE   ", step);
                            is_in_transition = true;
                        } else {
                            transition_seq = None;
                            pending_ring = Some(RingCommand::Off);
                            pending_invalidate_clock = true;
                            skip_render = true;

                            let clock_frame = Self::render_clock_frame(self.timezone_offset_hours);
                            pending_clock = Some((clock_frame, 170, true));
                        }
                    }
                    TransitionSequence::Flow(start) => {
                        let elapsed_ms = start.elapsed().as_millis();
                        if elapsed_ms < 1800 {
                            frame = DisplayFrame::text("FLOW");
                            is_in_transition = true;
                        } else {
                            transition_seq = None;
                            pending_ring = Some(RingCommand::Off);
                            pending_invalidate_clock = true;
                        }
                    }
                }
            }

            if !is_in_transition {
                if !is_active {
                    skip_render = true;
                } else {
                // Приоритет 1: Анимация переключения трека (Next/Prev) ~350 мс
                if let Some(anim) = &track_anim {
                    match anim {
                        TrackAnimation::Next { start, style } => {
                            let elapsed_ms = start.elapsed().as_millis();
                            let (step, max_steps) = match style {
                                ActiveTrackStyle::Curtain => ((elapsed_ms / 45) as usize, 8),
                                ActiveTrackStyle::Tape => ((elapsed_ms / 45) as usize, 8),
                                ActiveTrackStyle::Slot => ((elapsed_ms / 45) as usize, 8),
                                ActiveTrackStyle::Chevron => ((elapsed_ms / 60) as usize, 6),
                            };
                            if step < max_steps {
                                frame = match style {
                                    ActiveTrackStyle::Curtain => DisplayFrame::curtain_track(step, true),
                                    ActiveTrackStyle::Tape => DisplayFrame::tape_track(step, true),
                                    ActiveTrackStyle::Slot => DisplayFrame::slot_track(step, true),
                                    ActiveTrackStyle::Chevron => DisplayFrame::chevron_track(step, true),
                                };
                                is_animating_track = true;
                            }
                        }
                        TrackAnimation::Prev { start, style } => {
                            let elapsed_ms = start.elapsed().as_millis();
                            let (step, max_steps) = match style {
                                ActiveTrackStyle::Curtain => ((elapsed_ms / 45) as usize, 8),
                                ActiveTrackStyle::Tape => ((elapsed_ms / 45) as usize, 8),
                                ActiveTrackStyle::Slot => ((elapsed_ms / 45) as usize, 8),
                                ActiveTrackStyle::Chevron => ((elapsed_ms / 60) as usize, 6),
                            };
                            if step < max_steps {
                                frame = match style {
                                    ActiveTrackStyle::Curtain => DisplayFrame::curtain_track(step, false),
                                    ActiveTrackStyle::Tape => DisplayFrame::tape_track(step, false),
                                    ActiveTrackStyle::Slot => DisplayFrame::slot_track(step, false),
                                    ActiveTrackStyle::Chevron => DisplayFrame::chevron_track(step, false),
                                };
                                is_animating_track = true;
                            }
                        }
                    }
                }
                if !is_animating_track && track_anim.is_some() {
                    pending_invalidate_clock = true;
                    track_anim = None;
                }

                // Приоритет 2: Оверлей громкости (1.8 сек после нажатия + / -)
                let mut is_showing_volume = false;
                if !is_animating_track {
                    if let Some((vol_pct, until)) = volume_overlay {
                        if Instant::now() < until {
                            frame = DisplayFrame::volume(vol_pct);
                            is_showing_volume = true;
                        } else {
                            pending_invalidate_clock = true;
                            volume_overlay = None;
                        }
                    }
                }

                // Приоритет 3: Воспроизведение трека -> Эквалайзер частот или Часы
                if !is_animating_track && !is_showing_volume {
                    let should_show_equalizer = if !state.is_playing {
                        false
                    } else {
                        match self.equalizer_mode {
                            EqualizerMode::Always => true,
                            EqualizerMode::Intro => equalizer_until.map(|u| Instant::now() < u).unwrap_or(false),
                            EqualizerMode::Off => false,
                        }
                    };

                    if should_show_equalizer != showing_equalizer {
                        pending_invalidate_clock = true;
                        showing_equalizer = should_show_equalizer;
                    }

                    let need_samples = should_show_equalizer || (state.is_playing && matrix_analyzer.is_some());
                    let samples = if need_samples {
                        self.sample_buffer.lock().map(|b| b.clone()).unwrap_or_default()
                    } else {
                        Vec::new()
                    };

                    if let Some(ref mut mat) = matrix_analyzer {
                        if state.is_playing && !is_passthrough {
                            pending_matrix_bands = Some(mat.compute(&samples));
                        }
                    }

                    if should_show_equalizer {
                        let bands = analyzer.compute(&samples);
                        frame = DisplayFrame::spectrum(&bands);
                    } else if !state.is_playing {
                        let pause_duration = paused_at.map(|t| t.elapsed()).unwrap_or(Duration::ZERO);
                        if pause_duration < Duration::from_millis(2500) {
                            frame = DisplayFrame::pause();
                        } else {
                            frame = Self::render_clock_frame(self.timezone_offset_hours);
                        }
                    } else {
                        frame = Self::render_clock_frame(self.timezone_offset_hours);
                    }
                }
            }
        }

            frame_count = frame_count.wrapping_add(1);

            // 4. Планирование отрисовки кадра на фронтальный LED-экран
            if !skip_render {
                #[allow(clippy::manual_is_multiple_of)]
                let force = is_in_transition || showing_equalizer || (frame_count % 60 == 0);
                pending_clock = Some((frame, self.brightness, force));
            }

            // 5. Планирование подсветки кнопки (RGB-кольцо)
            let now = Instant::now();
            if is_passthrough {
                // В режиме уступки экрана Алисе (PassThrough) не вмешиваемся в работу кольца подсветки
            } else if is_in_transition {
                if let Some(trans) = transition_seq {
                    match trans {
                        TransitionSequence::Activation(start) => {
                            let elapsed_ms = start.elapsed().as_millis();
                            if elapsed_ms < 1430 {
                                let phase = ((elapsed_ms / 60) % 6) as usize;
                                let mut ring_colors = [(0u8, 0u8, 0u8); 6];
                                ring_colors[phase] = (0x00, 0xC8, 0xFF);
                                ring_colors[(phase + 1) % 6] = (0xDC, 0x01, 0xEF);
                                let trail = (phase + 5) % 6;
                                ring_colors[trail] = (0x00, 0x30, 0x50);
                                pending_ring = Some(RingCommand::Colors(ring_colors));
                            } else if elapsed_ms < 3750 {
                                let eyes_ms = elapsed_ms - 1430;
                                pending_ring = Some(if eyes_ms < 520 {
                                    RingCommand::Solid(0, 150, 240)
                                } else if eyes_ms < 670 {
                                    RingCommand::Solid(0, 30, 60)
                                } else if eyes_ms < 1070 {
                                    RingCommand::Colors([
                                        (0, 180, 220),
                                        (0, 0, 0),
                                        (0, 0, 0),
                                        (0, 0, 0),
                                        (0, 180, 220),
                                        (0, 180, 220),
                                    ])
                                } else if eyes_ms < 1470 {
                                    RingCommand::Colors([
                                        (0, 0, 0),
                                        (0, 180, 220),
                                        (0, 180, 220),
                                        (0, 180, 220),
                                        (0, 0, 0),
                                        (0, 0, 0),
                                    ])
                                } else if eyes_ms < 1820 {
                                    RingCommand::Solid(255, 190, 40)
                                } else {
                                    RingCommand::Solid(0, 255, 120)
                                });
                            }
                        }
                        TransitionSequence::Deactivation(start) => {
                            let elapsed_ms = start.elapsed().as_millis();
                            if elapsed_ms < 1600 {
                                let stage = ((elapsed_ms / 400) as usize).min(3);
                                pending_ring = Some(match stage {
                                    0 => RingCommand::Solid(255, 120, 0),
                                    1 => RingCommand::Solid(160, 60, 0),
                                    2 => RingCommand::Solid(70, 20, 0),
                                    _ => RingCommand::Solid(20, 5, 0),
                                });
                            } else if elapsed_ms < 2720 {
                                let alice_ms = elapsed_ms - 1600;
                                let phase = ((alice_ms / 60) % 6) as usize;
                                let mut ring_colors = [(0u8, 0u8, 0u8); 6];
                                ring_colors[phase] = (0x9E, 0x00, 0xFF);
                                ring_colors[(phase + 1) % 6] = (0x50, 0x00, 0x90);
                                pending_ring = Some(RingCommand::Colors(ring_colors));
                            }
                        }
                        TransitionSequence::Flow(start) => {
                            let elapsed_ms = start.elapsed().as_millis();
                            if elapsed_ms < 1800 {
                                let phase = ((elapsed_ms / 80) % 6) as usize;
                                let mut ring_colors = [(0u8, 0u8, 0u8); 6];
                                ring_colors[phase] = (0x00, 0xF5, 0xD4);
                                ring_colors[(phase + 1) % 6] = (0x00, 0xEE, 0x80);
                                ring_colors[(phase + 5) % 6] = (0x00, 0x50, 0x40);
                                pending_ring = Some(RingCommand::Colors(ring_colors));
                            }
                        }
                    }
                }
            } else if skip_render && volume_ring.is_none() {
                pending_ring = Some(RingCommand::Off);
            } else if is_animating_track {
                if let Some(anim) = &track_anim {
                    let (elapsed_ms, is_next, style) = match anim {
                        TrackAnimation::Next { start, style } => (start.elapsed().as_millis(), true, *style),
                        TrackAnimation::Prev { start, style } => (start.elapsed().as_millis(), false, *style),
                    };
                    match style {
                        ActiveTrackStyle::Curtain => {
                            let head = if is_next { ((elapsed_ms / 50) % 6) as usize } else { ((6 - ((elapsed_ms / 50) % 6)) % 6) as usize };
                            let mut ring_colors = [(0u8, 0u8, 0u8); 6];
                            let color = if is_next { (0xDC, 0x01, 0xEF) } else { (0x00, 0xC8, 0xFF) };
                            ring_colors[head] = color;
                            let trail = if is_next { (head + 5) % 6 } else { (head + 1) % 6 };
                            ring_colors[trail] = (color.0 / 4, color.1 / 4, color.2 / 4);
                            pending_ring = Some(RingCommand::Colors(ring_colors));
                        }
                        ActiveTrackStyle::Tape => {
                            let head = if is_next { ((elapsed_ms / 35) % 6) as usize } else { ((6 - ((elapsed_ms / 35) % 6)) % 6) as usize };
                            let mut ring_colors = [(0u8, 0u8, 0u8); 6];
                            ring_colors[head] = (255, 180, 0);
                            ring_colors[(head + 3) % 6] = (180, 0, 255);
                            pending_ring = Some(RingCommand::Colors(ring_colors));
                        }
                        ActiveTrackStyle::Slot => {
                            let phase = ((elapsed_ms / 60) % 6) as usize;
                            let mut ring_colors = [(0u8, 0u8, 0u8); 6];
                            for color_slot in ring_colors.iter_mut().take(phase.min(5) + 1) {
                                *color_slot = if is_next { (0, 220, 180) } else { (255, 100, 0) };
                            }
                            pending_ring = Some(RingCommand::Colors(ring_colors));
                        }
                        ActiveTrackStyle::Chevron => {
                            let head = if is_next { ((elapsed_ms / 60) % 6) as usize } else { ((6 - ((elapsed_ms / 60) % 6)) % 6) as usize };
                            let mut ring_colors = [(0u8, 0u8, 0u8); 6];
                            ring_colors[head] = (0xDC, 0x01, 0xEF);
                            let trail = if is_next { (head + 5) % 6 } else { (head + 1) % 6 };
                            ring_colors[trail] = (0x30, 0x00, 0x40);
                            pending_ring = Some(RingCommand::Colors(ring_colors));
                        }
                    }
                }
            } else if let Some(((r, g, b), until)) = volume_ring {
                if now < until {
                    pending_ring = Some(RingCommand::Solid(r, g, b));
                } else if now < until + Duration::from_millis(400) {
                    let fade = 1.0 - (now - until).as_secs_f32() / 0.4;
                    let fr = (r as f32 * fade) as u8;
                    let fg = (g as f32 * fade) as u8;
                    let fb = (b as f32 * fade) as u8;
                    pending_ring = Some(RingCommand::Solid(fr, fg, fb));
                } else {
                    volume_ring = None;
                    pending_ring = Some(RingCommand::Off);
                }
            } else if let Some(((r, g, b), start)) = action_ring_flash {
                let elapsed = start.elapsed().as_millis();
                if elapsed < 450 {
                    let fade = 1.0 - (elapsed as f32 / 450.0);
                    let fr = (r as f32 * fade) as u8;
                    let fg = (g as f32 * fade) as u8;
                    let fb = (b as f32 * fade) as u8;
                    pending_ring = Some(RingCommand::Solid(fr, fg, fb));
                } else {
                    action_ring_flash = None;
                    pending_ring = Some(RingCommand::Off);
                }
            } else {
                pending_ring = Some(RingCommand::Off);
            }

            let turn_off_matrix = has_led_matrix && !is_passthrough && (!state.is_playing || skip_render);
            if pending_invalidate_clock
                || pending_invalidate_ring
                || pending_clock.is_some()
                || pending_ring.is_some()
                || pending_matrix_bands.is_some()
                || turn_off_matrix
            {
                led_worker.submit(|mb| {
                    mb.invalidate_clock |= pending_invalidate_clock;
                    mb.invalidate_ring |= pending_invalidate_ring;
                    if pending_clock.is_some() {
                        mb.clock = pending_clock;
                        mb.matrix_off = false;
                    }
                    if pending_ring.is_some() {
                        mb.ring = pending_ring;
                    }
                    if pending_matrix_bands.is_some() {
                        mb.matrix_bands = pending_matrix_bands;
                        mb.matrix_off = false;
                    } else if turn_off_matrix {
                        mb.matrix_off = true;
                    }
                });
            }
        }
    }

    /// Формирование кадра цифровых часов с мигающим секундным двоеточием
    pub fn render_clock_frame(timezone_offset_hours: i32) -> DisplayFrame {
        let total_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
            + (timezone_offset_hours as i64 * 3600);
        let total_mins = total_secs.div_euclid(60);
        let hours = total_mins.div_euclid(60).rem_euclid(24) as u32;
        let minutes = total_mins.rem_euclid(60) as u32;
        let colon = total_secs.rem_euclid(2) == 0;
        DisplayFrame::clock(hours, minutes, colon)
    }

    /// Асинхронное воспроизведение звукового файла обратной связи через aplay в параллель с анимацией
    fn play_feedback_sound(sound_path: &'static str) {
        if std::path::Path::new(sound_path).exists() {
            tokio::spawn(async move {
                let _ = tokio::process::Command::new("aplay")
                    .arg("-D")
                    .arg("default")
                    .arg(sound_path)
                    .status()
                    .await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render_clock_frame_handles_negative_and_positive_tz() {
        let f_neg = DisplayManager::render_clock_frame(-12);
        let f_pos = DisplayManager::render_clock_frame(14);
        assert_eq!(f_neg.colon_upper, f_pos.colon_upper);
        assert!(!f_neg.minus);
    }
}
