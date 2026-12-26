use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use crate::config::local_data_dir;

#[repr(C)]
struct SystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetLocalTime(lp_system_time: *mut SystemTime);
}

pub fn logs_dir() -> PathBuf {
    local_data_dir().join("logs")
}

pub fn legacy_log_path() -> PathBuf {
    logs_dir().join("sigita-display-legacy.log")
}

fn now_timestamp() -> String {
    let mut st = SystemTime {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    unsafe {
        GetLocalTime(&mut st);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.year, st.month, st.day, st.hour, st.minute, st.second
    )
}

pub fn log_line(level: &str, msg: &str) {
    let dir = logs_dir();
    let _ = fs::create_dir_all(&dir);
    let path = legacy_log_path();

    // Rotate ringan jika > 1 MB
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > 1024 * 1024 {
            let old = dir.join("sigita-display-legacy.old.log");
            let _ = fs::remove_file(&old);
            let _ = fs::rename(&path, &old);
        }
    }

    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        // Gunakan CRLF (\r\n) agar terbaca rapi di Notepad Windows 7 SP1!
        let _ = write!(file, "[{}] [{}] {}\r\n", now_timestamp(), level, msg);
    }
}

pub fn info(msg: &str) {
    log_line("INFO", msg);
}

pub fn warn(msg: &str) {
    log_line("WARN", msg);
}
