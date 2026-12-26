use std::ffi::c_void;
use std::io::{Read, Write};
use std::mem::{size_of, transmute};
use std::net::{TcpStream, ToSocketAddrs};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;
use url::Url;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{FreeLibrary, HMODULE, HWND, LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

pub const WM_APP_HEALTH_UPDATE: u32 = 0x8000 + 35;

/// Batas timeout baca respons HTTP/HTTPS dibuat toleran (8 detik) agar SIMRS yang agak lambat
/// (delay 3–6 detik) tidak salah dianggap offline.
const HTTP_CONNECT_TIMEOUT_MS: u64 = 4000;
const HTTP_READ_TIMEOUT_MS: u64 = 8000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthResult {
    Idle,
    Healthy,
    Unhealthy(String),
}

struct SharedHealthState {
    target_url: Option<String>,
    interval_secs: u32,
    stop: bool,
    generation: u64,
    last_result: HealthResult,
    consecutive_failures: u32,
}

/// Background HTTP/HTTPS Health Monitor ringan untuk Modern Engine.
/// - 100% di background thread (nol network I/O di Win32 UI thread).
/// - Memantau server SIMRS saat tampilan antrian sedang `Active` tanpa pernah menutup/mengganti
///   halaman web yang sudah tampil di TV (tahan AJAX gagal & delay sesaat).
/// - Butuh 2x gagal berturut-turut sebelum melaporkan gangguan agar kebal blip/delay singkat.
pub struct HealthMonitor {
    shared: Arc<(Mutex<SharedHealthState>, Condvar)>,
}

impl HealthMonitor {
    pub fn start(host_hwnd: HWND) -> Self {
        let raw_hwnd = host_hwnd.0 as isize;
        let shared = Arc::new((
            Mutex::new(SharedHealthState {
                target_url: None,
                interval_secs: 10,
                stop: false,
                generation: 0,
                last_result: HealthResult::Idle,
                consecutive_failures: 0,
            }),
            Condvar::new(),
        ));

        let worker_shared = Arc::clone(&shared);
        let _ = thread::Builder::new()
            .name("sigita-modern-health".to_string())
            .spawn(move || {
                let (ref lock, ref cvar) = *worker_shared;
                loop {
                    let (url_opt, interval_secs, gen_before, should_stop) = {
                        let mut st = lock.lock().unwrap();
                        while st.target_url.is_none() && !st.stop {
                            st = cvar.wait(st).unwrap();
                        }
                        (
                            st.target_url.clone(),
                            st.interval_secs.clamp(5, 60),
                            st.generation,
                            st.stop,
                        )
                    };

                    if should_stop {
                        break;
                    }

                    // Tunggu satu interval sebelum probe pertama agar tidak menggandakan request
                    // persis saat halaman WebView2 baru selesai dimuat.
                    {
                        let mut st = lock.lock().unwrap();
                        if !st.stop && st.generation == gen_before {
                            let (guard, _) = cvar
                                .wait_timeout(st, Duration::from_secs(interval_secs as u64))
                                .unwrap();
                            st = guard;
                        }
                        if st.stop || st.generation != gen_before || st.target_url.is_none() {
                            continue;
                        }
                    }

                    if let Some(url) = url_opt {
                        let probe_res = check_url_health(&url);
                        let notify = {
                            let mut st = lock.lock().unwrap();
                            if st.stop || st.generation != gen_before {
                                false
                            } else {
                                let prev = st.last_result.clone();
                                match probe_res {
                                    HealthResult::Healthy | HealthResult::Idle => {
                                        st.consecutive_failures = 0;
                                        st.last_result = HealthResult::Healthy;
                                        prev != HealthResult::Healthy
                                    }
                                    HealthResult::Unhealthy(reason) => {
                                        st.consecutive_failures =
                                            st.consecutive_failures.saturating_add(1);
                                        // Wajib 2x gagal berturut-turut agar kebal delay/blip sesaat
                                        if st.consecutive_failures >= 2 {
                                            let next = HealthResult::Unhealthy(reason);
                                            let changed = prev != next;
                                            st.last_result = next;
                                            changed
                                        } else {
                                            false
                                        }
                                    }
                                }
                            }
                        };

                        if notify && raw_hwnd != 0 {
                            unsafe {
                                let _ = PostMessageW(
                                    Some(HWND(raw_hwnd as *mut c_void)),
                                    WM_APP_HEALTH_UPDATE,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        }
                    }
                }
            });

        Self { shared }
    }

    pub fn set_target(&self, url: Option<String>, interval_secs: u32) {
        let (ref lock, ref cvar) = *self.shared;
        let mut st = lock.lock().unwrap();
        let norm_interval = interval_secs.clamp(5, 60);
        if st.target_url == url && st.interval_secs == norm_interval {
            return;
        }
        st.target_url = url.clone();
        st.interval_secs = norm_interval;
        st.generation = st.generation.wrapping_add(1);
        st.consecutive_failures = 0;
        st.last_result = if url.is_some() {
            HealthResult::Healthy
        } else {
            HealthResult::Idle
        };
        cvar.notify_all();
    }

    pub fn current_result(&self) -> HealthResult {
        let (ref lock, _) = *self.shared;
        lock.lock().unwrap().last_result.clone()
    }

    pub fn stop(&self) {
        let (ref lock, ref cvar) = *self.shared;
        let mut st = lock.lock().unwrap();
        st.stop = true;
        st.target_url = None;
        cvar.notify_all();
    }
}

impl Drop for HealthMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn check_url_health(valid_url: &str) -> HealthResult {
    let Ok(parsed) = Url::parse(valid_url) else {
        return HealthResult::Unhealthy("Format alamat URL tidak valid".to_string());
    };
    let Some(host) = parsed.host_str() else {
        return HealthResult::Unhealthy("Alamat server tidak valid".to_string());
    };
    let Some(port) = parsed.port_or_known_default() else {
        return HealthResult::Unhealthy("Port server tidak valid".to_string());
    };

    if parsed.scheme().eq_ignore_ascii_case("https") {
        if let Some(res) = check_https_via_winhttp(host, port, &request_path(&parsed)) {
            return res;
        }
        return check_tcp_only(host, port);
    }

    check_http_via_tcp(host, port, &request_path(&parsed))
}

fn request_path(parsed: &Url) -> String {
    match parsed.query() {
        Some(q) => format!("{}?{q}", parsed.path()),
        None => parsed.path().to_string(),
    }
}

fn connect_tcp(host: &str, port: u16) -> Result<TcpStream, String> {
    let addrs: Vec<_> = match (host, port).to_socket_addrs() {
        Ok(iter) => iter.collect(),
        Err(_) => return Err("Alamat server tidak dapat dijangkau".to_string()),
    };
    if addrs.is_empty() {
        return Err("Alamat server tidak ditemukan".to_string());
    }
    for addr in addrs {
        if let Ok(stream) =
            TcpStream::connect_timeout(&addr, Duration::from_millis(HTTP_CONNECT_TIMEOUT_MS))
        {
            return Ok(stream);
        }
    }
    Err("Server antrian tidak merespons".to_string())
}

fn check_tcp_only(host: &str, port: u16) -> HealthResult {
    match connect_tcp(host, port) {
        Ok(_) => HealthResult::Healthy,
        Err(reason) => HealthResult::Unhealthy(reason),
    }
}

fn check_http_via_tcp(host: &str, port: u16, path: &str) -> HealthResult {
    let mut stream = match connect_tcp(host, port) {
        Ok(s) => s,
        Err(reason) => return HealthResult::Unhealthy(reason),
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(HTTP_CONNECT_TIMEOUT_MS)));

    let host_header = if port == 80 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: Sigita-Display-Health/1.0\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return HealthResult::Unhealthy("Koneksi terputus saat mengirim permintaan".to_string());
    }

    let mut collected = Vec::with_capacity(256);
    let mut chunk = [0u8; 256];
    let deadline = std::time::Instant::now() + Duration::from_millis(HTTP_READ_TIMEOUT_MS);

    loop {
        if std::time::Instant::now() >= deadline {
            if collected.is_empty() {
                return HealthResult::Unhealthy("Waktu respons server habis (Timeout)".to_string());
            }
            break;
        }
        let rem = deadline
            .saturating_duration_since(std::time::Instant::now())
            .max(Duration::from_millis(50));
        let _ = stream.set_read_timeout(Some(rem));

        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(512usize.saturating_sub(collected.len()));
                collected.extend_from_slice(&chunk[..take]);
                if collected.contains(&b'\n') || collected.len() >= 512 {
                    break;
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if collected.is_empty() {
                    return HealthResult::Unhealthy(
                        "Waktu respons server habis (Timeout)".to_string(),
                    );
                }
                break;
            }
            Err(_) => {
                if collected.is_empty() {
                    return HealthResult::Unhealthy(
                        "Koneksi terputus saat membaca respons".to_string(),
                    );
                }
                break;
            }
        }
    }

    if collected.is_empty() {
        return HealthResult::Unhealthy("Server menutup koneksi tanpa respons".to_string());
    }
    let head = String::from_utf8_lossy(&collected);
    evaluate_http_response_head(&head)
}

pub fn evaluate_http_response_head(response_head: &str) -> HealthResult {
    match parse_http_status_code(response_head) {
        Some(code) if code >= 400 => {
            HealthResult::Unhealthy(format!("Server mengembalikan error HTTP {code}"))
        }
        Some(code) if code >= 100 => HealthResult::Healthy,
        _ => HealthResult::Unhealthy("Respons server bukan HTTP yang valid".to_string()),
    }
}

fn parse_http_status_code(response_head: &str) -> Option<u16> {
    let first_line = response_head.lines().next()?.trim();
    if !first_line.starts_with("HTTP/") {
        return None;
    }
    let mut parts = first_line.split_whitespace();
    let _proto = parts.next()?;
    let code = parts.next()?.parse::<u16>().ok()?;
    if (100..=599).contains(&code) {
        Some(code)
    } else {
        None
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Probe HTTPS status code via `winhttp.dll` (load dinamis).
fn check_https_via_winhttp(host: &str, port: u16, path: &str) -> Option<HealthResult> {
    const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_OPTION_SECURE_PROTOCOLS: u32 = 84;
    const WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2: u32 = 0x0800;
    const WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3: u32 = 0x2000;
    const WINHTTP_OPTION_SECURITY_FLAGS: u32 = 31;
    const SECURITY_FLAG_IGNORE_ALL_CERT_ERRORS: u32 = 0x3300;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

    struct DllGuard(HMODULE);
    impl Drop for DllGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }

    let dll_w = to_wide_null("winhttp.dll");
    unsafe {
        let hmod = LoadLibraryW(PCWSTR(dll_w.as_ptr())).ok()?;
        let _dll_guard = DllGuard(hmod);

        macro_rules! load_sym {
            ($name:expr, $ty:ty) => {{
                match GetProcAddress(hmod, windows::core::PCSTR($name.as_ptr())) {
                    Some(p) => transmute::<_, $ty>(p),
                    None => return None,
                }
            }};
        }

        type FnOpen = unsafe extern "system" fn(*const u16, u32, *const u16, *const u16, u32) -> *mut c_void;
        type FnSetTimeouts = unsafe extern "system" fn(*mut c_void, i32, i32, i32, i32) -> i32;
        type FnSetOption = unsafe extern "system" fn(*mut c_void, u32, *const c_void, u32) -> i32;
        type FnConnect = unsafe extern "system" fn(*mut c_void, *const u16, u16, u32) -> *mut c_void;
        type FnOpenReq = unsafe extern "system" fn(
            *mut c_void,
            *const u16,
            *const u16,
            *const u16,
            *const u16,
            *const *const u16,
            u32,
        ) -> *mut c_void;
        type FnSendReq = unsafe extern "system" fn(*mut c_void, *const u16, u32, *mut c_void, u32, u32, usize) -> i32;
        type FnRecvResp = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
        type FnQueryHeaders = unsafe extern "system" fn(*mut c_void, u32, *const u16, *mut c_void, *mut u32, *mut u32) -> i32;
        type FnClose = unsafe extern "system" fn(*mut c_void) -> i32;

        let f_open: FnOpen = load_sym!(b"WinHttpOpen\0", FnOpen);
        let f_timeouts: FnSetTimeouts = load_sym!(b"WinHttpSetTimeouts\0", FnSetTimeouts);
        let f_set_opt: FnSetOption = load_sym!(b"WinHttpSetOption\0", FnSetOption);
        let f_connect: FnConnect = load_sym!(b"WinHttpConnect\0", FnConnect);
        let f_open_req: FnOpenReq = load_sym!(b"WinHttpOpenRequest\0", FnOpenReq);
        let f_send: FnSendReq = load_sym!(b"WinHttpSendRequest\0", FnSendReq);
        let f_recv: FnRecvResp = load_sym!(b"WinHttpReceiveResponse\0", FnRecvResp);
        let f_query: FnQueryHeaders = load_sym!(b"WinHttpQueryHeaders\0", FnQueryHeaders);
        let f_close: FnClose = load_sym!(b"WinHttpCloseHandle\0", FnClose);

        let ua_w = to_wide_null("Sigita-Display-Health/1.0");
        let h_session = f_open(ua_w.as_ptr(), WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, null(), null(), 0);
        if h_session.is_null() {
            return None;
        }
        let _ = f_timeouts(
            h_session,
            HTTP_CONNECT_TIMEOUT_MS as i32,
            HTTP_CONNECT_TIMEOUT_MS as i32,
            HTTP_CONNECT_TIMEOUT_MS as i32,
            HTTP_READ_TIMEOUT_MS as i32,
        );
        let protos = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
        if f_set_opt(
            h_session,
            WINHTTP_OPTION_SECURE_PROTOCOLS,
            &protos as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        ) == 0
        {
            let tls12 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2;
            let _ = f_set_opt(
                h_session,
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                &tls12 as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            );
        }

        let host_w = to_wide_null(host);
        let h_connect = f_connect(h_session, host_w.as_ptr(), port, 0);
        if h_connect.is_null() {
            f_close(h_session);
            return Some(HealthResult::Unhealthy("Gagal membuka koneksi HTTPS".to_string()));
        }

        let verb_w = to_wide_null("GET");
        let path_w = to_wide_null(path);
        let h_req = f_open_req(
            h_connect,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        );
        if h_req.is_null() {
            f_close(h_connect);
            f_close(h_session);
            return Some(HealthResult::Unhealthy("Gagal menyiapkan permintaan HTTPS".to_string()));
        }

        // Banyak SIMRS lokal memakai self-signed SSL; abaikan error sertifikat saat health probe
        let sec_flags = SECURITY_FLAG_IGNORE_ALL_CERT_ERRORS;
        let _ = f_set_opt(
            h_req,
            WINHTTP_OPTION_SECURITY_FLAGS,
            &sec_flags as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        );

        let result = if f_send(h_req, null(), 0, null_mut(), 0, 0, 0) == 0
            || f_recv(h_req, null_mut()) == 0
        {
            HealthResult::Unhealthy("Server HTTPS tidak merespons".to_string())
        } else {
            let mut status_code: u32 = 0;
            let mut buf_len = size_of::<u32>() as u32;
            if f_query(
                h_req,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                &mut status_code as *mut u32 as *mut c_void,
                &mut buf_len,
                null_mut(),
            ) == 0
            {
                HealthResult::Unhealthy("Gagal membaca status respons HTTPS".to_string())
            } else if status_code >= 400 {
                HealthResult::Unhealthy(format!("Server mengembalikan error HTTP {status_code}"))
            } else if status_code >= 100 {
                HealthResult::Healthy
            } else {
                HealthResult::Unhealthy("Status respons HTTPS tidak valid".to_string())
            }
        };

        f_close(h_req);
        f_close(h_connect);
        f_close(h_session);
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn evaluates_http_500_502_503_504_and_200_strictly() {
        assert_eq!(
            evaluate_http_response_head("HTTP/1.1 200 OK\r\n"),
            HealthResult::Healthy
        );
        assert_eq!(
            evaluate_http_response_head("HTTP/1.1 302 Found\r\n"),
            HealthResult::Healthy
        );
        assert!(matches!(
            evaluate_http_response_head("HTTP/1.1 500 Internal Server Error\r\n"),
            HealthResult::Unhealthy(_)
        ));
        assert!(matches!(
            evaluate_http_response_head("HTTP/1.1 502 Bad Gateway\r\n"),
            HealthResult::Unhealthy(_)
        ));
        assert!(matches!(
            evaluate_http_response_head("HTTP/1.1 504 Gateway Timeout\r\n"),
            HealthResult::Unhealthy(_)
        ));
    }

    #[test]
    fn handles_split_tcp_http_status_line_correctly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 512];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(b"HTTP/1.1 ");
                let _ = stream.flush();
                thread::sleep(Duration::from_millis(80));
                let _ = stream.write_all(b"200 OK\r\nContent-Length: 2\r\n\r\nOK");
                let _ = stream.flush();
            }
        });

        let res = check_url_health(&format!("http://127.0.0.1:{port}/antrian"));
        let _ = handle.join();
        assert_eq!(res, HealthResult::Healthy);
    }
}
