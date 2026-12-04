use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::info;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StationConfig {
    /// URL сервера Sentinel Music (например, https://music.local:8000)
    server_url: String,

    /// Токен авторизации (API токен пользователя)
    auth_token: String,

    /// Уникальный идентификатор устройства (если не указан, генерируется из hostname/MAC)
    #[serde(default = "default_device_id")]
    device_id: String,

    /// Отображаемое имя колонки в приложениях (Sentinel Connect)
    #[serde(default = "default_device_name")]
    device_name: String,

    /// Тип устройства (для сервера: player, remote, hybrid)
    #[serde(default = "default_device_type")]
    device_type: String,

    /// Имя аудиоустройства ALSA (например: "default", "plughw:0,0")
    #[serde(default = "default_audio_device")]
    pub audio_device: String,

    /// Начальный уровень громкости (от 0.0 до 1.0)
    #[serde(default = "default_volume")]
    pub initial_volume: f32,

    /// Включить визуализатор спектра (FFT)
    #[serde(default = "default_true")]
    pub visualizer_enabled: bool,

    /// Путь к интерфейсу аппаратной LED-матрицы Станции (например /dev/spidev0.0 или /dev/matrix)
    pub led_matrix_path: Option<String>,

    /// Автоматическое переподключение при разрыве связи
    #[serde(default = "default_true")]
    pub auto_reconnect: bool,

    /// Таймаут пинга в секундах
    #[serde(default = "default_ping_interval")]
    pub ping_interval_secs: u64,

    /// Включить обработку сенсорных кнопок на корпусе колонки
    #[serde(default = "default_true")]
    pub buttons_enabled: bool,

    /// Путь к файлу событий кнопок в системе (evdev)
    #[serde(default = "default_input_device")]
    pub input_device_path: String,

    /// Режим вывода звука: "auto" (наушники при подключении кабеля), "both" (и динамик, и AUX), "speaker", "aux"
    #[serde(default = "default_audio_routing")]
    pub audio_routing: String,

    /// Яркость LED-экрана Станции (от 0 до 255)
    #[serde(default = "default_brightness")]
    pub display_brightness: u8,

    /// Смещение часового пояса в часах для часов (по умолчанию +3 для Москвы)
    #[serde(default = "default_timezone_offset")]
    pub timezone_offset_hours: i32,

    /// Стиль анимации переключения треков: "random", "curtain", "tape", "slot", "chevron"
    #[serde(default = "default_track_animation_style")]
    pub track_animation_style: String,

    /// Режим работы эквалайзера спектра при воспроизведении музыки:
    /// "always" (по умолчанию) — показывать спектр постоянно при игре музыки,
    /// "intro" — показывать спектр 10 секунд при старте трека, затем часы,
    /// "off" — всегда отображать часы, спектр отключен
    #[serde(default = "default_equalizer_mode")]
    pub equalizer_mode: String,

    /// Уровень программной громкости музыки при активности Алисы (Audio Ducking, от 0.0 до 1.0, по умолчанию 0.15)
    #[serde(default = "default_ducking_volume")]
    pub ducking_volume: f32,

    /// Воспроизводить голосовое приветствие при старте демона (по умолчанию false — тихий запуск)
    #[serde(default = "default_false")]
    pub startup_greeting: bool,

    /// Разрешать подключение к серверу с недоверенным/самоподписанным SSL сертификатом
    #[serde(default = "default_false", alias = "insecure_ssl")]
    pub allow_insecure_ssl: bool,

    /// Путь к PEM/DER файлу корневого CA-сертификата для самоподписанных сертификатов сервера
    #[serde(default)]
    pub tls_ca_cert_path: Option<String>,

    /// SHA-256 отпечаток сертификата сервера (hex, опционально двоеточия) для строгого pinning
    #[serde(default)]
    pub tls_cert_sha256: Option<String>,

    /// Целевой device_id для режима TUI-контроллера (не сериализуется в TOML)
    #[serde(skip)]
    target_device_id: Option<String>,
}

fn default_server_url() -> String {
    std::env::var("SENTINEL_SERVER_URL")
        .or_else(|_| std::env::var("SERVER_URL"))
        .unwrap_or_else(|_| "http://localhost:8000".to_string())
}

fn default_ducking_volume() -> f32 {
    0.15
}

fn default_equalizer_mode() -> String {
    "always".to_string()
}

fn default_false() -> bool {
    false
}

fn default_track_animation_style() -> String {
    "random".to_string()
}

fn default_brightness() -> u8 {
    120
}

fn default_timezone_offset() -> i32 {
    3
}

fn default_audio_routing() -> String {
    "auto".to_string()
}

fn default_input_device() -> String {
    "/dev/input/event0".to_string()
}

fn default_device_id() -> String {
    // 1. Проверяем переменные окружения
    if let Ok(id) = std::env::var("SENTINEL_DEVICE_ID").or_else(|_| std::env::var("DEVICE_ID")) {
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    // 2. Читаем /etc/hostname
    let hostname = std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty() && s != "localhost");

    let host = hostname
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .unwrap_or_else(|| {
            // 3. Fallback: поиск уникального MAC-адреса сетевого интерфейса
            for iface in &["wlan0", "eth0", "ra0", "en0"] {
                if let Ok(mac) = std::fs::read_to_string(format!("/sys/class/net/{}/address", iface)) {
                    let clean = mac.replace(':', "").trim().to_string();
                    if !clean.is_empty() {
                        return clean;
                    }
                }
            }
            "station".to_string()
        });

    format!("sentinel-station-{}", host)
}

fn default_device_name() -> String {
    if let Ok(name) = std::env::var("SENTINEL_DEVICE_NAME") {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    // Автоматическое определение модели устройства по /etc/hostname и /proc/device-tree/model
    let hostname = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let model = std::fs::read_to_string("/proc/device-tree/model").unwrap_or_default();
    let combined = format!("{} {}", hostname, model).to_lowercase();

    if combined.contains("mini2") || combined.contains("mini_2") {
        "Яндекс Станция Мини 2".to_string()
    } else if combined.contains("mini") {
        "Яндекс Станция Мини".to_string()
    } else if combined.contains("midi") {
        "Яндекс Станция Миди".to_string()
    } else if combined.contains("micro") || combined.contains("light") {
        "Яндекс Станция Лайт".to_string()
    } else if combined.contains("max") {
        "Яндекс Станция Макс".to_string()
    } else if combined.contains("station2") || combined.contains("station_2") {
        "Яндекс Станция 2".to_string()
    } else {
        "Яндекс.Станция (Sentinel)".to_string()
    }
}

fn default_device_type() -> String {
    "player".to_string()
}

fn default_audio_device() -> String {
    "default".to_string()
}

fn default_volume() -> f32 {
    0.7
}

fn default_true() -> bool {
    true
}

fn default_ping_interval() -> u64 {
    15
}

impl Default for StationConfig {
    fn default() -> Self {
        Self {
            server_url: default_server_url(),
            auth_token: "".to_string(),
            device_id: default_device_id(),
            device_name: default_device_name(),
            device_type: default_device_type(),
            audio_device: default_audio_device(),
            initial_volume: default_volume(),
            visualizer_enabled: true,
            led_matrix_path: None,
            auto_reconnect: true,
            ping_interval_secs: 15,
            buttons_enabled: true,
            input_device_path: default_input_device(),
            audio_routing: default_audio_routing(),
            display_brightness: default_brightness(),
            timezone_offset_hours: default_timezone_offset(),
            track_animation_style: default_track_animation_style(),
            equalizer_mode: default_equalizer_mode(),
            ducking_volume: default_ducking_volume(),
            startup_greeting: false,
            allow_insecure_ssl: false,
            tls_ca_cert_path: None,
            tls_cert_sha256: None,
            target_device_id: None,
        }
    }
}

impl StationConfig {
    /// Поиск и загрузка файла конфигурации
    pub fn load(explicit_path: Option<&Path>) -> Result<Self> {
        let candidate_paths = [
            explicit_path.map(|p| p.to_path_buf()),
            Some(PathBuf::from("config.toml")),
            Some(PathBuf::from("/data/opt/sentinel-station/config.toml")),
            Some(PathBuf::from("/etc/sentinel-station/config.toml")),
        ];

        for opt_path in candidate_paths.into_iter().flatten() {
            if opt_path.exists() {
                info!("Загрузка конфигурации из: {}", opt_path.display());
                let content = fs::read_to_string(&opt_path)
                    .with_context(|| format!("Не удалось прочитать файл {}", opt_path.display()))?;
                let config: StationConfig = toml::from_str(&content)
                    .with_context(|| format!("Ошибка разбора TOML в {}", opt_path.display()))?;
                return Ok(config);
            }
        }

        // Если файл не найден, создаем шаблон по умолчанию
        let default_cfg = StationConfig::default();
        let target_path = explicit_path.unwrap_or_else(|| Path::new("config.toml"));
        if let Ok(toml_str) = toml::to_string_pretty(&default_cfg) {
            let _ = fs::write(target_path, toml_str);
            info!("Создан шаблон конфигурации по умолчанию: {}", target_path.display());
        }

        Ok(default_cfg)
    }

    /// Формирование полного WebSocket URL для Sentinel Connect
    pub fn websocket_url(&self) -> Result<String> {
        let mut u = url::Url::parse(&self.server_url)
            .map_err(|e| anyhow::anyhow!("Неверный server_url: {}", e))?;

        let scheme = match u.scheme() {
            "https" | "wss" => "wss",
            _ => "ws",
        };
        u.set_scheme(scheme)
            .map_err(|_| anyhow::anyhow!("Не удалось установить схему {}", scheme))?;

        u.set_path("/api/remote/ws");
        u.query_pairs_mut()
            .clear()
            .append_pair("device_id", &self.device_id)
            .append_pair("device_name", &self.device_name)
            .append_pair("device_type", &self.device_type);

        Ok(u.to_string())
    }

    /// Формирование полного HTTP URL для указанного API-пути сервера
    pub fn endpoint_url(&self, path: &str) -> String {
        let base = self.server_url.trim_end_matches('/');
        if path.is_empty() {
            base.to_string()
        } else if path.starts_with('/') {
            format!("{}{}", base, path)
        } else {
            format!("{}/{}", base, path)
        }
    }

    /// Формирование полного HTTP URL для аудиопотока трека
    pub fn stream_url(&self, track_id: i64) -> String {
        self.endpoint_url(&format!("/api/stream/{}", track_id))
    }

    /// Формирование полного HTTP URL для обложки трека
    pub fn cover_url(&self, track_id: i64) -> String {
        self.endpoint_url(&format!("/api/covers/{}", track_id))
    }

    /// Формирует значение HTTP-заголовка Authorization: Bearer <token>
    pub fn bearer_auth_header(&self) -> Option<String> {
        if self.auth_token.is_empty() {
            None
        } else {
            Some(format!("Bearer {}", self.auth_token))
        }
    }

    /// Применение токена авторизации к исходящему HTTP-запросу
    pub fn apply_auth(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.bearer_auth_header() {
            Some(val) => request.header("Authorization", val),
            None => request,
        }
    }

    /// Создание настроенного HTTP-клиента с учётом TLS CA/pinning, allow_insecure_ssl и таймаута
    pub fn build_http_client(&self, timeout: Option<Duration>) -> Result<reqwest::Client> {
        let mut builder = reqwest::Client::builder().connect_timeout(Duration::from_secs(10));
        if let Some(t) = timeout {
            builder = builder.timeout(t);
        }

        if self.tls_cert_sha256.as_ref().is_some_and(|s| !s.trim().is_empty())
            || self.tls_ca_cert_path.as_ref().is_some_and(|s| !s.trim().is_empty())
        {
            let tls_cfg = self.build_rustls_client_config()?.ok_or_else(|| {
                anyhow::anyhow!("Не удалось собрать TLS конфигурацию из tls_ca_cert_path / tls_cert_sha256")
            })?;
            builder = builder.use_preconfigured_tls((*tls_cfg).clone());
        } else if self.allow_insecure_ssl {
            tracing::warn!(
                "⚠️ TLS проверка SSL-сертификата отключена (allow_insecure_ssl = true). Рекомендуется указать tls_ca_cert_path или tls_cert_sha256."
            );
            builder = builder
                .danger_accept_invalid_certs(true)
                .danger_accept_invalid_hostnames(true);
        }
        Ok(builder.build()?)
    }

    /// Формирует кастомный `rustls::ClientConfig` для CA/pinning или явного `allow_insecure_ssl`
    pub fn build_rustls_client_config(&self) -> Result<Option<std::sync::Arc<rustls::ClientConfig>>> {
        crate::connect::tls::build_client_config(
            self.tls_ca_cert_path.as_deref(),
            self.tls_cert_sha256.as_deref(),
            self.allow_insecure_ssl,
        )
    }

    /// Построение авторизованного GET-запроса к эндпоинту сервера
    pub fn authorized_get(&self, client: &reqwest::Client, path: &str) -> reqwest::RequestBuilder {
        self.apply_auth(client.get(self.endpoint_url(path)))
    }

    /// Построение авторизованного POST-запроса команды удалённого управления к текущему устройству
    pub fn remote_command_request(
        &self,
        client: &reqwest::Client,
        command: &str,
        payload: serde_json::Value,
    ) -> reqwest::RequestBuilder {
        let endpoint = self.endpoint_url("/api/remote/command");
        let target_id = self.target_device_id.as_deref().unwrap_or(&self.device_id);
        let req = client.post(&endpoint).json(&serde_json::json!({
            "target_device_id": target_id,
            "command": command,
            "payload": payload,
        }));
        self.apply_auth(req)
    }

    /// Создание клонированной конфигурации для режима TUI-контроллера (remote)
    pub fn as_tui_remote_config(&self) -> Self {
        let mut tui_cfg = self.clone();
        tui_cfg.target_device_id = Some(self.device_id.clone());
        tui_cfg.device_id = format!("{}-tui", self.device_id);
        tui_cfg.device_name = format!("{} (TUI)", self.device_name);
        tui_cfg.device_type = "remote".to_string();
        tui_cfg
    }

    /// Целевой device_id для фильтрации событий в TUI (если задан)
    pub fn tui_target_device_id(&self) -> Option<&str> {
        self.target_device_id.as_deref()
    }

    pub fn device_id_str(&self) -> &str {
        &self.device_id
    }

    /// Проверка совпадения идентификатора устройства с текущим устройством конфигурации
    pub fn is_same_device(&self, other_id: Option<&str>) -> bool {
        other_id == Some(self.device_id.as_str())
    }

    /// Вывод сводки подключения к серверу для CLI-команды `status`
    pub fn print_status_summary(&self) {
        println!("Сервер: {}", self.server_url);
        println!("Имя устройства: {}", self.device_name);
        println!("ID устройства: {}", self.device_id);
    }

    /// Строковое описание устройства и сервера для лога запуска
    pub fn describe_identity(&self) -> String {
        format!("'{}' (id: {}, сервер: {})", self.device_name, self.device_id, self.server_url)
    }

    /// Отображаемые метки устройства и сервера для TUI-интерфейса
    pub fn tui_header_labels(&self) -> (&str, &str) {
        (&self.device_name, &self.server_url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> StationConfig {
        StationConfig {
            server_url: "https://music.local:8000/".to_string(),
            auth_token: "tok_secret".to_string(),
            device_id: "station-1".to_string(),
            device_name: "Гостиная".to_string(),
            device_type: "player".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_endpoint_and_media_urls() {
        let cfg = sample_config();
        assert_eq!(cfg.endpoint_url(""), "https://music.local:8000");
        assert_eq!(cfg.endpoint_url("/api/system/version"), "https://music.local:8000/api/system/version");
        assert_eq!(cfg.stream_url(42), "https://music.local:8000/api/stream/42");
        assert_eq!(cfg.cover_url(42), "https://music.local:8000/api/covers/42");
    }

    #[test]
    fn test_websocket_url_and_identity() {
        let cfg = sample_config();
        let ws = cfg.websocket_url().unwrap();
        assert!(ws.starts_with("wss://music.local:8000/api/remote/ws?"));
        assert!(!ws.contains("token="));
        assert!(ws.contains("device_id=station-1"));
        assert!(cfg.is_same_device(Some("station-1")));
        assert!(!cfg.is_same_device(Some("other")));

        let tui = cfg.as_tui_remote_config();
        assert!(tui.is_same_device(Some("station-1-tui")));
        assert_eq!(tui.tui_target_device_id(), Some("station-1"));
        assert_eq!(tui.device_id_str(), "station-1-tui");
        let (tui_name, tui_server) = tui.tui_header_labels();
        assert_eq!(tui_name, "Гостиная (TUI)");
        assert_eq!(tui_server, "https://music.local:8000/");
    }
}
