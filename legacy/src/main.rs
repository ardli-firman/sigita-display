#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]

mod alert_wnd;
mod autostart;
mod browser;
mod config;
mod health;
mod logger;
mod monitor;
mod overlay;
mod settings_wnd;
mod tray;

use std::cell::RefCell;
use std::mem::zeroed;
use std::process::Command;
use std::ptr::null;
use std::time::Instant;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetTimer, TranslateMessage, MSG,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_POWERBROADCAST,
    WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
};

use crate::alert_wnd::{
    select_alert_spec, PrimaryAlertWindow, WM_ALERT_PRIMARY_ACTION,
};
use crate::autostart::{to_wide_null, SingleInstanceGuard};
use crate::browser::{apply_prevent_sleep, detect_browser, BrowserDisplay};
use crate::config::{
    normalize_and_validate_url, normalize_optional_url, AppConfig, DisplayStateKind,
    HOST_WND_CLASS, WM_APP_OPEN_SETTINGS, WM_APP_QUIT,
};
use crate::health::{HealthMonitor, HealthResult, WM_APP_HEALTH_UPDATE};
use crate::monitor::{enumerate_monitors, resolve_target_monitor, topology_signature, MonitorInfo};
use crate::overlay::StatusBackdrop;
use crate::settings_wnd::{
    WM_SETTINGS_APPLIED, WM_SETTINGS_CHECK_UPDATE, WM_SETTINGS_IDENTIFY,
    WM_SETTINGS_PREVIEW_TOGGLE, WM_SETTINGS_RELOAD, WM_SETTINGS_UNINSTALL,
};
use crate::tray::{
    show_context_menu_for_hwnd, TrayController, MENU_CHECK_UPDATE, MENU_IDENTIFY_SCREENS,
    MENU_OPEN_SETTINGS, MENU_PREVIEW_PRIMARY, MENU_QUIT, MENU_RELOAD, MENU_TOGGLE_DISPLAY,
    WM_TRAY_CALLBACK,
};

const TIMER_STARTUP_DELAY: usize = 1;
const TIMER_DISPLAY_DEBOUNCE: usize = 2;
const TIMER_WATCHDOG: usize = 3;
const TIMER_RECONNECT: usize = 4;
const TIMER_READY_ACK: usize = 5;
const TIMER_INITIAL_HEALTH_CHECK: usize = 6;

/// Batas waktu tunggu probe jaringan awal sebelum beralih ke state `Reconnecting`,
/// agar readiness ACK untuk updater (< 15 dtk) tidak pernah gagal hanya karena server LAN lambat.
const INITIAL_HEALTH_CHECK_TIMEOUT_SECS: u64 = 9;

const HOTKEY_EMERGENCY_HIDE: i32 = 1;
const EMERGENCY_HOTKEY_LABEL: &str = "Ctrl+Alt+Shift+S";
const EMERGENCY_HOTKEY_FALLBACK_LABEL: &str = "Ctrl+Alt+Shift+H";

fn apply_emergency_hide_config(config: &mut AppConfig, preview_on_primary: &mut bool) {
    *preview_on_primary = false;
    config.display_enabled = false;
}

/// Membatasi `Always on Top` saat Preview di Layar Utama apabila pintasan darurat global
/// gagal didaftarkan di OS, sehingga petugas tidak pernah terjebak di balik preview fullscreen.
fn effective_always_on_top(
    requested: bool,
    preview_on_primary: bool,
    has_emergency_hotkey: bool,
) -> bool {
    if preview_on_primary && !has_emergency_hotkey {
        false
    } else {
        requested
    }
}

thread_local! {
    static HOST: RefCell<Option<LegacyHost>> = const { RefCell::new(None) };
}

struct LegacyHost {
    hwnd: HWND,
    taskbar_created_msg: u32,
    config: AppConfig,
    monitors: Vec<MonitorInfo>,
    last_topology_sig: String,
    status_kind: DisplayStateKind,
    status_text: String,
    preview_on_primary: bool,
    startup_ready: bool,
    shutting_down: bool,
    ready_ack_sent: bool,
    emergency_hotkey: Option<String>,
    connecting_since: Option<Instant>,
    server_degraded_reason: Option<String>,
    pending_browser_restart: bool,
    tray: TrayController,
    browser: BrowserDisplay,
    backdrop: StatusBackdrop,
    alert: PrimaryAlertWindow,
    health: HealthMonitor,
}

impl LegacyHost {
    fn set_status(&mut self, kind: DisplayStateKind, text: String) {
        self.status_kind = kind;
        self.status_text = text.clone();
        self.tray.update_status(kind, &text);
        settings_wnd::update_status_banner(&text, self.preview_on_primary);

        if kind == DisplayStateKind::Connecting && self.startup_ready {
            if self.connecting_since.is_none() {
                self.connecting_since = Some(Instant::now());
            }
            unsafe {
                SetTimer(self.hwnd, TIMER_INITIAL_HEALTH_CHECK, 1000, None);
            }
        } else {
            self.connecting_since = None;
            unsafe {
                KillTimer(self.hwnd, TIMER_INITIAL_HEALTH_CHECK);
            }
        }

        if kind != DisplayStateKind::Active {
            self.server_degraded_reason = None;
        }

        self.sync_primary_alert();
        self.try_emit_ready_ack();
    }

    fn sync_primary_alert(&mut self) {
        if self.shutting_down {
            self.alert.hide();
            return;
        }
        let spec = select_alert_spec(
            self.status_kind,
            self.preview_on_primary,
            self.startup_ready,
            self.server_degraded_reason.is_some(),
        );
        self.alert.update(spec);
    }

    fn handle_alert_primary_action(&mut self, code: usize) {
        match code {
            1 => self.sync_display(false, false),
            2 => self.sync_display(true, true),
            3 => {
                self.config.display_enabled = true;
                let _ = self.config.save();
                self.sync_display(true, true);
            }
            _ => {}
        }
    }

    /// Mengirim readiness ACK ke updater HANYA ketika komponen aktual sudah terverifikasi:
    /// - `Active` / `PreviewPrimary`: browser benar-benar hidup (`is_running()`).
    /// - `WaitingForSecondScreen` / `Hidden` / `NoUrl` / `Reconnecting`: browser terdeteksi valid.
    /// - `Connecting` (`Checking`): TUNGGU hasil probe & launch browser — jangan ACK prematur!
    /// - `BrowserMissing` / launch gagal: kirim sinyal gagal `browser_missing` agar updater langsung rollback.
    fn try_emit_ready_ack(&mut self) {
        if self.ready_ack_sent || self.shutting_down {
            return;
        }
        if std::env::var("SIGITA_UPDATE_READY_TOKEN").is_err() {
            return;
        }

        let tag_opt = match self.status_kind {
            DisplayStateKind::Connecting => None, // Masih checking/startup -> tunggu!
            DisplayStateKind::BrowserMissing => Some("browser_missing"),
            DisplayStateKind::Active => {
                if self.browser.is_running() {
                    Some("active")
                } else {
                    Some("browser_missing")
                }
            }
            DisplayStateKind::PreviewPrimary => {
                if self.browser.is_running() {
                    Some("preview_primary")
                } else {
                    Some("browser_missing")
                }
            }
            DisplayStateKind::WaitingForSecondScreen => {
                if detect_browser(self.config.browser_path.as_deref()).is_some() {
                    Some("waiting_monitor")
                } else {
                    Some("browser_missing")
                }
            }
            DisplayStateKind::Hidden => {
                if detect_browser(self.config.browser_path.as_deref()).is_some() {
                    Some("hidden")
                } else {
                    Some("browser_missing")
                }
            }
            DisplayStateKind::NoUrl => {
                if detect_browser(self.config.browser_path.as_deref()).is_some() {
                    Some("no_url")
                } else {
                    Some("browser_missing")
                }
            }
            DisplayStateKind::Reconnecting => {
                // Server lokal offline bukan kegagalan binary/engine
                if detect_browser(self.config.browser_path.as_deref()).is_some() {
                    Some("reconnecting")
                } else {
                    Some("browser_missing")
                }
            }
        };

        if let Some(tag) = tag_opt {
            self.ready_ack_sent = true;
            write_update_ready_ack(tag);
        }
    }

    /// Menyinkronkan display dengan pemisahan tegas antara:
    /// - `force_restart_browser`: buka/restart browser dengan hasil health yang sudah ada,
    /// - `force_recheck_health`: minta background worker mengulang probe jaringan (`Checking`).
    fn sync_display(&mut self, force_restart_browser: bool, force_recheck_health: bool) {
        if self.shutting_down {
            return;
        }
        self.monitors = enumerate_monitors();
        self.last_topology_sig = topology_signature(&self.monitors);

        if !self.startup_ready {
            self.health.set_targets(
                Vec::new(),
                Vec::new(),
                self.config.retry_interval_secs,
                false,
                false,
            );
            self.set_status(
                DisplayStateKind::Connecting,
                format!("Menunggu startup ({} dtk)...", self.config.startup_delay_secs),
            );
            return;
        }

        if !self.config.display_enabled && !self.preview_on_primary {
            self.cancel_reconnect();
            self.pending_browser_restart = false;
            self.health.set_targets(
                Vec::new(),
                Vec::new(),
                self.config.retry_interval_secs,
                false,
                false,
            );
            self.browser.stop();
            self.backdrop.hide();
            apply_prevent_sleep(false);
            self.set_status(DisplayStateKind::Hidden, "Display disembunyikan".to_string());
            return;
        }

        let valid_url = match normalize_and_validate_url(&self.config.queue_url) {
            Ok(u) => u,
            Err(_) => {
                self.cancel_reconnect();
                self.pending_browser_restart = false;
                self.health.set_targets(
                    Vec::new(),
                    Vec::new(),
                    self.config.retry_interval_secs,
                    false,
                    false,
                );
                self.browser.stop();
                self.backdrop.hide();
                apply_prevent_sleep(false);
                self.set_status(DisplayStateKind::NoUrl, "URL antrian belum diatur".to_string());
                return;
            }
        };

        // Tidak pernah otomatis lompat ke layar utama bila second screen mati/dicabut!
        let Some(monitor) =
            resolve_target_monitor(&self.monitors, &self.config, self.preview_on_primary)
        else {
            self.cancel_reconnect();
            self.pending_browser_restart = false;
            self.health.set_targets(
                Vec::new(),
                Vec::new(),
                self.config.retry_interval_secs,
                false,
                false,
            );
            self.browser.stop();
            self.backdrop.hide();
            apply_prevent_sleep(false);
            self.set_status(
                DisplayStateKind::WaitingForSecondScreen,
                "Menunggu layar kedua tersambung...".to_string(),
            );
            return;
        };

        let eff_topmost = effective_always_on_top(
            self.config.always_on_top,
            self.preview_on_primary,
            self.emergency_hotkey.is_some(),
        );

        let Some(browser_exe) = detect_browser(self.config.browser_path.as_deref()) else {
            self.pending_browser_restart = false;
            self.health.set_targets(
                Vec::new(),
                Vec::new(),
                self.config.retry_interval_secs,
                false,
                false,
            );
            self.browser.stop();
            self.backdrop.show(
                &monitor,
                eff_topmost,
                "Browser Chrome / Edge Tidak Ditemukan",
                &valid_url,
                "Pasang Google Chrome / Microsoft Edge atau atur path browser di Pengaturan.",
            );
            self.set_status(
                DisplayStateKind::BrowserMissing,
                "Browser Chrome/Edge tidak ditemukan".to_string(),
            );
            return;
        };

        apply_prevent_sleep(self.config.prevent_sleep);
        let main_targets = vec![valid_url.clone()];
        let mut api_targets = Vec::new();
        if let Some(raw_hc) = self.config.health_check_url.as_deref() {
            if let Ok(Some(hc_url)) = normalize_optional_url(raw_hc) {
                api_targets.push(hc_url);
            }
        }
        // 100% NON-BLOCKING: pisahkan halaman utama vs `health_check_url` (API) agar redirect 302 pada API -> Unverified!
        self.health.set_targets(
            main_targets,
            api_targets,
            self.config.retry_interval_secs,
            self.config.allow_insecure_https_health_check,
            force_recheck_health,
        );

        match self.health.current_result() {
            HealthResult::Checking => {
                // Simpan permintaan restart browser manual agar tidak hilang saat health probe masih Checking
                if force_restart_browser {
                    self.pending_browser_restart = true;
                }
                if !self.browser.is_running() {
                    self.backdrop.show(
                        &monitor,
                        eff_topmost,
                        "Menghubungkan ke Server Antrian...",
                        &valid_url,
                        "Memeriksa koneksi jaringan lokal & status server antrian...",
                    );
                    self.set_status(
                        DisplayStateKind::Connecting,
                        "Memeriksa koneksi server lokal...".to_string(),
                    );
                }
                return;
            }
            HealthResult::Unhealthy(reason) => {
                // PENTING (SIMRS / AJAX): Bila browser antrian SUDAH TAMPIL di TV dengan URL yang sama,
                // JANGAN menutup/mengganti web antrian (termasuk saat tombol Muat Ulang ditekan sementara
                // server masih 500/502)! Pertahankan tampilan terakhir di TV sambil menampilkan Alert Persisten.
                let url_changed = self.browser.current_url() != valid_url;
                self.pending_browser_restart = false;
                if !url_changed
                    && self.browser.is_running()
                    && !self.browser.window_closed_by_user()
                {
                    logger::warn(&format!(
                        "Server SIMRS terganggu saat tampilan aktif ({reason}); browser TV tetap dipertahankan, alert layar utama ditampilkan."
                    ));
                    self.backdrop.hide();
                    let force_zorder = !self.preview_on_primary && !overlay::is_identify_active();
                    self.browser
                        .enforce_monitor_bounds(&monitor, eff_topmost, force_zorder);
                    self.server_degraded_reason = Some(reason);
                    let (kind, text) = if self.preview_on_primary {
                        (
                            DisplayStateKind::PreviewPrimary,
                            format!("Preview aktif di {}", monitor.short_label()),
                        )
                    } else {
                        (
                            DisplayStateKind::Active,
                            format!("Aktif di {}", monitor.short_label()),
                        )
                    };
                    self.status_kind = kind;
                    self.status_text = text.clone();
                    self.tray.update_status(kind, &text);
                    settings_wnd::update_status_banner(&text, self.preview_on_primary);
                    self.sync_primary_alert();
                    return;
                }
                self.server_degraded_reason = None;
                self.enter_reconnecting_state(&monitor, &valid_url, &reason);
                return;
            }
            HealthResult::Unverified(reason) => {
                logger::warn(&format!("Health check HTTPS tidak terverifikasi: {reason}"));
                // Jangan setujui restart browser paksa & jangan hapus status degraded saat HTTPS tidak terverifikasi,
                // namun tetap izinkan perpindahan ke URL baru bila petugas mengubah URL di Pengaturan!
                let url_changed = self.browser.current_url() != valid_url;
                self.pending_browser_restart = false;
                if !url_changed
                    && self.browser.is_running()
                    && !self.browser.window_closed_by_user()
                {
                    self.backdrop.hide();
                    let force_zorder = !self.preview_on_primary && !overlay::is_identify_active();
                    self.browser
                        .enforce_monitor_bounds(&monitor, eff_topmost, force_zorder);
                    let (kind, text) = if self.preview_on_primary {
                        (
                            DisplayStateKind::PreviewPrimary,
                            format!("Preview aktif di {}", monitor.short_label()),
                        )
                    } else {
                        (
                            DisplayStateKind::Active,
                            format!("Aktif di {}", monitor.short_label()),
                        )
                    };
                    self.status_kind = kind;
                    self.status_text = text.clone();
                    self.tray.update_status(kind, &text);
                    settings_wnd::update_status_banner(&text, self.preview_on_primary);
                    self.sync_primary_alert();
                    return;
                }
            }
            HealthResult::Healthy => {
                if self.server_degraded_reason.is_some() {
                    logger::info("Server SIMRS kembali sehat (200 OK); menyembunyikan alert layar utama.");
                    self.server_degraded_reason = None;
                    self.sync_primary_alert();
                }
            }
        }

        let target_zoom = config::clamp_display_zoom_percent(self.config.display_zoom_percent);
        let url_changed = self.browser.current_url() != valid_url;
        let zoom_changed = self.browser.current_zoom_percent() != target_zoom;
        let running = self.browser.is_running();
        let restart_now = force_restart_browser || self.pending_browser_restart;
        self.pending_browser_restart = false;

        if restart_now || url_changed || zoom_changed || !running {
            self.cancel_reconnect();
            self.backdrop.hide();
            logger::info(&format!(
                "Meluncurkan browser ke '{}' di {} (always_on_top={}, zoom={}%)",
                valid_url,
                monitor.short_label(),
                eff_topmost,
                target_zoom
            ));
            match self.browser.launch(
                &browser_exe,
                &valid_url,
                &monitor,
                eff_topmost,
                target_zoom,
            ) {
                Ok(()) => {
                    let (kind, text) = if self.preview_on_primary {
                        (
                            DisplayStateKind::PreviewPrimary,
                            format!("Preview aktif di {}", monitor.short_label()),
                        )
                    } else {
                        (
                            DisplayStateKind::Active,
                            format!("Aktif di {}", monitor.short_label()),
                        )
                    };
                    self.set_status(kind, text);
                }
                Err(e) => {
                    self.backdrop.show(
                        &monitor,
                        eff_topmost,
                        "Gagal Membuka Browser Display",
                        &valid_url,
                        &e,
                    );
                    self.set_status(DisplayStateKind::BrowserMissing, e);
                }
            }
        } else {
            self.backdrop.hide();
            let force_zorder = !self.preview_on_primary && !overlay::is_identify_active();
            self.browser
                .enforce_monitor_bounds(&monitor, eff_topmost, force_zorder);
            let (kind, text) = if self.preview_on_primary {
                (
                    DisplayStateKind::PreviewPrimary,
                    format!("Preview aktif di {}", monitor.short_label()),
                )
            } else {
                (
                    DisplayStateKind::Active,
                    format!("Aktif di {}", monitor.short_label()),
                )
            };
            self.set_status(kind, text);
        }
    }

    fn enter_reconnecting_state(&mut self, monitor: &MonitorInfo, url: &str, reason: &str) {
        self.browser.stop();
        let retry = self.config.retry_interval_secs.clamp(2, 60);
        let eff_topmost = effective_always_on_top(
            self.config.always_on_top,
            self.preview_on_primary,
            self.emergency_hotkey.is_some(),
        );
        self.backdrop.show(
            monitor,
            eff_topmost,
            "Menghubungkan ke Server Antrian...",
            url,
            &format!("{reason} • Mencoba ulang setiap {retry} detik."),
        );
        self.set_status(
            DisplayStateKind::Reconnecting,
            format!("Menghubungkan ulang ({retry} dtk)..."),
        );
        unsafe {
            SetTimer(self.hwnd, TIMER_RECONNECT, retry * 1000, None);
        }
    }

    fn cancel_reconnect(&self) {
        unsafe {
            KillTimer(self.hwnd, TIMER_RECONNECT);
        }
    }

    fn open_settings(&self) {
        settings_wnd::open_or_focus_settings(
            self.hwnd,
            &self.config,
            &self.status_text,
            self.preview_on_primary,
            self.emergency_hotkey.as_deref(),
        );
    }

    /// Pintasan darurat global (`Ctrl+Alt+Shift+S` atau fallback `Ctrl+Alt+Shift+H`):
    /// 1. Segera hentikan browser/backdrop terlebih dahulu agar layar petugas langsung bebas,
    /// 2. Simpan `display_enabled = false` ke disk dan laporkan bila penyimpanan gagal,
    /// 3. Buka jendela Pengaturan ke depan layar.
    fn trigger_emergency_hide(&mut self) -> Option<String> {
        let hk_label = self
            .emergency_hotkey
            .clone()
            .unwrap_or_else(|| "Pintasan Darurat".to_string());
        logger::warn(&format!(
            "Pintasan darurat ({hk_label}) ditekan! Menyembunyikan display & membuka Pengaturan."
        ));

        // 1. Sembunyikan layar dulu sebelum disk I/O + tandai agar dialog Preview tertunda dibatalkan
        settings_wnd::notify_emergency_hide();
        apply_emergency_hide_config(&mut self.config, &mut self.preview_on_primary);
        self.sync_display(false, false);

        // 2. Simpan konfigurasi & laporkan jika gagal
        let save_res = self.config.save();
        if let Err(ref e) = save_res {
            logger::warn(&format!(
                "Emergency hide berhasil menyembunyikan layar, tetapi gagal menyimpan config.json: {e}"
            ));
            self.set_status(
                DisplayStateKind::Hidden,
                format!("Display disembunyikan ({hk_label}), gagal menyimpan config!"),
            );
            self.tray.show_balloon(
                "Layar Disembunyikan (Gagal Simpan Config)",
                "Layar antrian sudah disembunyikan, namun config.json gagal disimpan. Display bisa muncul lagi setelah restart.",
            );
        } else {
            self.set_status(
                DisplayStateKind::Hidden,
                format!("Display disembunyikan (Pintasan Darurat {hk_label})"),
            );
            self.tray.show_balloon(
                "Layar Antrian Disembunyikan",
                &format!(
                    "Pintasan darurat {hk_label} aktif. Pengaturan dibuka agar Anda dapat memilih monitor yang tepat."
                ),
            );
        }

        // 3. Buka jendela Pengaturan (MessageBox error ditampilkan setelah borrow HOST dilepas!)
        self.open_settings();
        save_res.err()
    }

    fn handle_menu_cmd(&mut self, cmd: u32) {
        match cmd {
            MENU_OPEN_SETTINGS => self.open_settings(),
            MENU_RELOAD => self.sync_display(true, true),
            MENU_TOGGLE_DISPLAY => {
                self.config.display_enabled = !self.config.display_enabled;
                if !self.config.display_enabled {
                    self.preview_on_primary = false;
                }
                let _ = self.config.save();
                self.sync_display(false, false);
            }
            MENU_IDENTIFY_SCREENS => overlay::show_identify_overlays(),
            MENU_PREVIEW_PRIMARY => {
                self.preview_on_primary = !self.preview_on_primary;
                self.sync_display(false, false);
            }
            MENU_CHECK_UPDATE => launch_manual_updater(),
            MENU_QUIT => self.shutdown(),
            _ => {}
        }
    }

    /// Shutdown aman tanpa re-entrancy RefCell:
    /// TIDAK memanggil `DestroyWindow(self.hwnd)` saat borrow masih aktif!
    /// Cukup bersihkan resource + `PostQuitMessage(0)`, lalu `DestroyWindow` dipanggil setelah message loop berakhir.
    fn shutdown(&mut self) {
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;
        self.cancel_reconnect();
        unsafe {
            KillTimer(self.hwnd, TIMER_STARTUP_DELAY);
            KillTimer(self.hwnd, TIMER_DISPLAY_DEBOUNCE);
            KillTimer(self.hwnd, TIMER_WATCHDOG);
            KillTimer(self.hwnd, TIMER_READY_ACK);
            KillTimer(self.hwnd, TIMER_INITIAL_HEALTH_CHECK);
        }
        self.health.stop();
        self.alert.destroy();
        settings_wnd::destroy_settings_if_open();
        apply_prevent_sleep(false);
        self.browser.stop();
        self.backdrop.hide();
        self.tray.remove();
        unsafe {
            PostQuitMessage(0);
        }
    }
}

fn write_update_ready_ack(state_tag: &str) {
    if let Ok(token) = std::env::var("SIGITA_UPDATE_READY_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            let dir = config::local_data_dir().join("updates");
            let _ = std::fs::create_dir_all(&dir);
            let ack_path = dir.join("ready_ack.txt");
            let payload = format!(
                "{token}|{}|{}|{state_tag}",
                config::APP_VERSION,
                std::process::id()
            );
            let _ = std::fs::write(ack_path, payload);
        }
    }
}

fn launch_manual_updater() {
    if let Ok(launcher) = std::env::var("SIGITA_LAUNCHER_EXE") {
        let p = std::path::PathBuf::from(launcher.trim());
        if p.exists() {
            let _ = Command::new(p).arg("--check-update").spawn();
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_uninstall = args.iter().any(|a| a == "--uninstall");
    let is_confirmed = args.iter().any(|a| a == "--confirmed");
    let is_autostart = args.iter().any(|a| a == "--autostart");

    if is_uninstall {
        autostart::run_uninstall(is_confirmed);
        return;
    }

    let _guard = match SingleInstanceGuard::acquire() {
        Some(g) => g,
        None => {
            if !is_autostart {
                autostart::signal_running_host(WM_APP_OPEN_SETTINGS);
            }
            return;
        }
    };

    let config = AppConfig::load();
    logger::info(&format!(
        "Memulai Sigita Display Legacy v{} (autostart={}, always_on_top={}, url='{}')",
        config::APP_VERSION,
        is_autostart,
        config.always_on_top,
        config.queue_url
    ));
    let _ = autostart::register_installed_app();
    let _ = autostart::set_autostart(config.auto_start);

    let hinst = unsafe { GetModuleHandleW(null()) };
    let class_w = to_wide_null(HOST_WND_CLASS);
    let mut wc: WNDCLASSW = unsafe { zeroed() };
    wc.lpfnWndProc = Some(host_wnd_proc);
    wc.hInstance = hinst;
    wc.lpszClassName = class_w.as_ptr();
    unsafe {
        RegisterClassW(&wc);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_w.as_ptr(),
            null(),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            hinst,
            null(),
        )
    };
    if hwnd == 0 {
        return;
    }

    let tb_w = to_wide_null("TaskbarCreated");
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(tb_w.as_ptr()) };

    let tray = TrayController::new(hwnd);
    let monitors = enumerate_monitors();
    let last_topology_sig = topology_signature(&monitors);
    let health = HealthMonitor::start(hwnd);

    let need_delay = is_autostart && config.startup_delay_secs > 0;
    let should_open_settings = !is_autostart || !config.has_valid_url();

    // Daftarkan pintasan darurat global Ctrl+Alt+Shift+S, fallback ke Ctrl+Alt+Shift+H (Win7 SP1 / Win10 / Win11)
    // (hindari VK_F12 karena dicadangkan Windows untuk debugger).
    let registered_hotkey = unsafe {
        if RegisterHotKey(
            hwnd,
            HOTKEY_EMERGENCY_HIDE,
            MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
            b'S' as u32,
        ) != 0
        {
            logger::info(&format!(
                "Pintasan darurat global {EMERGENCY_HOTKEY_LABEL} aktif."
            ));
            Some(EMERGENCY_HOTKEY_LABEL.to_string())
        } else {
            logger::warn(&format!(
                "Pintasan darurat {EMERGENCY_HOTKEY_LABEL} gagal didaftarkan; mencoba fallback {EMERGENCY_HOTKEY_FALLBACK_LABEL}..."
            ));
            if RegisterHotKey(
                hwnd,
                HOTKEY_EMERGENCY_HIDE,
                MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
                b'H' as u32,
            ) != 0
            {
                logger::info(&format!(
                    "Pintasan darurat fallback {EMERGENCY_HOTKEY_FALLBACK_LABEL} aktif."
                ));
                Some(EMERGENCY_HOTKEY_FALLBACK_LABEL.to_string())
            } else {
                logger::warn(
                    "Semua pintasan darurat global gagal didaftarkan. Always on Top dibatasi saat Preview Layar Utama; gunakan Alt+F4 / Tray.",
                );
                None
            }
        }
    };

    let mut host = LegacyHost {
        hwnd,
        taskbar_created_msg,
        config,
        monitors,
        last_topology_sig,
        status_kind: DisplayStateKind::Connecting,
        status_text: "Memulai...".to_string(),
        preview_on_primary: false,
        startup_ready: !need_delay,
        shutting_down: false,
        ready_ack_sent: false,
        emergency_hotkey: registered_hotkey,
        connecting_since: None,
        server_degraded_reason: None,
        pending_browser_restart: false,
        tray,
        browser: BrowserDisplay::new(),
        backdrop: StatusBackdrop::new(),
        alert: PrimaryAlertWindow::create(hwnd),
        health,
    };

    host.sync_display(true, false);

    if need_delay {
        let delay_ms = host.config.startup_delay_secs.clamp(1, 60) * 1000;
        unsafe {
            SetTimer(hwnd, TIMER_STARTUP_DELAY, delay_ms, None);
        }
    }

    // Watchdog 2.5 detik: cek perubahan topologi monitor & jaga posisi tanpa mencuri fokus
    unsafe {
        SetTimer(hwnd, TIMER_WATCHDOG, 2500, None);
        // Konfirmasi kesiapan startup (khusus saat diluncurkan oleh updater) setelah message loop aktif 250ms
        if std::env::var("SIGITA_UPDATE_READY_TOKEN").is_ok() {
            SetTimer(hwnd, TIMER_READY_ACK, 250, None);
        }
    }

    if should_open_settings {
        host.open_settings();
    }

    HOST.with(|slot| {
        *slot.borrow_mut() = Some(host);
    });

    let mut msg: MSG = unsafe { zeroed() };
    while unsafe { GetMessageW(&mut msg, 0, 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Lepaskan state terlebih dahulu, baru DestroyWindow (0% risiko RefCell re-entrancy!)
    HOST.with(|slot| {
        *slot.borrow_mut() = None;
    });
    unsafe {
        UnregisterHotKey(hwnd, HOTKEY_EMERGENCY_HIDE);
        DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Khusus klik kanan/kiri Tray: ambil snapshot dulu, LEPASKAN borrow sebelum TrackPopupMenuEx!
    if msg == WM_TRAY_CALLBACK {
        let mouse_msg = (lparam & 0xFFFF) as u32;
        if mouse_msg == WM_RBUTTONUP || mouse_msg == WM_LBUTTONUP {
            let snapshot = HOST.with(|slot| {
                let Ok(borrow) = slot.try_borrow() else {
                    return None;
                };
                borrow.as_ref().map(|h| {
                    (
                        format!("Status: {}", h.status_text),
                        h.config.display_enabled,
                        h.preview_on_primary,
                        h.emergency_hotkey.clone(),
                    )
                })
            });

            if let Some((line, enabled, preview, hotkey)) = snapshot {
                if let Some(cmd) =
                    show_context_menu_for_hwnd(hwnd, &line, enabled, preview, hotkey.as_deref())
                {
                    HOST.with(|slot| {
                        if let Ok(mut borrow) = slot.try_borrow_mut() {
                            if let Some(host) = borrow.as_mut() {
                                host.handle_menu_cmd(cmd);
                            }
                        }
                    });
                }
            }
            return 0;
        }
    }

    // Khusus WM_HOTKEY: lepaskan borrow HOST sebelum menampilkan MessageBox error (nested message loop)!
    if msg == WM_HOTKEY && wparam as i32 == HOTKEY_EMERGENCY_HIDE {
        let save_err = HOST.with(|slot| {
            if let Ok(mut borrow) = slot.try_borrow_mut() {
                if let Some(host) = borrow.as_mut() {
                    return host.trigger_emergency_hide();
                }
            }
            None
        });
        if let Some(e) = save_err {
            settings_wnd::show_modal_notice(
                "Gagal Menyimpan Konfigurasi",
                &format!(
                    "Layar antrian berhasil disembunyikan, tetapi gagal menyimpan status ke config.json ({e}).\nDisplay dapat muncul kembali setelah restart komputer."
                ),
                true,
            );
        }
        return 0;
    }

    HOST.with(|slot| {
        let Ok(mut borrow) = slot.try_borrow_mut() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        let Some(host) = borrow.as_mut() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };

        if msg == host.taskbar_created_msg && host.taskbar_created_msg != 0 {
            host.tray.re_add();
            return 0;
        }

        match msg {
            WM_TRAY_CALLBACK => {
                let mouse_msg = (lparam & 0xFFFF) as u32;
                if mouse_msg == WM_LBUTTONDBLCLK {
                    host.open_settings();
                }
                0
            }
            WM_APP_OPEN_SETTINGS => {
                host.open_settings();
                0
            }
            WM_APP_QUIT => {
                host.shutdown();
                0
            }
            WM_APP_HEALTH_UPDATE => {
                // Status kesehatan server/LAN berubah:
                // - Jika pulih (`Healthy`) dan browser belum jalan atau ada permintaan reload manual -> launch/restart!
                // - Jika `Unverified` (WinHTTP tak tersedia) -> hanya launch bila browser belum berjalan,
                //   JANGAN setujui restart paksa pada browser yang sudah tampil!
                // - Jika pulih (`Healthy`) otomatis dan browser sudah jalan -> cukup hapus alert layar utama tanpa kedip!
                let need_launch = match host.health.current_result() {
                    HealthResult::Healthy => {
                        !host.browser.is_running() || host.pending_browser_restart
                    }
                    HealthResult::Unverified(_) => !host.browser.is_running(),
                    _ => false,
                };
                host.sync_display(need_launch, false);
                0
            }
            WM_ALERT_PRIMARY_ACTION => {
                host.handle_alert_primary_action(wparam);
                0
            }
            WM_SETTINGS_APPLIED => {
                host.config = AppConfig::load();
                logger::info(&format!(
                    "Pengaturan diterapkan: url='{}', display_enabled={}, always_on_top={}",
                    host.config.queue_url, host.config.display_enabled, host.config.always_on_top
                ));
                host.sync_display(true, true);
                0
            }
            WM_SETTINGS_IDENTIFY => {
                overlay::show_identify_overlays();
                0
            }
            WM_SETTINGS_PREVIEW_TOGGLE => {
                host.preview_on_primary = !host.preview_on_primary;
                host.sync_display(false, false);
                0
            }
            WM_SETTINGS_RELOAD => {
                host.sync_display(true, true);
                0
            }
            WM_SETTINGS_UNINSTALL => {
                let target = std::env::var("SIGITA_LAUNCHER_EXE")
                    .ok()
                    .map(std::path::PathBuf::from)
                    .filter(|p| p.exists())
                    .or_else(|| std::env::current_exe().ok());
                if let Some(exe) = target {
                    let _ = Command::new(exe).arg("--uninstall").spawn();
                }
                0
            }
            WM_SETTINGS_CHECK_UPDATE => {
                launch_manual_updater();
                0
            }
            WM_DISPLAYCHANGE | WM_POWERBROADCAST => {
                SetTimer(hwnd, TIMER_DISPLAY_DEBOUNCE, 600, None);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_TIMER => {
                match wparam {
                    TIMER_STARTUP_DELAY => {
                        KillTimer(hwnd, TIMER_STARTUP_DELAY);
                        host.startup_ready = true;
                        host.sync_display(true, false);
                    }
                    TIMER_DISPLAY_DEBOUNCE => {
                        KillTimer(hwnd, TIMER_DISPLAY_DEBOUNCE);
                        host.sync_display(false, false);
                        host.alert.ensure_topmost_and_in_bounds();
                    }
                    TIMER_WATCHDOG => {
                        let latest = enumerate_monitors();
                        let sig = topology_signature(&latest);
                        if sig != host.last_topology_sig {
                            host.sync_display(false, false);
                            host.alert.ensure_topmost_and_in_bounds();
                        } else {
                            if host.status_kind == DisplayStateKind::Active
                                || host.status_kind == DisplayStateKind::PreviewPrimary
                            {
                                if let Some(mon) = resolve_target_monitor(
                                    &latest,
                                    &host.config,
                                    host.preview_on_primary,
                                ) {
                                    if host.browser.is_running()
                                        && !host.browser.window_closed_by_user()
                                    {
                                        let force_zorder = !host.preview_on_primary
                                            && !overlay::is_identify_active();
                                        let eff_topmost = effective_always_on_top(
                                            host.config.always_on_top,
                                            host.preview_on_primary,
                                            host.emergency_hotkey.is_some(),
                                        );
                                        host.browser.enforce_monitor_bounds(
                                            &mon,
                                            eff_topmost,
                                            force_zorder,
                                        );
                                    } else if host.preview_on_primary {
                                        logger::info("Jendela browser Preview ditutup oleh user; menonaktifkan Preview Layar Utama.");
                                        host.browser.stop();
                                        host.preview_on_primary = false;
                                        host.sync_display(false, false);
                                        host.open_settings();
                                    } else {
                                        host.browser.stop();
                                        host.sync_display(false, false);
                                    }
                                }
                            }
                            if host.alert.is_visible() && !overlay::is_identify_active() {
                                host.alert.ensure_topmost_and_in_bounds();
                            }
                        }
                    }
                    TIMER_RECONNECT => {
                        KillTimer(hwnd, TIMER_RECONNECT);
                        host.sync_display(true, true);
                    }
                    TIMER_READY_ACK => {
                        KillTimer(hwnd, TIMER_READY_ACK);
                        host.try_emit_ready_ack();
                    }
                    TIMER_INITIAL_HEALTH_CHECK => {
                        // Batas waktu keseluruhan pemeriksaan awal (<= 9 dtk): bila probe awal masih
                        // tertahan di `Checking`, alihkan ke `Reconnecting` agar ACK updater tidak timeout!
                        let timed_out_initial = host.status_kind == DisplayStateKind::Connecting
                            && !host.browser.is_running()
                            && matches!(host.health.current_result(), HealthResult::Checking)
                            && host
                                .connecting_since
                                .map(|t| t.elapsed().as_secs() >= INITIAL_HEALTH_CHECK_TIMEOUT_SECS)
                                .unwrap_or(false);
                        if timed_out_initial {
                            if let (Ok(url), Some(mon)) = (
                                normalize_and_validate_url(&host.config.queue_url),
                                resolve_target_monitor(
                                    &host.monitors,
                                    &host.config,
                                    host.preview_on_primary,
                                ),
                            ) {
                                logger::warn("Pemeriksaan koneksi awal melebihi 9 detik; beralih ke mode Reconnecting.");
                                host.enter_reconnecting_state(
                                    &mon,
                                    &url,
                                    "Server belum merespons dalam batas waktu awal",
                                );
                            }
                        }
                    }
                    _ => {}
                }
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_emergency_hide_disables_display_and_preview_persistently() {
        let mut cfg = AppConfig {
            display_enabled: true,
            always_on_top: true,
            ..AppConfig::default()
        };
        let mut preview = true;
        apply_emergency_hide_config(&mut cfg, &mut preview);
        assert!(!cfg.display_enabled);
        assert!(!preview);
        assert!(cfg.always_on_top);
    }

    #[test]
    fn legacy_preview_disables_always_on_top_when_emergency_hotkey_unavailable() {
        assert!(!effective_always_on_top(true, true, false));
        assert!(effective_always_on_top(true, true, true));
        assert!(effective_always_on_top(true, false, false));
        assert!(!effective_always_on_top(false, false, true));
    }
}
