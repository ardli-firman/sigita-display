use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::mem::{size_of, zeroed};
use std::path::{Path, PathBuf};
use std::ptr::null;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, BOOL, HANDLE, HWND, LPARAM, RECT, STILL_ACTIVE,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetExitCodeProcess, OpenProcess, ResumeThread, TerminateProcess,
    CREATE_SUSPENDED, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowThreadProcessId,
    IsIconic, IsWindow, IsWindowVisible, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE,
    GWL_STYLE, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE, WS_CAPTION, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP, WS_THICKFRAME,
};

use crate::autostart::to_wide_null;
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
/// Memvalidasi header Windows PE (`MZ` + `PE\0\0`) sekaligus sehingga file rusak/dummy juga tertolak saat standby!
pub fn detect_browser(custom_path: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = custom_path {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            // Jika user mengatur path browser kustom, WAJIB valid sebagai PE executable (jangan diam-diam fallback)
            return if is_valid_pe_executable(&path) {
                Some(path)
            } else {
                None
            };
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
        if is_valid_pe_executable(&path) {
            return Some(path);
        }
    }
    None
}

/// Wrapper aman Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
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

    pub fn assign_process(&self, process_handle: HANDLE) -> Result<(), String> {
        let ok = unsafe { AssignProcessToJobObject(self.handle, process_handle) };
        if ok != 0 {
            Ok(())
        } else {
            let err = unsafe { GetLastError() };
            Err(format!("AssignProcessToJobObject gagal (Windows error {err})."))
        }
    }

    /// Memverifikasi apakah sebuah PID benar-benar berada dalam Job Object ini.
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

/// Menjalankan proses dalam keadaan `CREATE_SUSPENDED`, memasukkannya ke Job Object secara wajib,
/// lalu memanggil `ResumeThread` sehingga 0% race window dan seluruh child process Chromium
/// otomatis mewarisi Job Object sejak instruksi CPU pertama!
/// Memvalidasi secara cepat bahwa file memiliki header Windows PE valid (`MZ` + `PE\0\0`)
/// sebelum memanggil `CreateProcessW` agar Windows tidak memunculkan dialog modal
/// "This app can't run on your PC" yang memblokir thread UI!
pub fn is_valid_pe_executable(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut dos = [0u8; 64];
    if f.read_exact(&mut dos).is_err() {
        return false;
    }
    if &dos[0..2] != b"MZ" {
        return false;
    }
    let pe_offset = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]) as u64;
    if pe_offset < 64 || pe_offset > 1024 * 1024 {
        return false;
    }
    if f.seek(SeekFrom::Start(pe_offset)).is_err() {
        return false;
    }
    let mut pe_sig = [0u8; 4];
    f.read_exact(&mut pe_sig).is_ok() && &pe_sig == b"PE\0\0"
}

fn spawn_process_in_job(
    exe: &Path,
    args: &[String],
    job: &ProcessJob,
) -> Result<(HANDLE, u32), String> {
    if !is_valid_pe_executable(exe) {
        return Err(format!(
            "File browser {} bukan executable Windows (PE) yang valid.",
            exe.display()
        ));
    }

    let cmdline = build_windows_command_line(exe, args);
    let mut cmd_w = to_wide_null(&cmdline);

    let mut si: STARTUPINFOW = unsafe { zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };

    let ok = unsafe {
        CreateProcessW(
            null(),
            cmd_w.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_SUSPENDED,
            null(),
            null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(format!(
            "CreateProcessW gagal untuk {} (Windows error {err}).",
            exe.display()
        ));
    }

    // WAJIB berhasil assign sebelum thread utama dijalankan!
    if let Err(e) = job.assign_process(pi.hProcess) {
        unsafe {
            TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
        }
        return Err(format!(
            "Proses browser dibatalkan karena gagal masuk isolasi Job Object: {e}"
        ));
    }

    let resumed = unsafe { ResumeThread(pi.hThread) };
    unsafe {
        CloseHandle(pi.hThread);
    }
    if resumed == u32::MAX {
        let err = unsafe { GetLastError() };
        unsafe {
            TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hProcess);
        }
        return Err(format!("ResumeThread gagal (Windows error {err})."));
    }

    Ok((pi.hProcess, pi.dwProcessId))
}

fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

fn build_windows_command_line(exe: &Path, args: &[String]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(quote_win_arg(&exe.to_string_lossy()));
    for a in args {
        parts.push(quote_win_arg(a));
    }
    parts.join(" ")
}

fn chromium_scale_factor_arg(zoom_percent: u32, monitor_dpi: u32) -> Option<String> {
    let clamped = config::clamp_display_zoom_percent(zoom_percent);
    if clamped == config::DEFAULT_DISPLAY_ZOOM_PERCENT {
        return None;
    }
    let dpi_ratio = if monitor_dpi == 0 {
        1.0
    } else {
        (monitor_dpi as f64) / 96.0
    };
    let factor = (dpi_ratio * (clamped as f64) / 100.0).clamp(0.25, 4.0);
    Some(format!("--force-device-scale-factor={factor:.2}"))
}

pub struct BrowserDisplay {
    job: Option<ProcessJob>,
    process_handle: HANDLE,
    process_pid: u32,
    browser_hwnd: HWND,
    window_ever_seen: bool,
    active_url: String,
    active_browser: Option<PathBuf>,
    last_monitor: Option<MonitorInfo>,
    always_on_top: bool,
    active_zoom_percent: u32,
}

impl BrowserDisplay {
    pub fn new() -> Self {
        Self {
            job: None,
            process_handle: 0,
            process_pid: 0,
            browser_hwnd: 0,
            window_ever_seen: false,
            active_url: String::new(),
            active_browser: None,
            last_monitor: None,
            always_on_top: false,
            active_zoom_percent: config::DEFAULT_DISPLAY_ZOOM_PERCENT,
        }
    }

    pub fn is_running(&mut self) -> bool {
        if self.browser_hwnd != 0 && unsafe { IsWindow(self.browser_hwnd) != 0 } {
            if self.hwnd_belongs_to_us(self.browser_hwnd) {
                self.window_ever_seen = true;
                return true;
            }
            self.browser_hwnd = 0;
        }

        if let Some(hwnd) = self.find_owned_browser_window() {
            self.browser_hwnd = hwnd;
            self.window_ever_seen = true;
            return true;
        }

        if self.process_handle != 0 {
            let mut exit_code: u32 = 0;
            let ok = unsafe { GetExitCodeProcess(self.process_handle, &mut exit_code) != 0 };
            if ok && exit_code == STILL_ACTIVE as u32 {
                return true;
            }
            unsafe {
                CloseHandle(self.process_handle);
            }
            self.process_handle = 0;
            self.process_pid = 0;
        }

        false
    }

    /// Mendeteksi kondisi saat jendela browser yang sebelumnya sudah tampil kini telah ditutup
    /// oleh user (mis. Alt+F4), walaupun proses background Chromium masih sempat hidup sesaat.
    pub fn window_closed_by_user(&mut self) -> bool {
        if !self.window_ever_seen {
            return false;
        }
        if self.browser_hwnd != 0
            && unsafe { IsWindow(self.browser_hwnd) != 0 }
            && unsafe { IsWindowVisible(self.browser_hwnd) != 0 }
            && self.hwnd_belongs_to_us(self.browser_hwnd)
        {
            return false;
        }
        if let Some(hwnd) = self.find_owned_browser_window() {
            self.browser_hwnd = hwnd;
            return false;
        }
        self.browser_hwnd = 0;
        true
    }

    pub fn current_url(&self) -> &str {
        &self.active_url
    }

    pub fn current_zoom_percent(&self) -> u32 {
        self.active_zoom_percent
    }

    pub fn launch(
        &mut self,
        browser_exe: &Path,
        url: &str,
        monitor: &MonitorInfo,
        always_on_top: bool,
        zoom_percent: u32,
    ) -> Result<(), String> {
        self.stop();
        let _ = config::ensure_app_dirs();
        let profile_dir = config::browser_profile_dir();

        let job = ProcessJob::create()?;
        let clamped_zoom = config::clamp_display_zoom_percent(zoom_percent);

        let mut args = vec![
            "--kiosk".to_string(),
            format!("--app={url}"),
            format!("--user-data-dir={}", profile_dir.to_string_lossy()),
            format!("--window-position={},{}", monitor.rect.left, monitor.rect.top),
            format!(
                "--window-size={},{}",
                monitor.rect.width(),
                monitor.rect.height()
            ),
            "--autoplay-policy=no-user-gesture-required".to_string(),
            "--no-first-run".to_string(),
            "--no-default-browser-check".to_string(),
            "--disable-infobars".to_string(),
            "--disable-session-crashed-bubble".to_string(),
            "--disable-background-timer-throttling".to_string(),
            "--disable-renderer-backgrounding".to_string(),
            "--disable-features=TranslateUI".to_string(),
        ];
        if let Some(scale_arg) = chromium_scale_factor_arg(clamped_zoom, monitor.dpi) {
            args.push(scale_arg);
        }

        let (proc_handle, proc_pid) = spawn_process_in_job(browser_exe, &args, &job)?;

        self.job = Some(job);
        self.process_handle = proc_handle;
        self.process_pid = proc_pid;
        self.browser_hwnd = 0;
        self.window_ever_seen = false;
        self.active_url = url.to_string();
        self.active_browser = Some(browser_exe.to_path_buf());
        self.last_monitor = Some(monitor.clone());
        self.always_on_top = always_on_top;
        self.active_zoom_percent = clamped_zoom;
        Ok(())
    }

    /// Menjaga posisi browser pada monitor target TANPA mencuri fokus dari layar utama petugas!
    pub fn enforce_monitor_bounds(
        &mut self,
        monitor: &MonitorInfo,
        always_on_top: bool,
        force_reassert_zorder: bool,
    ) {
        self.last_monitor = Some(monitor.clone());
        self.always_on_top = always_on_top;

        if self.browser_hwnd == 0
            || unsafe { IsWindow(self.browser_hwnd) == 0 }
            || !self.hwnd_belongs_to_us(self.browser_hwnd)
        {
            self.browser_hwnd = self.find_owned_browser_window().unwrap_or(0);
        }

        if self.browser_hwnd != 0 {
            self.window_ever_seen = true;
            pin_hwnd_no_activate(
                self.browser_hwnd,
                monitor,
                always_on_top,
                force_reassert_zorder,
            );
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
        if self.process_pid != 0 && wpid == self.process_pid {
            return true;
        }
        if let Some(ref job) = self.job {
            if job.contains_pid(wpid) {
                return true;
            }
        }
        false
    }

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
    pub fn stop(&mut self) {
        if let Some(job) = self.job.take() {
            job.terminate();
            drop(job);
        }
        if self.process_handle != 0 {
            unsafe {
                TerminateProcess(self.process_handle, 0);
                CloseHandle(self.process_handle);
            }
            self.process_handle = 0;
        }
        self.process_pid = 0;
        self.browser_hwnd = 0;
        self.window_ever_seen = false;
        self.last_monitor = None;
    }
}

impl Drop for BrowserDisplay {
    fn drop(&mut self) {
        apply_prevent_sleep(false);
        self.stop();
    }
}

fn pin_hwnd_no_activate(
    hwnd: HWND,
    monitor: &MonitorInfo,
    always_on_top: bool,
    force_reassert_zorder: bool,
) {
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

        if !style_changed && !ex_changed && !z_changed && !rect_changed && !is_minimized && is_visible
        {
            if always_on_top && force_reassert_zorder {
                // Tegaskan ulang posisi HWND_TOPMOST tanpa mencuri fokus agar Taskbar/popup tidak menimpa
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            return;
        }

        if is_minimized || !is_visible {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }

        if !always_on_top && is_topmost_now {
            SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }

        let z = if always_on_top {
            HWND_TOPMOST
        } else {
            HWND_TOP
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
        assert!(!job.contains_pid(my_pid));
        assert!(!job.contains_pid(0));
    }

    #[test]
    fn suspended_spawn_assigns_process_to_job_before_resume() {
        let job = ProcessJob::create().expect("Job Object harus berhasil dibuat");
        let cmd = Path::new(r"C:\Windows\System32\cmd.exe");
        let args = vec!["/C".to_string(), "ping 127.0.0.1 -n 3 >nul".to_string()];
        let (handle, pid) = spawn_process_in_job(cmd, &args, &job)
            .expect("spawn_process_in_job harus berhasil");
        assert!(job.contains_pid(pid));
        job.terminate();
        unsafe {
            CloseHandle(handle);
        }
    }

    #[test]
    fn command_line_quoting_handles_spaces() {
        let line = build_windows_command_line(
            Path::new(r"C:\Program Files\Google\Chrome\chrome.exe"),
            &[
                "--kiosk".to_string(),
                r"--user-data-dir=C:\Users\Test User\AppData\Local\sigita".to_string(),
            ],
        );
        assert!(line.starts_with(r#""C:\Program Files\Google\Chrome\chrome.exe" --kiosk "#));
        assert!(line.contains(r#""--user-data-dir=C:\Users\Test User\AppData\Local\sigita""#));
    }

    #[test]
    fn dummy_non_pe_browser_fails_fast_with_error() {
        let tmp = std::env::temp_dir().join(format!("sigita_bad_pe_{}.exe", std::process::id()));
        std::fs::write(&tmp, b"NOT A VALID PE EXECUTABLE").unwrap();
        // detect_browser juga WAJIB menolak file non-PE saat standby!
        assert!(detect_browser(Some(&tmp.to_string_lossy())).is_none());
        let job = ProcessJob::create().unwrap();
        let res = spawn_process_in_job(&tmp, &[], &job);
        let _ = std::fs::remove_file(&tmp);
        assert!(res.is_err(), "File non-PE wajib gagal di spawn_process_in_job");
    }

    #[test]
    fn browser_window_closed_detection_distinguishes_unseen_vs_closed() {
        let mut bd = BrowserDisplay::new();
        // Belum pernah tampil -> tidak dianggap ditutup user (sedang startup)
        assert!(!bd.window_closed_by_user());
        // Setelah pernah terlihat lalu HWND sudah tidak ada -> terdeteksi ditutup user
        bd.window_ever_seen = true;
        bd.browser_hwnd = 0;
        assert!(bd.window_closed_by_user());
        bd.stop();
        assert!(!bd.window_ever_seen);
        assert!(!bd.window_closed_by_user());
    }

    #[test]
    fn chromium_scale_factor_arg_handles_default_dpi_and_bounds() {
        assert_eq!(chromium_scale_factor_arg(100, 96), None);
        assert_eq!(
            chromium_scale_factor_arg(80, 96).as_deref(),
            Some("--force-device-scale-factor=0.80")
        );
        assert_eq!(
            chromium_scale_factor_arg(80, 144).as_deref(),
            Some("--force-device-scale-factor=1.20")
        );
        assert_eq!(
            chromium_scale_factor_arg(10, 96).as_deref(),
            Some("--force-device-scale-factor=0.50")
        );
        assert_eq!(
            chromium_scale_factor_arg(999, 96).as_deref(),
            Some("--force-device-scale-factor=2.00")
        );
        assert_eq!(
            chromium_scale_factor_arg(80, 0).as_deref(),
            Some("--force-device-scale-factor=0.80")
        );
        assert_eq!(
            chromium_scale_factor_arg(200, 288).as_deref(),
            Some("--force-device-scale-factor=4.00")
        );
    }
}
