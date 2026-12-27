use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
    FillRect, GetDC, GetDeviceCaps, GetMonitorInfoW, InvalidateRect, MonitorFromPoint, ReleaseDC,
    RoundRect, SelectObject, SetBkMode, SetTextColor, DT_CALCRECT, DT_CENTER, DT_LEFT,
    DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, FONT_CHARSET, FONT_CLIP_PRECISION,
    FONT_OUTPUT_PRECISION, FONT_QUALITY, FW_BOLD, FW_NORMAL, FW_SEMIBOLD, HDC, HFONT, LOGPIXELSX,
    MONITORINFO, MONITOR_DEFAULTTOPRIMARY, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos, GetWindowLongPtrW,
    GetWindowRect, LoadCursorW, PostMessageW, RegisterClassW, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HWND_TOPMOST, IDC_ARROW, MA_NOACTIVATE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE,
    SW_SHOWNOACTIVATE, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CLOSE, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCDESTROY, WM_PAINT, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::config::DisplayStateKind;

const ALERT_WND_CLASS: &str = "SigitaPrimaryAlertWnd";

/// Pesan balik dari kartu alert persisten di layar utama ke Host (bebas RefCell re-entrancy).
pub const WM_ALERT_PRIMARY_ACTION: u32 = 0x8000 + 36;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertCorner {
    TopCenter,
    BottomRight,
    BottomLeft,
    TopLeft,
    TopRight,
}

impl AlertCorner {
    pub fn next(self) -> Self {
        match self {
            Self::BottomRight => Self::BottomLeft,
            Self::BottomLeft => Self::TopLeft,
            Self::TopLeft => Self::TopRight,
            Self::TopRight => Self::TopCenter,
            Self::TopCenter => Self::BottomRight,
        }
    }
}

use DisplayStateKind::WebViewError as DisplayUnavailable;
include!("alert_card.rs");

struct AlertWindowData {
    host_hwnd: HWND,
    spec: Option<AlertSpec>,
    corner: AlertCorner,
    custom_pos: Option<(i32, i32)>,
    dpi: i32,
    card_w: i32,
    card_h: i32,
    dragging: bool,
    drag_offset_x: i32,
    drag_offset_y: i32,
    rc_btn_corner: RECT,
    rc_btn_primary: RECT,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn scale_dpi(px: i32, dpi: i32) -> i32 {
    (px * dpi + 48) / 96
}

fn current_system_dpi() -> i32 {
    unsafe {
        let hdc = GetDC(None);
        if hdc.is_invalid() {
            return 96;
        }
        let dpi = GetDeviceCaps(Some(hdc), LOGPIXELSX);
        let _ = ReleaseDC(None, hdc);
        if dpi >= 96 {
            dpi
        } else {
            96
        }
    }
}

fn primary_work_area() -> RECT {
    primary_monitor_bounds().1
}

fn primary_monitor_bounds() -> (RECT, RECT) {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return (mi.rcMonitor, mi.rcWork);
        }
    }
    let fallback = rect(0, 0, 1280, 720);
    (fallback, fallback)
}

fn compute_corner_pos(work: RECT, corner: AlertCorner, w: i32, h: i32, margin: i32) -> (i32, i32) {
    let x = match corner {
        AlertCorner::TopCenter => work.left + (work.right - work.left - w) / 2,
        AlertCorner::BottomRight | AlertCorner::TopRight => {
            (work.right - w - margin).max(work.left + margin)
        }
        AlertCorner::BottomLeft | AlertCorner::TopLeft => work.left + margin,
    };
    let y = match corner {
        AlertCorner::BottomRight | AlertCorner::BottomLeft => {
            (work.bottom - h - margin).max(work.top + margin)
        }
        AlertCorner::TopCenter | AlertCorner::TopLeft | AlertCorner::TopRight => work.top + margin,
    };
    (x, y)
}

fn clamp_pos_to_work(work: RECT, x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
    let max_x = (work.right - w).max(work.left);
    let max_y = (work.bottom - h).max(work.top);
    (x.clamp(work.left, max_x), y.clamp(work.top, max_y))
}

fn pt_in_rect(rc: &RECT, x: i32, y: i32) -> bool {
    rc.right > rc.left && rc.bottom > rc.top && x >= rc.left && x <= rc.right && y >= rc.top && y <= rc.bottom
}

unsafe fn make_scaled_font(face_w: &[u16], base_px: i32, dpi: i32, weight: i32) -> HFONT {
    CreateFontW(
        -scale_dpi(base_px, dpi),
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        FONT_CHARSET(0),
        FONT_OUTPUT_PRECISION(0),
        FONT_CLIP_PRECISION(0),
        FONT_QUALITY(5),
        0,
        PCWSTR(face_w.as_ptr()),
    )
}

unsafe fn measure_wrapped_height(hdc: HDC, font: HFONT, text: &str, width: i32) -> i32 {
    let old = SelectObject(hdc, font.into());
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: width.max(40),
        bottom: 0,
    };
    let mut wide: Vec<u16> = OsStr::new(text).encode_wide().collect();
    let h = DrawTextW(hdc, &mut wide, &mut rc, DT_CALCRECT | DT_LEFT | DT_WORDBREAK);
    SelectObject(hdc, old);
    h.max(rc.bottom - rc.top).max(1)
}

fn measure_card_at_dpi(spec: &AlertSpec, work: RECT, dpi: i32) -> (i32, i32, i32) {
    unsafe {
        let hdc = GetDC(None);
        if hdc.is_invalid() {
            return (
                dpi,
                scale_dpi(BASE_CARD_WIDTH, dpi),
                scale_dpi(BASE_CARD_MIN_HEIGHT + 60, dpi),
            );
        }
        let layout = compute_card_layout(hdc, spec, dpi, work);
        let _ = ReleaseDC(None, hdc);
        (layout.dpi, layout.card_w, layout.card_h)
    }
}

/// Kartu alert melayang persisten di layar utama (tidak bisa di-close, tidak mencuri fokus).
pub struct PrimaryAlertWindow {
    hwnd: HWND,
    visible: bool,
    last_spec: Option<AlertSpec>,
}

impl PrimaryAlertWindow {
    pub fn create(host_hwnd: HWND) -> Self {
        let hinstance: HINSTANCE = unsafe {
            GetModuleHandleW(PCWSTR::null())
                .map(HINSTANCE::from)
                .unwrap_or_default()
        };
        let class_w = to_wide_null(ALERT_WND_CLASS);
        let arrow_cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(alert_wnd_proc),
            hInstance: hinstance,
            hCursor: arrow_cursor,
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }

        let dpi = current_system_dpi();
        let init_w = scale_dpi(BASE_CARD_WIDTH, dpi);
        let init_h = scale_dpi(BASE_CARD_MIN_HEIGHT + 60, dpi);
        let work = primary_work_area();
        let (x, y) = compute_corner_pos(
            work,
            AlertCorner::TopCenter,
            init_w,
            init_h,
            scale_dpi(BASE_EDGE_MARGIN, dpi),
        );

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                PCWSTR(class_w.as_ptr()),
                PCWSTR::null(),
                WS_POPUP,
                x,
                y,
                init_w,
                init_h,
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .unwrap_or_default();

        if !hwnd.is_invalid() {
            let data = Box::into_raw(Box::new(AlertWindowData {
                host_hwnd,
                spec: None,
                corner: AlertCorner::TopCenter,
                custom_pos: None,
                dpi,
                card_w: init_w,
                card_h: init_h,
                dragging: false,
                drag_offset_x: 0,
                drag_offset_y: 0,
                rc_btn_corner: RECT::default(),
                rc_btn_primary: RECT::default(),
            }));
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, data as isize);
            }
        }

        Self {
            hwnd,
            visible: false,
            last_spec: None,
        }
    }

    pub fn update(&mut self, spec: Option<AlertSpec>) {
        if self.hwnd.is_invalid() {
            return;
        }
        let Some(new_spec) = spec else {
            self.hide();
            return;
        };

        let changed = self.last_spec.as_ref() != Some(&new_spec);
        self.last_spec = Some(new_spec.clone());

        let (monitor, work) = primary_monitor_bounds();
        let dpi = alert_layout_dpi(current_system_dpi(), monitor);
        let (dpi, card_w, card_h) = measure_card_at_dpi(&new_spec, work, dpi);

        let size_changed = unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut AlertWindowData;
            if !ptr.is_null() {
                let d = &mut *ptr;
                // A new incident starts at the top center. Keep any manual move while visible.
                if !self.visible {
                    d.corner = AlertCorner::TopCenter;
                    d.custom_pos = None;
                }
                let sc = d.card_w != card_w || d.card_h != card_h || d.dpi != dpi;
                d.dpi = dpi;
                d.card_w = card_w;
                d.card_h = card_h;
                d.spec = Some(new_spec);
                sc
            } else {
                false
            }
        };

        if !self.visible {
            self.reposition_on_primary(true);
            self.visible = true;
        } else if changed || size_changed {
            if size_changed {
                self.reposition_on_primary(false);
            }
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, true);
            }
        }
    }

    pub fn hide(&mut self) {
        self.last_spec = None;
        if !self.hwnd.is_invalid() {
            unsafe {
                let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut AlertWindowData;
                if !ptr.is_null() && (*ptr).dragging {
                    (*ptr).dragging = false;
                    let _ = ReleaseCapture();
                }
            }
        }
        if self.visible && !self.hwnd.is_invalid() {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Menjaga kartu tetap terlihat di atas Taskbar/aplikasi pada layar utama tanpa mencuri fokus.
    pub fn ensure_topmost_and_in_bounds(&self) {
        if !self.visible || self.hwnd.is_invalid() {
            return;
        }
        self.reposition_on_primary(false);
    }

    fn reposition_on_primary(&self, show_now: bool) {
        if self.hwnd.is_invalid() {
            return;
        }
        let (monitor, work) = primary_monitor_bounds();
        let (x, y, w, h) = unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut AlertWindowData;
            if !ptr.is_null() {
                let d = &mut *ptr;
                // Jangan mengganggu atau memindahkan kartu saat user sedang drag!
                if d.dragging && !show_now {
                    return;
                }
                if let Some(ref spec) = d.spec {
                    let dpi = alert_layout_dpi(current_system_dpi(), monitor);
                    let (dpi, cw, ch) = measure_card_at_dpi(spec, work, dpi);
                    d.dpi = dpi;
                    d.card_w = cw;
                    d.card_h = ch;
                }
                let margin = scale_dpi(BASE_EDGE_MARGIN, d.dpi);
                let (nx, ny) = if let Some((cx, cy)) = d.custom_pos {
                    let clamped = clamp_pos_to_work(work, cx, cy, d.card_w, d.card_h);
                    d.custom_pos = Some(clamped);
                    clamped
                } else {
                    compute_corner_pos(work, d.corner, d.card_w, d.card_h, margin)
                };
                (nx, ny, d.card_w, d.card_h)
            } else {
                let dpi = current_system_dpi();
                let cw = scale_dpi(BASE_CARD_WIDTH, dpi);
                let ch = scale_dpi(BASE_CARD_MIN_HEIGHT + 60, dpi);
                let (nx, ny) = compute_corner_pos(
                    work,
                    AlertCorner::TopCenter,
                    cw,
                    ch,
                    scale_dpi(BASE_EDGE_MARGIN, dpi),
                );
                (nx, ny, cw, ch)
            }
        };

        unsafe {
            if show_now {
                // Pindahkan dalam keadaan tersembunyi dulu, lalu SW_SHOWNOACTIVATE -> HWND_TOPMOST
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    x,
                    y,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = InvalidateRect(Some(self.hwnd), None, true);
            } else {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    x,
                    y,
                    w,
                    h,
                    SWP_NOACTIVATE,
                );
            }
        }
    }

    pub fn destroy(&mut self) {
        self.hide();
        if !self.hwnd.is_invalid() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = HWND::default();
        }
    }
}

unsafe extern "system" fn alert_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => {
            // 0% pencurian fokus ketikan dari SIMRS / aplikasi petugas!
            LRESULT(MA_NOACTIVATE as isize)
        }
        WM_CLOSE => {
            // Alert persisten TIDAK bisa ditutup manual (hanya hilang otomatis saat antrian normal!)
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AlertWindowData;
            if !ptr.is_null() {
                let d = &mut *ptr;
                if pt_in_rect(&d.rc_btn_corner, x, y) {
                    d.corner = d.corner.next();
                    d.custom_pos = None;
                    let work = primary_work_area();
                    let margin = scale_dpi(BASE_EDGE_MARGIN, d.dpi);
                    let (nx, ny) = compute_corner_pos(work, d.corner, d.card_w, d.card_h, margin);
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        nx,
                        ny,
                        d.card_w,
                        d.card_h,
                        SWP_NOACTIVATE,
                    );
                    let _ = InvalidateRect(Some(hwnd), None, true);
                    return LRESULT(0);
                }
                if pt_in_rect(&d.rc_btn_primary, x, y) {
                    if let Some(ref spec) = d.spec {
                        let code = match spec.primary_action {
                            AlertPrimaryAction::RescanScreens => 1usize,
                            AlertPrimaryAction::ReloadDisplay => 2usize,
                            AlertPrimaryAction::EnableDisplay => 3usize,
                            AlertPrimaryAction::InformOnly => return LRESULT(0),
                        };
                        let _ = PostMessageW(
                            Some(d.host_hwnd),
                            WM_ALERT_PRIMARY_ACTION,
                            WPARAM(code),
                            LPARAM(0),
                        );
                    }
                    return LRESULT(0);
                }
                // Drag kartu bila user menggeser area header/badan kartu (tetap tanpa curi fokus!)
                let mut wr = RECT::default();
                let mut cur = POINT::default();
                if GetWindowRect(hwnd, &mut wr).is_ok() && GetCursorPos(&mut cur).is_ok() {
                    d.dragging = true;
                    d.drag_offset_x = cur.x - wr.left;
                    d.drag_offset_y = cur.y - wr.top;
                    SetCapture(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AlertWindowData;
            if !ptr.is_null() {
                let d = &mut *ptr;
                if d.dragging {
                    let mut cur = POINT::default();
                    if GetCursorPos(&mut cur).is_ok() {
                        let work = primary_work_area();
                        let (nx, ny) = clamp_pos_to_work(
                            work,
                            cur.x - d.drag_offset_x,
                            cur.y - d.drag_offset_y,
                            d.card_w,
                            d.card_h,
                        );
                        d.custom_pos = Some((nx, ny));
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            nx,
                            ny,
                            d.card_w,
                            d.card_h,
                            SWP_NOACTIVATE,
                        );
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AlertWindowData;
            if !ptr.is_null() && (*ptr).dragging {
                (*ptr).dragging = false;
                let _ = ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AlertWindowData;
            if !ptr.is_null() && (*ptr).dragging {
                (*ptr).dragging = false;
                if msg == WM_CANCELMODE {
                    let _ = ReleaseCapture();
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);

            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AlertWindowData;
            if !ptr.is_null() {
                let d = &mut *ptr;
                if let Some(spec) = d.spec.clone() {
                    paint_alert_card(hdc, rc, &spec, d);
                }
            }

            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AlertWindowData;
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

const BOLD_WEIGHT: i32 = FW_BOLD.0 as i32;
const SEMIBOLD_WEIGHT: i32 = FW_SEMIBOLD.0 as i32;
const NORMAL_WEIGHT: i32 = FW_NORMAL.0 as i32;
fn color(rgb: u32) -> COLORREF {
    COLORREF(rgb.swap_bytes() >> 8)
}

unsafe fn dispose_font(font: HFONT) {
    let _ = DeleteObject(font.into());
}

unsafe fn fill(hdc: HDC, rc: RECT, bg: COLORREF) {
    let brush = CreateSolidBrush(bg);
    FillRect(hdc, &rc, brush);
    let _ = DeleteObject(brush.into());
}

unsafe fn text_block(hdc: HDC, mut rc: RECT, font: HFONT, fg: COLORREF, text: &str) {
    SetBkMode(hdc, TRANSPARENT);
    let old = SelectObject(hdc, font.into());
    SetTextColor(hdc, fg);
    draw_text_w(hdc, text, &mut rc, DT_LEFT | DT_WORDBREAK);
    SelectObject(hdc, old);
}

unsafe fn draw_text_w(
    hdc: HDC,
    text: &str,
    rc: &mut RECT,
    flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
) {
    let mut wide: Vec<u16> = OsStr::new(text).encode_wide().collect();
    DrawTextW(hdc, &mut wide, rc, flags);
}

unsafe fn draw_rounded_button(
    hdc: HDC,
    rc: RECT,
    bg: COLORREF,
    border: COLORREF,
    fg: COLORREF,
    font: HFONT,
    label: &str,
    radius: i32,
) {
    let br = CreateSolidBrush(bg);
    let pen = CreatePen(PS_SOLID, 1, border);
    let op = SelectObject(hdc, pen.into());
    let ob = SelectObject(hdc, br.into());
    let _ = RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, radius, radius);
    SelectObject(hdc, op);
    SelectObject(hdc, ob);
    let _ = DeleteObject(br.into());
    let _ = DeleteObject(pen.into());

    SetBkMode(hdc, TRANSPARENT);
    let of = SelectObject(hdc, font.into());
    SetTextColor(hdc, fg);
    let mut txt_rc = rc;
    draw_text_w(hdc, label, &mut txt_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    SelectObject(hdc, of);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alert_hides_when_active_healthy_or_during_startup_or_loading() {
        assert!(select_alert_spec(DisplayStateKind::Active, false, true, false).is_none());
        assert!(select_alert_spec(DisplayStateKind::WaitingForSecondScreen, true, true, false).is_none());
        assert!(select_alert_spec(DisplayStateKind::Connecting, false, false, false).is_none());
        assert!(select_alert_spec(DisplayStateKind::Connecting, false, true, false).is_none());
    }

    #[test]
    fn alert_shows_for_all_disruptions_and_server_degraded_without_technical_jargon() {
        let cases = [
            select_alert_spec(DisplayStateKind::WaitingForSecondScreen, false, true, false),
            select_alert_spec(DisplayStateKind::Reconnecting, false, true, false),
            select_alert_spec(DisplayStateKind::WebViewError, false, true, false),
            select_alert_spec(DisplayStateKind::Hidden, false, true, false),
            select_alert_spec(DisplayStateKind::NoUrl, false, true, false),
            select_alert_spec(DisplayStateKind::Active, false, true, true),
        ];
        for spec_opt in cases {
            let spec = spec_opt.expect("Alert seharusnya tampil untuk gangguan ini");
            let full_text = format!("{} {}", spec.title, spec.summary);
            let lower = full_text.to_lowercase();
            assert!(!lower.contains("webview2"), "Bahasa harus non-teknis: {full_text}");
            assert!(lower.contains("tv"));
            assert!(!lower.contains("server"));
            assert!(!lower.contains("ajax"), "Bahasa harus non-teknis: {full_text}");
            assert!(!lower.contains("http 5"), "Bahasa harus non-teknis: {full_text}");
        }
    }

    #[test]
    fn corner_cycles_and_stays_inside_work_area() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let w = scale_dpi(BASE_CARD_WIDTH, 144);
        let h = scale_dpi(340, 144);
        let margin = scale_dpi(BASE_EDGE_MARGIN, 144);
        let mut c = AlertCorner::TopCenter;
        assert_eq!(compute_corner_pos(work, c, w, h, margin), ((1920-w)/2, margin));
        for _ in 0..5 {
            let (x, y) = compute_corner_pos(work, c, w, h, margin);
            assert!(x >= work.left && x + w <= work.right);
            assert!(y >= work.top && y + h <= work.bottom);
            c = c.next();
        }
        assert_eq!(c, AlertCorner::TopCenter);
    }

    #[test]
    fn dynamic_layout_fits_all_messages_without_settings() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let all_specs = [
            select_alert_spec(DisplayStateKind::WaitingForSecondScreen, false, true, false).unwrap(),
            select_alert_spec(DisplayStateKind::Reconnecting, false, true, false).unwrap(),
            select_alert_spec(DisplayStateKind::WebViewError, false, true, false).unwrap(),
            select_alert_spec(DisplayStateKind::Hidden, false, true, false).unwrap(),
            select_alert_spec(DisplayStateKind::NoUrl, false, true, false).unwrap(),
            select_alert_spec(DisplayStateKind::Active, false, true, true).unwrap(),
        ];

        unsafe {
            let hdc = GetDC(None);
            if !hdc.is_invalid() {
                for dpi in [96, 120, 144, 192] {
                    for spec in &all_specs {
                        let layout = compute_card_layout(hdc, spec, dpi, work);
                        assert_eq!(layout.card_w, scale_dpi(348, dpi));
                        assert!(layout.card_h <= scale_dpi(170, dpi));
                        assert!(layout.title_rc.bottom < layout.summary_rc.top);
                        if spec.primary_action == AlertPrimaryAction::InformOnly {
                            assert_eq!(layout.btn_primary_rc.right, 0);
                            assert!(layout.summary_rc.bottom < layout.card_h);
                        } else {
                            assert!(layout.summary_rc.bottom < layout.btn_primary_rc.top);
                            assert!(layout.btn_primary_rc.bottom < layout.card_h);
                            assert_eq!(layout.btn_primary_rc.right, layout.summary_rc.right);
                        }
                    }
                }
                let _ = ReleaseDC(None, hdc);
            }
        }
    }
}
