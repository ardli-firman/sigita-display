use std::mem::zeroed;
use std::ptr::null;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
    FillRect, InvalidateRect, RoundRect, SelectObject, SetBkMode, SetTextColor, DT_CENTER,
    DT_SINGLELINE, DT_VCENTER, FW_BOLD, FW_NORMAL, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowLongPtrW, KillTimer, PostQuitMessage, RegisterClassW, SetTimer, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TranslateMessage, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, GWL_EXSTYLE,
    GWLP_USERDATA, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, MSG, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, WM_DESTROY, WM_NCCREATE,
    WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::autostart::to_wide_null;
use crate::monitor::{enumerate_monitors, MonitorInfo};

static OVERLAY_ACTIVE: AtomicBool = AtomicBool::new(false);
const OVERLAY_CLASS: &str = "SigitaLegacyIdentifyOverlay";
const STATUS_CLASS: &str = "SigitaLegacyReconnectScreen";
const TIMER_CLOSE_ID: usize = 9001;

pub fn is_identify_active() -> bool {
    OVERLAY_ACTIVE.load(Ordering::SeqCst)
}

struct OverlayPayload {
    index: usize,
    title: String,
    subtitle: String,
    badge: String,
    is_primary: bool,
}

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
        .name("sigita-legacy-identify".to_string())
        .spawn(move || {
            run_overlay_thread(monitors);
            OVERLAY_ACTIVE.store(false, Ordering::SeqCst);
        });
}

fn run_overlay_thread(monitors: Vec<MonitorInfo>) {
    let class_w = to_wide_null(OVERLAY_CLASS);
    let hinst = unsafe { GetModuleHandleW(null()) };

    let mut wc: WNDCLASSW = unsafe { zeroed() };
    wc.style = CS_HREDRAW | CS_VREDRAW;
    wc.lpfnWndProc = Some(overlay_wnd_proc);
    wc.hInstance = hinst;
    wc.lpszClassName = class_w.as_ptr();
    unsafe {
        RegisterClassW(&wc);
    }

    let mut hwnds = Vec::new();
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
                class_w.as_ptr(),
                null(),
                WS_POPUP,
                x,
                y,
                w,
                h,
                0,
                0,
                hinst,
                raw_ptr as *const _,
            )
        };
        if hwnd != 0 {
            unsafe {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                if hwnds.is_empty() {
                    SetTimer(hwnd, TIMER_CLOSE_ID, 3800, None);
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

    let mut msg: MSG = unsafe { zeroed() };
    while unsafe { GetMessageW(&mut msg, 0, 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    for hwnd in hwnds {
        unsafe {
            DestroyWindow(hwnd);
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
            let cs = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_TIMER => {
            if wparam == TIMER_CLOSE_ID {
                KillTimer(hwnd, TIMER_CLOSE_ID);
                PostQuitMessage(0);
            }
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = zeroed();
            GetClientRect(hwnd, &mut rc);

            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const OverlayPayload;
            if !ptr.is_null() {
                let data = &*ptr;
                let bg = CreateSolidBrush(0x001E_170F);
                FillRect(hdc, &rc, bg);
                DeleteObject(bg);

                let accent = if data.is_primary { 0x00E9_A50E } else { 0x0081_B910 };
                let pen = CreatePen(PS_SOLID as i32, 4, accent);
                let inner_bg = CreateSolidBrush(0x002A_1E11);
                let old_pen = SelectObject(hdc, pen);
                let old_brush = SelectObject(hdc, inner_bg);
                RoundRect(hdc, 4, 4, rc.right - 4, rc.bottom - 4, 18, 18);
                SelectObject(hdc, old_pen);
                SelectObject(hdc, old_brush);
                DeleteObject(pen);
                DeleteObject(inner_bg);

                SetBkMode(hdc, TRANSPARENT as i32);
                let face = to_wide_null("Segoe UI");

                let num_font = CreateFontW(76, 0, 0, 0, FW_BOLD as i32, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr());
                let old_font = SelectObject(hdc, num_font);
                SetTextColor(hdc, 0x00FF_FFFF);
                let mut num_rc = RECT { left: 16, top: 18, right: rc.right - 16, bottom: 102 };
                let mut num_w = to_wide_null(&data.index.to_string());
                DrawTextW(hdc, num_w.as_mut_ptr(), -1, &mut num_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                let badge_font = CreateFontW(18, 0, 0, 0, FW_BOLD as i32, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr());
                SelectObject(hdc, badge_font);
                SetTextColor(hdc, accent);
                let mut badge_rc = RECT { left: 16, top: 104, right: rc.right - 16, bottom: 132 };
                let mut badge_w = to_wide_null(&data.badge);
                DrawTextW(hdc, badge_w.as_mut_ptr(), -1, &mut badge_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                let title_font = CreateFontW(20, 0, 0, 0, FW_BOLD as i32, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr());
                SelectObject(hdc, title_font);
                SetTextColor(hdc, 0x00F8_F5F0);
                let mut title_rc = RECT { left: 16, top: 138, right: rc.right - 16, bottom: 168 };
                let mut title_w = to_wide_null(&data.title);
                DrawTextW(hdc, title_w.as_mut_ptr(), -1, &mut title_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                let sub_font = CreateFontW(16, 0, 0, 0, FW_NORMAL as i32, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr());
                SelectObject(hdc, sub_font);
                SetTextColor(hdc, 0x00B8_A394);
                let mut sub_rc = RECT { left: 16, top: 170, right: rc.right - 16, bottom: 204 };
                let mut sub_w = to_wide_null(&data.subtitle);
                DrawTextW(hdc, sub_w.as_mut_ptr(), -1, &mut sub_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                SelectObject(hdc, old_font);
                DeleteObject(num_font);
                DeleteObject(badge_font);
                DeleteObject(title_font);
                DeleteObject(sub_font);
            }

            EndPaint(hwnd, &ps);
            0
        }
        WM_DESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayPayload;
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Jendela status fullscreen native Win32 (dark mode) untuk ditampilkan di second screen
/// ketika jaringan LAN / server antrian belum siap atau browser sedang memulai.
struct StatusScreenData {
    headline: String,
    url: String,
    detail: String,
}

pub struct StatusBackdrop {
    hwnd: HWND,
    visible: bool,
}

impl StatusBackdrop {
    pub fn new() -> Self {
        let class_w = to_wide_null(STATUS_CLASS);
        let hinst = unsafe { GetModuleHandleW(null()) };
        let mut wc: WNDCLASSW = unsafe { zeroed() };
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = Some(status_wnd_proc);
        wc.hInstance = hinst;
        wc.lpszClassName = class_w.as_ptr();
        unsafe {
            RegisterClassW(&wc);
        }

        let data = Box::into_raw(Box::new(StatusScreenData {
            headline: "Menghubungkan ke Server Antrian...".to_string(),
            url: String::new(),
            detail: String::new(),
        }));

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_w.as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                800,
                600,
                0,
                0,
                hinst,
                data as *const _,
            )
        };
        Self {
            hwnd,
            visible: false,
        }
    }

    pub fn show(
        &mut self,
        monitor: &MonitorInfo,
        always_on_top: bool,
        headline: &str,
        url: &str,
        detail: &str,
    ) {
        if self.hwnd == 0 {
            return;
        }
        unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut StatusScreenData;
            if !ptr.is_null() {
                let d = &mut *ptr;
                d.headline = headline.to_string();
                d.url = url.to_string();
                d.detail = detail.to_string();
            }
            if !self.visible {
                // Pindahkan & resize dalam keadaan tersembunyi dulu agar tidak sempat berkedip di (0,0) Layar Utama
                SetWindowPos(
                    self.hwnd,
                    0,
                    monitor.rect.left,
                    monitor.rect.top,
                    monitor.rect.width(),
                    monitor.rect.height(),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            let is_topmost_now =
                (GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) & (WS_EX_TOPMOST as isize)) != 0;
            if !always_on_top && is_topmost_now {
                SetWindowPos(
                    self.hwnd,
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            let z = if always_on_top {
                HWND_TOPMOST
            } else {
                HWND_TOP
            };
            SetWindowPos(
                self.hwnd,
                z,
                monitor.rect.left,
                monitor.rect.top,
                monitor.rect.width(),
                monitor.rect.height(),
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            InvalidateRect(self.hwnd, null(), 1);
        }
        self.visible = true;
    }

    pub fn hide(&mut self) {
        if self.hwnd != 0 && self.visible {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }
}

impl Drop for StatusBackdrop {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            unsafe {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

unsafe extern "system" fn status_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = zeroed();
            GetClientRect(hwnd, &mut rc);

            let bg = CreateSolidBrush(0x0020_110B); // #0B1120
            FillRect(hdc, &rc, bg);
            DeleteObject(bg);

            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StatusScreenData;
            if !ptr.is_null() {
                let data = &*ptr;
                let cy = (rc.bottom - rc.top) / 2;
                let card_w = 720.min((rc.right - 40).max(320));
                let card_h = 220;
                let cx = (rc.right - card_w) / 2;
                let top = cy - card_h / 2;

                let pen = CreatePen(PS_SOLID as i32, 2, 0x00F8_BD38);
                let card_bg = CreateSolidBrush(0x002A_170F);
                let old_pen = SelectObject(hdc, pen);
                let old_brush = SelectObject(hdc, card_bg);
                RoundRect(hdc, cx, top, cx + card_w, top + card_h, 20, 20);
                SelectObject(hdc, old_pen);
                SelectObject(hdc, old_brush);
                DeleteObject(pen);
                DeleteObject(card_bg);

                SetBkMode(hdc, TRANSPARENT as i32);
                let face = to_wide_null("Segoe UI");

                let f_head = CreateFontW(30, 0, 0, 0, FW_BOLD as i32, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr());
                let old_f = SelectObject(hdc, f_head);
                SetTextColor(hdc, 0x00FC_FAF8);
                let mut r1 = RECT { left: cx + 24, top: top + 36, right: cx + card_w - 24, bottom: top + 82 };
                let mut t1 = to_wide_null(&data.headline);
                DrawTextW(hdc, t1.as_mut_ptr(), -1, &mut r1, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                let f_url = CreateFontW(20, 0, 0, 0, FW_NORMAL as i32, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr());
                SelectObject(hdc, f_url);
                SetTextColor(hdc, 0x00F8_BD38);
                let mut r2 = RECT { left: cx + 24, top: top + 92, right: cx + card_w - 24, bottom: top + 132 };
                let mut t2 = to_wide_null(&data.url);
                DrawTextW(hdc, t2.as_mut_ptr(), -1, &mut r2, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                let f_det = CreateFontW(18, 0, 0, 0, FW_NORMAL as i32, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr());
                SelectObject(hdc, f_det);
                SetTextColor(hdc, 0x00B8_A394);
                let mut r3 = RECT { left: cx + 24, top: top + 142, right: cx + card_w - 24, bottom: top + 186 };
                let mut t3 = to_wide_null(&data.detail);
                DrawTextW(hdc, t3.as_mut_ptr(), -1, &mut r3, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                SelectObject(hdc, old_f);
                DeleteObject(f_head);
                DeleteObject(f_url);
                DeleteObject(f_det);
            }

            EndPaint(hwnd, &ps);
            0
        }
        WM_DESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut StatusScreenData;
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
