use std::cell::{Cell, RefCell};
use std::mem::zeroed;
use std::ptr::null;
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{
    CreatePen, DrawFocusRect, DrawTextW, FillRect, InvalidateRect, LineTo, MoveToEx, SelectObject,
    SetBkColor, SetBkMode, SetDCBrushColor, SetTextColor, DC_BRUSH, DT_CALCRECT, DT_CENTER,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, PS_SOLID, TRANSPARENT,
};
use windows_sys::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_SELECTED};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetDlgCtrlID, SystemParametersInfoW, BS_OWNERDRAW, SPI_GETWORKAREA, SW_SHOWNA,
    WM_CTLCOLORSTATIC, WM_DRAWITEM, WM_ERASEBKGND, WM_GETFONT, WS_CLIPCHILDREN,
};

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
    CBS_DROPDOWNLIST, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT, CB_SETCURSEL, CS_HREDRAW,
    CS_VREDRAW, ES_AUTOHSCROLL, ES_NUMBER, IDOK, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING,
    MB_OK, MB_OKCANCEL, SW_HIDE, SW_RESTORE, SW_SHOW, WM_CLOSE, WM_COMMAND, WM_SETFONT, WNDCLASSW,
    WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_CLIENTEDGE, WS_GROUP, WS_MINIMIZEBOX, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

use crate::autostart::{self, to_wide_null};
use crate::config::{
    clamp_display_zoom_percent, normalize_and_validate_url, normalize_optional_url, AppConfig,
    MonitorSelectionMode, DEFAULT_DISPLAY_ZOOM_PERCENT,
};
use crate::monitor::{enumerate_monitors, MonitorInfo};
use windows_sys::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, ReleaseDC, LOGPIXELSX};
use windows_sys::Win32::UI::WindowsAndMessaging::{AdjustWindowRectEx, BN_CLICKED, WM_NCDESTROY};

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
const ID_EDIT_ZOOM: i32 = 1025;

struct SettingsDialogState {
    hwnd: HWND,
    host_hwnd: HWND,
    font_regular: HFONT,
    font_bold: HFONT,
    font_title: HFONT,
    monitors: Vec<MonitorInfo>,
    preview_on_primary: bool,
    emergency_hotkey: Option<String>,
    emergency_hide_gen: u64,
}

thread_local! {
    // The thread owns a single settings window, including during WM_CREATE.
    #[cfg(test)]
    static TEST_SCREEN: Cell<Option<(i32,i32,i32)>> = const { Cell::new(None) };
    static LAYOUT_DPI: Cell<i32> = const { Cell::new(96) };
    static ACTIVE_TAB: Cell<i32> = const { Cell::new(TAB_QUEUE) };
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

const CLIENT_WIDTH: i32 = 644;
const CLIENT_HEIGHT: i32 = 523;
const DIALOG_STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;

fn scaled(value: i32, dpi: i32) -> i32 {
    (value * dpi + 48) / 96
}
fn px(value: i32) -> i32 {
    LAYOUT_DPI.with(|d| scaled(value, d.get()))
}

// Cap the whole layout together on small work areas. Scaling the frame
// alone would leave the footer outside the visible client rectangle.
fn fitted_dpi(system: i32, available_w: i32, available_h: i32) -> i32 {
    system
        .min(available_w * 96 / CLIENT_WIDTH)
        .min(available_h * 96 / CLIENT_HEIGHT)
        .max(1)
}

fn dialog_bounds() -> Option<(RECT, i32, RECT)> {
    unsafe {
        let mut work: RECT = zeroed();
        let mut frame: RECT = zeroed();
        if SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut RECT as _, 0) == 0
            || AdjustWindowRectEx(&mut frame, DIALOG_STYLE, 0, 0) == 0
        {
            return None;
        }
        let dc = GetDC(0);
        let system = if dc == 0 {
            96
        } else {
            let dpi = GetDeviceCaps(dc, LOGPIXELSX as i32);
            ReleaseDC(0, dc);
            if dpi > 0 {
                dpi
            } else {
                96
            }
        };
        let w = work.right - work.left;
        let h = work.bottom - work.top;
        #[cfg(test)]
        let (system, w, h) = TEST_SCREEN.with(Cell::get).unwrap_or((system, w, h));
        let fw = frame.right - frame.left;
        let fh = frame.bottom - frame.top;
        let dpi = fitted_dpi(system, w - fw, h - fh);
        let width = scaled(CLIENT_WIDTH, dpi) + fw;
        let height = scaled(CLIENT_HEIGHT, dpi) + fh;
        let left = work.left + (w - width) / 2;
        let top = work.top + (h - height) / 2;
        Some((
            RECT {
                left,
                top,
                right: left + width,
                bottom: top + height,
            },
            dpi,
            RECT {
                right: work.left + w,
                bottom: work.top + h,
                ..work
            },
        ))
    }
}

pub fn open_or_focus_settings(
    host_hwnd: HWND,
    config: &AppConfig,
    status_text: &str,
    preview_on_primary: bool,
    emergency_hotkey: Option<&str>,
) {
    let Some((bounds, dpi, work)) = dialog_bounds() else {
        return;
    };
    let existing =
        DIALOG_STATE.with(|s| s.try_borrow().ok().and_then(|b| b.as_ref().map(|d| d.hwnd)));
    if let Some(hwnd) = existing {
        // A hidden dialog can outlive a change of primary display or work area.
        if LAYOUT_DPI.with(Cell::get) != dpi {
            if unsafe { DestroyWindow(hwnd) } == 0 {
                return;
            }
        } else {
            refresh_controls(
                hwnd,
                config,
                status_text,
                preview_on_primary,
                emergency_hotkey,
            );
            unsafe {
                ShowWindow(hwnd, SW_SHOW);
                ShowWindow(hwnd, SW_RESTORE);
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER,
                };
                let mut old: RECT = zeroed();
                if GetWindowRect(hwnd, &mut old) != 0
                    && (old.left < work.left
                        || old.top < work.top
                        || old.right > work.right
                        || old.bottom > work.bottom)
                {
                    SetWindowPos(
                        hwnd,
                        0,
                        bounds.left,
                        bounds.top,
                        bounds.right - bounds.left,
                        bounds.bottom - bounds.top,
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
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

    LAYOUT_DPI.with(|d| d.set(dpi));
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_w.as_ptr(),
            title_w.as_ptr(),
            DIALOG_STYLE,
            bounds.left,
            bounds.top,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            0,
            0,
            hinst,
            null(),
        )
    };
    if hwnd == 0 {
        return;
    }

    let face = to_wide_null("Arial");
    let font_regular =
        unsafe { CreateFontW(-px(15), 0, 0, 0, 400, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr()) };
    let font_bold =
        unsafe { CreateFontW(-px(14), 0, 0, 0, 700, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr()) };

    let title_face = to_wide_null("Arial Black");
    let font_title = unsafe {
        CreateFontW(
            -px(14),
            0,
            0,
            0,
            900,
            0,
            0,
            0,
            0,
            0,
            0,
            5,
            0,
            title_face.as_ptr(),
        )
    };
    build_controls(hwnd, hinst, font_regular, font_bold, font_title);

    DIALOG_STATE.with(|s| {
        if let Ok(mut b) = s.try_borrow_mut() {
            *b = Some(SettingsDialogState {
                hwnd,
                host_hwnd,
                font_regular,
                font_bold,
                font_title,
                monitors: Vec::new(),
                preview_on_primary,
                emergency_hotkey: emergency_hotkey.map(|v| v.to_string()),
                emergency_hide_gen: 0,
            });
        }
    });

    refresh_controls(
        hwnd,
        config,
        status_text,
        preview_on_primary,
        emergency_hotkey,
    );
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
        set_ctrl_text(hwnd, ID_LBL_STATUS, status_text);
        set_ctrl_text(
            hwnd,
            ID_BTN_PREVIEW,
            if preview_on_primary {
                "Akhiri pratinjau"
            } else {
                "Simpan & pratinjau"
            },
        );
    }
}

pub fn destroy_settings_if_open() {
    let hwnd = DIALOG_STATE.with(|s| {
        s.try_borrow()
            .ok()
            .and_then(|v| v.as_ref().map(|st| st.hwnd))
    });
    // WM_NCDESTROY owns cleanup, also when Windows destroys the dialog.
    if let Some(hwnd) = hwnd {
        unsafe {
            DestroyWindow(hwnd);
        }
    }
}

fn release_dialog(hwnd: HWND) {
    let old = DIALOG_STATE.with(|s| {
        let mut slot = s.try_borrow_mut().ok()?;
        if slot.as_ref()?.hwnd == hwnd {
            slot.take()
        } else {
            None
        }
    });
    if let Some(st) = old {
        for font in [st.font_regular, st.font_title, st.font_bold] {
            if font != 0 {
                unsafe {
                    DeleteObject(font);
                }
            }
        }
    }
}

fn build_controls(hwnd: HWND, hinst: isize, f_reg: HFONT, f_bold: HFONT, f_title: HFONT) {
    let mk = |cls: &str,
              text: &str,
              style: u32,
              ex: u32,
              x: i32,
              y: i32,
              w: i32,
              h: i32,
              id: i32,
              font: HFONT| {
        let cls_w = to_wide_null(cls);
        let txt_w = to_wide_null(text);
        let ctrl = unsafe {
            CreateWindowExW(
                ex,
                cls_w.as_ptr(),
                txt_w.as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                px(x),
                px(y),
                px(x + w) - px(x),
                px(y + h) - px(y),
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

    let button = |label: &str, x, y, w, id| {
        mk(
            "BUTTON",
            label,
            BS_OWNERDRAW as u32 | WS_TABSTOP,
            0,
            x,
            y,
            w,
            34,
            id,
            if (TAB_QUEUE..=TAB_LAST).contains(&id) {
                f_title
            } else {
                f_bold
            },
        );
    };
    let label = |text: &str, y, id| {
        mk("STATIC", text, 0, 0, 34, y, 576, 22, id, f_title);
    };
    let note = |text: &str, y, id| {
        mk("STATIC", text, 0, 0, 34, y, 576, 46, id, f_reg);
    };
    let field = |y, id| {
        mk(
            "EDIT",
            "",
            ES_AUTOHSCROLL as u32 | WS_TABSTOP | WS_BORDER,
            WS_EX_CLIENTEDGE,
            34,
            y,
            576,
            28,
            id,
            f_reg,
        );
    };

    mk(
        "STATIC",
        concat!("Sigita Display / Legacy ", env!("CARGO_PKG_VERSION")),
        0,
        0,
        68,
        20,
        232,
        24,
        BRAND,
        f_title,
    );
    button("Cek pembaruan", 310, 14, 158, ID_BTN_CHECK_UPDATE);
    button("Muat ulang TV", 478, 14, 147, ID_BTN_RELOAD);
    for (i, text) in ["Antrean", "Layar", "Otomatis", "Diagnostik"]
        .iter()
        .enumerate()
    {
        button(text, 18 + i as i32 * 154, 76, 146, TAB_QUEUE + i as i32);
    }
    mk("STATIC", "", 0, 0, 28, 130, 588, 40, ID_LBL_STATUS, f_bold);

    label("Alamat halaman antrean", 204, 1100);
    field(230, ID_EDIT_URL);
    label("Alamat API SIMRS (opsional)", 276, 1101);
    field(302, ID_EDIT_HEALTH_URL);
    note("Isi alamat API jika nomor antrean diperbarui dari alamat terpisah. Kosongkan untuk hanya memeriksa alamat utama.",344,1102);
    mk(
        "BUTTON",
        "Tampilkan antrean di TV",
        BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
        0,
        34,
        400,
        470,
        24,
        ID_CHK_ENABLED,
        f_bold,
    );

    label("Layar tujuan", 204, 1110);
    mk(
        "BUTTON",
        "Otomatis (disarankan)",
        BS_AUTORADIOBUTTON as u32 | WS_GROUP | WS_TABSTOP,
        0,
        34,
        239,
        250,
        25,
        ID_RADIO_AUTO,
        f_reg,
    );
    mk(
        "BUTTON",
        "Pilih sendiri",
        BS_AUTORADIOBUTTON as u32 | WS_TABSTOP,
        0,
        300,
        239,
        240,
        25,
        ID_RADIO_SPEC,
        f_reg,
    );
    mk(
        "COMBOBOX",
        "",
        CBS_DROPDOWNLIST as u32 | WS_VSCROLL | WS_TABSTOP | WS_GROUP,
        0,
        34,
        276,
        576,
        200,
        ID_COMBO_MON,
        f_reg,
    );
    button("Cari ulang layar", 34, 316, 160, ID_BTN_RESCAN);
    button("Identifikasi layar", 204, 316, 168, ID_BTN_IDENTIFY);
    button("Simpan & pratinjau", 420, 316, 190, ID_BTN_PREVIEW);
    mk(
        "STATIC",
        "Skala tampilan TV (%)",
        0,
        0,
        34,
        360,
        178,
        24,
        1112,
        f_reg,
    );
    mk(
        "EDIT",
        "",
        ES_NUMBER as u32 | WS_TABSTOP | WS_BORDER,
        WS_EX_CLIENTEDGE,
        216,
        356,
        68,
        27,
        ID_EDIT_ZOOM,
        f_reg,
    );
    mk(
        "STATIC",
        "(50-200%, 100% = normal)",
        0,
        0,
        294,
        360,
        316,
        24,
        1113,
        f_reg,
    );
    mk(
        "STATIC",
        "Gunakan pratinjau untuk menguji tampilan di layar utama. Jika TV terlepas, antrean tidak akan pindah ke layar utama.",
        0,
        0,
        34,
        392,
        576,
        42,
        1111,
        f_reg,
    );

    label("Pengaturan otomatis", 202, 1120);
    for (text, x, y, id) in [
        ("Mulai bersama Windows", 34, 231, ID_CHK_AUTOSTART),
        ("Jaga layar tetap menyala", 34, 261, ID_CHK_SLEEP),
        ("Selalu di atas aplikasi lain", 312, 261, ID_CHK_ONTOP),
    ] {
        mk(
            "BUTTON",
            text,
            BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
            0,
            x,
            y,
            270,
            22,
            id,
            f_reg,
        );
    }
    for (x, title, id, caption) in [
        (34, "Jeda mulai (detik)", ID_EDIT_DELAY, 1121),
        (312, "Sambung ulang (detik)", ID_EDIT_RETRY, 1122),
    ] {
        mk("STATIC", title, 0, 0, x, 305, 177, 24, caption, f_reg);
        mk(
            "EDIT",
            "",
            ES_NUMBER as u32 | WS_TABSTOP | WS_BORDER,
            WS_EX_CLIENTEDGE,
            x + 180,
            301,
            68,
            27,
            id,
            f_reg,
        );
    }
    label("", 352, ID_LBL_HOTKEY_TITLE);
    note("", 379, ID_LBL_HOTKEY_DESC);

    label("Lokasi browser (opsional)", 204, 1130);
    field(232, ID_EDIT_BROWSER);
    note(
        "Kosongkan untuk mencari Chrome atau Edge secara otomatis.",
        271,
        1131,
    );
    label("Pemeliharaan aplikasi", 336, 1132);
    button("Buka log", 34, 374, 132, ID_BTN_OPEN_LOG);
    button("Hapus aplikasi", 450, 374, 160, ID_BTN_UNINSTALL);

    button("Tutup ke tray", 293, 468, 140, ID_BTN_TRAY);
    button("Simpan & terapkan", 446, 468, 180, ID_BTN_SAVE);
    select_tab(hwnd, TAB_QUEUE);
}

const BRAND: i32 = 1090;
const TAB_QUEUE: i32 = 1200;
const TAB_SCREENS: i32 = TAB_QUEUE + 1;
const TAB_AUTOMATION: i32 = TAB_QUEUE + 2;
const TAB_LAST: i32 = TAB_QUEUE + 3;
const PAGES: [&[i32]; 4] = [
    &[
        1100,
        1101,
        1102,
        ID_EDIT_URL,
        ID_EDIT_HEALTH_URL,
        ID_CHK_ENABLED,
    ],
    &[
        1110,
        1111,
        1112,
        1113,
        ID_RADIO_AUTO,
        ID_RADIO_SPEC,
        ID_COMBO_MON,
        ID_BTN_RESCAN,
        ID_BTN_IDENTIFY,
        ID_BTN_PREVIEW,
        ID_EDIT_ZOOM,
    ],
    &[
        1120,
        1121,
        1122,
        ID_CHK_AUTOSTART,
        ID_CHK_SLEEP,
        ID_CHK_ONTOP,
        ID_EDIT_DELAY,
        ID_EDIT_RETRY,
        ID_LBL_HOTKEY_TITLE,
        ID_LBL_HOTKEY_DESC,
    ],
    &[
        1130,
        1131,
        1132,
        ID_EDIT_BROWSER,
        ID_BTN_OPEN_LOG,
        ID_BTN_UNINSTALL,
    ],
];

// Keep controls alive so switching pages preserves unsaved edits.
fn select_tab(hwnd: HWND, tab: i32) {
    ACTIVE_TAB.with(|v| v.set(tab));
    unsafe {
        for (index, ids) in PAGES.iter().enumerate() {
            let show = if TAB_QUEUE + index as i32 == tab {
                SW_SHOWNA
            } else {
                SW_HIDE
            };
            for &id in *ids {
                ShowWindow(GetDlgItem(hwnd, id), show);
            }
        }
        InvalidateRect(hwnd, null(), 1);
        for id in TAB_QUEUE..=TAB_LAST {
            InvalidateRect(GetDlgItem(hwnd, id), null(), 1);
        }
    }
}

// GDI COLORREF values are BGR.
const INK: u32 = 0x1e2020;
const ORANGE: u32 = 0x2b83ff;
const PAPER: u32 = 0xeaf9ff;
const YELLOW: u32 = 0xb7f2ff;
const WHITE: u32 = 0xffffff;

unsafe fn paint_block(dc: isize, r: RECT, color: u32) {
    SetDCBrushColor(dc, color);
    FillRect(dc, &r, GetStockObject(DC_BRUSH as i32));
}

unsafe fn paint_frame(dc: isize, mut r: RECT, color: u32) {
    paint_block(dc, r, INK);
    r.top += 2;
    r.bottom -= 2;
    r.left += 2;
    r.right -= 2;
    paint_block(dc, r, color);
}

unsafe fn paint_tv_mark(dc: isize) {
    let block = |x, y, w, h, color| {
        paint_block(
            dc,
            RECT {
                left: px(x),
                top: px(y),
                right: px(x + w),
                bottom: px(y + h),
            },
            color,
        )
    };
    block(18, 11, 40, 40, INK);
    for (i, color) in [PAPER, 0x4ed3ff, 0xbbdf76, ORANGE].into_iter().enumerate() {
        block(26 + i as i32 * 6, 20, 6, 16, color);
    }
    block(36, 36, 4, 3, PAPER);
    block(32, 39, 12, 2, PAPER);
}

// Small line icons without a dependency on modern Windows symbol fonts.
unsafe fn button_icon(dc: isize, id: i32, x: i32, y: i32) {
    let pen = CreatePen(PS_SOLID, px(2), INK);
    if pen == 0 {
        return;
    }
    let prev = SelectObject(dc, pen);
    let stroke = |path: &[(i32, i32)]| {
        MoveToEx(
            dc,
            x + px(path[0].0),
            y + px(path[0].1),
            std::ptr::null_mut(),
        );
        for &(dx, dy) in &path[1..] {
            LineTo(dc, x + px(dx), y + px(dy));
        }
    };
    match id {
        TAB_QUEUE => {
            for row in [3, 8, 13] {
                stroke(&[(1, row), (3, row)]);
                stroke(&[(6, row), (15, row)]);
            }
        }
        ID_BTN_IDENTIFY | TAB_SCREENS => {
            stroke(&[(1, 2), (15, 2), (15, 12), (1, 12), (1, 2)]);
            stroke(&[(8, 12), (8, 15)]);
            stroke(&[(4, 15), (12, 15)]);
        }
        TAB_AUTOMATION => {
            for (row, px) in [(3, 5), (8, 11), (13, 6)] {
                stroke(&[(1, row), (15, row)]);
                stroke(&[(px, row - 2), (px, row + 2)]);
            }
        }
        TAB_LAST => stroke(&[(0, 9), (4, 9), (6, 2), (10, 14), (12, 7), (16, 7)]),
        ID_BTN_SAVE => stroke(&[(1, 8), (6, 13), (15, 3)]),
        ID_BTN_CHECK_UPDATE | ID_BTN_TRAY => {
            stroke(&[(8, 1), (8, 11)]);
            stroke(&[(3, 6), (8, 11), (13, 6)]);
            stroke(&[(1, 15), (15, 15)]);
        }
        ID_BTN_RESCAN | ID_BTN_RELOAD => {
            stroke(&[
                (14, 6),
                (11, 2),
                (5, 2),
                (1, 6),
                (1, 10),
                (5, 14),
                (11, 14),
                (14, 11),
            ]);
            stroke(&[(9, 6), (14, 6), (14, 1)]);
        }
        ID_BTN_PREVIEW => {
            stroke(&[(1, 8), (6, 3), (10, 3), (15, 8), (10, 13), (6, 13), (1, 8)]);
            stroke(&[(7, 8), (9, 8)]);
        }
        ID_BTN_OPEN_LOG => {
            stroke(&[(3, 1), (13, 1), (13, 15), (3, 15), (3, 1)]);
            for row in [5, 8, 11] {
                stroke(&[(6, row), (10, row)]);
            }
        }
        ID_BTN_UNINSTALL => {
            stroke(&[(2, 4), (14, 4)]);
            stroke(&[(6, 1), (10, 1)]);
            stroke(&[(4, 5), (5, 14), (11, 14), (12, 5)]);
        }
        _ => {}
    }
    SelectObject(dc, prev);
    DeleteObject(pen);
}

unsafe fn paint_button(hwnd: HWND, item: &DRAWITEMSTRUCT) {
    let id = item.CtlID as i32;
    let dc = item.hDC;
    let active = ACTIVE_TAB.with(|v| v.get() == id);
    let fill = if item.itemState & ODS_SELECTED != 0 {
        YELLOW
    } else if active || id == ID_BTN_SAVE {
        ORANGE
    } else if id == ID_BTN_UNINSTALL {
        0xd9d9ff
    } else {
        WHITE
    };
    paint_frame(dc, item.rcItem, fill);
    let font = SendMessageW(item.hwndItem, WM_GETFONT, 0, 0);
    let old = SelectObject(dc, font);
    SetTextColor(dc, INK);
    SetBkMode(dc, TRANSPARENT as i32);
    let text = to_wide_null(&get_ctrl_text(hwnd, id));
    let mut rect = item.rcItem;
    let mut measure: RECT = zeroed();
    DrawTextW(
        dc,
        text.as_ptr(),
        -1,
        &mut measure,
        DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
    );
    let gap = px(23);
    if rect.right - rect.left >= measure.right + gap + px(6) {
        button_icon(
            dc,
            id,
            (rect.left + rect.right - measure.right - gap) / 2,
            (rect.top + rect.bottom - px(16)) / 2,
        );
        rect.left += gap;
    }
    DrawTextW(
        dc,
        text.as_ptr(),
        -1,
        &mut rect,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    if item.itemState & ODS_FOCUS != 0 {
        rect = item.rcItem;
        rect.left += 4;
        rect.right -= 4;
        rect.top += 4;
        rect.bottom -= 4;
        DrawFocusRect(dc, &rect);
    }
    SelectObject(dc, old);
}

fn refresh_controls(
    hwnd: HWND,
    config: &AppConfig,
    status_text: &str,
    preview_on_primary: bool,
    emergency_hotkey: Option<&str>,
) {
    let monitors = enumerate_monitors();
    set_ctrl_text(hwnd, ID_LBL_STATUS, status_text);
    set_ctrl_text(hwnd, ID_EDIT_URL, &config.queue_url);
    set_ctrl_text(
        hwnd,
        ID_EDIT_HEALTH_URL,
        config.health_check_url.as_deref().unwrap_or(""),
    );

    // An empty edit is the persisted automatic choice, even if a browser is installed.
    set_ctrl_text(
        hwnd,
        ID_EDIT_BROWSER,
        config.browser_path.as_deref().unwrap_or(""),
    );

    set_check(
        hwnd,
        ID_RADIO_AUTO,
        config.monitor_mode == MonitorSelectionMode::AutoSecondary,
    );
    set_check(
        hwnd,
        ID_RADIO_SPEC,
        config.monitor_mode == MonitorSelectionMode::Specific,
    );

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
        ID_EDIT_ZOOM,
        &clamp_display_zoom_percent(config.display_zoom_percent).to_string(),
    );
    set_ctrl_text(
        hwnd,
        ID_BTN_PREVIEW,
        if preview_on_primary {
            "Akhiri pratinjau"
        } else {
            "Simpan & pratinjau"
        },
    );

    if let Some(hk) = emergency_hotkey {
        set_ctrl_text(
            hwnd,
            ID_LBL_HOTKEY_TITLE,
            &format!("Pintasan darurat   /   {hk}"),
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
    let mut selected_idx = None;
    for (idx, m) in monitors.iter().filter(|m| !m.is_primary).enumerate() {
        let label = to_wide_null(&m.display_label());
        unsafe {
            SendMessageW(combo, CB_ADDSTRING, 0, label.as_ptr() as LPARAM);
        }
        if preferred_id == Some(m.device_id.as_str())
            || (preferred_id.is_none() && selected_idx.is_none())
        {
            selected_idx = Some(idx);
        }
    }
    if let Some(idx) = selected_idx {
        unsafe {
            SendMessageW(combo, CB_SETCURSEL, idx, 0);
        }
    } else if !monitors.iter().any(|m| !m.is_primary) {
        let empty = to_wide_null("Belum ada TV terhubung. Layar utama khusus pratinjau.");
        unsafe {
            let i = SendMessageW(combo, CB_ADDSTRING, 0, empty.as_ptr() as LPARAM);
            if i >= 0 {
                SendMessageW(combo, CB_SETCURSEL, i as usize, 0);
            }
        }
    }
}

fn set_ctrl_text(hwnd: HWND, id: i32, text: &str) {
    let ctrl = unsafe { GetDlgItem(hwnd, id) };
    if ctrl != 0 {
        let w = to_wide_null(text);
        unsafe {
            SetWindowTextW(ctrl, w.as_ptr());
            if id == ID_BTN_PREVIEW {
                InvalidateRect(ctrl, null(), 0);
            }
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

fn selected_monitor(hwnd: HWND) -> (Option<String>, Option<String>, HWND) {
    let sel_idx = unsafe {
        let combo = GetDlgItem(hwnd, ID_COMBO_MON);
        SendMessageW(combo, CB_GETCURSEL, 0, 0)
    };

    DIALOG_STATE.with(|s| {
        let Ok(borrow) = s.try_borrow() else {
            return (None, None, 0);
        };
        let Some(ref st) = *borrow else {
            return (None, None, 0);
        };
        let mon = if sel_idx >= 0 {
            st.monitors
                .iter()
                .filter(|m| !m.is_primary)
                .nth(sel_idx as usize)
        } else {
            None
        };
        (
            mon.map(|m| m.device_id.clone()),
            mon.map(|m| m.display_label()),
            st.host_hwnd,
        )
    })
}

fn save_form_and_apply(hwnd: HWND) -> bool {
    let raw_url = get_ctrl_text(hwnd, ID_EDIT_URL);
    let url = match normalize_and_validate_url(&raw_url) {
        Ok(u) => u,
        Err(e) => {
            select_tab(hwnd, TAB_QUEUE);
            show_msg(hwnd, "URL Tidak Valid", &e, true);
            return false;
        }
    };

    let raw_health = get_ctrl_text(hwnd, ID_EDIT_HEALTH_URL);
    let health_check_url = match normalize_optional_url(&raw_health) {
        Ok(u) => u,
        Err(e) => {
            select_tab(hwnd, TAB_QUEUE);
            show_msg(hwnd, "URL Cek API Tidak Valid", &e, true);
            return false;
        }
    };

    let mode = if is_checked(hwnd, ID_RADIO_SPEC) {
        MonitorSelectionMode::Specific
    } else {
        MonitorSelectionMode::AutoSecondary
    };

    let (pref_id, pref_label, host_hwnd) = selected_monitor(hwnd);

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
    let zoom = clamp_display_zoom_percent(
        get_ctrl_text(hwnd, ID_EDIT_ZOOM)
            .trim()
            .parse::<u32>()
            .unwrap_or(DEFAULT_DISPLAY_ZOOM_PERCENT),
    );
    set_ctrl_text(hwnd, ID_EDIT_ZOOM, &zoom.to_string());

    let existing = AppConfig::load();
    let cfg = AppConfig {
        queue_url: url,
        monitor_mode: mode,
        preferred_monitor_id: pref_id.or(existing.preferred_monitor_id),
        preferred_monitor_label: pref_label.or(existing.preferred_monitor_label),
        auto_start: is_checked(hwnd, ID_CHK_AUTOSTART),
        startup_delay_secs: delay,
        always_on_top: is_checked(hwnd, ID_CHK_ONTOP),
        prevent_sleep: is_checked(hwnd, ID_CHK_SLEEP),
        retry_interval_secs: retry,
        display_enabled: is_checked(hwnd, ID_CHK_ENABLED),
        display_zoom_percent: zoom,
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
            MB_OK
                | if is_error {
                    MB_ICONERROR
                } else {
                    MB_ICONINFORMATION
                },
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
        WM_ERASEBKGND => {
            let dc = wparam as isize;
            let mut area: RECT = zeroed();
            GetClientRect(hwnd, &mut area);
            paint_block(dc, area, PAPER);
            paint_block(
                dc,
                RECT {
                    bottom: px(63),
                    ..area
                },
                INK,
            );
            paint_block(
                dc,
                RECT {
                    bottom: px(61),
                    ..area
                },
                ORANGE,
            );
            paint_tv_mark(dc);
            paint_frame(
                dc,
                RECT {
                    left: px(18),
                    top: px(121),
                    right: px(626),
                    bottom: px(175),
                },
                YELLOW,
            );
            paint_block(
                dc,
                RECT {
                    left: px(21),
                    top: px(191),
                    right: px(629),
                    bottom: px(450),
                },
                INK,
            );
            paint_frame(
                dc,
                RECT {
                    left: px(18),
                    top: px(188),
                    right: px(626),
                    bottom: px(447),
                },
                WHITE,
            );
            1
        }
        WM_CTLCOLORSTATIC => {
            let dc = wparam as isize;
            let color = match GetDlgCtrlID(lparam) {
                BRAND => ORANGE,
                ID_LBL_STATUS => YELLOW,
                _ => WHITE,
            };
            SetBkColor(dc, color);
            SetTextColor(dc, INK);
            SetDCBrushColor(dc, color);
            GetStockObject(DC_BRUSH as i32)
        }
        WM_DRAWITEM if lparam != 0 => {
            paint_button(hwnd, &*(lparam as *const DRAWITEMSTRUCT));
            1
        }
        WM_COMMAND => {
            // Only action buttons and tabs are routed here. Ignore focus and edit notifications.
            if ((wparam >> 16) & 0xffff) != BN_CLICKED as usize {
                return 0;
            }
            let id = (wparam & 0xFFFF) as i32;
            let host_hwnd = DIALOG_STATE.with(|s| {
                s.try_borrow()
                    .ok()
                    .and_then(|b| b.as_ref().map(|d| d.host_hwnd))
                    .unwrap_or(0)
            });
            match id {
                TAB_QUEUE..=TAB_LAST => select_tab(hwnd, id),
                ID_BTN_SAVE => handle_save(hwnd),
                ID_BTN_TRAY => {
                    ShowWindow(hwnd, SW_HIDE);
                }
                ID_BTN_RESCAN => {
                    let mons = enumerate_monitors();
                    let count = mons.len();
                    let preferred = selected_monitor(hwnd)
                        .0
                        .filter(|id| mons.iter().any(|m| !m.is_primary && m.device_id == *id))
                        .or_else(|| AppConfig::load().preferred_monitor_id);
                    populate_monitor_combo(hwnd, &mons, preferred.as_deref());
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
                        let confirmed =
                            confirm_msg(hwnd, "Konfirmasi Preview Layar Utama", &body, is_warn);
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
                        let _ = std::process::Command::new("notepad.exe")
                            .arg(&log_file)
                            .spawn();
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
        WM_NCDESTROY => {
            release_dialog(hwnd);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            // Tutup window settings = sembunyi ke System Tray (Host & layar antrian tetap hidup)
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footer_fits_scaled_work_area() {
        for (dpi, fw, fh) in [(96, 16, 39), (144, 22, 56), (168, 24, 64), (192, 26, 71)] {
            for (w, h) in [(1366, 728), (1920, 1040), (2560, 1400), (1024, 560)] {
                let d = fitted_dpi(dpi, w - fw, h - fh);
                assert!(d <= dpi);
                assert!(scaled(CLIENT_WIDTH, d) + fw <= w);
                assert!(scaled(CLIENT_HEIGHT, d) + fh <= h);
                assert!(scaled(468 + 34, d) < scaled(CLIENT_HEIGHT, d));
                if w == 2560 {
                    assert_eq!(d, dpi);
                }
            }
        }
    }

    #[test]
    fn tab_controls_have_unique_ids() {
        let mut seen = std::collections::HashSet::new();
        for page in PAGES {
            assert!(!page.is_empty());
            for id in page {
                assert!(seen.insert(*id));
                assert!(!(TAB_QUEUE..=TAB_LAST).contains(id));
            }
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn reopening_fits_footer_after_resolution_change() {
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;
        let config = AppConfig::default();
        for (system, w, h) in [
            (144, 1920, 1080),
            (168, 1920, 1080),
            (192, 2560, 1440),
            (192, 1366, 728),
            (96, 1920, 1080),
            (96, 1366, 728),
        ] {
            TEST_SCREEN.with(|v| v.set(Some((system, w, h))));
            open_or_focus_settings(0, &config, "Uji", false, None);
            let hwnd = DIALOG_STATE.with(|s| s.borrow().as_ref().unwrap().hwnd);
            unsafe {
                let mut window: RECT = zeroed();
                let mut client: RECT = zeroed();
                assert_ne!(GetWindowRect(hwnd, &mut window), 0);
                assert_ne!(GetClientRect(hwnd, &mut client), 0);
                let (_, _, work) = dialog_bounds().unwrap();
                assert!(
                    window.left >= work.left
                        && window.top >= work.top
                        && window.right <= work.right
                        && window.bottom <= work.bottom
                );
                assert_eq!(client.bottom, px(CLIENT_HEIGHT));
                if h >= 1080 {
                    assert_eq!(LAYOUT_DPI.with(Cell::get), system);
                }
                for id in [ID_BTN_TRAY, ID_BTN_SAVE] {
                    let mut button: RECT = zeroed();
                    assert_ne!(GetWindowRect(GetDlgItem(hwnd, id), &mut button), 0);
                    assert!(button.bottom - button.top >= px(34) - 1);
                    assert!(button.bottom < window.bottom && button.right < window.right);
                }
                ShowWindow(hwnd, SW_HIDE);
            }
        }
        destroy_settings_if_open();
        TEST_SCREEN.with(|v| v.set(None));
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn changing_tabs_preserves_edits() {
        use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;
        open_or_focus_settings(
            0,
            &AppConfig::default(),
            "Menunggu TV terhubung",
            false,
            Some("Ctrl + Alt + Shift + S"),
        );
        let hwnd = DIALOG_STATE.with(|slot| slot.borrow().as_ref().unwrap().hwnd);
        assert_eq!(get_ctrl_text(hwnd, ID_EDIT_BROWSER), "");
        unsafe {
            SendMessageW(
                hwnd,
                WM_COMMAND,
                ((1usize) << 16) | (TAB_QUEUE + 1) as usize,
                0,
            );
        }
        assert_eq!(ACTIVE_TAB.with(Cell::get), TAB_QUEUE);
        set_ctrl_text(hwnd, ID_EDIT_URL, "http://localhost/antrean");
        for page in [0, 1, 2, 3, 0] {
            unsafe {
                SendMessageW(hwnd, WM_COMMAND, (TAB_QUEUE + page) as usize, 0);
                for (index, ids) in PAGES.iter().enumerate() {
                    for &id in *ids {
                        let child = GetDlgItem(hwnd, id);
                        assert_ne!(child, 0);
                        assert_eq!(IsWindowVisible(child) != 0, index == page as usize);
                    }
                }
                if std::env::var_os("SIGITA_TEST_SHOW_TABS").is_some() {
                    use windows_sys::Win32::UI::WindowsAndMessaging::{
                        DispatchMessageW, PeekMessageW, PM_REMOVE,
                    };
                    let start = std::time::Instant::now();
                    let mut msg = zeroed();
                    while start.elapsed().as_millis() < 1400 {
                        while PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) != 0 {
                            DispatchMessageW(&msg);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
            }
        }
        assert_eq!(get_ctrl_text(hwnd, ID_EDIT_URL), "http://localhost/antrean");
        update_status_banner("Pratinjau", true);
        assert_eq!(get_ctrl_text(hwnd, ID_BTN_PREVIEW), "Akhiri pratinjau");
        unsafe {
            assert_ne!(DestroyWindow(hwnd), 0);
        }
        assert!(DIALOG_STATE.with(|s| s.borrow().is_none()));
        let mut custom = AppConfig::default();
        custom.browser_path = Some(r"C:\Demo\browser.exe".into());
        open_or_focus_settings(0, &custom, "Uji", false, None);
        let second = DIALOG_STATE.with(|s| s.borrow().as_ref().unwrap().hwnd);
        assert_eq!(
            get_ctrl_text(second, ID_EDIT_BROWSER),
            custom.browser_path.unwrap()
        );
        destroy_settings_if_open();
        assert!(DIALOG_STATE.with(|s| s.borrow().is_none()));
    }
}
