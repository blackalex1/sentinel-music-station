use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tracing::info;

const PRIMARY_STATE_PATH: &str = "/data/opt/sentinel-station/volume.state";
const FALLBACK_STATE_PATH: &str = "volume.state";

static HAS_HARDWARE_MIXER: AtomicBool = AtomicBool::new(false);
static ROUTING_SYNC_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Возвращает true, если на устройстве доступен аппаратный ALSA микшер MasterHW.
pub fn has_hardware_mixer() -> bool {
    HAS_HARDWARE_MIXER.load(Ordering::Relaxed)
}

/// Проверяет наличие аппаратного ALSA микшера MasterHW (синхронно).
pub fn probe_hardware_mixer() -> bool {
    let available = std::process::Command::new("amixer")
        .args(["-c", "0", "sget", "MasterHW"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    HAS_HARDWARE_MIXER.store(available, Ordering::Relaxed);
    available
}

/// Загружает сохраненную громкость из файла состояния на диске
pub fn load_persisted_volume() -> Option<f32> {
    for p in [PRIMARY_STATE_PATH, FALLBACK_STATE_PATH] {
        if let Ok(content) = std::fs::read_to_string(p) {
            if let Ok(vol) = content.trim().parse::<f32>() {
                if (0.0..=1.0).contains(&vol) {
                    tracing::info!("💾 Восстановлена сохраненная громкость: {:.0}% (из {})", vol * 100.0, p);
                    return Some(vol);
                }
            }
        }
    }
    None
}

/// Сохраняет текущую громкость в файл состояния на постоянном диске
pub fn save_persisted_volume(vol: f32) {
    let clamped = vol.clamp(0.0, 1.0);
    let s = format!("{:.3}\n", clamped);
    let path = if std::path::Path::new("/data/opt/sentinel-station").is_dir() {
        PRIMARY_STATE_PATH
    } else {
        FALLBACK_STATE_PATH
    };
    if let Err(e) = std::fs::write(path, s) {
        tracing::warn!("Не удалось сохранить громкость в {}: {}", path, e);
    }
}

/// Проверяет, вставлен ли 3.5мм аудиокабель (AUX / наушники) в разъем колонки
pub fn is_headphone_plugged() -> bool {
    let output = std::process::Command::new("amixer")
        .args(["-c", "0", "cget", "iface=CARD,name='Headphones Jack'"])
        .output();

    if let Ok(out) = output {
        let text = String::from_utf8_lossy(&out.stdout);
        text.contains("values=on")
    } else {
        false
    }
}

/// Синхронизирует аппаратные переключатели ALSA между встроенным динамиком и 3.5мм разъемом AUX:
/// - "auto" (по умолчанию): если вставлен Jack -> AUX on, SPK off; если вынут -> AUX off, SPK on
/// - "both": одновременно включены и динамик Станции, и 3.5мм разъем AUX
/// - "speaker": только встроенный динамик
/// - "aux": только разъем AUX
pub fn sync_hardware_routing(last_state: &mut Option<bool>, routing_mode: &str) {
    if routing_mode != "auto" {
        if last_state.is_some() {
            return;
        }
        *last_state = Some(true);
        match routing_mode {
            "speaker" => {
                info!("📢 Режим звука: только встроенный динамик");
                let _ = std::process::Command::new("amixer").args(["-c", "0", "sset", "AUX Headphone", "off"]).output();
                let _ = std::process::Command::new("amixer").args(["-c", "0", "sset", "SPK Master", "on"]).output();
            }
            "aux" => {
                info!("🎧 Режим звука: только 3.5мм разъем (AUX)");
                let _ = std::process::Command::new("amixer").args(["-c", "0", "sset", "AUX Headphone", "on"]).output();
                let _ = std::process::Command::new("amixer").args(["-c", "0", "sset", "SPK Master", "off"]).output();
            }
            "both" => {
                info!("🔊 Режим звука: параллельно встроенный динамик и 3.5мм разъем (AUX)");
                let _ = std::process::Command::new("amixer").args(["-c", "0", "sset", "AUX Headphone", "on"]).output();
                let _ = std::process::Command::new("amixer").args(["-c", "0", "sset", "SPK Master", "on"]).output();
            }
            _ => {}
        }
        return;
    }

    let plugged = is_headphone_plugged();
    if Some(plugged) == *last_state {
        return;
    }

    *last_state = Some(plugged);
    if plugged {
        info!("🎧 Обнаружен кабель 3.5мм (AUX): звук перенаправлен в разъем AUX, внутренний динамик выключен");
        let _ = std::process::Command::new("amixer").args(["-c", "0", "sset", "AUX Headphone", "on"]).output();
        let _ = std::process::Command::new("amixer").args(["-c", "0", "sset", "SPK Master", "off"]).output();
    } else {
        info!("📢 Кабель 3.5мм отключен: воспроизведение переключено на встроенный динамик Станции");
        let _ = std::process::Command::new("amixer").args(["-c", "0", "sset", "AUX Headphone", "off"]).output();
        let _ = std::process::Command::new("amixer").args(["-c", "0", "sset", "SPK Master", "on"]).output();
    }
}

/// Запускает синхронизацию маршрутизации звука в отдельном блокирующем потоке без торможения tokio.
pub fn spawn_sync_hardware_routing(last_state: Arc<Mutex<Option<bool>>>, routing_mode: String) {
    if ROUTING_SYNC_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let task = move || {
        let mut guard = match last_state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        sync_hardware_routing(&mut guard, &routing_mode);
        ROUTING_SYNC_IN_FLIGHT.store(false, Ordering::Release);
    };

    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::spawn_blocking(task);
    } else {
        task();
    }
}

/// Устанавливает громкость через аппаратный супервайзер hardvold:
/// hardvold транслирует значение MasterHW в физические усилители SPK Master и AUX DAC с точными кривыми dB
pub fn set_hardware_volume(volume: f32) {
    let percent = (volume.clamp(0.0, 1.0) * 100.0).round() as u32;
    let pct_str = format!("{}%", percent);

    let apply_mixers = move || {
        let hw_ok = std::process::Command::new("amixer")
            .args(["-c", "0", "sset", "MasterHW", &pct_str])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        HAS_HARDWARE_MIXER.store(hw_ok, Ordering::Relaxed);
        if hw_ok {
            let _ = std::process::Command::new("amixer")
                .args(["-c", "0", "sset", "Master", "100%"])
                .output();
        }
    };

    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::spawn_blocking(apply_mixers);
    } else {
        apply_mixers();
    }
}
