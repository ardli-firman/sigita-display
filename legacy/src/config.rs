use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

pub const APP_ID: &str = "sigita-display";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const DEFAULT_DISPLAY_ZOOM_PERCENT: u32 = 100;
pub const MIN_DISPLAY_ZOOM_PERCENT: u32 = 50;
pub const MAX_DISPLAY_ZOOM_PERCENT: u32 = 200;

pub fn clamp_display_zoom_percent(value: u32) -> u32 {
    value.clamp(MIN_DISPLAY_ZOOM_PERCENT, MAX_DISPLAY_ZOOM_PERCENT)
}

pub const REG_RUN_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const REG_RUN_VALUE: &str = "SigitaDisplay";
pub const REG_UNINSTALL_PATH: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\SigitaDisplay";

pub const SINGLE_INSTANCE_MUTEX: &str = "Local\\SigitaDisplay_SingleInstance_Mutex_v1";
pub const HOST_WND_CLASS: &str = "SigitaDisplayLegacyHostWindow";
pub const WM_APP_OPEN_SETTINGS: u32 = 0x8000 + 40;
pub const WM_APP_QUIT: u32 = 0x8000 + 41;

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(|p| PathBuf::from(p).join("AppData").join("Roaming"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(APP_ID)
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn local_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(|p| PathBuf::from(p).join("AppData").join("Local"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(APP_ID)
}

pub fn browser_profile_dir() -> PathBuf {
    local_data_dir().join("browser-profile")
}

pub fn ensure_app_dirs() -> std::io::Result<()> {
    fs::create_dir_all(config_dir())?;
    fs::create_dir_all(browser_profile_dir())?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorSelectionMode {
    AutoSecondary,
    Specific,
}

impl Default for MonitorSelectionMode {
    fn default() -> Self {
        Self::AutoSecondary
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayStateKind {
    NoUrl,
    WaitingForSecondScreen,
    Connecting,
    Active,
    Reconnecting,
    Hidden,
    PreviewPrimary,
    BrowserMissing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub queue_url: String,
    pub monitor_mode: MonitorSelectionMode,
    pub preferred_monitor_id: Option<String>,
    pub preferred_monitor_label: Option<String>,
    pub auto_start: bool,
    pub startup_delay_secs: u32,
    pub always_on_top: bool,
    pub prevent_sleep: bool,
    pub retry_interval_secs: u32,
    pub display_enabled: bool,
    /// Skala tampilan TV dalam persen (50% - 200%, default 100%) untuk web antrean yang non-responsif atau terlalu besar.
    pub display_zoom_percent: u32,
    /// Opsional: endpoint data/API SIMRS untuk mendeteksi kegagalan AJAX/API walau halaman utama 200 OK.
    pub health_check_url: Option<String>,
    /// Default false (validasi sertifikat HTTPS ketat sesuai trust store Windows).
    pub allow_insecure_https_health_check: bool,
    /// Opsional: path kustom ke chrome.exe / msedge.exe / chromium.exe (kosong = deteksi otomatis).
    pub browser_path: Option<String>,
    /// Menjaga field tambahan masa depan tetap utuh lintas engine.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            queue_url: String::new(),
            monitor_mode: MonitorSelectionMode::AutoSecondary,
            preferred_monitor_id: None,
            preferred_monitor_label: None,
            auto_start: true,
            startup_delay_secs: 4,
            always_on_top: true,
            prevent_sleep: true,
            retry_interval_secs: 5,
            display_enabled: true,
            display_zoom_percent: DEFAULT_DISPLAY_ZOOM_PERCENT,
            health_check_url: None,
            allow_insecure_https_health_check: false,
            browser_path: None,
            extra: BTreeMap::new(),
        }
    }
}

impl AppConfig {
    pub fn load() -> Self {
        let mut cfg = match fs::read_to_string(config_path()) {
            Ok(raw) => serde_json::from_str::<AppConfig>(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        };
        cfg.display_zoom_percent = clamp_display_zoom_percent(cfg.display_zoom_percent);
        cfg
    }

    pub fn save(&self) -> Result<(), String> {
        ensure_app_dirs().map_err(|e| format!("Gagal membuat folder config: {e}"))?;
        let path = config_path();
        let tmp = path.with_extension("json.tmp");
        let mut normalized = self.clone();
        normalized.display_zoom_percent =
            clamp_display_zoom_percent(normalized.display_zoom_percent);
        let content = serde_json::to_string_pretty(&normalized)
            .map_err(|e| format!("Gagal serialisasi: {e}"))?;
        fs::write(&tmp, content).map_err(|e| format!("Gagal menulis config: {e}"))?;
        if fs::rename(&tmp, &path).is_err() {
            let _ = fs::remove_file(&path);
            fs::rename(&tmp, &path).map_err(|e| format!("Gagal menyimpan config: {e}"))?;
        }
        Ok(())
    }

    pub fn has_valid_url(&self) -> bool {
        normalize_and_validate_url(&self.queue_url).is_ok()
    }
}

/// Validasi & normalisasi URL lokal tanpa dependency crate `url` (ramah binary kecil Win7).
pub fn normalize_and_validate_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL website antrian belum diisi.".to_string());
    }

    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };

    let (scheme, rest) = candidate
        .split_once("://")
        .ok_or_else(|| "Format URL tidak valid.".to_string())?;

    let scheme_lower = scheme.to_ascii_lowercase();
    if scheme_lower != "http" && scheme_lower != "https" {
        return Err(format!(
            "Skema '{scheme}' tidak didukung; gunakan http:// atau https://."
        ));
    }

    let authority = rest.split('/').next().unwrap_or("");
    let host_part = authority.split('@').last().unwrap_or("");
    let host = if host_part.starts_with('[') {
        host_part
    } else {
        host_part.split(':').next().unwrap_or("")
    };

    if host.is_empty() || host.contains(' ') {
        return Err(
            "Host / IP tidak valid (contoh: http://192.168.1.10:8080/antrian).".to_string(),
        );
    }

    Ok(format!("{scheme_lower}://{rest}"))
}

pub fn normalize_optional_url(raw: &str) -> Result<Option<String>, String> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    normalize_and_validate_url(raw).map(Some)
}

/// Mengekstrak (host, port) dari URL tervalidasi untuk probe konektivitas TCP LAN.
pub fn parse_host_port(valid_url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = valid_url.split_once("://")?;
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.split('@').last()?;

    if let Some(stripped) = host_port.strip_prefix('[') {
        let (host, after) = stripped.split_once(']')?;
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(default_port);
        return Some((host.to_string(), port));
    }

    if let Some((host, port_str)) = host_port.rsplit_once(':') {
        if let Ok(port) = port_str.parse::<u16>() {
            return Some((host.to_string(), port));
        }
    }

    Some((host_port.to_string(), default_port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_works() {
        assert_eq!(
            normalize_and_validate_url("192.168.1.10:8080/antrian").unwrap(),
            "http://192.168.1.10:8080/antrian"
        );
        assert!(normalize_and_validate_url("ftp://192.168.1.10").is_err());
        assert!(normalize_and_validate_url("   ").is_err());
    }

    #[test]
    fn host_port_parsing_works() {
        assert_eq!(
            parse_host_port("http://192.168.1.10:8080/antrian"),
            Some(("192.168.1.10".to_string(), 8080))
        );
        assert_eq!(
            parse_host_port("https://antrian.local/display"),
            Some(("antrian.local".to_string(), 443))
        );
    }

    #[test]
    fn default_config_enables_always_on_top_and_autostart() {
        let cfg = AppConfig::default();
        assert!(cfg.always_on_top);
        assert!(cfg.auto_start);
        assert!(cfg.prevent_sleep);
        assert!(cfg.display_enabled);
        assert_eq!(cfg.display_zoom_percent, DEFAULT_DISPLAY_ZOOM_PERCENT);
        assert_eq!(clamp_display_zoom_percent(10), MIN_DISPLAY_ZOOM_PERCENT);
        assert_eq!(clamp_display_zoom_percent(85), 85);
        assert_eq!(clamp_display_zoom_percent(500), MAX_DISPLAY_ZOOM_PERCENT);
    }
}
