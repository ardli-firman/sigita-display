use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows_sys::Win32::System::Threading::{CreateMutexW, OpenMutexW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, MessageBoxW, PostMessageW, IDYES, MB_DEFBUTTON2, MB_ICONINFORMATION,
    MB_ICONQUESTION, MB_OK, MB_YESNO,
};

use crate::config;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;

pub fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    pub fn acquire() -> Option<Self> {
        let name = to_wide_null(config::SINGLE_INSTANCE_MUTEX);
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        if handle == 0 {
            return None;
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            return None;
        }
        Some(Self { handle })
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

pub fn is_host_running() -> bool {
    let name = to_wide_null(config::SINGLE_INSTANCE_MUTEX);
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

pub fn signal_running_host(msg: u32) -> bool {
    let class_w = to_wide_null(config::HOST_WND_CLASS);
    let hwnd = unsafe { FindWindowW(class_w.as_ptr(), null()) };
    if hwnd != 0 {
        unsafe {
            PostMessageW(hwnd, msg, 0, 0);
        }
        true
    } else {
        false
    }
}

fn current_exe_str() -> Result<String, String> {
    if let Ok(launcher) = std::env::var("SIGITA_LAUNCHER_EXE") {
        let trimmed = launcher.trim();
        if !trimmed.is_empty() && PathBuf::from(trimmed).exists() {
            return Ok(trimmed.to_string());
        }
    }
    std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .map_err(|e| format!("Gagal membaca lokasi .exe: {e}"))
}

fn reg_set_sz(hkey: HKEY, name: &str, value: &str) -> Result<(), String> {
    let name_w = to_wide_null(name);
    let val_w = to_wide_null(value);
    let status = unsafe {
        RegSetValueExW(
            hkey,
            name_w.as_ptr(),
            0,
            REG_SZ,
            val_w.as_ptr() as *const u8,
            (val_w.len() * 2) as u32,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("RegSetValueExW '{name}' gagal (code {status})"))
    }
}

fn reg_set_dword(hkey: HKEY, name: &str, value: u32) -> Result<(), String> {
    let name_w = to_wide_null(name);
    let bytes = value.to_le_bytes();
    let status = unsafe {
        RegSetValueExW(
            hkey,
            name_w.as_ptr(),
            0,
            REG_DWORD,
            bytes.as_ptr(),
            bytes.len() as u32,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("RegSetValueExW DWORD '{name}' gagal (code {status})"))
    }
}

/// Auto-start per-user di HKCU\...\Run (100% bebas UAC di Win7 / Win10 / Win11).
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let subkey = to_wide_null(config::REG_RUN_PATH);
    let mut hkey: HKEY = 0;
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            null(),
            &mut hkey,
            null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("Gagal membuka HKCU Run (code {status})"));
    }

    let res = if enabled {
        let exe = current_exe_str()?;
        let cmd = format!("\"{exe}\" --autostart");
        reg_set_sz(hkey, config::REG_RUN_VALUE, &cmd)
    } else {
        let name_w = to_wide_null(config::REG_RUN_VALUE);
        let st = unsafe { RegDeleteValueW(hkey, name_w.as_ptr()) };
        if st == ERROR_SUCCESS || st == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!("Gagal menghapus HKCU Run (code {st})"))
        }
    };

    unsafe {
        RegCloseKey(hkey);
    }
    res
}

pub fn is_autostart_enabled() -> bool {
    let subkey = to_wide_null(config::REG_RUN_PATH);
    let mut hkey: HKEY = 0;
    let st = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if st != ERROR_SUCCESS {
        return false;
    }
    let name_w = to_wide_null(config::REG_RUN_VALUE);
    let mut size: u32 = 0;
    let ok = unsafe {
        RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut size,
        ) == ERROR_SUCCESS
            && size > 0
    };
    unsafe {
        RegCloseKey(hkey);
    }
    ok
}

/// Daftarkan di Control Panel / Installed Apps per-user (HKCU, ZERO UAC).
pub fn register_installed_app() -> Result<(), String> {
    let exe = current_exe_str()?;
    let install_dir = PathBuf::from(&exe)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let subkey = to_wide_null(config::REG_UNINSTALL_PATH);
    let mut hkey: HKEY = 0;
    let st = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            null(),
            &mut hkey,
            null_mut(),
        )
    };
    if st != ERROR_SUCCESS {
        return Err(format!("Gagal membuka HKCU Uninstall (code {st})"));
    }

    let res = (|| -> Result<(), String> {
        reg_set_sz(hkey, "DisplayName", "Sigita Display")?;
        reg_set_sz(hkey, "DisplayVersion", config::APP_VERSION)?;
        reg_set_sz(hkey, "Publisher", "Sigita")?;
        reg_set_sz(hkey, "DisplayIcon", &format!("\"{exe}\",0"))?;
        reg_set_sz(hkey, "InstallLocation", &install_dir)?;
        reg_set_sz(hkey, "UninstallString", &format!("\"{exe}\" --uninstall"))?;
        reg_set_sz(
            hkey,
            "QuietUninstallString",
            &format!("\"{exe}\" --uninstall --confirmed"),
        )?;
        reg_set_dword(hkey, "NoModify", 1)?;
        reg_set_dword(hkey, "NoRepair", 1)?;
        let size_kb = fs::metadata(&exe)
            .map(|m| (m.len() / 1024).max(1) as u32)
            .unwrap_or(1024);
        reg_set_dword(hkey, "EstimatedSize", size_kb)?;
        Ok(())
    })();

    unsafe {
        RegCloseKey(hkey);
    }
    res
}

pub fn unregister_installed_app() {
    let subkey = to_wide_null(config::REG_UNINSTALL_PATH);
    unsafe {
        RegDeleteTreeW(HKEY_CURRENT_USER, subkey.as_ptr());
    }
}

/// Clean Self-Uninstall 100% bebas UAC (jalan di Windows 7 SP1, Windows 10, Windows 11).
pub fn run_uninstall(confirmed: bool) {
    if !confirmed {
        let title = to_wide_null("Uninstall Sigita Display");
        let msg = to_wide_null(
            "Anda yakin ingin menghapus Sigita Display secara permanen?\n\n\
             • Menghentikan layar antrian & System Tray\n\
             • Menghapus auto-start Windows (HKCU)\n\
             • Menghapus konfigurasi & profil browser terisolasi\n\
             • Menghapus file sigita-display-legacy.exe\n\n\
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

    // 1. Minta host berhenti agar profil & .exe tidak terkunci
    signal_running_host(config::WM_APP_QUIT);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !is_host_running() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    std::thread::sleep(Duration::from_millis(400));

    // 2. Bersihkan Registry HKCU
    let _ = set_autostart(false);
    unregister_installed_app();

    // 3. Hapus folder data per-user
    for dir in [config::config_dir(), config::local_data_dir()] {
        for _ in 0..8 {
            if !dir.exists() {
                break;
            }
            if fs::remove_dir_all(&dir).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    // 4. Self-delete .exe memakai ping localhost (kompatibel Win7 Home/Pro yang kadang tanpa timeout.exe!)
    if let Ok(exe_path) = current_exe_str() {
        let escaped = exe_path.replace('"', "");
        let script = format!("ping 127.0.0.1 -n 3 >nul & del /f /q \"{escaped}\" >nul 2>&1");
        let _ = Command::new("cmd.exe")
            .args(["/C", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }

    let title = to_wide_null("Sigita Display — Uninstall Selesai");
    let msg = to_wide_null("Sigita Display telah dihapus bersih dari komputer Anda.");
    unsafe {
        MessageBoxW(0, msg.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION);
    }
}
