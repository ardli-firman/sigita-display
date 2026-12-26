use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    PostMessageW, SetForegroundWindow, SetMenuDefaultItem, TrackPopupMenuEx, HICON, ICONINFO,
    MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, WM_NULL,
};

use crate::autostart::to_wide_null;
use crate::config::DisplayStateKind;

pub const WM_TRAY_CALLBACK: u32 = 0x8000 + 10;
const TRAY_ICON_ID: u32 = 1001;

pub const MENU_OPEN_SETTINGS: u32 = 101;
pub const MENU_RELOAD: u32 = 102;
pub const MENU_TOGGLE_DISPLAY: u32 = 103;
pub const MENU_IDENTIFY_SCREENS: u32 = 104;
pub const MENU_PREVIEW_PRIMARY: u32 = 105;
pub const MENU_CHECK_UPDATE: u32 = 107;
pub const MENU_QUIT: u32 = 106;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayIconTone {
    Active,
    Waiting,
    Inactive,
    Error,
}

impl From<DisplayStateKind> for TrayIconTone {
    fn from(s: DisplayStateKind) -> Self {
        match s {
            DisplayStateKind::Active | DisplayStateKind::PreviewPrimary => Self::Active,
            DisplayStateKind::WaitingForSecondScreen
            | DisplayStateKind::Connecting
            | DisplayStateKind::Reconnecting => Self::Waiting,
            DisplayStateKind::Hidden | DisplayStateKind::NoUrl => Self::Inactive,
            DisplayStateKind::BrowserMissing => Self::Error,
        }
    }
}

pub struct TrayController {
    hwnd: HWND,
    icons: [HICON; 4],
    current_tone: TrayIconTone,
    tooltip: String,
    added: bool,
}

impl TrayController {
    pub fn new(hwnd: HWND) -> Self {
        let icons = [
            create_status_icon(TrayIconTone::Active),
            create_status_icon(TrayIconTone::Waiting),
            create_status_icon(TrayIconTone::Inactive),
            create_status_icon(TrayIconTone::Error),
        ];
        let mut tray = Self {
            hwnd,
            icons,
            current_tone: TrayIconTone::Waiting,
            tooltip: "Sigita Display — Memulai...".to_string(),
            added: false,
        };
        tray.add();
        tray
    }

    fn icon_for(&self, tone: TrayIconTone) -> HICON {
        match tone {
            TrayIconTone::Active => self.icons[0],
            TrayIconTone::Waiting => self.icons[1],
            TrayIconTone::Inactive => self.icons[2],
            TrayIconTone::Error => self.icons[3],
        }
    }

    fn build_nid(&self) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = self.hwnd;
        nid.uID = TRAY_ICON_ID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_CALLBACK;
        nid.hIcon = self.icon_for(self.current_tone);

        let wide: Vec<u16> = self.tooltip.encode_utf16().take(127).collect();
        for (dst, &src) in nid.szTip.iter_mut().zip(wide.iter()) {
            *dst = src;
        }
        nid
    }

    pub fn add(&mut self) {
        let nid = self.build_nid();
        self.added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) != 0 };
    }

    pub fn re_add(&mut self) {
        self.added = false;
        self.add();
    }

    pub fn update_status(&mut self, state: DisplayStateKind, status_text: &str) {
        let tone = TrayIconTone::from(state);
        let tip = format!("Sigita Display — {status_text}");
        if tone == self.current_tone && tip == self.tooltip && self.added {
            return;
        }
        self.current_tone = tone;
        self.tooltip = tip;

        let nid = self.build_nid();
        if self.added {
            unsafe {
                if Shell_NotifyIconW(NIM_MODIFY, &nid) == 0 {
                    Shell_NotifyIconW(NIM_ADD, &nid);
                }
            }
        } else {
            self.add();
        }
    }

    pub fn show_balloon(&mut self, title: &str, body: &str) {
        if !self.added {
            self.add();
        }
        let mut nid = self.build_nid();
        nid.uFlags |= NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO;
        for (dst, src) in nid
            .szInfoTitle
            .iter_mut()
            .zip(title.encode_utf16().take(63))
        {
            *dst = src;
        }
        for (dst, src) in nid.szInfo.iter_mut().zip(body.encode_utf16().take(255)) {
            *dst = src;
        }
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn remove(&mut self) {
        if self.added {
            let nid = self.build_nid();
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.added = false;
        }
    }
}

/// Menampilkan popup menu System Tray tanpa menahan borrow pada `LegacyHost`.
pub fn show_context_menu_for_hwnd(
    hwnd: HWND,
    status_line: &str,
    display_enabled: bool,
    preview_on_primary: bool,
    emergency_hotkey: Option<&str>,
) -> Option<u32> {
    unsafe {
        let hmenu = CreatePopupMenu();
        if hmenu == 0 {
            return None;
        }

        let status_w = to_wide_null(status_line);
        AppendMenuW(hmenu, MF_STRING | MF_GRAYED, 0, status_w.as_ptr());
        AppendMenuW(hmenu, MF_SEPARATOR, 0, null());

        let settings_w = to_wide_null("Buka Pengaturan...");
        AppendMenuW(hmenu, MF_STRING, MENU_OPEN_SETTINGS as usize, settings_w.as_ptr());
        SetMenuDefaultItem(hmenu, MENU_OPEN_SETTINGS, 0);

        let reload_w = to_wide_null("Reload Halaman Antrian");
        AppendMenuW(hmenu, MF_STRING, MENU_RELOAD as usize, reload_w.as_ptr());

        let toggle_str = if display_enabled {
            match emergency_hotkey {
                Some(hk) => format!("Sembunyikan Layar Antrian\t{hk}"),
                None => "Sembunyikan Layar Antrian".to_string(),
            }
        } else {
            "Tampilkan Layar Antrian".to_string()
        };
        let toggle_w = to_wide_null(&toggle_str);
        AppendMenuW(hmenu, MF_STRING, MENU_TOGGLE_DISPLAY as usize, toggle_w.as_ptr());

        let id_w = to_wide_null("Identifikasi Layar (Nomor & GPU)");
        AppendMenuW(hmenu, MF_STRING, MENU_IDENTIFY_SCREENS as usize, id_w.as_ptr());

        let prev_w = to_wide_null("Preview di Layar Utama");
        let prev_flags = MF_STRING | if preview_on_primary { MF_CHECKED } else { MF_UNCHECKED };
        AppendMenuW(hmenu, prev_flags, MENU_PREVIEW_PRIMARY as usize, prev_w.as_ptr());

        AppendMenuW(hmenu, MF_SEPARATOR, 0, null());

        let update_w = to_wide_null("Cek Update (Manual)...");
        AppendMenuW(hmenu, MF_STRING, MENU_CHECK_UPDATE as usize, update_w.as_ptr());

        let quit_w = to_wide_null("Keluar dari Sigita Display");
        AppendMenuW(hmenu, MF_STRING, MENU_QUIT as usize, quit_w.as_ptr());

        let mut pt: POINT = zeroed();
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);

        let cmd = TrackPopupMenuEx(
            hmenu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            hwnd,
            null(),
        );

        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(hmenu);

        if cmd > 0 { Some(cmd as u32) } else { None }
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        self.remove();
        for icon in self.icons {
            if icon != 0 {
                unsafe {
                    DestroyIcon(icon);
                }
            }
        }
    }
}

fn create_status_icon(tone: TrayIconTone) -> HICON {
    const SIZE: i32 = 32;
    let dot_rgb: (u8, u8, u8) = match tone {
        TrayIconTone::Active => (34, 197, 94),
        TrayIconTone::Waiting => (245, 158, 11),
        TrayIconTone::Inactive => (148, 163, 184),
        TrayIconTone::Error => (239, 68, 68),
    };

    let mut bmi: BITMAPINFO = unsafe { zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: SIZE,
        biHeight: -SIZE,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB as u32,
        ..unsafe { zeroed() }
    };

    unsafe {
        let mut bits: *mut core::ffi::c_void = null_mut();
        let color_bmp: HBITMAP = CreateDIBSection(0, &bmi, DIB_RGB_COLORS, &mut bits, 0, 0);
        if color_bmp == 0 {
            return 0;
        }

        if !bits.is_null() {
            let slice =
                std::slice::from_raw_parts_mut(bits as *mut u8, (SIZE * SIZE * 4) as usize);
            let s = SIZE as f32;
            for y_i in 0..SIZE {
                let y = y_i as f32 / s;
                for x_i in 0..SIZE {
                    let x = x_i as f32 / s;
                    let idx = ((y_i * SIZE + x_i) * 4) as usize;

                    let pad = 0.06;
                    let rad = 0.22;
                    let dx = (pad + rad - x).max(0.0).max(x - (1.0 - pad - rad));
                    let dy = (pad + rad - y).max(0.0).max(y - (1.0 - pad - rad));
                    let inside_bg = (dx * dx + dy * dy).sqrt() <= rad;

                    let (mut r, mut g, mut b, mut a) = if inside_bg {
                        (14u8, 116u8, 144u8, 255u8)
                    } else {
                        (0, 0, 0, 0)
                    };

                    let in_screen = x >= 0.16 && x <= 0.84 && y >= 0.18 && y <= 0.66;
                    let in_inner = x >= 0.24 && x <= 0.76 && y >= 0.26 && y <= 0.58;
                    let in_stand = x >= 0.43 && x <= 0.57 && y > 0.66 && y <= 0.78;
                    let in_base = x >= 0.30 && x <= 0.70 && y >= 0.76 && y <= 0.84;

                    if (in_screen && !in_inner) || in_stand || in_base {
                        r = 255;
                        g = 255;
                        b = 255;
                        a = 255;
                    } else if in_inner {
                        r = 15;
                        g = 23;
                        b = 42;
                        a = 255;
                    }

                    let ddx = x - 0.77;
                    let ddy = y - 0.77;
                    let d = (ddx * ddx + ddy * ddy).sqrt();
                    if d <= 0.21 {
                        if d <= 0.16 {
                            r = dot_rgb.0;
                            g = dot_rgb.1;
                            b = dot_rgb.2;
                            a = 255;
                        } else {
                            r = 15;
                            g = 23;
                            b = 42;
                            a = 255;
                        }
                    }

                    slice[idx] = b;
                    slice[idx + 1] = g;
                    slice[idx + 2] = r;
                    slice[idx + 3] = a;
                }
            }
        }

        let mask_bmp = CreateBitmap(SIZE, SIZE, 1, 1, null());
        let icon_info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&icon_info);
        DeleteObject(color_bmp);
        DeleteObject(mask_bmp);
        icon
    }
}
