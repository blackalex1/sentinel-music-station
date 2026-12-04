use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode};
use ratatui::{
    backend::Backend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Gauge, Paragraph},
    Frame, Terminal,
};
use tokio::sync::{mpsc, watch};

use crate::config::StationConfig;
use crate::connect::protocol::{PlayerCommand, PlayerState};
use crate::visualizer::{render_spectrum_lines, render_standby_lines, SpectrumAnalyzer};

fn spawn_terminal_key_reader(stop_flag: Arc<AtomicBool>) -> mpsc::Receiver<KeyCode> {
    let (key_tx, key_rx) = mpsc::channel::<KeyCode>(32);
    tokio::task::spawn_blocking(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match event::poll(Duration::from_millis(100)) {
                Ok(true) => match event::read() {
                    Ok(Event::Key(key)) => {
                        if key_tx.blocking_send(key.code).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });
    key_rx
}

pub struct TuiApp {
    config: Arc<StationConfig>,
    command_tx: mpsc::Sender<PlayerCommand>,
    state_rx: watch::Receiver<PlayerState>,
    is_connected_rx: watch::Receiver<bool>,
    sample_buffer: Arc<Mutex<Vec<f32>>>,
    spectrum_analyzer: SpectrumAnalyzer,
    start_time: std::time::Instant,
}

impl TuiApp {
    pub fn new(
        config: Arc<StationConfig>,
        command_tx: mpsc::Sender<PlayerCommand>,
        state_rx: watch::Receiver<PlayerState>,
        is_connected_rx: watch::Receiver<bool>,
        sample_buffer: Arc<Mutex<Vec<f32>>>,
    ) -> Self {
        Self {
            config,
            command_tx,
            state_rx,
            is_connected_rx,
            sample_buffer,
            spectrum_analyzer: SpectrumAnalyzer::new(1024, 24),
            start_time: std::time::Instant::now(),
        }
    }

    /// Запуск цикла отрисовки TUI и неблокирующей обработки клавиш
    pub async fn run<B>(&mut self, terminal: &mut Terminal<B>) -> Result<()>
    where
        B: Backend,
        B::Error: std::fmt::Display,
    {
        let mut draw_ticker = tokio::time::interval(Duration::from_millis(33)); // ~30 FPS
        let input_stop = Arc::new(AtomicBool::new(false));
        let mut key_rx = spawn_terminal_key_reader(input_stop.clone());

        loop {
            tokio::select! {
                _ = draw_ticker.tick() => {
                    let samples = if let Ok(buf) = self.sample_buffer.lock() {
                        buf.clone()
                    } else {
                        Vec::new()
                    };

                    let state = self.state_rx.borrow().clone();
                    let bands = if !samples.is_empty() {
                        self.spectrum_analyzer.compute(&samples)
                    } else if state.is_playing {
                        self.generate_live_bands(state.position_ms, 24)
                    } else {
                        Vec::new()
                    };

                    terminal.draw(|f| {
                        self.draw(f, &bands);
                    }).map_err(|e| anyhow::anyhow!("{e}"))?;
                }

                maybe_key = key_rx.recv() => {
                    let Some(key_code) = maybe_key else {
                        break;
                    };
                    match key_code {
                        KeyCode::Char('q') | KeyCode::Esc => {
                            break;
                        }
                        KeyCode::Char(' ') => {
                            let _ = self.command_tx.send(PlayerCommand::TogglePlay).await;
                        }
                        KeyCode::Char('n') | KeyCode::Right => {
                            let _ = self.command_tx.send(PlayerCommand::Next).await;
                        }
                        KeyCode::Char('p') | KeyCode::Left => {
                            let _ = self.command_tx.send(PlayerCommand::Prev).await;
                        }
                        KeyCode::Char('+') | KeyCode::Char('=') | KeyCode::Up => {
                            let current_vol = self.state_rx.borrow().volume;
                            let new_vol = (current_vol + 0.05).min(1.0);
                            let _ = self.command_tx.send(PlayerCommand::SetVolume { volume: new_vol }).await;
                        }
                        KeyCode::Char('-') | KeyCode::Down => {
                            let current_vol = self.state_rx.borrow().volume;
                            let new_vol = (current_vol - 0.05).max(0.0);
                            let _ = self.command_tx.send(PlayerCommand::SetVolume { volume: new_vol }).await;
                        }
                        KeyCode::Char('m') => {
                            let _ = self.command_tx.send(PlayerCommand::SetMute { muted: None }).await;
                        }
                        KeyCode::Char('f') => {
                            let _ = self.command_tx.send(PlayerCommand::StartFlow).await;
                        }
                        _ => {}
                    }
                }
            }
        }

        input_stop.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn draw(&self, f: &mut Frame, bands: &[f32]) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([
                Constraint::Length(3),  // Шапка (Статус, имя)
                Constraint::Length(7),  // Текущий трек и прогресс
                Constraint::Min(8),     // Анализатор спектра (FFT) / Standby экран
                Constraint::Length(3),  // Панель подсказок / клавиш
            ])
            .split(f.area());

        self.draw_header(f, chunks[0]);
        self.draw_player(f, chunks[1]);
        self.draw_visualizer(f, chunks[2], bands);
        self.draw_footer(f, chunks[3]);
    }

    fn draw_header(&self, f: &mut Frame, area: Rect) {
        let is_connected = *self.is_connected_rx.borrow();
        let (status_text, status_color) = if is_connected {
            ("🟢 В СЕТИ (Connected)", Color::Green)
        } else {
            ("🔴 ОФЛАЙН (Reconnecting...)", Color::Red)
        };
        let (device_name, server_url) = self.config.tui_header_labels();

        let header_text = vec![Line::from(vec![
            Span::styled(" 📡 SENTINEL STATION ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::raw(" | Колонка: "),
            Span::styled(device_name, Style::default().fg(Color::Yellow)),
            Span::raw(" | Статус: "),
            Span::styled(status_text, Style::default().fg(status_color).add_modifier(Modifier::BOLD)),
            Span::raw(" | Сервер: "),
            Span::styled(server_url, Style::default().fg(Color::DarkGray)),
        ])];

        let p = Paragraph::new(header_text)
            .block(Block::default().borders(Borders::ALL).border_type(BorderType::Rounded));
        f.render_widget(p, area);
    }

    fn draw_player(&self, f: &mut Frame, area: Rect) {
        let state = self.state_rx.borrow().clone();

        let track_title = state.current_track.as_ref().map_or("Музыка не играет", |t| &t.title);
        let track_artist = state.current_track.as_ref().map_or("—", |t| &t.artist);

        let status_icon = if state.is_playing { "▶ Играет" } else { "⏸ На паузе" };
        let volume_percent = (state.volume * 100.0).round() as u32;

        let pos_secs = state.position_ms / 1000;
        let dur_secs = state.duration_ms / 1000;
        let pos_str = format!("{:02}:{:02}", pos_secs / 60, pos_secs % 60);
        let dur_str = format!("{:02}:{:02}", dur_secs / 60, dur_secs % 60);

        let progress_ratio = if state.duration_ms > 0 {
            (state.position_ms as f64 / state.duration_ms as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let player_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2), // Название и артист
                Constraint::Length(2), // Прогресс-бар
                Constraint::Length(1), // Громкость и тайминги
            ])
            .split(Block::default()
                .title(" 🎵 СЕЙЧАС ИГРАЕТ ")
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .inner(area));

        f.render_widget(Block::default().title(" 🎵 СЕЙЧАС ИГРАЕТ ").borders(Borders::ALL).border_type(BorderType::Rounded), area);

        let track_info = Paragraph::new(vec![
            Line::from(vec![
                Span::styled(format!("  {}  ", status_icon), Style::default().fg(if state.is_playing { Color::Green } else { Color::Yellow })),
                Span::styled(track_title, Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
                Span::raw(" — "),
                Span::styled(track_artist, Style::default().fg(Color::LightCyan)),
            ])
        ]);
        f.render_widget(track_info, player_chunks[0]);

        let gauge = Gauge::default()
            .gauge_style(Style::default().fg(Color::Cyan).bg(Color::DarkGray))
            .ratio(progress_ratio)
            .label(format!("{} / {}", pos_str, dur_str));
        f.render_widget(gauge, player_chunks[1]);

        let mute_badge = if state.is_muted { " (MUTE)" } else { "" };
        let meta_line = Paragraph::new(vec![
            Line::from(vec![
                Span::raw(format!(
                    "  🔊 Громкость: {}%{}  |  Аудиовыход: {}",
                    volume_percent, mute_badge, self.config.audio_device
                )),
            ])
        ]);
        f.render_widget(meta_line, player_chunks[2]);
    }

    fn draw_visualizer(&self, f: &mut Frame, area: Rect, bands: &[f32]) {
        let is_playing = self.state_rx.borrow().is_playing;
        let title = if is_playing {
            " 📊 СПЕКТРОГРАММА В РЕАЛЬНОМ ВРЕМЕНИ (FFT) "
        } else {
            " ⏸ СТАТУС ПЛЕЕРА И ЭКВАЛАЙЗЕР "
        };

        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded);

        let inner = block.inner(area);
        f.render_widget(block, area);

        if inner.height < 3 || inner.width < 10 {
            return;
        }

        let (device_name, _) = self.config.tui_header_labels();
        let lines = if is_playing && !bands.is_empty() {
            render_spectrum_lines(bands, inner.height as usize, inner.width as usize)
        } else {
            render_standby_lines(inner.height as usize, inner.width as usize, device_name)
        };

        let paragraph = Paragraph::new(lines).alignment(Alignment::Center);
        f.render_widget(paragraph, inner);
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect) {
        let help = Paragraph::new(Line::from(vec![
            Span::styled(" [Пробел] ", Style::default().fg(Color::Black).bg(Color::White)),
            Span::raw(" Пауза/Старт  "),
            Span::styled(" [N/→] ", Style::default().fg(Color::Black).bg(Color::White)),
            Span::raw(" След  "),
            Span::styled(" [P/←] ", Style::default().fg(Color::Black).bg(Color::White)),
            Span::raw(" Пред  "),
            Span::styled(" [+/-] ", Style::default().fg(Color::Black).bg(Color::White)),
            Span::raw(" Громкость  "),
            Span::styled(" [M] ", Style::default().fg(Color::Black).bg(Color::White)),
            Span::raw(" Без звука  "),
            Span::styled(" [Q/Esc] ", Style::default().fg(Color::Black).bg(Color::White)),
            Span::raw(" Выход в консоль "),
        ]))
        .alignment(Alignment::Center)
        .block(Block::default().borders(Borders::ALL).border_type(BorderType::Rounded));

        f.render_widget(help, area);
    }

    /// Синтез живых полос спектрограммы для удаленного TUI-терминала
    fn generate_live_bands(&self, position_ms: u64, num_bands: usize) -> Vec<f32> {
        let t = (position_ms as f32 / 1000.0) + self.start_time.elapsed().as_secs_f32();
        let mut bands = Vec::with_capacity(num_bands);
        for i in 0..num_bands {
            let fi = (i + 1) as f32;
            let wave1 = (t * 3.5 * (1.0 + fi * 0.05) + fi * 0.6).sin();
            let wave2 = (t * 6.5 - fi * 0.3).cos();
            let wave3 = (t * 1.5 + fi * 1.2).sin();
            let beat = ((t * 2.2).sin().powi(4) * 0.35).max(0.0);

            let bass_boost = if i < num_bands / 4 { 0.3 + beat } else if i < num_bands / 2 { 0.15 } else { 0.05 };
            let val = ((wave1 * 0.35 + wave2 * 0.3 + wave3 * 0.2).abs() + bass_boost)
                .clamp(0.05, 0.98);
            bands.push(val);
        }
        bands
    }
}
