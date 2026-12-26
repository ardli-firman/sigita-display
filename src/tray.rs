use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    PostMessageW, SetForegroundWindow, SetMenuDefaultItem, TrackPopupMenuEx, HICON, ICONINFO,
    MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, WM_NULL,
};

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
pub enum TrayIconTone {
    Active,
    Waiting,
    Inactive,
    Error,
}

impl From<DisplayStateKind> for TrayIconTone {
    fn from(state: DisplayStateKind) -> Self {
        match state {
            DisplayStateKind::Active | DisplayStateKind::PreviewPrimary => Self::Active,
            DisplayStateKind::WaitingForSecondScreen
            | DisplayStateKind::Connecting
            | DisplayStateKind::Reconnecting => Self::Waiting,
            DisplayStateKind::Hidden | DisplayStateKind::NoUrl => Self::Inactive,
            DisplayStateKind::WebViewError => Self::Error,
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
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
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: self.icon_for(self.current_tone),
            ..Default::default()
        };

        let wide: Vec<u16> = self.tooltip.encode_utf16().take(127).collect();
        for (dst, &src) in nid.szTip.iter_mut().zip(wide.iter()) {
            *dst = src;
        }
        nid
    }

    pub fn add(&mut self) {
        let nid = self.build_nid();
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() };
        self.added = ok;
        if !ok {
            tracing::warn!("Shell_NotifyIconW(NIM_ADD) gagal");
        }
    }

    /// Dipanggil ulang otomatis saat Explorer.exe restart (`TaskbarCreated`).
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
                if !Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() {
                    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
                }
            }
        } else {
            self.add();
        }
    }

    /// Menampilkan popup menu System Tray dan mengembalikan ID aksi yang dipilih user.
    /// Dipanggil lewat helper bebas-borrow `show_context_menu_for_hwnd` agar aman dari RefCell re-entrancy.
    #[allow(dead_code)]
    pub fn show_context_menu(
        &self,
        status_line: &str,
        display_enabled: bool,
        preview_on_primary: bool,
        emergency_hotkey: Option<&str>,
    ) -> Option<u32> {
        show_context_menu_for_hwnd(
            self.hwnd,
            status_line,
            display_enabled,
            preview_on_primary,
            emergency_hotkey,
        )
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
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn remove(&mut self) {
        if self.added {
            let nid = self.build_nid();
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.added = false;
        }
    }
}

/// Menampilkan popup menu System Tray tanpa menahan borrow pada `HostState`.
/// Penting: `TrackPopupMenuEx` menjalankan nested Win32 message loop; dipanggil di luar `RefCell::borrow_mut()`.
pub fn show_context_menu_for_hwnd(
    hwnd: HWND,
    status_line: &str,
    display_enabled: bool,
    preview_on_primary: bool,
    emergency_hotkey: Option<&str>,
) -> Option<u32> {
    unsafe {
        let hmenu = CreatePopupMenu().ok()?;

        let status_w = to_wide_null(status_line);
        let _ = AppendMenuW(hmenu, MF_STRING | MF_GRAYED, 0, PCWSTR(status_w.as_ptr()));
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

        let settings_w = to_wide_null("Buka Pengaturan...");
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_OPEN_SETTINGS as usize,
            PCWSTR(settings_w.as_ptr()),
        );
        let _ = SetMenuDefaultItem(hmenu, MENU_OPEN_SETTINGS, 0);

        let reload_w = to_wide_null("Reload Halaman Antrian");
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_RELOAD as usize,
            PCWSTR(reload_w.as_ptr()),
        );

        let toggle_text = if display_enabled {
            match emergency_hotkey {
                Some(hk) => format!("Sembunyikan Layar Antrian\t{hk}"),
                None => "Sembunyikan Layar Antrian".to_string(),
            }
        } else {
            "Tampilkan Layar Antrian".to_string()
        };
        let toggle_w = to_wide_null(&toggle_text);
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_TOGGLE_DISPLAY as usize,
            PCWSTR(toggle_w.as_ptr()),
        );

        let identify_w = to_wide_null("Identifikasi Layar (Nomor & GPU)");
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_IDENTIFY_SCREENS as usize,
            PCWSTR(identify_w.as_ptr()),
        );

        let preview_w = to_wide_null("Preview di Layar Utama");
        let preview_flags = MF_STRING
            | if preview_on_primary {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
        let _ = AppendMenuW(
            hmenu,
            preview_flags,
            MENU_PREVIEW_PRIMARY as usize,
            PCWSTR(preview_w.as_ptr()),
        );

        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

        let update_w = to_wide_null("Cek Update (Manual)...");
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_CHECK_UPDATE as usize,
            PCWSTR(update_w.as_ptr()),
        );

        let quit_w = to_wide_null("Keluar dari Sigita Display");
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_QUIT as usize,
            PCWSTR(quit_w.as_ptr()),
        );

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);

        let cmd = TrackPopupMenuEx(
            hmenu,
            (TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        );

        let _ = PostMessageW(Some(hwnd), WM_NULL, Default::default(), Default::default());
        let _ = DestroyMenu(hmenu);

        if cmd.0 > 0 {
            Some(cmd.0 as u32)
        } else {
            None
        }
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        self.remove();
        for icon in self.icons {
            if !icon.is_invalid() {
                unsafe {
                    let _ = DestroyIcon(icon);
                }
            }
        }
    }
}

/// Menghasilkan HICON 32x32 tajam di memori dengan indikator warna status di sudut kanan bawah.
fn create_status_icon(tone: TrayIconTone) -> HICON {
    const SIZE: i32 = 32;
    let dot_rgb: (u8, u8, u8) = match tone {
        TrayIconTone::Active => (34, 197, 94),    // Green #22C55E
        TrayIconTone::Waiting => (245, 158, 11),  // Amber #F59E0B
        TrayIconTone::Inactive => (148, 163, 184), // Slate #94A3B8
        TrayIconTone::Error => (239, 68, 68),     // Red #EF4444
    };

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE, // Top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    unsafe {
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let color_bmp: HBITMAP =
            match CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) => b,
                Err(_) => return HICON::default(),
            };

        if !bits.is_null() {
            let slice = std::slice::from_raw_parts_mut(
                bits as *mut u8,
                (SIZE * SIZE * 4) as usize,
            );
            let s = SIZE as f32;
            for y_i in 0..SIZE {
                let y = y_i as f32 / s;
                for x_i in 0..SIZE {
                    let x = x_i as f32 / s;
                    let idx = ((y_i * SIZE + x_i) * 4) as usize;

                    // Rounded square background
                    let pad = 0.06;
                    let rad = 0.22;
                    let dx = (pad + rad - x).max(0.0).max(x - (1.0 - pad - rad));
                    let dy = (pad + rad - y).max(0.0).max(y - (1.0 - pad - rad));
                    let inside_bg = (dx * dx + dy * dy).sqrt() <= rad;

                    let (mut r, mut g, mut b, mut a) = if inside_bg {
                        (14u8, 116u8, 144u8, 255u8) // Deep Cyan/Teal
                    } else {
                        (0, 0, 0, 0)
                    };

                    // Monitor outline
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

                    // Live status dot di pojok kanan bawah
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
                            // Dark ring border untuk kontras tajam di taskbar terang maupun gelap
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

        let mask_bmp = CreateBitmap(SIZE, SIZE, 1, 1, None);
        let icon_info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&icon_info).unwrap_or_default();
        let _ = DeleteObject(color_bmp.into());
        let _ = DeleteObject(mask_bmp.into());
        icon
    }
}
