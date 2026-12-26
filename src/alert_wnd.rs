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
pub const WM_ALERT_OPEN_SETTINGS: u32 = 0x8000 + 37;

/// Batas waktu loading sebelum memunculkan alert "Halaman Antrian Sedang Lambat Dimuat".
pub const SLOW_LOADING_ALERT_SECS: u64 = 5;

const BASE_CARD_WIDTH: i32 = 460;
const BASE_CARD_MIN_HEIGHT: i32 = 260;
const BASE_EDGE_MARGIN: i32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertCorner {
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
            Self::TopRight => Self::BottomRight,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertTone {
    Error,   // Merah: TV lepas / komponen bermasalah / halaman gagal dibuka
    Warning, // Oranye/Kuning: server lambat/terganggu / disembunyikan / belum diatur
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertPrimaryAction {
    RescanScreens,
    ReloadDisplay,
    EnableDisplay,
    OpenSettings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertSpec {
    pub tone: AlertTone,
    pub badge: &'static str,
    pub title: &'static str,
    pub summary: &'static str,
    pub steps: &'static [&'static str],
    pub primary_btn_label: &'static str,
    pub primary_action: AlertPrimaryAction,
}

/// Menentukan apakah Alert Persisten di Layar Utama harus tampil dan isi panduan non-teknisnya.
/// - Mengembalikan `None` saat antrian tampil normal (`Active` tanpa gangguan server), saat
///   `PreviewPrimary` aktif, saat masih dalam jeda startup boot, atau saat loading singkat (< 5 dtk).
pub fn select_alert_spec(
    state: DisplayStateKind,
    preview_on_primary: bool,
    startup_ready: bool,
    connecting_elapsed_secs: Option<u64>,
    server_degraded: bool,
) -> Option<AlertSpec> {
    if preview_on_primary || !startup_ready {
        return None;
    }

    match state {
        DisplayStateKind::Active => {
            if server_degraded {
                Some(AlertSpec {
                    tone: AlertTone::Warning,
                    badge: "GANGGUAN SERVER",
                    title: "Koneksi ke Server Antrian Terganggu",
                    summary: "Tampilan terakhir masih muncul di TV, namun nomor antrian mungkin belum terbarui.",
                    steps: &[
                        "1. Pastikan kabel jaringan (LAN) atau Wi-Fi komputer tetap terhubung.",
                        "2. Tunggu sebentar — sistem sedang mengecek ulang secara otomatis.",
                        "3. Jika nomor antrian lama tidak berubah, klik 'Muat Ulang' di bawah.",
                        "4. Laporkan ke tim IT bila pesan ini tidak hilang (server sedang sibuk).",
                    ],
                    primary_btn_label: "Muat Ulang",
                    primary_action: AlertPrimaryAction::ReloadDisplay,
                })
            } else {
                None
            }
        }
        DisplayStateKind::PreviewPrimary => None,
        DisplayStateKind::WaitingForSecondScreen => Some(AlertSpec {
            tone: AlertTone::Error,
            badge: "LAYAR TV MATI / LEPAS",
            title: "Layar TV Antrian Tidak Terhubung",
            summary: "Tampilan antrian sedang tidak muncul di TV ruang tunggu.",
            steps: &[
                "1. Pastikan TV atau monitor ruang tunggu sudah menyala.",
                "2. Periksa kabel layar di komputer dan TV tidak kendor atau terlepas.",
                "3. Tekan tombol Windows + P di keyboard, lalu pilih 'Extend' (Perluas).",
                "4. Klik 'Cek Layar' di bawah, atau hubungi tim IT jika masih belum tampil.",
            ],
            primary_btn_label: "Cek Layar",
            primary_action: AlertPrimaryAction::RescanScreens,
        }),
        DisplayStateKind::Reconnecting => Some(AlertSpec {
            tone: AlertTone::Error,
            badge: "GANGGUAN KONEKSI",
            title: "Layar Antrian Belum Bisa Dibuka",
            summary: "Komputer belum bisa terhubung ke server antrian. Sedang mencoba ulang otomatis.",
            steps: &[
                "1. Pastikan kabel jaringan (LAN) atau Wi-Fi komputer terpasang dengan baik.",
                "2. Pastikan komputer server / jaringan kantor sudah menyala.",
                "3. Tunggu beberapa saat — layar otomatis tampil saat jaringan normal lagi.",
                "4. Klik 'Coba Lagi' di bawah atau hubungi tim IT jika berlangsung lama.",
            ],
            primary_btn_label: "Coba Lagi",
            primary_action: AlertPrimaryAction::ReloadDisplay,
        }),
        DisplayStateKind::Connecting => {
            if connecting_elapsed_secs.unwrap_or(0) >= SLOW_LOADING_ALERT_SECS {
                Some(AlertSpec {
                    tone: AlertTone::Warning,
                    badge: "MEMUAT LAMBAT",
                    title: "Halaman Antrian Sedang Lambat Dimuat",
                    summary: "Server antrian butuh waktu lebih lama dari biasanya untuk merespons.",
                    steps: &[
                        "1. Tunggu beberapa saat sampai halaman selesai dimuat.",
                        "2. Pastikan jaringan kantor tidak sedang terputus.",
                        "3. Jika terlalu lama tidak muncul, klik 'Muat Ulang' di bawah.",
                        "4. Hubungi tim IT apabila server antrian terasa sangat lambat.",
                    ],
                    primary_btn_label: "Muat Ulang",
                    primary_action: AlertPrimaryAction::ReloadDisplay,
                })
            } else {
                None
            }
        }
        DisplayStateKind::Hidden => Some(AlertSpec {
            tone: AlertTone::Warning,
            badge: "LAYAR DIMATIKAN",
            title: "Layar Antrian Sedang Disembunyikan",
            summary: "Tampilan antrian di TV ruang tunggu sedang dalam keadaan mati.",
            steps: &[
                "1. Klik 'Tampilkan Lagi' di bawah agar antrian muncul kembali di TV.",
                "2. Jika posisi layar tadi salah, klik 'Pengaturan' untuk memilih TV yang benar.",
                "3. Pesan ini otomatis hilang setelah antrian tampil kembali di TV.",
            ],
            primary_btn_label: "Tampilkan Lagi",
            primary_action: AlertPrimaryAction::EnableDisplay,
        }),
        DisplayStateKind::NoUrl => Some(AlertSpec {
            tone: AlertTone::Warning,
            badge: "BELUM DIATUR",
            title: "Alamat Antrian Belum Diisi",
            summary: "Tampilan antrian belum bisa muncul karena alamat halaman belum diatur.",
            steps: &[
                "1. Klik tombol 'Buka Pengaturan' di bawah.",
                "2. Masukkan alamat halaman antrian kantor pada kolom yang tersedia.",
                "3. Klik 'Simpan & Terapkan' agar antrian langsung muncul di TV.",
            ],
            primary_btn_label: "Buka Pengaturan",
            primary_action: AlertPrimaryAction::OpenSettings,
        }),
        DisplayStateKind::WebViewError => Some(AlertSpec {
            tone: AlertTone::Error,
            badge: "PERLU PERBAIKAN",
            title: "Aplikasi Penampil Antrian Bermasalah",
            summary: "Tampilan antrian tidak bisa dibuka di komputer ini.",
            steps: &[
                "1. Klik tombol 'Coba Lagi' di bawah untuk memuat ulang tampilan.",
                "2. Pastikan koneksi layar dan komputer tidak sedang bermasalah.",
                "3. Jika masih gagal, hubungi tim IT untuk pemeriksaan komputer.",
            ],
            primary_btn_label: "Coba Lagi",
            primary_action: AlertPrimaryAction::ReloadDisplay,
        }),
    }
}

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
    rc_btn_settings: RECT,
}

#[derive(Clone, Copy)]
struct CardLayout {
    dpi: i32,
    card_w: i32,
    card_h: i32,
    strip_rc: RECT,
    badge_rc: RECT,
    btn_corner_rc: RECT,
    title_rc: RECT,
    summary_rc: RECT,
    box_rc: RECT,
    box_hdr_rc: RECT,
    steps_rc: RECT,
    btn_primary_rc: RECT,
    btn_settings_rc: Option<RECT>,
    note_rc: RECT,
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
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return mi.rcWork;
        }
    }
    RECT {
        left: 0,
        top: 0,
        right: 1280,
        bottom: 720,
    }
}

fn compute_corner_pos(work: RECT, corner: AlertCorner, w: i32, h: i32, margin: i32) -> (i32, i32) {
    let x = match corner {
        AlertCorner::BottomRight | AlertCorner::TopRight => {
            (work.right - w - margin).max(work.left + margin)
        }
        AlertCorner::BottomLeft | AlertCorner::TopLeft => work.left + margin,
    };
    let y = match corner {
        AlertCorner::BottomRight | AlertCorner::BottomLeft => {
            (work.bottom - h - margin).max(work.top + margin)
        }
        AlertCorner::TopLeft | AlertCorner::TopRight => work.top + margin,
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

/// Menghitung layout lengkap (DPI-aware + tinggi dinamis via `DT_CALCRECT`) agar seluruh 4 langkah
/// troubleshooting selalu terbaca utuh tanpa pernah terpotong pada 100%–200% DPI.
unsafe fn compute_card_layout(hdc: HDC, spec: &AlertSpec, dpi: i32, work: RECT) -> CardLayout {
    let s = |px: i32| scale_dpi(px, dpi);
    let margin = s(BASE_EDGE_MARGIN);
    let avail_w = (work.right - work.left - 2 * margin).max(s(320));
    let card_w = s(BASE_CARD_WIDTH).min(avail_w);
    let pad = s(14);
    let box_pad = s(10);

    let face_w = to_wide_null("Segoe UI");
    let f_title = make_scaled_font(&face_w, 16, dpi, FW_BOLD.0 as i32);
    let f_body = make_scaled_font(&face_w, 13, dpi, FW_NORMAL.0 as i32);

    let inner_w = (card_w - 2 * pad).max(s(220));
    let steps_w = (inner_w - 2 * box_pad).max(s(200));

    let title_h = measure_wrapped_height(hdc, f_title, spec.title, inner_w).max(s(22));
    let summary_h = measure_wrapped_height(hdc, f_body, spec.summary, inner_w).max(s(18));
    let steps_joined = spec.steps.join("\r\n");
    let steps_h = measure_wrapped_height(hdc, f_body, &steps_joined, steps_w).max(s(54));

    let _ = DeleteObject(f_title.into());
    let _ = DeleteObject(f_body.into());

    let strip_rc = RECT {
        left: 2,
        top: 2,
        right: card_w - 2,
        bottom: s(7).max(5),
    };
    let badge_rc = RECT {
        left: pad,
        top: s(14),
        right: pad + s(176),
        bottom: s(36),
    };
    let btn_corner_rc = RECT {
        left: card_w - pad - s(102),
        top: s(13),
        right: card_w - pad,
        bottom: s(37),
    };

    let title_top = s(43);
    let title_rc = RECT {
        left: pad,
        top: title_top,
        right: card_w - pad,
        bottom: title_top + title_h,
    };

    let summary_top = title_rc.bottom + s(4);
    let summary_rc = RECT {
        left: pad,
        top: summary_top,
        right: card_w - pad,
        bottom: summary_top + summary_h,
    };

    let box_top = summary_rc.bottom + s(10);
    let box_hdr_rc = RECT {
        left: pad + box_pad,
        top: box_top + s(8),
        right: card_w - pad - box_pad,
        bottom: box_top + s(26),
    };
    let steps_top = box_hdr_rc.bottom + s(4);
    let steps_rc = RECT {
        left: pad + box_pad,
        top: steps_top,
        right: card_w - pad - box_pad,
        bottom: steps_top + steps_h + s(2),
    };
    let box_rc = RECT {
        left: pad,
        top: box_top,
        right: card_w - pad,
        bottom: steps_rc.bottom + s(10),
    };

    let btn_top = box_rc.bottom + s(12);
    let btn_bottom = btn_top + s(32);
    let btn_primary_rc = RECT {
        left: pad,
        top: btn_top,
        right: pad + s(156),
        bottom: btn_bottom,
    };

    // Hindari tombol ganda ("Buka Pengaturan" + "Pengaturan") pada kondisi NoUrl
    let (btn_settings_rc, note_left) = if spec.primary_action == AlertPrimaryAction::OpenSettings {
        (None, btn_primary_rc.right + s(12))
    } else {
        let rc_set = RECT {
            left: btn_primary_rc.right + s(10),
            top: btn_top,
            right: btn_primary_rc.right + s(122),
            bottom: btn_bottom,
        };
        (Some(rc_set), rc_set.right + s(8))
    };

    let note_rc = RECT {
        left: note_left,
        top: btn_top + s(2),
        right: card_w - pad,
        bottom: btn_bottom,
    };

    let max_h = (work.bottom - work.top - 2 * margin).max(s(BASE_CARD_MIN_HEIGHT));
    let card_h = (btn_bottom + s(14)).min(max_h);

    CardLayout {
        dpi,
        card_w,
        card_h,
        strip_rc,
        badge_rc,
        btn_corner_rc,
        title_rc,
        summary_rc,
        box_rc,
        box_hdr_rc,
        steps_rc,
        btn_primary_rc,
        btn_settings_rc,
        note_rc,
    }
}

fn measure_card_dimensions(spec: &AlertSpec, work: RECT) -> (i32, i32, i32) {
    let dpi = current_system_dpi();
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
            AlertCorner::BottomRight,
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
                corner: AlertCorner::BottomRight,
                custom_pos: None,
                dpi,
                card_w: init_w,
                card_h: init_h,
                dragging: false,
                drag_offset_x: 0,
                drag_offset_y: 0,
                rc_btn_corner: RECT::default(),
                rc_btn_primary: RECT::default(),
                rc_btn_settings: RECT::default(),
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

        let work = primary_work_area();
        let (dpi, card_w, card_h) = measure_card_dimensions(&new_spec, work);

        let size_changed = unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut AlertWindowData;
            if !ptr.is_null() {
                let d = &mut *ptr;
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
        let work = primary_work_area();
        let (x, y, w, h) = unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut AlertWindowData;
            if !ptr.is_null() {
                let d = &mut *ptr;
                // Jangan mengganggu atau memindahkan kartu saat user sedang drag!
                if d.dragging && !show_now {
                    return;
                }
                if let Some(ref spec) = d.spec {
                    let (dpi, cw, ch) = measure_card_dimensions(spec, work);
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
                    AlertCorner::BottomRight,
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
                            AlertPrimaryAction::OpenSettings => 4usize,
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
                if pt_in_rect(&d.rc_btn_settings, x, y) {
                    let _ = PostMessageW(
                        Some(d.host_hwnd),
                        WM_ALERT_OPEN_SETTINGS,
                        WPARAM(0),
                        LPARAM(0),
                    );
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

unsafe fn paint_alert_card(hdc: HDC, rc: RECT, spec: &AlertSpec, d: &mut AlertWindowData) {
    let work = primary_work_area();
    let layout = compute_card_layout(hdc, spec, d.dpi, work);

    // Palet kontras tinggi (BGR format untuk Win32 COLORREF: 0x00BBGGRR)
    let (accent_col, badge_bg_col, badge_fg_col, primary_btn_bg) = match spec.tone {
        AlertTone::Error => (
            COLORREF(0x0044_44EF), // #EF4444 red
            COLORREF(0x001B_1B7F), // deep red pill
            COLORREF(0x00CA_CAFE), // soft red text
            COLORREF(0x0026_26DC), // red action btn
        ),
        AlertTone::Warning => (
            COLORREF(0x000B_9EF5), // #F59E0B amber
            COLORREF(0x0003_2A5C), // deep amber pill
            COLORREF(0x0024_BFFB), // warm amber text
            COLORREF(0x0006_77D9), // amber action btn
        ),
    };

    // Background slate gelap (#0F172A -> BGR 0x002A170F) + border tegas
    let bg_brush = CreateSolidBrush(COLORREF(0x002A_170F));
    FillRect(hdc, &rc, bg_brush);
    let _ = DeleteObject(bg_brush.into());

    let border_w = scale_dpi(2, layout.dpi).max(2);
    let corner_r = scale_dpi(10, layout.dpi);
    let border_pen = CreatePen(PS_SOLID, border_w, accent_col);
    let inner_brush = CreateSolidBrush(COLORREF(0x002A_170F));
    let old_pen = SelectObject(hdc, border_pen.into());
    let old_brush = SelectObject(hdc, inner_brush.into());
    let _ = RoundRect(
        hdc,
        rc.left + 1,
        rc.top + 1,
        rc.right - 1,
        rc.bottom - 1,
        corner_r,
        corner_r,
    );
    SelectObject(hdc, old_pen);
    SelectObject(hdc, old_brush);
    let _ = DeleteObject(border_pen.into());
    let _ = DeleteObject(inner_brush.into());

    // Strip aksen atas
    let strip_brush = CreateSolidBrush(accent_col);
    FillRect(hdc, &layout.strip_rc, strip_brush);
    let _ = DeleteObject(strip_brush.into());

    SetBkMode(hdc, TRANSPARENT);
    let font_face = to_wide_null("Segoe UI");
    let f_badge = make_scaled_font(&font_face, 11, layout.dpi, FW_BOLD.0 as i32);
    let f_title = make_scaled_font(&font_face, 16, layout.dpi, FW_BOLD.0 as i32);
    let f_body = make_scaled_font(&font_face, 13, layout.dpi, FW_NORMAL.0 as i32);
    let f_btn = make_scaled_font(&font_face, 12, layout.dpi, FW_SEMIBOLD.0 as i32);

    // Pill badge status kiri atas
    let b_brush = CreateSolidBrush(badge_bg_col);
    let b_pen = CreatePen(PS_SOLID, 1, accent_col);
    let op = SelectObject(hdc, b_pen.into());
    let ob = SelectObject(hdc, b_brush.into());
    let _ = RoundRect(
        hdc,
        layout.badge_rc.left,
        layout.badge_rc.top,
        layout.badge_rc.right,
        layout.badge_rc.bottom,
        corner_r,
        corner_r,
    );
    SelectObject(hdc, op);
    SelectObject(hdc, ob);
    let _ = DeleteObject(b_brush.into());
    let _ = DeleteObject(b_pen.into());

    let old_f = SelectObject(hdc, f_badge.into());
    SetTextColor(hdc, badge_fg_col);
    let mut badge_txt_rc = layout.badge_rc;
    draw_text_w(
        hdc,
        spec.badge,
        &mut badge_txt_rc,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );

    // Tombol "Pindah Pojok" kanan atas (pengganti close — agar tidak menghalangi tombol aplikasi petugas)
    d.rc_btn_corner = layout.btn_corner_rc;
    draw_rounded_button(
        hdc,
        d.rc_btn_corner,
        COLORREF(0x003B_291E),
        COLORREF(0x0069_5547),
        COLORREF(0x00F0_E8E2),
        f_btn,
        "Pindah Pojok",
        scale_dpi(8, layout.dpi),
    );

    // Judul utama
    SelectObject(hdc, f_title.into());
    SetTextColor(hdc, COLORREF(0x00FC_FAF8));
    let mut title_rc = layout.title_rc;
    draw_text_w(hdc, spec.title, &mut title_rc, DT_LEFT | DT_WORDBREAK);

    // Ringkasan singkat
    SelectObject(hdc, f_body.into());
    SetTextColor(hdc, COLORREF(0x00E1_D5CB));
    let mut sum_rc = layout.summary_rc;
    draw_text_w(hdc, spec.summary, &mut sum_rc, DT_LEFT | DT_WORDBREAK);

    // Kotak langkah perbaikan (Cara Mengatasi)
    let box_brush = CreateSolidBrush(COLORREF(0x001D_110A));
    let box_pen = CreatePen(PS_SOLID, 1, COLORREF(0x0055_4133));
    let op2 = SelectObject(hdc, box_pen.into());
    let ob2 = SelectObject(hdc, box_brush.into());
    let box_r = scale_dpi(8, layout.dpi);
    let _ = RoundRect(
        hdc,
        layout.box_rc.left,
        layout.box_rc.top,
        layout.box_rc.right,
        layout.box_rc.bottom,
        box_r,
        box_r,
    );
    SelectObject(hdc, op2);
    SelectObject(hdc, ob2);
    let _ = DeleteObject(box_brush.into());
    let _ = DeleteObject(box_pen.into());

    SelectObject(hdc, f_badge.into());
    SetTextColor(hdc, COLORREF(0x00F8_BD38));
    let mut hdr_rc = layout.box_hdr_rc;
    draw_text_w(hdc, "Cara Mengatasi:", &mut hdr_rc, DT_LEFT | DT_SINGLELINE);

    SelectObject(hdc, f_body.into());
    SetTextColor(hdc, COLORREF(0x00F0_E8E2));
    let steps_joined = spec.steps.join("\r\n");
    let mut steps_rc = layout.steps_rc;
    draw_text_w(hdc, &steps_joined, &mut steps_rc, DT_LEFT | DT_WORDBREAK);

    // Baris tombol aksi bawah
    d.rc_btn_primary = layout.btn_primary_rc;
    draw_rounded_button(
        hdc,
        d.rc_btn_primary,
        primary_btn_bg,
        accent_col,
        COLORREF(0x00FF_FFFF),
        f_btn,
        spec.primary_btn_label,
        box_r,
    );

    if let Some(rc_set) = layout.btn_settings_rc {
        d.rc_btn_settings = rc_set;
        draw_rounded_button(
            hdc,
            d.rc_btn_settings,
            COLORREF(0x003B_291E),
            COLORREF(0x0069_5547),
            COLORREF(0x00FC_FAF8),
            f_btn,
            "Pengaturan",
            box_r,
        );
    } else {
        d.rc_btn_settings = RECT::default();
    }

    // Catatan kecil kanan bawah: hilang otomatis saat normal
    SelectObject(hdc, f_badge.into());
    SetTextColor(hdc, COLORREF(0x00B8_A394));
    let mut note_rc = layout.note_rc;
    draw_text_w(
        hdc,
        "Hilang otomatis\r\nsaat TV normal",
        &mut note_rc,
        DT_CENTER | DT_WORDBREAK,
    );

    SelectObject(hdc, old_f);
    let _ = DeleteObject(f_badge.into());
    let _ = DeleteObject(f_title.into());
    let _ = DeleteObject(f_body.into());
    let _ = DeleteObject(f_btn.into());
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
    fn alert_hides_when_active_healthy_or_during_startup_or_short_loading() {
        assert!(select_alert_spec(DisplayStateKind::Active, false, true, None, false).is_none());
        assert!(select_alert_spec(DisplayStateKind::WaitingForSecondScreen, true, true, None, false).is_none());
        assert!(select_alert_spec(DisplayStateKind::Connecting, false, false, Some(20), false).is_none());
        assert!(select_alert_spec(DisplayStateKind::Connecting, false, true, Some(4), false).is_none());
    }

    #[test]
    fn alert_shows_for_all_disruptions_and_server_degraded_without_technical_jargon() {
        let cases = [
            select_alert_spec(DisplayStateKind::WaitingForSecondScreen, false, true, None, false),
            select_alert_spec(DisplayStateKind::Reconnecting, false, true, None, false),
            select_alert_spec(DisplayStateKind::WebViewError, false, true, None, false),
            select_alert_spec(DisplayStateKind::Hidden, false, true, None, false),
            select_alert_spec(DisplayStateKind::NoUrl, false, true, None, false),
            select_alert_spec(DisplayStateKind::Connecting, false, true, Some(5), false),
            select_alert_spec(DisplayStateKind::Active, false, true, None, true),
        ];
        for spec_opt in cases {
            let spec = spec_opt.expect("Alert seharusnya tampil untuk gangguan ini");
            let full_text = format!("{} {} {}", spec.title, spec.summary, spec.steps.join(" "));
            let lower = full_text.to_lowercase();
            assert!(!lower.contains("webview2"), "Bahasa harus non-teknis: {full_text}");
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
        let mut c = AlertCorner::BottomRight;
        for _ in 0..4 {
            let (x, y) = compute_corner_pos(work, c, w, h, margin);
            assert!(x >= work.left && x + w <= work.right);
            assert!(y >= work.top && y + h <= work.bottom);
            c = c.next();
        }
        assert_eq!(c, AlertCorner::BottomRight);
    }

    #[test]
    fn dynamic_layout_fits_all_steps_without_clipping_and_hides_duplicate_settings_btn_on_no_url() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let all_specs = [
            select_alert_spec(DisplayStateKind::WaitingForSecondScreen, false, true, None, false).unwrap(),
            select_alert_spec(DisplayStateKind::Reconnecting, false, true, None, false).unwrap(),
            select_alert_spec(DisplayStateKind::WebViewError, false, true, None, false).unwrap(),
            select_alert_spec(DisplayStateKind::Hidden, false, true, None, false).unwrap(),
            select_alert_spec(DisplayStateKind::NoUrl, false, true, None, false).unwrap(),
            select_alert_spec(DisplayStateKind::Connecting, false, true, Some(5), false).unwrap(),
            select_alert_spec(DisplayStateKind::Active, false, true, None, true).unwrap(),
        ];

        unsafe {
            let hdc = GetDC(None);
            if !hdc.is_invalid() {
                for dpi in [96, 120, 144] {
                    for spec in &all_specs {
                        let layout = compute_card_layout(hdc, spec, dpi, work);
                        assert!(layout.card_w >= scale_dpi(320, dpi));
                        assert!(layout.title_rc.bottom < layout.summary_rc.top);
                        assert!(layout.summary_rc.bottom < layout.box_rc.top);
                        assert!(layout.steps_rc.bottom < layout.box_rc.bottom);
                        assert!(layout.box_rc.bottom < layout.btn_primary_rc.top);
                        assert!(layout.btn_primary_rc.bottom < layout.card_h);
                        if spec.primary_action == AlertPrimaryAction::OpenSettings {
                            assert!(
                                layout.btn_settings_rc.is_none(),
                                "NoUrl tidak boleh menampilkan tombol Pengaturan ganda"
                            );
                        } else {
                            assert!(layout.btn_settings_rc.is_some());
                        }
                    }
                }
                let _ = ReleaseDC(None, hdc);
            }
        }
    }
}
