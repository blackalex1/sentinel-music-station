use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use anyhow::{Context, Result};
use futures_util::StreamExt;
use tracing::{debug, info, warn};

use crate::audio::decoder::{StreamingAudioSource, StreamingAudioWriter};
use crate::config::StationConfig;
use crate::connect::protocol::TrackMeta;

const STREAM_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(20);

fn extension_hint_from_content_type(content_type: Option<&str>) -> Option<&'static str> {
    let ct = content_type?.to_ascii_lowercase();
    if ct.contains("flac") {
        Some("flac")
    } else if ct.contains("mpeg") || ct.contains("mp3") {
        Some("mp3")
    } else if ct.contains("mp4") || ct.contains("m4a") || ct.contains("aac") {
        Some("m4a")
    } else if ct.contains("ogg") || ct.contains("vorbis") || ct.contains("opus") {
        Some("ogg")
    } else if ct.contains("wav") || ct.contains("wave") {
        Some("wav")
    } else {
        None
    }
}

/// Открытый прогрессивный поток аудио вместе с фоновой задачей докачки чанков.
pub struct OpenedAudioStream {
    pub source: StreamingAudioSource,
    pub hint_ext: Option<&'static str>,
    pub pump_task: tokio::task::JoinHandle<()>,
}

/// Загрузчик аудиопотоков и метаданных треков с сервера Sentinel Music
#[derive(Clone)]
pub struct TrackLoader {
    config: Arc<StationConfig>,
    http_client: reqwest::Client,
    stream_client: reqwest::Client,
}

impl TrackLoader {
    pub fn new(config: Arc<StationConfig>) -> Result<Self> {
        let http_client = config.build_http_client(Some(Duration::from_secs(30)))?;
        let stream_client = config.build_http_client(None)?;

        Ok(Self {
            config,
            http_client,
            stream_client,
        })
    }

    async fn open_streaming_response(
        &self,
        request: reqwest::RequestBuilder,
        label: &str,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<OpenedAudioStream> {
        let response = self
            .config
            .apply_auth(request)
            .send()
            .await
            .with_context(|| format!("Не удалось отправить потоковый запрос {}", label))?;

        if !response.status().is_success() {
            anyhow::bail!(
                "Сервер вернул ошибку при запросе {}: HTTP {}",
                label,
                response.status()
            );
        }

        let total_len = response.content_length();
        let hint_ext = extension_hint_from_content_type(
            response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
        );
        let (writer, source) = StreamingAudioSource::pair(total_len, cancel_flag.clone());
        let pump_task = tokio::spawn(Self::pump_response_chunks(response, writer, label.to_string(), cancel_flag));

        Ok(OpenedAudioStream {
            source,
            hint_ext,
            pump_task,
        })
    }

    async fn pump_response_chunks(
        response: reqwest::Response,
        writer: StreamingAudioWriter,
        label: String,
        cancel_flag: Arc<AtomicBool>,
    ) {
        let mut byte_stream = response.bytes_stream();
        let mut total_bytes: u64 = 0;

        loop {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                writer.fail("Загрузка отменена");
                return;
            }

            let next_chunk =
                tokio::time::timeout(STREAM_CHUNK_IDLE_TIMEOUT, byte_stream.next()).await;
            match next_chunk {
                Ok(Some(Ok(chunk))) => {
                    total_bytes = total_bytes.saturating_add(chunk.len() as u64);
                    if let Err(e) = writer.push_chunk(&chunk) {
                        warn!("Остановка потоковой загрузки {}: {:#}", label, e);
                        return;
                    }
                }
                Ok(Some(Err(e))) => {
                    let msg = format!("Ошибка чтения чанка потока {}: {}", label, e);
                    warn!("{}", msg);
                    writer.fail(msg);
                    return;
                }
                Ok(None) => {
                    debug!("Потоковая загрузка {} завершена ({} байт)", label, total_bytes);
                    writer.finish();
                    return;
                }
                Err(_) => {
                    let msg = format!(
                        "Таймаут ожидания очередного чанка потока {} ({} сек)",
                        label,
                        STREAM_CHUNK_IDLE_TIMEOUT.as_secs()
                    );
                    warn!("{}", msg);
                    writer.fail(msg);
                    return;
                }
            }
        }
    }

    /// Открытие прогрессивного HTTP-потока трека (без ожидания полной загрузки файла)
    pub async fn open_track_stream(
        &self,
        track_id: i64,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<OpenedAudioStream> {
        let stream_url = self.config.stream_url(track_id);
        info!("Открытие потокового аудио с: {}", stream_url);
        let req = self.stream_client.get(&stream_url);
        self.open_streaming_response(req, &stream_url, cancel_flag).await
    }

    /// Открытие прогрессивного HTTP-потока предпрослушивания кандидата
    pub async fn open_candidate_preview_stream(
        &self,
        candidate_id: &str,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<OpenedAudioStream> {
        let preview_url = self.config.endpoint_url("/api/tracks/candidates/preview");
        info!(
            "Открытие потокового превью кандидата с: {} (ID: {})",
            preview_url, candidate_id
        );
        let req = self
            .stream_client
            .get(&preview_url)
            .query(&[("candidate_id", candidate_id)]);
        self.open_streaming_response(req, &preview_url, cancel_flag)
            .await
    }

    /// Запрос списка треков с сервера при отсутствии локальной очереди
    pub async fn fetch_server_tracks(&self) -> Result<Vec<TrackMeta>> {
        let tracks_url = self.config.endpoint_url("/api/tracks?limit=50");
        let response = self.config
            .authorized_get(&self.http_client, "/api/tracks?limit=50")
            .send()
            .await
            .with_context(|| format!("Не удалось запросить список треков с {}", tracks_url))?;

        if response.status().is_success() {
            let tracks: Vec<TrackMeta> = response.json().await
                .context("Ошибка разбора списка треков от сервера")?;
            Ok(tracks)
        } else {
            anyhow::bail!("Сервер вернул статус HTTP {} при получении списка треков", response.status());
        }
    }

    /// Запрос следующего рекомендованного трека для бесконечного режима Поток (Flow)
    pub async fn fetch_next_stream_track(
        &self,
        current_track_id: Option<i64>,
        recent_ids: &[i64],
        mood: &str,
    ) -> Result<TrackMeta> {
        let mut path = format!("/api/stream/next?mood={}&discovery_ratio=0.2", mood);
        if let Some(id) = current_track_id {
            path.push_str(&format!("&current_track_id={}", id));
        }
        if !recent_ids.is_empty() {
            let ids_str = recent_ids.iter().map(|id| id.to_string()).collect::<Vec<_>>().join(",");
            path.push_str(&format!("&recent_ids={}", ids_str));
        }

        let url = self.config.endpoint_url(&path);
        info!("Запрос трека Потока с: {}", url);
        let response = self.config
            .authorized_get(&self.http_client, &path)
            .send()
            .await
            .with_context(|| format!("Не удалось отправить запрос к {}", url))?;

        if !response.status().is_success() {
            anyhow::bail!("Сервер вернул статус HTTP {} при получении трека Потока", response.status());
        }

        let track: TrackMeta = response.json().await
            .context("Ошибка разбора JSON трека Потока от сервера")?;

        Ok(track)
    }

    /// Запрос случайных треков со всего сервера (Server-side Shuffle)
    pub async fn fetch_shuffled_tracks(&self, limit: usize, exclude_ids: &[i64]) -> Result<Vec<TrackMeta>> {
        let mut path = format!("/api/tracks/shuffle?limit={}", limit);
        if !exclude_ids.is_empty() {
            let ids_str = exclude_ids.iter().map(|id| id.to_string()).collect::<Vec<_>>().join(",");
            path.push_str(&format!("&exclude_ids={}", ids_str));
        }

        let url = self.config.endpoint_url(&path);
        info!("Запрос случайных треков со всего сервера: {}", url);
        let response = self.config
            .authorized_get(&self.http_client, &path)
            .send()
            .await
            .with_context(|| format!("Не удалось запросить случайные треки с {}", url))?;

        if response.status().is_success() {
            let tracks: Vec<TrackMeta> = response.json().await
                .context("Ошибка разбора JSON случайных треков от сервера")?;
            Ok(tracks)
        } else {
            anyhow::bail!("Сервер вернул статус HTTP {} при получении случайных треков", response.status());
        }
    }
}
