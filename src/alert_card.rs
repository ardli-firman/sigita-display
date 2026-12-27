// Shared by Modern and Legacy. Win32 binding differences stay in alert_wnd.rs.
const BASE_CARD_WIDTH: i32 = 348;
const BASE_CARD_MIN_HEIGHT: i32 = 102;
const BASE_EDGE_MARGIN: i32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertTone {
    Error,
    Warning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertPrimaryAction {
    RescanScreens,
    ReloadDisplay,
    EnableDisplay,
    InformOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertSpec {
    pub tone: AlertTone,
    pub title: &'static str,
    pub summary: &'static str,
    pub primary_btn_label: &'static str,
    pub primary_action: AlertPrimaryAction,
}

pub fn select_alert_spec(
    state: DisplayStateKind,
    preview_on_primary: bool,
    startup_ready: bool,
    server_degraded: bool,
) -> Option<AlertSpec> {
    use AlertPrimaryAction::*;
    use DisplayStateKind::*;
    if preview_on_primary || !startup_ready {
        return None;
    }
    let (tone, title, summary, primary_btn_label, primary_action) = match state {
        Active if server_degraded => (
            AlertTone::Warning,
            "Nomor di TV mungkin tertinggal",
            "Cocokkan nomor di TV dengan panggilan terakhir. Jika berbeda, klik Coba lagi.",
            "Coba lagi",
            ReloadDisplay,
        ),
        Active | PreviewPrimary | Connecting => return None,
        WaitingForSecondScreen => (
            AlertTone::Error,
            "TV antrean tidak terhubung",
            "Pastikan TV menyala dan kabel terpasang di TV dan komputer.",
            "Cek TV",
            RescanScreens,
        ),
        Reconnecting => (
            AlertTone::Error,
            "Antrean belum tampil di TV",
            "Periksa koneksi jaringan komputer. Aplikasi akan mencoba lagi secara otomatis.",
            "Coba lagi",
            ReloadDisplay,
        ),
        Hidden => (
            AlertTone::Warning,
            "Antrean disembunyikan dari TV",
            "Klik Tampilkan lagi agar pengunjung bisa melihat nomor antrean di TV.",
            "Tampilkan lagi",
            EnableDisplay,
        ),
        NoUrl => (
            AlertTone::Warning,
            "TV antrean belum diatur",
            "Hubungi petugas IT untuk mengatur tampilan antrean di TV.",
            "",
            InformOnly,
        ),
        DisplayUnavailable => (
            AlertTone::Error,
            "Antrean gagal tampil di TV",
            "Klik Coba lagi. Jika antrean tetap tidak muncul di TV, hubungi petugas IT.",
            "Coba lagi",
            ReloadDisplay,
        ),
    };
    Some(AlertSpec {
        tone,
        title,
        summary,
        primary_btn_label,
        primary_action,
    })
}

#[derive(Clone, Copy)]
struct CardLayout {
    dpi: i32,
    card_w: i32,
    card_h: i32,
    title_rc: RECT,
    summary_rc: RECT,
    btn_corner_rc: RECT,
    btn_primary_rc: RECT,
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

const TITLE_SIZE: i32 = 17;
const BODY_SIZE: i32 = 14;

// Blend Windows scaling with resolution relative to Full HD. Use the full
// primary monitor, so moving the taskbar changes placement but not text size.
// Apply this once at measurement; painting reuses the resulting layout DPI.
fn alert_layout_dpi(system_dpi: i32, monitor: RECT) -> i32 {
    let width = (monitor.right - monitor.left).max(1) as f64;
    let height = (monitor.bottom - monitor.top).max(1) as f64;
    let resolution_dpi = 96.0 * (width * height / (1920.0 * 1080.0)).sqrt();
    let system = system_dpi.max(96) as f64;
    // Keep body text at least 12 px at 100% and avoid oversized cards on 4K.
    (0.6 * system + 0.4 * resolution_dpi)
        .clamp(system * 0.85, system * 1.4)
        .round() as i32
}

unsafe fn compute_card_layout(hdc: HDC, spec: &AlertSpec, dpi: i32, work: RECT) -> CardLayout {
    // Keep every control reachable on a small work area at high scaling.
    let dpi = dpi
        .min((work.right - work.left) * 96 / 360)
        .min((work.bottom - work.top) * 96 / 360)
        .max(72);
    let s = |n| scale_dpi(n, dpi);
    let w = s(BASE_CARD_WIDTH)
        .min((work.right - work.left - 2 * s(BASE_EDGE_MARGIN)).max(s(220)));
    let pad = s(12);
    let face = to_wide_null("Segoe UI");
    let measure = |text, size, weight| {
        let font = make_scaled_font(&face, size, dpi, weight);
        let height = measure_wrapped_height(hdc, font, text, w - 2 * pad);
        dispose_font(font);
        height
    };
    let title_rc = rect(
        pad,
        s(44),
        w - pad,
        s(44) + measure(spec.title, TITLE_SIZE, BOLD_WEIGHT),
    );
    let y = title_rc.bottom + s(3);
    let summary_rc = rect(
        pad,
        y,
        w - pad,
        y + measure(spec.summary, BODY_SIZE, NORMAL_WEIGHT),
    );
    let y = summary_rc.bottom + s(9);
    let has_action = spec.primary_action != AlertPrimaryAction::InformOnly;
    let bottom = if has_action {
        y + s(31)
    } else {
        summary_rc.bottom
    };
    CardLayout {
        dpi,
        card_w: w,
        card_h: bottom + pad,
        title_rc,
        summary_rc,
        btn_corner_rc: rect(w - s(36), s(4), w - s(8), s(32)),
        btn_primary_rc: if has_action {
            rect(pad, y, w - pad, bottom)
        } else {
            rect(0, 0, 0, 0)
        },
    }
}

unsafe fn paint_alert_card(hdc: HDC, rc: RECT, spec: &AlertSpec, d: &mut AlertWindowData) {
    let l = compute_card_layout(hdc, spec, d.dpi, primary_work_area());
    let s = |n| scale_dpi(n, l.dpi);
    let white = color(0xffffff);
    let ink = color(0x10243d);
    let blue = color(0x124fb1);
    let accent = color(match spec.tone {
        AlertTone::Error => 0xb71d36,
        AlertTone::Warning => 0xa44505,
    });
    let face = to_wide_null("Segoe UI");
    let label = make_scaled_font(&face, 14, l.dpi, BOLD_WEIGHT);
    let cross = make_scaled_font(&face, 21, l.dpi, SEMIBOLD_WEIGHT);
    let title = make_scaled_font(&face, TITLE_SIZE, l.dpi, BOLD_WEIGHT);
    let body = make_scaled_font(&face, BODY_SIZE, l.dpi, NORMAL_WEIGHT);
    let button = make_scaled_font(&face, 14, l.dpi, SEMIBOLD_WEIGHT);
    let border = s(2);
    fill(hdc, rc, accent);
    fill(
        hdc,
        rect(border, s(36), rc.right - border, rc.bottom - border),
        white,
    );
    // Draw the TV and warning mark in GDI, including on Windows 7 without icon fonts.
    fill(hdc, rect(s(12), s(8), s(36), s(25)), white);
    fill(hdc, rect(s(14), s(10), s(34), s(23)), accent);
    fill(hdc, rect(s(23), s(25), s(25), s(27)), white);
    fill(hdc, rect(s(17), s(27), s(31), s(29)), white);
    fill(hdc, rect(s(23), s(12), s(25), s(18)), white);
    fill(hdc, rect(s(23), s(19), s(25), s(21)), white);
    text_block(
        hdc,
        rect(s(44), s(8), l.btn_corner_rc.left, s(34)),
        label,
        white,
        "TV ANTREAN",
    );
    text_block(hdc, l.title_rc, title, ink, spec.title);
    text_block(hdc, l.summary_rc, body, color(0x33465d), spec.summary);
    draw_rounded_button(
        hdc,
        l.btn_corner_rc,
        accent,
        white,
        white,
        cross,
        "×",
        s(12),
    );
    if spec.primary_action != AlertPrimaryAction::InformOnly {
        draw_rounded_button(
            hdc,
            l.btn_primary_rc,
            blue,
            blue,
            white,
            button,
            spec.primary_btn_label,
            s(14),
        );
    }
    d.rc_btn_primary = l.btn_primary_rc;
    d.rc_btn_corner = l.btn_corner_rc;
    for f in [label, cross, title, body, button] {
        dispose_font(f);
    }
}

#[cfg(test)]
#[test]
fn normal_tv_clears_alert_after_disconnection_or_data_recovery() {
    use DisplayStateKind::*;
    for (state, degraded) in [
        (WaitingForSecondScreen, false),
        (Reconnecting, false),
        (Active, true),
    ] {
        assert!(select_alert_spec(state, false, true, degraded).is_some());
        assert!(select_alert_spec(Active, false, true, false).is_none());
    }
    assert!(select_alert_spec(Connecting, false, true, true).is_none());
    assert!(select_alert_spec(PreviewPrimary, true, true, true).is_none());
}

#[cfg(test)]
#[test]
fn alert_scales_with_primary_resolution_and_windows_dpi() {
    let scaled = |w, h, dpi| alert_layout_dpi(dpi, rect(0, 0, w, h));
    let mut last = 0;
    for (w, h) in [(1024, 768), (1366, 768), (1600, 900), (1920, 1080), (2560, 1440), (3840, 2160)] {
        let dpi = scaled(w, h, 96);
        assert!(dpi > last);
        assert!(scale_dpi(BODY_SIZE, dpi) >= 12);
        assert!(scaled(w, h, 120) > dpi);
        last = dpi;
    }
    assert_eq!(scaled(1920, 1080, 96), 96);
    assert_eq!(scaled(3840, 2160, 192), 192);
}

#[cfg(test)]
#[test]
fn measured_alert_fits_small_and_large_desktops() {
    let spec = select_alert_spec(DisplayStateKind::WaitingForSecondScreen, false, true, false).unwrap();
    for (w, h) in [(1024, 768), (1366, 768), (1600, 900), (1920, 1080), (2560, 1440), (3840, 2160)] {
        let monitor = rect(0, 0, w, h);
        let work = rect(0, 0, w, h - 48);
        for system in [96, 120, 144, 192] {
            let dpi = alert_layout_dpi(system, monitor);
            let (_, cw, ch) = measure_card_at_dpi(&spec, work, dpi);
            let margin = scale_dpi(BASE_EDGE_MARGIN, dpi);
            assert!(cw + 2 * margin <= w && ch + 2 * margin <= work.bottom);
            if system == 96 {
                println!("{w}x{h} -> {cw}x{ch}");
            }
        }
    }
}
