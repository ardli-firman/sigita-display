use std::cell::RefCell;
use std::mem::zeroed;
use std::ptr::null;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetStockObject, HFONT, WHITE_BRUSH,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    InitCommonControlsEx, BST_CHECKED, BST_UNCHECKED, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetDlgItem, GetWindowTextLengthW,
    GetWindowTextW, MessageBoxW, PostMessageW, RegisterClassW, SendMessageW, SetForegroundWindow,
    SetWindowTextW, ShowWindow, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_AUTORADIOBUTTON,
    BS_DEFPUSHBUTTON, BS_GROUPBOX, BS_PUSHBUTTON, CB_ADDSTRING,
    CB_GETCURSEL, CB_RESETCONTENT, CB_SETCURSEL, CBS_DROPDOWNLIST, CS_HREDRAW, CS_VREDRAW,
    ES_AUTOHSCROLL, ES_NUMBER, IDOK, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK,
    MB_OKCANCEL, SW_HIDE, SW_RESTORE, SW_SHOW, WM_CLOSE, WM_COMMAND, WM_SETFONT, WNDCLASSW,
    WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_CLIENTEDGE, WS_GROUP, WS_MINIMIZEBOX, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

use crate::autostart::{self, to_wide_null};
use crate::browser;
use crate::config::{
    normalize_and_validate_url, normalize_optional_url, AppConfig, MonitorSelectionMode,
};
use crate::monitor::{enumerate_monitors, MonitorInfo};

const SETTINGS_WND_CLASS: &str = "SigitaDisplayLegacySettingsWnd";

pub const WM_SETTINGS_APPLIED: u32 = 0x8000 + 50;
pub const WM_SETTINGS_IDENTIFY: u32 = 0x8000 + 51;
pub const WM_SETTINGS_PREVIEW_TOGGLE: u32 = 0x8000 + 52;
pub const WM_SETTINGS_RELOAD: u32 = 0x8000 + 53;
pub const WM_SETTINGS_UNINSTALL: u32 = 0x8000 + 54;
pub const WM_SETTINGS_CHECK_UPDATE: u32 = 0x8000 + 55;

const ID_LBL_STATUS: i32 = 1001;
const ID_EDIT_URL: i32 = 1002;
const ID_RADIO_AUTO: i32 = 1003;
const ID_RADIO_SPEC: i32 = 1004;
const ID_COMBO_MON: i32 = 1005;
const ID_BTN_RESCAN: i32 = 1006;
const ID_BTN_IDENTIFY: i32 = 1007;
const ID_BTN_PREVIEW: i32 = 1008;
const ID_EDIT_BROWSER: i32 = 1009;
const ID_CHK_AUTOSTART: i32 = 1010;
const ID_CHK_ONTOP: i32 = 1011;
const ID_CHK_SLEEP: i32 = 1012;
const ID_CHK_ENABLED: i32 = 1013;
const ID_EDIT_DELAY: i32 = 1014;
const ID_EDIT_RETRY: i32 = 1015;
const ID_BTN_RELOAD: i32 = 1016;
const ID_BTN_SAVE: i32 = 1017;
const ID_BTN_TRAY: i32 = 1018;
const ID_BTN_UNINSTALL: i32 = 1019;
const ID_BTN_CHECK_UPDATE: i32 = 1020;
const ID_BTN_OPEN_LOG: i32 = 1021;
const ID_LBL_HOTKEY_TITLE: i32 = 1022;
const ID_LBL_HOTKEY_DESC: i32 = 1023;
const ID_EDIT_HEALTH_URL: i32 = 1024;

struct SettingsDialogState {
    hwnd: HWND,
    host_hwnd: HWND,
    font_regular: HFONT,
    font_bold: HFONT,
    monitors: Vec<MonitorInfo>,
    preview_on_primary: bool,
    emergency_hotkey: Option<String>,
    emergency_hide_gen: u64,
}

thread_local! {
    static DIALOG_STATE: RefCell<Option<SettingsDialogState>> = const { RefCell::new(None) };
}

pub fn notify_emergency_hide() {
    DIALOG_STATE.with(|s| {
        if let Ok(mut b) = s.try_borrow_mut() {
            if let Some(ref mut st) = *b {
                st.emergency_hide_gen = st.emergency_hide_gen.wrapping_add(1);
                st.preview_on_primary = false;
            }
        }
    });
}

pub fn show_modal_notice(title: &str, body: &str, is_error: bool) {
    let hwnd = DIALOG_STATE.with(|s| {
        s.try_borrow()
            .ok()
            .and_then(|b| b.as_ref().map(|d| d.hwnd))
            .unwrap_or(0)
    });
    show_msg(hwnd, title, body, is_error);
}

pub fn open_or_focus_settings(
    host_hwnd: HWND,
    config: &AppConfig,
    status_text: &str,
    preview_on_primary: bool,
    emergency_hotkey: Option<&str>,
) {
    let existing = DIALOG_STATE.with(|s| {
        s.try_borrow()
            .ok()
            .and_then(|b| b.as_ref().map(|d| d.hwnd))
    });
    if let Some(hwnd) = existing {
        if hwnd != 0 {
            refresh_controls(hwnd, config, status_text, preview_on_primary, emergency_hotkey);
            unsafe {
                ShowWindow(hwnd, SW_SHOW);
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
            }
            return;
        }
    }

    unsafe {
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&icc);
    }

    let hinst = unsafe { GetModuleHandleW(null()) };
    let class_w = to_wide_null(SETTINGS_WND_CLASS);
    let title_w = to_wide_null("Pengaturan — Sigita Display (Win 7 / 10 / 11)");

    let mut wc: WNDCLASSW = unsafe { zeroed() };
    wc.style = CS_HREDRAW | CS_VREDRAW;
    wc.lpfnWndProc = Some(settings_wnd_proc);
    wc.hInstance = hinst;
    wc.hbrBackground = unsafe { GetStockObject(WHITE_BRUSH as i32) };
    wc.lpszClassName = class_w.as_ptr();
    unsafe {
        RegisterClassW(&wc);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_w.as_ptr(),
            title_w.as_ptr(),
            WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE,
            140,
            12,
            660,
            708,
            0,
            0,
            hinst,
            null(),
        )
    };
    if hwnd == 0 {
        return;
    }

    let face = to_wide_null("Segoe UI");
    let font_regular = unsafe { CreateFontW(-14, 0, 0, 0, 400, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr()) };
    let font_bold = unsafe { CreateFontW(-14, 0, 0, 0, 700, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr()) };

    build_controls(hwnd, hinst, font_regular, font_bold);

    DIALOG_STATE.with(|s| {
        if let Ok(mut b) = s.try_borrow_mut() {
            *b = Some(SettingsDialogState {
                hwnd,
                host_hwnd,
                font_regular,
                font_bold,
                monitors: Vec::new(),
                preview_on_primary,
                emergency_hotkey: emergency_hotkey.map(|v| v.to_string()),
                emergency_hide_gen: 0,
            });
        }
    });

    refresh_controls(hwnd, config, status_text, preview_on_primary, emergency_hotkey);
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
    }
}

pub fn update_status_banner(status_text: &str, preview_on_primary: bool) {
    // Lepaskan RefCell borrow SEBELUM memanggil Win32 SetWindowTextW (SendMessageW)
    let hwnd = DIALOG_STATE.with(|s| {
        if let Ok(mut borrow) = s.try_borrow_mut() {
            if let Some(ref mut st) = *borrow {
                st.preview_on_primary = preview_on_primary;
                return st.hwnd;
            }
        }
        0
    });
    if hwnd != 0 {
        set_ctrl_text(hwnd, ID_LBL_STATUS, &format!("Status Live: {status_text}"));
        set_ctrl_text(
            hwnd,
            ID_BTN_PREVIEW,
            if preview_on_primary {
                "Matikan Preview"
            } else {
                "Simpan & Preview"
            },
        );
    }
}

pub fn destroy_settings_if_open() {
    let old = DIALOG_STATE.with(|s| s.borrow_mut().take());
    if let Some(st) = old {
        unsafe {
            if st.hwnd != 0 {
                DestroyWindow(st.hwnd);
            }
            if st.font_regular != 0 {
                DeleteObject(st.font_regular);
            }
            if st.font_bold != 0 {
                DeleteObject(st.font_bold);
            }
        }
    }
}

fn build_controls(hwnd: HWND, hinst: isize, f_reg: HFONT, f_bold: HFONT) {
    let mk = |cls: &str, text: &str, style: u32, ex: u32, x: i32, y: i32, w: i32, h: i32, id: i32, font: HFONT| {
        let cls_w = to_wide_null(cls);
        let txt_w = to_wide_null(text);
        let ctrl = unsafe {
            CreateWindowExW(
                ex,
                cls_w.as_ptr(),
                txt_w.as_ptr(),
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
            SendMessageW(ctrl, WM_SETFONT, font as usize, 1);
        }
        ctrl
    };

    // Header status
    mk("STATIC", "Sigita Display — Legacy Edition (Windows 7 / 10 / 11)", 0, 0, 18, 14, 410, 22, 0, f_bold);
    mk("BUTTON", "Cek Update", BS_PUSHBUTTON as u32 | WS_TABSTOP, 0, 442, 10, 92, 28, ID_BTN_CHECK_UPDATE, f_reg);
    mk("BUTTON", "Reload", BS_PUSHBUTTON as u32 | WS_TABSTOP, 0, 540, 10, 90, 28, ID_BTN_RELOAD, f_reg);
    mk("STATIC", "Status Live: ...", 0, 0, 18, 40, 610, 22, ID_LBL_STATUS, f_reg);

    // Group 1: Website Antrian
    mk("BUTTON", "1. Website Antrian (Local Network)", BS_GROUPBOX as u32, 0, 16, 70, 616, 112, 0, f_bold);
    mk("STATIC", "URL Utama:", 0, 0, 30, 98, 92, 22, 0, f_reg);
    mk("EDIT", "", ES_AUTOHSCROLL as u32 | WS_TABSTOP | WS_BORDER, WS_EX_CLIENTEDGE, 126, 94, 490, 26, ID_EDIT_URL, f_reg);
    mk("STATIC", "URL API (ops.):", 0, 0, 30, 134, 92, 22, 0, f_reg);
    mk("EDIT", "", ES_AUTOHSCROLL as u32 | WS_TABSTOP | WS_BORDER, WS_EX_CLIENTEDGE, 126, 130, 490, 26, ID_EDIT_HEALTH_URL, f_reg);

    // Group 2: Multi-Monitor & Multi-GPU
    mk("BUTTON", "2. Layar Tujuan (Motherboard iGPU & VGA External)", BS_GROUPBOX as u32, 0, 16, 192, 616, 144, 0, f_bold);
    mk("BUTTON", "Otomatis Second Screen (Disarankan)", BS_AUTORADIOBUTTON as u32 | WS_GROUP | WS_TABSTOP, 0, 30, 220, 260, 22, ID_RADIO_AUTO, f_reg);
    mk("BUTTON", "Pilih Monitor Spesifik", BS_AUTORADIOBUTTON as u32 | WS_TABSTOP, 0, 300, 220, 180, 22, ID_RADIO_SPEC, f_reg);
    mk("COMBOBOX", "", CBS_DROPDOWNLIST as u32 | WS_VSCROLL | WS_TABSTOP, 0, 30, 250, 586, 200, ID_COMBO_MON, f_reg);
    mk("BUTTON", "Scan Ulang Layar", BS_PUSHBUTTON as u32 | WS_TABSTOP, 0, 30, 290, 140, 30, ID_BTN_RESCAN, f_reg);
    mk("BUTTON", "Identifikasi Layar", BS_PUSHBUTTON as u32 | WS_TABSTOP, 0, 180, 290, 150, 30, ID_BTN_IDENTIFY, f_reg);
    mk("BUTTON", "Simpan & Preview", BS_PUSHBUTTON as u32 | WS_TABSTOP, 0, 446, 290, 170, 30, ID_BTN_PREVIEW, f_reg);

    // Group 3: Browser & Perilaku Windows
    mk("BUTTON", "3. Browser, Auto-Start & Perilaku Display (Bebas UAC)", BS_GROUPBOX as u32, 0, 16, 346, 616, 260, 0, f_bold);
    mk("STATIC", "Browser (opsional, kosong = auto Chrome/Edge):", 0, 0, 30, 372, 340, 20, 0, f_reg);
    mk("EDIT", "", ES_AUTOHSCROLL as u32 | WS_TABSTOP | WS_BORDER, WS_EX_CLIENTEDGE, 30, 394, 586, 25, ID_EDIT_BROWSER, f_reg);

    mk("BUTTON", "Auto-Start saat Boot Windows (HKCU, tanpa Admin/UAC)", BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 0, 30, 430, 420, 22, ID_CHK_AUTOSTART, f_reg);
    mk("BUTTON", "Cegah Layar Tidur & Screensaver", BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 0, 30, 456, 280, 22, ID_CHK_SLEEP, f_reg);
    mk("BUTTON", "Always on Top (Selalu di Atas)", BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 0, 330, 456, 260, 22, ID_CHK_ONTOP, f_reg);
    mk("BUTTON", "Aktifkan Layar Antrian", BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 0, 30, 482, 260, 22, ID_CHK_ENABLED, f_reg);

    mk("STATIC", "Jeda Startup (detik):", 0, 0, 30, 516, 140, 22, 0, f_reg);
    mk("EDIT", "4", ES_NUMBER as u32 | WS_TABSTOP | WS_BORDER, WS_EX_CLIENTEDGE, 175, 512, 60, 24, ID_EDIT_DELAY, f_reg);

    mk("STATIC", "Interval Reconnect (detik):", 0, 0, 280, 516, 170, 22, 0, f_reg);
    mk("EDIT", "5", ES_NUMBER as u32 | WS_TABSTOP | WS_BORDER, WS_EX_CLIENTEDGE, 455, 512, 60, 24, ID_EDIT_RETRY, f_reg);

    mk("STATIC", "Pintasan Darurat: Ctrl + Alt + Shift + S", 0, 0, 30, 548, 586, 20, ID_LBL_HOTKEY_TITLE, f_bold);
    mk("STATIC", "Jika layar antrian salah monitor / menutupi layar utama, tekan pintasan darurat untuk langsung sembunyikan & buka Pengaturan.", 0, 0, 30, 568, 586, 32, ID_LBL_HOTKEY_DESC, f_reg);

    // Bottom buttons
    mk("BUTTON", "Uninstall Aplikasi", BS_PUSHBUTTON as u32 | WS_TABSTOP, 0, 16, 620, 134, 32, ID_BTN_UNINSTALL, f_reg);
    mk("BUTTON", "Buka Log", BS_PUSHBUTTON as u32 | WS_TABSTOP, 0, 158, 620, 96, 32, ID_BTN_OPEN_LOG, f_reg);
    mk("BUTTON", "Tutup ke Tray", BS_PUSHBUTTON as u32 | WS_TABSTOP, 0, 366, 620, 118, 32, ID_BTN_TRAY, f_reg);
    mk("BUTTON", "Simpan & Terapkan", BS_DEFPUSHBUTTON as u32 | WS_TABSTOP, 0, 492, 620, 140, 32, ID_BTN_SAVE, f_bold);
}

fn refresh_controls(
    hwnd: HWND,
    config: &AppConfig,
    status_text: &str,
    preview_on_primary: bool,
    emergency_hotkey: Option<&str>,
) {
    let monitors = enumerate_monitors();
    set_ctrl_text(hwnd, ID_LBL_STATUS, &format!("Status Live: {status_text}"));
    set_ctrl_text(hwnd, ID_EDIT_URL, &config.queue_url);
    set_ctrl_text(
        hwnd,
        ID_EDIT_HEALTH_URL,
        config.health_check_url.as_deref().unwrap_or(""),
    );

    let detected_browser = browser::detect_browser(config.browser_path.as_deref())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    set_ctrl_text(
        hwnd,
        ID_EDIT_BROWSER,
        config.browser_path.as_deref().unwrap_or(&detected_browser),
    );

    set_check(hwnd, ID_RADIO_AUTO, config.monitor_mode == MonitorSelectionMode::AutoSecondary);
    set_check(hwnd, ID_RADIO_SPEC, config.monitor_mode == MonitorSelectionMode::Specific);

    let autostart_checked = if crate::config::config_path().exists() {
        config.auto_start && autostart::is_autostart_enabled()
    } else {
        true
    };
    set_check(hwnd, ID_CHK_AUTOSTART, autostart_checked);
    set_check(hwnd, ID_CHK_ONTOP, config.always_on_top);
    set_check(hwnd, ID_CHK_SLEEP, config.prevent_sleep);
    set_check(hwnd, ID_CHK_ENABLED, config.display_enabled);

    set_ctrl_text(hwnd, ID_EDIT_DELAY, &config.startup_delay_secs.to_string());
    set_ctrl_text(hwnd, ID_EDIT_RETRY, &config.retry_interval_secs.to_string());
    set_ctrl_text(
        hwnd,
        ID_BTN_PREVIEW,
        if preview_on_primary {
            "Matikan Preview"
        } else {
            "Simpan & Preview"
        },
    );

    if let Some(hk) = emergency_hotkey {
        set_ctrl_text(
            hwnd,
            ID_LBL_HOTKEY_TITLE,
            &format!("Pintasan Darurat Aktif: {hk}"),
        );
        set_ctrl_text(
            hwnd,
            ID_LBL_HOTKEY_DESC,
            &format!(
                "Jika layar antrian salah monitor / menutupi layar utama, tekan {hk} kapan saja untuk langsung menyembunyikan display & buka Pengaturan."
            ),
        );
    } else {
        set_ctrl_text(
            hwnd,
            ID_LBL_HOTKEY_TITLE,
            "Peringatan: Pintasan Darurat Global Tidak Terdaftar",
        );
        set_ctrl_text(
            hwnd,
            ID_LBL_HOTKEY_DESC,
            "Always on Top dinonaktifkan otomatis saat Preview Layar Utama. Gunakan Alt+F4, Alt+Tab, atau System Tray untuk menutup display.",
        );
    }

    populate_monitor_combo(hwnd, &monitors, config.preferred_monitor_id.as_deref());

    DIALOG_STATE.with(|s| {
        if let Ok(mut b) = s.try_borrow_mut() {
            if let Some(ref mut st) = *b {
                st.monitors = monitors;
                st.preview_on_primary = preview_on_primary;
                st.emergency_hotkey = emergency_hotkey.map(|v| v.to_string());
            }
        }
    });
}

fn populate_monitor_combo(hwnd: HWND, monitors: &[MonitorInfo], preferred_id: Option<&str>) {
    let combo = unsafe { GetDlgItem(hwnd, ID_COMBO_MON) };
    if combo == 0 {
        return;
    }
    unsafe {
        SendMessageW(combo, CB_RESETCONTENT, 0, 0);
    }
    let mut selected_idx: usize = 0;
    for (idx, m) in monitors.iter().enumerate() {
        let label = to_wide_null(&m.display_label());
        unsafe {
            SendMessageW(combo, CB_ADDSTRING, 0, label.as_ptr() as LPARAM);
        }
        if preferred_id == Some(m.device_id.as_str())
            || (preferred_id.is_none() && !m.is_primary)
        {
            selected_idx = idx;
        }
    }
    if !monitors.is_empty() {
        unsafe {
            SendMessageW(combo, CB_SETCURSEL, selected_idx, 0);
        }
    }
}

fn set_ctrl_text(hwnd: HWND, id: i32, text: &str) {
    let ctrl = unsafe { GetDlgItem(hwnd, id) };
    if ctrl != 0 {
        let w = to_wide_null(text);
        unsafe {
            SetWindowTextW(ctrl, w.as_ptr());
        }
    }
}

fn get_ctrl_text(hwnd: HWND, id: i32) -> String {
    let ctrl = unsafe { GetDlgItem(hwnd, id) };
    if ctrl == 0 {
        return String::new();
    }
    let len = unsafe { GetWindowTextLengthW(ctrl) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len + 1) as usize];
    let copied = unsafe { GetWindowTextW(ctrl, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..copied.max(0) as usize])
}

fn set_check(hwnd: HWND, id: i32, checked: bool) {
    let ctrl = unsafe { GetDlgItem(hwnd, id) };
    if ctrl != 0 {
        unsafe {
            SendMessageW(
                ctrl,
                BM_SETCHECK,
                if checked { BST_CHECKED } else { BST_UNCHECKED } as usize,
                0,
            );
        }
    }
}

fn is_checked(hwnd: HWND, id: i32) -> bool {
    let ctrl = unsafe { GetDlgItem(hwnd, id) };
    if ctrl == 0 {
        return false;
    }
    unsafe { SendMessageW(ctrl, BM_GETCHECK, 0, 0) as u32 == BST_CHECKED }
}

fn handle_save(hwnd: HWND) {
    if save_form_and_apply(hwnd) {
        show_msg(
            hwnd,
            "Pengaturan Tersimpan",
            "Konfigurasi Sigita Display berhasil disimpan dan diterapkan.",
            false,
        );
    }
}

fn save_form_and_apply(hwnd: HWND) -> bool {
    let raw_url = get_ctrl_text(hwnd, ID_EDIT_URL);
    let url = match normalize_and_validate_url(&raw_url) {
        Ok(u) => u,
        Err(e) => {
            show_msg(hwnd, "URL Tidak Valid", &e, true);
            return false;
        }
    };

    let raw_health = get_ctrl_text(hwnd, ID_EDIT_HEALTH_URL);
    let health_check_url = match normalize_optional_url(&raw_health) {
        Ok(u) => u,
        Err(e) => {
            show_msg(hwnd, "URL Cek API Tidak Valid", &e, true);
            return false;
        }
    };

    let mode = if is_checked(hwnd, ID_RADIO_SPEC) {
        MonitorSelectionMode::Specific
    } else {
        MonitorSelectionMode::AutoSecondary
    };

    let sel_idx = unsafe {
        let combo = GetDlgItem(hwnd, ID_COMBO_MON);
        SendMessageW(combo, CB_GETCURSEL, 0, 0)
    };

    let (pref_id, pref_label, host_hwnd) = DIALOG_STATE.with(|s| {
        let Ok(borrow) = s.try_borrow() else {
            return (None, None, 0);
        };
        let Some(ref st) = *borrow else {
            return (None, None, 0);
        };
        let mon = if sel_idx >= 0 {
            st.monitors.get(sel_idx as usize)
        } else {
            None
        };
        (
            mon.map(|m| m.device_id.clone()),
            mon.map(|m| m.display_label()),
            st.host_hwnd,
        )
    });

    let browser_raw = get_ctrl_text(hwnd, ID_EDIT_BROWSER).trim().to_string();
    let browser_path = if browser_raw.is_empty() {
        None
    } else {
        Some(browser_raw)
    };

    let delay = get_ctrl_text(hwnd, ID_EDIT_DELAY)
        .trim()
        .parse::<u32>()
        .unwrap_or(4)
        .min(60);
    let retry = get_ctrl_text(hwnd, ID_EDIT_RETRY)
        .trim()
        .parse::<u32>()
        .unwrap_or(5)
        .clamp(2, 60);

    let existing = AppConfig::load();
    let cfg = AppConfig {
        queue_url: url,
        monitor_mode: mode,
        preferred_monitor_id: pref_id,
        preferred_monitor_label: pref_label,
        auto_start: is_checked(hwnd, ID_CHK_AUTOSTART),
        startup_delay_secs: delay,
        always_on_top: is_checked(hwnd, ID_CHK_ONTOP),
        prevent_sleep: is_checked(hwnd, ID_CHK_SLEEP),
        retry_interval_secs: retry,
        display_enabled: is_checked(hwnd, ID_CHK_ENABLED),
        health_check_url,
        allow_insecure_https_health_check: existing.allow_insecure_https_health_check,
        browser_path,
        extra: existing.extra,
    };

    if let Err(e) = cfg.save() {
        show_msg(hwnd, "Gagal Menyimpan", &e, true);
        return false;
    }
    if let Err(e) = autostart::set_autostart(cfg.auto_start) {
        show_msg(hwnd, "Peringatan Auto-Start", &e, true);
    }

    if host_hwnd != 0 {
        unsafe {
            PostMessageW(host_hwnd, WM_SETTINGS_APPLIED, 0, 0);
        }
    }
    true
}

fn show_msg(hwnd: HWND, title: &str, body: &str, is_error: bool) {
    let t = to_wide_null(title);
    let b = to_wide_null(body);
    unsafe {
        MessageBoxW(
            hwnd,
            b.as_ptr(),
            t.as_ptr(),
            MB_OK | if is_error { MB_ICONERROR } else { MB_ICONINFORMATION },
        );
    }
}

fn confirm_msg(hwnd: HWND, title: &str, body: &str, is_warning: bool) -> bool {
    let t = to_wide_null(title);
    let b = to_wide_null(body);
    let res = unsafe {
        MessageBoxW(
            hwnd,
            b.as_ptr(),
            t.as_ptr(),
            MB_OKCANCEL
                | if is_warning {
                    MB_ICONWARNING
                } else {
                    MB_ICONINFORMATION
                },
        )
    };
    res == IDOK
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as i32;
            let host_hwnd = DIALOG_STATE.with(|s| {
                s.try_borrow()
                    .ok()
                    .and_then(|b| b.as_ref().map(|d| d.host_hwnd))
                    .unwrap_or(0)
            });
            match id {
                ID_BTN_SAVE => handle_save(hwnd),
                ID_BTN_TRAY => {
                    ShowWindow(hwnd, SW_HIDE);
                }
                ID_BTN_RESCAN => {
                    let mons = enumerate_monitors();
                    let count = mons.len();
                    let cfg = AppConfig::load();
                    populate_monitor_combo(hwnd, &mons, cfg.preferred_monitor_id.as_deref());
                    DIALOG_STATE.with(|s| {
                        if let Ok(mut b) = s.try_borrow_mut() {
                            if let Some(ref mut st) = *b {
                                st.monitors = mons;
                            }
                        }
                    });
                    show_msg(
                        hwnd,
                        "Scan Monitor Selesai",
                        &format!("{count} layar aktif berhasil dideteksi."),
                        false,
                    );
                }
                ID_BTN_IDENTIFY => {
                    if host_hwnd != 0 {
                        PostMessageW(host_hwnd, WM_SETTINGS_IDENTIFY, 0, 0);
                    }
                    show_msg(
                        hwnd,
                        "Identifikasi Layar Aktif",
                        "Nomor layar, resolusi, dan info GPU ditampilkan di setiap monitor selama 4 detik.",
                        false,
                    );
                }
                ID_BTN_PREVIEW => {
                    let (is_currently_preview, hotkey, hide_gen_before) = DIALOG_STATE.with(|s| {
                        s.try_borrow()
                            .ok()
                            .and_then(|b| {
                                b.as_ref().map(|d| {
                                    (
                                        d.preview_on_primary,
                                        d.emergency_hotkey.clone(),
                                        d.emergency_hide_gen,
                                    )
                                })
                            })
                            .unwrap_or((false, None, 0))
                    });
                    if !is_currently_preview {
                        if !save_form_and_apply(hwnd) {
                            return 0;
                        }
                        // Gunakan MB_OKCANCEL agar menutup dialog via X / Alt+F4 / Batal TIDAK membuka Preview!
                        // Sekaligus batalkan jika emergency hide sempat terpicu selama dialog terbuka.
                        let (is_warn, body) = match hotkey {
                            Some(hk) => (
                                false,
                                format!(
                                    "Pengaturan telah disimpan.\nKlik OK untuk menampilkan Preview penuh di Layar Utama, atau Batal untuk membatalkan.\nTekan {hk}, Alt+F4, atau klik System Tray untuk menutup Preview."
                                ),
                            ),
                            None => (
                                true,
                                "Pengaturan telah disimpan.\nPeringatan: Pintasan darurat global tidak terdaftar, sehingga Always on Top dinonaktifkan otomatis selama Preview.\nKlik OK untuk lanjut Preview (tutup lewat Alt+F4, Alt+Tab, atau System Tray), atau Batal.".to_string(),
                            ),
                        };
                        let confirmed = confirm_msg(
                            hwnd,
                            "Konfirmasi Preview Layar Utama",
                            &body,
                            is_warn,
                        );
                        let hide_gen_after = DIALOG_STATE.with(|s| {
                            s.try_borrow()
                                .ok()
                                .and_then(|b| b.as_ref().map(|d| d.emergency_hide_gen))
                                .unwrap_or(hide_gen_before)
                        });
                        if confirmed && hide_gen_after == hide_gen_before && host_hwnd != 0 {
                            PostMessageW(host_hwnd, WM_SETTINGS_PREVIEW_TOGGLE, 0, 0);
                        }
                    } else {
                        if host_hwnd != 0 {
                            PostMessageW(host_hwnd, WM_SETTINGS_PREVIEW_TOGGLE, 0, 0);
                        }
                        show_msg(
                            hwnd,
                            "Preview Layar Utama Dimatikan",
                            "Mode Preview di Layar Utama telah dimatikan.",
                            false,
                        );
                    }
                }
                ID_BTN_RELOAD => {
                    if host_hwnd != 0 {
                        PostMessageW(host_hwnd, WM_SETTINGS_RELOAD, 0, 0);
                    }
                    show_msg(
                        hwnd,
                        "Halaman Antrian Dimuat Ulang",
                        "Perintah muat ulang halaman antrian telah dikirim.",
                        false,
                    );
                }
                ID_BTN_UNINSTALL => {
                    if host_hwnd != 0 {
                        PostMessageW(host_hwnd, WM_SETTINGS_UNINSTALL, 0, 0);
                    }
                }
                ID_BTN_CHECK_UPDATE => {
                    let has_launcher = std::env::var("SIGITA_LAUNCHER_EXE")
                        .ok()
                        .map(|v| std::path::PathBuf::from(v.trim()))
                        .map(|p| p.exists())
                        .unwrap_or(false);
                    if !has_launcher {
                        show_msg(
                            hwnd,
                            "Updater Memerlukan Launcher Universal",
                            "Fitur Cek Update Manual tersedia saat aplikasi dijalankan dari file tunggal sigita-display.exe Universal.",
                            true,
                        );
                    } else if host_hwnd != 0 {
                        // Biarkan dialog updater sendiri tampil tanpa menumpuk MessageBox kedua
                        PostMessageW(host_hwnd, WM_SETTINGS_CHECK_UPDATE, 0, 0);
                    }
                }
                ID_BTN_OPEN_LOG => {
                    let log_file = crate::logger::legacy_log_path();
                    if log_file.exists() {
                        let _ = std::process::Command::new("notepad.exe").arg(&log_file).spawn();
                    } else {
                        let dir = crate::logger::logs_dir();
                        let _ = std::fs::create_dir_all(&dir);
                        let _ = std::process::Command::new("explorer.exe").arg(&dir).spawn();
                    }
                }
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            // Tutup window settings = sembunyi ke System Tray (Host & layar antrian tetap hidup)
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
