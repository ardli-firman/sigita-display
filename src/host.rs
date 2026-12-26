use anyhow::{Context, Result};
use chrono::Local;
use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::process::{Child, Command};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetMessageW,
    IsIconic, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SetForegroundWindow, SetTimer, ShowWindow, TranslateMessage, MSG, SW_RESTORE, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_POWERBROADCAST, WM_RBUTTONUP,
    WM_TIMER, WNDCLASSW, WINDOW_EX_STYLE, WINDOW_STYLE,
};

use crate::alert_wnd::{
    select_alert_spec, PrimaryAlertWindow, WM_ALERT_OPEN_SETTINGS, WM_ALERT_PRIMARY_ACTION,
};
use crate::autostart;
use crate::config::{
    normalize_and_validate_url, normalize_optional_url, AppConfig, DisplayStateKind, RuntimeStatus,
};
use crate::display::{
    apply_prevent_sleep, describe_web_error, DisplayWindow, WM_DISPLAY_AJAX_STATUS,
    WM_DISPLAY_NAV_RESULT, WM_DISPLAY_PROCESS_FAILED, WM_DISPLAY_USER_CLOSE,
};
use crate::health::{HealthMonitor, HealthResult, WM_APP_HEALTH_UPDATE};
use crate::instance::{self, IpcCommand, IpcResponse};
use crate::monitor::{enumerate_monitors, resolve_target_monitor, topology_signature, MonitorInfo};
use crate::overlay;
use crate::tray::{
    show_context_menu_for_hwnd, TrayController, MENU_CHECK_UPDATE, MENU_IDENTIFY_SCREENS,
    MENU_OPEN_SETTINGS, MENU_PREVIEW_PRIMARY, MENU_QUIT, MENU_RELOAD, MENU_TOGGLE_DISPLAY,
    WM_TRAY_CALLBACK,
};

const HOST_WND_CLASS: &str = "SigitaDisplayHostWindow";
pub const SETTINGS_WINDOW_TITLE: &str = "Pengaturan — Sigita Display";
pub const EMERGENCY_HOTKEY_LABEL: &str = "Ctrl+Alt+Shift+S";
pub const EMERGENCY_HOTKEY_FALLBACK_LABEL: &str = "Ctrl+Alt+Shift+H";

const WM_APP_IPC_WAKE: u32 = 0x8000 + 30;
const HOTKEY_EMERGENCY_HIDE: i32 = 1;

const TIMER_STARTUP_DELAY: usize = 1;
const TIMER_DISPLAY_DEBOUNCE: usize = 2;
const TIMER_TOPOLOGY_POLL: usize = 3;
const TIMER_RECONNECT: usize = 4;
const TIMER_READY_ACK: usize = 5;
const TIMER_SLOW_LOAD_CHECK: usize = 6;
const MAX_WEBVIEW_RECOVERY_ATTEMPTS: u32 = 5;

/// Menonaktifkan display & preview secara persisten saat pintasan darurat ditekan
/// agar timer/watchdog atau event WM_DISPLAYCHANGE tidak memunculkan layar antrian lagi.
pub fn apply_emergency_hide_config(config: &mut AppConfig, preview_on_primary: &mut bool) {
    *preview_on_primary = false;
    config.display_enabled = false;
}

/// Membatasi `Always on Top` saat Preview di Layar Utama apabila pintasan darurat global
/// gagal didaftarkan di OS, sehingga petugas tidak pernah terjebak di balik preview fullscreen.
pub fn effective_always_on_top(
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

/// Memastikan callback `NavigationCompleted` masih valid dan belum kadaluarsa
/// (misalnya ketika Preview ditutup atau monitor kedua dilepas saat halaman masih dimuat).
pub fn should_accept_nav_result(
    display_visible: bool,
    has_active_monitor: bool,
    event_generation: u64,
    active_generation: Option<u64>,
) -> bool {
    display_visible && has_active_monitor && active_generation == Some(event_generation)
}

/// Memastikan tombol "Muat Ulang" saat tampilan TV aktif tetapi server sedang terganggu
/// melakukan health probe terlebih dahulu (tidak langsung menghapus halaman antrian terakhir di TV).
pub fn should_probe_before_reload(
    state: DisplayStateKind,
    display_visible: bool,
    server_degraded: bool,
) -> bool {
    state == DisplayStateKind::Active && display_visible && server_degraded
}

/// Menentukan apakah hasil probe Safe Reload boleh melanjutkan navigasi ulang halaman TV:
/// - `HealthResult::Unverified` atau `Unhealthy` TIDAK boleh menyetujui reload!
/// - Jika daftar endpoint AJAX yang bermasalah berubah selama probe berjalan (`!ajax_gen_matches`),
///   reload ditolak agar gangguan baru pada endpoint lain tidak terlewat.
/// - Jika ada endpoint AJAX non-GET (mis. `POST` CI4/PHP) yang masih bermasalah dan tidak ada
///   `health_check_url` terkonfigurasi, reload ditahan agar tampilan terakhir di TV tetap utuh.
pub fn can_approve_safe_reload(
    probe_result: &HealthResult,
    has_unprobeable_ajax_degraded: bool,
    has_health_check_url: bool,
    ajax_gen_matches: bool,
) -> bool {
    if !matches!(probe_result, HealthResult::Healthy) {
        return false;
    }
    if !ajax_gen_matches {
        return false;
    }
    if has_unprobeable_ajax_degraded && !has_health_check_url {
        return false;
    }
    true
}

/// Menolak permintaan Preview yang tertunda dari dialog konfirmasi lama apabila Pintasan Darurat
/// (`Ctrl+Alt+Shift+S` / `H`) baru saja diaktifkan sejak dialog dibuka.
pub fn is_preview_request_stale(
    expected_emergency_gen: Option<u64>,
    current_emergency_gen: u64,
) -> bool {
    matches!(expected_emergency_gen, Some(exp) if exp != current_emergency_gen)
}

/// Menghitung jeda backoff bertahap untuk recovery WebView2 setelah crash (maksimal 60 detik).
pub fn compute_recovery_backoff_secs(base_secs: u32, attempt: u32) -> u32 {
    let base = base_secs.clamp(2, 30);
    let shift = attempt.min(4);
    base.saturating_mul(1u32 << shift).min(60)
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

thread_local! {
    static HOST_STATE: RefCell<Option<HostState>> = const { RefCell::new(None) };
}

struct HostState {
    hwnd: HWND,
    taskbar_created_msg: u32,
    config: AppConfig,
    status: RuntimeStatus,
    monitors: Vec<MonitorInfo>,
    last_topology_sig: String,
    preview_on_primary: bool,
    startup_ready: bool,
    is_reconnecting: bool,
    navigation_pending: bool,
    shutting_down: bool,
    ready_ack_sent: bool,
    emergency_hotkey: Option<String>,
    emergency_hide_gen: u64,
    connecting_since: Option<Instant>,
    server_degraded_reason: Option<String>,
    ajax_degraded_reason: Option<String>,
    pending_safe_reload_seq: Option<u64>,
    pending_safe_reload_ajax_gen: Option<u64>,
    webview_recovery_attempts: u32,
    tray: TrayController,
    display: DisplayWindow,
    alert: PrimaryAlertWindow,
    health: HealthMonitor,
    ipc_rx: Receiver<(IpcCommand, Sender<IpcResponse>)>,
    settings_child: Option<Child>,
}

impl HostState {
    fn sync_display_and_status(&mut self, force_navigate: bool) {
        if self.shutting_down {
            return;
        }
        self.monitors = enumerate_monitors();
        self.last_topology_sig = topology_signature(&self.monitors);
        self.status.monitor_count = self.monitors.len();
        self.status.preview_on_primary = self.preview_on_primary;
        self.status.display_enabled = self.config.display_enabled;
        self.status.updated_at = Local::now().format("%H:%M:%S").to_string();

        if !self.startup_ready {
            self.set_status(
                DisplayStateKind::Connecting,
                format!("Menunggu startup ({} dtk)...", self.config.startup_delay_secs),
                None,
                None,
                None,
            );
            return;
        }

        if let Some(err) = self.display.init_error() {
            let err_owned = err.to_string();
            self.display.hide();
            apply_prevent_sleep(false);
            self.set_status(
                DisplayStateKind::WebViewError,
                "WebView2 Runtime bermasalah".to_string(),
                None,
                None,
                Some(err_owned),
            );
            return;
        }

        if !self.config.display_enabled && !self.preview_on_primary {
            self.cancel_reconnect_timer();
            self.navigation_pending = false;
            self.display.hide();
            apply_prevent_sleep(false);
            self.set_status(
                DisplayStateKind::Hidden,
                "Display disembunyikan".to_string(),
                None,
                None,
                None,
            );
            return;
        }

        let valid_url = match normalize_and_validate_url(&self.config.queue_url) {
            Ok(u) => u,
            Err(_) => {
                self.cancel_reconnect_timer();
                self.navigation_pending = false;
                self.display.hide();
                apply_prevent_sleep(false);
                self.set_status(
                    DisplayStateKind::NoUrl,
                    "URL antrian belum diatur".to_string(),
                    None,
                    None,
                    None,
                );
                return;
            }
        };

        // Tentukan target monitor — TIDAK PERNAH otomatis lompat ke layar utama!
        let target = resolve_target_monitor(&self.monitors, &self.config, self.preview_on_primary);
        let Some(monitor) = target else {
            self.cancel_reconnect_timer();
            self.navigation_pending = false;
            self.display.hide();
            apply_prevent_sleep(false);
            self.set_status(
                DisplayStateKind::WaitingForSecondScreen,
                "Menunggu layar kedua tersambung...".to_string(),
                None,
                None,
                None,
            );
            return;
        };

        let was_visible = self.display.is_visible();
        let eff_topmost = effective_always_on_top(
            self.config.always_on_top,
            self.preview_on_primary,
            self.emergency_hotkey.is_some(),
        );
        self.display.show_on_monitor(&monitor, eff_topmost);
        apply_prevent_sleep(self.config.prevent_sleep);

        let url_changed = self.display.current_url() != valid_url;
        if force_navigate || url_changed || !was_visible {
            self.is_reconnecting = false;
            self.navigation_pending = true;
            self.cancel_reconnect_timer();
            tracing::info!(
                "Menampilkan '{}' di {} ({} • {})",
                valid_url,
                monitor.short_label(),
                monitor.adapter_name,
                monitor.connector
            );

            let label = format!("Memuat di {}...", monitor.short_label());
            self.set_status(
                DisplayStateKind::Connecting,
                label,
                Some(monitor.short_label()),
                Some(format!("{} ({})", monitor.adapter_name, monitor.connector)),
                None,
            );

            if let Err(e) = self.display.navigate(&valid_url) {
                tracing::error!("Gagal navigasi WebView2: {e:#}");
                self.navigation_pending = false;
                self.schedule_reconnect(&valid_url, 11);
            }
        } else if self.navigation_pending {
            // Navigasi awal masih berlangsung -> JANGAN ubah ke Active/PreviewPrimary walau WM_DISPLAYCHANGE masuk!
            self.set_status(
                DisplayStateKind::Connecting,
                format!("Memuat di {}...", monitor.short_label()),
                Some(monitor.short_label()),
                Some(format!("{} ({})", monitor.adapter_name, monitor.connector)),
                None,
            );
        } else if !self.is_reconnecting {
            let state_kind = if self.preview_on_primary {
                DisplayStateKind::PreviewPrimary
            } else {
                DisplayStateKind::Active
            };
            let text = if self.preview_on_primary {
                format!("Preview di {}", monitor.short_label())
            } else {
                format!("Aktif di {}", monitor.short_label())
            };
            self.set_status(
                state_kind,
                text,
                Some(monitor.short_label()),
                Some(format!("{} ({})", monitor.adapter_name, monitor.connector)),
                None,
            );
        }
    }

    fn set_status(
        &mut self,
        state: DisplayStateKind,
        status_text: String,
        active_monitor_label: Option<String>,
        active_adapter_name: Option<String>,
        last_error: Option<String>,
    ) {
        self.status.state = state;
        self.status.status_text = status_text.clone();
        self.status.active_monitor_label = active_monitor_label;
        self.status.active_adapter_name = active_adapter_name;
        self.status.last_error = last_error;
        self.status.preview_on_primary = self.preview_on_primary;
        self.status.display_enabled = self.config.display_enabled;
        self.status.monitor_count = self.monitors.len();
        self.status.emergency_hotkey = self.emergency_hotkey.clone();
        self.status.emergency_hide_gen = self.emergency_hide_gen;
        self.status.updated_at = Local::now().format("%H:%M:%S").to_string();
        self.status.save_snapshot();
        self.tray.update_status(state, &status_text);

        // Kelola timer deteksi loading lambat (> 5 dtk) hanya saat state == Connecting & startup selesai
        if state == DisplayStateKind::Connecting && self.startup_ready {
            if self.connecting_since.is_none() {
                self.connecting_since = Some(Instant::now());
            }
            unsafe {
                let _ = SetTimer(Some(self.hwnd), TIMER_SLOW_LOAD_CHECK, 1000, None);
            }
        } else {
            self.connecting_since = None;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_SLOW_LOAD_CHECK);
            }
        }

        // Kelola background health monitor: memisahkan URL halaman utama vs `health_check_url` (API)
        // sehingga redirect 302 ke halaman login pada `health_check_url` dikembalikan sebagai `Unverified`!
        if state == DisplayStateKind::Active {
            let mut main_urls = Vec::new();
            if let Ok(url) = normalize_and_validate_url(&self.config.queue_url) {
                main_urls.push(url);
            }
            let mut api_urls = Vec::new();
            if let Some(raw_hc) = self.config.health_check_url.as_deref() {
                if let Ok(Some(hc_url)) = normalize_optional_url(raw_hc) {
                    api_urls.push(hc_url);
                }
            }
            let probe_interval = self.config.retry_interval_secs.max(10);
            self.health.set_targets(
                main_urls,
                api_urls,
                probe_interval,
                self.config.allow_insecure_https_health_check,
            );
            // Sinkronkan status gangguan AJAX bila sebelumnya sudah terjadi saat PreviewPrimary
            if self.display.is_ajax_degraded() && self.ajax_degraded_reason.is_none() {
                self.ajax_degraded_reason =
                    Some("Endpoint data antrian mengembalikan error HTTP".to_string());
            }
        } else {
            self.server_degraded_reason = None;
            self.ajax_degraded_reason = None;
            self.pending_safe_reload_seq = None;
            self.pending_safe_reload_ajax_gen = None;
            self.health.set_targets(Vec::new(), Vec::new(), 10, false);
        }

        self.sync_primary_alert();
        self.try_emit_ready_ack();
    }

    fn is_server_degraded(&self) -> bool {
        self.server_degraded_reason.is_some() || self.ajax_degraded_reason.is_some()
    }

    fn sync_primary_alert(&mut self) {
        if self.shutting_down {
            self.alert.hide();
            return;
        }
        let elapsed = self.connecting_since.map(|t| t.elapsed().as_secs());
        let spec = select_alert_spec(
            self.status.state,
            self.preview_on_primary,
            self.startup_ready,
            elapsed,
            self.is_server_degraded(),
        );
        self.alert.update(spec);
    }

    fn handle_ajax_status(&mut self, is_healthy: bool, status_code: i32) {
        if self.shutting_down || self.status.state != DisplayStateKind::Active {
            return;
        }
        if is_healthy {
            if self.ajax_degraded_reason.is_some() {
                tracing::info!(
                    "Respons data AJAX/API antrian kembali normal; membersihkan status gangguan AJAX."
                );
                self.ajax_degraded_reason = None;
                self.sync_primary_alert();
            }
        } else {
            let reason = format!("Endpoint data antrian mengembalikan error HTTP {status_code}");
            tracing::warn!(
                "WebView2 mendeteksi gangguan AJAX/API SIMRS saat tampilan Active: {reason}. Web antrian di TV tetap dipertahankan; alert persisten ditampilkan di layar utama."
            );
            self.ajax_degraded_reason = Some(reason);
            self.sync_primary_alert();
        }
    }

    fn has_valid_health_check_url(&self) -> bool {
        self.config
            .health_check_url
            .as_deref()
            .and_then(|s| normalize_optional_url(s).ok().flatten())
            .is_some()
    }

    fn handle_health_update(&mut self, probe_seq: u64) {
        if self.shutting_down || self.status.state != DisplayStateKind::Active {
            self.pending_safe_reload_seq = None;
            self.pending_safe_reload_ajax_gen = None;
            return;
        }

        // Bedakan ketat antara probe manual (probe_seq > 0 yang mencakup endpoint AJAX GET bermasalah)
        // vs probe rutin (probe_seq == 0 yang hanya mem-probe target_urls)!
        // Probe rutin TIDAK BOLEH menyetujui pending_safe_reload_seq!
        let is_matching_manual = probe_seq != 0 && self.pending_safe_reload_seq == Some(probe_seq);
        let result = if probe_seq != 0 {
            match self.health.take_manual_probe_result(probe_seq) {
                Some(r) => r,
                None => self.health.current_result(),
            }
        } else {
            self.health.current_result()
        };

        match &result {
            HealthResult::Unhealthy(reason) => {
                if is_matching_manual {
                    self.pending_safe_reload_seq = None;
                    self.pending_safe_reload_ajax_gen = None;
                    tracing::warn!(
                        "Probe Muat Ulang #{probe_seq} mendapati server/endpoint antrian masih terganggu ({reason}); tampilan antrian terakhir di TV tetap dipertahankan!"
                    );
                } else {
                    tracing::warn!(
                        "Background health check mendeteksi gangguan server SIMRS saat tampilan Active: {reason}. Web antrian tetap dipertahankan di layar kedua; alert persisten ditampilkan di layar utama."
                    );
                }
                self.server_degraded_reason = Some(reason.clone());
                self.sync_primary_alert();
            }
            HealthResult::Unverified(reason) => {
                if is_matching_manual {
                    self.pending_safe_reload_seq = None;
                    self.pending_safe_reload_ajax_gen = None;
                    tracing::warn!(
                        "Probe Muat Ulang #{probe_seq} belum terverifikasi ({reason}); reload ditahan agar tampilan terakhir di TV tetap aman."
                    );
                } else {
                    tracing::warn!("Health check tidak terverifikasi: {reason}");
                }
                // Jangan menghapus ajax_degraded_reason / server_degraded_reason pada status Unverified
                self.sync_primary_alert();
            }
            HealthResult::Healthy | HealthResult::Idle => {
                if self.server_degraded_reason.is_some() {
                    tracing::info!(
                        "Server SIMRS terkonfirmasi sehat (200 OK); membersihkan gangguan server utama."
                    );
                }
                self.server_degraded_reason = None;

                if is_matching_manual {
                    let expected_ajax_gen = self.pending_safe_reload_ajax_gen.take();
                    self.pending_safe_reload_seq = None;
                    let ajax_gen_matches = expected_ajax_gen
                        .map(|g| g == self.display.ajax_degraded_gen())
                        .unwrap_or(true);
                    let (_, has_unprobeable_ajax) = self.display.degraded_ajax_probe_info();
                    let has_hc_url = self.has_valid_health_check_url();
                    if can_approve_safe_reload(
                        &result,
                        has_unprobeable_ajax,
                        has_hc_url,
                        ajax_gen_matches,
                    ) {
                        tracing::info!(
                            "Probe Muat Ulang #{probe_seq}: seluruh endpoint antrian terkonfirmasi sehat (200 OK); memuat ulang halaman antrian sekarang."
                        );
                        self.ajax_degraded_reason = None;
                        self.sync_display_and_status(true);
                    } else if !ajax_gen_matches {
                        tracing::warn!(
                            "Probe Muat Ulang #{probe_seq} dibatalkan karena daftar endpoint AJAX bermasalah berubah saat probe berlangsung; tampilan terakhir di TV tetap dipertahankan."
                        );
                        self.sync_primary_alert();
                    } else {
                        tracing::warn!(
                            "Endpoint AJAX POST antrian masih bermasalah; reload ditahan agar tampilan terakhir di TV tidak hilang."
                        );
                        self.sync_primary_alert();
                    }
                } else {
                    self.sync_primary_alert();
                }
            }
        }
    }

    fn trigger_manual_reload(&mut self) {
        self.webview_recovery_attempts = 0;
        if !self.display.has_webview() {
            self.is_reconnecting = false;
            self.cancel_reconnect_timer();
            self.attempt_webview_recovery();
            return;
        }

        // Bila TV sedang menampilkan halaman antrian terakhir saat server/AJAX terganggu,
        // cek kesehatan URL utama + health_check_url + seluruh endpoint AJAX GET yang bermasalah dulu!
        if should_probe_before_reload(
            self.status.state,
            self.display.is_visible(),
            self.is_server_degraded(),
        ) {
            let (failing_get_urls, has_unprobeable_ajax) = self.display.degraded_ajax_probe_info();
            let has_hc_url = self.has_valid_health_check_url();
            if self.ajax_degraded_reason.is_some()
                && has_unprobeable_ajax
                && !has_hc_url
                && failing_get_urls.is_empty()
            {
                tracing::warn!(
                    "Tombol Muat Ulang ditekan sementara endpoint AJAX POST antrian masih bermasalah (tanpa health_check_url valid); tampilan terakhir di TV dipertahankan sampai API pulih."
                );
                self.sync_primary_alert();
                return;
            }
            tracing::info!(
                "Tombol Muat Ulang ditekan saat server/AJAX terganggu: mengecek kesehatan server & {} endpoint AJAX bermasalah dulu sebelum reload.",
                failing_get_urls.len()
            );
            self.pending_safe_reload_ajax_gen = Some(self.display.ajax_degraded_gen());
            self.pending_safe_reload_seq = self
                .health
                .request_immediate_probe_with_extra(failing_get_urls);
            return;
        }

        self.server_degraded_reason = None;
        self.ajax_degraded_reason = None;
        self.pending_safe_reload_seq = None;
        self.pending_safe_reload_ajax_gen = None;
        self.is_reconnecting = false;
        self.cancel_reconnect_timer();
        // Gunakan sync_display_and_status(true) agar state kembali ke Connecting,
        // TIMER_SLOW_LOAD_CHECK aktif, dan alert persisten tersinkronisasi bersih.
        self.sync_display_and_status(true);
    }

    fn handle_alert_primary_action(&mut self, code: usize) {
        match code {
            1 => {
                // Cek Layar / Rescan monitor
                self.webview_recovery_attempts = 0;
                self.sync_display_and_status(false);
            }
            2 => {
                // Muat Ulang / Coba Lagi
                self.trigger_manual_reload();
            }
            3 => {
                // Tampilkan Lagi (Enable display)
                self.config.display_enabled = true;
                let _ = self.config.save();
                self.sync_display_and_status(true);
            }
            4 => {
                self.open_settings_window();
            }
            _ => {}
        }
    }

    /// Mengirim readiness ACK 4-field ke updater HANYA ketika startup & state aktual sudah pasti:
    /// - `Connecting` (startup delay / sedang memuat awal): TUNGGU — jangan kirim ACK prematur!
    /// - `WebViewError` atau `init_error().is_some()`: langsung kirim `webview_error` agar updater rollback.
    /// - `Active` / `PreviewPrimary` / `WaitingForSecondScreen` / `Hidden` / `NoUrl` / `Reconnecting`: kirim status sehat.
    fn try_emit_ready_ack(&mut self) {
        if self.ready_ack_sent || self.shutting_down {
            return;
        }
        if std::env::var("SIGITA_UPDATE_READY_TOKEN").is_err() {
            return;
        }

        if self.display.init_error().is_some() {
            self.ready_ack_sent = true;
            write_update_ready_ack("webview_error");
            return;
        }

        let tag_opt = match self.status.state {
            DisplayStateKind::Connecting => None, // Masih startup delay / navigasi awal -> tunggu!
            DisplayStateKind::WebViewError => Some("webview_error"),
            DisplayStateKind::Active => Some("active"),
            DisplayStateKind::PreviewPrimary => Some("preview_primary"),
            DisplayStateKind::WaitingForSecondScreen => Some("waiting_monitor"),
            DisplayStateKind::Hidden => Some("hidden"),
            DisplayStateKind::NoUrl => Some("no_url"),
            DisplayStateKind::Reconnecting => Some("reconnecting"),
        };

        if let Some(tag) = tag_opt {
            self.ready_ack_sent = true;
            write_update_ready_ack(tag);
        }
    }

    fn schedule_reconnect(&mut self, url: &str, err_code: i32) {
        let retry_secs = self.config.retry_interval_secs.clamp(2, 120);
        self.is_reconnecting = true;
        self.display.show_reconnecting_page(url, retry_secs, err_code);

        let reason = describe_web_error(err_code);
        let mon_label = self.status.active_monitor_label.clone();
        let adapter = self.status.active_adapter_name.clone();
        self.set_status(
            DisplayStateKind::Reconnecting,
            format!("Menghubungkan ulang ({retry_secs} dtk)..."),
            mon_label,
            adapter,
            Some(reason.to_string()),
        );

        unsafe {
            let _ = SetTimer(Some(self.hwnd), TIMER_RECONNECT, retry_secs * 1000, None);
        }
    }

    fn cancel_reconnect_timer(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_RECONNECT);
        }
    }

    fn handle_nav_result(&mut self) {
        while let Some(info) = self.display.take_last_nav_info() {
            if info.is_status_page {
                continue;
            }

            // Validasi ulang topologi monitor secara LIVE (bukan cache self.monitors)
            // agar jika kabel HDMI/VGA dicabut sebelum debounce 600ms selesai, status
            // tidak pernah sempat berubah menjadi Active!
            let live_monitors = enumerate_monitors();
            let live_sig = topology_signature(&live_monitors);
            let topology_changed = live_sig != self.last_topology_sig;
            if topology_changed {
                self.monitors = live_monitors;
                self.last_topology_sig = live_sig;
                self.status.monitor_count = self.monitors.len();
            }

            let current_target =
                resolve_target_monitor(&self.monitors, &self.config, self.preview_on_primary);

            if !should_accept_nav_result(
                self.display.is_visible(),
                current_target.is_some(),
                info.generation,
                self.display.active_nav_generation(),
            ) {
                tracing::info!(
                    "Mengabaikan callback navigasi lama (nav_id={}, gen={}, active_gen={:?}, visible={}, has_target={}).",
                    info.navigation_id,
                    info.generation,
                    self.display.active_nav_generation(),
                    self.display.is_visible(),
                    current_target.is_some()
                );

                // Jika monitor target ternyata sudah terlepas saat navigasi berlangsung,
                // segera sembunyikan display tanpa menunggu timer debounce 600ms.
                if current_target.is_none() && self.display.is_visible() {
                    self.cancel_reconnect_timer();
                    self.navigation_pending = false;
                    self.display.hide();
                    apply_prevent_sleep(false);
                    self.set_status(
                        DisplayStateKind::WaitingForSecondScreen,
                        "Menunggu layar kedua tersambung...".to_string(),
                        None,
                        None,
                        None,
                    );
                } else if self.display.active_nav_generation().is_none() {
                    self.navigation_pending = false;
                }
                continue;
            }

            let target_mon = current_target.unwrap();
            if topology_changed {
                let eff_topmost = effective_always_on_top(
                    self.config.always_on_top,
                    self.preview_on_primary,
                    self.emergency_hotkey.is_some(),
                );
                self.display.show_on_monitor(&target_mon, eff_topmost);
            }
            self.navigation_pending = false;

            if info.success {
                self.is_reconnecting = false;
                self.webview_recovery_attempts = 0;
                self.cancel_reconnect_timer();
                let mon_label = target_mon.short_label();
                let adapter = format!("{} ({})", target_mon.adapter_name, target_mon.connector);
                let (kind, text) = if self.preview_on_primary {
                    (
                        DisplayStateKind::PreviewPrimary,
                        format!("Preview aktif di {mon_label}"),
                    )
                } else {
                    (
                        DisplayStateKind::Active,
                        format!("Aktif di {mon_label}"),
                    )
                };
                self.set_status(kind, text, Some(mon_label), Some(adapter), None);
            } else if let Ok(url) = normalize_and_validate_url(&self.config.queue_url) {
                tracing::warn!(
                    "Navigasi ke '{}' gagal (kode WebError={}, HTTP={}), menjadwalkan auto-reconnect...",
                    url,
                    info.error_status,
                    info.http_status_code
                );
                self.schedule_reconnect(&url, info.error_status);
            }
        }
    }

    fn handle_process_failed(&mut self) {
        self.attempt_webview_recovery();
    }

    fn attempt_webview_recovery(&mut self) {
        if self.shutting_down {
            return;
        }
        if self.webview_recovery_attempts >= MAX_WEBVIEW_RECOVERY_ATTEMPTS {
            tracing::error!(
                "Recovery WebView2 telah mencapai batas maksimal ({MAX_WEBVIEW_RECOVERY_ATTEMPTS}x)."
            );
            self.is_reconnecting = false;
            self.cancel_reconnect_timer();
            let mon_label = self.status.active_monitor_label.clone();
            let adapter = self.status.active_adapter_name.clone();
            self.set_status(
                DisplayStateKind::WebViewError,
                "WebView2 gagal dipulihkan (klik Reload di tray)".to_string(),
                mon_label,
                adapter,
                Some(
                    "WebView2 mengalami crash berulang. Coba klik 'Reload Halaman Antrian' di System Tray atau cek driver VGA."
                        .to_string(),
                ),
            );
            return;
        }

        self.webview_recovery_attempts += 1;
        let attempt = self.webview_recovery_attempts;
        tracing::warn!(
            "Memulihkan WebView2 (percobaan {attempt}/{MAX_WEBVIEW_RECOVERY_ATTEMPTS})..."
        );

        match self.display.recreate_after_crash() {
            Ok(()) => {
                tracing::info!("WebView2 berhasil dibuat ulang pada percobaan ke-{attempt}.");
                self.is_reconnecting = false;
                self.cancel_reconnect_timer();
                // Pastikan window display ditampilkan kembali pada monitor target + tepat 1x navigasi
                self.sync_display_and_status(true);
            }
            Err(e) => {
                let backoff = compute_recovery_backoff_secs(
                    self.config.retry_interval_secs,
                    attempt.saturating_sub(1),
                );
                tracing::error!(
                    "Recovery WebView2 percobaan ke-{attempt} gagal: {e:#}. Retry dalam {backoff} dtk."
                );
                self.is_reconnecting = true;
                let mon_label = self.status.active_monitor_label.clone();
                let adapter = self.status.active_adapter_name.clone();
                self.set_status(
                    DisplayStateKind::Reconnecting,
                    format!(
                        "Memulihkan WebView2 ({attempt}/{MAX_WEBVIEW_RECOVERY_ATTEMPTS}, {backoff} dtk)..."
                    ),
                    mon_label,
                    adapter,
                    Some(format!("Recovery WebView2 gagal: {e}")),
                );
                unsafe {
                    let _ = SetTimer(Some(self.hwnd), TIMER_RECONNECT, backoff * 1000, None);
                }
            }
        }
    }

    fn open_settings_window(&mut self) {
        // Cek apakah child --settings masih hidup
        if let Some(ref mut child) = self.settings_child {
            match child.try_wait() {
                Ok(None) => {
                    // Masih berjalan -> angkat ke depan
                    let title_w = to_wide_null(SETTINGS_WINDOW_TITLE);
                    unsafe {
                        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(title_w.as_ptr())) {
                            if !hwnd.is_invalid() {
                                if IsIconic(hwnd).as_bool() {
                                    let _ = ShowWindow(hwnd, SW_RESTORE);
                                }
                                let _ = SetForegroundWindow(hwnd);
                                return;
                            }
                        }
                    }
                    return;
                }
                _ => {
                    self.settings_child = None;
                }
            }
        }

        match std::env::current_exe() {
            Ok(exe) => match Command::new(exe).arg("--settings").spawn() {
                Ok(child) => {
                    self.settings_child = Some(child);
                }
                Err(e) => {
                    tracing::error!("Gagal membuka window Pengaturan GPUI: {e}");
                }
            },
            Err(e) => tracing::error!("Gagal membaca current_exe: {e}"),
        }
    }

    fn reload_config_and_apply(&mut self) {
        self.config = AppConfig::load();
        tracing::info!(
            "ApplyConfig: url='{}', mode={:?}, display_enabled={}, always_on_top={}, prevent_sleep={}",
            self.config.queue_url,
            self.config.monitor_mode,
            self.config.display_enabled,
            self.config.always_on_top,
            self.config.prevent_sleep
        );
        if let Err(e) = autostart::set_autostart(self.config.auto_start) {
            tracing::warn!("Gagal sinkronisasi auto-start HKCU: {e:#}");
        }
        self.sync_display_and_status(true);
    }

    /// Pintasan darurat global (`Ctrl+Alt+Shift+S` atau fallback `Ctrl+Alt+Shift+H`):
    /// 1. Sembunyikan display terlebih dahulu agar layar petugas langsung bebas seketika,
    /// 2. Simpan `display_enabled = false` ke disk dan laporkan jika penyimpanan gagal,
    /// 3. Buka jendela Pengaturan ke depan layar.
    fn trigger_emergency_hide(&mut self) {
        let hk_label = self
            .emergency_hotkey
            .clone()
            .unwrap_or_else(|| "Pintasan Darurat".to_string());
        tracing::warn!(
            "Pintasan darurat ({hk_label}) ditekan! Menyembunyikan layar antrian & membuka Pengaturan..."
        );

        // 1. Naikkan generasi emergency hide & sembunyikan layar dulu sebelum disk I/O
        self.emergency_hide_gen = self.emergency_hide_gen.wrapping_add(1);
        apply_emergency_hide_config(&mut self.config, &mut self.preview_on_primary);
        self.sync_display_and_status(false);

        // 2. Simpan konfigurasi & tangani kegagalan penyimpanan secara eksplisit
        let save_err = self.config.save().err().map(|e| format!("{e:#}"));
        if let Some(ref err) = save_err {
            tracing::error!(
                "Emergency hide berhasil menyembunyikan layar, tetapi gagal menyimpan config.json: {err}"
            );
            self.set_status(
                DisplayStateKind::Hidden,
                format!("Display disembunyikan ({hk_label}), gagal menyimpan config!"),
                None,
                None,
                Some(format!(
                    "Gagal menyimpan config.json ({err}). Display dapat muncul kembali setelah restart."
                )),
            );
            self.tray.show_balloon(
                "Layar Disembunyikan (Gagal Simpan Config)",
                "Layar antrian sudah disembunyikan, namun config.json gagal disimpan. Periksa izin folder %APPDATA%.",
            );
        } else {
            self.set_status(
                DisplayStateKind::Hidden,
                format!("Display disembunyikan (Pintasan Darurat {hk_label})"),
                None,
                None,
                None,
            );
            self.tray.show_balloon(
                "Layar Antrian Disembunyikan",
                &format!(
                    "Pintasan darurat {hk_label} aktif. Pengaturan dibuka agar Anda dapat memilih monitor yang tepat."
                ),
            );
        }

        // 3. Buka / angkat jendela Pengaturan
        self.open_settings_window();
    }

    fn handle_display_user_close(&mut self) {
        if self.preview_on_primary {
            tracing::info!("User menutup layar Preview via Alt+F4; menonaktifkan Preview Layar Utama.");
            self.preview_on_primary = false;
            self.sync_display_and_status(false);
            self.open_settings_window();
        } else {
            self.trigger_emergency_hide();
        }
    }

    fn handle_tray_menu_cmd(&mut self, cmd: u32) {
        match cmd {
            MENU_OPEN_SETTINGS => self.open_settings_window(),
            MENU_RELOAD => self.trigger_manual_reload(),
            MENU_TOGGLE_DISPLAY => {
                self.config.display_enabled = !self.config.display_enabled;
                if !self.config.display_enabled {
                    self.preview_on_primary = false;
                }
                let _ = self.config.save();
                self.sync_display_and_status(false);
            }
            MENU_IDENTIFY_SCREENS => overlay::show_identify_overlays(),
            MENU_PREVIEW_PRIMARY => {
                self.preview_on_primary = !self.preview_on_primary;
                self.sync_display_and_status(false);
            }
            MENU_CHECK_UPDATE => {
                if let Ok(launcher) = std::env::var("SIGITA_LAUNCHER_EXE") {
                    let p = std::path::PathBuf::from(launcher.trim());
                    if p.exists() {
                        let _ = Command::new(p).arg("--check-update").spawn();
                    }
                }
            }
            MENU_QUIT => self.shutdown_and_quit(),
            _ => {}
        }
    }

    fn drain_ipc(&mut self) {
        let mut pending = Vec::new();
        while let Ok(item) = self.ipc_rx.try_recv() {
            pending.push(item);
        }

        for (cmd, resp_tx) in pending {
            match cmd {
                IpcCommand::OpenSettings => {
                    self.open_settings_window();
                    let _ = resp_tx.send(IpcResponse::Ok);
                }
                IpcCommand::GetStatus => {
                    let _ = resp_tx.send(IpcResponse::Status(self.status.clone()));
                }
                IpcCommand::ApplyConfig => {
                    self.reload_config_and_apply();
                    let _ = resp_tx.send(IpcResponse::Ok);
                }
                IpcCommand::ReloadDisplay => {
                    self.trigger_manual_reload();
                    let _ = resp_tx.send(IpcResponse::Ok);
                }
                IpcCommand::ToggleDisplayVisible => {
                    self.config.display_enabled = !self.config.display_enabled;
                    if !self.config.display_enabled {
                        self.preview_on_primary = false;
                    }
                    let _ = self.config.save();
                    self.sync_display_and_status(false);
                    let _ = resp_tx.send(IpcResponse::Ok);
                }
                IpcCommand::SetPreviewPrimary {
                    enabled,
                    expected_emergency_gen,
                } => {
                    if enabled
                        && is_preview_request_stale(expected_emergency_gen, self.emergency_hide_gen)
                    {
                        tracing::warn!(
                            "Menolak permintaan Preview basi (expected_gen={:?}, current_gen={}) karena Pintasan Darurat baru aktif.",
                            expected_emergency_gen,
                            self.emergency_hide_gen
                        );
                        let _ = resp_tx.send(IpcResponse::Error {
                            message: "Permintaan Preview dibatalkan karena Pintasan Darurat baru saja digunakan."
                                .to_string(),
                        });
                        continue;
                    }
                    tracing::info!(
                        "IPC SetPreviewPrimary: enabled={}, always_on_top={}, url='{}'",
                        enabled,
                        self.config.always_on_top,
                        self.config.queue_url
                    );
                    self.preview_on_primary = enabled;
                    self.sync_display_and_status(false);
                    if enabled {
                        let exit_hint = match self.emergency_hotkey.as_deref() {
                            Some(hk) => format!("Tekan {hk}, Alt+F4, atau klik System Tray untuk menutup Preview."),
                            None => "Pintasan global tidak tersedia (Always on Top dinonaktifkan). Gunakan Alt+F4, Alt+Tab, atau Tray untuk menutup.".to_string(),
                        };
                        self.tray.show_balloon("Preview Layar Utama Aktif", &exit_hint);
                    }
                    let _ = resp_tx.send(IpcResponse::Ok);
                }
                IpcCommand::IdentifyMonitors => {
                    overlay::show_identify_overlays();
                    let _ = resp_tx.send(IpcResponse::Ok);
                }
                IpcCommand::Quit => {
                    let _ = resp_tx.send(IpcResponse::Ok);
                    self.shutdown_and_quit();
                    return;
                }
            }
        }
    }

    /// Shutdown aman bebas RefCell re-entrancy:
    /// TIDAK memanggil `DestroyWindow(self.hwnd)` saat borrow masih aktif;
    /// cukup `PostQuitMessage(0)` dan `DestroyWindow` dipanggil bersih setelah message loop keluar.
    fn shutdown_and_quit(&mut self) {
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;
        tracing::info!("Menghentikan Sigita Display Host...");
        self.cancel_reconnect_timer();
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_STARTUP_DELAY);
            let _ = KillTimer(Some(self.hwnd), TIMER_DISPLAY_DEBOUNCE);
            let _ = KillTimer(Some(self.hwnd), TIMER_TOPOLOGY_POLL);
            let _ = KillTimer(Some(self.hwnd), TIMER_READY_ACK);
            let _ = KillTimer(Some(self.hwnd), TIMER_SLOW_LOAD_CHECK);
        }

        self.health.stop();
        self.alert.destroy();

        if let Some(mut child) = self.settings_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }

        self.display.shutdown();
        self.tray.remove();
        unsafe {
            PostQuitMessage(0);
        }
    }
}

pub fn run_host(is_autostart: bool) -> Result<()> {
    // Wajib inisialisasi COM Apartment-Threaded di thread UI sebelum WebView2 dibuat
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let config = AppConfig::load();
    // Refresh entri per-user Installed Apps & sinkronisasi HKCU Run (0 UAC)
    if let Err(e) = autostart::register_installed_app() {
        tracing::warn!("Gagal mendaftarkan HKCU Installed Apps: {e:#}");
    }
    if let Err(e) = autostart::set_autostart(config.auto_start) {
        tracing::warn!("Gagal sinkronisasi auto-start HKCU: {e:#}");
    }

    let class_w = to_wide_null(HOST_WND_CLASS);
    let hinstance: HINSTANCE = unsafe {
        GetModuleHandleW(PCWSTR::null())
            .map(HINSTANCE::from)
            .unwrap_or_default()
    };

    let wc = WNDCLASSW {
        lpfnWndProc: Some(host_wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_w.as_ptr()),
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_w.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .context("Gagal membuat Host Win32 window")?;

    let taskbar_msg_w = to_wide_null("TaskbarCreated");
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(PCWSTR(taskbar_msg_w.as_ptr())) };

    let (ipc_tx, ipc_rx) = mpsc::channel();
    let wake_hwnd_raw = hwnd.0 as isize;
    instance::start_ipc_server(ipc_tx, move || unsafe {
        let target = HWND(wake_hwnd_raw as *mut std::ffi::c_void);
        let _ = PostMessageW(Some(target), WM_APP_IPC_WAKE, WPARAM(0), LPARAM(0));
    });

    let tray = TrayController::new(hwnd);
    let display = DisplayWindow::create(hwnd)?;
    let alert = PrimaryAlertWindow::create(hwnd);
    let health = HealthMonitor::start(hwnd);
    let monitors = enumerate_monitors();
    let last_topology_sig = topology_signature(&monitors);

    let need_startup_delay = is_autostart && config.startup_delay_secs > 0;
    let should_open_settings = !is_autostart || !config.has_valid_url();

    // Daftarkan pintasan darurat global Ctrl+Alt+Shift+S, fallback ke Ctrl+Alt+Shift+H bila gagal
    // (hindari VK_F12 karena dicadangkan Windows untuk debugger).
    let registered_hotkey = unsafe {
        match RegisterHotKey(
            Some(hwnd),
            HOTKEY_EMERGENCY_HIDE,
            MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
            b'S' as u32,
        ) {
            Ok(()) => {
                tracing::info!("Pintasan darurat global {EMERGENCY_HOTKEY_LABEL} aktif.");
                Some(EMERGENCY_HOTKEY_LABEL.to_string())
            }
            Err(e1) => {
                tracing::warn!(
                    "Pintasan darurat {EMERGENCY_HOTKEY_LABEL} gagal didaftarkan ({e1}); mencoba fallback {EMERGENCY_HOTKEY_FALLBACK_LABEL}..."
                );
                match RegisterHotKey(
                    Some(hwnd),
                    HOTKEY_EMERGENCY_HIDE,
                    MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
                    b'H' as u32,
                ) {
                    Ok(()) => {
                        tracing::info!(
                            "Pintasan darurat fallback {EMERGENCY_HOTKEY_FALLBACK_LABEL} aktif."
                        );
                        Some(EMERGENCY_HOTKEY_FALLBACK_LABEL.to_string())
                    }
                    Err(e2) => {
                        tracing::warn!(
                            "Semua pintasan darurat global gagal didaftarkan ({e2}). Always on Top dibatasi saat Preview Layar Utama; gunakan Alt+F4 / Tray."
                        );
                        None
                    }
                }
            }
        }
    };

    let mut state = HostState {
        hwnd,
        taskbar_created_msg,
        config,
        status: RuntimeStatus::default(),
        monitors,
        last_topology_sig,
        preview_on_primary: false,
        startup_ready: !need_startup_delay,
        is_reconnecting: false,
        navigation_pending: false,
        shutting_down: false,
        ready_ack_sent: false,
        emergency_hotkey: registered_hotkey,
        emergency_hide_gen: 0,
        connecting_since: None,
        server_degraded_reason: None,
        ajax_degraded_reason: None,
        pending_safe_reload_seq: None,
        pending_safe_reload_ajax_gen: None,
        webview_recovery_attempts: 0,
        tray,
        display,
        alert,
        health,
        ipc_rx,
        settings_child: None,
    };

    state.sync_display_and_status(true);

    if need_startup_delay {
        let delay_ms = state.config.startup_delay_secs.clamp(1, 60) * 1000;
        tracing::info!(
            "Mode --autostart: menunggu {} detik agar driver VGA & jaringan LAN siap...",
            state.config.startup_delay_secs
        );
        unsafe {
            let _ = SetTimer(Some(hwnd), TIMER_STARTUP_DELAY, delay_ms, None);
        }
    }

    // Polling ringan tiap 3 detik untuk mendeteksi hot-plug monitor pada adapter VGA/USB-HDMI
    unsafe {
        let _ = SetTimer(Some(hwnd), TIMER_TOPOLOGY_POLL, 3000, None);
        // Konfirmasi kesiapan startup ke updater setelah Win32 message loop aktif 250ms
        if std::env::var("SIGITA_UPDATE_READY_TOKEN").is_ok() {
            let _ = SetTimer(Some(hwnd), TIMER_READY_ACK, 250, None);
        }
    }

    if should_open_settings {
        state.open_settings_window();
    }

    HOST_STATE.with(|slot| {
        *slot.borrow_mut() = Some(state);
    });

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0).as_bool() } {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Lepaskan state sebelum DestroyWindow agar 0% risiko RefCell re-entrancy!
    HOST_STATE.with(|slot| {
        *slot.borrow_mut() = None;
    });

    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_EMERGENCY_HIDE);
        let _ = DestroyWindow(hwnd);
        CoUninitialize();
    }

    Ok(())
}

unsafe extern "system" fn host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Khusus klik kanan/kiri Tray: lepaskan RefCell borrow SEBELUM TrackPopupMenuEx (nested message loop)!
    if msg == WM_TRAY_CALLBACK {
        let mouse_msg = (lparam.0 & 0xFFFF) as u32;
        if mouse_msg == WM_RBUTTONUP || mouse_msg == WM_LBUTTONUP {
            let snapshot = HOST_STATE.with(|slot| {
                let Ok(borrow) = slot.try_borrow() else {
                    return None;
                };
                borrow.as_ref().map(|s| {
                    (
                        format!("Status: {}", s.status.status_text),
                        s.config.display_enabled,
                        s.preview_on_primary,
                        s.emergency_hotkey.clone(),
                    )
                })
            });

            if let Some((status_line, display_enabled, preview_on_primary, emergency_hotkey)) =
                snapshot
            {
                if let Some(cmd) = show_context_menu_for_hwnd(
                    hwnd,
                    &status_line,
                    display_enabled,
                    preview_on_primary,
                    emergency_hotkey.as_deref(),
                ) {
                    HOST_STATE.with(|slot| {
                        if let Ok(mut borrow) = slot.try_borrow_mut() {
                            if let Some(state) = borrow.as_mut() {
                                state.handle_tray_menu_cmd(cmd);
                            }
                        }
                    });
                }
            }
            return LRESULT(0);
        }
    }

    HOST_STATE.with(|slot| {
        let Ok(mut borrow) = slot.try_borrow_mut() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        let Some(state) = borrow.as_mut() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };

        if msg == state.taskbar_created_msg && state.taskbar_created_msg != 0 {
            tracing::info!("Explorer taskbar di-restart, menampilkan ulang ikon tray...");
            state.tray.re_add();
            return LRESULT(0);
        }

        match msg {
            WM_TRAY_CALLBACK => {
                let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                if mouse_msg == WM_LBUTTONDBLCLK {
                    state.open_settings_window();
                }
                LRESULT(0)
            }
            WM_APP_IPC_WAKE => {
                state.drain_ipc();
                LRESULT(0)
            }
            WM_DISPLAY_NAV_RESULT => {
                state.handle_nav_result();
                LRESULT(0)
            }
            WM_DISPLAY_PROCESS_FAILED => {
                state.handle_process_failed();
                LRESULT(0)
            }
            WM_DISPLAY_USER_CLOSE => {
                state.handle_display_user_close();
                LRESULT(0)
            }
            WM_DISPLAY_AJAX_STATUS => {
                state.handle_ajax_status(wparam.0 != 0, lparam.0 as i32);
                LRESULT(0)
            }
            WM_APP_HEALTH_UPDATE => {
                state.handle_health_update(wparam.0 as u64);
                LRESULT(0)
            }
            WM_ALERT_PRIMARY_ACTION => {
                state.handle_alert_primary_action(wparam.0);
                LRESULT(0)
            }
            WM_ALERT_OPEN_SETTINGS => {
                state.open_settings_window();
                LRESULT(0)
            }
            WM_HOTKEY => {
                if wparam.0 as i32 == HOTKEY_EMERGENCY_HIDE {
                    state.trigger_emergency_hide();
                }
                LRESULT(0)
            }
            WM_DISPLAYCHANGE | WM_POWERBROADCAST => {
                tracing::info!("Perubahan display/power Windows terdeteksi, menjadwalkan re-attach...");
                let _ = SetTimer(Some(hwnd), TIMER_DISPLAY_DEBOUNCE, 600, None);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_TIMER => {
                match wparam.0 {
                    TIMER_STARTUP_DELAY => {
                        let _ = KillTimer(Some(hwnd), TIMER_STARTUP_DELAY);
                        state.startup_ready = true;
                        state.sync_display_and_status(true);
                    }
                    TIMER_DISPLAY_DEBOUNCE => {
                        let _ = KillTimer(Some(hwnd), TIMER_DISPLAY_DEBOUNCE);
                        state.webview_recovery_attempts = 0;
                        state.sync_display_and_status(false);
                        state.alert.ensure_topmost_and_in_bounds();
                    }
                    TIMER_TOPOLOGY_POLL => {
                        let latest = enumerate_monitors();
                        let sig = topology_signature(&latest);
                        if sig != state.last_topology_sig {
                            tracing::info!(
                                "Perubahan topologi monitor terdeteksi (polling): {} layar aktif.",
                                latest.len()
                            );
                            state.sync_display_and_status(false);
                            state.alert.ensure_topmost_and_in_bounds();
                        } else {
                            if state.display.is_visible()
                                && effective_always_on_top(
                                    state.config.always_on_top,
                                    state.preview_on_primary,
                                    state.emergency_hotkey.is_some(),
                                )
                            {
                                // Tegaskan ulang HWND_TOPMOST berkala tanpa mencuri fokus;
                                // saat Preview atau overlay Identifikasi aktif, hanya pulihkan jika WS_EX_TOPMOST sempat hilang.
                                let force_zorder =
                                    !state.preview_on_primary && !overlay::is_identify_active();
                                state.display.enforce_always_on_top(true, force_zorder);
                            }
                            if state.alert.is_visible() && !overlay::is_identify_active() {
                                state.alert.ensure_topmost_and_in_bounds();
                            }
                        }
                    }
                    TIMER_RECONNECT => {
                        let _ = KillTimer(Some(hwnd), TIMER_RECONNECT);
                        if state.is_reconnecting {
                            if !state.display.has_webview() {
                                // WebView2 sebelumnya gagal dibuat ulang -> coba recovery ulang dengan backoff!
                                state.attempt_webview_recovery();
                            } else if let Ok(url) =
                                normalize_and_validate_url(&state.config.queue_url)
                            {
                                tracing::info!("Mencoba menghubungkan ulang ke {url}...");
                                state.navigation_pending = true;
                                if let Err(e) = state.display.navigate(&url) {
                                    tracing::warn!("Retry navigasi gagal: {e:#}");
                                    state.navigation_pending = false;
                                    state.schedule_reconnect(&url, 11);
                                }
                            }
                        }
                    }
                    TIMER_READY_ACK => {
                        let _ = KillTimer(Some(hwnd), TIMER_READY_ACK);
                        state.try_emit_ready_ack();
                    }
                    TIMER_SLOW_LOAD_CHECK => {
                        state.sync_primary_alert();
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    })
}

fn write_update_ready_ack(state_tag: &str) {
    if let Ok(token) = std::env::var("SIGITA_UPDATE_READY_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            let dir = crate::app_info::local_data_dir().join("updates");
            let _ = std::fs::create_dir_all(&dir);
            let ack_path = dir.join("ready_ack.txt");
            let payload = format!(
                "{token}|{}|{}|{state_tag}",
                crate::app_info::APP_VERSION,
                std::process::id()
            );
            let _ = std::fs::write(ack_path, payload);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webview_recovery_backoff_grows_and_caps_at_60s() {
        assert_eq!(compute_recovery_backoff_secs(5, 0), 5);
        assert_eq!(compute_recovery_backoff_secs(5, 1), 10);
        assert_eq!(compute_recovery_backoff_secs(5, 2), 20);
        assert_eq!(compute_recovery_backoff_secs(5, 3), 40);
        assert_eq!(compute_recovery_backoff_secs(5, 4), 60);
        assert_eq!(compute_recovery_backoff_secs(5, 10), 60);
    }

    #[test]
    fn stale_navigation_callbacks_are_rejected_after_hide_or_monitor_unplug() {
        // 1. Preview ditutup saat loading -> display tidak visible & active_gen None -> ditolak!
        assert!(!should_accept_nav_result(false, false, 1, None));
        // 2. Monitor kedua dicabut saat navigasi -> tidak ada monitor aktif -> ditolak!
        assert!(!should_accept_nav_result(true, false, 2, Some(2)));
        // 3. Navigasi lama (gen 1) kalah oleh navigasi baru (gen 2) -> ditolak!
        assert!(!should_accept_nav_result(true, true, 1, Some(2)));
        // 4. Navigasi aktif yang cocok & monitor valid -> diterima!
        assert!(should_accept_nav_result(true, true, 2, Some(2)));
    }

    #[test]
    fn emergency_hide_disables_display_and_preview_persistently() {
        let mut cfg = AppConfig {
            display_enabled: true,
            always_on_top: true,
            ..AppConfig::default()
        };
        let mut preview = true;
        apply_emergency_hide_config(&mut cfg, &mut preview);
        assert!(!cfg.display_enabled);
        assert!(!preview);
        // Preferensi always_on_top user tetap terjaga agar tidak hilang saat diaktifkan lagi nanti
        assert!(cfg.always_on_top);
    }

    #[test]
    fn preview_disables_always_on_top_when_emergency_hotkey_unavailable() {
        // Hotkey gagal daftar + Preview di Layar Utama -> Always on Top wajib dibatasi (false)
        assert!(!effective_always_on_top(true, true, false));
        // Hotkey aktif + Preview -> Always on Top diizinkan
        assert!(effective_always_on_top(true, true, true));
        // Layar kedua normal (bukan preview) -> tetap ikuti pilihan user
        assert!(effective_always_on_top(true, false, false));
        assert!(!effective_always_on_top(false, false, true));
    }

    #[test]
    fn manual_reload_probes_first_only_when_active_and_server_degraded() {
        assert!(should_probe_before_reload(DisplayStateKind::Active, true, true));
        assert!(!should_probe_before_reload(DisplayStateKind::Active, true, false));
        assert!(!should_probe_before_reload(DisplayStateKind::Reconnecting, true, true));
        assert!(!should_probe_before_reload(DisplayStateKind::Active, false, true));

        // Safe reload TIDAK boleh disetujui oleh Unverified/Unhealthy, perubahan daftar AJAX selama probe,
        // atau saat POST AJAX masih degraded tanpa health_check_url
        assert!(can_approve_safe_reload(&HealthResult::Healthy, false, false, true));
        assert!(!can_approve_safe_reload(&HealthResult::Healthy, false, false, false));
        assert!(!can_approve_safe_reload(
            &HealthResult::Unverified("WinHTTP unavailable".to_string()),
            false,
            false,
            true
        ));
        assert!(!can_approve_safe_reload(
            &HealthResult::Unhealthy("502".to_string()),
            false,
            false,
            true
        ));
        assert!(!can_approve_safe_reload(&HealthResult::Healthy, true, false, true));
        assert!(can_approve_safe_reload(&HealthResult::Healthy, true, true, true));
    }

    #[test]
    fn stale_preview_request_after_emergency_hide_is_rejected() {
        assert!(is_preview_request_stale(Some(0), 1));
        assert!(!is_preview_request_stale(Some(1), 1));
        assert!(!is_preview_request_stale(None, 1));
    }
}
