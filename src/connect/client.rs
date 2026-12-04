use std::sync::Arc;
use std::time::{Duration, Instant};
use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, watch};
use tokio::time::sleep;
use tokio_tungstenite::connect_async_tls_with_config;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::Connector;
use tracing::{error, info, warn};

use crate::config::StationConfig;
use crate::connect::protocol::{IncomingMessage, OutgoingMessage, PlayerCommand, PlayerState};

pub struct ConnectClient {
    config: Arc<StationConfig>,
    command_tx: mpsc::Sender<PlayerCommand>,
    state_rx: watch::Receiver<PlayerState>,
    is_connected_tx: watch::Sender<bool>,
    remote_state_tx: Option<watch::Sender<PlayerState>>,
    outbound_cmd_rx: Option<mpsc::Receiver<(String, serde_json::Value)>>,
}

impl ConnectClient {
    pub fn new(
        config: Arc<StationConfig>,
        command_tx: mpsc::Sender<PlayerCommand>,
        state_rx: watch::Receiver<PlayerState>,
        is_connected_tx: watch::Sender<bool>,
    ) -> Self {
        Self {
            config,
            command_tx,
            state_rx,
            is_connected_tx,
            remote_state_tx: None,
            outbound_cmd_rx: None,
        }
    }

    pub fn with_remote_state_tx(mut self, tx: watch::Sender<PlayerState>) -> Self {
        self.remote_state_tx = Some(tx);
        self
    }

    pub fn with_outbound_cmd_rx(mut self, rx: mpsc::Receiver<(String, serde_json::Value)>) -> Self {
        self.outbound_cmd_rx = Some(rx);
        self
    }

    fn matches_remote_target(&self, dev_id: Option<&str>) -> bool {
        if let Some(target) = self.config.tui_target_device_id() {
            dev_id == Some(target)
        } else {
            dev_id.is_some() && !self.config.is_same_device(dev_id)
        }
    }

    /// Запуск супервайзера постоянного подключения к Sentinel Connect с экспоненциальным backoff
    pub async fn run_supervisor(&mut self) {
        let mut retry_delay = Duration::from_secs(1);
        let max_delay = Duration::from_secs(30);

        loop {
            info!("Подключение к Sentinel Connect по адресу: {}", self.config.endpoint_url(""));
            let session_start = Instant::now();
            match self.connect_and_process().await {
                Ok(_) => {
                    info!("Соединение с Sentinel Connect закрыто штатно.");
                    retry_delay = Duration::from_secs(1);
                }
                Err(e) => {
                    error!("Ошибка соединения Sentinel Connect: {:#}", e);
                    if session_start.elapsed() >= Duration::from_secs(30) {
                        retry_delay = Duration::from_secs(1);
                    }
                }
            }

            let _ = self.is_connected_tx.send(false);

            if !self.config.auto_reconnect {
                info!("Авто-реконнект отключен в конфигурации. Завершение работы клиента.");
                break;
            }

            warn!("Повторная попытка подключения через {} сек...", retry_delay.as_secs());
            sleep(retry_delay).await;
            retry_delay = (retry_delay * 2).min(max_delay);
        }
    }

    async fn connect_and_process(&mut self) -> Result<()> {
        let ws_url = self.config.websocket_url()?;
        let connector = if ws_url.starts_with("wss://") {
            self.config
                .build_rustls_client_config()?
                .map(Connector::Rustls)
        } else {
            None
        };
        let (ws_stream, response) = {
            let mut ws_req = ws_url
                .as_str()
                .into_client_request()
                .with_context(|| format!("Некорректный WebSocket URL: {}", ws_url))?;
            if let Some(bearer) = self.config.bearer_auth_header() {
                let header_val = HeaderValue::from_str(&bearer)
                    .context("Недопустимые символы в auth_token")?;
                ws_req.headers_mut().insert("Authorization", header_val);
            }
            connect_async_tls_with_config(ws_req, None, false, connector)
                .await
                .with_context(|| {
                    format!(
                        "Не удалось установить WebSocket/TLS соединение с {} (проверьте сертификат сервера или настройте tls_ca_cert_path / tls_cert_sha256)",
                        ws_url
                    )
                })?
        };

        info!("Успешное подключение к серверу! Код ответа HTTP: {}", response.status());
        let _ = self.is_connected_tx.send(true);

        let (mut write, mut read) = ws_stream.split();
        let ping_secs = self.config.ping_interval_secs.max(5);
        let ping_interval = Duration::from_secs(ping_secs);
        let pong_timeout = Duration::from_secs(ping_secs.saturating_mul(3).max(20));
        let mut ping_ticker = tokio::time::interval(ping_interval);
        let mut last_rx_at = Instant::now();

        // Отправка начального состояния
        let initial_state = self.state_rx.borrow().clone();
        let initial_msg = serde_json::to_string(&OutgoingMessage::StateUpdate {
            state: Box::new(initial_state),
        })?;
        write.send(Message::Text(initial_msg)).await?;

        let mut local_state_rx = self.state_rx.clone();

        loop {
            tokio::select! {
                // Пинг-таймер и контроль таймаута ответа (pong) от сервера
                _ = ping_ticker.tick() => {
                    if last_rx_at.elapsed() > pong_timeout {
                        bail!(
                            "Таймаут ожидания pong/трафика от сервера ({} сек > {} сек)",
                            last_rx_at.elapsed().as_secs(),
                            pong_timeout.as_secs()
                        );
                    }
                    let ping_msg = serde_json::to_string(&OutgoingMessage::Ping)?;
                    if let Err(e) = write.send(Message::Text(ping_msg)).await {
                        bail!("Ошибка отправки пинга: {}", e);
                    }
                }

                // Изменение состояния плеера на колонке -> отправка серверу
                res = local_state_rx.changed() => {
                    if res.is_ok() {
                        let state = local_state_rx.borrow().clone();
                        let msg = OutgoingMessage::StateUpdate {
                            state: Box::new(state),
                        };
                        let json_str = serde_json::to_string(&msg)?;
                        if let Err(e) = write.send(Message::Text(json_str)).await {
                            bail!("Ошибка отправки обновления состояния: {}", e);
                        }
                    } else {
                        bail!("Канал локального состояния плеера закрыт");
                    }
                }

                // Исходящие команды управления (например, от TUI к целевой колонке через активный WS)
                maybe_out_cmd = async {
                    match self.outbound_cmd_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some((cmd_name, payload)) = maybe_out_cmd {
                        let target_id = self
                            .config
                            .tui_target_device_id()
                            .unwrap_or_else(|| self.config.device_id_str())
                            .to_string();
                        let msg = OutgoingMessage::Command {
                            target_device_id: target_id,
                            command: cmd_name,
                            payload,
                        };
                        if let Ok(json_str) = serde_json::to_string(&msg) {
                            if let Err(e) = write.send(Message::Text(json_str)).await {
                                bail!("Ошибка отправки удаленной команды по WebSocket: {}", e);
                            }
                        }
                    }
                }

                // Получение входящих команд от сервера
                ws_msg = read.next() => {
                    match ws_msg {
                        Some(Ok(Message::Text(text))) => {
                            last_rx_at = Instant::now();
                            self.handle_incoming_text(&text).await;
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            last_rx_at = Instant::now();
                            if let Err(e) = write.send(Message::Pong(payload)).await {
                                bail!("Ошибка ответа Pong на WebSocket Ping: {}", e);
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {
                            last_rx_at = Instant::now();
                        }
                        Some(Ok(Message::Close(frame))) => {
                            let reason = frame
                                .map(|f| format!("{} ({})", f.code, f.reason))
                                .unwrap_or_else(|| "без причины".to_string());
                            bail!("Сервер закрыл WebSocket соединение: {}", reason);
                        }
                        Some(Err(e)) => {
                            bail!("Ошибка сокета при чтении WebSocket: {}", e);
                        }
                        None => {
                            bail!("Поток WebSocket неожиданно завершен (EOF)");
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    async fn handle_incoming_text(&self, text: &str) {
        match serde_json::from_str::<IncomingMessage>(text) {
            Ok(IncomingMessage::Welcome { device_id, devices }) => {
                info!("Добро пожаловать в Sentinel Connect! Зарегистрирован как ID: {}, активных устройств в сети: {}", device_id, devices.len());
                if let Some(ref tx) = self.remote_state_tx {
                    for dev in &devices {
                        let dev_id = dev.get("id").or_else(|| dev.get("device_id")).and_then(|v| v.as_str());
                        if self.matches_remote_target(dev_id) {
                            let state_val = dev.get("state").unwrap_or(dev);
                            if let Ok(st) = serde_json::from_value::<PlayerState>(state_val.clone()) {
                                info!("TUI: синхронизировано состояние с '{}' (играет: {}, громкость: {}%)", dev_id.unwrap_or("?"), st.is_playing, (st.volume * 100.0) as u32);
                                let _ = tx.send(st);
                                break;
                            }
                        }
                    }
                }
            }
            Ok(IncomingMessage::Command { from_device_id, command, payload }) => {
                let from = from_device_id.as_deref().unwrap_or("unknown");
                info!("Получена команда от '{}': [{}] (payload: {})", from, command, payload);
                if let Some(cmd) = self.parse_player_command(&command, &payload) {
                    if let Err(e) = self.command_tx.send(cmd).await {
                        error!("Не удалось доставить команду в аудиоплеер: {}", e);
                    }
                }
            }
            Ok(IncomingMessage::Pong { .. }) => {
                // Успешный ответ на пинг (таймер last_rx_at уже обновлен выше)
            }
            Ok(IncomingMessage::Error { message }) => {
                error!("Сообщение об ошибке от сервера: {}", message);
            }
            Ok(IncomingMessage::DevicesUpdate { devices }) => {
                info!("Обновление списка устройств в доме: {} шт.", devices.len());
                if let Some(ref tx) = self.remote_state_tx {
                    for dev in &devices {
                        let dev_id = dev.get("id").or_else(|| dev.get("device_id")).and_then(|v| v.as_str());
                        if self.matches_remote_target(dev_id) {
                            let state_val = dev.get("state").unwrap_or(dev);
                            if let Ok(st) = serde_json::from_value::<PlayerState>(state_val.clone()) {
                                let _ = tx.send(st);
                                break;
                            }
                        }
                    }
                }
            }
            Ok(IncomingMessage::DeviceState { device_id, device }) => {
                if !self.matches_remote_target(Some(device_id.as_str())) {
                    return;
                }
                tracing::debug!("Устройство {} обновило состояние", device_id);
                if let Some(ref tx) = self.remote_state_tx {
                    let state_val = device.get("state").unwrap_or(&device);
                    match serde_json::from_value::<PlayerState>(state_val.clone()) {
                        Ok(st) => {
                            let _ = tx.send(st);
                        }
                        Err(e) => {
                            tracing::warn!("Не удалось распарсить PlayerState из device_state от {}: {}", device_id, e);
                        }
                    }
                }
            }
            Ok(IncomingMessage::Unknown) => {
                tracing::debug!("Получено неизвестное сообщение: {}", text);
            }
            Err(e) => {
                warn!("Не удалось разобрать входящее сообщение: {}. Ошибка: {}", text, e);
            }
        }
    }

    pub fn parse_player_command(&self, cmd: &str, payload: &serde_json::Value) -> Option<PlayerCommand> {
        parse_remote_command(cmd, payload)
    }
}

/// Чистый парсер команд Sentinel Connect в `PlayerCommand` (используется клиентом и тестами).
pub fn parse_remote_command(cmd: &str, payload: &serde_json::Value) -> Option<PlayerCommand> {
    let cmd_upper = cmd.to_uppercase();
    match cmd_upper.as_str() {
        "PLAY" => Some(PlayerCommand::Play),
        "PAUSE" => Some(PlayerCommand::Pause),
        "TOGGLE_PLAY" | "TOGGLE" => Some(PlayerCommand::TogglePlay),
        "STOP" => Some(PlayerCommand::Stop),
        "NEXT" => Some(PlayerCommand::Next),
        "PREV" => Some(PlayerCommand::Prev),
        "START_FLOW" | "FLOW" | "START_STREAM" | "STREAM" => Some(PlayerCommand::StartFlow),
        "SEEK" => {
            let pos_ms = payload.get("position_ms")
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_i64().map(|i| i.max(0) as u64))
                        .or_else(|| v.as_f64().map(|f| f.max(0.0) as u64))
                        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                })
                .or_else(|| {
                    payload.get("position_seconds")
                        .and_then(|v| v.as_f64().or_else(|| v.as_u64().map(|u| u as f64)))
                        .map(|s| (s.max(0.0) * 1000.0) as u64)
                })
                .or_else(|| {
                    payload.get("position")
                        .and_then(|v| v.as_f64().or_else(|| v.as_u64().map(|u| u as f64)))
                        .map(|s| (s.max(0.0) * 1000.0) as u64)
                })
                .unwrap_or(0);
            Some(PlayerCommand::Seek { position_ms: pos_ms })
        }
        "SET_VOLUME" | "VOLUME" => {
            let vol = payload.get("volume")
                .and_then(|v| v.as_f64())
                .map(|v| v as f32)
                .unwrap_or(0.7);
            let normalized = if vol > 1.0 { vol / 100.0 } else { vol };
            Some(PlayerCommand::SetVolume { volume: normalized })
        }
        "MUTE" | "SET_MUTE" | "TOGGLE_MUTE" => {
            let muted = payload.get("muted")
                .and_then(|v| v.as_bool())
                .or_else(|| payload.get("is_muted").and_then(|v| v.as_bool()));
            Some(PlayerCommand::SetMute { muted })
        }
        "SHUFFLE" | "TOGGLE_SHUFFLE" => {
            if let Some(enabled) = payload.get("enabled").and_then(|v| v.as_bool())
                .or_else(|| payload.get("is_shuffle").and_then(|v| v.as_bool()))
            {
                Some(PlayerCommand::SetShuffle { enabled })
            } else {
                Some(PlayerCommand::ToggleShuffle)
            }
        }
        "REPEAT" | "SET_REPEAT" => {
            let explicit_mode = payload.get("mode")
                .and_then(|v| v.as_str())
                .or_else(|| payload.get("repeat_mode").and_then(|v| v.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(mode) = explicit_mode {
                Some(PlayerCommand::SetRepeat { mode: mode.to_string() })
            } else {
                Some(PlayerCommand::NextRepeat)
            }
        }
        "SET_EQUALIZER" => Some(PlayerCommand::SetEqualizer {
            raw: payload.clone(),
        }),
        "SET_LIMITER" => {
            let mode = payload
                .get("mode")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            Some(PlayerCommand::SetLimiter { mode })
        }
        "SET_QUEUE" | "UPDATE_QUEUE" => {
            let queue: Vec<crate::connect::protocol::TrackMeta> = payload.get("queue")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let track_id = payload.get("track_id")
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok())))
                .or_else(|| payload.get("id").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))))
                .unwrap_or(0);
            Some(PlayerCommand::SetQueue { queue, track_id })
        }
        "SET_REACTION" | "REACTION" => {
            let track_id = payload.get("track_id")
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok())))
                .or_else(|| payload.get("id").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))))
                .unwrap_or(0);
            let is_liked = payload.get("is_liked")
                .and_then(|v| v.as_bool())
                .or_else(|| payload.get("liked").and_then(|v| v.as_bool()))
                .unwrap_or(false);
            let is_disliked = payload.get("is_disliked")
                .and_then(|v| v.as_bool())
                .or_else(|| payload.get("disliked").and_then(|v| v.as_bool()))
                .unwrap_or(false);
            Some(PlayerCommand::SetReaction { track_id, is_liked, is_disliked })
        }
        "PLAY_TRACK" | "PREPARE_TRACK" | "TRANSFER_PLAYBACK" => {
            let track_obj = payload.get("track");
            let queue: Vec<crate::connect::protocol::TrackMeta> = payload.get("queue")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();

            let explicit_track_id = payload.get("track_id")
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok())))
                .or_else(|| payload.get("id").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))))
                .or_else(|| track_obj.and_then(|t| t.get("id")).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))));

            let matched_queue_track = explicit_track_id
                .and_then(|tid| queue.iter().find(|t| t.id == tid))
                .or_else(|| {
                    payload
                        .get("queue_index")
                        .and_then(|v| v.as_u64())
                        .and_then(|idx| queue.get(idx as usize))
                })
                .or_else(|| queue.first());

            let track_id = explicit_track_id
                .or_else(|| matched_queue_track.map(|t| t.id))
                .unwrap_or(-1);

            let title = payload.get("title")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .or_else(|| track_obj.and_then(|t| t.get("title")).and_then(|v| v.as_str().map(|s| s.to_string())))
                .or_else(|| matched_queue_track.map(|t| t.title.clone()))
                .unwrap_or_else(|| "Неизвестный трек".to_string());

            let artist = payload.get("artist")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .or_else(|| track_obj.and_then(|t| t.get("artist")).and_then(|v| v.as_str().map(|s| s.to_string())))
                .or_else(|| matched_queue_track.map(|t| t.artist.clone()))
                .unwrap_or_else(|| "Неизвестный исполнитель".to_string());

            let duration_ms = payload.get("duration_ms")
                .and_then(|v| v.as_u64())
                .or_else(|| payload.get("duration").and_then(|v| v.as_f64()).map(|f| (f * 1000.0) as u64))
                .or_else(|| track_obj.and_then(|t| t.get("duration_ms")).and_then(|v| v.as_u64()))
                .or_else(|| track_obj.and_then(|t| t.get("duration")).and_then(|v| v.as_f64()).map(|f| (f * 1000.0) as u64))
                .or_else(|| matched_queue_track.and_then(|t| t.duration).map(|d| (d * 1000.0) as u64))
                .unwrap_or(0);

            let position_ms = payload.get("position_ms")
                .and_then(|v| v.as_u64())
                .or_else(|| payload.get("position_seconds").and_then(|v| v.as_f64()).map(|f| (f * 1000.0) as u64))
                .unwrap_or(0);

            let default_auto_play = cmd_upper == "PLAY_TRACK";
            let auto_play = payload.get("auto_play")
                .and_then(|v| v.as_bool())
                .unwrap_or(default_auto_play);

            let is_preview = payload.get("is_preview")
                .and_then(|v| v.as_bool())
                .or_else(|| payload.get("isPreview").and_then(|v| v.as_bool()))
                .or_else(|| track_obj.and_then(|t| t.get("is_preview")).and_then(|v| v.as_bool()))
                .or_else(|| track_obj.and_then(|t| t.get("isPreview")).and_then(|v| v.as_bool()))
                .or_else(|| matched_queue_track.map(|t| t.is_preview))
                .unwrap_or(track_id < 0);

            let candidate_id = payload.get("candidate_id")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .or_else(|| payload.get("candidateId").and_then(|v| v.as_str().map(|s| s.to_string())))
                .or_else(|| track_obj.and_then(|t| t.get("candidate_id")).and_then(|v| v.as_str().map(|s| s.to_string())))
                .or_else(|| track_obj.and_then(|t| t.get("candidateId")).and_then(|v| v.as_str().map(|s| s.to_string())))
                .or_else(|| matched_queue_track.and_then(|t| t.candidate_id.clone()));

            let cover_url = payload.get("cover_url")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .or_else(|| payload.get("coverUrl").and_then(|v| v.as_str().map(|s| s.to_string())))
                .or_else(|| track_obj.and_then(|t| t.get("cover_url")).and_then(|v| v.as_str().map(|s| s.to_string())))
                .or_else(|| track_obj.and_then(|t| t.get("coverUrl")).and_then(|v| v.as_str().map(|s| s.to_string())))
                .or_else(|| matched_queue_track.and_then(|t| t.cover_url.clone()));

            let is_liked = payload.get("is_liked")
                .and_then(|v| v.as_bool())
                .or_else(|| payload.get("liked").and_then(|v| v.as_bool()))
                .or_else(|| track_obj.and_then(|t| t.get("is_liked")).and_then(|v| v.as_bool()))
                .or_else(|| track_obj.and_then(|t| t.get("liked")).and_then(|v| v.as_bool()))
                .or_else(|| matched_queue_track.map(|t| t.is_liked))
                .unwrap_or(false);

            let is_disliked = payload.get("is_disliked")
                .and_then(|v| v.as_bool())
                .or_else(|| payload.get("disliked").and_then(|v| v.as_bool()))
                .or_else(|| track_obj.and_then(|t| t.get("is_disliked")).and_then(|v| v.as_bool()))
                .or_else(|| track_obj.and_then(|t| t.get("disliked")).and_then(|v| v.as_bool()))
                .or_else(|| matched_queue_track.map(|t| t.is_disliked))
                .unwrap_or(false);

            Some(PlayerCommand::PlayTrack {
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
            })
        }
        _ => {
            warn!("Неизвестная команда воспроизведения: {}", cmd);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_transfer_playback_and_prepare_track_auto_play() {
        let transfer_paused = serde_json::json!({
            "track": { "id": 77, "title": "Song", "artist": "Art", "duration": 200.0 },
            "position_seconds": 42.5,
            "auto_play": false,
            "queue": [{ "id": 77, "title": "Song", "artist": "Art" }]
        });
        match parse_remote_command("TRANSFER_PLAYBACK", &transfer_paused) {
            Some(PlayerCommand::PlayTrack {
                track_id,
                position_ms,
                auto_play,
                ..
            }) => {
                assert_eq!(track_id, 77);
                assert_eq!(position_ms, 42500);
                assert!(!auto_play);
            }
            other => panic!("unexpected parsed command: {:?}", other),
        }

        let prepare_omitted = serde_json::json!({
            "track_id": 88,
            "title": "Prepared",
            "artist": "Singer"
        });
        match parse_remote_command("PREPARE_TRACK", &prepare_omitted) {
            Some(PlayerCommand::PlayTrack { auto_play, .. }) => assert!(!auto_play),
            other => panic!("unexpected parsed command: {:?}", other),
        }

        let play_omitted = serde_json::json!({ "track_id": 99 });
        match parse_remote_command("PLAY_TRACK", &play_omitted) {
            Some(PlayerCommand::PlayTrack { auto_play, .. }) => assert!(auto_play),
            other => panic!("unexpected parsed command: {:?}", other),
        }
    }

    #[test]
    fn test_parse_repeat_mute_equalizer_limiter_and_preview() {
        assert!(matches!(
            parse_remote_command("REPEAT", &serde_json::json!({})),
            Some(PlayerCommand::NextRepeat)
        ));
        match parse_remote_command("SET_REPEAT", &serde_json::json!({ "mode": "one" })) {
            Some(PlayerCommand::SetRepeat { mode }) => assert_eq!(mode, "one"),
            other => panic!("unexpected repeat cmd: {:?}", other),
        }

        assert!(matches!(
            parse_remote_command("TOGGLE_MUTE", &serde_json::json!({})),
            Some(PlayerCommand::SetMute { muted: None })
        ));
        assert!(matches!(
            parse_remote_command("MUTE", &serde_json::json!({ "muted": true })),
            Some(PlayerCommand::SetMute { muted: Some(true) })
        ));
        assert!(matches!(
            parse_remote_command("SET_EQUALIZER", &serde_json::json!({ "preset": "bass" })),
            Some(PlayerCommand::SetEqualizer { .. })
        ));
        match parse_remote_command("SET_LIMITER", &serde_json::json!({ "mode": "soft" })) {
            Some(PlayerCommand::SetLimiter { mode }) => assert_eq!(mode.as_deref(), Some("soft")),
            other => panic!("unexpected limiter cmd: {:?}", other),
        }

        match parse_remote_command(
            "PREPARE_TRACK",
            &serde_json::json!({
                "candidate_id": "cand_abc",
                "is_preview": true,
                "position_ms": 5000
            }),
        ) {
            Some(PlayerCommand::PlayTrack {
                is_preview,
                candidate_id,
                position_ms,
                auto_play,
                ..
            }) => {
                assert!(is_preview);
                assert_eq!(candidate_id.as_deref(), Some("cand_abc"));
                assert_eq!(position_ms, 5000);
                assert!(!auto_play);
            }
            other => panic!("unexpected preview cmd: {:?}", other),
        }
    }
}
