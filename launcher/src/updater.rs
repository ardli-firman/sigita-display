use std::ffi::c_void;
use std::fs::{self, File};
use std::io::Write;
use std::mem::{size_of, transmute, zeroed};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, FreeLibrary, GetLastError, HWND, LPARAM, LRESULT, STILL_ACTIVE, WPARAM,
};
use windows_sys::Win32::Storage::FileSystem::{
    MoveFileExW, ReplaceFileW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    REPLACEFILE_WRITE_THROUGH,
};
use windows_sys::Win32::Graphics::Gdi::{CreateFontW, DeleteObject, GetStockObject, WHITE_BRUSH};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetDlgItem, PeekMessageW,
    RegisterClassW, SendMessageW, SetWindowTextW, ShowWindow, TranslateMessage, BS_PUSHBUTTON,
    CS_HREDRAW, CS_VREDRAW, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK,
    MB_YESNO, MSG, MessageBoxW, PM_REMOVE, SW_SHOW, WM_CLOSE, WM_COMMAND, WM_SETFONT, WNDCLASSW,
    WS_CAPTION, WS_CHILD, WS_SYSMENU, WS_VISIBLE,
};

use crate::{
    engine_cache_dir, is_host_running, local_data_dir, signal_any_running_host_quit, to_wide_null,
};

pub const GITHUB_REPO: &str = "ardli-firman/sigita-display";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const UPDATER_MUTEX: &str = "Local\\SigitaDisplay_ManualUpdater_Mutex_v1";
const ERROR_ALREADY_EXISTS: u32 = 183;
const PROGRESS_WND_CLASS: &str = "SigitaDisplayUpdateProgressWnd";
const ID_LBL_STAGE: i32 = 2001;
const ID_LBL_DETAIL: i32 = 2002;
const ID_BTN_CANCEL: i32 = 2003;

static CANCEL_DOWNLOAD: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub exe_url: String,
    pub sha256_url: Option<String>,
    pub notes: String,
}

/// Membandingkan semver sederhana `(major, minor, patch)`.
pub fn parse_semver(s: &str) -> Option<(u32, u32, u32)> {
    let clean = s.trim().trim_start_matches(['v', 'V']);
    let core = clean.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 (nol dependency eksternal, 100% Win7/10/11 safe).
pub struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
                0x1f83d9ab, 0x5be0cd19,
            ],
            buffer: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        let mut idx = 0;

        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buffer[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            idx += take;
            if self.buf_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buf_len = 0;
            }
        }

        while idx + 64 <= data.len() {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[idx..idx + 64]);
            self.compress(&block);
            idx += 64;
        }

        if idx < data.len() {
            let rem = data.len() - idx;
            self.buffer[..rem].copy_from_slice(&data[idx..]);
            self.buf_len = rem;
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }

    pub fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bits;
        self.buffer[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buffer[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buffer;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buffer[self.buf_len..56] {
            *b = 0;
        }
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            out.push_str(&format!("{word:08x}"));
        }
        out
    }
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("Gagal membaca file untuk SHA-256: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut f, &mut buf)
            .map_err(|e| format!("Gagal membaca chunk SHA-256: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

// === Dynamic WinHTTP loader (ZERO static winhttp.dll import -> tetap 5 DLL Win7 murni!) ===

struct WinHttpApi {
    module: isize,
    open: unsafe extern "system" fn(*const u16, u32, *const u16, *const u16, u32) -> *mut c_void,
    set_option: unsafe extern "system" fn(*mut c_void, u32, *const c_void, u32) -> i32,
    set_timeouts: unsafe extern "system" fn(*mut c_void, i32, i32, i32, i32) -> i32,
    connect: unsafe extern "system" fn(*mut c_void, *const u16, u16, u32) -> *mut c_void,
    open_request: unsafe extern "system" fn(
        *mut c_void,
        *const u16,
        *const u16,
        *const u16,
        *const u16,
        *const *const u16,
        u32,
    ) -> *mut c_void,
    send_request: unsafe extern "system" fn(
        *mut c_void,
        *const u16,
        u32,
        *mut c_void,
        u32,
        u32,
        usize,
    ) -> i32,
    receive_response: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
    query_headers: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const u16,
        *mut c_void,
        *mut u32,
        *mut u32,
    ) -> i32,
    query_data_available: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    read_data: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut u32) -> i32,
    close_handle: unsafe extern "system" fn(*mut c_void) -> i32,
}

impl WinHttpApi {
    fn load() -> Result<Self, String> {
        unsafe {
            let dll = to_wide_null("winhttp.dll");
            let module = LoadLibraryW(dll.as_ptr());
            if module == 0 {
                return Err("Tidak dapat memuat winhttp.dll di sistem ini.".to_string());
            }

            macro_rules! sym {
                ($name:expr) => {{
                    let p = GetProcAddress(module, $name.as_ptr());
                    match p {
                        Some(fp) => transmute(fp),
                        None => {
                            FreeLibrary(module);
                            return Err(format!(
                                "Fungsi WinHTTP tidak tersedia: {}",
                                String::from_utf8_lossy($name)
                            ));
                        }
                    }
                }};
            }

            Ok(Self {
                module,
                open: sym!(b"WinHttpOpen\0"),
                set_option: sym!(b"WinHttpSetOption\0"),
                set_timeouts: sym!(b"WinHttpSetTimeouts\0"),
                connect: sym!(b"WinHttpConnect\0"),
                open_request: sym!(b"WinHttpOpenRequest\0"),
                send_request: sym!(b"WinHttpSendRequest\0"),
                receive_response: sym!(b"WinHttpReceiveResponse\0"),
                query_headers: sym!(b"WinHttpQueryHeaders\0"),
                query_data_available: sym!(b"WinHttpQueryDataAvailable\0"),
                read_data: sym!(b"WinHttpReadData\0"),
                close_handle: sym!(b"WinHttpCloseHandle\0"),
            })
        }
    }

    fn http_get_stream<F>(
        &self,
        url: &str,
        extra_headers: &str,
        mut on_chunk: F,
    ) -> Result<u32, String>
    where
        F: FnMut(&[u8], u64, u64) -> Result<(), String>,
    {
        const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
        const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
        const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
        const WINHTTP_OPTION_SECURE_PROTOCOLS: u32 = 84;
        const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
        const WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS: u32 = 2;
        const WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2: u32 = 0x0800;
        const WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3: u32 = 0x2000;
        const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
        const WINHTTP_QUERY_CONTENT_LENGTH: u32 = 5;
        const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

        let (is_https, host, port, path) = parse_http_url(url)?;

        unsafe {
            let ua = to_wide_null(&format!("Sigita-Display-Updater/{CURRENT_VERSION}"));
            // AUTOMATIC_PROXY tersedia mulai Win 8.1; fallback ke DEFAULT_PROXY di Windows 7 SP1!
            let mut session = (self.open)(
                ua.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                null(),
                null(),
                0,
            );
            if session.is_null() {
                session = (self.open)(
                    ua.as_ptr(),
                    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                    null(),
                    null(),
                    0,
                );
            }
            if session.is_null() {
                return Err("Gagal membuka sesi WinHTTP.".to_string());
            }

            // Aktifkan TLS 1.2 + 1.3 (fallback TLS 1.2 saja jika OS belum kenal flag TLS 1.3 seperti Win7)
            let tls12_13 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
            if (self.set_option)(
                session,
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                &tls12_13 as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            ) == 0
            {
                let tls12 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2;
                let _ = (self.set_option)(
                    session,
                    WINHTTP_OPTION_SECURE_PROTOCOLS,
                    &tls12 as *const u32 as *const c_void,
                    size_of::<u32>() as u32,
                );
            }

            // Izinkan redirect HTTPS -> HTTPS (GitHub Release downloads redirect ke objects.githubusercontent.com)
            let redir = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS;
            let _ = (self.set_option)(
                session,
                WINHTTP_OPTION_REDIRECT_POLICY,
                &redir as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            );

            // Timeout 15 detik resolve/connect, 30 detik send/receive agar tidak pernah hang
            let _ = (self.set_timeouts)(session, 15_000, 15_000, 30_000, 30_000);

            let host_w = to_wide_null(&host);
            let connect = (self.connect)(session, host_w.as_ptr(), port, 0);
            if connect.is_null() {
                (self.close_handle)(session);
                return Err(format!("Gagal terhubung ke {host}."));
            }

            let method_w = to_wide_null("GET");
            let path_w = to_wide_null(&path);
            let flags = if is_https { WINHTTP_FLAG_SECURE } else { 0 };
            let request = (self.open_request)(
                connect,
                method_w.as_ptr(),
                path_w.as_ptr(),
                null(),
                null(),
                null(),
                flags,
            );
            if request.is_null() {
                (self.close_handle)(connect);
                (self.close_handle)(session);
                return Err("Gagal membuat permintaan HTTP.".to_string());
            }

            let hdr_w = to_wide_null(extra_headers);
            let hdr_ptr = if extra_headers.is_empty() {
                null()
            } else {
                hdr_w.as_ptr()
            };
            let hdr_len = if extra_headers.is_empty() {
                0
            } else {
                u32::MAX
            };

            let sent = (self.send_request)(request, hdr_ptr, hdr_len, null_mut(), 0, 0, 0);
            if sent == 0 || (self.receive_response)(request, null_mut()) == 0 {
                let err = GetLastError();
                (self.close_handle)(request);
                (self.close_handle)(connect);
                (self.close_handle)(session);
                return Err(format!(
                    "Gagal menghubungi server GitHub (WinHTTP error {err}). Pastikan komputer terhubung ke internet (TLS 1.2)."
                ));
            }

            let mut status_code: u32 = 0;
            let mut status_len: u32 = size_of::<u32>() as u32;
            let _ = (self.query_headers)(
                request,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                &mut status_code as *mut u32 as *mut c_void,
                &mut status_len,
                null_mut(),
            );

            let mut content_len_str = [0u16; 32];
            let mut cl_bytes = (content_len_str.len() * 2) as u32;
            let total_size = if (self.query_headers)(
                request,
                WINHTTP_QUERY_CONTENT_LENGTH,
                null(),
                content_len_str.as_mut_ptr() as *mut c_void,
                &mut cl_bytes,
                null_mut(),
            ) != 0
            {
                let chars = (cl_bytes as usize) / 2;
                String::from_utf16_lossy(&content_len_str[..chars])
                    .trim()
                    .parse::<u64>()
                    .unwrap_or(0)
            } else {
                0
            };

            let mut downloaded: u64 = 0;
            let mut buf = vec![0u8; 64 * 1024];
            let mut stream_err: Option<String> = None;

            if (200..300).contains(&status_code) {
                loop {
                    let mut avail: u32 = 0;
                    if (self.query_data_available)(request, &mut avail) == 0 {
                        stream_err = Some("Koneksi terputus saat mengunduh.".to_string());
                        break;
                    }
                    if avail == 0 {
                        break;
                    }
                    let to_read = (avail as usize).min(buf.len()) as u32;
                    let mut read_now: u32 = 0;
                    if (self.read_data)(
                        request,
                        buf.as_mut_ptr() as *mut c_void,
                        to_read,
                        &mut read_now,
                    ) == 0
                    {
                        stream_err = Some("Gagal membaca data unduhan.".to_string());
                        break;
                    }
                    if read_now == 0 {
                        break;
                    }
                    downloaded += read_now as u64;
                    if let Err(e) = on_chunk(&buf[..read_now as usize], downloaded, total_size) {
                        stream_err = Some(e);
                        break;
                    }
                }
            }

            (self.close_handle)(request);
            (self.close_handle)(connect);
            (self.close_handle)(session);

            if let Some(e) = stream_err {
                return Err(e);
            }
            Ok(status_code)
        }
    }

    fn http_get_string(&self, url: &str, extra_headers: &str) -> Result<(u32, String), String> {
        let mut out = Vec::new();
        let status = self.http_get_stream(url, extra_headers, |chunk, _, _| {
            if out.len() + chunk.len() > 2 * 1024 * 1024 {
                return Err("Respons server terlalu besar.".to_string());
            }
            out.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok((status, String::from_utf8_lossy(&out).to_string()))
    }
}

impl Drop for WinHttpApi {
    fn drop(&mut self) {
        if self.module != 0 {
            unsafe {
                FreeLibrary(self.module);
            }
        }
    }
}

fn parse_http_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (is_https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("URL tidak valid: {url}"));
    };

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };

    let default_port = if is_https { 443 } else { 80 };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse::<u16>().unwrap()),
        _ => (authority.to_string(), default_port),
    };

    if host.is_empty() {
        return Err("Host URL kosong.".to_string());
    }
    Ok((is_https, host, port, path))
}

/// Parser JSON ringan khusus respons GitHub Releases API (nol serde dependency di launcher -> binary super kecil!).
pub fn parse_github_release_json(json: &str) -> Result<ReleaseInfo, String> {
    let tag = extract_json_string(json, "tag_name")
        .ok_or_else(|| "Tag rilis tidak ditemukan pada respons GitHub.".to_string())?;
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    let notes = extract_json_string(json, "body").unwrap_or_default();

    // Cari semua browser_download_url di dalam assets
    let urls = extract_all_json_strings(json, "browser_download_url");
    let exe_url = urls
        .iter()
        .find(|u| u.ends_with("/sigita-display.exe"))
        .cloned()
        .ok_or_else(|| {
            format!("Rilis {tag} belum memiliki file sigita-display.exe.")
        })?;
    let sha256_url = urls
        .iter()
        .find(|u| u.ends_with("/sigita-display.exe.sha256"))
        .cloned();

    Ok(ReleaseInfo {
        version,
        tag,
        exe_url,
        sha256_url,
        notes,
    })
}

fn extract_json_string(json: &str, key: &str) -> Option<String> {
    extract_all_json_strings(json, key).into_iter().next()
}

fn extract_all_json_strings(json: &str, key: &str) -> Vec<String> {
    let needle = format!("\"{key}\"");
    let mut results = Vec::new();
    let bytes = json.as_bytes();
    let mut search_from = 0;

    while let Some(rel) = json[search_from..].find(&needle) {
        let mut i = search_from + rel + needle.len();
        search_from = i;

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b':' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            continue;
        }
        i += 1; // skip opening quote

        let mut val = String::new();
        let mut escaped = false;
        while i < bytes.len() {
            let c = json[i..].chars().next().unwrap();
            i += c.len_utf8();
            if escaped {
                match c {
                    'n' => val.push('\n'),
                    'r' => {}
                    't' => val.push('\t'),
                    '"' => val.push('"'),
                    '\\' => val.push('\\'),
                    '/' => val.push('/'),
                    other => val.push(other),
                }
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                break;
            } else {
                val.push(c);
            }
        }
        results.push(val);
        search_from = i;
    }

    results
}

fn parse_sha256_text(text: &str) -> Option<String> {
    let token = text.split_whitespace().next()?.trim().to_ascii_lowercase();
    if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(token)
    } else {
        None
    }
}

// === Jendela Progress Download Native Win32 (ringan, responsif, ada tombol Batal) ===

struct ProgressWindow {
    hwnd: HWND,
    font: isize,
}

impl ProgressWindow {
    fn open(title: &str) -> Self {
        CANCEL_DOWNLOAD.store(false, Ordering::SeqCst);
        let hinst = unsafe { GetModuleHandleW(null()) };
        let cls_w = to_wide_null(PROGRESS_WND_CLASS);
        let mut wc: WNDCLASSW = unsafe { zeroed() };
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = Some(progress_wnd_proc);
        wc.hInstance = hinst;
        wc.hbrBackground = unsafe { GetStockObject(WHITE_BRUSH as i32) };
        wc.lpszClassName = cls_w.as_ptr();
        unsafe {
            RegisterClassW(&wc);
        }

        let title_w = to_wide_null(title);
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                cls_w.as_ptr(),
                title_w.as_ptr(),
                WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
                220,
                200,
                460,
                168,
                0,
                0,
                hinst,
                null(),
            )
        };

        let face = to_wide_null("Segoe UI");
        let font = unsafe { CreateFontW(-14, 0, 0, 0, 400, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr()) };

        let mk = |cls: &str, txt: &str, style: u32, x: i32, y: i32, w: i32, h: i32, id: i32| {
            let cw = to_wide_null(cls);
            let tw = to_wide_null(txt);
            let c = unsafe {
                CreateWindowExW(
                    0,
                    cw.as_ptr(),
                    tw.as_ptr(),
                    WS_CHILD | WS_VISIBLE | style,
                    x,
                    y,
                    w,
                    h,
                    hwnd,
                    id as isize,
                    hinst,
                    null(),
                )
            };
            unsafe {
                SendMessageW(c, WM_SETFONT, font as usize, 1);
            }
        };

        mk("STATIC", "Menyiapkan unduhan...", 0, 18, 18, 410, 24, ID_LBL_STAGE);
        mk("STATIC", "Menghubungi GitHub...", 0, 18, 48, 410, 24, ID_LBL_DETAIL);
        mk("BUTTON", "Batal", BS_PUSHBUTTON as u32, 338, 86, 90, 28, ID_BTN_CANCEL);

        unsafe {
            ShowWindow(hwnd, SW_SHOW);
        }
        let w = Self { hwnd, font };
        w.pump();
        w
    }

    fn set_text(&self, stage: &str, detail: &str) {
        if self.hwnd == 0 {
            return;
        }
        unsafe {
            let c1 = GetDlgItem(self.hwnd, ID_LBL_STAGE);
            if c1 != 0 {
                let s1 = to_wide_null(stage);
                SetWindowTextW(c1, s1.as_ptr());
            }
            let c2 = GetDlgItem(self.hwnd, ID_LBL_DETAIL);
            if c2 != 0 {
                let s2 = to_wide_null(detail);
                SetWindowTextW(c2, s2.as_ptr());
            }
        }
        self.pump();
    }

    fn pump(&self) {
        let mut msg: MSG = unsafe { zeroed() };
        while unsafe { PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) } != 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for ProgressWindow {
    fn drop(&mut self) {
        unsafe {
            if self.hwnd != 0 {
                DestroyWindow(self.hwnd);
            }
            if self.font != 0 {
                DeleteObject(self.font);
            }
        }
    }
}

unsafe extern "system" fn progress_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            if (wparam & 0xFFFF) as i32 == ID_BTN_CANCEL {
                CANCEL_DOWNLOAD.store(true, Ordering::SeqCst);
            }
            0
        }
        WM_CLOSE => {
            CANCEL_DOWNLOAD.store(true, Ordering::SeqCst);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn msg_box(title: &str, body: &str, flags: u32) -> i32 {
    let t = to_wide_null(title);
    let b = to_wide_null(body);
    unsafe { MessageBoxW(0, b.as_ptr(), t.as_ptr(), flags) }
}

/// Entry point manual update (`sigita-display.exe --check-update`).
/// 100% dipicu manual oleh user, terisolasi di proses sendiri agar TIDAK PERNAH membuat display antrian crash!
pub fn run_manual_check_update() {
    // Cegah 2 proses updater jalan bersamaan
    let mtx_w = to_wide_null(UPDATER_MUTEX);
    let mtx = unsafe { CreateMutexW(null(), 0, mtx_w.as_ptr()) };
    if mtx == 0 {
        return;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(mtx);
        }
        msg_box(
            "Sigita Display — Update",
            "Proses pengecekan/unduhan update sedang berjalan.",
            MB_OK | MB_ICONINFORMATION,
        );
        return;
    }

    // Cek apakah ada transaksi rollback yang belum tuntas SEBELUM mengecek update baru!
    if let Some(handled) = check_pending_rollback_recovery() {
        unsafe {
            CloseHandle(mtx);
        }
        if let Err(err) = handled {
            msg_box("Sigita Display — Pemulihan Backup", &err, MB_OK | MB_ICONERROR);
        }
        return;
    }

    let res = run_check_and_stage_flow();
    unsafe {
        CloseHandle(mtx);
    }

    if let Err(err) = res {
        msg_box(
            "Sigita Display — Cek Update",
            &err,
            MB_OK | MB_ICONERROR,
        );
    }
}

fn run_check_and_stage_flow() -> Result<(), String> {
    let http = WinHttpApi::load()?;
    let api_url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let headers = "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28\r\n";

    let (status, body) = http.http_get_string(&api_url, headers)?;
    if status == 404 {
        msg_box(
            "Sigita Display — Cek Update",
            &format!(
                "Belum ada rilis yang dipublikasikan di GitHub ({GITHUB_REPO}).\n\nVersi terpasang saat ini: v{CURRENT_VERSION}"
            ),
            MB_OK | MB_ICONINFORMATION,
        );
        return Ok(());
    }
    if status < 200 || status >= 300 {
        return Err(format!(
            "GitHub API mengembalikan status HTTP {status}. Coba beberapa saat lagi."
        ));
    }

    let release = parse_github_release_json(&body)?;

    if !is_newer_version(CURRENT_VERSION, &release.version) {
        msg_box(
            "Sigita Display — Sudah Terbaru",
            &format!(
                "Sigita Display Anda sudah versi terbaru!\n\nVersi terpasang: v{CURRENT_VERSION}\nRilis terbaru GitHub: {}",
                release.tag
            ),
            MB_OK | MB_ICONINFORMATION,
        );
        return Ok(());
    }

    let notes_preview: String = release
        .notes
        .lines()
        .take(6)
        .collect::<Vec<_>>()
        .join("\n");
    let notes_block = if notes_preview.trim().is_empty() {
        String::new()
    } else {
        format!("\n\nCatatan rilis:\n{notes_preview}")
    };

    let prompt = format!(
        "Versi baru Sigita Display tersedia di GitHub!\n\n\
         • Versi saat ini : v{CURRENT_VERSION}\n\
         • Versi terbaru  : {}\n\n\
         Layar antrian tetap berjalan selama proses unduhan.\n\
         Update hanya akan mengganti aplikasi setelah verifikasi SHA-256 lulus.{notes_block}\n\n\
         Unduh dan pasang update sekarang?",
        release.tag
    );

    let choice = msg_box(
        "Update Tersedia — Sigita Display",
        &prompt,
        MB_YESNO | MB_ICONQUESTION,
    );
    if choice != IDYES {
        return Ok(());
    }

    // 1. WAJIB ambil & validasi SHA-256 resmi dari asset .sha256 SEBELUM mengunduh .exe!
    let sha_url = release.sha256_url.as_deref().ok_or_else(|| {
        format!(
            "Rilis {} tidak menyertakan file checksum resmi (sigita-display.exe.sha256). Update dibatalkan demi keamanan.",
            release.tag
        )
    })?;
    let (sha_status, sha_body) = http.http_get_string(sha_url, "")?;
    if !(200..300).contains(&sha_status) {
        return Err(format!(
            "Gagal mengunduh file checksum SHA-256 resmi (HTTP {sha_status}). Update dibatalkan."
        ));
    }
    let expected_sha256 = parse_sha256_text(&sha_body).ok_or_else(|| {
        "Format file checksum SHA-256 resmi tidak valid. Update dibatalkan demi keamanan."
            .to_string()
    })?;

    // 2. Unduh ke folder staging %LOCALAPPDATA%\sigita-display\updates\
    let updates_dir = local_data_dir().join("updates");
    fs::create_dir_all(&updates_dir)
        .map_err(|e| format!("Gagal membuat folder staging update: {e}"))?;

    let part_path = updates_dir.join(format!("sigita-display-{}.exe.part", release.tag));
    let staged_path = updates_dir.join(format!("sigita-display-{}.exe", release.tag));
    let _ = fs::remove_file(&part_path);

    let progress = ProgressWindow::open(&format!("Mengunduh Sigita Display {}", release.tag));
    progress.set_text(
        &format!("Mengunduh Sigita Display {}...", release.tag),
        "Menghubungkan ke GitHub Releases...",
    );

    let mut file = File::create(&part_path)
        .map_err(|e| format!("Gagal membuat file sementara update: {e}"))?;
    let mut hasher = Sha256::new();
    let mut last_ui_tick = Instant::now();
    let mut total_written: u64 = 0;

    let dl_status = http.http_get_stream(&release.exe_url, "", |chunk, done, total| {
        if CANCEL_DOWNLOAD.load(Ordering::SeqCst) {
            return Err("Unduhan dibatalkan oleh pengguna.".to_string());
        }
        file.write_all(chunk)
            .map_err(|e| format!("Gagal menulis file update: {e}"))?;
        hasher.update(chunk);
        total_written = done;

        if last_ui_tick.elapsed() >= Duration::from_millis(120) || (total > 0 && done >= total) {
            last_ui_tick = Instant::now();
            let detail = if total > 0 {
                let pct = ((done as f64 / total as f64) * 100.0).min(100.0);
                format!(
                    "{:.1}% ({:.2} MB / {:.2} MB)",
                    pct,
                    done as f64 / 1_048_576.0,
                    total as f64 / 1_048_576.0
                )
            } else {
                format!("{:.2} MB terunduh...", done as f64 / 1_048_576.0)
            };
            progress.set_text(
                &format!("Mengunduh Sigita Display {}...", release.tag),
                &detail,
            );
        }
        Ok(())
    });

    drop(file);
    if let Err(e) = dl_status {
        let _ = fs::remove_file(&part_path);
        return Err(e);
    }
    let dl_code = dl_status.unwrap();
    if !(200..300).contains(&dl_code) {
        let _ = fs::remove_file(&part_path);
        return Err(format!("Gagal mengunduh file update (HTTP {dl_code})."));
    }

    // 3. Validasi integritas keras (ukuran minimum + PE MZ header + SHA-256)
    progress.set_text("Memverifikasi integritas file...", "Memeriksa header PE & SHA-256...");
    if total_written < 512 * 1024 {
        let _ = fs::remove_file(&part_path);
        return Err("File unduhan terlalu kecil / rusak. Update dibatalkan agar aplikasi tetap aman.".to_string());
    }

    let mut magic = [0u8; 2];
    {
        let mut check_f = File::open(&part_path)
            .map_err(|e| format!("Gagal membuka file unduhan: {e}"))?;
        std::io::Read::read_exact(&mut check_f, &mut magic)
            .map_err(|e| format!("Gagal membaca header file unduhan: {e}"))?;
    }
    if &magic != b"MZ" {
        let _ = fs::remove_file(&part_path);
        return Err("File unduhan bukan executable Windows yang valid. Update dibatalkan.".to_string());
    }

    let actual_sha = hasher.finalize_hex();
    if actual_sha != expected_sha256 {
        let _ = fs::remove_file(&part_path);
        return Err(format!(
            "Verifikasi SHA-256 GAGAL! File mungkin rusak saat diunduh.\n\nEkspektasi: {expected_sha256}\nHasil: {actual_sha}\n\nAplikasi lama tidak disentuh."
        ));
    }

    let _ = fs::remove_file(&staged_path);
    fs::rename(&part_path, &staged_path)
        .map_err(|e| format!("Gagal menyiapkan file staging update: {e}"))?;

    // 4. Jalankan binary BARU dari staging dengan `--swap-update <target_launcher_exe>`:
    //    Ini sekaligus membuktikan binary baru bisa berjalan normal di OS ini SEBELUM menimpa .exe lama!
    let target_exe = std::env::current_exe()
        .map_err(|e| format!("Gagal membaca lokasi sigita-display.exe: {e}"))?;

    progress.set_text(
        "Menerapkan update dengan aman...",
        "Mengganti file secara atomik & memulai ulang Sigita Display...",
    );

    Command::new(&staged_path)
        .arg("--swap-update")
        .arg(&target_exe)
        .arg(&actual_sha)
        .spawn()
        .map_err(|e| {
            let _ = fs::remove_file(&staged_path);
            format!(
                "File update gagal dijalankan di sistem ini ({e}). Update dibatalkan otomatis; versi lama tetap aman."
            )
        })?;

    Ok(())
}

fn updates_dir() -> PathBuf {
    local_data_dir().join("updates")
}

fn pending_update_lock_path() -> PathBuf {
    updates_dir().join("pending_update.lock")
}

fn ready_ack_path() -> PathBuf {
    updates_dir().join("ready_ack.txt")
}

/// State machine file kunci transaksi update (`pending_update.lock`).
/// Format: `STAGE|UPDATER_PID|TOKEN|TARGET_EXE|BAK_PATH`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStage {
    Preparing,
    Swapping,
    WaitingAck,
    RollbackRequired,
}

impl UpdateStage {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Preparing => "PREPARING",
            Self::Swapping => "SWAPPING",
            Self::WaitingAck => "WAITING_ACK",
            Self::RollbackRequired => "ROLLBACK_REQUIRED",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "PREPARING" => Some(Self::Preparing),
            "SWAPPING" => Some(Self::Swapping),
            "WAITING_ACK" => Some(Self::WaitingAck),
            "ROLLBACK_REQUIRED" => Some(Self::RollbackRequired),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateLockRecord {
    pub stage: UpdateStage,
    pub updater_pid: u32,
    pub token: String,
    pub target_exe: PathBuf,
    pub bak_path: PathBuf,
}

impl UpdateLockRecord {
    fn serialize(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.stage.as_str(),
            self.updater_pid,
            self.token,
            self.target_exe.display(),
            self.bak_path.display()
        )
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        // Kompatibel mundur dengan format lama `ROLLBACK_REQUIRED|<bak_path>`
        if let Some(bak) = trimmed.strip_prefix("ROLLBACK_REQUIRED|") {
            if !bak.contains('|') {
                return Some(Self {
                    stage: UpdateStage::RollbackRequired,
                    updater_pid: 0,
                    token: String::new(),
                    target_exe: PathBuf::new(),
                    bak_path: PathBuf::from(bak.trim()),
                });
            }
        }
        let mut parts = trimmed.split('|');
        let stage = UpdateStage::parse(parts.next()?)?;
        let updater_pid = parts.next()?.parse::<u32>().ok()?;
        let token = parts.next()?.to_string();
        let target_exe = PathBuf::from(parts.next()?);
        let bak_path = PathBuf::from(parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            stage,
            updater_pid,
            token,
            target_exe,
            bak_path,
        })
    }
}

/// Pemulihan otomatis state lock saat startup normal:
/// - Jika updater PID masih hidup -> jangan sentuh apa pun (transaksi aktif).
/// - Jika `PREPARING` dan PID sudah mati -> transaksi terputus SEBELUM swap; bersihkan `.new` & lock orphan agar updater tidak terkunci permanen!
/// - Jika `SWAPPING` / `WAITING_ACK` dan PID sudah mati -> bila `.bak` ada, eskalasi menjadi `ROLLBACK_REQUIRED` (melindungi `.bak`); bila `.bak` tidak ada, bersihkan lock.
/// - `.bak` TIDAK PERNAH dihapus oleh startup cleanup (hanya dihapus setelah update terkonfirmasi `Ready` atau pemulihan selesai).
pub fn cleanup_stale_update_artifacts(current_exe: &Path) {
    cleanup_stale_update_artifacts_with_lock(current_exe, &pending_update_lock_path());
}

pub fn cleanup_stale_update_artifacts_with_lock(current_exe: &Path, lock_path: &Path) {
    let new_path = sibling_with_suffix(current_exe, ".new");
    let bak_path = sibling_with_suffix(current_exe, ".bak");

    if let Ok(raw) = fs::read_to_string(lock_path) {
        if let Some(rec) = UpdateLockRecord::parse(&raw) {
            if rec.updater_pid != 0 && is_pid_alive(rec.updater_pid) {
                return; // Proses updater masih aktif -> jangan ganggu
            }
            match rec.stage {
                UpdateStage::Preparing => {
                    // Terputus sebelum menyentuh target_exe -> aman bersihkan lock & .new (JANGAN hapus .bak!)
                    let _ = fs::remove_file(&new_path);
                    let _ = fs::remove_file(lock_path);
                }
                UpdateStage::Swapping | UpdateStage::WaitingAck => {
                    let _ = fs::remove_file(&new_path);
                    let effective_bak = if rec.bak_path.exists() {
                        rec.bak_path.clone()
                    } else {
                        bak_path.clone()
                    };
                    if effective_bak.exists() {
                        let escalated = UpdateLockRecord {
                            stage: UpdateStage::RollbackRequired,
                            updater_pid: 0,
                            token: rec.token,
                            target_exe: if rec.target_exe.as_os_str().is_empty() {
                                current_exe.to_path_buf()
                            } else {
                                rec.target_exe
                            },
                            bak_path: effective_bak,
                        };
                        let _ = write_lock_overwrite(lock_path, &escalated);
                    } else {
                        let _ = fs::remove_file(lock_path);
                    }
                }
                UpdateStage::RollbackRequired => {
                    // Pertahankan lock & .bak hingga pengguna memulihkan
                    let _ = fs::remove_file(&new_path);
                }
            }
            return;
        }
        // Format lock rusak -> jika tidak ada .bak, bersihkan lock agar tidak mengunci permanen
        if !bak_path.exists() {
            let _ = fs::remove_file(lock_path);
        }
        let _ = fs::remove_file(&new_path);
        return;
    }

    // Tidak ada lock: bersihkan hanya .new sementara. JANGAN PERNAH menghapus .bak tanpa transaksi yang selesai!
    let _ = fs::remove_file(&new_path);
}

/// Menulis transisi state lock secara atomik (`tmp` + `sync_all` + `ReplaceFileW` / `rename`)
/// agar file lock tidak pernah terpotong setengah tulis saat listrik padam.
fn write_lock_overwrite(lock_path: &Path, rec: &UpdateLockRecord) -> Result<(), String> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Gagal membuat folder transaksi {}: {e}", parent.display()))?;
    }
    let tmp_path = sibling_with_suffix(lock_path, ".tmp");
    {
        let mut f = File::create(&tmp_path)
            .map_err(|e| format!("Gagal menulis lock sementara {}: {e}", tmp_path.display()))?;
        f.write_all(rec.serialize().as_bytes())
            .map_err(|e| format!("Gagal menulis isi lock transaksi: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("Gagal flush lock transaksi: {e}"))?;
    }

    if lock_path.exists() {
        let lock_w = to_wide_null(&lock_path.to_string_lossy());
        let tmp_w = to_wide_null(&tmp_path.to_string_lossy());
        let ok = unsafe {
            ReplaceFileW(
                lock_w.as_ptr(),
                tmp_w.as_ptr(),
                null(),
                REPLACEFILE_WRITE_THROUGH,
                null(),
                null(),
            )
        };
        if ok != 0 {
            return Ok(());
        }

        // Fallback atomik TANPA menghapus lock_path terlebih dahulu!
        let moved = unsafe {
            MoveFileExW(
                tmp_w.as_ptr(),
                lock_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if moved != 0 {
            return Ok(());
        }

        let err = unsafe { GetLastError() };
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Gagal mengganti lock transaksi secara atomik (Windows error {err}); lock lama dipertahankan utuh."
        ));
    }

    fs::rename(&tmp_path, lock_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("Gagal memperbarui lock transaksi {}: {e}", lock_path.display())
    })
}

/// Menentukan pasangan `(target_exe, bak_path)` yang sah untuk pemulihan backup:
/// - Jika lock mencatat `rec.target_exe`, gunakan `rec.target_exe` (BUKAN salinan .exe lain yang kebetulan dijalankan!).
/// - Memvalidasi bahwa `bak_path` benar-benar pasangan `<target_exe>.bak` agar backup tidak pernah menimpa lokasi salah!
pub fn resolve_recovery_pair(
    current_exe: &Path,
    rec: Option<&UpdateLockRecord>,
) -> Result<Option<(PathBuf, PathBuf)>, String> {
    if let Some(r) = rec {
        let target = if !r.target_exe.as_os_str().is_empty() {
            r.target_exe.clone()
        } else {
            current_exe.to_path_buf()
        };
        let expected_bak = sibling_with_suffix(&target, ".bak");
        let bak = if !r.bak_path.as_os_str().is_empty() {
            r.bak_path.clone()
        } else {
            expected_bak.clone()
        };

        if !bak.exists() {
            return Ok(None);
        }
        // Validasi pasangan target <-> bak agar tidak pernah menimpa salinan EXE di folder berbeda
        if bak != expected_bak {
            return Err(format!(
                "Pasangan backup tidak cocok dengan target! Backup '{}' bukan milik '{}'.",
                bak.display(),
                target.display()
            ));
        }
        return Ok(Some((target, bak)));
    }

    let default_bak = sibling_with_suffix(current_exe, ".bak");
    if default_bak.exists() {
        Ok(Some((current_exe.to_path_buf(), default_bak)))
    } else {
        Ok(None)
    }
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h == 0 {
            return false;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        ok && code == STILL_ACTIVE as u32
    }
}

/// Memeriksa lock transaksi atau file `.bak` yang tertinggal sebelum memulai update baru:
/// - Jika lock `PREPARING` berasal dari proses updater yang sudah mati -> pulihkan otomatis dan lanjutkan cek update!
/// - Jika `ROLLBACK_REQUIRED` atau ditemukan `.bak` tanpa lock -> validasi pasangan `(target_exe, bak_path)` dan tawarkan pemulihan!
fn check_pending_rollback_recovery() -> Option<Result<(), String>> {
    let current_exe = std::env::current_exe().ok()?;
    let lock_path = pending_update_lock_path();

    // Pulihkan dulu orphan lock `PREPARING` jika ada
    cleanup_stale_update_artifacts_with_lock(&current_exe, &lock_path);

    let parsed_rec = fs::read_to_string(&lock_path)
        .ok()
        .and_then(|raw| UpdateLockRecord::parse(&raw));

    if let Some(ref rec) = parsed_rec {
        if rec.updater_pid != 0 && is_pid_alive(rec.updater_pid) {
            return Some(Err(
                "Proses update lain sedang berjalan. Tunggu hingga selesai.".to_string(),
            ));
        }
    }

    let pair = match resolve_recovery_pair(&current_exe, parsed_rec.as_ref()) {
        Ok(Some(p)) => p,
        Ok(None) => {
            if parsed_rec.is_some() {
                let _ = fs::remove_file(&lock_path);
            }
            return None;
        }
        Err(e) => return Some(Err(e)),
    };

    let (target_exe, bak_path) = pair;

    let choice = msg_box(
        "Pemulihan Backup Diperlukan — Sigita Display",
        &format!(
            "Ditemukan file backup versi stabil dari transaksi update sebelumnya:\n\
             • Backup : {}\n\
             • Target : {}\n\n\
             Update baru diblokir demi melindungi backup tersebut.\n\
             Pulihkan versi stabil ke lokasi target sekarang?",
            bak_path.display(),
            target_exe.display()
        ),
        MB_YESNO | MB_ICONQUESTION,
    );
    if choice != IDYES {
        return Some(Ok(()));
    }

    signal_any_running_host_quit();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && is_host_running() {
        std::thread::sleep(Duration::from_millis(150));
    }

    match rollback_from_backup(&target_exe, &bak_path) {
        Ok(()) => {
            let _ = fs::remove_file(&lock_path);
            let _ = fs::remove_dir_all(engine_cache_dir());
            let _ = Command::new(&target_exe).spawn();
            msg_box(
                "Pemulihan Berhasil — Sigita Display",
                &format!(
                    "Versi stabil berhasil dipulihkan ke:\n{}\n\ndan dijalankan ulang.",
                    target_exe.display()
                ),
                MB_OK | MB_ICONINFORMATION,
            );
            Some(Ok(()))
        }
        Err(e) => Some(Err(format!(
            "Pemulihan backup gagal ({e}). File backup tetap dilindungi di:\n{}",
            bak_path.display()
        ))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadyAckStatus {
    Pending,
    Ready,
    Failed(String),
}

/// Memvalidasi isi file readiness ack (`<token>|<version>|<pid>|<state>`) secara ketat:
/// - Wajib cocok token, versi, dan PID yang masih hidup (`STILL_ACTIVE`).
/// - Field ke-4 `<state>` WAJIB salah satu status sehat terverifikasi:
///   `active`, `preview_primary`, `waiting_monitor`, `hidden`, `no_url`, `reconnecting`.
/// - Status gagal (`browser_missing`, `webview_error`, dll) langsung mengembalikan `Failed` untuk rollback instan!
pub fn evaluate_ready_ack_content(
    content: &str,
    expected_token: &str,
    expected_version: &str,
) -> ReadyAckStatus {
    let mut parts = content.trim().split('|');
    let Some(tok) = parts.next() else {
        return ReadyAckStatus::Pending;
    };
    let Some(ver) = parts.next() else {
        return ReadyAckStatus::Pending;
    };
    let Some(pid_str) = parts.next() else {
        return ReadyAckStatus::Pending;
    };
    let Some(state) = parts.next() else {
        return ReadyAckStatus::Failed("Format readiness ACK tidak menyertakan status komponen.".to_string());
    };
    if parts.next().is_some() {
        return ReadyAckStatus::Failed("Format readiness ACK tidak valid (field berlebih).".to_string());
    }
    if tok != expected_token || ver != expected_version {
        return ReadyAckStatus::Pending;
    }
    let Ok(pid) = pid_str.parse::<u32>() else {
        return ReadyAckStatus::Failed("PID pada readiness ACK tidak valid.".to_string());
    };
    if !is_pid_alive(pid) {
        return ReadyAckStatus::Failed("Proses Host baru sudah berhenti sebelum siap.".to_string());
    }

    match state {
        "active" | "preview_primary" | "waiting_monitor" | "hidden" | "no_url" | "reconnecting" => {
            ReadyAckStatus::Ready
        }
        "browser_missing" => {
            ReadyAckStatus::Failed("Komponen browser Legacy gagal dibuka atau tidak ditemukan.".to_string())
        }
        "webview_error" => {
            ReadyAckStatus::Failed("Komponen WebView2 gagal diinisialisasi.".to_string())
        }
        other => ReadyAckStatus::Failed(format!("Status kesiapan Host tidak valid: '{other}'.")),
    }
}

#[cfg(test)]
pub fn validate_ready_ack_content(
    content: &str,
    expected_token: &str,
    expected_version: &str,
) -> bool {
    evaluate_ready_ack_content(content, expected_token, expected_version) == ReadyAckStatus::Ready
}

/// Membuat lock transaksi secara EKSKLUSIF (`create_new(true)`) pada tahap `PREPARING`.
/// TIDAK PERNAH menimpa lock yang sudah ada sehingga transaksi aktif maupun `ROLLBACK_REQUIRED` 100% terlindungi!
fn create_update_lock(lock_path: &Path, rec: &UpdateLockRecord) -> Result<(), String> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Gagal membuat folder transaksi {}: {e}", parent.display()))?;
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(lock_path)
        .map_err(|e| {
            if lock_path.exists() {
                "Transaksi update/rollback sebelumnya masih aktif (pending_update.lock). Selesaikan pemulihan terlebih dahulu."
                    .to_string()
            } else {
                format!("Gagal membuat lock transaksi {}: {e}", lock_path.display())
            }
        })?;
    f.write_all(rec.serialize().as_bytes())
        .map_err(|e| format!("Gagal menyimpan isi lock transaksi: {e}"))?;
    f.sync_all()
        .map_err(|e| format!("Gagal flush lock transaksi ke disk: {e}"))?;
    Ok(())
}

fn generate_update_token() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("upd-{}-{nanos}", std::process::id())
}

/// Dijalankan oleh binary BARU (dari folder staging) untuk mengganti `target_exe` secara atomik
/// pada volume yang sama (`ReplaceFileW`), mempertahankan `.bak` di balik `pending_update.lock`
/// sampai Host baru mengirim readiness ack (`token|version|live_pid`), dan melakukan ROLLBACK OTOMATIS
/// jika gagal start!
pub fn run_swap_update(target_exe: &Path, expected_sha256: Option<&str>) {
    let staged_self = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return,
    };

    let Some(exp_sha) = expected_sha256.filter(|s| s.len() == 64) else {
        msg_box(
            "Sigita Display — Update Dibatalkan",
            "Parameter verifikasi SHA-256 tidak lengkap. Versi lama tetap dipertahankan.",
            MB_OK | MB_ICONERROR,
        );
        return;
    };

    let lock_path = pending_update_lock_path();
    let ack_path = ready_ack_path();
    let token = generate_update_token();
    let expected_bak = sibling_with_suffix(target_exe, ".bak");

    // Pulihkan dulu orphan PREPARING lock bila ada
    cleanup_stale_update_artifacts_with_lock(target_exe, &lock_path);

    let mut lock_rec = UpdateLockRecord {
        stage: UpdateStage::Preparing,
        updater_pid: std::process::id(),
        token: token.clone(),
        target_exe: target_exe.to_path_buf(),
        bak_path: expected_bak.clone(),
    };

    // Pasang lock transaksi eksklusif (PREPARING) SEBELUM menghentikan host atau melakukan swap!
    if let Err(e) = create_update_lock(&lock_path, &lock_rec) {
        msg_box(
            "Sigita Display — Update Dibatalkan (Aman)",
            &format!(
                "Gagal membuat file kunci transaksi update ({e}).\n\nUpdate dibatalkan sebelum menyentuh aplikasi yang sedang berjalan."
            ),
            MB_OK | MB_ICONERROR,
        );
        return;
    }
    let _ = fs::remove_file(&ack_path);

    // 1. Minta Host daemon (Modern maupun Legacy) berhenti bersih
    signal_any_running_host_quit();
    let deadline = Instant::now() + Duration::from_secs(7);
    while Instant::now() < deadline {
        if !is_host_running() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    std::thread::sleep(Duration::from_millis(500));

    // 2. Transisi ke SWAPPING secara atomik & wajib berhasil SEBELUM menyentuh target_exe!
    lock_rec.stage = UpdateStage::Swapping;
    if let Err(e) = write_lock_overwrite(&lock_path, &lock_rec) {
        let _ = fs::remove_file(&lock_path);
        let _ = Command::new(target_exe).spawn();
        msg_box(
            "Sigita Display — Update Dibatalkan (Aman)",
            &format!(
                "Gagal mencatat state SWAPPING ke disk ({e}).\n\nVersi lama tetap utuh dan dijalankan ulang."
            ),
            MB_OK | MB_ICONERROR,
        );
        return;
    }

    let bak_path = match atomic_replace_keep_backup(&staged_self, target_exe, exp_sha) {
        Ok(bak) => bak,
        Err(err) => {
            // Jika .bak sudah ada dari insiden sebelumnya, JANGAN hapus lock — eskalasi ke ROLLBACK_REQUIRED agar .bak tetap terlindungi!
            if expected_bak.exists() {
                lock_rec.stage = UpdateStage::RollbackRequired;
                lock_rec.updater_pid = 0;
                let _ = write_lock_overwrite(&lock_path, &lock_rec);
            } else {
                let _ = fs::remove_file(&lock_path);
            }
            let _ = Command::new(target_exe).spawn();
            msg_box(
                "Sigita Display — Update Dibatalkan (Aman)",
                &format!(
                    "Gagal menyiapkan penggantian atomik: {err}\n\nVersi lama tetap utuh dan dijalankan ulang."
                ),
                MB_OK | MB_ICONERROR,
            );
            return;
        }
    };

    // 3. Transisi ke WAITING_ACK secara atomik (jika gagal tulis state, rollback segera demi konsistensi)
    lock_rec.stage = UpdateStage::WaitingAck;
    if let Err(e) = write_lock_overwrite(&lock_path, &lock_rec) {
        match rollback_from_backup(target_exe, &bak_path) {
            Ok(()) => {
                let _ = fs::remove_file(&lock_path);
                let _ = Command::new(target_exe).spawn();
                msg_box(
                    "Sigita Display — Update Di-Rollback",
                    &format!("Gagal menyimpan state WAITING_ACK ({e}). Versi lama telah dikembalikan."),
                    MB_OK | MB_ICONERROR,
                );
            }
            Err(rb_err) => {
                msg_box(
                    "Sigita Display — Rollback Gagal",
                    &format!(
                        "Gagal menyimpan state WAITING_ACK ({e}) dan rollback gagal ({rb_err}).\nBackup aman di:\n{}",
                        bak_path.display()
                    ),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
        return;
    }
    let _ = fs::remove_dir_all(engine_cache_dir());

    let launch_confirmed = match Command::new(target_exe)
        .env("SIGITA_UPDATE_READY_TOKEN", &token)
        .spawn()
    {
        Ok(_) => wait_for_host_ready_ack(&ack_path, &token, CURRENT_VERSION, Duration::from_secs(15)),
        Err(_) => false,
    };

    if !launch_confirmed {
        // Pastikan proses baru (bila sempat hidup sebagian) berhenti dulu sebelum rollback
        signal_any_running_host_quit();
        let rb_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < rb_deadline && is_host_running() {
            std::thread::sleep(Duration::from_millis(150));
        }

        match rollback_from_backup(target_exe, &bak_path) {
            Ok(()) => {
                let _ = fs::remove_file(&lock_path);
                let _ = fs::remove_file(&ack_path);
                let _ = fs::remove_dir_all(engine_cache_dir());
                let _ = Command::new(target_exe).spawn();
                msg_box(
                    "Sigita Display — Update Di-Rollback Otomatis",
                    "Versi baru gagal mengonfirmasi kesiapan Host dalam batas waktu. Versi lama telah dikembalikan otomatis dari backup dan dijalankan ulang.",
                    MB_OK | MB_ICONERROR,
                );
            }
            Err(rb_err) => {
                // PENTING: PERTAHANKAN lock dalam status ROLLBACK_REQUIRED agar backup .bak 100% terlindungi!
                lock_rec.stage = UpdateStage::RollbackRequired;
                lock_rec.updater_pid = 0;
                let _ = write_lock_overwrite(&lock_path, &lock_rec);
                msg_box(
                    "Sigita Display — Rollback Gagal",
                    &format!(
                        "Versi baru gagal mengonfirmasi startup dan rollback otomatis gagal ({rb_err}).\n\nFile backup dilindungi di:\n{}\n\nSilakan klik 'Cek Update' untuk memulihkan otomatis atau salin file .bak tersebut menimpa sigita-display.exe.",
                        bak_path.display()
                    ),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
        return;
    }

    // 4. Host baru TERKONFIRMASI siap (token + versi + PID hidup cocok) -> lepas lock & hapus backup!
    let _ = fs::remove_file(&lock_path);
    let _ = fs::remove_file(&ack_path);
    let _ = fs::remove_file(&bak_path);

    let escaped = staged_self.to_string_lossy().replace('"', "");
    let script = format!("ping 127.0.0.1 -n 3 >nul & del /f /q \"{escaped}\" >nul 2>&1");
    let _ = std::os::windows::process::CommandExt::creation_flags(
        Command::new("cmd.exe").args(["/C", &script]),
        0x0800_0000,
    )
    .spawn();
}

fn wait_for_host_ready_ack(
    ack_path: &Path,
    expected_token: &str,
    expected_version: &str,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(ack_path) {
            match evaluate_ready_ack_content(&content, expected_token, expected_version) {
                ReadyAckStatus::Ready => return true,
                ReadyAckStatus::Failed(_) => return false,
                ReadyAckStatus::Pending => {}
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

/// Mengganti `target_exe` secara atomik pada volume yang sama (NTFS `ReplaceFileW`),
/// memverifikasi SHA-256 SEBELUM swap, dan MEMPERTAHANKAN file backup `.bak` hingga pemanggil
/// mengonfirmasi versi baru berhasil berjalan!
pub fn atomic_replace_keep_backup(
    staged_new: &Path,
    target_exe: &Path,
    expected_sha256: &str,
) -> Result<PathBuf, String> {
    let new_same_vol = sibling_with_suffix(target_exe, ".new");
    let bak_path = sibling_with_suffix(target_exe, ".bak");

    let _ = fs::remove_file(&new_same_vol);
    if bak_path.exists() {
        return Err(format!(
            "File backup {} masih ada dari transaksi sebelumnya; menolak menghapus backup demi keamanan.",
            bak_path.display()
        ));
    }

    // 1. Salin ke file .new di folder/volume yang SAMA dengan target_exe + flush ke disk!
    //    Jika komputer mati di tahap ini, target_exe asli 100% TIDAK TERSENTUH!
    fs::copy(staged_new, &new_same_vol)
        .map_err(|e| format!("Gagal menyalin file update ke folder target ({e})."))?;

    if let Ok(f) = fs::OpenOptions::new().write(true).open(&new_same_vol) {
        let _ = f.sync_all();
    }

    // 2. Wajib verifikasi SHA-256 pada file .new SEBELUM menyentuh target_exe!
    let actual_sha = sha256_file(&new_same_vol)?;
    if actual_sha != expected_sha256 {
        let _ = fs::remove_file(&new_same_vol);
        return Err("Verifikasi SHA-256 pada file staging lokal gagal.".to_string());
    }

    // 3. Atomic swap pada volume yang sama menggunakan Windows ReplaceFileW (tersedia sejak Win2000/Win7!)
    let target_w = to_wide_null(&target_exe.to_string_lossy());
    let new_w = to_wide_null(&new_same_vol.to_string_lossy());
    let bak_w = to_wide_null(&bak_path.to_string_lossy());

    let mut swapped = false;
    let mut last_err: u32 = 0;
    for _ in 0..12 {
        let ok = unsafe {
            ReplaceFileW(
                target_w.as_ptr(),
                new_w.as_ptr(),
                bak_w.as_ptr(),
                REPLACEFILE_WRITE_THROUGH,
                null(),
                null(),
            )
        };
        if ok != 0 {
            swapped = true;
            break;
        }
        last_err = unsafe { GetLastError() };
        std::thread::sleep(Duration::from_millis(250));
    }

    if !swapped {
        let _ = fs::remove_file(&new_same_vol);
        return Err(format!(
            "ReplaceFileW gagal (Windows error {last_err}); file mungkin sedang terkunci."
        ));
    }

    Ok(bak_path)
}

/// Mengembalikan `bak_path` menjadi `target_exe` secara atomik jika versi baru gagal berjalan.
pub fn rollback_from_backup(target_exe: &Path, bak_path: &Path) -> Result<(), String> {
    if !bak_path.exists() {
        return Err("File backup .bak tidak ditemukan.".to_string());
    }

    let target_w = to_wide_null(&target_exe.to_string_lossy());
    let bak_w = to_wide_null(&bak_path.to_string_lossy());
    for _ in 0..12 {
        let ok = unsafe {
            ReplaceFileW(
                target_w.as_ptr(),
                bak_w.as_ptr(),
                null(),
                REPLACEFILE_WRITE_THROUGH,
                null(),
                null(),
            )
        };
        if ok != 0 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    // Fallback rename jika target_exe hilang total
    if !target_exe.exists() {
        fs::rename(bak_path, target_exe)
            .map_err(|e| format!("Gagal memulihkan backup via rename: {e}"))?;
        return Ok(());
    }

    Err("Gagal memulihkan backup ke target_exe.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_works() {
        assert!(is_newer_version("1.0.0", "1.0.1"));
        assert!(is_newer_version("1.0.0", "v1.1.0"));
        assert!(is_newer_version("1.9.9", "2.0.0"));
        assert!(!is_newer_version("1.0.0", "1.0.0"));
        assert!(!is_newer_version("1.2.0", "1.1.9"));
    }

    #[test]
    fn sha256_matches_standard_vector() {
        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(
            h.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn parses_github_release_json_assets() {
        let sample = r#"{
          "tag_name": "v1.2.0",
          "body": "Perbaikan multi-GPU\nPeningkatan stabilitas",
          "assets": [
            {
              "name": "sigita-display.exe",
              "browser_download_url": "https://github.com/ardli-firman/sigita-display/releases/download/v1.2.0/sigita-display.exe"
            },
            {
              "name": "sigita-display.exe.sha256",
              "browser_download_url": "https://github.com/ardli-firman/sigita-display/releases/download/v1.2.0/sigita-display.exe.sha256"
            }
          ]
        }"#;
        let rel = parse_github_release_json(sample).unwrap();
        assert_eq!(rel.version, "1.2.0");
        assert_eq!(rel.tag, "v1.2.0");
        assert!(rel.exe_url.ends_with("/sigita-display.exe"));
        assert!(rel.sha256_url.unwrap().ends_with("/sigita-display.exe.sha256"));
        assert!(rel.notes.contains("Perbaikan multi-GPU"));
    }

    #[test]
    fn atomic_replace_keeps_backup_and_rolls_back_cleanly() {
        let tmp_dir =
            std::env::temp_dir().join(format!("sigita_atomic_replace_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let target = tmp_dir.join("sigita-display.exe");
        let staged = tmp_dir.join("staged.exe");
        fs::write(&target, b"OLD_VERSION_BYTES").unwrap();
        fs::write(&staged, b"NEW_VERSION_BYTES").unwrap();

        // 1. Checksum salah WAJIB ditolak sebelum menyentuh target!
        let bad = atomic_replace_keep_backup(
            &staged,
            &target,
            "0000000000000000000000000000000000000000000000000000000000000000",
        );
        assert!(bad.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"OLD_VERSION_BYTES");

        // 2. Checksum benar -> swap atomik + backup .bak tetap dipertahankan!
        let good_sha = sha256_file(&staged).unwrap();
        let bak = atomic_replace_keep_backup(&staged, &target, &good_sha).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"NEW_VERSION_BYTES");
        assert_eq!(fs::read(&bak).unwrap(), b"OLD_VERSION_BYTES");

        // 3. Simulasi versi baru gagal start -> rollback mengembalikan OLD_VERSION_BYTES!
        rollback_from_backup(&target, &bak).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"OLD_VERSION_BYTES");

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn sha256_parser_rejects_invalid_or_empty() {
        assert!(parse_sha256_text("").is_none());
        assert!(parse_sha256_text("not-a-hash  sigita-display.exe").is_none());
        assert_eq!(
            parse_sha256_text("BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD  sigita-display.exe"),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string())
        );
    }

    #[test]
    fn startup_cleanup_preserves_backup_during_active_update_and_allows_rollback() {
        let tmp_dir =
            std::env::temp_dir().join(format!("sigita_cleanup_lock_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let target = tmp_dir.join("sigita-display.exe");
        let staged = tmp_dir.join("staged.exe");
        let bak = sibling_with_suffix(&target, ".bak");
        let lock = tmp_dir.join("pending_update.lock");
        fs::write(&target, b"OLD_VERSION_BYTES").unwrap();
        fs::write(&staged, b"NEW_VERSION_BYTES").unwrap();

        let rec = UpdateLockRecord {
            stage: UpdateStage::WaitingAck,
            updater_pid: std::process::id(), // aktif hidup
            token: "tok-active".to_string(),
            target_exe: target.clone(),
            bak_path: bak.clone(),
        };
        create_update_lock(&lock, &rec).unwrap();

        let sha = sha256_file(&staged).unwrap();
        let bak_created = atomic_replace_keep_backup(&staged, &target, &sha).unwrap();
        assert_eq!(bak_created, bak);
        assert!(bak.exists());

        // Simulasi launcher baru startup ketika transaksi update MASIH aktif:
        // .bak WAJIB tetap ada dan TIDAK boleh dihapus!
        cleanup_stale_update_artifacts_with_lock(&target, &lock);
        assert!(bak.exists(), ".bak tidak boleh dihapus saat transaksi aktif");

        // Rollback HARUS berhasil mengembalikan versi lama!
        rollback_from_backup(&target, &bak).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"OLD_VERSION_BYTES");

        // .bak TANPA lock pun TIDAK BOLEH dihapus diam-diam oleh startup cleanup!
        let _ = fs::write(&bak, b"UNTRACKED_BACKUP");
        let _ = fs::remove_file(&lock);
        cleanup_stale_update_artifacts_with_lock(&target, &lock);
        assert!(bak.exists(), ".bak tanpa lock harus tetap dilindungi!");

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn readiness_ack_requires_matching_token_version_live_pid_and_healthy_state() {
        let my_pid = std::process::id();
        assert!(validate_ready_ack_content(
            &format!("tok-123|1.0.0|{my_pid}|active"),
            "tok-123",
            "1.0.0"
        ));
        assert!(validate_ready_ack_content(
            &format!("tok-123|1.0.0|{my_pid}|waiting_monitor"),
            "tok-123",
            "1.0.0"
        ));
        assert!(validate_ready_ack_content(
            &format!("tok-123|1.0.0|{my_pid}|reconnecting"),
            "tok-123",
            "1.0.0"
        ));

        // Field ke-5 berlebih WAJIB ditolak!
        assert!(!validate_ready_ack_content(
            &format!("tok-123|1.0.0|{my_pid}|active|unexpected"),
            "tok-123",
            "1.0.0"
        ));

        // Status error atau field ke-4 hilang WAJIB ditolak!
        assert!(!validate_ready_ack_content(
            &format!("tok-123|1.0.0|{my_pid}|browser_missing"),
            "tok-123",
            "1.0.0"
        ));
        assert!(!validate_ready_ack_content(
            &format!("tok-123|1.0.0|{my_pid}|webview_error"),
            "tok-123",
            "1.0.0"
        ));
        assert!(!validate_ready_ack_content(
            &format!("tok-123|1.0.0|{my_pid}|checking"),
            "tok-123",
            "1.0.0"
        ));
        assert!(!validate_ready_ack_content(
            &format!("tok-123|1.0.0|{my_pid}"),
            "tok-123",
            "1.0.0"
        ));
        assert!(!validate_ready_ack_content(
            &format!("tok-other|1.0.0|{my_pid}|active"),
            "tok-123",
            "1.0.0"
        ));
        assert!(!validate_ready_ack_content(
            &format!("tok-123|1.0.1|{my_pid}|active"),
            "tok-123",
            "1.0.0"
        ));
        assert!(!validate_ready_ack_content(
            "tok-123|1.0.0|0|active",
            "tok-123",
            "1.0.0"
        ));
    }

    #[test]
    fn failed_rollback_keeps_lock_and_blocks_second_update_from_deleting_backup() {
        let tmp_dir =
            std::env::temp_dir().join(format!("sigita_failed_rb_lock_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let target = tmp_dir.join("sigita-display.exe");
        let staged2 = tmp_dir.join("staged2.exe");
        let bak = sibling_with_suffix(&target, ".bak");
        let lock = tmp_dir.join("pending_update.lock");

        fs::write(&target, b"BROKEN_NEW").unwrap();
        fs::write(&staged2, b"SECOND_UPDATE").unwrap();
        fs::write(&bak, b"GOOD_OLD_BACKUP").unwrap();
        let rb_rec = UpdateLockRecord {
            stage: UpdateStage::RollbackRequired,
            updater_pid: 0,
            token: "tok-fail".to_string(),
            target_exe: target.clone(),
            bak_path: bak.clone(),
        };
        create_update_lock(&lock, &rb_rec).unwrap();

        // 1. Startup berikutnya TIDAK BOLEH menghapus .bak selama ROLLBACK_REQUIRED lock ada!
        cleanup_stale_update_artifacts_with_lock(&target, &lock);
        assert!(bak.exists());
        assert_eq!(fs::read(&bak).unwrap(), b"GOOD_OLD_BACKUP");

        // 2. Mencoba update KEDUA saat ROLLBACK_REQUIRED aktif WAJIB ditolak & .bak tetap utuh!
        let second_rec = UpdateLockRecord {
            stage: UpdateStage::Preparing,
            updater_pid: std::process::id(),
            token: "second-update".to_string(),
            target_exe: target.clone(),
            bak_path: bak.clone(),
        };
        assert!(create_update_lock(&lock, &second_rec).is_err());
        assert!(fs::read_to_string(&lock).unwrap().starts_with("ROLLBACK_REQUIRED|"));

        // 3. Bahkan atomic_replace_keep_backup menolak menghapus .bak yang masih ada!
        let sha2 = sha256_file(&staged2).unwrap();
        assert!(atomic_replace_keep_backup(&staged2, &target, &sha2).is_err());
        assert!(bak.exists());
        assert_eq!(fs::read(&bak).unwrap(), b"GOOD_OLD_BACKUP");

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn orphan_preparing_lock_from_dead_updater_is_auto_recovered_on_startup() {
        let tmp_dir =
            std::env::temp_dir().join(format!("sigita_orphan_prep_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let target = tmp_dir.join("sigita-display.exe");
        let new_file = sibling_with_suffix(&target, ".new");
        let bak = sibling_with_suffix(&target, ".bak");
        let lock = tmp_dir.join("pending_update.lock");

        fs::write(&target, b"ORIGINAL_EXE").unwrap();
        fs::write(&new_file, b"PARTIAL_NEW").unwrap();

        // Simulasi updater mati mendadak di tahap PREPARING (PID 0 = mati, belum menyentuh target)
        let orphan_rec = UpdateLockRecord {
            stage: UpdateStage::Preparing,
            updater_pid: 0,
            token: "tok-crashed-pre-swap".to_string(),
            target_exe: target.clone(),
            bak_path: bak.clone(),
        };
        create_update_lock(&lock, &orphan_rec).unwrap();

        // Startup berikutnya WAJIB otomatis membersihkan orphan PREPARING lock & .new
        cleanup_stale_update_artifacts_with_lock(&target, &lock);
        assert!(!lock.exists(), "Orphan PREPARING lock harus otomatis dibersihkan");
        assert!(!new_file.exists(), "Sisa file .new harus dibersihkan");

        // Update baru kini HARUS bisa membuat lock tanpa terblokir permanen!
        let fresh_rec = UpdateLockRecord {
            stage: UpdateStage::Preparing,
            updater_pid: std::process::id(),
            token: "tok-fresh".to_string(),
            target_exe: target.clone(),
            bak_path: bak,
        };
        assert!(create_update_lock(&lock, &fresh_rec).is_ok());

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn recovery_pair_uses_recorded_target_not_second_copy_and_rejects_mismatch() {
        let tmp_dir =
            std::env::temp_dir().join(format!("sigita_rec_pair_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        let dir_a = tmp_dir.join("copy_a");
        let dir_b = tmp_dir.join("copy_b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let exe_a = dir_a.join("sigita-display.exe");
        let bak_a = sibling_with_suffix(&exe_a, ".bak");
        let exe_b = dir_b.join("sigita-display.exe");
        fs::write(&exe_a, b"BROKEN_A").unwrap();
        fs::write(&bak_a, b"GOOD_A").unwrap();
        fs::write(&exe_b, b"COPY_B").unwrap();

        // 1. Jika pemulihan dijalankan dari exe_b, target HARUS tetap exe_a (sesuai lock!), BUKAN exe_b!
        let rec = UpdateLockRecord {
            stage: UpdateStage::RollbackRequired,
            updater_pid: 0,
            token: "tok-a".to_string(),
            target_exe: exe_a.clone(),
            bak_path: bak_a.clone(),
        };
        let resolved = resolve_recovery_pair(&exe_b, Some(&rec)).unwrap().unwrap();
        assert_eq!(resolved.0, exe_a);
        assert_eq!(resolved.1, bak_a);

        // 2. Jika lock menunjuk pasangan target & bak yang tidak cocok -> WAJIB error!
        let mismatched = UpdateLockRecord {
            stage: UpdateStage::RollbackRequired,
            updater_pid: 0,
            token: "tok-bad".to_string(),
            target_exe: exe_b.clone(),
            bak_path: bak_a.clone(),
        };
        assert!(resolve_recovery_pair(&exe_b, Some(&mismatched)).is_err());

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn atomic_lock_overwrite_preserves_old_lock_when_destination_locked_or_transitions_cleanly() {
        let tmp_dir =
            std::env::temp_dir().join(format!("sigita_atomic_lock_ov_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let lock = tmp_dir.join("pending_update.lock");
        let target = tmp_dir.join("sigita-display.exe");
        let bak = sibling_with_suffix(&target, ".bak");

        let rec1 = UpdateLockRecord {
            stage: UpdateStage::Preparing,
            updater_pid: std::process::id(),
            token: "tok-1".to_string(),
            target_exe: target.clone(),
            bak_path: bak.clone(),
        };
        create_update_lock(&lock, &rec1).unwrap();

        let rec2 = UpdateLockRecord {
            stage: UpdateStage::Swapping,
            updater_pid: std::process::id(),
            token: "tok-1".to_string(),
            target_exe: target,
            bak_path: bak,
        };
        write_lock_overwrite(&lock, &rec2).unwrap();
        let parsed = UpdateLockRecord::parse(&fs::read_to_string(&lock).unwrap()).unwrap();
        assert_eq!(parsed.stage, UpdateStage::Swapping);
        assert!(!sibling_with_suffix(&lock, ".tmp").exists());

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
