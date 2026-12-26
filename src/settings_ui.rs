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

            let bounds = Bounds::centered(None, size(px(780.0), px(740.0)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(SETTINGS_WINDOW_TITLE.into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(660.0), px(580.0))),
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

struct SettingsView {
    config: AppConfig,
    monitors: Vec<MonitorInfo>,
    status: RuntimeStatus,
    url_input: Entity<InputState>,
    health_url_input: Entity<InputState>,
    log_preview: String,
    feedback: Option<(bool, String)>, // (is_error, message)
    modal: Option<ModalNotice>,
    modal_focus: FocusHandle,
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
            feedback: None,
            modal: initial_modal,
            modal_focus,
            confirm_uninstall: false,
        }
    }

    fn show_modal(
        &mut self,
        tone: ModalTone,
        title: impl Into<String>,
        message: impl Into<String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let msg = message.into();
        let is_err = matches!(tone, ModalTone::Error | ModalTone::Warning);
        self.feedback = Some((is_err, msg.clone()));
        self.modal = Some(ModalNotice {
            tone,
            title: title.into(),
            message: msg,
            confirm_preview: false,
            pending_preview_emergency_gen: None,
        });
        if let Some(w) = window {
            w.focus(&self.modal_focus, cx);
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

    fn refresh_monitors_and_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.monitors = enumerate_monitors();
        self.status = fetch_live_status();
        self.config.display_enabled = self.status.display_enabled;
        self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
        let count = self.monitors.len();
        self.show_modal(
            ModalTone::Info,
            "Scan Monitor Selesai",
            format!("{count} layar aktif terdeteksi & status live telah diperbarui."),
            Some(window),
            cx,
        );
    }

    fn refresh_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
        self.show_modal(
            ModalTone::Info,
            "Log Diperbarui",
            "Menampilkan catatan log terbaru dari Host Sigita Display.",
            Some(window),
            cx,
        );
    }

    fn open_logs_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = app_info::ensure_app_dirs();
        let dir = app_info::logs_dir();
        match Command::new("explorer.exe").arg(&dir).spawn() {
            Ok(_) => self.show_modal(
                ModalTone::Info,
                "Folder Log Dibuka",
                format!("File Explorer dibuka di:\n{}", dir.display()),
                Some(window),
                cx,
            ),
            Err(e) => self.show_modal(
                ModalTone::Error,
                "Gagal Membuka Folder Log",
                format!("Tidak dapat membuka Explorer ({e}). Path: {}", dir.display()),
                Some(window),
                cx,
            ),
        }
    }

    fn clear_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match app_info::clear_host_logs() {
            Ok(()) => {
                self.log_preview = "Log dibersihkan.".to_string();
                self.show_modal(
                    ModalTone::Success,
                    "Log Dibersihkan",
                    "Catatan log debug berhasil dikosongkan.",
                    Some(window),
                    cx,
                );
            }
            Err(e) => {
                self.show_modal(
                    ModalTone::Error,
                    "Gagal Membersihkan Log",
                    format!("Tidak dapat mengosongkan file log: {e}"),
                    Some(window),
                    cx,
                );
            }
        }
    }

    fn save_and_apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_url = self.url_input.read(cx).value().to_string();
        let normalized_url = match normalize_and_validate_url(&raw_url) {
            Ok(u) => u,
            Err(e) => {
                self.show_modal(
                    ModalTone::Error,
                    "URL Website Tidak Valid",
                    e.to_string(),
                    Some(window),
                    cx,
                );
                return;
            }
        };

        let raw_health = self.health_url_input.read(cx).value().to_string();
        let normalized_health = match normalize_optional_url(&raw_health) {
            Ok(u) => u,
            Err(e) => {
                self.show_modal(
                    ModalTone::Error,
                    "URL Cek Data/API Tidak Valid",
                    e.to_string(),
                    Some(window),
                    cx,
                );
                return;
            }
        };

        self.config.queue_url = normalized_url;
        self.config.health_check_url = normalized_health;

        if let Err(e) = self.config.save() {
            self.show_modal(
                ModalTone::Error,
                "Gagal Menyimpan Konfigurasi",
                format!("Tidak dapat menulis config.json: {e}"),
                Some(window),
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
                    self.show_modal(
                        ModalTone::Warning,
                        "Konfigurasi Diterapkan (Peringatan Auto-Start)",
                        format!(
                            "Konfigurasi berhasil disimpan & diterapkan ke layar antrian, tetapi sinkronisasi HKCU Auto-Start gagal ({err}).\nStatus saat ini: {}",
                            self.status.status_text
                        ),
                        Some(window),
                        cx,
                    );
                } else {
                    self.show_modal(
                        ModalTone::Success,
                        "Pengaturan Tersimpan & Diterapkan",
                        format!(
                            "Konfigurasi berhasil disimpan dan diterapkan ke layar antrian.\nStatus saat ini: {}",
                            self.status.status_text
                        ),
                        Some(window),
                        cx,
                    );
                }
            }
            Err(ipc_err) => {
                self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
                let extra = autostart_err
                    .map(|e| format!("\nPeringatan Auto-Start: {e}"))
                    .unwrap_or_default();
                self.show_modal(
                    ModalTone::Warning,
                    "Pengaturan Tersimpan (Host Belum Merespons)",
                    format!(
                        "Pengaturan tersimpan di disk, tetapi gagal dikirim ke Host ({ipc_err}). Jalankan Sigita Display di System Tray agar perubahan aktif.{extra}"
                    ),
                    Some(window),
                    cx,
                );
            }
        }
    }

    fn trigger_identify(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if instance::send_command(&IpcCommand::IdentifyMonitors).is_err() {
            crate::overlay::show_identify_overlays();
        }
        self.show_modal(
            ModalTone::Info,
            "Identifikasi Layar Aktif",
            "Nomor layar, resolusi, dan info adapter GPU ditampilkan di setiap monitor selama 4 detik.",
            Some(window),
            cx,
        );
    }

    fn trigger_reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match instance::send_command(&IpcCommand::ReloadDisplay) {
            Ok(_) => {
                self.status = fetch_live_status();
                self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
                self.show_modal(
                    ModalTone::Success,
                    "Halaman Antrian Dimuat Ulang",
                    "Perintah reload berhasil dikirim ke layar antrian.",
                    Some(window),
                    cx,
                );
            }
            Err(e) => {
                self.show_modal(
                    ModalTone::Error,
                    "Host Tidak Aktif",
                    format!("Tidak dapat memuat ulang halaman karena Host belum berjalan: {e}"),
                    Some(window),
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
                    self.show_modal(
                        ModalTone::Error,
                        "URL Belum Valid untuk Preview",
                        format!("Isi URL website antrian yang valid terlebih dahulu sebelum Preview ({e})."),
                        Some(window),
                        cx,
                    );
                    return;
                }
            };

            let raw_health = self.health_url_input.read(cx).value().to_string();
            let normalized_health = match normalize_optional_url(&raw_health) {
                Ok(u) => u,
                Err(e) => {
                    self.show_modal(
                        ModalTone::Error,
                        "URL Cek Data/API Tidak Valid",
                        e.to_string(),
                        Some(window),
                        cx,
                    );
                    return;
                }
            };

            self.config.queue_url = normalized_url;
            self.config.health_check_url = normalized_health;
            if let Err(e) = self.config.save() {
                self.show_modal(
                    ModalTone::Error,
                    "Gagal Menyimpan Pengaturan",
                    format!("Tidak dapat menyimpan pengaturan sebelum Preview: {e}"),
                    Some(window),
                    cx,
                );
                return;
            }
            let autostart_err = autostart::set_autostart(self.config.auto_start)
                .err()
                .map(|e| format!("{e:#}"));

            // Wajib pastikan Host menerima ApplyConfig sebelum membuka Preview agar tidak tampil URL lama!
            if let Err(ipc_err) = instance::send_command(&IpcCommand::ApplyConfig) {
                self.show_modal(
                    ModalTone::Error,
                    "Gagal Menerapkan Konfigurasi ke Host",
                    format!(
                        "Konfigurasi tersimpan di disk, tetapi gagal diterapkan ke Host ({ipc_err}). Preview dibatalkan agar tidak menampilkan URL/pengaturan lama."
                    ),
                    Some(window),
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
            self.feedback = Some((tone == ModalTone::Warning, msg.clone()));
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
                self.show_modal(
                    ModalTone::Info,
                    "Preview Layar Utama Dimatikan",
                    "Mode Preview di Layar Utama telah dimatikan.",
                    Some(window),
                    cx,
                );
            }
            Err(e) => {
                self.show_modal(
                    ModalTone::Error,
                    "Gagal Mengubah Mode Preview",
                    format!("Tidak dapat mengirim perintah Preview ke Host: {e}"),
                    Some(window),
                    cx,
                );
            }
        }
    }

    fn confirm_launch_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                self.feedback = Some((
                    false,
                    "Mode Preview di Layar Utama AKTIF.".to_string(),
                ));
                cx.notify();
            }
            Err(e) => {
                self.show_modal(
                    ModalTone::Error,
                    "Gagal Mengaktifkan Preview",
                    format!("Tidak dapat mengirim perintah Preview ke Host: {e}"),
                    Some(window),
                    cx,
                );
            }
        }
    }

    fn trigger_check_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target_exe = std::env::var("SIGITA_LAUNCHER_EXE")
            .ok()
            .map(std::path::PathBuf::from)
            .filter(|p| p.exists());

        match target_exe {
            Some(exe) => match Command::new(exe).arg("--check-update").spawn() {
                Ok(_) => {
                    self.show_modal(
                        ModalTone::Info,
                        "Cek Update Manual Dimulai",
                        "Aplikasi sedang mengecek rilis terbaru di GitHub secara manual. Dialog hasil akan muncul terpisah tanpa mengganggu layar antrian.",
                        Some(window),
                        cx,
                    );
                }
                Err(e) => {
                    self.show_modal(
                        ModalTone::Error,
                        "Gagal Membuka Updater",
                        format!("Tidak dapat menjalankan proses updater manual: {e}"),
                        Some(window),
                        cx,
                    );
                }
            },
            None => {
                self.show_modal(
                    ModalTone::Warning,
                    "Updater Memerlukan Launcher Universal",
                    "Fitur Cek Update Manual tersedia saat aplikasi dijalankan dari file tunggal sigita-display.exe Universal.",
                    Some(window),
                    cx,
                );
            }
        }
    }

    fn launch_confirmed_uninstall(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                    self.show_modal(
                        ModalTone::Error,
                        "Gagal Memulai Uninstall",
                        format!("Tidak dapat menjalankan proses uninstall: {e}"),
                        Some(window),
                        cx,
                    );
                    return;
                }
                cx.quit();
            }
            None => {
                self.show_modal(
                    ModalTone::Error,
                    "Executable Tidak Ditemukan",
                    "Gagal menemukan lokasi file sigita-display.exe untuk uninstall.",
                    Some(window),
                    cx,
                );
            }
        }
    }

    fn status_badge_colors(&self) -> (Hsla, Hsla, &'static str) {
        match self.status.state {
            DisplayStateKind::Active | DisplayStateKind::PreviewPrimary => {
                (rgb(0x064e3b).into(), rgb(0x34d399).into(), "AKTIF")
            }
            DisplayStateKind::WaitingForSecondScreen
            | DisplayStateKind::Connecting
            | DisplayStateKind::Reconnecting => {
                (rgb(0x451a03).into(), rgb(0xfbbf24).into(), "MENUNGGU")
            }
            DisplayStateKind::WebViewError => {
                (rgb(0x450a0a).into(), rgb(0xf87171).into(), "ERROR")
            }
            DisplayStateKind::Hidden | DisplayStateKind::NoUrl => {
                (rgb(0x1e293b).into(), rgb(0x94a3b8).into(), "NONAKTIF")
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
                    .px_5()
                    .py_4()
                    .border_b_1()
                    .border_color(border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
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
                                            .text_lg()
                                            .font_semibold()
                                            .child(app_info::APP_NAME),
                                    )
                                    .child(
                                        div()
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
                    .overflow_y_scroll()
                    .px_5()
                    .py_4()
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
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        div()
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
                                                            .text_color(rgb(0xf87171))
                                                            .child(err),
                                                    )
                                                },
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(format!("{} layar terdeteksi", self.monitors.len())),
                            ),
                    )
                    // --- Feedback Banner ---
                    .when_some(self.feedback.clone(), |el, (is_err, msg)| {
                        let (fb_bg, fb_fg) = if is_err {
                            (rgb(0x450a0a), rgb(0xfca5a5))
                        } else {
                            (rgb(0x064e3b), rgb(0x6ee7b7))
                        };
                        el.child(
                            div()
                                .w_full()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .bg(fb_bg)
                                .text_color(fb_fg)
                                .text_xs()
                                .font_medium()
                                .child(msg),
                        )
                    })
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
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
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
                                            rgb(0x1e3a5f)
                                        } else {
                                            rgb(0x064e3b)
                                        };
                                        let role_fg = if m.is_primary {
                                            rgb(0x38bdf8)
                                        } else {
                                            rgb(0x34d399)
                                        };
                                        let border_col = if selected || is_auto_target {
                                            rgb(0x0ea5e9).into()
                                        } else {
                                            border
                                        };

                                        div()
                                            .id(SharedString::from(format!(
                                                "mon-card-{}",
                                                m.index
                                            )))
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
                                                                    .text_sm()
                                                                    .font_semibold()
                                                                    .child(format!(
                                                                        "Layar {} — {}",
                                                                        m.index, m.friendly_name
                                                                    )),
                                                            )
                                                            .child(
                                                                div()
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
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(if selected || is_auto_target {
                                                        rgb(0x38bdf8).into()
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
                                    .pt_2()
                                    .border_t_1()
                                    .border_color(border)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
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
                                        Button::new("btn-preview-primary")
                                            .small()
                                            .when(preview_on, |b| b.warning())
                                            .label(if preview_on {
                                                "Matikan Preview"
                                            } else {
                                                "Simpan & Preview Layar Utama"
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.toggle_preview_primary(window, cx);
                                            })),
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
                                let (box_bg, box_border, title_fg, badge_text, body_text) =
                                    if let Some(hk) = active_hk {
                                        (
                                            rgb(0x1e293b),
                                            rgb(0x0284c7),
                                            rgb(0x38bdf8),
                                            hk.clone(),
                                            format!(
                                                "Jika tampilan antrian salah layar atau menutupi layar utama saat Always on Top aktif, tekan {hk} (atau Alt+F4 di layar display) untuk langsung menyembunyikan display & membuka Pengaturan."
                                            ),
                                        )
                                    } else {
                                        (
                                            rgb(0x451a03),
                                            rgb(0xf59e0b),
                                            rgb(0xfbbf24),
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
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(title_fg)
                                                    .child("Pintasan Darurat — Sembunyikan Layar & Buka Pengaturan"),
                                            )
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded_sm()
                                                    .bg(rgb(0x0f172a))
                                                    .border_1()
                                                    .border_color(box_border)
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(rgb(0xf8fafc))
                                                    .child(badge_text),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0xe2e8f0))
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
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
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
                                .bg(rgb(0x450a0a))
                                .border_1()
                                .border_color(rgb(0xef4444))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(rgb(0xfecaca))
                                                .child("Konfirmasi Uninstall Sigita Display (Bebas UAC)"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(0xfca5a5))
                                                .child("Auto-start, konfigurasi, cache WebView2, dan file .exe akan dihapus permanen."),
                                        ),
                                )
                                .child(
                                    div()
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
                    .px_5()
                    .py_3()
                    .border_t_1()
                    .border_color(border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        Button::new("btn-uninstall")
                            .small()
                            .danger()
                            .label("Uninstall Aplikasi")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_uninstall = !this.confirm_uninstall;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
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
            // === MODAL POPUP NOTIFIKASI AKSI ===
            .when_some(self.modal.clone(), |el, modal| {
                let (accent_border, badge_bg, badge_fg, badge_text) = match modal.tone {
                    ModalTone::Success => (rgb(0x10b981), rgb(0x064e3b), rgb(0x34d399), "SUKSES"),
                    ModalTone::Warning => (rgb(0xf59e0b), rgb(0x451a03), rgb(0xfbbf24), "PERINGATAN"),
                    ModalTone::Error => (rgb(0xef4444), rgb(0x450a0a), rgb(0xf87171), "GAGAL"),
                    ModalTone::Info => (rgb(0x38bdf8), rgb(0x0c4a6e), rgb(0x7dd3fc), "INFO"),
                };
                let confirm_preview = modal.confirm_preview;
                el.child(
                    div()
                        .id("modal-backdrop")
                        .track_focus(&self.modal_focus)
                        .absolute()
                        .inset_0()
                        .bg(rgba(0x020617cc))
                        .flex()
                        .items_center()
                        .justify_center()
                        .p_6()
                        .occlude()
                        .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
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
                        }))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.modal = None;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .id("modal-dialog-card")
                                .w_full()
                                .max_w(px(460.0))
                                .p_5()
                                .rounded_xl()
                                .bg(rgb(0x0f172a))
                                .border_1()
                                .border_color(accent_border)
                                .shadow_lg()
                                .flex()
                                .flex_col()
                                .gap_3()
                                .on_click(|_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .px_2()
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
                                                .text_base()
                                                .font_semibold()
                                                .text_color(rgb(0xf8fafc))
                                                .child(modal.title),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(rgb(0xcbd5e1))
                                        .child(modal.message),
                                )
                                .child(
                                    div()
                                        .pt_2()
                                        .flex()
                                        .justify_end()
                                        .gap_2()
                                        .when(confirm_preview, |row| {
                                            row.child(
                                                Button::new("btn-modal-cancel")
                                                    .label("Batal")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.modal = None;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("btn-modal-confirm-preview")
                                                    .primary()
                                                    .label("Tampilkan Preview")
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.confirm_launch_preview(window, cx);
                                                        },
                                                    )),
                                            )
                                        })
                                        .when(!confirm_preview, |row| {
                                            row.child(
                                                Button::new("btn-modal-ok")
                                                    .primary()
                                                    .label("OK, Mengerti")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.modal = None;
                                                        cx.notify();
                                                    })),
                                            )
                                        }),
                                ),
                        ),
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
                .flex()
                .flex_col()
                .gap_0p5()
                .child(div().text_xs().font_semibold().child(title))
                .child(div().text_xs().text_color(muted).child(desc.into())),
        )
        .child(Switch::new(id).checked(checked).on_click(on_click))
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
                .flex()
                .flex_col()
                .gap_0p5()
                .child(div().text_xs().font_semibold().child(title))
                .child(div().text_xs().text_color(muted).child(desc)),
        )
        .child(
            div()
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
