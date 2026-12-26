use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::ptr::null;

use windows_sys::Win32::Foundation::{CloseHandle, BOOL, HANDLE, HWND, LPARAM, RECT};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowThreadProcessId,
    IsIconic, IsWindow, IsWindowVisible, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE,
    GWL_STYLE, HWND_NOTOPMOST, HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SW_SHOWNOACTIVATE, WS_CAPTION, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_THICKFRAME,
};

use crate::config;
use crate::monitor::MonitorInfo;

pub fn apply_prevent_sleep(active: bool) {
    unsafe {
        if active {
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        } else {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

/// Mendeteksi browser berbasis Chromium (Chrome / Edge / Chromium / Brave / Supermium) di Win 7/10/11.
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
        format!(r"{pf}\Google\Chrome\Application\chrome.exe"),
        format!(r"{pf86}\Google\Chrome\Application\chrome.exe"),
        format!(r"{local}\Google\Chrome\Application\chrome.exe"),
        format!(r"{pf86}\Microsoft\Edge\Application\msedge.exe"),
        format!(r"{pf}\Microsoft\Edge\Application\msedge.exe"),
        format!(r"{local}\Microsoft\Edge\Application\msedge.exe"),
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

/// Wrapper aman Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
/// Seluruh proses anak Chromium yang dijalankan Sigita berada di dalam Job ini sehingga:
/// 1. Kita bisa memverifikasi kepemilikan HWND secara pasti (`IsProcessInJob`),
/// 2. Saat berhenti/crash, HANYA proses milik Sigita yang dihentikan — 0% risiko menyentuh aplikasi petugas!
pub struct ProcessJob {
    handle: HANDLE,
}

impl ProcessJob {
    pub fn create() -> Result<Self, String> {
        let handle = unsafe { CreateJobObjectW(null(), null()) };
        if handle == 0 {
            return Err("Gagal membuat Windows Job Object.".to_string());
        }

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            unsafe {
                CloseHandle(handle);
            }
            return Err("Gagal mengonfigurasi JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.".to_string());
        }

        Ok(Self { handle })
    }

    pub fn assign_process(&self, process_handle: HANDLE) -> bool {
        unsafe { AssignProcessToJobObject(self.handle, process_handle) != 0 }
    }

    /// Memverifikasi apakah sebuah PID benar-benar milik Job Object ini (tersedia sejak Windows Vista/7).
    pub fn contains_pid(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        unsafe {
            let hproc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if hproc == 0 {
                return false;
            }
            let mut in_job: BOOL = 0;
            let ok = IsProcessInJob(hproc, self.handle, &mut in_job) != 0;
            CloseHandle(hproc);
            ok && in_job != 0
        }
    }

    pub fn terminate(&self) {
        if self.handle != 0 {
            unsafe {
                TerminateJobObject(self.handle, 0);
            }
        }
    }
}

impl Drop for ProcessJob {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                TerminateJobObject(self.handle, 0);
                CloseHandle(self.handle);
            }
            self.handle = 0;
        }
    }
}

pub struct BrowserDisplay {
    job: Option<ProcessJob>,
    child: Option<Child>,
    browser_hwnd: HWND,
    active_url: String,
    active_browser: Option<PathBuf>,
    last_monitor: Option<MonitorInfo>,
    always_on_top: bool,
}

impl BrowserDisplay {
    pub fn new() -> Self {
        Self {
            job: None,
            child: None,
            browser_hwnd: 0,
            active_url: String::new(),
            active_browser: None,
            last_monitor: None,
            always_on_top: false,
        }
    }

    pub fn is_running(&mut self) -> bool {
        if self.browser_hwnd != 0 && unsafe { IsWindow(self.browser_hwnd) != 0 } {
            // Pastikan HWND tersebut memang masih milik Job kita
            if self.hwnd_belongs_to_us(self.browser_hwnd) {
                return true;
            }
            self.browser_hwnd = 0;
        }
        if let Some(ref mut child) = self.child {
            match child.try_wait() {
                Ok(None) => return true,
                _ => {
                    self.child = None;
                }
            }
        }
        // Cek apakah ada jendela milik Job Object kita yang masih aktif (Chromium kadang respawn proses UI)
        if let Some(hwnd) = self.find_owned_browser_window() {
            self.browser_hwnd = hwnd;
            return true;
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

        let job = ProcessJob::create()?;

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

        // Masukkan proses browser ke Job Object segera setelah dibuat
        let raw_handle = child.as_raw_handle() as HANDLE;
        let _ = job.assign_process(raw_handle);

        self.job = Some(job);
        self.child = Some(child);
        self.browser_hwnd = 0;
        self.active_url = url.to_string();
        self.active_browser = Some(browser_exe.to_path_buf());
        self.last_monitor = Some(monitor.clone());
        self.always_on_top = always_on_top;
        Ok(())
    }

    /// Menjaga posisi browser pada monitor target TANPA mencuri fokus dari layar utama petugas!
    /// Hanya memanggil `SetWindowPos(..., SWP_NOACTIVATE)` bila rect/style/z-order benar-benar berubah.
    pub fn enforce_monitor_bounds(&mut self, monitor: &MonitorInfo, always_on_top: bool) {
        self.last_monitor = Some(monitor.clone());
        self.always_on_top = always_on_top;

        if self.browser_hwnd == 0
            || unsafe { IsWindow(self.browser_hwnd) == 0 }
            || !self.hwnd_belongs_to_us(self.browser_hwnd)
        {
            self.browser_hwnd = self.find_owned_browser_window().unwrap_or(0);
        }

        if self.browser_hwnd != 0 {
            pin_hwnd_no_activate(self.browser_hwnd, monitor, always_on_top);
        }
    }

    fn hwnd_belongs_to_us(&self, hwnd: HWND) -> bool {
        let mut wpid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut wpid);
        }
        if wpid == 0 {
            return false;
        }
        if let Some(ref child) = self.child {
            if wpid == child.id() {
                return true;
            }
        }
        if let Some(ref job) = self.job {
            if job.contains_pid(wpid) {
                return true;
            }
        }
        false
    }

    /// Mencari jendela top-level yang 100% TERVERIFIKASI milik proses/Job Object Sigita.
    /// TIDAK PERNAH mengambil sembarang jendela baru milik aplikasi petugas!
    fn find_owned_browser_window(&self) -> Option<HWND> {
        let all = snapshot_visible_top_windows();
        for &hwnd in &all {
            if self.hwnd_belongs_to_us(hwnd) {
                return Some(hwnd);
            }
        }
        None
    }

    /// Menghentikan HANYA pohon proses browser di dalam Job Object milik Sigita.
    /// Tidak pernah menjalankan `taskkill` pada PID yang tidak terverifikasi!
    pub fn stop(&mut self) {
        if let Some(job) = self.job.take() {
            job.terminate();
            drop(job);
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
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

/// Memasang jendela secara borderless di monitor target TANPA `SW_RESTORE` (tidak pernah mencuri fokus!).
/// Jika jendela sudah berada di koordinat, style, dan z-order yang benar, fungsi ini menjadi no-op.
fn pin_hwnd_no_activate(hwnd: HWND, monitor: &MonitorInfo, always_on_top: bool) {
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let target_style = (style & !((WS_CAPTION | WS_THICKFRAME) as isize)) | (WS_POPUP as isize);
        let style_changed = target_style != style;
        if style_changed {
            SetWindowLongPtrW(hwnd, GWL_STYLE, target_style);
        }

        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let target_ex = ex_style | (WS_EX_TOOLWINDOW as isize);
        let ex_changed = target_ex != ex_style;
        if ex_changed {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, target_ex);
        }

        let is_topmost_now = (ex_style & (WS_EX_TOPMOST as isize)) != 0;
        let z_changed = is_topmost_now != always_on_top;

        let mut cur_rc: RECT = zeroed();
        let rect_ok = GetWindowRect(hwnd, &mut cur_rc) != 0;
        let rect_changed = !rect_ok
            || cur_rc.left != monitor.rect.left
            || cur_rc.top != monitor.rect.top
            || cur_rc.right != monitor.rect.right
            || cur_rc.bottom != monitor.rect.bottom;

        let is_minimized = IsIconic(hwnd) != 0;
        let is_visible = IsWindowVisible(hwnd) != 0;

        if !style_changed && !ex_changed && !z_changed && !rect_changed && !is_minimized && is_visible {
            return;
        }

        if is_minimized || !is_visible {
            // SW_SHOWNOACTIVATE memunculkan/restore window TANPA mengambil fokus keyboard petugas
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }

        let z = if always_on_top {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        let mut flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
        if style_changed || ex_changed {
            flags |= SWP_FRAMECHANGED;
        }

        SetWindowPos(
            hwnd,
            z,
            monitor.rect.left,
            monitor.rect.top,
            monitor.rect.width(),
            monitor.rect.height(),
            flags,
        );
    }
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let list = &mut *(lparam as *mut Vec<HWND>);
    if IsWindowVisible(hwnd) != 0 && GetWindowTextLengthW(hwnd) > 0 {
        list.push(hwnd);
    }
    1
}

fn snapshot_visible_top_windows() -> Vec<HWND> {
    let mut list = Vec::new();
    unsafe {
        EnumWindows(
            Some(enum_windows_proc),
            &mut list as *mut Vec<HWND> as LPARAM,
        );
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_object_tracks_only_assigned_process() {
        let job = ProcessJob::create().expect("Job Object harus berhasil dibuat di Windows");
        let my_pid = std::process::id();
        // Proses test kita sendiri BELUM di-assign ke job baru ini -> harus false!
        assert!(!job.contains_pid(my_pid));
        assert!(!job.contains_pid(0));
    }
}
