use std::ffi::c_void;
use std::io::{Read, Write};
use std::mem::{size_of, transmute};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{FreeLibrary, HWND};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::autostart::to_wide_null;
use crate::config::parse_host_port;

pub const WM_APP_HEALTH_UPDATE: u32 = 0x8000 + 60;

/// Total batas waktu seluruh probe (termasuk DNS, multi-IP connect, dan seluruh fase WinHTTP)
/// dikunci ketat <= 8 detik agar tidak pernah melampaui jendela ACK updater (15 dtk).
const TOTAL_PROBE_BUDGET_MS: u64 = 8000;
const PER_ADDR_CONNECT_CAP_MS: u64 = 2500;
const MAX_INFLIGHT_DNS_LOOKUPS: usize = 4;

static INFLIGHT_DNS_LOOKUPS: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthResult {
    /// Pemeriksaan awal sedang berjalan di background thread (tidak memblokir UI thread!).
    Checking,
    Healthy,
    /// Port HTTPS terbuka namun status HTTP / sertifikat tidak dapat diverifikasi (WinHTTP gagal dimuat).
    Unverified(String),
    Unhealthy(String),
}

struct SharedHealthState {
    main_urls: Vec<String>,
    api_urls: Vec<String>,
    interval_secs: u32,
    allow_insecure_https: bool,
    stop: bool,
    generation: u64,
    last_result: HealthResult,
    consecutive_failures: u32,
}

/// 100% Non-Blocking Background Health Monitor untuk Legacy Engine.
/// - ZERO network I/O di Win32 UI thread (tray & settings selalu responsif walau LAN/DNS bermasalah!).
/// - Menggunakan Condvar agar perubahan target / reload langsung memicu probe instan.
/// - Memvalidasi status HTTP (< 400) untuk `http://` maupun `https://` (via dynamic WinHTTP) pada
///   URL halaman utama DAN opsional `health_check_url` (endpoint API/data SIMRS).
pub struct HealthMonitor {
    shared: Arc<(Mutex<SharedHealthState>, Condvar)>,
}

impl HealthMonitor {
    pub fn start(host_hwnd: HWND) -> Self {
        let shared = Arc::new((
            Mutex::new(SharedHealthState {
                main_urls: Vec::new(),
                api_urls: Vec::new(),
                interval_secs: 5,
                allow_insecure_https: false,
                stop: false,
                generation: 0,
                last_result: HealthResult::Checking,
                consecutive_failures: 0,
            }),
            Condvar::new(),
        ));

        let worker_shared = Arc::clone(&shared);
        let _ = thread::Builder::new()
            .name("sigita-legacy-health".to_string())
            .spawn(move || {
                let (ref lock, ref cvar) = *worker_shared;
                loop {
                    let (main_urls, api_urls, interval_secs, allow_insecure, gen_before, should_stop) = {
                        let mut st = lock.lock().unwrap();
                        while st.main_urls.is_empty() && st.api_urls.is_empty() && !st.stop {
                            st = cvar.wait(st).unwrap();
                        }
                        (
                            st.main_urls.clone(),
                            st.api_urls.clone(),
                            st.interval_secs.clamp(2, 60),
                            st.allow_insecure_https,
                            st.generation,
                            st.stop,
                        )
                    };

                    if should_stop {
                        break;
                    }

                    if !main_urls.is_empty() || !api_urls.is_empty() {
                        let probe_res =
                            check_targets_and_api_health(&main_urls, &api_urls, allow_insecure);
                        let notify = {
                            let mut st = lock.lock().unwrap();
                            if st.stop || st.generation != gen_before {
                                false
                            } else {
                                let prev = st.last_result.clone();
                                match probe_res {
                                    HealthResult::Healthy => {
                                        st.consecutive_failures = 0;
                                        st.last_result = HealthResult::Healthy;
                                        prev != HealthResult::Healthy
                                    }
                                    HealthResult::Unverified(reason) => {
                                        let next = HealthResult::Unverified(reason);
                                        let changed = prev != next;
                                        st.last_result = next;
                                        changed
                                    }
                                    HealthResult::Unhealthy(reason) => {
                                        st.consecutive_failures =
                                            st.consecutive_failures.saturating_add(1);
                                        // Saat awal Checking -> langsung lapor Unhealthy;
                                        // Saat sedang Healthy -> butuh 2x gagal berturut-turut agar kebal blip 1 dtk.
                                        let threshold_met = prev == HealthResult::Checking
                                            || matches!(prev, HealthResult::Unhealthy(_))
                                            || st.consecutive_failures >= 2;
                                        if threshold_met {
                                            let next = HealthResult::Unhealthy(reason);
                                            let changed = prev != next;
                                            st.last_result = next;
                                            changed
                                        } else {
                                            false
                                        }
                                    }
                                    HealthResult::Checking => false,
                                }
                            }
                        };

                        if notify && host_hwnd != 0 {
                            unsafe {
                                PostMessageW(host_hwnd, WM_APP_HEALTH_UPDATE, 0, 0);
                            }
                        }
                    }

                    // Tunggu interval berikutnya, atau langsung bangun jika target berubah / stop
                    let st = lock.lock().unwrap();
                    if !st.stop && st.generation == gen_before {
                        let _ = cvar
                            .wait_timeout(st, Duration::from_secs(interval_secs as u64))
                            .unwrap();
                    }
                }
            });

        Self { shared }
    }

    pub fn set_targets(
        &self,
        main_urls: Vec<String>,
        api_urls: Vec<String>,
        interval_secs: u32,
        allow_insecure_https: bool,
        force_recheck: bool,
    ) {
        let (ref lock, ref cvar) = *self.shared;
        let mut st = lock.lock().unwrap();
        let changed = st.main_urls != main_urls
            || st.api_urls != api_urls
            || st.allow_insecure_https != allow_insecure_https
            || force_recheck;
        st.interval_secs = interval_secs.clamp(2, 60);
        if changed {
            st.main_urls = main_urls;
            st.api_urls = api_urls;
            st.allow_insecure_https = allow_insecure_https;
            st.consecutive_failures = 0;
            st.last_result = HealthResult::Checking;
            st.generation = st.generation.wrapping_add(1);
            cvar.notify_all();
        }
    }

    pub fn current_result(&self) -> HealthResult {
        self.shared.0.lock().unwrap().last_result.clone()
    }

    pub fn stop(&self) {
        let (ref lock, ref cvar) = *self.shared;
        let mut st = lock.lock().unwrap();
        st.stop = true;
        cvar.notify_all();
    }
}

impl Drop for HealthMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn check_targets_and_api_health(
    main_urls: &[String],
    api_urls: &[String],
    allow_insecure_https: bool,
) -> HealthResult {
    let total_deadline = Instant::now() + Duration::from_millis(TOTAL_PROBE_BUDGET_MS);
    let mut unverified_reason: Option<String> = None;
    for url in main_urls {
        match check_url_health_inner(url, allow_insecure_https, false, total_deadline) {
            HealthResult::Unhealthy(r) => return HealthResult::Unhealthy(r),
            HealthResult::Unverified(r) => {
                if unverified_reason.is_none() {
                    unverified_reason = Some(r);
                }
            }
            HealthResult::Healthy | HealthResult::Checking => {}
        }
    }
    // Khusus endpoint API terkonfigurasi (`health_check_url`): tolak redirect 3xx sebagai Unverified!
    for url in api_urls {
        match check_url_health_inner(url, allow_insecure_https, true, total_deadline) {
            HealthResult::Unhealthy(r) => return HealthResult::Unhealthy(r),
            HealthResult::Unverified(r) => {
                if unverified_reason.is_none() {
                    unverified_reason = Some(r);
                }
            }
            HealthResult::Healthy | HealthResult::Checking => {}
        }
    }
    if let Some(r) = unverified_reason {
        HealthResult::Unverified(r)
    } else {
        HealthResult::Healthy
    }
}

#[cfg(test)]
pub fn check_targets_health(urls: &[String], allow_insecure_https: bool) -> HealthResult {
    check_targets_and_api_health(urls, &[], allow_insecure_https)
}

#[cfg(test)]
pub fn check_url_health(valid_url: &str) -> HealthResult {
    check_url_health_inner(
        valid_url,
        false,
        false,
        Instant::now() + Duration::from_millis(TOTAL_PROBE_BUDGET_MS),
    )
}

/// Membagi sisa budget waktu ke 4 fase WinHTTP (resolve, connect, send, receive) sehingga
/// TOTAL akumulasi seluruh fase dijamin `<= rem_ms`.
pub fn split_winhttp_timeouts(rem_ms: i32) -> Option<(i32, i32, i32, i32)> {
    if rem_ms < 400 {
        return None;
    }
    let resolve = ((rem_ms as i64 * 20) / 100).clamp(100, 1500) as i32;
    let connect = ((rem_ms as i64 * 25) / 100).clamp(100, 2000) as i32;
    let send = ((rem_ms as i64 * 15) / 100).clamp(100, 1000) as i32;
    let recv = (rem_ms - resolve - connect - send).max(100);
    let total = resolve + connect + send + recv;
    let adj_recv = if total > rem_ms {
        (recv - (total - rem_ms)).max(50)
    } else {
        recv
    };
    Some((resolve, connect, send, adj_recv))
}

/// Resolusi DNS berbatas waktu (fast-path nol-thread untuk IP LAN seperti `192.168.x.x`).
fn resolve_socket_addrs_with_timeout(
    host: &str,
    port: u16,
    deadline: Instant,
) -> Result<Vec<SocketAddr>, String> {
    let trimmed = host.trim_matches(|c| c == '[' || c == ']');
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(format!(
            "Waktu resolusi DNS '{host}' habis (Timeout)"
        ));
    }

    // Batasi jumlah thread DNS in-flight (<= MAX_INFLIGHT_DNS_LOOKUPS) agar DNS blackholed
    // pada kiosk 24/7 tidak pernah menimbulkan thread leak tak terbatas!
    let prev = INFLIGHT_DNS_LOOKUPS.fetch_add(1, Ordering::AcqRel);
    if prev >= MAX_INFLIGHT_DNS_LOOKUPS {
        INFLIGHT_DNS_LOOKUPS.fetch_sub(1, Ordering::AcqRel);
        return Err(format!(
            "Resolusi DNS '{host}' sedang padat / timeout berulang"
        ));
    }

    struct DnsSlotGuard;
    impl Drop for DnsSlotGuard {
        fn drop(&mut self) {
            INFLIGHT_DNS_LOOKUPS.fetch_sub(1, Ordering::AcqRel);
        }
    }

    let dns_budget = rem.min(Duration::from_millis(PER_ADDR_CONNECT_CAP_MS));
    let host_owned = trimmed.to_string();
    let (tx, rx) = mpsc::channel();
    let spawn_res = thread::Builder::new()
        .name("sigita-legacy-dns".to_string())
        .spawn(move || {
            let _guard = DnsSlotGuard;
            let res = (host_owned.as_str(), port)
                .to_socket_addrs()
                .map(|it| it.collect::<Vec<_>>());
            let _ = tx.send(res);
        });
    if spawn_res.is_err() {
        INFLIGHT_DNS_LOOKUPS.fetch_sub(1, Ordering::AcqRel);
        return Err(format!("Gagal memulai resolusi DNS '{host}'"));
    }

    match rx.recv_timeout(dns_budget) {
        Ok(Ok(addrs)) if !addrs.is_empty() => Ok(addrs),
        Ok(_) => Err(format!("Host '{host}' tidak ditemukan (cek jaringan LAN)")),
        Err(_) => Err(format!("Waktu resolusi DNS '{host}' habis (Timeout)")),
    }
}

/// Mengecek kesehatan server antrian lokal (dijalankan HANYA dari background thread!):
/// - Seluruh rangkaian DNS + connect multi-IP + HTTP/HTTPS read dibatasi oleh `deadline` (<= 8 dtk).
/// - `http://`: TCP connect + HTTP `GET` + validasi status HTTP `< 400`.
/// - `https://`: validasi status HTTP `< 400` + sertifikat ketat via dynamic `winhttp.dll`;
///   bila WinHTTP tak tersedia, mengembalikan `Unverified` (BUKAN `Healthy`).
fn check_url_health_inner(
    valid_url: &str,
    allow_insecure_https: bool,
    reject_redirect: bool,
    deadline: Instant,
) -> HealthResult {
    if Instant::now() >= deadline {
        return HealthResult::Unhealthy("Waktu respons server habis (Timeout)".to_string());
    }

    if valid_url.starts_with("https://") {
        if let Some(res) =
            check_https_via_winhttp(valid_url, allow_insecure_https, reject_redirect, deadline)
        {
            return res;
        }
    }

    let Some((host, port)) = parse_host_port(valid_url) else {
        return HealthResult::Unhealthy("Format URL tidak valid".to_string());
    };

    let addrs = match resolve_socket_addrs_with_timeout(&host, port, deadline) {
        Ok(a) => a,
        Err(reason) => return HealthResult::Unhealthy(reason),
    };

    let mut stream_opt = None;
    for addr in addrs {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return HealthResult::Unhealthy(format!(
                "Waktu koneksi ke {host}:{port} habis (Timeout)"
            ));
        }
        let step = rem.min(Duration::from_millis(PER_ADDR_CONNECT_CAP_MS));
        if let Ok(s) = TcpStream::connect_timeout(&addr, step) {
            stream_opt = Some(s);
            break;
        }
    }

    let Some(mut stream) = stream_opt else {
        return HealthResult::Unhealthy(format!(
            "Server {host}:{port} tidak merespons (koneksi terputus)"
        ));
    };

    if valid_url.starts_with("https://") {
        // Port 443 terbuka, namun WinHTTP gagal/tidak tersedia -> JANGAN laporkan Healthy!
        return HealthResult::Unverified(format!(
            "Port HTTPS {host}:{port} terbuka, namun sertifikat & status HTTP tidak terverifikasi (WinHTTP tidak tersedia)"
        ));
    }

    let rem_write = deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_millis(PER_ADDR_CONNECT_CAP_MS))
        .max(Duration::from_millis(100));
    let _ = stream.set_write_timeout(Some(rem_write));

    let path = extract_http_path(valid_url);
    let host_header = if port == 80 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: Sigita-Display-Health/1.0\r\nConnection: close\r\n\r\n"
    );

    if stream.write_all(req.as_bytes()).is_err() {
        return HealthResult::Unhealthy(
            "Koneksi ke server terputus saat mengirim permintaan".to_string(),
        );
    }

    let mut collected = Vec::with_capacity(256);
    let mut chunk = [0u8; 256];

    loop {
        if Instant::now() >= deadline {
            if collected.is_empty() {
                return HealthResult::Unhealthy("Waktu respons server habis (Timeout)".to_string());
            }
            break;
        }
        let rem = deadline
            .saturating_duration_since(Instant::now())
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
                        "Koneksi ke server terputus saat membaca respons".to_string(),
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
    evaluate_http_response_head_with_mode(&head, reject_redirect)
}

#[cfg(test)]
pub fn evaluate_http_response_head(response_head: &str) -> HealthResult {
    evaluate_http_response_head_with_mode(response_head, false)
}

/// Evaluasi ketat baris status HTTP:
/// - Respons bukan HTTP valid -> Unhealthy!
/// - Status >= 400 (404, 500, 502, 503, dll) -> Unhealthy!
/// - Status 3xx (selain 304) pada endpoint API (`reject_redirect`) -> Unverified!
/// - Status 100..399 -> Healthy!
pub fn evaluate_http_response_head_with_mode(
    response_head: &str,
    reject_redirect: bool,
) -> HealthResult {
    match parse_http_status_code(response_head) {
        Some(code) if code >= 400 => {
            HealthResult::Unhealthy(format!("Server mengembalikan error HTTP {code}"))
        }
        Some(code) if reject_redirect && (300..400).contains(&code) && code != 304 => {
            HealthResult::Unverified(format!(
                "Endpoint API mengembalikan redirect HTTP {code} yang belum terverifikasi"
            ))
        }
        Some(code) if code >= 100 => HealthResult::Healthy,
        _ => HealthResult::Unhealthy("Respons server bukan HTTP yang valid".to_string()),
    }
}

/// Probe HTTPS status code menggunakan `winhttp.dll` yang dimuat dinamis (nol static import Win7).
/// Total akumulasi 4 fase timeout WinHTTP dikunci ketat `<= rem_ms`.
fn check_https_via_winhttp(
    valid_url: &str,
    allow_insecure_https: bool,
    reject_redirect: bool,
    deadline: Instant,
) -> Option<HealthResult> {
    let rem_ms = deadline.saturating_duration_since(Instant::now()).as_millis() as i32;
    let Some((resolve_ms, connect_ms, send_ms, recv_ms)) = split_winhttp_timeouts(rem_ms) else {
        return Some(HealthResult::Unhealthy(
            "Waktu respons server habis (Timeout)".to_string(),
        ));
    };

    const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_OPTION_SECURE_PROTOCOLS: u32 = 84;
    const WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2: u32 = 0x0800;
    const WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3: u32 = 0x2000;
    const WINHTTP_OPTION_SECURITY_FLAGS: u32 = 31;
    const SECURITY_FLAG_IGNORE_ALL_CERT_ERRORS: u32 = 0x3300;
    const WINHTTP_OPTION_DISABLE_FEATURE: u32 = 63;
    const WINHTTP_DISABLE_REDIRECTS: u32 = 0x0000_0002;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

    let (host, port) = parse_host_port(valid_url)?;
    let path = extract_http_path(valid_url);

    unsafe {
        let dll = to_wide_null("winhttp.dll");
        let hmod = LoadLibraryW(dll.as_ptr());
        if hmod == 0 {
            return None;
        }

        macro_rules! load_sym {
            ($name:expr, $ty:ty) => {{
                match GetProcAddress(hmod, $name.as_ptr()) {
                    Some(p) => transmute::<_, $ty>(p),
                    None => {
                        FreeLibrary(hmod);
                        return None;
                    }
                }
            }};
        }

        let open = load_sym!(
            b"WinHttpOpen\0",
            unsafe extern "system" fn(*const u16, u32, *const u16, *const u16, u32) -> *mut c_void
        );
        let set_option = load_sym!(
            b"WinHttpSetOption\0",
            unsafe extern "system" fn(*mut c_void, u32, *const c_void, u32) -> i32
        );
        let set_timeouts = load_sym!(
            b"WinHttpSetTimeouts\0",
            unsafe extern "system" fn(*mut c_void, i32, i32, i32, i32) -> i32
        );
        let connect = load_sym!(
            b"WinHttpConnect\0",
            unsafe extern "system" fn(*mut c_void, *const u16, u16, u32) -> *mut c_void
        );
        let open_req = load_sym!(
            b"WinHttpOpenRequest\0",
            unsafe extern "system" fn(
                *mut c_void,
                *const u16,
                *const u16,
                *const u16,
                *const u16,
                *const *const u16,
                u32,
            ) -> *mut c_void
        );
        let send_req = load_sym!(
            b"WinHttpSendRequest\0",
            unsafe extern "system" fn(*mut c_void, *const u16, u32, *mut c_void, u32, u32, usize) -> i32
        );
        let recv_resp = load_sym!(
            b"WinHttpReceiveResponse\0",
            unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32
        );
        let query_hdr = load_sym!(
            b"WinHttpQueryHeaders\0",
            unsafe extern "system" fn(*mut c_void, u32, *const u16, *mut c_void, *mut u32, *mut u32) -> i32
        );
        let close_h = load_sym!(
            b"WinHttpCloseHandle\0",
            unsafe extern "system" fn(*mut c_void) -> i32
        );

        let ua = to_wide_null("Sigita-Display-Health/1.0");
        let session = open(ua.as_ptr(), WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, null(), null(), 0);
        if session.is_null() {
            FreeLibrary(hmod);
            return None;
        }

        let tls = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
        if set_option(
            session,
            WINHTTP_OPTION_SECURE_PROTOCOLS,
            &tls as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        ) == 0
        {
            let tls12 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2;
            let _ = set_option(
                session,
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                &tls12 as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            );
        }
        if set_timeouts(session, resolve_ms, connect_ms, send_ms, recv_ms) == 0 {
            close_h(session);
            FreeLibrary(hmod);
            return None;
        }

        let host_w = to_wide_null(&host);
        let conn = connect(session, host_w.as_ptr(), port, 0);
        if conn.is_null() {
            close_h(session);
            FreeLibrary(hmod);
            return Some(HealthResult::Unhealthy(format!("Gagal terhubung ke {host}:{port}")));
        }

        let method_w = to_wide_null("GET");
        let path_w = to_wide_null(path);
        let req = open_req(
            conn,
            method_w.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        );
        if req.is_null() {
            close_h(conn);
            close_h(session);
            FreeLibrary(hmod);
            return None;
        }

        if reject_redirect {
            let disable_redir = WINHTTP_DISABLE_REDIRECTS;
            if set_option(
                req,
                WINHTTP_OPTION_DISABLE_FEATURE,
                &disable_redir as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            ) == 0
            {
                close_h(req);
                close_h(conn);
                close_h(session);
                FreeLibrary(hmod);
                return None;
            }
        }

        if allow_insecure_https {
            let sec_flags = SECURITY_FLAG_IGNORE_ALL_CERT_ERRORS;
            let _ = set_option(
                req,
                WINHTTP_OPTION_SECURITY_FLAGS,
                &sec_flags as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            );
        }

        let result = if send_req(req, null(), 0, null_mut(), 0, 0, 0) != 0
            && recv_resp(req, null_mut()) != 0
        {
            let mut status_code: u32 = 0;
            let mut len = size_of::<u32>() as u32;
            if query_hdr(
                req,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                &mut status_code as *mut u32 as *mut c_void,
                &mut len,
                null_mut(),
            ) != 0
            {
                if status_code >= 400 {
                    Some(HealthResult::Unhealthy(format!(
                        "Server HTTPS mengembalikan error HTTP {status_code}"
                    )))
                } else if reject_redirect && (300..400).contains(&status_code) && status_code != 304
                {
                    Some(HealthResult::Unverified(format!(
                        "Endpoint API HTTPS mengembalikan redirect HTTP {status_code} yang belum terverifikasi"
                    )))
                } else if status_code >= 100 {
                    Some(HealthResult::Healthy)
                } else {
                    Some(HealthResult::Unhealthy(
                        "Status respons HTTPS tidak valid".to_string(),
                    ))
                }
            } else {
                Some(HealthResult::Unhealthy(
                    "Respons HTTPS tidak memiliki status code valid".to_string(),
                ))
            }
        } else {
            Some(HealthResult::Unhealthy(format!(
                "Server HTTPS {host}:{port} tidak merespons atau sertifikat tidak valid"
            )))
        };

        close_h(req);
        close_h(conn);
        close_h(session);
        FreeLibrary(hmod);
        result
    }
}

fn extract_http_path(valid_url: &str) -> &str {
    let Some((_, rest)) = valid_url.split_once("://") else {
        return "/";
    };
    match rest.find('/') {
        Some(idx) => &rest[idx..],
        None => "/",
    }
}

pub fn parse_http_status_code(response_head: &str) -> Option<u16> {
    let first_line = response_head.lines().next()?;
    let mut parts = first_line.split_whitespace();
    let proto = parts.next()?;
    if !proto.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_http_status_codes_strictly() {
        assert_eq!(
            evaluate_http_response_head("HTTP/1.1 200 OK\r\n"),
            HealthResult::Healthy
        );
        assert_eq!(
            evaluate_http_response_head("HTTP/1.1 302 Found\r\n"),
            HealthResult::Healthy
        );
        assert!(matches!(
            evaluate_http_response_head("HTTP/1.1 404 Not Found\r\n"),
            HealthResult::Unhealthy(_)
        ));
        assert!(matches!(
            evaluate_http_response_head("HTTP/1.1 500 Internal Server Error\r\n"),
            HealthResult::Unhealthy(_)
        ));
        assert!(matches!(
            evaluate_http_response_head("HTTP/1.0 503 Service Unavailable\r\n"),
            HealthResult::Unhealthy(_)
        ));
        assert!(matches!(
            evaluate_http_response_head("CORRUPTED NON-HTTP PAYLOAD"),
            HealthResult::Unhealthy(_)
        ));
    }

    #[test]
    fn extracts_http_path_correctly() {
        assert_eq!(
            extract_http_path("http://192.168.1.10:8080/antrian/loket1"),
            "/antrian/loket1"
        );
        assert_eq!(extract_http_path("http://192.168.1.10:8080"), "/");
    }

    #[test]
    fn handles_split_tcp_http_status_line_correctly() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            if let Ok((mut conn, _)) = listener.accept() {
                let mut req_buf = [0u8; 512];
                let _ = conn.read(&mut req_buf);
                let _ = conn.write_all(b"HTTP/1.1 ");
                let _ = conn.flush();
                thread::sleep(Duration::from_millis(100));
                let _ = conn.write_all(b"200 OK\r\nContent-Length: 2\r\n\r\nOK");
                let _ = conn.flush();
            }
        });

        let url = format!("http://127.0.0.1:{port}/antrian");
        let res = check_url_health(&url);
        let _ = server.join();
        assert_eq!(res, HealthResult::Healthy);
    }

    #[test]
    fn monitor_transitions_checking_to_healthy_without_looping() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            if let Ok((mut conn, _)) = listener.accept() {
                let mut req_buf = [0u8; 512];
                let _ = conn.read(&mut req_buf);
                let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
                let _ = conn.flush();
            }
        });

        let url = format!("http://127.0.0.1:{port}/antrian");
        let monitor = HealthMonitor::start(0);
        monitor.set_targets(vec![url.clone()], Vec::new(), 5, false, false);

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if monitor.current_result() == HealthResult::Healthy {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(monitor.current_result(), HealthResult::Healthy);

        // Memanggil set_targets ulang dengan force_recheck=false (seperti saat WM_APP_HEALTH_UPDATE)
        // WAJIB mempertahankan status Healthy dan TIDAK kembali ke Checking!
        monitor.set_targets(vec![url], Vec::new(), 5, false, false);
        assert_eq!(monitor.current_result(), HealthResult::Healthy);

        monitor.stop();
        let _ = server.join();
    }

    #[test]
    fn multi_target_health_detects_api_502_while_main_page_is_200() {
        use std::net::TcpListener;

        let ok_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let ok_p = ok_l.local_addr().unwrap().port();
        let bad_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let bad_p = bad_l.local_addr().unwrap().port();

        let h1 = thread::spawn(move || {
            if let Ok((mut s, _)) = ok_l.accept() {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
            }
        });
        let h2 = thread::spawn(move || {
            if let Ok((mut s, _)) = bad_l.accept() {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b);
                let _ = s.write_all(b"HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 3\r\n\r\nERR");
            }
        });

        let res = check_targets_health(
            &[
                format!("http://127.0.0.1:{ok_p}/display"),
                format!("http://127.0.0.1:{bad_p}/api/panggilan"),
            ],
            false,
        );
        let _ = h1.join();
        let _ = h2.join();
        assert!(matches!(res, HealthResult::Unhealthy(_)));
    }

    #[test]
    fn legacy_winhttp_phase_timeouts_never_exceed_remaining_budget() {
        assert!(split_winhttp_timeouts(300).is_none());
        for rem in [400, 1000, 3000, 6000, 8000] {
            let (r, c, s, rv) = split_winhttp_timeouts(rem).unwrap();
            assert!(r > 0 && c > 0 && s > 0 && rv > 0);
            assert!(r + c + s + rv <= rem);
        }
    }

    #[test]
    fn legacy_configured_api_302_redirect_returns_unverified_even_when_main_is_200() {
        use std::net::TcpListener;

        let ok_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let ok_p = ok_l.local_addr().unwrap().port();
        let redir_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let redir_p = redir_l.local_addr().unwrap().port();

        let h1 = thread::spawn(move || {
            if let Ok((mut s, _)) = ok_l.accept() {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
            }
        });
        let h2 = thread::spawn(move || {
            if let Ok((mut s, _)) = redir_l.accept() {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b);
                let _ = s.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /login\r\nContent-Length: 0\r\n\r\n",
                );
            }
        });

        let res = check_targets_and_api_health(
            &[format!("http://127.0.0.1:{ok_p}/display")],
            &[format!("http://127.0.0.1:{redir_p}/api/nomor")],
            false,
        );
        let _ = h1.join();
        let _ = h2.join();
        assert!(matches!(res, HealthResult::Unverified(_)));
    }
}
