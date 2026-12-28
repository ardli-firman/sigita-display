use std::process::Command;
use std::time::{Duration, SystemTime};

use gpui_kit::{
    component::{
        button::{Button, ButtonVariants as _},
        input::{Input, InputState},
        scroll::ScrollableElement as _,
        switch::Switch,
        ActiveTheme as _, Sizable as _, StyledExt as _,
    },
    prelude::FluentBuilder as _,
    *,
};

use crate::app_info;
use crate::autostart;
use crate::config::{
    normalize_and_validate_url, normalize_optional_url, AppConfig, DisplayStateKind,
    MonitorSelectionMode, RuntimeStatus,
};
use crate::host::SETTINGS_WINDOW_TITLE;
use crate::instance::{self, IpcCommand, IpcResponse};
use crate::monitor::{enumerate_monitors, MonitorInfo};

pub fn run_settings_window() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);

            let bounds = Bounds::centered(None, size(px(820.0), px(760.0)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(SETTINGS_WINDOW_TITLE.into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(700.0), px(600.0))),
                ..Default::default()
            };

            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| SettingsView::new(window, cx))
            })
            .detach_and_log_err(cx);
        });
}

const LOG_PREVIEW_LINES: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModalTone {
    Success,
    Warning,
    Error,
    Info,
}

#[derive(Debug, Clone)]
struct ModalNotice {
    tone: ModalTone,
    title: String,
    message: String,
    confirm_preview: bool,
    pending_preview_emergency_gen: Option<u64>,
}

#[derive(Debug, Clone)]
struct ToastNotice {
    id: u64,
    tone: ModalTone,
    title: String,
    message: String,
}

struct SettingsView {
    config: AppConfig,
    monitors: Vec<MonitorInfo>,
    status: RuntimeStatus,
    url_input: Entity<InputState>,
    health_url_input: Entity<InputState>,
    log_preview: String,
    toast: Option<ToastNotice>,
    toast_seq: u64,
    modal: Option<ModalNotice>,
    modal_focus: FocusHandle,
    pending_modal_focus: bool,
    confirm_uninstall: bool,
}

impl SettingsView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut config = AppConfig::load();
        // Jika config sudah ada, pastikan tampilan toggle merefleksikan status HKCU Run bila belum pernah diubah
        if app_info::config_path().exists() {
            config.auto_start = config.auto_start && autostart::is_autostart_enabled();
        } else {
            config.auto_start = true;
        }

        let initial_url = config.queue_url.clone();
        let url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Contoh: http://192.168.1.10:8080/antrian")
                .default_value(initial_url)
        });
        let initial_health_url = config.health_check_url.clone().unwrap_or_default();
        let health_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Opsional: http://192.168.1.10:8080/api/nomor-antrian (kosong = cek URL utama)")
                .default_value(initial_health_url)
        });

        let monitors = enumerate_monitors();
        let status = fetch_live_status();
        let log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
        let modal_focus = cx.focus_handle();

        // Jika jendela Pengaturan baru dibuka sesudah Emergency Hide yang gagal menyimpan config.json,
        // langsung tampilkan modal peringatan agar user tidak melewatkan error tersebut.
        let initial_modal = if status.state == DisplayStateKind::Hidden {
            status.last_error.clone().map(|err| ModalNotice {
                tone: ModalTone::Warning,
                title: "Layar Disembunyikan — Gagal Menyimpan Konfigurasi".to_string(),
                message: err,
                confirm_preview: false,
                pending_preview_emergency_gen: None,
            })
        } else {
            None
        };
        if initial_modal.is_some() {
            window.focus(&modal_focus, cx);
        }

        // Sinkronkan ulang status, log, dan display_enabled (mis. setelah Ctrl+Alt+Shift+S atau aksi Tray)
        // setiap kali jendela Pengaturan kembali aktif/fokus tanpa menimpa editan form lain.
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.sync_on_window_focus(Some(window), cx);
            }
        })
        .detach();

        // Pendamping ringan (800ms): pantau perubahan metadata runtime_status.json agar UI tetap
        // tersinkron walau jendela Pengaturan tidak pernah kehilangan fokus (karena Display memakai
        // SW_SHOWNOACTIVATE/SWP_NOACTIVATE), misalnya saat Preview langsung ditutup via Ctrl+Alt+Shift+S!
        let status_file = app_info::status_path();
        let initial_sig = file_mtime_sig(&status_file);
        cx.spawn(async move |this, cx| {
            let mut last_sig = initial_sig;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(800))
                    .await;
                let cur_sig = file_mtime_sig(&status_file);
                if cur_sig != last_sig {
                    last_sig = cur_sig;
                    if this
                        .update(cx, |view, cx| {
                            view.sync_on_window_focus(None, cx);
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }
        })
        .detach();

        Self {
            config,
            monitors,
            status,
            url_input,
            health_url_input,
            log_preview,
            toast: None,
            toast_seq: 0,
            modal: initial_modal,
            modal_focus,
            pending_modal_focus: false,
            confirm_uninstall: false,
        }
    }

    fn show_toast(
        &mut self,
        tone: ModalTone,
        title: impl Into<String>,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.toast_seq = self.toast_seq.wrapping_add(1);
        let toast_id = self.toast_seq;
        self.toast = Some(ToastNotice {
            id: toast_id,
            tone,
            title: title.into(),
            message: message.into(),
        });
        // Auto-dismiss hanya untuk Info/Success agar peringatan & error tetap terbaca sampai ditutup.
        if matches!(tone, ModalTone::Success | ModalTone::Info) {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(4500))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if view.toast.as_ref().map(|t| t.id) == Some(toast_id) {
                        view.toast = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn show_modal(
        &mut self,
        tone: ModalTone,
        title: impl Into<String>,
        message: impl Into<String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        // Bersihkan toast saat modal muncul agar tidak pernah bertumpuk dua notifikasi sekaligus.
        self.toast = None;
        self.modal = Some(ModalNotice {
            tone,
            title: title.into(),
            message: message.into(),
            confirm_preview: false,
            pending_preview_emergency_gen: None,
        });
        if let Some(w) = window {
            w.focus(&self.modal_focus, cx);
            self.pending_modal_focus = false;
        } else {
            self.pending_modal_focus = true;
        }
        cx.notify();
    }

    fn sync_on_window_focus(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let prev_enabled = self.status.display_enabled;
        let prev_err = self.status.last_error.clone();
        let latest_status = fetch_live_status();
        if latest_status.display_enabled != prev_enabled {
            self.config.display_enabled = latest_status.display_enabled;
        }
        // Batalkan dialog konfirmasi Preview HANYA jika emergency_hide_gen berubah
        // atau display_enabled baru saja berubah dari true -> false (jangan tutup saat memang sudah false!).
        if let Some(ref modal) = self.modal {
            if modal.confirm_preview
                && should_cancel_preview_modal(
                    prev_enabled,
                    latest_status.display_enabled,
                    modal.pending_preview_emergency_gen,
                    latest_status.emergency_hide_gen,
                )
            {
                self.modal = None;
            }
        }
        let new_hidden_save_err = latest_status.state == DisplayStateKind::Hidden
            && latest_status.last_error.is_some()
            && latest_status.last_error != prev_err;
        self.status = latest_status;
        self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
        if new_hidden_save_err {
            if let Some(err) = self.status.last_error.clone() {
                self.show_modal(
                    ModalTone::Warning,
                    "Layar Disembunyikan — Gagal Menyimpan Konfigurasi",
                    err,
                    window,
                    cx,
                );
                return;
            }
        }
        cx.notify();
    }

    fn refresh_monitors_and_status(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.monitors = enumerate_monitors();
        self.status = fetch_live_status();
        self.config.display_enabled = self.status.display_enabled;
        self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
        let count = self.monitors.len();
        self.show_toast(
            ModalTone::Info,
            "Scan Monitor Selesai",
            format!("{count} layar aktif terdeteksi & status live telah diperbarui."),
            cx,
        );
    }

    fn refresh_logs(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
        self.show_toast(
            ModalTone::Info,
            "Log Diperbarui",
            "Menampilkan catatan log terbaru dari Host Sigita Display.",
            cx,
        );
    }

    fn open_logs_folder(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let _ = app_info::ensure_app_dirs();
        let dir = app_info::logs_dir();
        match Command::new("explorer.exe").arg(&dir).spawn() {
            Ok(_) => self.show_toast(
                ModalTone::Info,
                "Folder Log Dibuka",
                format!("File Explorer dibuka di {}", dir.display()),
                cx,
            ),
            Err(e) => self.show_toast(
                ModalTone::Error,
                "Gagal Membuka Folder Log",
                format!("Tidak dapat membuka Explorer ({e}). Path: {}", dir.display()),
                cx,
            ),
        }
    }

    fn clear_logs(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        match app_info::clear_host_logs() {
            Ok(()) => {
                self.log_preview = "Log dibersihkan.".to_string();
                self.show_toast(
                    ModalTone::Success,
                    "Log Dibersihkan",
                    "Catatan log debug berhasil dikosongkan.",
                    cx,
                );
            }
            Err(e) => {
                self.show_toast(
                    ModalTone::Error,
                    "Gagal Membersihkan Log",
                    format!("Tidak dapat mengosongkan file log: {e}"),
                    cx,
                );
            }
        }
    }

    fn save_and_apply(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let raw_url = self.url_input.read(cx).value().to_string();
        let normalized_url = match normalize_and_validate_url(&raw_url) {
            Ok(u) => u,
            Err(e) => {
                self.show_toast(
                    ModalTone::Error,
                    "URL Website Tidak Valid",
                    e.to_string(),
                    cx,
                );
                return;
            }
        };

        let raw_health = self.health_url_input.read(cx).value().to_string();
        let normalized_health = match normalize_optional_url(&raw_health) {
            Ok(u) => u,
            Err(e) => {
                self.show_toast(
                    ModalTone::Error,
                    "URL Cek Data/API Tidak Valid",
                    e.to_string(),
                    cx,
                );
                return;
            }
        };

        self.config.queue_url = normalized_url;
        self.config.health_check_url = normalized_health;

        if let Err(e) = self.config.save() {
            self.show_toast(
                ModalTone::Error,
                "Gagal Menyimpan Konfigurasi",
                format!("Tidak dapat menulis config.json: {e}"),
                cx,
            );
            return;
        }

        let autostart_err = autostart::set_autostart(self.config.auto_start)
            .err()
            .map(|e| format!("{e:#}"));

        match instance::send_command(&IpcCommand::ApplyConfig) {
            Ok(_) => {
                self.status = fetch_live_status();
                self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
                if let Some(err) = autostart_err {
                    self.show_toast(
                        ModalTone::Warning,
                        "Tersimpan (Peringatan Auto-Start)",
                        format!(
                            "Konfigurasi diterapkan ke layar antrian, tetapi sinkronisasi HKCU Auto-Start gagal ({err}). Status: {}",
                            self.status.status_text
                        ),
                        cx,
                    );
                } else {
                    self.show_toast(
                        ModalTone::Success,
                        "Pengaturan Tersimpan & Diterapkan",
                        format!("Status saat ini: {}", self.status.status_text),
                        cx,
                    );
                }
            }
            Err(ipc_err) => {
                self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
                let extra = autostart_err
                    .map(|e| format!(" Peringatan Auto-Start: {e}"))
                    .unwrap_or_default();
                self.show_toast(
                    ModalTone::Warning,
                    "Tersimpan (Host Belum Merespons)",
                    format!(
                        "Tersimpan di disk, tetapi gagal dikirim ke Host ({ipc_err}). Jalankan Sigita Display di System Tray.{extra}"
                    ),
                    cx,
                );
            }
        }
    }

    fn trigger_identify(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if instance::send_command(&IpcCommand::IdentifyMonitors).is_err() {
            crate::overlay::show_identify_overlays();
        }
        self.show_toast(
            ModalTone::Info,
            "Identifikasi Layar Aktif",
            "Nomor layar, resolusi, dan info GPU ditampilkan di setiap monitor selama 4 detik.",
            cx,
        );
    }

    fn trigger_reload(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        match instance::send_command(&IpcCommand::ReloadDisplay) {
            Ok(_) => {
                self.status = fetch_live_status();
                self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
                self.show_toast(
                    ModalTone::Success,
                    "Halaman Antrian Dimuat Ulang",
                    "Perintah reload berhasil dikirim ke layar antrian.",
                    cx,
                );
            }
            Err(e) => {
                self.show_toast(
                    ModalTone::Error,
                    "Host Tidak Aktif",
                    format!("Tidak dapat memuat ulang halaman karena Host belum berjalan: {e}"),
                    cx,
                );
            }
        }
    }

    fn toggle_preview_primary(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.status.preview_on_primary;
        if next {
            // Validasi & simpan seluruh pengaturan dulu, lalu tampilkan modal instruksi keluar
            // SEBELUM fullscreen Preview menutupi jendela Pengaturan (tidak tertimbun & tidak basi!).
            let raw_url = self.url_input.read(cx).value().to_string();
            let normalized_url = match normalize_and_validate_url(&raw_url) {
                Ok(u) => u,
                Err(e) => {
                    self.show_toast(
                        ModalTone::Error,
                        "URL Belum Valid untuk Preview",
                        format!("Isi URL website antrian yang valid terlebih dahulu sebelum Preview ({e})."),
                        cx,
                    );
                    return;
                }
            };

            let raw_health = self.health_url_input.read(cx).value().to_string();
            let normalized_health = match normalize_optional_url(&raw_health) {
                Ok(u) => u,
                Err(e) => {
                    self.show_toast(
                        ModalTone::Error,
                        "URL Cek Data/API Tidak Valid",
                        e.to_string(),
                        cx,
                    );
                    return;
                }
            };

            self.config.queue_url = normalized_url;
            self.config.health_check_url = normalized_health;
            if let Err(e) = self.config.save() {
                self.show_toast(
                    ModalTone::Error,
                    "Gagal Menyimpan Pengaturan",
                    format!("Tidak dapat menyimpan pengaturan sebelum Preview: {e}"),
                    cx,
                );
                return;
            }
            let autostart_err = autostart::set_autostart(self.config.auto_start)
                .err()
                .map(|e| format!("{e:#}"));

            // Wajib pastikan Host menerima ApplyConfig sebelum membuka Preview agar tidak tampil URL lama!
            if let Err(ipc_err) = instance::send_command(&IpcCommand::ApplyConfig) {
                self.show_toast(
                    ModalTone::Error,
                    "Gagal Menerapkan Konfigurasi ke Host",
                    format!(
                        "Konfigurasi tersimpan di disk, tetapi gagal diterapkan ke Host ({ipc_err}). Preview dibatalkan agar tidak menampilkan URL/pengaturan lama."
                    ),
                    cx,
                );
                return;
            }
            self.status = fetch_live_status();
            self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);

            let autostart_note = autostart_err
                .as_ref()
                .map(|e| format!("\nCatatan: Sinkronisasi Auto-Start HKCU gagal ({e})."))
                .unwrap_or_default();

            let (tone, title, msg) = if let Some(hk) = self.status.emergency_hotkey.clone() {
                (
                    if autostart_err.is_some() {
                        ModalTone::Warning
                    } else {
                        ModalTone::Info
                    },
                    "Siap Tampilkan Preview di Layar Utama".to_string(),
                    format!(
                        "Pengaturan telah disimpan & diterapkan (Always on Top: {}).\nSetelah klik 'Tampilkan Preview', website antrian tampil penuh di Layar Utama.\nTekan {hk}, Alt+F4, atau klik System Tray untuk menutup Preview.{autostart_note}",
                        if self.config.always_on_top { "ON" } else { "OFF" }
                    ),
                )
            } else {
                let extra = if self.config.always_on_top {
                    " Always on Top dinonaktifkan otomatis selama Preview agar layar tidak terkunci."
                } else {
                    ""
                };
                (
                    ModalTone::Warning,
                    "Peringatan: Pintasan Global Tidak Terdaftar".to_string(),
                    format!(
                        "Pengaturan telah disimpan & diterapkan, tetapi pintasan darurat global tidak tersedia di sesi Windows ini.{extra}\nGunakan Alt+F4, Alt+Tab, atau System Tray untuk menutup Preview.{autostart_note}"
                    ),
                )
            };

            let captured_gen = self.status.emergency_hide_gen;
            self.toast = None;
            self.modal = Some(ModalNotice {
                tone,
                title,
                message: msg,
                confirm_preview: true,
                pending_preview_emergency_gen: Some(captured_gen),
            });
            window.focus(&self.modal_focus, cx);
            cx.notify();
            return;
        }

        match instance::send_command(&IpcCommand::SetPreviewPrimary {
            enabled: false,
            expected_emergency_gen: None,
        }) {
            Ok(_) => {
                self.status = fetch_live_status();
                self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
                self.show_toast(
                    ModalTone::Info,
                    "Preview Layar Utama Dimatikan",
                    "Mode Preview di Layar Utama telah dimatikan.",
                    cx,
                );
            }
            Err(e) => {
                self.show_toast(
                    ModalTone::Error,
                    "Gagal Mengubah Mode Preview",
                    format!("Tidak dapat mengirim perintah Preview ke Host: {e}"),
                    cx,
                );
            }
        }
    }

    fn confirm_launch_preview(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let expected_gen = self
            .modal
            .as_ref()
            .and_then(|m| m.pending_preview_emergency_gen);
        self.modal = None;
        match instance::send_command(&IpcCommand::SetPreviewPrimary {
            enabled: true,
            expected_emergency_gen: expected_gen,
        }) {
            Ok(_) => {
                self.status = fetch_live_status();
                self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
                self.show_toast(
                    ModalTone::Success,
                    "Preview Layar Utama Aktif",
                    "Tampilan antrian sedang ditampilkan penuh di Layar Utama.",
                    cx,
                );
            }
            Err(e) => {
                self.show_toast(
                    ModalTone::Error,
                    "Gagal Mengaktifkan Preview",
                    format!("Tidak dapat mengirim perintah Preview ke Host: {e}"),
                    cx,
                );
            }
        }
    }

    fn trigger_check_update(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let target_exe = std::env::var("SIGITA_LAUNCHER_EXE")
            .ok()
            .map(std::path::PathBuf::from)
            .filter(|p| p.exists());

        match target_exe {
            Some(exe) => match Command::new(exe).arg("--check-update").spawn() {
                Ok(_) => {
                    self.show_toast(
                        ModalTone::Info,
                        "Cek Update Manual Dimulai",
                        "Mengecek rilis terbaru di GitHub. Dialog hasil akan muncul terpisah tanpa mengganggu layar antrian.",
                        cx,
                    );
                }
                Err(e) => {
                    self.show_toast(
                        ModalTone::Error,
                        "Gagal Membuka Updater",
                        format!("Tidak dapat menjalankan proses updater manual: {e}"),
                        cx,
                    );
                }
            },
            None => {
                self.show_toast(
                    ModalTone::Warning,
                    "Updater Memerlukan Launcher Universal",
                    "Fitur Cek Update Manual tersedia saat aplikasi dijalankan dari file tunggal sigita-display.exe Universal.",
                    cx,
                );
            }
        }
    }

    fn launch_confirmed_uninstall(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let target_exe = std::env::var("SIGITA_LAUNCHER_EXE")
            .ok()
            .map(std::path::PathBuf::from)
            .filter(|p| p.exists())
            .or_else(|| std::env::current_exe().ok());

        match target_exe {
            Some(exe) => {
                if let Err(e) = Command::new(exe)
                    .args(["--uninstall", "--confirmed"])
                    .spawn()
                {
                    self.show_toast(
                        ModalTone::Error,
                        "Gagal Memulai Uninstall",
                        format!("Tidak dapat menjalankan proses uninstall: {e}"),
                        cx,
                    );
                    return;
                }
                cx.quit();
            }
            None => {
                self.show_toast(
                    ModalTone::Error,
                    "Executable Tidak Ditemukan",
                    "Gagal menemukan lokasi file sigita-display.exe untuk uninstall.",
                    cx,
                );
            }
        }
    }

    fn status_badge_colors(&self) -> (Hsla, Hsla, &'static str) {
        match self.status.state {
            DisplayStateKind::Active | DisplayStateKind::PreviewPrimary => {
                (rgb(0xd1fae5).into(), rgb(0x065f46).into(), "AKTIF")
            }
            DisplayStateKind::WaitingForSecondScreen
            | DisplayStateKind::Connecting
            | DisplayStateKind::Reconnecting => {
                (rgb(0xfef3c7).into(), rgb(0x92400e).into(), "MENUNGGU")
            }
            DisplayStateKind::WebViewError => {
                (rgb(0xfee2e2).into(), rgb(0x991b1b).into(), "ERROR")
            }
            DisplayStateKind::Hidden | DisplayStateKind::NoUrl => {
                (rgb(0xe2e8f0).into(), rgb(0x334155).into(), "NONAKTIF")
            }
        }
    }
}

fn file_mtime_sig(path: &std::path::Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn fetch_live_status() -> RuntimeStatus {
    if let Ok(IpcResponse::Status(s)) = instance::send_command(&IpcCommand::GetStatus) {
        return s;
    }
    RuntimeStatus::load_snapshot().unwrap_or_default()
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_modal_focus {
            self.pending_modal_focus = false;
            if self.modal.is_some() {
                window.focus(&self.modal_focus, cx);
            }
        }
        let theme = cx.theme();
        let bg = theme.background;
        let card_bg = theme.secondary;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        let (badge_bg, badge_fg, badge_label) = self.status_badge_colors();
        let is_auto_mode = self.config.monitor_mode == MonitorSelectionMode::AutoSecondary;
        let preview_on = self.status.preview_on_primary;

        div()
            .id("settings-root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .text_color(fg)
            // === TOP HEADER ===
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px_5()
                    .py_3p5()
                    .border_b_1()
                    .border_color(border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_lg()
                                            .font_semibold()
                                            .child(app_info::APP_NAME),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px_2()
                                            .py_0p5()
                                            .rounded_md()
                                            .bg(card_bg)
                                            .border_1()
                                            .border_color(border)
                                            .text_xs()
                                            .text_color(muted)
                                            .child(format!("v{}", app_info::APP_VERSION)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child("Second Screen Antrian Local Network • Multi-GPU Safe • Bebas UAC"),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("btn-check-update-top")
                                    .small()
                                    .label("Cek Update")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.trigger_check_update(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-reload-top")
                                    .small()
                                    .label("Reload")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.trigger_reload(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-refresh-top")
                                    .small()
                                    .label("Refresh")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh_monitors_and_status(window, cx);
                                    })),
                            ),
                    ),
            )
            // === SCROLLABLE BODY ===
            .child(
                div()
                    .id("settings-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scrollbar()
                    .px_5()
                    .py_4()
                    .pb_6()
                    .flex()
                    .flex_col()
                    .gap_4()
                    // --- Live Status Banner ---
                    .child(
                        div()
                            .w_full()
                            .p_3()
                            .rounded_lg()
                            .bg(card_bg)
                            .border_1()
                            .border_color(border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px_2p5()
                                            .py_1()
                                            .rounded_full()
                                            .bg(badge_bg)
                                            .text_color(badge_fg)
                                            .text_xs()
                                            .font_semibold()
                                            .child(badge_label),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_medium()
                                                    .child(self.status.status_text.clone()),
                                            )
                                            .when_some(
                                                self.status.active_adapter_name.clone(),
                                                |el, adapter| {
                                                    el.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(muted)
                                                            .child(format!("GPU Adapter: {adapter}")),
                                                    )
                                                },
                                            )
                                            .when_some(
                                                self.status.last_error.clone(),
                                                |el, err| {
                                                    el.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(rgb(0xdc2626))
                                                            .child(err),
                                                    )
                                                },
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(format!("{} layar terdeteksi", self.monitors.len())),
                            ),
                    )
                    // --- Section 1: URL Website Antrian ---
                    .child(
                        div()
                            .w_full()
                            .p_4()
                            .rounded_lg()
                            .bg(card_bg)
                            .border_1()
                            .border_color(border)
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child("1. URL Website Antrian (Local Network)"),
                            )
                            .child(Input::new(&self.url_input).cleanable(true))
                            .child(
                                div()
                                    .pt_1()
                                    .text_xs()
                                    .font_medium()
                                    .child("URL Cek Data Antrian / API SIMRS (Opsional)"),
                            )
                            .child(Input::new(&self.health_url_input).cleanable(true))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child("Autoplay suara panggilan antrian otomatis aktif. Isi URL API opsional bila tampilan antrian mengambil nomor lewat refresh data terpisah agar gangguan server langsung terdeteksi."),
                            ),
                    )
                    // --- Section 2: Layar Tujuan (Motherboard / VGA External) ---
                    .child(
                        div()
                            .w_full()
                            .p_4()
                            .rounded_lg()
                            .bg(card_bg)
                            .border_1()
                            .border_color(border)
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_semibold()
                                                    .child("2. Pemilihan Layar Tujuan (Motherboard & VGA External)"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child("Deteksi lintas iGPU Motherboard & VGA External via Windows DisplayConfig (EDID)."),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Button::new("btn-identify")
                                                    .small()
                                                    .label("Identifikasi Layar")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.trigger_identify(window, cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("btn-rescan-mon")
                                                    .small()
                                                    .label("Scan Ulang")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.refresh_monitors_and_status(window, cx);
                                                    })),
                                            ),
                                    ),
                            )
                            // Mode Selection Buttons
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Button::new("mode-auto-sec")
                                            .small()
                                            .when(is_auto_mode, |b| b.primary())
                                            .label("Otomatis Second Screen (Disarankan)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.config.monitor_mode =
                                                    MonitorSelectionMode::AutoSecondary;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("mode-specific")
                                            .small()
                                            .when(!is_auto_mode, |b| b.primary())
                                            .label("Pilih Monitor Spesifik")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.config.monitor_mode =
                                                    MonitorSelectionMode::Specific;
                                                if this.config.preferred_monitor_id.is_none() {
                                                    if let Some(m) = this
                                                        .monitors
                                                        .iter()
                                                        .find(|m| !m.is_primary)
                                                        .or_else(|| this.monitors.first())
                                                    {
                                                        this.config.preferred_monitor_id =
                                                            Some(m.device_id.clone());
                                                        this.config.preferred_monitor_label =
                                                            Some(m.display_label());
                                                    }
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            )
                            // Monitor List Cards
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .children(self.monitors.iter().map(|m| {
                                        let selected = !is_auto_mode
                                            && self.config.preferred_monitor_id.as_deref()
                                                == Some(m.device_id.as_str());
                                        let is_auto_target = is_auto_mode && !m.is_primary;
                                        let dev_id = m.device_id.clone();
                                        let dev_label = m.display_label();
                                        let role_text = if m.is_primary {
                                            "LAYAR UTAMA"
                                        } else {
                                            "SECOND SCREEN"
                                        };
                                        let role_bg = if m.is_primary {
                                            rgb(0xdbeafe)
                                        } else {
                                            rgb(0xd1fae5)
                                        };
                                        let role_fg = if m.is_primary {
                                            rgb(0x1e40af)
                                        } else {
                                            rgb(0x065f46)
                                        };
                                        let border_col = if selected || is_auto_target {
                                            rgb(0x0284c7).into()
                                        } else {
                                            border
                                        };

                                        div()
                                            .id(SharedString::from(format!(
                                                "mon-card-{}",
                                                m.index
                                            )))
                                            .w_full()
                                            .p_3()
                                            .rounded_md()
                                            .bg(bg)
                                            .border_1()
                                            .border_color(border_col)
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.config.monitor_mode =
                                                    MonitorSelectionMode::Specific;
                                                this.config.preferred_monitor_id =
                                                    Some(dev_id.clone());
                                                this.config.preferred_monitor_label =
                                                    Some(dev_label.clone());
                                                cx.notify();
                                            }))
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .gap_2()
                                                            .child(
                                                                div()
                                                                    .min_w_0()
                                                                    .text_sm()
                                                                    .font_semibold()
                                                                    .child(format!(
                                                                        "Layar {} — {}",
                                                                        m.index, m.friendly_name
                                                                    )),
                                                            )
                                                            .child(
                                                                div()
                                                                    .flex_shrink_0()
                                                                    .px_2()
                                                                    .py_0p5()
                                                                    .rounded_full()
                                                                    .bg(role_bg)
                                                                    .text_color(role_fg)
                                                                    .text_xs()
                                                                    .font_semibold()
                                                                    .child(role_text),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(muted)
                                                            .child(format!(
                                                                "{}x{} @ {} DPI • {} • {} ({})",
                                                                m.rect.width(),
                                                                m.rect.height(),
                                                                m.dpi,
                                                                m.connector,
                                                                m.adapter_name,
                                                                m.gpu_hint
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(if selected || is_auto_target {
                                                        rgb(0x0284c7).into()
                                                    } else {
                                                        muted
                                                    })
                                                    .child(if selected {
                                                        "Dipilih"
                                                    } else if is_auto_target {
                                                        "Target Auto"
                                                    } else {
                                                        "Klik untuk pilih"
                                                    }),
                                            )
                                    })),
                            )
                            // Preview di Layar Utama row
                            .child(
                                div()
                                    .w_full()
                                    .pt_3()
                                    .border_t_1()
                                    .border_color(border)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .child("Preview di Layar Utama (Khusus Testing)"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child("Menyimpan pengaturan saat ini lalu menampilkan preview di layar utama (khusus testing). Jika second screen dicabut, antrian tidak akan lompat otomatis."),
                                            ),
                                    )
                                    .child(
                                        div().flex_shrink_0().child(
                                            Button::new("btn-preview-primary")
                                                .small()
                                                .when(preview_on, |b| b.warning())
                                                .label(if preview_on {
                                                    "Matikan Preview"
                                                } else {
                                                    "Simpan & Preview"
                                                })
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.toggle_preview_primary(window, cx);
                                                })),
                                        ),
                                    ),
                            ),
                    )
                    // --- Section 3: Perilaku Windows & Auto-Start ---
                    .child(
                        div()
                            .w_full()
                            .p_4()
                            .rounded_lg()
                            .bg(card_bg)
                            .border_1()
                            .border_color(border)
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child("3. Auto-Start Windows & Perilaku Display"),
                            )
                            // Toggle Auto-Start
                            .child(setting_toggle_row(
                                "sw-autostart",
                                "Auto-Start saat Boot Windows (Bebas UAC)",
                                "Menjalankan Sigita Display otomatis di System Tray setelah login Windows (HKCU Run).",
                                self.config.auto_start,
                                muted,
                                cx.listener(|this, checked: &bool, _, cx| {
                                    this.config.auto_start = *checked;
                                    cx.notify();
                                }),
                            ))
                            // Startup Delay stepper
                            .child(setting_stepper_row(
                                "step-delay",
                                "Jeda Startup saat Boot (detik)",
                                "Menunggu driver VGA external & koneksi LAN siap sebelum membuka layar antrian.",
                                self.config.startup_delay_secs,
                                "detik",
                                muted,
                                border,
                                cx.listener(|this, _, _, cx| {
                                    this.config.startup_delay_secs =
                                        this.config.startup_delay_secs.saturating_sub(1);
                                    cx.notify();
                                }),
                                cx.listener(|this, _, _, cx| {
                                    this.config.startup_delay_secs =
                                        (this.config.startup_delay_secs + 1).min(60);
                                    cx.notify();
                                }),
                            ))
                            // Toggle Prevent Sleep
                            .child(setting_toggle_row(
                                "sw-sleep",
                                "Cegah Layar Tidur & Screensaver",
                                "Menjaga TV/monitor ruang tunggu tetap menyala selama antrian ditampilkan.",
                                self.config.prevent_sleep,
                                muted,
                                cx.listener(|this, checked: &bool, _, cx| {
                                    this.config.prevent_sleep = *checked;
                                    cx.notify();
                                }),
                            ))
                            // Toggle Always on Top
                            .child(setting_toggle_row(
                                "sw-ontop",
                                "Always on Top (Selalu di Atas)",
                                match self.status.emergency_hotkey.as_deref() {
                                    Some(hk) => format!(
                                        "Kunci jendela antrian agar tidak tertutup aplikasi lain di second screen. (Tekan {hk} atau Alt+F4 kapan saja jika salah layar)."
                                    ),
                                    None => "Kunci jendela antrian agar tidak tertutup aplikasi lain di second screen. (Dinonaktifkan otomatis saat Preview Layar Utama karena pintasan global tidak tersedia).".to_string(),
                                },
                                self.config.always_on_top,
                                muted,
                                cx.listener(|this, checked: &bool, _, cx| {
                                    this.config.always_on_top = *checked;
                                    cx.notify();
                                }),
                            ))
                            // Banner Pintasan Darurat (menampilkan status pendaftaran hotkey sebenarnya + fallback)
                            .child({
                                let active_hk = self.status.emergency_hotkey.clone();
                                let (box_bg, box_border, title_fg, body_fg, pill_bg, pill_fg, badge_text, body_text) =
                                    if let Some(hk) = active_hk {
                                        (
                                            rgb(0xf0f9ff),
                                            rgb(0x7dd3fc),
                                            rgb(0x0369a1),
                                            rgb(0x334155),
                                            rgb(0x0284c7),
                                            rgb(0xffffff),
                                            hk.clone(),
                                            format!(
                                                "Jika tampilan antrian salah layar atau menutupi layar utama saat Always on Top aktif, tekan {hk} (atau Alt+F4 di layar display) untuk langsung menyembunyikan display & membuka Pengaturan."
                                            ),
                                        )
                                    } else {
                                        (
                                            rgb(0xfffbeb),
                                            rgb(0xf59e0b),
                                            rgb(0x92400e),
                                            rgb(0x78350f),
                                            rgb(0xd97706),
                                            rgb(0xffffff),
                                            "Tidak Terdaftar".to_string(),
                                            "Peringatan: Pintasan darurat global tidak dapat didaftarkan di sesi Windows ini (mungkin bentrok/dibatasi). Always on Top dinonaktifkan otomatis selama Preview Layar Utama; gunakan Alt+F4, Alt+Tab, atau System Tray untuk menutup display.".to_string(),
                                        )
                                    };
                                div()
                                    .w_full()
                                    .p_3()
                                    .rounded_md()
                                    .bg(box_bg)
                                    .border_1()
                                    .border_color(box_border)
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(title_fg)
                                                    .child("Pintasan Darurat — Sembunyikan Layar & Buka Pengaturan"),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded_sm()
                                                    .bg(pill_bg)
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(pill_fg)
                                                    .child(badge_text),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(body_fg)
                                            .child(body_text),
                                    )
                            })
                            // Toggle Display Enabled
                            .child(setting_toggle_row(
                                "sw-enabled",
                                "Aktifkan Layar Antrian",
                                "Tampilkan website antrian secara otomatis saat second screen terdeteksi.",
                                self.config.display_enabled,
                                muted,
                                cx.listener(|this, checked: &bool, _, cx| {
                                    this.config.display_enabled = *checked;
                                    cx.notify();
                                }),
                            ))
                            // Retry interval stepper
                            .child(setting_stepper_row(
                                "step-retry",
                                "Interval Auto-Reconnect (detik)",
                                "Waktu tunggu sebelum mencoba menyambung ulang jika server antrian offline.",
                                self.config.retry_interval_secs,
                                "detik",
                                muted,
                                border,
                                cx.listener(|this, _, _, cx| {
                                    this.config.retry_interval_secs =
                                        (this.config.retry_interval_secs.saturating_sub(1)).max(2);
                                    cx.notify();
                                }),
                                cx.listener(|this, _, _, cx| {
                                    this.config.retry_interval_secs =
                                        (this.config.retry_interval_secs + 1).min(60);
                                    cx.notify();
                                }),
                            )),
                    )
                    // --- Section 4: Log & Diagnostik (Debugging) ---
                    .child(
                        div()
                            .w_full()
                            .p_4()
                            .rounded_lg()
                            .bg(card_bg)
                            .border_1()
                            .border_color(border)
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_semibold()
                                                    .child("4. Log & Diagnostik (Debugging)"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(format!(
                                                        "File: {}",
                                                        app_info::host_log_path().display()
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Button::new("btn-refresh-log")
                                                    .small()
                                                    .label("Refresh Log")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.refresh_logs(window, cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("btn-open-log-dir")
                                                    .small()
                                                    .label("Buka Folder")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.open_logs_folder(window, cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("btn-clear-log")
                                                    .small()
                                                    .label("Bersihkan")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.clear_logs(window, cx);
                                                    })),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(190.0))
                                    .rounded_md()
                                    .bg(rgb(0x020617))
                                    .border_1()
                                    .border_color(border)
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .size_full()
                                            .p_2p5()
                                            .overflow_y_scrollbar()
                                            .font_family("Consolas")
                                            .text_xs()
                                            .text_color(rgb(0x94a3b8))
                                            .child(self.log_preview.clone()),
                                    ),
                            ),
                    )
                    // --- Inline Uninstall Confirmation Bar ---
                    .when(self.confirm_uninstall, |el| {
                        el.child(
                            div()
                                .w_full()
                                .p_3()
                                .rounded_lg()
                                .bg(rgb(0xfef2f2))
                                .border_1()
                                .border_color(rgb(0xfca5a5))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(rgb(0x991b1b))
                                                .child("Konfirmasi Uninstall Sigita Display (Bebas UAC)"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(0xb91c1c))
                                                .child("Auto-start, konfigurasi, cache WebView2, dan file .exe akan dihapus permanen."),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Button::new("btn-cancel-uninst")
                                                .small()
                                                .label("Batal")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.confirm_uninstall = false;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("btn-do-uninst")
                                                .small()
                                                .danger()
                                                .label("Ya, Hapus Permanen")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.launch_confirmed_uninstall(window, cx);
                                                })),
                                        ),
                                ),
                        )
                    }),
            )
            // === BOTTOM ACTION BAR ===
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px_5()
                    .py_3()
                    .border_t_1()
                    .border_color(border)
                    .bg(bg)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div().flex_shrink_0().child(
                            Button::new("btn-uninstall")
                                .small()
                                .danger()
                                .label("Uninstall Aplikasi")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_uninstall = !this.confirm_uninstall;
                                    cx.notify();
                                })),
                        ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("btn-close-tray")
                                    .label("Tutup ke Tray")
                                    .on_click(|_, _, cx| {
                                        cx.quit();
                                    }),
                            )
                            .child(
                                Button::new("btn-save-apply")
                                    .primary()
                                    .label("Simpan & Terapkan")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_and_apply(window, cx);
                                    })),
                            ),
                    ),
            )
            // === FLOATING TOAST NOTIFIKASI IN-APP (DEFERRED LAYER — ZERO OVERLAP) ===
            .when_some(self.toast.clone(), |el, toast| {
                let (accent, badge_bg, badge_fg, icon_text) = match toast.tone {
                    ModalTone::Success => (rgb(0x10b981), rgb(0xd1fae5), rgb(0x065f46), "✓"),
                    ModalTone::Warning => (rgb(0xf59e0b), rgb(0xfef3c7), rgb(0x92400e), "!"),
                    ModalTone::Error => (rgb(0xef4444), rgb(0xfee2e2), rgb(0x991b1b), "×"),
                    ModalTone::Info => (rgb(0x0284c7), rgb(0xe0f2fe), rgb(0x075985), "i"),
                };
                el.child(
                    deferred(
                        div()
                            .id("toast-overlay-slot")
                            .absolute()
                            .bottom(px(66.0))
                            .right(px(20.0))
                            .w(px(390.0))
                            .occlude()
                            .child(
                                div()
                                    .id("toast-card")
                                    .w_full()
                                    .rounded_lg()
                                    .bg(bg)
                                    .border_1()
                                    .border_color(accent)
                                    .shadow_lg()
                                    .overflow_hidden()
                                    .flex()
                                    .child(div().w(px(4.0)).flex_shrink_0().bg(accent))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .p_3()
                                            .flex()
                                            .items_start()
                                            .gap_2p5()
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .w(px(22.0))
                                                    .h(px(22.0))
                                                    .rounded_full()
                                                    .bg(badge_bg)
                                                    .text_color(badge_fg)
                                                    .text_xs()
                                                    .font_bold()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(icon_text),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_semibold()
                                                            .text_color(fg)
                                                            .child(toast.title),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(muted)
                                                            .child(toast.message),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("btn-toast-close")
                                                    .flex_shrink_0()
                                                    .w(px(22.0))
                                                    .h(px(22.0))
                                                    .rounded_md()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(card_bg))
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(muted)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child("×")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.toast = None;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            ),
                    )
                    .with_priority(10),
                )
            })
            // === MODAL DIALOG KONFIRMASI / PERINGATAN KRITIS (DEFERRED TOP LAYER) ===
            .when_some(self.modal.clone(), |el, modal| {
                let (accent_border, badge_bg, badge_fg, badge_text) = match modal.tone {
                    ModalTone::Success => (rgb(0x10b981), rgb(0xd1fae5), rgb(0x065f46), "SUKSES"),
                    ModalTone::Warning => (rgb(0xf59e0b), rgb(0xfef3c7), rgb(0x92400e), "PERINGATAN"),
                    ModalTone::Error => (rgb(0xef4444), rgb(0xfee2e2), rgb(0x991b1b), "GAGAL"),
                    ModalTone::Info => (rgb(0x0284c7), rgb(0xe0f2fe), rgb(0x075985), "INFO"),
                };
                let confirm_preview = modal.confirm_preview;
                el.child(
                    deferred(
                        div()
                            .id("modal-backdrop")
                            .track_focus(&self.modal_focus)
                            .absolute()
                            .inset_0()
                            .bg(rgba(0x0f172a88))
                            .flex()
                            .items_center()
                            .justify_center()
                            .p_6()
                            .occlude()
                            .on_key_down(cx.listener(
                                move |this, ev: &KeyDownEvent, window, cx| {
                                    let key = ev.keystroke.key.as_str();
                                    if key == "escape" {
                                        this.modal = None;
                                        cx.notify();
                                    } else if key == "enter" {
                                        if confirm_preview {
                                            this.confirm_launch_preview(window, cx);
                                        } else {
                                            this.modal = None;
                                            cx.notify();
                                        }
                                    }
                                    cx.stop_propagation();
                                },
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.modal = None;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .id("modal-dialog-card")
                                    .w(px(460.0))
                                    .max_w_full()
                                    .rounded_xl()
                                    .bg(bg)
                                    .border_1()
                                    .border_color(border)
                                    .shadow_lg()
                                    .overflow_hidden()
                                    .flex()
                                    .flex_col()
                                    .on_click(|_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(div().w_full().h(px(4.0)).bg(accent_border))
                                    .child(
                                        div()
                                            .w_full()
                                            .p_5()
                                            .flex()
                                            .flex_col()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .w_full()
                                                    .flex()
                                                    .items_center()
                                                    .gap_2p5()
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px_2p5()
                                                            .py_0p5()
                                                            .rounded_full()
                                                            .bg(badge_bg)
                                                            .text_color(badge_fg)
                                                            .text_xs()
                                                            .font_semibold()
                                                            .child(badge_text),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_base()
                                                            .font_semibold()
                                                            .text_color(fg)
                                                            .child(modal.title),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .text_sm()
                                                    .text_color(muted)
                                                    .child(modal.message),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .pt_3()
                                                    .border_t_1()
                                                    .border_color(border)
                                                    .flex()
                                                    .items_center()
                                                    .justify_end()
                                                    .gap_2()
                                                    .when(confirm_preview, |row| {
                                                        row.child(
                                                            Button::new("btn-modal-cancel")
                                                                .label("Batal")
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        this.modal = None;
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                        )
                                                        .child(
                                                            Button::new("btn-modal-confirm-preview")
                                                                .primary()
                                                                .label("Tampilkan Preview")
                                                                .on_click(cx.listener(
                                                                    |this, _, window, cx| {
                                                                        this.confirm_launch_preview(
                                                                            window, cx,
                                                                        );
                                                                    },
                                                                )),
                                                        )
                                                    })
                                                    .when(!confirm_preview, |row| {
                                                        row.child(
                                                            Button::new("btn-modal-ok")
                                                                .primary()
                                                                .label("OK, Mengerti")
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        this.modal = None;
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                        )
                                                    }),
                                            ),
                                    ),
                            ),
                    )
                    .with_priority(20),
                )
            })
    }
}

fn setting_toggle_row(
    id: &'static str,
    title: &'static str,
    desc: impl Into<SharedString>,
    checked: bool,
    muted: Hsla,
    on_click: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(div().text_xs().font_semibold().child(title))
                .child(div().text_xs().text_color(muted).child(desc.into())),
        )
        .child(
            div()
                .flex_shrink_0()
                .child(Switch::new(id).checked(checked).on_click(on_click)),
        )
}

#[allow(clippy::too_many_arguments)]
fn setting_stepper_row(
    id_prefix: &'static str,
    title: &'static str,
    desc: &'static str,
    value: u32,
    unit: &'static str,
    muted: Hsla,
    border: Hsla,
    on_dec: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_inc: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(div().text_xs().font_semibold().child(title))
                .child(div().text_xs().text_color(muted).child(desc)),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    Button::new(SharedString::from(format!("{id_prefix}-dec")))
                        .small()
                        .label("-")
                        .on_click(on_dec),
                )
                .child(
                    div()
                        .min_w(px(74.0))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(border)
                        .text_xs()
                        .font_semibold()
                        .text_center()
                        .child(format!("{value} {unit}")),
                )
                .child(
                    Button::new(SharedString::from(format!("{id_prefix}-inc")))
                        .small()
                        .label("+")
                        .on_click(on_inc),
                ),
        )
}

fn should_cancel_preview_modal(
    prev_enabled: bool,
    latest_enabled: bool,
    pending_gen: Option<u64>,
    latest_gen: u64,
) -> bool {
    let gen_changed = pending_gen.map(|g| g != latest_gen).unwrap_or(false);
    let turned_off = prev_enabled && !latest_enabled;
    gen_changed || turned_off
}

#[cfg(test)]
mod tests {
    use super::should_cancel_preview_modal;

    #[::core::prelude::v1::test]
    fn preview_modal_survives_poller_when_display_already_disabled_and_cancels_on_emergency_hide() {
        // Setelah emergency hide, display_enabled sudah false; saat user buka dialog Preview baru,
        // poller 800ms TIDAK boleh langsung menutup modal bila emergency_hide_gen tidak berubah!
        assert!(!should_cancel_preview_modal(false, false, Some(2), 2));
        // Jika emergency hide ditekan lagi saat modal terbuka -> gen naik -> WAJIB batalkan modal!
        assert!(should_cancel_preview_modal(false, false, Some(2), 3));
        // Jika display baru saja dimatikan (true -> false) saat modal terbuka -> batalkan modal!
        assert!(should_cancel_preview_modal(true, false, Some(2), 2));
        // Jika display tetap aktif dan gen sama -> pertahankan modal!
        assert!(!should_cancel_preview_modal(true, true, Some(2), 2));
    }
}
