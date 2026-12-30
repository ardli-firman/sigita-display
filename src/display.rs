use anyhow::{anyhow, Context, Result};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Instant;

use webview2_com::Microsoft::Web::WebView2::Win32::{
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2Controller,
    ICoreWebView2Environment, ICoreWebView2EnvironmentOptions,
    ICoreWebView2NavigationCompletedEventArgs, ICoreWebView2NavigationCompletedEventArgs2,
    ICoreWebView2NavigationStartingEventArgs, ICoreWebView2ProcessFailedEventArgs,
    ICoreWebView2WebResourceResponseReceivedEventArgs, ICoreWebView2_2,
    COREWEBVIEW2_WEB_ERROR_STATUS, COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED,
};
use webview2_com::{
    wait_with_pump, CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, ProcessFailedEventHandler,
    WebResourceResponseReceivedEventHandler,
};
use windows::core::{Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::CreateSolidBrush;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowLongPtrW,
    PostMessageW, RegisterClassW, SetWindowLongPtrW, SetWindowPos, ShowWindow, CS_HREDRAW,
    CS_VREDRAW, GWL_EXSTYLE, GWLP_USERDATA, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE,
    SW_SHOWNOACTIVATE, WM_CLOSE, WM_SIZE, WNDCLASSW, WS_CLIPCHILDREN, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::app_info;
use crate::monitor::MonitorInfo;

const DISPLAY_WND_CLASS: &str = "SigitaDisplayWebViewWindow";

/// Workaround kompatibilitas untuk halaman antrean SIMRS yang memakai pola:
/// `el.scrollTop = el.scrollTop + step; if (el.scrollTop + el.clientHeight >= el.scrollHeight) el.scrollTop = 0;`
/// Pada zoom WebView2 != 100% atau Windows DPI pecahan (125%/150%), `scrollTop` bernilai pecahan
/// sehingga mentok ~0.3-2px di bawah `scrollHeight - clientHeight` dan scroll macet di bawah selamanya.
const SUBPIXEL_AUTOSCROLL_COMPAT_JS: &str = r#"(function(){
  if (window.__sigitaScrollFixInstalled) return;
  window.__sigitaScrollFixInstalled = true;
  try {
    var desc = Object.getOwnPropertyDescriptor(Element.prototype, 'scrollTop');
    if (!desc || !desc.get || !desc.set || !desc.configurable) return;
    var origGet = desc.get;
    var origSet = desc.set;
    var stuckMap = new WeakMap();
    Object.defineProperty(Element.prototype, 'scrollTop', {
      configurable: true,
      enumerable: desc.enumerable,
      get: function() { return origGet.call(this); },
      set: function(v) {
        var prev = origGet.call(this);
        var target = Number(v);
        origSet.call(this, v);
        if (!isFinite(target) || target <= prev + 0.01) {
          stuckMap.delete(this);
          return;
        }
        var after = origGet.call(this);
        if (after > prev + 0.05) {
          stuckMap.delete(this);
          return;
        }
        var ch = this.clientHeight || 0;
        var sh = this.scrollHeight || 0;
        var scrollable = sh > ch + 2;
        var incrementalDown = target < sh;
        var nearSubpixelBottom = (after + ch) >= (sh - 3) && (after + ch) < sh;
        if (scrollable && incrementalDown && nearSubpixelBottom) {
          var now = Date.now();
          var st = stuckMap.get(this);
          var n = (st && (now - st.ts) <= 5000) ? (st.n + 1) : 1;
          if (n >= 2) {
            stuckMap.delete(this);
            origSet.call(this, 0);
          } else {
            stuckMap.set(this, { n: n, ts: now });
          }
        } else {
          stuckMap.delete(this);
        }
      }
    });
  } catch (e) {}
})();"#;

/// Custom message sent from display callbacks back to the Host window.
pub const WM_DISPLAY_NAV_RESULT: u32 = 0x8000 + 21;
pub const WM_DISPLAY_PROCESS_FAILED: u32 = 0x8000 + 22;
pub const WM_DISPLAY_USER_CLOSE: u32 = 0x8000 + 23;
/// Notifikasi gangguan/pemulihan respons AJAX/API same-origin dari WebView2 (wparam: 0=gagal, 1=pulih).
pub const WM_DISPLAY_AJAX_STATUS: u32 = 0x8000 + 24;

static DISPLAY_HOST_HWND: AtomicIsize = AtomicIsize::new(0);

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

#[derive(Debug, Clone)]
pub struct NavEventInfo {
    pub navigation_id: u64,
    pub success: bool,
    pub error_status: i32,
    pub http_status_code: i32,
    pub is_status_page: bool,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NavOrigin {
    pub generation: u64,
    pub is_status_page: bool,
}

/// Melacak keterikatan antara WebView2 `NavigationId` (saat `NavigationStarting`)
/// dengan generasi navigasi & jenis halaman (status vs antrian) sehingga callback
/// `NavigationCompleted` yang datang tumpang tindih/terlambat tidak pernah terbaca
/// sebagai generasi navigasi yang lebih baru.
#[derive(Debug, Default)]
pub struct NavigationTracker {
    current_generation: u64,
    active_generation: Option<u64>,
    showing_status_page: bool,
    origins: BTreeMap<u64, NavOrigin>,
}

impl NavigationTracker {
    const MAX_TRACKED_ORIGINS: usize = 64;

    pub fn begin_navigation(&mut self) -> u64 {
        let next = self.current_generation.wrapping_add(1).max(1);
        self.current_generation = next;
        self.active_generation = Some(next);
        self.showing_status_page = false;
        next
    }

    pub fn begin_status_page(&mut self) {
        self.showing_status_page = true;
    }

    pub fn cancel_active(&mut self) {
        let next = self.current_generation.wrapping_add(1).max(1);
        self.current_generation = next;
        self.active_generation = None;
    }

    pub fn reset(&mut self) {
        let next = self.current_generation.wrapping_add(1).max(1);
        self.current_generation = next;
        self.active_generation = None;
        self.showing_status_page = false;
        self.origins.clear();
    }

    pub fn on_navigation_starting(&mut self, navigation_id: u64) -> NavOrigin {
        let candidate = NavOrigin {
            generation: self.current_generation,
            is_status_page: self.showing_status_page,
        };
        if navigation_id == 0 {
            return candidate;
        }
        // HTTP redirect dapat memicu NavigationStarting berkali-kali dengan NavigationId sama;
        // pertahankan origin pertama agar redirect navigasi lama tidak ter-rebind ke generasi baru.
        let origin = *self.origins.entry(navigation_id).or_insert(candidate);
        while self.origins.len() > Self::MAX_TRACKED_ORIGINS {
            let _ = self.origins.pop_first();
        }
        origin
    }

    pub fn on_navigation_completed(&mut self, navigation_id: u64) -> Option<NavOrigin> {
        if navigation_id == 0 {
            return None;
        }
        self.origins.remove(&navigation_id)
    }

    pub fn active_generation(&self) -> Option<u64> {
        self.active_generation
    }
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

#[derive(Debug, Clone)]
struct EndpointHealth {
    consecutive_failures: u32,
    degraded: bool,
    last_url: String,
    is_get: bool,
    last_seen: Instant,
}

#[derive(Debug, Default)]
pub struct AjaxHealthTracker {
    page_url: String,
    endpoints: HashMap<String, EndpointHealth>,
    reported_degraded: bool,
    degraded_set_gen: u64,
}

impl AjaxHealthTracker {
    const MAX_TRACKED_ENDPOINTS: usize = 64;

    pub fn reset_for_url(&mut self, url: &str) {
        self.page_url = url.to_string();
        self.endpoints.clear();
        self.reported_degraded = false;
        self.degraded_set_gen = self.degraded_set_gen.wrapping_add(1);
    }

    pub fn clear(&mut self) {
        self.endpoints.clear();
        self.reported_degraded = false;
        self.degraded_set_gen = self.degraded_set_gen.wrapping_add(1);
    }

    pub fn degraded_set_gen(&self) -> u64 {
        self.degraded_set_gen
    }

    /// Memproses respons subresource WebView2 per-endpoint (isolasi penuh antar endpoint seperti
    /// `/api/jam` vs `/api/nomor` & tahan query cache-buster jQuery/CI4 seperti `?_=1735...`).
    /// - Gangguan terdeteksi bila SATU endpoint gagal >= 2x beruntun (tidak bisa di-reset oleh 200 OK endpoint lain!).
    /// - Pulih (`Some(true)`) HANYA ketika SEMUA endpoint yang sebelumnya bermasalah benar-benar kembali 200..399.
    pub fn observe_response(
        &mut self,
        request_url: &str,
        method: &str,
        status_code: i32,
    ) -> Option<bool> {
        let method_upper = if method.trim().is_empty() {
            "GET".to_string()
        } else {
            method.trim().to_ascii_uppercase()
        };
        let (base_key, ok) = classify_ajax_response(&self.page_url, request_url, status_code)?;
        let endpoint_key = format!("{method_upper} {base_key}");
        let now = Instant::now();
        let is_get = method_upper == "GET";

        if !self.endpoints.contains_key(&endpoint_key)
            && self.endpoints.len() >= Self::MAX_TRACKED_ENDPOINTS
        {
            // Evict entri sehat paling lama terlebih dahulu agar entri degraded tidak pernah hilang
            let victim = self
                .endpoints
                .iter()
                .filter(|(_, v)| !v.degraded)
                .min_by_key(|(_, v)| v.last_seen)
                .or_else(|| self.endpoints.iter().min_by_key(|(_, v)| v.last_seen))
                .map(|(k, _)| k.clone());
            if let Some(k) = victim {
                self.endpoints.remove(&k);
            }
        }

        let entry = self
            .endpoints
            .entry(endpoint_key)
            .or_insert_with(|| EndpointHealth {
                consecutive_failures: 0,
                degraded: false,
                last_url: request_url.to_string(),
                is_get,
                last_seen: now,
            });
        entry.last_url = request_url.to_string();
        entry.is_get = is_get;
        entry.last_seen = now;

        let prev_ep_degraded = entry.degraded;
        if ok {
            entry.consecutive_failures = 0;
            entry.degraded = false;
        } else {
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            if entry.consecutive_failures >= 2 {
                entry.degraded = true;
            }
        }
        if entry.degraded != prev_ep_degraded {
            self.degraded_set_gen = self.degraded_set_gen.wrapping_add(1);
        }

        let any_degraded = self.endpoints.values().any(|e| e.degraded);
        if any_degraded && !self.reported_degraded {
            self.reported_degraded = true;
            Some(false)
        } else if !any_degraded && self.reported_degraded {
            self.reported_degraded = false;
            Some(true)
        } else {
            None
        }
    }

    /// Mengembalikan daftar URL endpoint `GET` yang sedang degraded (untuk di-probe saat Safe Reload)
    /// serta flag apakah ada endpoint non-GET (mis. `POST` CI4/PHP) yang juga sedang degraded.
    pub fn degraded_probe_info(&self) -> (Vec<String>, bool) {
        let mut get_urls = Vec::new();
        let mut has_unprobeable = false;
        for ep in self.endpoints.values().filter(|e| e.degraded) {
            if ep.is_get {
                if !get_urls.contains(&ep.last_url) {
                    get_urls.push(ep.last_url.clone());
                }
            } else {
                has_unprobeable = true;
            }
        }
        (get_urls, has_unprobeable)
    }
}

/// Menormalisasi kunci endpoint AJAX agar cache-buster query (seperti jQuery `?_=...`, `?t=...`,
/// `?timestamp=...` yang umum dipakai CI4/PHP) tetap dikelompokkan ke endpoint yang sama,
/// sambil mempertahankan parameter fungsional seperti `?poli=1` atau `?loket=2`.
fn normalize_ajax_endpoint_key(req: &url::Url) -> String {
    let scheme = req.scheme().to_ascii_lowercase();
    let host = req.host_str().unwrap_or_default().to_ascii_lowercase();
    let port = req.port_or_known_default().unwrap_or(0);
    let path = req.path();

    const CACHE_BUSTER_KEYS: &[&str] = &[
        "_", "t", "ts", "_ts", "time", "timestamp", "nocache", "rand", "random", "cb", "cachebust",
    ];
    let mut stable_params: Vec<(String, String)> = req
        .query_pairs()
        .filter(|(k, _)| {
            let kl = k.to_ascii_lowercase();
            !CACHE_BUSTER_KEYS.iter().any(|cb| *cb == kl)
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    stable_params.sort();

    if stable_params.is_empty() {
        format!("{scheme}://{host}:{port}{path}")
    } else {
        let qs = stable_params
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        format!("{scheme}://{host}:{port}{path}?{qs}")
    }
}

/// Mengklasifikasikan apakah sebuah respons subresource merupakan request data/API same-origin yang
/// relevan untuk kesehatan AJAX antrian SIMRS (mengabaikan aset statis seperti gambar/font/audio/CSS).
pub fn classify_ajax_response(
    page_url: &str,
    request_url: &str,
    status_code: i32,
) -> Option<(String, bool)> {
    let page = url::Url::parse(page_url).ok()?;
    let req = url::Url::parse(request_url).ok()?;

    if !page.scheme().eq_ignore_ascii_case(req.scheme())
        || page.host_str() != req.host_str()
        || page.port_or_known_default() != req.port_or_known_default()
    {
        return None;
    }

    let path_lower = req.path().to_ascii_lowercase();
    const STATIC_EXTS: &[&str] = &[
        ".png", ".jpg", ".jpeg", ".gif", ".svg", ".ico", ".webp", ".bmp", ".css", ".js", ".mjs",
        ".woff", ".woff2", ".ttf", ".eot", ".otf", ".mp3", ".wav", ".ogg", ".mp4", ".webm",
        ".map",
    ];
    if STATIC_EXTS.iter().any(|ext| path_lower.ends_with(ext)) {
        return None;
    }

    let key = normalize_ajax_endpoint_key(&req);
    if status_code >= 500 || status_code == 408 || status_code == 429 {
        Some((key, false))
    } else if (200..300).contains(&status_code) || status_code == 304 {
        // Hanya 2xx (atau 304 Not Modified) yang dihitung sebagai respons sehat/pemulihan AJAX;
        // redirect 302 (mis. ke halaman login CI4) TIDAK boleh dianggap sebagai pemulihan!
        Some((key, true))
    } else {
        None
    }
}

pub struct DisplayWindow {
    hwnd: HWND,
    host_hwnd: HWND,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    current_url: String,
    nav_tracker: Rc<RefCell<NavigationTracker>>,
    ajax_tracker: Rc<RefCell<AjaxHealthTracker>>,
    pending_nav_events: Rc<RefCell<VecDeque<NavEventInfo>>>,
    is_visible: bool,
    last_target_monitor: Option<MonitorInfo>,
    always_on_top: bool,
    zoom_percent: u32,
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

        DISPLAY_HOST_HWND.store(host_hwnd.0 as isize, Ordering::SeqCst);

        let mut dw = Self {
            hwnd,
            host_hwnd,
            controller: None,
            webview: None,
            current_url: String::new(),
            nav_tracker: Rc::new(RefCell::new(NavigationTracker::default())),
            ajax_tracker: Rc::new(RefCell::new(AjaxHealthTracker::default())),
            pending_nav_events: Rc::new(RefCell::new(VecDeque::new())),
            is_visible: false,
            last_target_monitor: None,
            always_on_top: false,
            zoom_percent: crate::config::DEFAULT_DISPLAY_ZOOM_PERCENT,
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
        self.pending_nav_events.borrow_mut().pop_front()
    }

    pub fn is_visible(&self) -> bool {
        self.is_visible
    }

    pub fn has_webview(&self) -> bool {
        self.webview.is_some()
    }

    pub fn active_nav_generation(&self) -> Option<u64> {
        self.nav_tracker.borrow().active_generation()
    }

    pub fn is_ajax_degraded(&self) -> bool {
        self.ajax_tracker.borrow().reported_degraded
    }

    pub fn ajax_degraded_gen(&self) -> u64 {
        self.ajax_tracker.borrow().degraded_set_gen()
    }

    pub fn degraded_ajax_probe_info(&self) -> (Vec<String>, bool) {
        self.ajax_tracker.borrow().degraded_probe_info()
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

        // Pasang kompatibilitas auto-scroll subpixel agar halaman antrean SIMRS yang memakai
        // `(scrollTop + clientHeight) >= scrollHeight` tidak macet di bawah saat zoom/DPI pecahan.
        let scroll_fix_w = to_wide_null(SUBPIXEL_AUTOSCROLL_COMPAT_JS);
        if let Err(e) = unsafe {
            webview.AddScriptToExecuteOnDocumentCreated(PCWSTR(scroll_fix_w.as_ptr()), None)
        } {
            tracing::warn!("Gagal memasang skrip kompatibilitas auto-scroll WebView2: {e}");
        }

        // Pasang event NavigationStarting agar setiap NavigationId langsung terikat ke
        // generasi & tipe halaman saat navigasi dimulai (tahan overlap/stale completion).
        let tracker_start = self.nav_tracker.clone();
        let nav_start_handler = NavigationStartingEventHandler::create(Box::new(
            move |_webview, args: Option<ICoreWebView2NavigationStartingEventArgs>| {
                if let Some(args) = args {
                    let mut nav_id = 0u64;
                    unsafe {
                        let _ = args.NavigationId(&mut nav_id);
                    }
                    tracker_start.borrow_mut().on_navigation_starting(nav_id);
                }
                Ok(())
            },
        ));
        let mut nav_start_token = 0i64;
        unsafe {
            let _ = webview.add_NavigationStarting(&nav_start_handler, &mut nav_start_token);
        }

        // Pasang event NavigationCompleted untuk deteksi server LAN belum siap / auto-reconnect
        let host_hwnd_nav = self.host_hwnd;
        let tracker_done = self.nav_tracker.clone();
        let pending_nav_events = self.pending_nav_events.clone();
        let nav_handler = NavigationCompletedEventHandler::create(Box::new(
            move |_webview, args: Option<ICoreWebView2NavigationCompletedEventArgs>| {
                if let Some(args) = args {
                    let mut is_success = windows::core::BOOL(0);
                    let mut web_err = COREWEBVIEW2_WEB_ERROR_STATUS(0);
                    let mut nav_id = 0u64;
                    let mut http_status_code = 0i32;
                    unsafe {
                        let _ = args.IsSuccess(&mut is_success);
                        let _ = args.WebErrorStatus(&mut web_err);
                        let _ = args.NavigationId(&mut nav_id);
                        if let Ok(args2) = args.cast::<ICoreWebView2NavigationCompletedEventArgs2>() {
                            let _ = args2.HttpStatusCode(&mut http_status_code);
                        }
                    }

                    let origin = tracker_done.borrow_mut().on_navigation_completed(nav_id);

                    // Abaikan cancel jika ada navigasi baru yang menimpa
                    if !is_success.as_bool()
                        && web_err == COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
                    {
                        return Ok(());
                    }

                    let Some(origin) = origin else {
                        tracing::debug!(
                            "Mengabaikan NavigationCompleted tanpa NavigationStarting terikat (nav_id={nav_id})."
                        );
                        return Ok(());
                    };

                    // Tangkap HTTP 4xx/5xx (termasuk 500/502 Bad Gateway/503/504 Gateway Timeout)
                    // walau server mengirim HTML error page yang membuat WebView2 melaporkan IsSuccess=true!
                    // Catatan: NavigationCompleted hanya terjadi pada navigasi halaman utama, TIDAK pada AJAX fetch/XHR.
                    let http_failed = !origin.is_status_page && http_status_code >= 400;
                    let effective_success = is_success.as_bool() && !http_failed;
                    let effective_err = if http_failed && web_err.0 == 0 {
                        15
                    } else {
                        web_err.0
                    };

                    pending_nav_events.borrow_mut().push_back(NavEventInfo {
                        navigation_id: nav_id,
                        success: effective_success,
                        error_status: effective_err,
                        http_status_code,
                        is_status_page: origin.is_status_page,
                        generation: origin.generation,
                    });

                    unsafe {
                        let _ = PostMessageW(
                            Some(host_hwnd_nav),
                            WM_DISPLAY_NAV_RESULT,
                            WPARAM(if effective_success { 1 } else { 0 }),
                            LPARAM(effective_err as isize),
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

        // Pasang WebResourceResponseReceived (ICoreWebView2_2) untuk mendeteksi error AJAX/API
        // same-origin (500/502/503/504/408/429) secara real-time walau halaman utama masih 200 OK!
        if let Ok(webview2) = webview.cast::<ICoreWebView2_2>() {
            let ajax_tracker_cb = self.ajax_tracker.clone();
            let host_hwnd_ajax = self.host_hwnd;
            let resp_handler = WebResourceResponseReceivedEventHandler::create(Box::new(
                move |_webview, args: Option<ICoreWebView2WebResourceResponseReceivedEventArgs>| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let (req_url_opt, method_str, status_code) = unsafe {
                        let (req_url, method) = match args.Request() {
                            Ok(req) => {
                                let mut uri_ptr = PWSTR::null();
                                let url_s = if req.Uri(&mut uri_ptr).is_ok() && !uri_ptr.is_null() {
                                    let s = uri_ptr.to_string().ok();
                                    CoTaskMemFree(Some(uri_ptr.0 as *const std::ffi::c_void));
                                    s
                                } else {
                                    None
                                };
                                let mut m_ptr = PWSTR::null();
                                let m_s = if req.Method(&mut m_ptr).is_ok() && !m_ptr.is_null() {
                                    let s = m_ptr.to_string().unwrap_or_default();
                                    CoTaskMemFree(Some(m_ptr.0 as *const std::ffi::c_void));
                                    s
                                } else {
                                    String::new()
                                };
                                (url_s, m_s)
                            }
                            Err(_) => (None, String::new()),
                        };
                        let mut code = 0i32;
                        if let Ok(resp) = args.Response() {
                            let _ = resp.StatusCode(&mut code);
                        }
                        (req_url, method, code)
                    };

                    if let Some(req_url) = req_url_opt {
                        if let Ok(mut tracker) = ajax_tracker_cb.try_borrow_mut() {
                            if let Some(is_healthy) =
                                tracker.observe_response(&req_url, &method_str, status_code)
                            {
                                unsafe {
                                    let _ = PostMessageW(
                                        Some(host_hwnd_ajax),
                                        WM_DISPLAY_AJAX_STATUS,
                                        WPARAM(if is_healthy { 1 } else { 0 }),
                                        LPARAM(status_code as isize),
                                    );
                                }
                            }
                        }
                    }
                    Ok(())
                },
            ));
            let mut resp_token = 0i64;
            unsafe {
                let _ = webview2.add_WebResourceResponseReceived(&resp_handler, &mut resp_token);
            }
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
        self.apply_zoom_factor();

        tracing::info!("WebView2 berhasil diinisialisasi di {}", user_data_dir.display());
        Ok(())
    }

    pub fn set_zoom_percent(&mut self, zoom_percent: u32) {
        let clamped = crate::config::clamp_display_zoom_percent(zoom_percent);
        if self.zoom_percent != clamped {
            tracing::info!("Mengubah skala tampilan TV WebView2: {}% -> {}%", self.zoom_percent, clamped);
            self.zoom_percent = clamped;
        }
        self.apply_zoom_factor();
    }

    fn apply_zoom_factor(&self) {
        if let Some(ref controller) = self.controller {
            let factor = (self.zoom_percent as f64) / 100.0;
            unsafe {
                let _ = controller.SetZoomFactor(factor);
            }
        }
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

    /// Mengecek apakah jendela display benar-benar memiliki flag `WS_EX_TOPMOST` di OS saat ini.
    pub fn is_actually_topmost(&self) -> bool {
        let ex = unsafe { GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) };
        (ex & (WS_EX_TOPMOST.0 as isize)) != 0
    }

    /// Menegaskan ulang status `HWND_TOPMOST` secara berkala (tanpa mencuri fokus) agar
    /// Taskbar atau jendela lain tidak menimpa display ketika `always_on_top = true`.
    /// Bila `force_reassert_zorder == false` (misalnya saat Preview atau overlay Identifikasi aktif),
    /// hanya pulihkan jika flag `WS_EX_TOPMOST` benar-benar sempat hilang agar menu/overlay tidak tertimpa.
    pub fn enforce_always_on_top(&self, always_on_top: bool, force_reassert_zorder: bool) {
        if !self.is_visible || !always_on_top {
            return;
        }
        let had_topmost = self.is_actually_topmost();
        if !force_reassert_zorder && had_topmost {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        if !had_topmost {
            tracing::warn!(
                "WS_EX_TOPMOST sempat lepas oleh OS; dipulihkan ulang (actual_topmost={}).",
                self.is_actually_topmost()
            );
        }
    }

    /// Menempelkan borderless window tepat ke koordinat monitor target (tanpa mencuri fokus layar utama).
    pub fn show_on_monitor(&mut self, monitor: &MonitorInfo, always_on_top: bool) {
        let was_always_on_top = self.always_on_top;
        let actual_topmost_before = self.is_actually_topmost();
        let needs_move = self.last_target_monitor.as_ref() != Some(monitor)
            || was_always_on_top != always_on_top
            || actual_topmost_before != always_on_top
            || !self.is_visible;

        self.last_target_monitor = Some(monitor.clone());
        self.always_on_top = always_on_top;

        // Urutan Win32 anti-flash & reliable topmost:
        // 1. Jika belum visible, pindahkan & resize window dalam keadaan tersembunyi dulu ke koordinat
        //    monitor target (SWP_NOZORDER | SWP_NOACTIVATE tanpa SWP_SHOWWINDOW) agar tidak sempat
        //    berkedip di koordinat lama (0,0 Layar Utama).
        // 2. Tampilkan dengan SW_SHOWNOACTIVATE.
        // 3. Terapkan Z-order: lepas HWND_NOTOPMOST bila sebelumnya topmost dan sekarang false,
        //    lalu naikkan dengan HWND_TOPMOST (atau HWND_TOP saat non-topmost).
        if needs_move {
            unsafe {
                if !self.is_visible {
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        monitor.rect.left,
                        monitor.rect.top,
                        monitor.rect.width(),
                        monitor.rect.height(),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                }
                if !always_on_top && (was_always_on_top || actual_topmost_before) {
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(HWND_NOTOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
                let insert_after = if always_on_top {
                    HWND_TOPMOST
                } else {
                    HWND_TOP
                };
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(insert_after),
                    monitor.rect.left,
                    monitor.rect.top,
                    monitor.rect.width(),
                    monitor.rect.height(),
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            self.is_visible = true;
            if let Some(ref ctrl) = self.controller {
                unsafe {
                    let _ = ctrl.SetIsVisible(true);
                }
            }
            self.sync_bounds();

            let actual_topmost_after = self.is_actually_topmost();
            tracing::info!(
                "Display ditempelkan ke {} [rect=({},{},{},{})] | always_on_top={} (WS_EX_TOPMOST={})",
                monitor.short_label(),
                monitor.rect.left,
                monitor.rect.top,
                monitor.rect.width(),
                monitor.rect.height(),
                always_on_top,
                actual_topmost_after
            );
        } else if always_on_top {
            self.enforce_always_on_top(true, false);
        }
    }

    pub fn hide(&mut self) {
        // Batalkan generasi navigasi in-flight agar callback WebView2 lama tidak menimpa status setelah hide!
        self.nav_tracker.borrow_mut().cancel_active();
        self.ajax_tracker.borrow_mut().clear();
        self.pending_nav_events.borrow_mut().clear();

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
        self.nav_tracker.borrow_mut().begin_navigation();
        self.ajax_tracker.borrow_mut().reset_for_url(url);
        self.pending_nav_events.borrow_mut().clear();

        self.current_url = url.to_string();
        let url_w = to_wide_null(url);
        unsafe {
            webview
                .Navigate(PCWSTR(url_w.as_ptr()))
                .with_context(|| format!("Gagal navigasi ke {url}"))?;
        }
        Ok(())
    }

    /// Menampilkan halaman status modern bawaan saat jaringan LAN / server antrian belum merespons.
    pub fn show_reconnecting_page(&mut self, url: &str, retry_secs: u32, err_code: i32) {
        let Some(ref webview) = self.webview else {
            return;
        };
        if let Some(ref controller) = self.controller {
            unsafe {
                let _ = controller.SetZoomFactor(1.0);
            }
        }
        self.nav_tracker.borrow_mut().begin_status_page();
        self.ajax_tracker.borrow_mut().clear();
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
        self.nav_tracker.borrow_mut().reset();
        self.ajax_tracker.borrow_mut().clear();
        self.pending_nav_events.borrow_mut().clear();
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
        DISPLAY_HOST_HWND.store(0, Ordering::SeqCst);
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
            // Jangan tutup proses Host jika user menekan Alt+F4 pada window display;
            // sembunyikan segera dan beri tahu Host agar status Preview/Display disinkronkan.
            let _ = ShowWindow(hwnd, SW_HIDE);
            let raw_host = DISPLAY_HOST_HWND.load(Ordering::SeqCst);
            if raw_host != 0 {
                let _ = PostMessageW(
                    Some(HWND(raw_host as *mut std::ffi::c_void)),
                    WM_DISPLAY_USER_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_navigations_keep_original_generation_by_navigation_id() {
        let mut tracker = NavigationTracker::default();

        // Navigasi #1 dimulai (gen 1) -> WebView2 menembakkan NavigationStarting(101)
        let g1 = tracker.begin_navigation();
        assert_eq!(g1, 1);
        let o1 = tracker.on_navigation_starting(101);
        assert_eq!(
            o1,
            NavOrigin {
                generation: 1,
                is_status_page: false
            }
        );

        // Sebelum 101 selesai, navigasi #2 dimulai (gen 2) -> NavigationStarting(102)
        let g2 = tracker.begin_navigation();
        assert_eq!(g2, 2);
        let o2 = tracker.on_navigation_starting(102);
        assert_eq!(
            o2,
            NavOrigin {
                generation: 2,
                is_status_page: false
            }
        );

        // Navigasi lama 101 selesai terlambat -> harus tetap terbaca sebagai gen 1 (BUKAN gen 2!)
        let done1 = tracker.on_navigation_completed(101).unwrap();
        assert_eq!(done1.generation, 1);
        assert_ne!(Some(done1.generation), tracker.active_generation());

        // Navigasi aktif 102 selesai -> cocok dengan active_generation (2)
        let done2 = tracker.on_navigation_completed(102).unwrap();
        assert_eq!(Some(done2.generation), tracker.active_generation());
        assert!(!done2.is_status_page);
    }

    #[test]
    fn status_page_completion_retains_status_flag_after_new_navigation_starts() {
        let mut tracker = NavigationTracker::default();
        tracker.begin_status_page();
        tracker.on_navigation_starting(201);

        // Retry navigasi antrian baru dimulai sebelum halaman status selesai
        let g_live = tracker.begin_navigation();
        tracker.on_navigation_starting(202);

        // Halaman status 201 selesai belakangan -> tetap ditandai is_status_page = true
        let done_status = tracker.on_navigation_completed(201).unwrap();
        assert!(done_status.is_status_page);

        // Halaman antrian 202 selesai -> is_status_page = false & gen cocok
        let done_live = tracker.on_navigation_completed(202).unwrap();
        assert!(!done_live.is_status_page);
        assert_eq!(done_live.generation, g_live);
    }

    #[test]
    fn untracked_navigation_id_is_ignored_and_map_is_bounded() {
        let mut tracker = NavigationTracker::default();
        tracker.begin_navigation();
        assert!(tracker.on_navigation_completed(999).is_none());
        assert!(tracker.on_navigation_completed(0).is_none());

        for id in 1..=100 {
            tracker.on_navigation_starting(id);
        }
        assert!(tracker.origins.len() <= NavigationTracker::MAX_TRACKED_ORIGINS);
        assert!(tracker.on_navigation_completed(1).is_none());
        assert!(tracker.on_navigation_completed(100).is_some());
    }

    #[test]
    fn redirect_navigation_starting_with_same_id_keeps_first_origin() {
        let mut tracker = NavigationTracker::default();

        // Navigasi #1 mulai (gen 1, nav_id=101)
        tracker.begin_navigation();
        assert_eq!(tracker.on_navigation_starting(101).generation, 1);

        // Navigasi #2 mulai (gen 2, nav_id=102)
        tracker.begin_navigation();
        assert_eq!(tracker.on_navigation_starting(102).generation, 2);

        // Redirect pada nav_id=101 memicu NavigationStarting ulang saat current_generation == 2
        let redirected = tracker.on_navigation_starting(101);
        assert_eq!(redirected.generation, 1);

        // Saat nav_id=101 selesai, generasinya harus tetap 1 (bukan tertimpa 2!)
        let completed = tracker.on_navigation_completed(101).unwrap();
        assert_eq!(completed.generation, 1);
        assert_ne!(Some(completed.generation), tracker.active_generation());
    }

    #[test]
    fn ajax_tracker_isolates_per_endpoint_and_handles_ci4_cache_busters() {
        let mut tracker = AjaxHealthTracker::default();
        tracker.reset_for_url("http://192.168.1.10:8080/display/antrian");

        // Aset statis & domain pihak ketiga diabaikan
        assert_eq!(
            tracker.observe_response("http://192.168.1.10:8080/assets/logo.png", "GET", 502),
            None
        );
        assert_eq!(
            tracker.observe_response("https://fonts.example.com/api", "GET", 502),
            None
        );

        // Skenario CI4/SIMRS: /api/nomor gagal 502 diselingi /api/jam 200 OK + cache-buster ?_=...
        // 1. /api/nomor?_=<ts1> -> 502 (gagal ke-1)
        assert_eq!(
            tracker.observe_response("http://192.168.1.10:8080/api/nomor?poli=1&_=1001", "GET", 502),
            None
        );
        // 2. /api/jam -> 200 OK (TIDAK boleh me-reset counter /api/nomor!)
        assert_eq!(
            tracker.observe_response("http://192.168.1.10:8080/api/jam", "GET", 200),
            None
        );
        // 3. /api/nomor?_=<ts2> -> 502 (gagal ke-2 pada endpoint sama -> WAJIB langsung terdeteksi!)
        assert_eq!(
            tracker.observe_response("http://192.168.1.10:8080/api/nomor?poli=1&_=1002", "GET", 502),
            Some(false)
        );
        // 4. /api/jam -> 200 OK (TIDAK boleh menganggap sistem pulih selama /api/nomor masih gagal!)
        assert_eq!(
            tracker.observe_response("http://192.168.1.10:8080/api/jam", "GET", 200),
            None
        );
        assert!(tracker.reported_degraded);
        let (probe_urls, has_unprobeable) = tracker.degraded_probe_info();
        assert_eq!(probe_urls.len(), 1);
        assert!(probe_urls[0].contains("/api/nomor"));
        assert!(!has_unprobeable);

        // 5. Endpoint POST CI4 di path yang SAMA atau berbeda tetap terisolasi penuh dari GET
        let gen_before_post = tracker.degraded_set_gen();
        assert_eq!(
            tracker.observe_response("http://192.168.1.10:8080/antrian/get_data", "POST", 500),
            None
        );
        assert_eq!(
            tracker.observe_response("http://192.168.1.10:8080/antrian/get_data", "GET", 200),
            None
        );
        assert_eq!(
            tracker.observe_response("http://192.168.1.10:8080/antrian/get_data", "POST", 504),
            None
        );
        assert_ne!(
            tracker.degraded_set_gen(),
            gen_before_post,
            "Penambahan endpoint baru yang degraded wajib menaikkan degraded_set_gen"
        );
        let (_, has_unprobeable2) = tracker.degraded_probe_info();
        assert!(has_unprobeable2);

        // 6. /api/nomor pulih 200 OK, tapi POST /antrian/get_data masih degraded -> belum pulih total!
        assert_eq!(
            tracker.observe_response("http://192.168.1.10:8080/api/nomor?poli=1&_=1003", "GET", 200),
            None
        );
        assert!(tracker.reported_degraded);

        // 7. Redirect 302 pada POST /antrian/get_data TIDAK boleh dianggap pemulihan!
        assert_eq!(
            tracker.observe_response("http://192.168.1.10:8080/antrian/get_data", "POST", 302),
            None
        );
        assert!(tracker.reported_degraded);

        // 8. POST /antrian/get_data pulih 200 OK -> sekarang semua pulih -> Some(true)!
        assert_eq!(
            tracker.observe_response("http://192.168.1.10:8080/antrian/get_data", "POST", 200),
            Some(true)
        );
        assert!(!tracker.reported_degraded);
    }
}
