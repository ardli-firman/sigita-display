#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]

mod alert_wnd;
mod app_info;
mod autostart;
mod config;
mod display;
mod health;
mod host;
mod instance;
mod monitor;
mod overlay;
mod settings_ui;
mod tray;

use anyhow::Result;
use crate::instance::{IpcCommand, SingleInstanceGuard};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_uninstall = args.iter().any(|a| a == "--uninstall");
    let is_confirmed = args.iter().any(|a| a == "--confirmed");
    let is_settings = args.iter().any(|a| a == "--settings");
    let is_autostart = args.iter().any(|a| a == "--autostart");

    if is_uninstall {
        app_info::init_logging("uninstall");
        return autostart::run_uninstall(is_confirmed);
    }

    if is_settings {
        app_info::init_logging("settings");
        settings_ui::run_settings_window();
        return Ok(());
    }

    app_info::init_logging("host");

    // Pastikan hanya 1 Host daemon yang aktif; jika sudah berjalan, buka Pengaturan saja.
    let _guard = match SingleInstanceGuard::acquire()? {
        Some(g) => g,
        None => {
            tracing::info!("Sigita Display sudah berjalan di tray; mengarahkan ke Pengaturan.");
            if !is_autostart {
                let _ = instance::send_command(&IpcCommand::OpenSettings);
            }
            return Ok(());
        }
    };

    tracing::info!(
        "Memulai {} v{} (autostart={})",
        app_info::APP_NAME,
        app_info::APP_VERSION,
        is_autostart
    );

    host::run_host(is_autostart)
}
