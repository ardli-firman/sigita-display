use std::fs;
use std::path::Path;

fn fnv1a_64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn main() {
    let modern_src = Path::new("../target/release/sigita-display.exe");
    let legacy_src = Path::new("../legacy/target/release/sigita-display-legacy.exe");

    println!("cargo:rerun-if-changed=assets/app.manifest");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", modern_src.display());
    println!("cargo:rerun-if-changed={}", legacy_src.display());

    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR not set");
    let out_path = Path::new(&out_dir);

    let modern_raw = fs::read(modern_src)
        .expect("Modern engine belum di-build! Jalankan `cargo build --release` di root dulu.");
    let legacy_raw = fs::read(legacy_src)
        .expect("Legacy engine belum di-build! Jalankan `cargo +1.77.2 build --release` di legacy/ dulu.");

    let modern_hash = fnv1a_64(&modern_raw);
    let legacy_hash = fnv1a_64(&legacy_raw);

    let modern_compressed = miniz_oxide::deflate::compress_to_vec(&modern_raw, 6);
    let legacy_compressed = miniz_oxide::deflate::compress_to_vec(&legacy_raw, 6);

    fs::write(out_path.join("modern.deflate"), &modern_compressed)
        .expect("failed to write modern.deflate");
    fs::write(out_path.join("legacy.deflate"), &legacy_compressed)
        .expect("failed to write legacy.deflate");

    let meta_rs = format!(
        "pub const MODERN_UNCOMPRESSED_LEN: usize = {};\n\
         pub const MODERN_HASH: u64 = 0x{:016x};\n\
         pub const LEGACY_UNCOMPRESSED_LEN: usize = {};\n\
         pub const LEGACY_HASH: u64 = 0x{:016x};\n",
        modern_raw.len(),
        modern_hash,
        legacy_raw.len(),
        legacy_hash,
    );
    fs::write(out_path.join("payload_meta.rs"), meta_rs).expect("failed to write payload_meta.rs");

    // Generate ICO + compile Windows resource (manifest asInvoker + Win7/10/11 GUID + icon)
    let ico_path = out_path.join("sigita-universal.ico");
    generate_app_ico(&ico_path).expect("failed to generate ico");

    let manifest_abs = Path::new("assets/app.manifest")
        .canonicalize()
        .expect("assets/app.manifest missing");
    let manifest_str = manifest_abs
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "/");
    let ico_str = ico_path.to_string_lossy().replace('\\', "/");

    let pkg_ver = env!("CARGO_PKG_VERSION");
    let ver_comma = pkg_ver.replace('.', ",") + ",0";

    let rc_content = format!(
        r#"1 ICON "{ico_str}"
1 24 "{manifest_str}"

1 VERSIONINFO
FILEVERSION {ver_comma}
PRODUCTVERSION {ver_comma}
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName", "Sigita\0"
            VALUE "FileDescription", "Sigita Display - Universal Second Screen Antrian (Win 7 / 10 / 11)\0"
            VALUE "FileVersion", "{pkg_ver}.0\0"
            VALUE "ProductName", "Sigita Display\0"
            VALUE "ProductVersion", "{pkg_ver}.0\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );

    let rc_path = out_path.join("sigita-universal.rc");
    fs::write(&rc_path, rc_content).expect("failed to write rc file");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let res_path = out_path.join("sigita-universal.res");
        let rc_exe = find_rc_exe().expect("Windows SDK rc.exe not found");
        let status = std::process::Command::new(&rc_exe)
            .args(["/nologo", "/fo"])
            .arg(&res_path)
            .arg(&rc_path)
            .status()
            .expect("failed to execute rc.exe");
        assert!(status.success(), "rc.exe failed");
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
    }
}

fn find_rc_exe() -> Option<std::path::PathBuf> {
    if std::process::Command::new("rc.exe")
        .arg("/?")
        .output()
        .is_ok()
    {
        return Some(std::path::PathBuf::from("rc.exe"));
    }

    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = fs::read_dir(kits_bin) {
        let mut versions: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        versions.sort();
        versions.reverse();
        for v in versions {
            let candidate = v.join("x64").join("rc.exe");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

fn generate_app_ico(path: &Path) -> std::io::Result<()> {
    let sizes: &[u32] = &[16, 32, 48];
    let mut images: Vec<(u32, Vec<u8>)> = Vec::new();
    for &size in sizes {
        images.push((size, render_icon_dib(size)));
    }

    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());

    let mut offset = 6 + (images.len() as u32) * 16;
    for (size, data) in &images {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim);
        out.push(dim);
        out.push(0);
        out.push(0);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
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

    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&w.to_le_bytes());
    dib.extend_from_slice(&(h * 2).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&((size * size * 4) as u32).to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());

    let s = size as f32;
    for y_inv in 0..size {
        let y = (size - 1 - y_inv) as f32 / s;
        for x_i in 0..size {
            let x = x_i as f32 / s;
            let pad = 0.06;
            let r = 0.22;
            let dx = (pad + r - x).max(0.0).max(x - (1.0 - pad - r));
            let dy = (pad + r - y).max(0.0).max(y - (1.0 - pad - r));
            let inside_bg = (dx * dx + dy * dy).sqrt() <= r;

            let (mut r_c, mut g_c, mut b_c, mut a_c) = if inside_bg {
                let t = (x * 0.5 + y * 0.5).clamp(0.0, 1.0);
                (
                    (14.0 * (1.0 - t) + 15.0 * t) as u8,
                    (165.0 * (1.0 - t) + 118.0 * t) as u8,
                    (233.0 * (1.0 - t) + 110.0 * t) as u8,
                    255u8,
                )
            } else {
                (0, 0, 0, 0)
            };

            let in_screen = x >= 0.20 && x <= 0.80 && y >= 0.22 && y <= 0.64;
            let in_screen_inner = x >= 0.27 && x <= 0.73 && y >= 0.29 && y <= 0.57;
            let in_stand = x >= 0.45 && x <= 0.55 && y > 0.64 && y <= 0.74;
            let in_base = x >= 0.34 && x <= 0.66 && y >= 0.73 && y <= 0.80;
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

    let row_bytes = ((size + 31) / 32) * 4;
    dib.resize(dib.len() + (row_bytes * size) as usize, 0);
    dib
}
