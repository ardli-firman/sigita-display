use anyhow::{anyhow, Context, Result};
use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::rc::Rc;

use webview2_com::Microsoft::Web::WebView2::Win32::{
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2Controller,
    ICoreWebView2Environment, ICoreWebView2EnvironmentOptions,
    ICoreWebView2NavigationCompletedEventArgs, ICoreWebView2ProcessFailedEventArgs,
    COREWEBVIEW2_WEB_ERROR_STATUS, COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED,
};
use webview2_com::{
    wait_with_pump, CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, NavigationCompletedEventHandler,
    ProcessFailedEventHandler,
};
use windows::core::{Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::CreateSolidBrush;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowLongPtrW,
    PostMessageW, RegisterClassW, SetWindowLongPtrW, SetWindowPos, ShowWindow, CS_HREDRAW,
    CS_VREDRAW, GWLP_USERDATA, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SW_HIDE, SW_SHOWNOACTIVATE, WM_CLOSE, WM_SIZE, WNDCLASSW, WS_CLIPCHILDREN, WS_EX_TOOLWINDOW,
    WS_POPUP,
};

use crate::app_info;
use crate::monitor::MonitorInfo;

const DISPLAY_WND_CLASS: &str = "SigitaDisplayWebViewWindow";

/// Custom message sent from display callbacks back to the Host window.
pub const WM_DISPLAY_NAV_RESULT: u32 = 0x8000 + 21;
pub const WM_DISPLAY_PROCESS_FAILED: u32 = 0x8000 + 22;

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

#[derive(Debug, Clone)]
pub struct NavEventInfo {
    pub success: bool,
    pub error_status: i32,
    pub is_status_page: bool,
    pub generation: u64,
}

/// Mengaktifkan atau menonaktifkan pencegahan sleep/screensaver Windows saat display antrian aktif.
pub fn apply_prevent_sleep(active: bool) {
    unsafe {
        if active {
            let _ = SetThreadExecutionState(
                ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED,
            );
        } else {
            let _ = SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

pub struct DisplayWindow {
    hwnd: HWND,
    host_hwnd: HWND,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    current_url: String,
    showing_status_page: Rc<RefCell<bool>>,
    nav_generation: Rc<Cell<u64>>,
    active_nav_generation: Option<u64>,
    last_nav_info: Rc<RefCell<Option<NavEventInfo>>>,
    is_visible: bool,
    last_target_monitor: Option<MonitorInfo>,
    always_on_top: bool,
    init_error: Option<String>,
}

impl DisplayWindow {
    pub fn create(host_hwnd: HWND) -> Result<Self> {
        let class_w = to_wide_null(DISPLAY_WND_CLASS);
        let title_w = to_wide_null("Sigita Display");
        let hinstance: HINSTANCE = unsafe {
            GetModuleHandleW(PCWSTR::null())
                .map(HINSTANCE::from)
                .unwrap_or_default()
        };

        let bg_brush = unsafe { CreateSolidBrush(COLORREF(0x0020_110B)) }; // #0B1120 dark slate
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(display_wnd_proc),
            hInstance: hinstance,
            hbrBackground: bg_brush,
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }

        // WS_EX_TOOLWINDOW menyembunyikan window dari Taskbar dan Alt-Tab
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PCWSTR(class_w.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_POPUP | WS_CLIPCHILDREN,
                0,
                0,
                1280,
                720,
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .context("Gagal membuat Win32 display window")?;

        let mut dw = Self {
            hwnd,
            host_hwnd,
            controller: None,
            webview: None,
            current_url: String::new(),
            showing_status_page: Rc::new(RefCell::new(false)),
            nav_generation: Rc::new(Cell::new(0)),
            active_nav_generation: None,
            last_nav_info: Rc::new(RefCell::new(None)),
            is_visible: false,
            last_target_monitor: None,
            always_on_top: false,
            init_error: None,
        };

        if let Err(e) = dw.init_webview2() {
            tracing::error!("Inisialisasi WebView2 gagal: {e:#}");
            dw.init_error = Some(format!(
                "Microsoft Edge WebView2 gagal dimuat ({e}). Pastikan WebView2 Runtime terpasang di Windows."
            ));
        }

        Ok(dw)
    }

    pub fn init_error(&self) -> Option<&str> {
        self.init_error.as_deref()
    }

    pub fn take_last_nav_info(&self) -> Option<NavEventInfo> {
        self.last_nav_info.borrow_mut().take()
    }

    pub fn is_visible(&self) -> bool {
        self.is_visible
    }

    pub fn has_webview(&self) -> bool {
        self.webview.is_some()
    }

    pub fn active_nav_generation(&self) -> Option<u64> {
        self.active_nav_generation
    }

    /// Membuat atau membuat ulang instance WebView2 (berguna saat boot maupun recovery GPU/crash).
    pub fn init_webview2(&mut self) -> Result<()> {
        let _ = app_info::ensure_app_dirs();
        let user_data_dir = app_info::webview_data_dir();
        let user_data_w = to_wide_null(&user_data_dir.to_string_lossy());

        // Flag penting untuk layar antrian multi-monitor:
        // 1. --autoplay-policy=no-user-gesture-required -> suara/TTS panggilan antrian selalu bunyi tanpa klik!
        // 2. --disable-background-timer-throttling & --disable-renderer-backgrounding ->
        //    tidak di-throttle Chromium saat kasir fokus di layar utama!
        let options_impl = CoreWebView2EnvironmentOptions::default();
        unsafe {
            options_impl.set_additional_browser_arguments(
                "--autoplay-policy=no-user-gesture-required \
                 --disable-background-timer-throttling \
                 --disable-renderer-backgrounding \
                 --disable-backgrounding-occluded-windows"
                    .to_string(),
            );
        }
        let env_options: ICoreWebView2EnvironmentOptions = options_impl.into();

        // Step 1: Create Environment
        let (env_tx, env_rx) = std::sync::mpsc::channel::<Result<ICoreWebView2Environment>>();
        let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |hr, env| {
                let res = match hr {
                    Ok(()) => env.ok_or_else(|| anyhow!("WebView2 environment kosong")),
                    Err(e) => Err(anyhow!("CreateCoreWebView2Environment error: {e}")),
                };
                let _ = env_tx.send(res);
                Ok(())
            },
        ));

        unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                PCWSTR(user_data_w.as_ptr()),
                &env_options,
                &env_handler,
            )
            .context("Gagal memanggil CreateCoreWebView2EnvironmentWithOptions")?;
        }

        let environment = wait_with_pump(env_rx)
            .map_err(|e| anyhow!("Menunggu WebView2 environment gagal: {e}"))??;

        // Step 2: Create Controller terikat ke HWND borderless display kita
        let (ctrl_tx, ctrl_rx) = std::sync::mpsc::channel::<Result<ICoreWebView2Controller>>();
        let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
            move |hr, controller| {
                let res = match hr {
                    Ok(()) => controller.ok_or_else(|| anyhow!("WebView2 controller kosong")),
                    Err(e) => Err(anyhow!("CreateCoreWebView2Controller error: {e}")),
                };
                let _ = ctrl_tx.send(res);
                Ok(())
            },
        ));

        unsafe {
            environment
                .CreateCoreWebView2Controller(self.hwnd, &ctrl_handler)
                .context("Gagal memanggil CreateCoreWebView2Controller")?;
        }

        let controller = wait_with_pump(ctrl_rx)
            .map_err(|e| anyhow!("Menunggu WebView2 controller gagal: {e}"))??;

        let webview = unsafe { controller.CoreWebView2() }
            .context("Gagal mengambil interface ICoreWebView2")?;

        // Konfigurasi settings WebView2 agar bersih seperti display kiosk
        if let Ok(settings) = unsafe { webview.Settings() } {
            unsafe {
                let _ = settings.SetAreDefaultContextMenusEnabled(false);
                let _ = settings.SetIsStatusBarEnabled(false);
                let _ = settings.SetIsZoomControlEnabled(false);
                let _ = settings.SetAreDevToolsEnabled(cfg!(debug_assertions));
                let _ = settings.SetAreDefaultScriptDialogsEnabled(false);
            }
        }

        // Pasang event NavigationCompleted untuk deteksi server LAN belum siap / auto-reconnect
        let host_hwnd_nav = self.host_hwnd;
        let showing_status_nav = self.showing_status_page.clone();
        let nav_gen_cb = self.nav_generation.clone();
        let last_nav_info = self.last_nav_info.clone();
        let nav_handler = NavigationCompletedEventHandler::create(Box::new(
            move |_webview, args: Option<ICoreWebView2NavigationCompletedEventArgs>| {
                if let Some(args) = args {
                    let mut is_success = windows::core::BOOL(0);
                    let mut web_err = COREWEBVIEW2_WEB_ERROR_STATUS(0);
                    unsafe {
                        let _ = args.IsSuccess(&mut is_success);
                        let _ = args.WebErrorStatus(&mut web_err);
                    }

                    // Abaikan cancel jika ada navigasi baru yang menimpa
                    if !is_success.as_bool()
                        && web_err == COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
                    {
                        return Ok(());
                    }

                    let is_status_page = *showing_status_nav.borrow();
                    let generation = nav_gen_cb.get();
                    *last_nav_info.borrow_mut() = Some(NavEventInfo {
                        success: is_success.as_bool(),
                        error_status: web_err.0,
                        is_status_page,
                        generation,
                    });

                    unsafe {
                        let _ = PostMessageW(
                            Some(host_hwnd_nav),
                            WM_DISPLAY_NAV_RESULT,
                            WPARAM(if is_success.as_bool() { 1 } else { 0 }),
                            LPARAM(web_err.0 as isize),
                        );
                    }
                }
                Ok(())
            },
        ));

        let mut nav_token = 0i64;
        unsafe {
            let _ = webview.add_NavigationCompleted(&nav_handler, &mut nav_token);
        }

        // Pasang ProcessFailed handler untuk auto-recovery jika GPU/renderer crash saat ganti VGA/TV
        let host_hwnd_fail = self.host_hwnd;
        let fail_handler = ProcessFailedEventHandler::create(Box::new(
            move |_webview, _args: Option<ICoreWebView2ProcessFailedEventArgs>| {
                tracing::warn!("WebView2 ProcessFailed terdeteksi! Memicu recovery otomatis...");
                unsafe {
                    let _ = PostMessageW(
                        Some(host_hwnd_fail),
                        WM_DISPLAY_PROCESS_FAILED,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
                Ok(())
            },
        ));
        let mut fail_token = 0i64;
        unsafe {
            let _ = webview.add_ProcessFailed(&fail_handler, &mut fail_token);
        }

        // Simpan raw pointer controller di GWLP_USERDATA agar WM_SIZE bisa langsung resize WebView2
        let raw_ctrl = controller.as_raw();
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, raw_ctrl as isize);
        }

        self.controller = Some(controller);
        self.webview = Some(webview);
        self.init_error = None;
        self.sync_bounds();

        tracing::info!("WebView2 berhasil diinisialisasi di {}", user_data_dir.display());
        Ok(())
    }

    pub fn sync_bounds(&self) {
        if let Some(ref controller) = self.controller {
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(self.hwnd, &mut rc);
                let _ = controller.SetBounds(rc);
            }
        }
    }

    /// Menempelkan borderless window tepat ke koordinat monitor target (tanpa mencuri fokus layar utama).
    pub fn show_on_monitor(&mut self, monitor: &MonitorInfo, always_on_top: bool) {
        let needs_move = self.last_target_monitor.as_ref() != Some(monitor)
            || self.always_on_top != always_on_top
            || !self.is_visible;

        self.last_target_monitor = Some(monitor.clone());
        self.always_on_top = always_on_top;

        let insert_after = if always_on_top {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };

        if needs_move {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(insert_after),
                    monitor.rect.left,
                    monitor.rect.top,
                    monitor.rect.width(),
                    monitor.rect.height(),
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.is_visible = true;
            if let Some(ref ctrl) = self.controller {
                unsafe {
                    let _ = ctrl.SetIsVisible(true);
                }
            }
            self.sync_bounds();
        }
    }

    pub fn hide(&mut self) {
        // Batalkan generasi navigasi in-flight agar callback WebView2 lama tidak menimpa status setelah hide!
        let next_gen = self.nav_generation.get().wrapping_add(1);
        self.nav_generation.set(next_gen);
        self.active_nav_generation = None;
        *self.last_nav_info.borrow_mut() = None;

        if let Some(ref webview) = self.webview {
            unsafe {
                let _ = webview.Stop();
            }
        }

        if self.is_visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            if let Some(ref ctrl) = self.controller {
                unsafe {
                    let _ = ctrl.SetIsVisible(false);
                }
            }
            self.is_visible = false;
        }
        self.last_target_monitor = None;
    }

    pub fn navigate(&mut self, url: &str) -> Result<()> {
        let Some(ref webview) = self.webview else {
            return Err(anyhow!("WebView2 belum siap"));
        };
        let next_gen = self.nav_generation.get().wrapping_add(1);
        self.nav_generation.set(next_gen);
        self.active_nav_generation = Some(next_gen);
        *self.last_nav_info.borrow_mut() = None;

        self.current_url = url.to_string();
        *self.showing_status_page.borrow_mut() = false;
        let url_w = to_wide_null(url);
        unsafe {
            webview
                .Navigate(PCWSTR(url_w.as_ptr()))
                .with_context(|| format!("Gagal navigasi ke {url}"))?;
        }
        Ok(())
    }

    pub fn reload(&mut self) -> Result<()> {
        if !self.current_url.is_empty() {
            let url = self.current_url.clone();
            return self.navigate(&url);
        }
        if let Some(ref webview) = self.webview {
            unsafe {
                webview.Reload().context("Gagal reload WebView2")?;
            }
        }
        Ok(())
    }

    /// Menampilkan halaman status modern bawaan saat jaringan LAN / server antrian belum merespons.
    pub fn show_reconnecting_page(&mut self, url: &str, retry_secs: u32, err_code: i32) {
        let Some(ref webview) = self.webview else {
            return;
        };
        *self.showing_status_page.borrow_mut() = true;
        let safe_url = html_escape(url);
        let reason = describe_web_error(err_code);
        let html = format!(
            r#"<!doctype html>
<html lang="id">
<head>
<meta charset="utf-8" />
<title>Sigita Display — Menghubungkan</title>
<style>
  * {{ box-sizing: border-box; margin: 0; padding: 0; }}
  body {{
    font-family: "Segoe UI", system-ui, -apple-system, sans-serif;
    background: radial-gradient(circle at top right, #0f2942, #0b1120 65%);
    color: #f8fafc;
    height: 100vh;
    display: flex;
    align-items: center;
    justify-content: center;
    overflow: hidden;
  }}
  .card {{
    background: rgba(15, 23, 42, 0.85);
    border: 1px solid rgba(56, 189, 248, 0.25);
    border-radius: 20px;
    padding: 44px 52px;
    max-width: 680px;
    width: 90%;
    text-align: center;
    box-shadow: 0 24px 60px rgba(0, 0, 0, 0.45);
  }}
  .spinner {{
    width: 56px;
    height: 56px;
    margin: 0 auto 24px;
    border-radius: 50%;
    border: 4px solid rgba(56, 189, 248, 0.18);
    border-top-color: #38bdf8;
    animation: spin 1s linear infinite;
  }}
  @keyframes spin {{ to {{ transform: rotate(360deg); }} }}
  h1 {{ font-size: 28px; font-weight: 700; margin-bottom: 10px; color: #f8fafc; }}
  .sub {{ font-size: 16px; color: #94a3b8; margin-bottom: 22px; }}
  .url {{
    display: inline-block;
    background: rgba(30, 41, 59, 0.9);
    border: 1px solid rgba(148, 163, 184, 0.2);
    border-radius: 10px;
    padding: 10px 18px;
    font-family: Consolas, monospace;
    font-size: 15px;
    color: #38bdf8;
    margin-bottom: 18px;
    word-break: break-all;
  }}
  .meta {{ font-size: 14px; color: #cbd5e1; }}
  .badge {{
    display: inline-block;
    margin-top: 14px;
    padding: 6px 14px;
    border-radius: 999px;
    background: rgba(245, 158, 11, 0.16);
    color: #fbbf24;
    font-size: 13px;
    font-weight: 600;
  }}
</style>
</head>
<body>
  <div class="card">
    <div class="spinner"></div>
    <h1>Menghubungkan ke Server Antrian...</h1>
    <p class="sub">Sigita Display menunggu jaringan lokal / server antrian siap.</p>
    <div class="url">{safe_url}</div>
    <p class="meta">Mencoba ulang otomatis setiap <strong>{retry_secs} detik</strong>.</p>
    <div class="badge">{reason}</div>
  </div>
</body>
</html>"#
        );

        let html_w = to_wide_null(&html);
        unsafe {
            let _ = webview.NavigateToString(PCWSTR(html_w.as_ptr()));
        }
    }

    /// Membuat ulang instance WebView2 setelah crash atau kegagalan inisialisasi awal.
    /// Sengaja TIDAK memanggil `navigate()` di sini agar pemanggil (`HostState::sync_display_and_status`)
    /// memastikan window ditampilkan di monitor target lalu menavigasi tepat 1 kali.
    pub fn recreate_after_crash(&mut self) -> Result<()> {
        if let Some(ctrl) = self.controller.take() {
            unsafe {
                let _ = ctrl.Close();
            }
        }
        self.webview = None;
        self.current_url.clear();
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
        }
        self.init_webview2()?;
        Ok(())
    }

    pub fn current_url(&self) -> &str {
        &self.current_url
    }

    pub fn shutdown(&mut self) {
        apply_prevent_sleep(false);
        self.hide();
        if let Some(ctrl) = self.controller.take() {
            unsafe {
                let _ = ctrl.Close();
            }
        }
        self.webview = None;
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
        }
        let _ = PWSTR::null();
    }
}

fn html_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn describe_web_error(code: i32) -> &'static str {
    match code {
        1 => "Sertifikat SSL tidak dikenal",
        2 => "Sertifikat SSL kedaluwarsa",
        3 => "Koneksi tidak aman (SSL)",
        5 => "Server tidak merespons / koneksi ditolak",
        6 => "Koneksi ke server terputus",
        7 => "Jaringan lokal terputus",
        8 => "Waktu koneksi habis (Timeout)",
        10 => "Alamat host/IP tidak ditemukan",
        11 => "Server lokal belum aktif (Cannot Connect)",
        12 => "Koneksi gagal dibuka",
        13 => "Koneksi direset oleh server",
        15 => "Respons HTTP error dari server",
        _ => "Menunggu respons server lokal",
    }
}

unsafe extern "system" fn display_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SIZE => {
            let raw_ctrl = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut std::ffi::c_void;
            if !raw_ctrl.is_null() {
                if let Some(ctrl) = ICoreWebView2Controller::from_raw_borrowed(&raw_ctrl) {
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    let _ = ctrl.SetBounds(rc);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // Jangan tutup proses Host jika user menekan Alt+F4 pada window display
            let _ = ShowWindow(hwnd, SW_HIDE);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
