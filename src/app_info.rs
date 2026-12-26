use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use tracing_subscriber::fmt::writer::MakeWriterExt;

pub const APP_NAME: &str = "Sigita Display";
pub const APP_ID: &str = "sigita-display";
pub const APP_PUBLISHER: &str = "Sigita";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const REG_RUN_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const REG_RUN_VALUE: &str = "SigitaDisplay";
pub const REG_UNINSTALL_PATH: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\SigitaDisplay";

pub const SINGLE_INSTANCE_MUTEX: &str = "Local\\SigitaDisplay_SingleInstance_Mutex_v1";
pub const IPC_PIPE_NAME: &str = r"\\.\pipe\SigitaDisplayIpcV1";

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

pub fn webview_data_dir() -> PathBuf {
    local_data_dir().join("webview2")
}

pub fn logs_dir() -> PathBuf {
    local_data_dir().join("logs")
}

pub fn host_log_path() -> PathBuf {
    logs_dir().join(format!("{APP_ID}-host.log"))
}

pub fn read_recent_host_logs(max_lines: usize) -> String {
    let path = host_log_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return format!(
            "Belum ada log di {}.\nLog akan terisi otomatis saat Host berjalan.",
            path.display()
        );
    };
    let lines: Vec<&str> = raw.lines().collect();
    if lines.is_empty() {
        return "Log masih kosong.".to_string();
    }
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

pub fn clear_host_logs() -> std::io::Result<()> {
    let path = host_log_path();
    if path.exists() {
        // Gunakan truncate (bukan remove_file) agar aman di Windows walau proses Host sedang membuka handle append
        OpenOptions::new().write(true).truncate(true).open(&path)?;
    }
    Ok(())
}

pub fn status_path() -> PathBuf {
    local_data_dir().join("runtime_status.json")
}

pub fn ensure_app_dirs() -> std::io::Result<()> {
    fs::create_dir_all(config_dir())?;
    fs::create_dir_all(webview_data_dir())?;
    fs::create_dir_all(logs_dir())?;
    Ok(())
}

pub fn init_logging(role: &str) {
    let _ = fs::create_dir_all(logs_dir());
    let log_file_path = logs_dir().join(format!("{APP_ID}-{role}.log"));

    // Rotate log if > 2 MB
    if let Ok(meta) = fs::metadata(&log_file_path) {
        if meta.len() > 2 * 1024 * 1024 {
            let old = logs_dir().join(format!("{APP_ID}-{role}.old.log"));
            let _ = fs::remove_file(&old);
            let _ = fs::rename(&log_file_path, &old);
        }
    }

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_file_path);

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    match file {
        Ok(file) => {
            let writer = std::sync::Mutex::new(file);
            let _ = tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_ansi(false)
                .with_writer(writer.and(std::io::stderr))
                .try_init();
        }
        Err(_) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .try_init();
        }
    }
}
