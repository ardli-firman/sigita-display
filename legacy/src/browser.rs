use std::collections::HashSet;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows_sys::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindow,
    IsWindowVisible, PostMessageW, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE,
    GWL_STYLE, HWND_NOTOPMOST, HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SW_RESTORE, SW_SHOWNOACTIVATE, WM_CLOSE, WS_CAPTION, WS_EX_TOOLWINDOW, WS_POPUP,
    WS_THICKFRAME,
};

use crate::config::{self, parse_host_port};
use crate::monitor::MonitorInfo;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn apply_prevent_sleep(active: bool) {
    unsafe {
        if active {
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        } else {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

/// Mendeteksi browser berbasis Chromium (Edge / Chrome / Chromium / Brave) yang terpasang di Win 7 / 10 / 11.
pub fn detect_browser(custom_path: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = custom_path {
        let trimmed = p.trim();
        if !trimmed.is_empty() && Path::new(trimmed).exists() {
            return Some(PathBuf::from(trimmed));
        }
    }

    let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".to_string());
    let pf86 =
        std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".to_string());
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();

    let candidates = [
        // Google Chrome (paling sering ada di Win 7 maupun Win 10/11)
        format!(r"{pf}\Google\Chrome\Application\chrome.exe"),
        format!(r"{pf86}\Google\Chrome\Application\chrome.exe"),
        format!(r"{local}\Google\Chrome\Application\chrome.exe"),
        // Microsoft Edge (bawaan Win 10/11 dan sering ada di Win 7)
        format!(r"{pf86}\Microsoft\Edge\Application\msedge.exe"),
        format!(r"{pf}\Microsoft\Edge\Application\msedge.exe"),
        format!(r"{local}\Microsoft\Edge\Application\msedge.exe"),
        // Chromium / Brave / Supermium (populer di Win 7 modern)
        format!(r"{local}\Chromium\Application\chrome.exe"),
        format!(r"{pf}\BraveSoftware\Brave-Browser\Application\brave.exe"),
        format!(r"{pf86}\BraveSoftware\Brave-Browser\Application\brave.exe"),
        format!(r"{pf}\Supermium\chrome.exe"),
        format!(r"{local}\Supermium\chrome.exe"),
    ];

    for c in candidates {
        let path = PathBuf::from(c);
        if path.exists() {
            return Some(path);
        }
    }
    None
}

/// Mengecek cepat apakah server antrian local network sudah menerima koneksi TCP.
pub fn is_server_reachable(valid_url: &str) -> bool {
    let Some((host, port)) = parse_host_port(valid_url) else {
        return true;
    };
    let Ok(addrs) = (host.as_str(), port).to_socket_addrs() else {
        return false;
    };
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(1200)).is_ok() {
            return true;
        }
    }
    false
}

pub struct BrowserDisplay {
    child: Option<Child>,
    browser_hwnd: HWND,
    known_pre_hwnds: HashSet<HWND>,
    active_url: String,
    active_browser: Option<PathBuf>,
    last_monitor: Option<MonitorInfo>,
    always_on_top: bool,
}

impl BrowserDisplay {
    pub fn new() -> Self {
        Self {
            child: None,
            browser_hwnd: 0,
            known_pre_hwnds: HashSet::new(),
            active_url: String::new(),
            active_browser: None,
            last_monitor: None,
            always_on_top: false,
        }
    }

    pub fn is_running(&mut self) -> bool {
        if self.browser_hwnd != 0 && unsafe { IsWindow(self.browser_hwnd) != 0 } {
            return true;
        }
        if let Some(ref mut child) = self.child {
            match child.try_wait() {
                Ok(None) => return true,
                _ => {
                    self.child = None;
                }
            }
        }
        false
    }

    pub fn current_url(&self) -> &str {
        &self.active_url
    }

    pub fn launch(
        &mut self,
        browser_exe: &Path,
        url: &str,
        monitor: &MonitorInfo,
        always_on_top: bool,
    ) -> Result<(), String> {
        self.stop();
        let _ = config::ensure_app_dirs();
        let profile_dir = config::browser_profile_dir();

        // Snapshot window browser yang sudah terbuka sebelum launch agar kita selalu menangkap window milik kita
        self.known_pre_hwnds = snapshot_visible_top_windows();

        let pos_arg = format!("--window-position={},{}", monitor.rect.left, monitor.rect.top);
        let size_arg = format!(
            "--window-size={},{}",
            monitor.rect.width(),
            monitor.rect.height()
        );
        let profile_arg = format!("--user-data-dir={}", profile_dir.to_string_lossy());
        let app_arg = format!("--app={url}");

        let child = Command::new(browser_exe)
            .args([
                "--kiosk",
                &app_arg,
                &profile_arg,
                &pos_arg,
                &size_arg,
                "--autoplay-policy=no-user-gesture-required",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-infobars",
                "--disable-session-crashed-bubble",
                "--disable-background-timer-throttling",
                "--disable-renderer-backgrounding",
                "--disable-features=TranslateUI",
            ])
            .spawn()
            .map_err(|e| format!("Gagal menjalankan browser {}: {e}", browser_exe.display()))?;

        self.child = Some(child);
        self.browser_hwnd = 0;
        self.active_url = url.to_string();
        self.active_browser = Some(browser_exe.to_path_buf());
        self.last_monitor = Some(monitor.clone());
        self.always_on_top = always_on_top;
        Ok(())
    }

    /// Memastikan jendela browser terpasang tepat di koordinat monitor target (aman lintas iGPU & VGA External).
    pub fn enforce_monitor_bounds(&mut self, monitor: &MonitorInfo, always_on_top: bool) {
        self.last_monitor = Some(monitor.clone());
        self.always_on_top = always_on_top;

        if self.browser_hwnd == 0 || unsafe { IsWindow(self.browser_hwnd) == 0 } {
            if let Some(found) = self.find_spawned_window() {
                self.browser_hwnd = found;
            }
        }

        if self.browser_hwnd != 0 {
            pin_hwnd_to_monitor(self.browser_hwnd, monitor, always_on_top);
        }
    }

    fn find_spawned_window(&self) -> Option<HWND> {
        let target_pid = self.child.as_ref().map(|c| c.id());
        let all = snapshot_visible_top_windows();

        // 1. Cari window milik PID child langsung
        if let Some(pid) = target_pid {
            for &hwnd in &all {
                let mut wpid: u32 = 0;
                unsafe {
                    GetWindowThreadProcessId(hwnd, &mut wpid);
                }
                if wpid == pid {
                    return Some(hwnd);
                }
            }
        }

        // 2. Fallback: window baru yang muncul setelah launch (Chromium kadang spawn subprocess UI baru)
        for &hwnd in &all {
            if !self.known_pre_hwnds.contains(&hwnd) {
                return Some(hwnd);
            }
        }

        None
    }

    pub fn stop(&mut self) {
        if self.browser_hwnd != 0 && unsafe { IsWindow(self.browser_hwnd) != 0 } {
            let mut pid: u32 = 0;
            unsafe {
                GetWindowThreadProcessId(self.browser_hwnd, &mut pid);
                PostMessageW(self.browser_hwnd, WM_CLOSE, 0, 0);
            }
            if pid != 0 {
                // Pastikan proses Chromium profile terisolasi benar-benar tertutup
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .creation_flags(CREATE_NO_WINDOW)
                    .output();
            }
        }

        if let Some(mut child) = self.child.take() {
            let pid = child.id();
            let _ = child.kill();
            let _ = child.wait();
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }

        self.browser_hwnd = 0;
        self.last_monitor = None;
    }
}

impl Drop for BrowserDisplay {
    fn drop(&mut self) {
        apply_prevent_sleep(false);
        self.stop();
    }
}

fn pin_hwnd_to_monitor(hwnd: HWND, monitor: &MonitorInfo, always_on_top: bool) {
    unsafe {
        ShowWindow(hwnd, SW_RESTORE);
        // Paksa borderless fullscreen (hapus titlebar & resize border) + sembunyikan dari Alt-Tab/Taskbar
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let new_style = (style & !((WS_CAPTION | WS_THICKFRAME) as isize)) | (WS_POPUP as isize);
        if new_style != style {
            SetWindowLongPtrW(hwnd, GWL_STYLE, new_style);
        }

        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let new_ex = ex_style | (WS_EX_TOOLWINDOW as isize);
        if new_ex != ex_style {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex);
        }

        let z = if always_on_top {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        SetWindowPos(
            hwnd,
            z,
            monitor.rect.left,
            monitor.rect.top,
            monitor.rect.width(),
            monitor.rect.height(),
            SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
        );
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let set = &mut *(lparam as *mut HashSet<HWND>);
    if IsWindowVisible(hwnd) != 0 && GetWindowTextLengthW(hwnd) > 0 {
        set.insert(hwnd);
    }
    1
}

fn snapshot_visible_top_windows() -> HashSet<HWND> {
    let mut set = HashSet::new();
    unsafe {
        EnumWindows(
            Some(enum_windows_proc),
            &mut set as *mut HashSet<HWND> as LPARAM,
        );
    }
    set
}
