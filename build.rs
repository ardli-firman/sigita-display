use std::fs;
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR not set");
    let ico_path = Path::new(&out_dir).join("sigita-display.ico");
    generate_app_ico(&ico_path).expect("failed to generate app icon");

    // Catatan: manifest Windows (asInvoker + PerMonitorV2 + Common-Controls v6 + SegmentHeap)
    // sudah tertanam otomatis oleh gpui (`windows-manifest`), jadi winresource hanya menanam
    // ikon .exe dan metadata versi agar tidak terjadi duplikasi resource MANIFEST (CVT1100).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon(ico_path.to_str().unwrap());
        res.set("ProductName", "Sigita Display");
        res.set("FileDescription", "Sigita Display — Second Screen Antrian Local Network");
        res.set("CompanyName", "Sigita");
        res.set("LegalCopyright", "Copyright (c) 2026 Sigita");
        res.compile().expect("failed to compile Windows resources");
    }
}

/// Generates a clean multi-size ICO (16x16, 32x32, 48x48) with a modern teal/cyan dual-monitor mark.
fn generate_app_ico(path: &Path) -> std::io::Result<()> {
    let sizes: &[u32] = &[16, 32, 48];
    let mut images: Vec<(u32, Vec<u8>)> = Vec::new();

    for &size in sizes {
        let bmp = render_icon_dib(size);
        images.push((size, bmp));
    }

    let mut out = Vec::new();
    // ICONDIR header (6 bytes)
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = ICO
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());

    let mut offset = 6 + (images.len() as u32) * 16;
    for (size, data) in &images {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim); // width
        out.push(dim); // height
        out.push(0); // color count
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bit count
        out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // bytes in res
        out.extend_from_slice(&offset.to_le_bytes()); // image offset
        offset += data.len() as u32;
    }

    for (_, data) in images {
        out.extend_from_slice(&data);
    }

    fs::write(path, out)
}

fn render_icon_dib(size: u32) -> Vec<u8> {
    let mut dib = Vec::new();
    let w = size as i32;
    let h = size as i32;

    // BITMAPINFOHEADER (40 bytes), height is 2*h for XOR + AND mask
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&w.to_le_bytes());
    dib.extend_from_slice(&(h * 2).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes()); // planes
    dib.extend_from_slice(&32u16.to_le_bytes()); // bpp
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&((size * size * 4) as u32).to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());

    // Bottom-up BGRA pixels
    let s = size as f32;
    for y_inv in 0..size {
        let y = (size - 1 - y_inv) as f32 / s;
        for x_i in 0..size {
            let x = x_i as f32 / s;

            // Rounded square dark-teal gradient background
            let pad = 0.06;
            let r = 0.22;
            let dx = (pad + r - x).max(0.0).max(x - (1.0 - pad - r));
            let dy = (pad + r - y).max(0.0).max(y - (1.0 - pad - r));
            let dist = (dx * dx + dy * dy).sqrt();
            let inside_bg = dist <= r;

            let (mut r_c, mut g_c, mut b_c, mut a_c) = if inside_bg {
                // Teal to Deep Blue gradient
                let t = (x * 0.5 + y * 0.5).clamp(0.0, 1.0);
                let rc = (14.0 * (1.0 - t) + 15.0 * t) as u8;
                let gc = (165.0 * (1.0 - t) + 118.0 * t) as u8;
                let bc = (233.0 * (1.0 - t) + 110.0 * t) as u8;
                (rc, gc, bc, 255u8)
            } else {
                (0, 0, 0, 0)
            };

            // Draw a crisp white monitor frame + "2" / display accent bar inside
            let in_screen = x >= 0.20 && x <= 0.80 && y >= 0.22 && y <= 0.64;
            let in_screen_inner = x >= 0.27 && x <= 0.73 && y >= 0.29 && y <= 0.57;
            let in_stand = x >= 0.45 && x <= 0.55 && y > 0.64 && y <= 0.74;
            let in_base = x >= 0.34 && x <= 0.66 && y >= 0.73 && y <= 0.80;
            // Live indicator dot/bar inside screen
            let in_bar1 = x >= 0.32 && x <= 0.68 && y >= 0.35 && y <= 0.42;
            let in_bar2 = x >= 0.32 && x <= 0.56 && y >= 0.46 && y <= 0.52;

            if (in_screen && !in_screen_inner) || in_stand || in_base {
                r_c = 255;
                g_c = 255;
                b_c = 255;
                a_c = 255;
            } else if in_screen_inner {
                r_c = 15;
                g_c = 23;
                b_c = 42;
                a_c = 255;
                if in_bar1 {
                    r_c = 56;
                    g_c = 189;
                    b_c = 248;
                } else if in_bar2 {
                    r_c = 52;
                    g_c = 211;
                    b_c = 153;
                }
            }

            dib.push(b_c);
            dib.push(g_c);
            dib.push(r_c);
            dib.push(a_c);
        }
    }

    // AND mask (1 bit per pixel, rows padded to 4 bytes)
    let row_bytes = ((size + 31) / 32) * 4;
    dib.resize(dib.len() + (row_bytes * size) as usize, 0);
    dib
}
