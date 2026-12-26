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
    normalize_and_validate_url, AppConfig, DisplayStateKind, MonitorSelectionMode, RuntimeStatus,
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

struct SettingsView {
    config: AppConfig,
    monitors: Vec<MonitorInfo>,
    status: RuntimeStatus,
    url_input: Entity<InputState>,
    log_preview: String,
    feedback: Option<(bool, String)>, // (is_error, message)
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

        let monitors = enumerate_monitors();
        let status = fetch_live_status();
        let log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);

        // Sinkronkan ulang status, log, dan display_enabled (mis. setelah Ctrl+Alt+Shift+S atau aksi Tray)
        // setiap kali jendela Pengaturan kembali aktif/fokus tanpa menimpa editan form lain.
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.sync_on_window_focus(cx);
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
                            view.sync_on_window_focus(cx);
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
            log_preview,
            feedback: None,
            confirm_uninstall: false,
        }
    }

    fn sync_on_window_focus(&mut self, cx: &mut Context<Self>) {
        let prev_enabled = self.status.display_enabled;
        let latest_status = fetch_live_status();
        if latest_status.display_enabled != prev_enabled {
            self.config.display_enabled = latest_status.display_enabled;
        }
        self.status = latest_status;
        self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
        cx.notify();
    }

    fn refresh_monitors_and_status(&mut self, cx: &mut Context<Self>) {
        self.monitors = enumerate_monitors();
        self.status = fetch_live_status();
        self.config.display_enabled = self.status.display_enabled;
        self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
        self.feedback = Some((
            false,
            format!("{} layar terdeteksi & status diperbarui.", self.monitors.len()),
        ));
        cx.notify();
    }

    fn refresh_logs(&mut self, cx: &mut Context<Self>) {
        self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
        cx.notify();
    }

    fn open_logs_folder(&mut self, cx: &mut Context<Self>) {
        let _ = app_info::ensure_app_dirs();
        let dir = app_info::logs_dir();
        let _ = Command::new("explorer.exe").arg(&dir).spawn();
        self.feedback = Some((
            false,
            format!("Membuka folder log: {}", dir.display()),
        ));
        cx.notify();
    }

    fn clear_logs(&mut self, cx: &mut Context<Self>) {
        match app_info::clear_host_logs() {
            Ok(()) => {
                self.log_preview = "Log dibersihkan.".to_string();
                self.feedback = Some((false, "Log debug berhasil dibersihkan.".to_string()));
            }
            Err(e) => {
                self.feedback = Some((true, format!("Gagal membersihkan log: {e}")));
            }
        }
        cx.notify();
    }

    fn save_and_apply(&mut self, cx: &mut Context<Self>) {
        let raw_url = self.url_input.read(cx).value().to_string();
        let normalized_url = match normalize_and_validate_url(&raw_url) {
            Ok(u) => u,
            Err(e) => {
                self.feedback = Some((true, e.to_string()));
                cx.notify();
                return;
            }
        };

        self.config.queue_url = normalized_url;

        if let Err(e) = self.config.save() {
            self.feedback = Some((true, format!("Gagal menyimpan konfigurasi: {e}")));
            cx.notify();
            return;
        }

        if let Err(e) = autostart::set_autostart(self.config.auto_start) {
            self.feedback = Some((
                true,
                format!("Config tersimpan, tetapi auto-start HKCU gagal: {e}"),
            ));
            cx.notify();
            return;
        }

        match instance::send_command(&IpcCommand::ApplyConfig) {
            Ok(_) => {
                self.status = fetch_live_status();
                self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
                self.feedback = Some((
                    false,
                    "Pengaturan berhasil disimpan dan diterapkan ke layar antrian.".to_string(),
                ));
            }
            Err(_) => {
                self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
                self.feedback = Some((
                    false,
                    "Pengaturan tersimpan. Jalankan Sigita Display untuk menampilkan antrian."
                        .to_string(),
                ));
            }
        }
        cx.notify();
    }

    fn trigger_identify(&mut self, cx: &mut Context<Self>) {
        if instance::send_command(&IpcCommand::IdentifyMonitors).is_err() {
            crate::overlay::show_identify_overlays();
        }
        self.feedback = Some((
            false,
            "Menampilkan nomor layar & info GPU di setiap monitor selama 4 detik...".to_string(),
        ));
        cx.notify();
    }

    fn trigger_reload(&mut self, cx: &mut Context<Self>) {
        match instance::send_command(&IpcCommand::ReloadDisplay) {
            Ok(_) => {
                self.status = fetch_live_status();
                self.feedback = Some((false, "Halaman antrian dimuat ulang.".to_string()));
            }
            Err(e) => {
                self.feedback = Some((true, format!("Host belum aktif: {e}")));
            }
        }
        cx.notify();
    }

    fn toggle_preview_primary(&mut self, cx: &mut Context<Self>) {
        let next = !self.status.preview_on_primary;
        if next {
            // Selalu simpan seluruh perubahan pengaturan saat ini (URL, Always on Top, dll.)
            // dan kirim ApplyConfig dulu sebelum Preview diaktifkan, walau user belum klik Simpan!
            let raw_url = self.url_input.read(cx).value().to_string();
            let normalized_url = match normalize_and_validate_url(&raw_url) {
                Ok(u) => u,
                Err(e) => {
                    self.feedback = Some((
                        true,
                        format!("Isi URL website antrian yang valid terlebih dahulu sebelum Preview ({e})."),
                    ));
                    cx.notify();
                    return;
                }
            };

            self.config.queue_url = normalized_url;
            if let Err(e) = self.config.save() {
                self.feedback = Some((true, format!("Gagal menyimpan pengaturan untuk preview: {e}")));
                cx.notify();
                return;
            }
            let _ = autostart::set_autostart(self.config.auto_start);
            let _ = instance::send_command(&IpcCommand::ApplyConfig);
        }

        match instance::send_command(&IpcCommand::SetPreviewPrimary { enabled: next }) {
            Ok(_) => {
                self.status = fetch_live_status();
                self.log_preview = app_info::read_recent_host_logs(LOG_PREVIEW_LINES);
                self.feedback = Some((
                    false,
                    if next {
                        format!(
                            "Mode Preview di Layar Utama AKTIF (Always on Top: {}). Tekan Ctrl+Alt+Shift+S atau klik Tray untuk menutup.",
                            if self.config.always_on_top { "ON" } else { "OFF" }
                        )
                    } else {
                        "Mode Preview di Layar Utama dimatikan.".to_string()
                    },
                ));
            }
            Err(e) => {
                self.feedback = Some((true, format!("Gagal mengubah preview: {e}")));
            }
        }
        cx.notify();
    }

    fn trigger_check_update(&mut self, cx: &mut Context<Self>) {
        let target_exe = std::env::var("SIGITA_LAUNCHER_EXE")
            .ok()
            .map(std::path::PathBuf::from)
            .filter(|p| p.exists());

        match target_exe {
            Some(exe) => match Command::new(exe).arg("--check-update").spawn() {
                Ok(_) => {
                    self.feedback = Some((
                        false,
                        "Mengecek rilis terbaru di GitHub secara manual...".to_string(),
                    ));
                }
                Err(e) => {
                    self.feedback = Some((true, format!("Gagal membuka updater: {e}")));
                }
            },
            None => {
                self.feedback = Some((
                    true,
                    "Fitur Cek Update tersedia saat dijalankan dari sigita-display.exe Universal."
                        .to_string(),
                ));
            }
        }
        cx.notify();
    }

    fn launch_confirmed_uninstall(&mut self, cx: &mut Context<Self>) {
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
                    self.feedback = Some((true, format!("Gagal memulai uninstall: {e}")));
                    cx.notify();
                    return;
                }
                cx.quit();
            }
            None => {
                self.feedback = Some((true, "Gagal menemukan file executable.".to_string()));
                cx.notify();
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
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_check_update(cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-reload-top")
                                    .small()
                                    .label("Reload")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_reload(cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-refresh-top")
                                    .small()
                                    .label("Refresh")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_monitors_and_status(cx);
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
                                    .text_xs()
                                    .text_color(muted)
                                    .child("Autoplay suara panggilan antrian otomatis aktif tanpa perlu klik. Jika server lokal belum siap saat boot, layar akan mencoba menyambung ulang secara otomatis."),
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
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.trigger_identify(cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("btn-rescan-mon")
                                                    .small()
                                                    .label("Scan Ulang")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.refresh_monitors_and_status(cx);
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
                                                    .child("Jika second screen dicabut/mati, antrian tidak akan lompat ke layar utama kecuali tombol ini diaktifkan."),
                                            ),
                                    )
                                    .child(
                                        Button::new("btn-preview-primary")
                                            .small()
                                            .when(preview_on, |b| b.warning())
                                            .label(if preview_on {
                                                "Matikan Preview"
                                            } else {
                                                "Preview di Layar Utama"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_preview_primary(cx);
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
                                "Kunci jendela antrian agar tidak tertutup aplikasi lain di second screen. (Tekan Ctrl+Alt+Shift+S kapan saja jika salah layar).",
                                self.config.always_on_top,
                                muted,
                                cx.listener(|this, checked: &bool, _, cx| {
                                    this.config.always_on_top = *checked;
                                    cx.notify();
                                }),
                            ))
                            // Banner Pintasan Darurat (jelas & mudah dipahami petugas)
                            .child(
                                div()
                                    .w_full()
                                    .p_3()
                                    .rounded_md()
                                    .bg(rgb(0x1e293b))
                                    .border_1()
                                    .border_color(rgb(0x0284c7))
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
                                                    .text_color(rgb(0x38bdf8))
                                                    .child("Pintasan Darurat — Sembunyikan Layar & Buka Pengaturan"),
                                            )
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded_sm()
                                                    .bg(rgb(0x0f172a))
                                                    .border_1()
                                                    .border_color(rgb(0x38bdf8))
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(rgb(0xf8fafc))
                                                    .child("Ctrl + Alt + Shift + S"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0xcbd5e1))
                                            .child("Jika tampilan antrian salah layar atau menutupi layar utama saat Always on Top aktif, tekan Ctrl + Alt + Shift + S kapan saja. Layar antrian akan langsung disembunyikan (tidak muncul otomatis lagi) dan Pengaturan terbuka."),
                                    ),
                            )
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
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.refresh_logs(cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("btn-open-log-dir")
                                                    .small()
                                                    .label("Buka Folder")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.open_logs_folder(cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("btn-clear-log")
                                                    .small()
                                                    .label("Bersihkan")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.clear_logs(cx);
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
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.launch_confirmed_uninstall(cx);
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
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_and_apply(cx);
                                    })),
                            ),
                    ),
            )
    }
}

fn setting_toggle_row(
    id: &'static str,
    title: &'static str,
    desc: &'static str,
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
                .child(div().text_xs().text_color(muted).child(desc)),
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
