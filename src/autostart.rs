use anyhow::{Context, Result};
use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE,
    REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO,
};

use crate::app_info;
use crate::instance::{self, IpcCommand};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn current_exe_str() -> Result<String> {
    if let Ok(launcher) = std::env::var("SIGITA_LAUNCHER_EXE") {
        let trimmed = launcher.trim();
        if !trimmed.is_empty() && PathBuf::from(trimmed).exists() {
            return Ok(trimmed.to_string());
        }
    }
    let exe = std::env::current_exe().context("Gagal mendapatkan lokasi file .exe")?;
    Ok(exe.to_string_lossy().to_string())
}

fn reg_set_sz(hkey: HKEY, name: &str, value: &str) -> Result<()> {
    let name_w = to_wide_null(name);
    let val_w = to_wide_null(value);
    let bytes = unsafe {
        std::slice::from_raw_parts(val_w.as_ptr() as *const u8, val_w.len() * 2)
    };
    unsafe {
        RegSetValueExW(hkey, PCWSTR(name_w.as_ptr()), Some(0), REG_SZ, Some(bytes))
            .ok()
            .with_context(|| format!("Gagal menulis registry value '{name}'"))?;
    }
    Ok(())
}

fn reg_set_dword(hkey: HKEY, name: &str, value: u32) -> Result<()> {
    let name_w = to_wide_null(name);
    let bytes = value.to_le_bytes();
    unsafe {
        RegSetValueExW(hkey, PCWSTR(name_w.as_ptr()), Some(0), REG_DWORD, Some(&bytes))
            .ok()
            .with_context(|| format!("Gagal menulis registry DWORD '{name}'"))?;
    }
    Ok(())
}

/// Mengatur auto-start per-user di HKCU\Software\Microsoft\Windows\CurrentVersion\Run.
/// 100% bebas UAC / tidak memerlukan hak Administrator.
pub fn set_autostart(enabled: bool) -> Result<()> {
    let subkey = to_wide_null(app_info::REG_RUN_PATH);
    let mut hkey = HKEY::default();

    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .ok()
        .context("Gagal membuka HKCU Run registry key")?;
    }

    let result = if enabled {
        let exe = current_exe_str()?;
        let cmd = format!("\"{exe}\" --autostart");
        tracing::info!("Mendaftarkan auto-start HKCU: {cmd}");
        reg_set_sz(hkey, app_info::REG_RUN_VALUE, &cmd)
    } else {
        let name_w = to_wide_null(app_info::REG_RUN_VALUE);
        unsafe {
            let status = RegDeleteValueW(hkey, PCWSTR(name_w.as_ptr()));
            // ERROR_FILE_NOT_FOUND (2) berarti memang sudah tidak ada -> tetap sukses
            if status.is_ok() || status.0 == 2 {
                tracing::info!("Auto-start HKCU dinonaktifkan.");
                Ok(())
            } else {
                Err(anyhow::anyhow!(
                    "Gagal menghapus auto-start HKCU: code {}",
                    status.0
                ))
            }
        }
    };

    unsafe {
        let _ = RegCloseKey(hkey);
    }

    result
}

/// Cek apakah auto-start saat ini aktif di HKCU Run.
pub fn is_autostart_enabled() -> bool {
    let subkey = to_wide_null(app_info::REG_RUN_PATH);
    let mut hkey = HKEY::default();
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
        .is_ok()
    };
    if !opened {
        return false;
    }

    let name_w = to_wide_null(app_info::REG_RUN_VALUE);
    let mut size: u32 = 0;
    let exists = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            None,
            None,
            Some(&mut size),
        )
        .is_ok()
            && size > 0
    };

    unsafe {
        let _ = RegCloseKey(hkey);
    }
    exists
}

/// Mendaftarkan aplikasi di Windows Settings -> Apps -> Installed Apps (HKCU scope, ZERO UAC).
/// Path selalu di-refresh jika .exe dipindahkan ke folder lain.
pub fn register_installed_app() -> Result<()> {
    let exe = current_exe_str()?;
    let install_dir = PathBuf::from(&exe)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let subkey = to_wide_null(app_info::REG_UNINSTALL_PATH);
    let mut hkey = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .ok()
        .context("Gagal membuka HKCU Uninstall registry key")?;
    }

    let res = (|| -> Result<()> {
        reg_set_sz(hkey, "DisplayName", app_info::APP_NAME)?;
        reg_set_sz(hkey, "DisplayVersion", app_info::APP_VERSION)?;
        reg_set_sz(hkey, "Publisher", app_info::APP_PUBLISHER)?;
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
            .unwrap_or(10240);
        reg_set_dword(hkey, "EstimatedSize", size_kb)?;
        Ok(())
    })();

    unsafe {
        let _ = RegCloseKey(hkey);
    }
    res
}

pub fn unregister_installed_app() {
    let subkey = to_wide_null(app_info::REG_UNINSTALL_PATH);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr()));
    }
}

/// Menjalankan clean uninstall 100% bebas UAC:
/// 1. Konfirmasi user (kecuali `--confirmed` dari dialog GPUI Settings).
/// 2. Hentikan instance Host yang berjalan agar WebView2 & file `.exe` tidak terkunci.
/// 3. Hapus auto-start HKCU & entri Installed Apps HKCU.
/// 4. Hapus %APPDATA%\sigita-display & %LOCALAPPDATA%\sigita-display.
/// 5. Jadwalkan self-delete file `.exe` via cmd.exe tanpa jendela konsol.
pub fn run_uninstall(confirmed: bool) -> Result<()> {
    if !confirmed {
        let title = to_wide_null("Uninstall Sigita Display");
        let msg = to_wide_null(
            "Anda yakin ingin menghapus Sigita Display secara permanen?\n\n\
             Tindakan ini akan:\n\
             • Menghentikan layar antrian & ikon System Tray\n\
             • Menghapus auto-start saat boot Windows\n\
             • Menghapus seluruh konfigurasi, cache WebView2, dan log\n\
             • Menghapus file aplikasi sigita-display.exe\n\n\
             (Proses ini tidak memerlukan hak Administrator / UAC.)",
        );
        let choice = unsafe {
            MessageBoxW(
                None,
                PCWSTR(msg.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
            )
        };
        if choice != IDYES {
            return Ok(());
        }
    }

    tracing::info!("Memulai clean uninstall Sigita Display...");

    // 1. Minta host & settings berhenti dengan rapi
    let _ = instance::send_command(&IpcCommand::Quit);

    // Tunggu sampai single-instance mutex dilepas (maksimal 5 detik)
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !instance::is_host_running() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    // Beri jeda singkat agar child process WebView2 selesai melepas file handle
    std::thread::sleep(Duration::from_millis(500));

    // 2. Hapus auto-start & entri Windows Installed Apps (HKCU)
    let _ = set_autostart(false);
    unregister_installed_app();

    // 3. Hapus folder %APPDATA% & %LOCALAPPDATA% (retry beberapa kali jika file baru dilepas)
    for dir in [app_info::config_dir(), app_info::local_data_dir()] {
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

    // 4. Jadwalkan self-delete .exe setelah proses ini benar-benar keluar
    if let Ok(exe_path) = current_exe_str() {
        let escaped = exe_path.replace('"', "");
        let script = format!(
            "timeout /t 2 /nobreak >nul & del /f /q \"{escaped}\" >nul 2>&1"
        );
        let _ = Command::new("cmd.exe")
            .args(["/C", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }

    // 5. Notifikasi singkat sukses (non-blocking setelah selesai semua cleanup)
    let title = to_wide_null("Sigita Display — Uninstall Selesai");
    let msg = to_wide_null(
        "Sigita Display telah dihapus bersih dari komputer Anda (termasuk auto-start dan data konfigurasi).",
    );
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(msg.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }

    // Keep PWSTR imported cleanly if needed later
    let _ = PWSTR::null();

    Ok(())
}
