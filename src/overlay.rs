use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
    FillRect, RoundRect, SelectObject, SetBkMode, SetTextColor, DT_CENTER, DT_SINGLELINE,
    DT_VCENTER, FONT_CHARSET, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY, FW_BOLD,
    FW_NORMAL, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowLongPtrW, KillTimer, PostQuitMessage, RegisterClassW, SetTimer, SetWindowLongPtrW,
    ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, MSG, SW_SHOWNOACTIVATE,
    WM_DESTROY, WM_NCCREATE, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::monitor::{enumerate_monitors, MonitorInfo};

static OVERLAY_ACTIVE: AtomicBool = AtomicBool::new(false);
const OVERLAY_CLASS: &str = "SigitaDisplayIdentifyOverlay";
const TIMER_CLOSE_ID: usize = 9001;

pub fn is_identify_active() -> bool {
    OVERLAY_ACTIVE.load(Ordering::SeqCst)
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

struct OverlayPayload {
    index: usize,
    title: String,
    subtitle: String,
    badge: String,
    is_primary: bool,
}

/// Menampilkan overlay identifikasi nomor layar & info GPU/VGA di setiap monitor aktif selama 3.8 detik.
/// Berjalan di background thread sendiri sehingga tidak memblokir Host maupun WebView2.
pub fn show_identify_overlays() {
    if OVERLAY_ACTIVE.swap(true, Ordering::SeqCst) {
        return;
    }

    let monitors = enumerate_monitors();
    if monitors.is_empty() {
        OVERLAY_ACTIVE.store(false, Ordering::SeqCst);
        return;
    }

    let _ = thread::Builder::new()
        .name("sigita-identify-overlay".to_string())
        .spawn(move || {
            run_overlay_thread(monitors);
            OVERLAY_ACTIVE.store(false, Ordering::SeqCst);
        });
}

fn run_overlay_thread(monitors: Vec<MonitorInfo>) {
    let class_w = to_wide_null(OVERLAY_CLASS);
    let hinstance: HINSTANCE = unsafe {
        GetModuleHandleW(PCWSTR::null())
            .map(HINSTANCE::from)
            .unwrap_or_default()
    };

    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(overlay_wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_w.as_ptr()),
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let mut hwnds: Vec<HWND> = Vec::new();
    for m in &monitors {
        let w = 440.min((m.rect.width() - 40).max(260));
        let h = 230.min((m.rect.height() - 40).max(160));
        let x = m.rect.left + (m.rect.width() - w) / 2;
        let y = m.rect.top + (m.rect.height() - h) / 2;

        let payload = Box::new(OverlayPayload {
            index: m.index,
            title: format!("{} ({}x{})", m.friendly_name, m.rect.width(), m.rect.height()),
            subtitle: format!("{} • {}", m.adapter_name, m.connector),
            badge: if m.is_primary {
                format!("LAYAR UTAMA • {}", m.gpu_hint)
            } else {
                format!("SECOND SCREEN • {}", m.gpu_hint)
            },
            is_primary: m.is_primary,
        });
        let raw_ptr = Box::into_raw(payload);

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                PCWSTR(class_w.as_ptr()),
                PCWSTR::null(),
                WS_POPUP,
                x,
                y,
                w,
                h,
                None,
                None,
                Some(hinstance),
                Some(raw_ptr as *const _),
            )
        };

        if let Ok(hwnd) = hwnd {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                if hwnds.is_empty() {
                    let _ = SetTimer(Some(hwnd), TIMER_CLOSE_ID, 3800, None);
                }
            }
            hwnds.push(hwnd);
        } else {
            unsafe {
                drop(Box::from_raw(raw_ptr));
            }
        }
    }

    if hwnds.is_empty() {
        return;
    }

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0).as_bool() } {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    for hwnd in hwnds {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = &*(lparam.0 as *const windows::Win32::UI::WindowsAndMessaging::CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_CLOSE_ID {
                let _ = KillTimer(Some(hwnd), TIMER_CLOSE_ID);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);

            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const OverlayPayload;
            if !ptr.is_null() {
                let data = &*ptr;
                let bg = CreateSolidBrush(COLORREF(0x001E_170F)); // Deep slate (#0F171E in BGR)
                FillRect(hdc, &rc, bg);
                let _ = DeleteObject(bg.into());

                let accent = if data.is_primary {
                    COLORREF(0x00E9_A50E) // Sky blue (#0EA5E9)
                } else {
                    COLORREF(0x0081_B910) // Emerald (#10B981)
                };
                let pen = CreatePen(PS_SOLID, 4, accent);
                let inner_bg = CreateSolidBrush(COLORREF(0x002A_1E11));
                let old_pen = SelectObject(hdc, pen.into());
                let old_brush = SelectObject(hdc, inner_bg.into());
                let _ = RoundRect(hdc, 4, 4, rc.right - 4, rc.bottom - 4, 18, 18);
                let _ = SelectObject(hdc, old_pen);
                let _ = SelectObject(hdc, old_brush);
                let _ = DeleteObject(pen.into());
                let _ = DeleteObject(inner_bg.into());

                SetBkMode(hdc, TRANSPARENT);
                let face = to_wide_null("Segoe UI");

                // Nomor layar besar
                let num_font = CreateFontW(
                    76,
                    0,
                    0,
                    0,
                    FW_BOLD.0 as i32,
                    0,
                    0,
                    0,
                    FONT_CHARSET(0),
                    FONT_OUTPUT_PRECISION(0),
                    FONT_CLIP_PRECISION(0),
                    FONT_QUALITY(5),
                    0,
                    PCWSTR(face.as_ptr()),
                );
                let old_font = SelectObject(hdc, num_font.into());
                SetTextColor(hdc, COLORREF(0x00FF_FFFF));
                let mut num_rc = RECT { left: 16, top: 18, right: rc.right - 16, bottom: 102 };
                let mut num_w = to_wide_null(&data.index.to_string());
                let _ = DrawTextW(hdc, &mut num_w, &mut num_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                // Badge role + GPU hint
                let badge_font = CreateFontW(
                    18,
                    0,
                    0,
                    0,
                    FW_BOLD.0 as i32,
                    0,
                    0,
                    0,
                    FONT_CHARSET(0),
                    FONT_OUTPUT_PRECISION(0),
                    FONT_CLIP_PRECISION(0),
                    FONT_QUALITY(5),
                    0,
                    PCWSTR(face.as_ptr()),
                );
                let _ = SelectObject(hdc, badge_font.into());
                SetTextColor(hdc, accent);
                let mut badge_rc = RECT { left: 16, top: 104, right: rc.right - 16, bottom: 132 };
                let mut badge_w = to_wide_null(&data.badge);
                let _ = DrawTextW(hdc, &mut badge_w, &mut badge_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                // Nama monitor & resolusi
                let title_font = CreateFontW(
                    20,
                    0,
                    0,
                    0,
                    FW_BOLD.0 as i32,
                    0,
                    0,
                    0,
                    FONT_CHARSET(0),
                    FONT_OUTPUT_PRECISION(0),
                    FONT_CLIP_PRECISION(0),
                    FONT_QUALITY(5),
                    0,
                    PCWSTR(face.as_ptr()),
                );
                let _ = SelectObject(hdc, title_font.into());
                SetTextColor(hdc, COLORREF(0x00F8_F5F0));
                let mut title_rc = RECT { left: 16, top: 138, right: rc.right - 16, bottom: 168 };
                let mut title_w = to_wide_null(&data.title);
                let _ = DrawTextW(hdc, &mut title_w, &mut title_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                // Info GPU adapter + konektor
                let sub_font = CreateFontW(
                    16,
                    0,
                    0,
                    0,
                    FW_NORMAL.0 as i32,
                    0,
                    0,
                    0,
                    FONT_CHARSET(0),
                    FONT_OUTPUT_PRECISION(0),
                    FONT_CLIP_PRECISION(0),
                    FONT_QUALITY(5),
                    0,
                    PCWSTR(face.as_ptr()),
                );
                let _ = SelectObject(hdc, sub_font.into());
                SetTextColor(hdc, COLORREF(0x00B8_A394));
                let mut sub_rc = RECT { left: 16, top: 170, right: rc.right - 16, bottom: 204 };
                let mut sub_w = to_wide_null(&data.subtitle);
                let _ = DrawTextW(hdc, &mut sub_w, &mut sub_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                let _ = SelectObject(hdc, old_font);
                let _ = DeleteObject(num_font.into());
                let _ = DeleteObject(badge_font.into());
                let _ = DeleteObject(title_font.into());
                let _ = DeleteObject(sub_font.into());
            }

            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayPayload;
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
