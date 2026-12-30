#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]

mod updater;

use std::ffi::{c_void, OsStr};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::mem::{size_of, transmute, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, FreeLibrary};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LoadLibraryW,
};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, HKEY,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE,
};
use windows_sys::Win32::System::Threading::OpenMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, MessageBoxW, PostMessageW, IDYES, MB_DEFBUTTON2, MB_ICONERROR,
    MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO,
};

include!(concat!(env!("OUT_DIR"), "/payload_meta.rs"));

static MODERN_DEFLATE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/modern.deflate"));
static LEGACY_DEFLATE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/legacy.deflate"));

const APP_ID: &str = "sigita-display";
const REG_RUN_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const REG_RUN_VALUE: &str = "SigitaDisplay";
const REG_UNINSTALL_PATH: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\SigitaDisplay";
const SINGLE_INSTANCE_MUTEX: &str = "Local\\SigitaDisplay_SingleInstance_Mutex_v1";
const MODERN_PIPE_NAME: &str = r"\\.\pipe\SigitaDisplayIpcV1";
const LEGACY_HOST_CLASS: &str = "SigitaDisplayLegacyHostWindow";
const LEGACY_WM_APP_QUIT: u32 = 0x8000 + 41;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;

/// Minimum Windows 10 build for Modern GPUI Kit + WebView2 (1809 = 17763).
const MIN_MODERN_WIN10_BUILD: u32 = 17763;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EngineChoice {
    Modern,
    Legacy,
}

#[derive(Debug, Clone, Copy)]
struct SystemProbe {
    os_major: u32,
    os_minor: u32,
    os_build: u32,
    has_webview2: bool,
    has_dx11_hardware: bool,
}

impl SystemProbe {
    fn select_engine(&self) -> EngineChoice {
        if self.os_major >= 10
            && self.os_build >= MIN_MODERN_WIN10_BUILD
            && self.has_webview2
            && self.has_dx11_hardware
        {
            EngineChoice::Modern
        } else {
            EngineChoice::Legacy
        }
    }
}

pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn config_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(|p| PathBuf::from(p).join("AppData").join("Roaming"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(APP_ID)
}

pub(crate) fn local_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(|p| PathBuf::from(p).join("AppData").join("Local"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(APP_ID)
}

pub(crate) fn engine_cache_dir() -> PathBuf {
    local_data_dir().join("bin")
}

#[repr(C)]
struct Osversioninfoexw {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
    w_service_pack_major: u16,
    w_service_pack_minor: u16,
    w_suite_mask: u16,
    w_product_type: u8,
    w_reserved: u8,
}

/// Membaca versi Windows sejati via `ntdll!RtlGetVersion` (tidak terpengaruh compatibility shim).
fn detect_windows_version() -> (u32, u32, u32) {
    unsafe {
        let ntdll_w = to_wide_null("ntdll.dll");
        let hmod = GetModuleHandleW(ntdll_w.as_ptr());
        if hmod == 0 {
            return (6, 1, 7601);
        }
        let proc = GetProcAddress(hmod, b"RtlGetVersion\0".as_ptr());
        let Some(func_ptr) = proc else {
            return (6, 1, 7601);
        };
        let rtl_get_version: unsafe extern "system" fn(*mut Osversioninfoexw) -> i32 =
            transmute(func_ptr);
        let mut info: Osversioninfoexw = zeroed();
        info.dw_os_version_info_size = size_of::<Osversioninfoexw>() as u32;
        if rtl_get_version(&mut info) == 0 {
            (
                info.dw_major_version,
                info.dw_minor_version,
                info.dw_build_number,
            )
        } else {
            (6, 1, 7601)
        }
    }
}

/// Mengecek apakah Microsoft Edge WebView2 Runtime sudah terpasang di mesin ini.
fn detect_webview2_runtime() -> bool {
    const GUID: &str = "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
    let paths: [(HKEY, String); 3] = [
        (
            HKEY_LOCAL_MACHINE,
            format!(r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{GUID}"),
        ),
        (
            HKEY_LOCAL_MACHINE,
            format!(r"SOFTWARE\Microsoft\EdgeUpdate\Clients\{GUID}"),
        ),
        (
            HKEY_CURRENT_USER,
            format!(r"Software\Microsoft\EdgeUpdate\Clients\{GUID}"),
        ),
    ];

    for (root, subkey) in &paths {
        let sub_w = to_wide_null(subkey);
        let mut hkey: HKEY = 0;
        if unsafe { RegOpenKeyExW(*root, sub_w.as_ptr(), 0, KEY_READ, &mut hkey) } == 0 {
            let val_w = to_wide_null("pv");
            let mut buf = [0u16; 64];
            let mut size = (buf.len() * 2) as u32;
            let ok = unsafe {
                RegQueryValueExW(
                    hkey,
                    val_w.as_ptr(),
                    null_mut(),
                    null_mut(),
                    buf.as_mut_ptr() as *mut u8,
                    &mut size,
                ) == 0
            };
            unsafe {
                RegCloseKey(hkey);
            }
            if ok && size > 2 {
                let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                let ver = String::from_utf16_lossy(&buf[..end]).trim().to_string();
                if !ver.is_empty() && ver != "0.0.0.0" {
                    return true;
                }
            }
        }
    }
    false
}

/// Mengecek secara dinamis apakah GPU mendukung DirectX 11 (syarat GPUI Kit).
/// Memakai `LoadLibraryW("d3d11.dll")` dinamis agar binary launcher bebas import `d3d11.dll` di Win 7!
fn detect_dx11_hardware() -> bool {
    type FnD3D11CreateDevice = unsafe extern "system" fn(
        p_adapter: *mut c_void,
        driver_type: u32,
        software: isize,
        flags: u32,
        p_feature_levels: *const u32,
        feature_levels: u32,
        sdk_version: u32,
        pp_device: *mut *mut c_void,
        p_feature_level: *mut u32,
        pp_immediate_context: *mut *mut c_void,
    ) -> i32;

    const D3D_DRIVER_TYPE_HARDWARE: u32 = 1;
    const D3D_FEATURE_LEVEL_11_0: u32 = 0xb000;
    const D3D11_SDK_VERSION: u32 = 7;

    unsafe {
        let dll_w = to_wide_null("d3d11.dll");
        let hmod = LoadLibraryW(dll_w.as_ptr());
        if hmod == 0 {
            return false;
        }
        let proc = GetProcAddress(hmod, b"D3D11CreateDevice\0".as_ptr());
        let supported = if let Some(func_ptr) = proc {
            let create_dev: FnD3D11CreateDevice = transmute(func_ptr);
            let levels = [D3D_FEATURE_LEVEL_11_0];
            let mut out_level: u32 = 0;
            let hr = create_dev(
                null_mut(),
                D3D_DRIVER_TYPE_HARDWARE,
                0,
                0,
                levels.as_ptr(),
                levels.len() as u32,
                D3D11_SDK_VERSION,
                null_mut(),
                &mut out_level,
                null_mut(),
            );
            hr >= 0 && out_level >= D3D_FEATURE_LEVEL_11_0
        } else {
            false
        };
        FreeLibrary(hmod);
        supported
    }
}

fn probe_system() -> SystemProbe {
    let (os_major, os_minor, os_build) = detect_windows_version();
    let has_webview2 = if os_major >= 10 && os_build >= MIN_MODERN_WIN10_BUILD {
        detect_webview2_runtime()
    } else {
        false
    };
    let has_dx11_hardware = if has_webview2 {
        detect_dx11_hardware()
    } else {
        false
    };

    SystemProbe {
        os_major,
        os_minor,
        os_build,
        has_webview2,
        has_dx11_hardware,
    }
}

fn ensure_engine_extracted(choice: EngineChoice) -> Result<PathBuf, String> {
    let bin_dir = engine_cache_dir();
    fs::create_dir_all(&bin_dir)
        .map_err(|e| format!("Gagal membuat folder runtime {}: {e}", bin_dir.display()))?;

    let (tag, hash, expected_len, compressed) = match choice {
        EngineChoice::Modern => (
            "modern",
            MODERN_HASH,
            MODERN_UNCOMPRESSED_LEN,
            MODERN_DEFLATE,
        ),
        EngineChoice::Legacy => (
            "legacy",
            LEGACY_HASH,
            LEGACY_UNCOMPRESSED_LEN,
            LEGACY_DEFLATE,
        ),
    };

    let filename = format!("sigita-engine-{tag}-{hash:016x}.exe");
    let target = bin_dir.join(&filename);

    // Jika sudah terekstrak sebelumnya dengan ukuran persis sama -> langsung pakai (0ms)
    if let Ok(meta) = fs::metadata(&target) {
        if meta.len() as usize == expected_len {
            return Ok(target);
        }
    }

    // Bersihkan cache engine versi lama di folder bin/ bila tidak terkunci
    if let Ok(entries) = fs::read_dir(&bin_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p != target {
                let _ = fs::remove_file(p);
            }
        }
    }

    let raw = miniz_oxide::inflate::decompress_to_vec(compressed)
        .map_err(|e| format!("Gagal mengekstrak engine {tag}: {e:?}"))?;
    if raw.len() != expected_len {
        return Err(format!(
            "Ukuran engine {tag} tidak cocok (ekspektasi {expected_len}, hasil {})",
            raw.len()
        ));
    }

    let tmp = bin_dir.join(format!("{filename}.{}.tmp", std::process::id()));
    fs::write(&tmp, &raw).map_err(|e| format!("Gagal menulis file engine: {e}"))?;
    if fs::rename(&tmp, &target).is_err() {
        // Jika instance lain baru saja menyelesaikan ekstraksi secara paralel, cek target lagi
        let _ = fs::remove_file(&tmp);
        if fs::metadata(&target)
            .map(|m| m.len() as usize == expected_len)
            .unwrap_or(false)
        {
            return Ok(target);
        }
        return Err("Gagal memindahkan file engine ke folder lokal.".to_string());
    }

    Ok(target)
}

pub(crate) fn is_host_running() -> bool {
    let name = to_wide_null(SINGLE_INSTANCE_MUTEX);
    let h = unsafe { OpenMutexW(SYNCHRONIZE_ACCESS, 0, name.as_ptr()) };
    if h != 0 {
        unsafe {
            CloseHandle(h);
        }
        true
    } else {
        false
    }
}

pub(crate) fn signal_any_running_host_quit() {
    // 1. Sinyal untuk Modern Engine (Named Pipe JSON)
    let pipe_w = to_wide_null(MODERN_PIPE_NAME);
    if unsafe { WaitNamedPipeW(pipe_w.as_ptr(), 400) } != 0 {
        if let Ok(mut f) = OpenOptions::new()
            .read(true)
            .write(true)
            .open(MODERN_PIPE_NAME)
        {
            let _ = f.write_all(br#"{"cmd":"quit"}"#);
            let _ = f.flush();
        }
    }

    // 2. Sinyal untuk Legacy Engine (Win32 Message)
    let class_w = to_wide_null(LEGACY_HOST_CLASS);
    unsafe {
        let hwnd = FindWindowW(class_w.as_ptr(), null());
        if hwnd != 0 {
            PostMessageW(hwnd, LEGACY_WM_APP_QUIT, 0, 0);
        }
    }
}

/// Clean Self-Uninstall langsung dari Universal Launcher (100% bebas UAC di Win 7 / 10 / 11).
fn run_universal_uninstall(confirmed: bool) {
    if !confirmed {
        let title = to_wide_null("Uninstall Sigita Display");
        let msg = to_wide_null(
            "Anda yakin ingin menghapus Sigita Display secara permanen?\n\n\
             • Menghentikan layar antrian & ikon System Tray\n\
             • Menghapus auto-start saat boot Windows\n\
             • Menghapus seluruh konfigurasi, cache runtime/WebView2, dan log\n\
             • Menghapus file aplikasi sigita-display.exe\n\n\
             (Proses ini 100% bebas UAC / tidak memerlukan Admin.)",
        );
        let choice = unsafe {
            MessageBoxW(
                0,
                msg.as_ptr(),
                title.as_ptr(),
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
            )
        };
        if choice != IDYES {
            return;
        }
    }

    // 1. Hentikan engine (Modern maupun Legacy) yang sedang berjalan
    signal_any_running_host_quit();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !is_host_running() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    std::thread::sleep(Duration::from_millis(500));

    // 2. Hapus HKCU Run & HKCU Uninstall
    let run_sub = to_wide_null(REG_RUN_PATH);
    let mut hkey: HKEY = 0;
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, run_sub.as_ptr(), 0, KEY_WRITE, &mut hkey) } == 0
    {
        let val_w = to_wide_null(REG_RUN_VALUE);
        unsafe {
            RegDeleteValueW(hkey, val_w.as_ptr());
            RegCloseKey(hkey);
        }
    }
    let uninst_sub = to_wide_null(REG_UNINSTALL_PATH);
    unsafe {
        RegDeleteTreeW(HKEY_CURRENT_USER, uninst_sub.as_ptr());
    }

    // 3. Hapus %APPDATA%\sigita-display & %LOCALAPPDATA%\sigita-display (termasuk cache bin/)
    for dir in [config_dir(), local_data_dir()] {
        for _ in 0..10 {
            if !dir.exists() {
                break;
            }
            if fs::remove_dir_all(&dir).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    // 4. Self-delete sigita-display.exe memakai ping localhost (kompatibel Win 7/10/11)
    if let Ok(exe_path) = std::env::current_exe() {
        let escaped = exe_path.to_string_lossy().replace('"', "");
        let script = format!("ping 127.0.0.1 -n 3 >nul & del /f /q \"{escaped}\" >nul 2>&1");
        let _ = Command::new("cmd.exe")
            .args(["/C", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }

    let title = to_wide_null("Sigita Display — Uninstall Selesai");
    let msg = to_wide_null(
        "Sigita Display telah dihapus bersih dari komputer Anda (termasuk auto-start, cache, dan konfigurasi).",
    );
    unsafe {
        MessageBoxW(0, msg.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION);
    }
}

fn show_error(msg: &str) {
    let t = to_wide_null("Sigita Display — Gagal Memulai");
    let b = to_wide_null(msg);
    unsafe {
        MessageBoxW(0, b.as_ptr(), t.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--uninstall") {
        let confirmed = args.iter().any(|a| a == "--confirmed");
        run_universal_uninstall(confirmed);
        return;
    }

    if args.iter().any(|a| a == "--check-update") {
        updater::run_manual_check_update();
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--swap-update") {
        if let Some(target) = args.get(pos + 1) {
            let expected_sha = args.get(pos + 2).map(|s| s.as_str());
            updater::run_swap_update(std::path::Path::new(target), expected_sha);
        }
        return;
    }

    if let Ok(self_exe) = std::env::current_exe() {
        updater::cleanup_stale_update_artifacts(&self_exe);
    }

    let probe = probe_system();
    let choice = if args.iter().any(|a| a == "--force-legacy") {
        EngineChoice::Legacy
    } else if args.iter().any(|a| a == "--force-modern") {
        EngineChoice::Modern
    } else {
        probe.select_engine()
    };

    if args.iter().any(|a| a == "--diagnose") {
        let mode_str = match choice {
            EngineChoice::Modern => "Modern Engine (GPUI Kit + Embedded WebView2)",
            EngineChoice::Legacy => "Legacy Engine (Native Win32 + Chrome/Edge Kiosk)",
        };
        let info = format!(
            "Deteksi Sistem Sigita Display:\n\n\
             • Windows Version : {}.{}.{} \n\
             • WebView2 Runtime: {}\n\
             • DirectX 11 GPU  : {}\n\n\
             Engine Terpilih:\n{}",
            probe.os_major,
            probe.os_minor,
            probe.os_build,
            if probe.has_webview2 { "Terpasang" } else { "Tidak terdeteksi" },
            if probe.has_dx11_hardware { "Didukung" } else { "Tidak didukung" },
            mode_str
        );
        let t = to_wide_null("Diagnostik — Sigita Display");
        let b = to_wide_null(&info);
        unsafe {
            MessageBoxW(0, b.as_ptr(), t.as_ptr(), MB_OK | MB_ICONINFORMATION);
        }
        return;
    }

    let engine_exe = match ensure_engine_extracted(choice) {
        Ok(p) => p,
        Err(e) => {
            show_error(&e);
            return;
        }
    };

    let launcher_exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let forwarded_args: Vec<&String> = args
        .iter()
        .filter(|a| *a != "--force-legacy" && *a != "--force-modern")
        .collect();

    let mut cmd = Command::new(&engine_exe);
    cmd.args(forwarded_args);
    if !launcher_exe.is_empty() {
        cmd.env("SIGITA_LAUNCHER_EXE", &launcher_exe);
    }

    if let Err(e) = cmd.spawn() {
        // Jika Modern engine gagal start (misal DLL runtime bermasalah), otomatis fallback ke Legacy!
        if choice == EngineChoice::Modern {
            if let Ok(legacy_exe) = ensure_engine_extracted(EngineChoice::Legacy) {
                let mut fb = Command::new(&legacy_exe);
                fb.args(
                    args.iter()
                        .filter(|a| *a != "--force-legacy" && *a != "--force-modern"),
                );
                if !launcher_exe.is_empty() {
                    fb.env("SIGITA_LAUNCHER_EXE", &launcher_exe);
                }
                if fb.spawn().is_ok() {
                    return;
                }
            }
        }
        show_error(&format!("Gagal menjalankan engine Sigita Display: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_legacy_for_win7_and_early_win10() {
        let win7 = SystemProbe {
            os_major: 6,
            os_minor: 1,
            os_build: 7601,
            has_webview2: false,
            has_dx11_hardware: true,
        };
        assert_eq!(win7.select_engine(), EngineChoice::Legacy);

        let win10_1507 = SystemProbe {
            os_major: 10,
            os_minor: 0,
            os_build: 10240,
            has_webview2: true,
            has_dx11_hardware: true,
        };
        assert_eq!(win10_1507.select_engine(), EngineChoice::Legacy);
    }

    #[test]
    fn chooses_legacy_when_webview2_or_dx11_missing() {
        let no_wv2 = SystemProbe {
            os_major: 10,
            os_minor: 0,
            os_build: 19045,
            has_webview2: false,
            has_dx11_hardware: true,
        };
        assert_eq!(no_wv2.select_engine(), EngineChoice::Legacy);

        let no_dx11 = SystemProbe {
            os_major: 10,
            os_minor: 0,
            os_build: 22631,
            has_webview2: true,
            has_dx11_hardware: false,
        };
        assert_eq!(no_dx11.select_engine(), EngineChoice::Legacy);
    }

    #[test]
    fn chooses_modern_for_win10_1809_plus_and_win11_ready() {
        let win10_22h2 = SystemProbe {
            os_major: 10,
            os_minor: 0,
            os_build: 19045,
            has_webview2: true,
            has_dx11_hardware: true,
        };
        assert_eq!(win10_22h2.select_engine(), EngineChoice::Modern);

        let win11 = SystemProbe {
            os_major: 10,
            os_minor: 0,
            os_build: 26100,
            has_webview2: true,
            has_dx11_hardware: true,
        };
        assert_eq!(win11.select_engine(), EngineChoice::Modern);
    }
}
