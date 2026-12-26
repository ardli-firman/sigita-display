#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod browser;
mod config;
mod monitor;
mod overlay;
mod settings_wnd;
mod tray;

use std::cell::RefCell;
use std::mem::zeroed;
use std::process::Command;
use std::ptr::null;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetTimer, TranslateMessage, MSG,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_POWERBROADCAST, WM_RBUTTONUP,
    WM_TIMER, WNDCLASSW,
};

use crate::autostart::{to_wide_null, SingleInstanceGuard};
use crate::browser::{apply_prevent_sleep, detect_browser, is_server_reachable, BrowserDisplay};
use crate::config::{
    normalize_and_validate_url, AppConfig, DisplayStateKind, HOST_WND_CLASS, WM_APP_OPEN_SETTINGS,
    WM_APP_QUIT,
};
use crate::monitor::{enumerate_monitors, resolve_target_monitor, topology_signature, MonitorInfo};
use crate::overlay::StatusBackdrop;
use crate::settings_wnd::{
    WM_SETTINGS_APPLIED, WM_SETTINGS_CHECK_UPDATE, WM_SETTINGS_IDENTIFY,
    WM_SETTINGS_PREVIEW_TOGGLE, WM_SETTINGS_RELOAD, WM_SETTINGS_UNINSTALL,
};
use crate::tray::{
    TrayController, MENU_CHECK_UPDATE, MENU_IDENTIFY_SCREENS, MENU_OPEN_SETTINGS,
    MENU_PREVIEW_PRIMARY, MENU_QUIT, MENU_RELOAD, MENU_TOGGLE_DISPLAY, WM_TRAY_CALLBACK,
};

const TIMER_STARTUP_DELAY: usize = 1;
const TIMER_DISPLAY_DEBOUNCE: usize = 2;
const TIMER_WATCHDOG: usize = 3;
const TIMER_RECONNECT: usize = 4;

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
    tray: TrayController,
    browser: BrowserDisplay,
    backdrop: StatusBackdrop,
}

impl LegacyHost {
    fn set_status(&mut self, kind: DisplayStateKind, text: String) {
        self.status_kind = kind;
        self.status_text = text.clone();
        self.tray.update_status(kind, &text);
        settings_wnd::update_status_banner(&text, self.preview_on_primary);
    }

    fn sync_display(&mut self, force_restart: bool) {
        self.monitors = enumerate_monitors();
        self.last_topology_sig = topology_signature(&self.monitors);

        if !self.startup_ready {
            self.set_status(
                DisplayStateKind::Connecting,
                format!("Menunggu startup ({} dtk)...", self.config.startup_delay_secs),
            );
            return;
        }

        if !self.config.display_enabled && !self.preview_on_primary {
            self.cancel_reconnect();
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
            self.browser.stop();
            self.backdrop.hide();
            apply_prevent_sleep(false);
            self.set_status(
                DisplayStateKind::WaitingForSecondScreen,
                "Menunggu layar kedua tersambung...".to_string(),
            );
            return;
        };

        let Some(browser_exe) = detect_browser(self.config.browser_path.as_deref()) else {
            self.browser.stop();
            self.backdrop.show(
                &monitor,
                self.config.always_on_top,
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

        let url_changed = self.browser.current_url() != valid_url;
        let running = self.browser.is_running();

        if force_restart || url_changed || !running {
            // Cek konektivitas server antrian lokal sebelum membuka browser
            if !is_server_reachable(&valid_url) {
                self.browser.stop();
                let retry = self.config.retry_interval_secs.clamp(2, 60);
                self.backdrop.show(
                    &monitor,
                    self.config.always_on_top,
                    "Menghubungkan ke Server Antrian...",
                    &valid_url,
                    &format!("Server lokal belum merespons. Mencoba ulang setiap {retry} detik."),
                );
                self.set_status(
                    DisplayStateKind::Reconnecting,
                    format!("Menghubungkan ulang ({retry} dtk)..."),
                );
                unsafe {
                    SetTimer(self.hwnd, TIMER_RECONNECT, retry * 1000, None);
                }
                return;
            }

            self.cancel_reconnect();
            self.backdrop.hide();
            match self.browser.launch(
                &browser_exe,
                &valid_url,
                &monitor,
                self.config.always_on_top,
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
                        self.config.always_on_top,
                        "Gagal Membuka Browser Display",
                        &valid_url,
                        &e,
                    );
                    self.set_status(DisplayStateKind::BrowserMissing, e);
                }
            }
        } else {
            self.backdrop.hide();
            self.browser
                .enforce_monitor_bounds(&monitor, self.config.always_on_top);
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
        );
    }

    fn handle_menu_cmd(&mut self, cmd: u32) {
        match cmd {
            MENU_OPEN_SETTINGS => self.open_settings(),
            MENU_RELOAD => self.sync_display(true),
            MENU_TOGGLE_DISPLAY => {
                self.config.display_enabled = !self.config.display_enabled;
                if !self.config.display_enabled {
                    self.preview_on_primary = false;
                }
                let _ = self.config.save();
                self.sync_display(false);
            }
            MENU_IDENTIFY_SCREENS => overlay::show_identify_overlays(),
            MENU_PREVIEW_PRIMARY => {
                self.preview_on_primary = !self.preview_on_primary;
                self.sync_display(false);
            }
            MENU_CHECK_UPDATE => launch_manual_updater(),
            MENU_QUIT => self.shutdown(),
            _ => {}
        }
    }

    fn shutdown(&mut self) {
        self.cancel_reconnect();
        unsafe {
            KillTimer(self.hwnd, TIMER_STARTUP_DELAY);
            KillTimer(self.hwnd, TIMER_DISPLAY_DEBOUNCE);
            KillTimer(self.hwnd, TIMER_WATCHDOG);
        }
        settings_wnd::destroy_settings_if_open();
        apply_prevent_sleep(false);
        self.browser.stop();
        self.backdrop.hide();
        self.tray.remove();
        unsafe {
            DestroyWindow(self.hwnd);
            PostQuitMessage(0);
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

    let need_delay = is_autostart && config.startup_delay_secs > 0;
    let should_open_settings = !is_autostart || !config.has_valid_url();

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
        tray,
        browser: BrowserDisplay::new(),
        backdrop: StatusBackdrop::new(),
    };

    host.sync_display(true);

    if need_delay {
        let delay_ms = host.config.startup_delay_secs.clamp(1, 60) * 1000;
        unsafe {
            SetTimer(hwnd, TIMER_STARTUP_DELAY, delay_ms, None);
        }
    }

    // Watchdog 2.5 detik: cek perubahan topologi monitor & pin ulang posisi browser di second screen
    unsafe {
        SetTimer(hwnd, TIMER_WATCHDOG, 2500, None);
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

    HOST.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

unsafe extern "system" fn host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    HOST.with(|slot| {
        let mut borrow = slot.borrow_mut();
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
                match mouse_msg {
                    WM_LBUTTONDBLCLK => host.open_settings(),
                    WM_RBUTTONUP | WM_LBUTTONUP => {
                        let line = format!("Status: {}", host.status_text);
                        if let Some(cmd) = host.tray.show_context_menu(
                            &line,
                            host.config.display_enabled,
                            host.preview_on_primary,
                        ) {
                            host.handle_menu_cmd(cmd);
                        }
                    }
                    _ => {}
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
            WM_SETTINGS_APPLIED => {
                host.config = AppConfig::load();
                host.sync_display(true);
                0
            }
            WM_SETTINGS_IDENTIFY => {
                overlay::show_identify_overlays();
                0
            }
            WM_SETTINGS_PREVIEW_TOGGLE => {
                host.preview_on_primary = !host.preview_on_primary;
                host.sync_display(false);
                0
            }
            WM_SETTINGS_RELOAD => {
                host.sync_display(true);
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
                        host.sync_display(true);
                    }
                    TIMER_DISPLAY_DEBOUNCE => {
                        KillTimer(hwnd, TIMER_DISPLAY_DEBOUNCE);
                        host.sync_display(false);
                    }
                    TIMER_WATCHDOG => {
                        let latest = enumerate_monitors();
                        let sig = topology_signature(&latest);
                        if sig != host.last_topology_sig {
                            host.sync_display(false);
                        } else if host.status_kind == DisplayStateKind::Active
                            || host.status_kind == DisplayStateKind::PreviewPrimary
                        {
                            if let Some(mon) = resolve_target_monitor(
                                &latest,
                                &host.config,
                                host.preview_on_primary,
                            ) {
                                if host.browser.is_running() {
                                    host.browser
                                        .enforce_monitor_bounds(&mon, host.config.always_on_top);
                                } else {
                                    // Browser sempat tertutup -> hidupkan ulang otomatis
                                    host.sync_display(false);
                                }
                            }
                        }
                    }
                    TIMER_RECONNECT => {
                        KillTimer(hwnd, TIMER_RECONNECT);
                        host.sync_display(true);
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
