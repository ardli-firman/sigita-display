use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::mpsc::Sender;
use std::thread;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_PIPE_CONNECTED, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, WaitNamedPipeW,
    PIPE_READMODE_MESSAGE, PIPE_TYPE_MESSAGE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{CreateMutexW, OpenMutexW, SYNCHRONIZATION_ACCESS_RIGHTS};

use crate::app_info;
use crate::config::RuntimeStatus;

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// Menjaga agar hanya ada 1 Host daemon Sigita Display yang aktif di sesi user ini.
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    pub fn acquire() -> Result<Option<Self>> {
        let name = to_wide_null(app_info::SINGLE_INSTANCE_MUTEX);
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
            .context("Gagal membuat Windows Named Mutex")?;

        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Ok(None);
        }

        Ok(Some(Self { handle }))
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Mengecek apakah Host daemon sedang berjalan.
pub fn is_host_running() -> bool {
    let name = to_wide_null(app_info::SINGLE_INSTANCE_MUTEX);
    unsafe {
        match OpenMutexW(
            SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000), // SYNCHRONIZE
            false,
            PCWSTR(name.as_ptr()),
        ) {
            Ok(h) => {
                let _ = CloseHandle(h);
                true
            }
            Err(_) => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcCommand {
    OpenSettings,
    GetStatus,
    ApplyConfig,
    ReloadDisplay,
    ToggleDisplayVisible,
    SetPreviewPrimary {
        enabled: bool,
        #[serde(default)]
        expected_emergency_gen: Option<u64>,
    },
    IdentifyMonitors,
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcResponse {
    Ok,
    Status(RuntimeStatus),
    Error { message: String },
}

/// Mengirim perintah ke Host daemon lewat Named Pipe lokal (per-session, bebas UAC).
pub fn send_command(cmd: &IpcCommand) -> Result<IpcResponse> {
    let pipe_w = to_wide_null(app_info::IPC_PIPE_NAME);

    unsafe {
        let _ = WaitNamedPipeW(PCWSTR(pipe_w.as_ptr()), 1500);
    }

    let handle = unsafe {
        CreateFileW(
            PCWSTR(pipe_w.as_ptr()),
            FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .map_err(|e| anyhow!("Tidak bisa terhubung ke Sigita Display Host: {e}"))?;

    let payload = serde_json::to_vec(cmd)?;
    let mut written: u32 = 0;
    let write_res = unsafe { WriteFile(handle, Some(&payload), Some(&mut written), None) };
    if let Err(e) = write_res {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(anyhow!("Gagal mengirim perintah IPC: {e}"));
    }

    let mut buf = vec![0u8; 16 * 1024];
    let mut read_bytes: u32 = 0;
    let read_res = unsafe { ReadFile(handle, Some(&mut buf), Some(&mut read_bytes), None) };

    unsafe {
        let _ = CloseHandle(handle);
    }

    read_res.map_err(|e| anyhow!("Gagal membaca respons IPC: {e}"))?;
    let resp: IpcResponse = serde_json::from_slice(&buf[..read_bytes as usize])
        .context("Respons IPC tidak valid")?;
    unwrap_ipc_response(resp)
}

fn unwrap_ipc_response(resp: IpcResponse) -> Result<IpcResponse> {
    if let IpcResponse::Error { message } = resp {
        return Err(anyhow!(message));
    }
    Ok(resp)
}

fn wait_ipc_reply(resp_rx: &std::sync::mpsc::Receiver<IpcResponse>, timeout: std::time::Duration) -> IpcResponse {
    resp_rx.recv_timeout(timeout).unwrap_or_else(|_| IpcResponse::Error {
        message: "Host terlalu lama merespons perintah IPC (timeout 4 dtk)".to_string(),
    })
}

/// Menjalankan server Named Pipe di background thread pada Host daemon.
/// Setiap perintah dikirim ke `tx` dan memanggil `wake_host()` agar Win32 UI thread langsung merespons.
pub fn start_ipc_server<F>(
    tx: Sender<(IpcCommand, Sender<IpcResponse>)>,
    wake_host: F,
) where
    F: Fn() + Send + Sync + 'static,
{
    thread::Builder::new()
        .name("sigita-ipc-server".to_string())
        .spawn(move || {
            let pipe_w = to_wide_null(app_info::IPC_PIPE_NAME);
            loop {
                let pipe = unsafe {
                    CreateNamedPipeW(
                        PCWSTR(pipe_w.as_ptr()),
                        PIPE_ACCESS_DUPLEX,
                        PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT,
                        PIPE_UNLIMITED_INSTANCES,
                        16 * 1024,
                        16 * 1024,
                        0,
                        None,
                    )
                };

                if pipe == INVALID_HANDLE_VALUE {
                    tracing::error!("CreateNamedPipeW gagal, retry 500ms...");
                    thread::sleep(std::time::Duration::from_millis(500));
                    continue;
                }

                let connected = unsafe {
                    match ConnectNamedPipe(pipe, None) {
                        Ok(()) => true,
                        Err(e) => e.code() == ERROR_PIPE_CONNECTED.to_hresult(),
                    }
                };

                if connected {
                    let mut buf = vec![0u8; 16 * 1024];
                    let mut read_bytes: u32 = 0;
                    let ok = unsafe { ReadFile(pipe, Some(&mut buf), Some(&mut read_bytes), None) }
                        .is_ok();

                    let response = if ok && read_bytes > 0 {
                        match serde_json::from_slice::<IpcCommand>(&buf[..read_bytes as usize]) {
                            Ok(cmd) => {
                                let (resp_tx, resp_rx) = std::sync::mpsc::channel();
                                if tx.send((cmd, resp_tx)).is_ok() {
                                    wake_host();
                                    wait_ipc_reply(&resp_rx, std::time::Duration::from_secs(4))
                                } else {
                                    IpcResponse::Error {
                                        message: "Host sedang berhenti".to_string(),
                                    }
                                }
                            }
                            Err(e) => IpcResponse::Error {
                                message: format!("Perintah IPC rusak: {e}"),
                            },
                        }
                    } else {
                        IpcResponse::Error {
                            message: "Gagal membaca payload IPC".to_string(),
                        }
                    };

                    if let Ok(resp_bytes) = serde_json::to_vec(&response) {
                        let mut written: u32 = 0;
                        unsafe {
                            let _ = WriteFile(pipe, Some(&resp_bytes), Some(&mut written), None);
                            let _ = FlushFileBuffers(pipe);
                        }
                    }
                    unsafe {
                        let _ = DisconnectNamedPipe(pipe);
                    }
                }

                unsafe {
                    let _ = CloseHandle(pipe);
                }
            }
        })
        .expect("Gagal menjalankan IPC thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_timeout_returns_error_not_ok_and_unwrap_propagates_err() {
        let (_tx, rx) = std::sync::mpsc::channel::<IpcResponse>();
        let timed_out = wait_ipc_reply(&rx, std::time::Duration::from_millis(10));
        assert!(matches!(timed_out, IpcResponse::Error { .. }));
        assert!(unwrap_ipc_response(timed_out).is_err());
        assert!(unwrap_ipc_response(IpcResponse::Ok).is_ok());
    }
}
