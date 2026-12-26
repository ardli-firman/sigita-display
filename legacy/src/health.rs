use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::config::parse_host_port;

pub const WM_APP_HEALTH_UPDATE: u32 = 0x8000 + 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthResult {
    Healthy,
    Unhealthy(String),
}

#[derive(Debug, Clone)]
struct SharedHealthState {
    target_url: Option<String>,
    interval_secs: u32,
    stop: bool,
    last_result: HealthResult,
    consecutive_failures: u32,
}

/// Background health monitor non-blocking untuk Legacy Engine.
/// Memantau koneksi LAN & respons HTTP (< 500) saat browser sedang aktif sehingga
/// jika kabel LAN dicabut, server restart, atau server error HTTP 500, display langsung
/// masuk mode Reconnecting dan pulih otomatis begitu server kembali normal.
pub struct HealthMonitor {
    shared: Arc<Mutex<SharedHealthState>>,
}

impl HealthMonitor {
    pub fn start(host_hwnd: HWND) -> Self {
        let shared = Arc::new(Mutex::new(SharedHealthState {
            target_url: None,
            interval_secs: 5,
            stop: false,
            last_result: HealthResult::Healthy,
            consecutive_failures: 0,
        }));

        let worker_shared = Arc::clone(&shared);
        let _ = thread::Builder::new()
            .name("sigita-legacy-health".to_string())
            .spawn(move || loop {
                let (url_opt, interval_secs, should_stop) = {
                    let st = worker_shared.lock().unwrap();
                    (st.target_url.clone(), st.interval_secs.clamp(2, 60), st.stop)
                };

                if should_stop {
                    break;
                }

                if let Some(url) = url_opt {
                    let res = check_url_health(&url);
                    let notify = {
                        let mut st = worker_shared.lock().unwrap();
                        if st.target_url.as_deref() != Some(url.as_str()) {
                            false
                        } else {
                            let prev_unhealthy = matches!(st.last_result, HealthResult::Unhealthy(_));
                            match res {
                                HealthResult::Healthy => {
                                    st.consecutive_failures = 0;
                                    st.last_result = HealthResult::Healthy;
                                    prev_unhealthy
                                }
                                HealthResult::Unhealthy(reason) => {
                                    st.consecutive_failures = st.consecutive_failures.saturating_add(1);
                                    // Butuh 2 gagal berturut-turut saat aktif agar tidak false-positive blip 1 detik
                                    if st.consecutive_failures >= 2 || prev_unhealthy {
                                        let changed = !prev_unhealthy;
                                        st.last_result = HealthResult::Unhealthy(reason);
                                        changed
                                    } else {
                                        false
                                    }
                                }
                            }
                        }
                    };

                    if notify && host_hwnd != 0 {
                        unsafe {
                            PostMessageW(host_hwnd, WM_APP_HEALTH_UPDATE, 0, 0);
                        }
                    }
                }

                // Tidur bertahap per 500ms agar cepat merespons stop/update target
                let sleep_ticks = (interval_secs as usize) * 2;
                for _ in 0..sleep_ticks {
                    if worker_shared.lock().unwrap().stop {
                        return;
                    }
                    thread::sleep(Duration::from_millis(500));
                }
            });

        Self { shared }
    }

    pub fn set_target(&self, url: Option<String>, interval_secs: u32) {
        let mut st = self.shared.lock().unwrap();
        if st.target_url != url {
            st.target_url = url;
            st.consecutive_failures = 0;
            st.last_result = HealthResult::Healthy;
        }
        st.interval_secs = interval_secs.clamp(2, 60);
    }

    pub fn current_result(&self) -> HealthResult {
        self.shared.lock().unwrap().last_result.clone()
    }

    pub fn stop(&self) {
        self.shared.lock().unwrap().stop = true;
    }
}

impl Drop for HealthMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Mengecek konektivitas server antrian lokal:
/// - Untuk `http://`: melakukan TCP connect + HTTP `GET` ringan dan memvalidasi status `< 500`.
/// - Untuk `https://`: melakukan TCP connect probe (mengindari masalah TLS/self-signed lokal di Win7).
pub fn check_url_health(valid_url: &str) -> HealthResult {
    let Some((host, port)) = parse_host_port(valid_url) else {
        return HealthResult::Healthy;
    };

    let Ok(addrs) = (host.as_str(), port).to_socket_addrs() else {
        return HealthResult::Unhealthy(format!("Host '{host}' tidak ditemukan (cek jaringan LAN)"));
    };

    let mut stream_opt = None;
    for addr in addrs {
        if let Ok(s) = TcpStream::connect_timeout(&addr, Duration::from_millis(1500)) {
            stream_opt = Some(s);
            break;
        }
    }

    let Some(mut stream) = stream_opt else {
        return HealthResult::Unhealthy(format!("Server {host}:{port} tidak merespons (koneksi terputus)"));
    };

    if valid_url.starts_with("https://") {
        return HealthResult::Healthy;
    }

    let _ = stream.set_read_timeout(Some(Duration::from_millis(2000)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));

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
        return HealthResult::Unhealthy("Koneksi ke server terputus saat mengirim permintaan".to_string());
    }

    let mut buf = [0u8; 256];
    match stream.read(&mut buf) {
        Ok(0) => HealthResult::Unhealthy("Server menutup koneksi tanpa respons".to_string()),
        Ok(n) => {
            let head = String::from_utf8_lossy(&buf[..n]);
            match parse_http_status_code(&head) {
                Some(code) if code >= 500 => {
                    HealthResult::Unhealthy(format!("Server mengembalikan error HTTP {code}"))
                }
                Some(_) => HealthResult::Healthy,
                None => HealthResult::Healthy, // Non-standard local server still answered bytes
            }
        }
        Err(_) => HealthResult::Unhealthy("Waktu respons server habis (Timeout)".to_string()),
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
    fn parses_http_status_codes_correctly() {
        assert_eq!(parse_http_status_code("HTTP/1.1 200 OK\r\n"), Some(200));
        assert_eq!(parse_http_status_code("HTTP/1.1 500 Internal Server Error\r\n"), Some(500));
        assert_eq!(parse_http_status_code("HTTP/1.0 503 Service Unavailable\r\n"), Some(503));
        assert_eq!(parse_http_status_code("GARBAGE"), None);
    }

    #[test]
    fn extracts_http_path_correctly() {
        assert_eq!(extract_http_path("http://192.168.1.10:8080/antrian/loket1"), "/antrian/loket1");
        assert_eq!(extract_http_path("http://192.168.1.10:8080"), "/");
    }
}
