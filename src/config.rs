use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use url::Url;

use crate::app_info;

pub const DEFAULT_DISPLAY_ZOOM_PERCENT: u32 = 100;
pub const MIN_DISPLAY_ZOOM_PERCENT: u32 = 50;
pub const MAX_DISPLAY_ZOOM_PERCENT: u32 = 200;
pub const DISPLAY_ZOOM_STEP_PERCENT: u32 = 5;

pub fn clamp_display_zoom_percent(value: u32) -> u32 {
    value.clamp(MIN_DISPLAY_ZOOM_PERCENT, MAX_DISPLAY_ZOOM_PERCENT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorSelectionMode {
    /// Otomatis pilih monitor non-primary pertama yang aktif (aman untuk iGPU maupun VGA external).
    AutoSecondary,
    /// Pilih monitor spesifik berdasarkan hardware device path / EDID + GPU adapter.
    Specific,
}

impl Default for MonitorSelectionMode {
    fn default() -> Self {
        Self::AutoSecondary
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub queue_url: String,
    pub monitor_mode: MonitorSelectionMode,
    /// Hardware Monitor Device Path dari Windows CCD DisplayConfig (stabil lintas reboot / VGA).
    pub preferred_monitor_id: Option<String>,
    /// Label human-readable (nama monitor + GPU adapter) sebagai fallback & tampilan UI.
    pub preferred_monitor_label: Option<String>,
    pub auto_start: bool,
    pub startup_delay_secs: u32,
    pub always_on_top: bool,
    pub prevent_sleep: bool,
    pub retry_interval_secs: u32,
    pub display_enabled: bool,
    /// Skala tampilan TV dalam persen (50% - 200%, default 100%) untuk web antrean yang non-responsif atau terlalu besar.
    pub display_zoom_percent: u32,
    /// Opsional: endpoint data/API SIMRS yang ikut dipantau agar error AJAX 500/502/504 terdeteksi
    /// walau halaman utama masih mengembalikan 200 OK.
    pub health_check_url: Option<String>,
    /// Default false (wajib validasi sertifikat HTTPS sesuai browser/Windows store).
    /// Hanya aktifkan secara sadar bila server SIMRS lokal memakai self-signed SSL tanpa CA terpercaya.
    pub allow_insecure_https_health_check: bool,
    /// Disinkronkan dengan Legacy Engine agar path browser kustom tidak hilang saat config disimpan dari Modern.
    pub browser_path: Option<String>,
    /// Menjaga field tambahan masa depan tetap utuh lintas versi/engine.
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
        let path = app_info::config_path();
        let mut cfg = match fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<AppConfig>(&raw).unwrap_or_else(|e| {
                tracing::warn!("Gagal parse config ({e}), menggunakan default.");
                Self::default()
            }),
            Err(_) => Self::default(),
        };
        cfg.display_zoom_percent = clamp_display_zoom_percent(cfg.display_zoom_percent);
        cfg
    }

    pub fn save(&self) -> Result<()> {
        app_info::ensure_app_dirs()?;
        let path = app_info::config_path();
        let tmp = path.with_extension("json.tmp");
        let mut normalized = self.clone();
        normalized.display_zoom_percent = clamp_display_zoom_percent(normalized.display_zoom_percent);
        let content = serde_json::to_string_pretty(&normalized)?;
        fs::write(&tmp, content).with_context(|| format!("Gagal menulis {}", tmp.display()))?;
        fs::rename(&tmp, &path).or_else(|_| {
            let _ = fs::remove_file(&path);
            fs::rename(&tmp, &path)
        })?;
        Ok(())
    }

    pub fn has_valid_url(&self) -> bool {
        normalize_and_validate_url(&self.queue_url).is_ok()
    }
}

/// Normalisasi & validasi URL website antrian local network.
/// Contoh valid:
/// - `http://192.168.1.10:8080/antrian`
/// - `https://antrian.local`
/// - `192.168.1.10/display` -> otomatis jadi `http://192.168.1.10/display`
pub fn normalize_and_validate_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("URL website antrian belum diisi."));
    }

    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };

    let parsed = Url::parse(&candidate)
        .map_err(|e| anyhow!("Format URL tidak valid: {e}"))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => return Err(anyhow!("Skema URL '{other}' tidak didukung; gunakan http:// atau https://.")),
    }

    if parsed.host_str().is_none() {
        return Err(anyhow!("URL harus memiliki host atau alamat IP (contoh: http://192.168.1.10/antrian)."));
    }

    Ok(parsed.to_string())
}

/// Normalisasi URL opsional (kosong = `Ok(None)`, selain itu divalidasi sama ketat seperti `queue_url`).
pub fn normalize_optional_url(raw: &str) -> Result<Option<String>> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    normalize_and_validate_url(raw).map(Some)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayStateKind {
    NoUrl,
    WaitingForSecondScreen,
    Connecting,
    Active,
    Reconnecting,
    Hidden,
    PreviewPrimary,
    WebViewError,
}

impl Default for DisplayStateKind {
    fn default() -> Self {
        Self::NoUrl
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeStatus {
    pub state: DisplayStateKind,
    pub status_text: String,
    pub active_monitor_label: Option<String>,
    pub active_adapter_name: Option<String>,
    pub preview_on_primary: bool,
    pub display_enabled: bool,
    pub monitor_count: usize,
    pub emergency_hotkey: Option<String>,
    /// Counter generasi setiap kali Pintasan Darurat aktif (mencegah konfirmasi Preview basi menimpa).
    pub emergency_hide_gen: u64,
    pub last_error: Option<String>,
    pub updated_at: String,
}

impl Default for RuntimeStatus {
    fn default() -> Self {
        Self {
            state: DisplayStateKind::NoUrl,
            status_text: "Belum dikonfigurasi".to_string(),
            active_monitor_label: None,
            active_adapter_name: None,
            preview_on_primary: false,
            display_enabled: true,
            monitor_count: 1,
            emergency_hotkey: None,
            emergency_hide_gen: 0,
            last_error: None,
            updated_at: String::new(),
        }
    }
}

impl RuntimeStatus {
    pub fn save_snapshot(&self) {
        let _ = app_info::ensure_app_dirs();
        let path = app_info::status_path();
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, json);
        }
    }

    pub fn load_snapshot() -> Option<Self> {
        let raw = fs::read_to_string(app_info::status_path()).ok()?;
        serde_json::from_str(&raw).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_accepts_lan_ip_without_scheme() {
        let got = normalize_and_validate_url("192.168.1.50:8080/antrian").unwrap();
        assert_eq!(got, "http://192.168.1.50:8080/antrian");
    }

    #[test]
    fn url_validation_rejects_empty_and_bad_scheme() {
        assert!(normalize_and_validate_url("   ").is_err());
        assert!(normalize_and_validate_url("ftp://192.168.1.10").is_err());
    }

    #[test]
    fn config_preserves_legacy_browser_path_and_extra_fields() {
        let json = r#"{
            "queue_url": "http://192.168.1.10/antrian",
            "browser_path": "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
            "future_flag": true
        }"#;
        let parsed: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(
            parsed.browser_path.as_deref(),
            Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe")
        );
        let reserialized = serde_json::to_string(&parsed).unwrap();
        let reparsed: AppConfig = serde_json::from_str(&reserialized).unwrap();
        assert_eq!(reparsed.browser_path, parsed.browser_path);
        assert_eq!(reparsed.extra.get("future_flag"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(reparsed.display_zoom_percent, DEFAULT_DISPLAY_ZOOM_PERCENT);
    }

    #[test]
    fn default_config_enables_always_on_top_and_autostart() {
        let cfg = AppConfig::default();
        assert!(cfg.always_on_top);
        assert!(cfg.auto_start);
        assert!(cfg.prevent_sleep);
        assert!(cfg.display_enabled);
        assert!(cfg.health_check_url.is_none());
        assert!(!cfg.allow_insecure_https_health_check);
        assert_eq!(normalize_optional_url("   ").unwrap(), None);
        assert_eq!(
            normalize_optional_url("192.168.1.10/api/antrian").unwrap().as_deref(),
            Some("http://192.168.1.10/api/antrian")
        );
        assert_eq!(cfg.display_zoom_percent, DEFAULT_DISPLAY_ZOOM_PERCENT);
        assert_eq!(clamp_display_zoom_percent(10), MIN_DISPLAY_ZOOM_PERCENT);
        assert_eq!(clamp_display_zoom_percent(85), 85);
        assert_eq!(clamp_display_zoom_percent(500), MAX_DISPLAY_ZOOM_PERCENT);
    }
}
