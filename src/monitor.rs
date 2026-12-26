use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::mem::size_of;

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
    DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, DISPLAY_DEVICEW, HDC, HMONITOR,
    MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

use crate::config::{AppConfig, MonitorSelectionMode};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl MonitorRect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    /// Urutan 1-based (Primary selalu diurutkan pertama agar intuitif bagi operator).
    pub index: usize,
    /// Nama GDI seperti `\\.\DISPLAY1`, `\\.\DISPLAY2`.
    pub gdi_name: String,
    /// ID hardware stabil berbasis EDID/CCD (`monitorDevicePath`), atau fallback ke `gdi_name`.
    pub device_id: String,
    /// Nama ramah monitor/TV (mis. `LG FULL HD`, `SAMSUNG`, `Generic PnP Monitor`).
    pub friendly_name: String,
    /// Nama GPU / VGA Adapter (mis. `Intel(R) UHD Graphics 630` atau `NVIDIA GeForce GTX 1650`).
    pub adapter_name: String,
    /// Tipe konektor fisik (HDMI, VGA, DisplayPort, DVI, Internal, USB/Indirect, dll).
    pub connector: String,
    /// Perkiraan singkat apakah onboard/iGPU atau VGA eksternal/USB.
    pub gpu_hint: String,
    pub is_primary: bool,
    pub rect: MonitorRect,
    pub dpi: u32,
}

impl MonitorInfo {
    pub fn display_label(&self) -> String {
        let role = if self.is_primary { "Utama" } else { "Layar Kedua" };
        format!(
            "Layar {} — {} ({}x{}, {}) [{}]",
            self.index,
            self.friendly_name,
            self.rect.width(),
            self.rect.height(),
            self.connector,
            role
        )
    }

    pub fn short_label(&self) -> String {
        format!(
            "Layar {} ({} • {}x{})",
            self.index,
            self.friendly_name,
            self.rect.width(),
            self.rect.height()
        )
    }
}

#[derive(Debug, Clone)]
struct CcdMonitorMeta {
    friendly_name: String,
    device_path: String,
    connector: String,
}

fn utf16_slice_to_string(slice: &[u16]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end]).trim().to_string()
}

fn format_output_technology(tech: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY) -> &'static str {
    // Nilai enum berdasarkan Windows DisplayConfig header (wingdi.h)
    match tech.0 {
        0 => "VGA (HD15)",
        1 => "S-Video",
        2 => "Composite",
        3 => "Component",
        4 => "DVI",
        5 => "HDMI",
        6 => "LVDS",
        8 => "D-JPN",
        9 => "SDI",
        10 => "DisplayPort",
        11 => "DisplayPort (Internal)",
        12 => "UDI",
        13 => "UDI (Internal)",
        14 => "SDTV",
        15 => "Miracast / Wireless",
        16 => "USB / Indirect Display",
        -2147483648 => "Internal Panel",
        _ => "Display",
    }
}

fn classify_gpu_hint(adapter_name: &str, connector: &str) -> String {
    let lower = adapter_name.to_ascii_lowercase();
    if connector.contains("USB") || lower.contains("displaylink") || lower.contains("usb") {
        "USB / Indirect VGA".to_string()
    } else if lower.contains("nvidia")
        || lower.contains("geforce")
        || lower.contains("quadro")
        || lower.contains("rtx")
        || lower.contains("gtx")
        || lower.contains("radeon rx")
        || lower.contains("arc ")
    {
        "VGA External (Dedicated)".to_string()
    } else if lower.contains("intel") || lower.contains("uhd") || lower.contains("iris") {
        "Motherboard / iGPU".to_string()
    } else if lower.contains("microsoft basic") {
        "Basic Display Adapter".to_string()
    } else {
        "GPU Adapter".to_string()
    }
}

/// Membaca metadata EDID / friendly name / konektor fisik dari Windows CCD DisplayConfig.
/// Ini bekerja lintas GPU (Intel iGPU di motherboard + NVIDIA/AMD/USB VGA external sekaligus).
fn query_ccd_metadata() -> HashMap<String, CcdMonitorMeta> {
    let mut map = HashMap::new();
    let mut num_paths: u32 = 0;
    let mut num_modes: u32 = 0;

    let status = unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes)
    };
    if status.0 != 0 || num_paths == 0 {
        return map;
    }

    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); num_paths as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); num_modes as usize];

    let status = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut num_paths,
            paths.as_mut_ptr(),
            &mut num_modes,
            modes.as_mut_ptr(),
            None,
        )
    };
    if status.0 != 0 {
        return map;
    }

    paths.truncate(num_paths as usize);

    for path in &paths {
        // 1. Ambil GDI source name (mis. \\.\DISPLAY1)
        let mut source_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            viewGdiDeviceName: [0; 32],
        };

        let src_ok = unsafe {
            DisplayConfigGetDeviceInfo(&mut source_name.header as *mut _) == 0
        };
        if !src_ok {
            continue;
        }
        let gdi_name = utf16_slice_to_string(&source_name.viewGdiDeviceName);
        if gdi_name.is_empty() {
            continue;
        }

        // 2. Ambil Target Device Name (Friendly Name + EDID Device Path + Output Technology)
        let mut target_name = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
        target_name.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        };

        let tgt_ok = unsafe {
            DisplayConfigGetDeviceInfo(&mut target_name.header as *mut _) == 0
        };
        if !tgt_ok {
            continue;
        }

        let friendly = utf16_slice_to_string(&target_name.monitorFriendlyDeviceName);
        let device_path = utf16_slice_to_string(&target_name.monitorDevicePath);
        let connector = format_output_technology(target_name.outputTechnology).to_string();

        map.entry(gdi_name).or_insert(CcdMonitorMeta {
            friendly_name: friendly,
            device_path,
            connector,
        });
    }

    map
}

/// Membaca nama GPU/VGA adapter untuk setiap `\\.\DISPLAYx` via `EnumDisplayDevicesW`.
fn query_adapter_names() -> HashMap<String, (String, String)> {
    let mut map = HashMap::new();
    let mut idx = 0u32;

    loop {
        let mut adapter = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        let ok = unsafe { EnumDisplayDevicesW(PCWSTR::null(), idx, &mut adapter, 0).as_bool() };
        if !ok {
            break;
        }

        let gdi_name = utf16_slice_to_string(&adapter.DeviceName);
        let adapter_string = utf16_slice_to_string(&adapter.DeviceString);

        // Coba ambil nama monitor fallback dari child device 0
        let mut mon_dev = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        let mon_name = unsafe {
            if EnumDisplayDevicesW(PCWSTR(adapter.DeviceName.as_ptr()), 0, &mut mon_dev, 0)
                .as_bool()
            {
                utf16_slice_to_string(&mon_dev.DeviceString)
            } else {
                String::new()
            }
        };

        if !gdi_name.is_empty() {
            map.insert(gdi_name, (adapter_string, mon_name));
        }
        idx += 1;
    }

    map
}

struct EnumMonitorRaw {
    gdi_name: String,
    rect: MonitorRect,
    is_primary: bool,
    dpi: u32,
}

unsafe extern "system" fn enum_monitor_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _lprect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<EnumMonitorRaw>);
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;

    if GetMonitorInfoW(hmonitor, &mut mi.monitorInfo as *mut _).as_bool() {
        let gdi_name = utf16_slice_to_string(&mi.szDevice);
        let rc = mi.monitorInfo.rcMonitor;
        let is_primary = (mi.monitorInfo.dwFlags & 1) != 0; // MONITORINFOF_PRIMARY

        let mut dpi_x: u32 = 96;
        let mut dpi_y: u32 = 96;
        let _ = GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);

        list.push(EnumMonitorRaw {
            gdi_name,
            rect: MonitorRect {
                left: rc.left,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            },
            is_primary,
            dpi: dpi_x.max(96),
        });
    }

    BOOL(1)
}

/// Mendeteksi semua monitor aktif di Windows (baik yang terhubung ke Motherboard/iGPU maupun VGA External).
pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut raws: Vec<EnumMonitorRaw> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_proc),
            LPARAM(&mut raws as *mut Vec<EnumMonitorRaw> as isize),
        );
    }

    let ccd_map = query_ccd_metadata();
    let adapter_map = query_adapter_names();

    let mut monitors: Vec<MonitorInfo> = raws
        .into_iter()
        .map(|raw| {
            let ccd = ccd_map.get(&raw.gdi_name);
            let adapter_entry = adapter_map.get(&raw.gdi_name);

            let adapter_name = adapter_entry
                .map(|(a, _)| a.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Windows Display Adapter".to_string());

            let friendly_name = ccd
                .map(|c| c.friendly_name.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    adapter_entry
                        .map(|(_, m)| m.clone())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| raw.gdi_name.clone());

            let device_id = ccd
                .map(|c| c.device_path.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("GDI:{}:{}", raw.gdi_name, adapter_name));

            let connector = ccd
                .map(|c| c.connector.clone())
                .unwrap_or_else(|| "Display".to_string());

            let gpu_hint = classify_gpu_hint(&adapter_name, &connector);

            MonitorInfo {
                index: 0,
                gdi_name: raw.gdi_name,
                device_id,
                friendly_name,
                adapter_name,
                connector,
                gpu_hint,
                is_primary: raw.is_primary,
                rect: raw.rect,
                dpi: raw.dpi,
            }
        })
        .collect();

    // Urutkan: Primary selalu indeks 1, lalu sisanya dari kiri ke kanan / atas ke bawah
    monitors.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.rect.left.cmp(&b.rect.left))
            .then_with(|| a.rect.top.cmp(&b.rect.top))
            .then_with(|| a.gdi_name.cmp(&b.gdi_name))
    });

    for (i, m) in monitors.iter_mut().enumerate() {
        m.index = i + 1;
    }

    monitors
}

/// Menentukan monitor target berdasarkan konfigurasi & mode preview.
/// PENTING: Tidak pernah otomatis lompat ke monitor utama jika second screen mati/dicabut!
/// Hanya menampilkan di monitor utama bila `preview_on_primary == true`.
pub fn resolve_target_monitor(
    monitors: &[MonitorInfo],
    config: &AppConfig,
    preview_on_primary: bool,
) -> Option<MonitorInfo> {
    if preview_on_primary {
        return monitors
            .iter()
            .find(|m| m.is_primary)
            .or_else(|| monitors.first())
            .cloned();
    }

    match config.monitor_mode {
        MonitorSelectionMode::AutoSecondary => {
            // Pilih monitor non-primary pertama yang aktif
            monitors.iter().find(|m| !m.is_primary).cloned()
        }
        MonitorSelectionMode::Specific => {
            if let Some(ref pref_id) = config.preferred_monitor_id {
                // 1. Cocokkan berdasarkan hardware device_id (EDID/CCD path), tetap lindungi layar utama!
                if let Some(m) = monitors
                    .iter()
                    .find(|m| !m.is_primary && &m.device_id == pref_id)
                {
                    return Some(m.clone());
                }
            }
            // 2. Fallback: cocokkan berdasarkan friendly_name jika port berubah
            if let Some(ref pref_label) = config.preferred_monitor_label {
                if let Some(m) = monitors
                    .iter()
                    .find(|m| !m.is_primary && pref_label.contains(&m.friendly_name))
                {
                    return Some(m.clone());
                }
            }
            None
        }
    }
}

/// Membuat fingerprint ringkas konfigurasi layar untuk mendeteksi perubahan monitor/resolusi/posisi.
pub fn topology_signature(monitors: &[MonitorInfo]) -> String {
    monitors
        .iter()
        .map(|m| {
            format!(
                "{}|{}|{},{},{},{}|{}",
                m.device_id,
                m.is_primary,
                m.rect.left,
                m.rect.top,
                m.rect.right,
                m.rect.bottom,
                m.dpi
            )
        })
        .collect::<Vec<_>>()
        .join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_monitor(idx: usize, primary: bool, id: &str, name: &str, adapter: &str) -> MonitorInfo {
        MonitorInfo {
            index: idx,
            gdi_name: format!(r"\\.\DISPLAY{idx}"),
            device_id: id.to_string(),
            friendly_name: name.to_string(),
            adapter_name: adapter.to_string(),
            connector: "HDMI".to_string(),
            gpu_hint: classify_gpu_hint(adapter, "HDMI"),
            is_primary: primary,
            rect: MonitorRect {
                left: if primary { 0 } else { 1920 },
                top: 0,
                right: if primary { 1920 } else { 3840 },
                bottom: 1080,
            },
            dpi: 96,
        }
    }

    #[test]
    fn auto_secondary_never_hijacks_primary_when_second_screen_missing() {
        let monitors = vec![sample_monitor(
            1,
            true,
            "EDID_PRIMARY",
            "Dell Primary",
            "Intel(R) UHD Graphics 630",
        )];
        let cfg = AppConfig::default();
        assert!(resolve_target_monitor(&monitors, &cfg, false).is_none());
        // Preview manual di layar utama tetap harus bekerja
        let preview = resolve_target_monitor(&monitors, &cfg, true).unwrap();
        assert!(preview.is_primary);
    }

    #[test]
    fn specific_mode_never_hijacks_monitor_if_it_becomes_primary() {
        // Skenario: TV ruang tunggu yang sebelumnya dipilih di mode Specific berubah menjadi
        // satu-satunya monitor (Primary) karena monitor kasir dilepas / diganti primary.
        let monitors = vec![sample_monitor(
            1,
            true,
            "EDID_TV_WAIT",
            "Samsung TV Antrian",
            "NVIDIA GeForce GT 1030",
        )];
        let cfg = AppConfig {
            monitor_mode: MonitorSelectionMode::Specific,
            preferred_monitor_id: Some("EDID_TV_WAIT".to_string()),
            preferred_monitor_label: Some("Samsung TV Antrian".to_string()),
            ..AppConfig::default()
        };
        assert!(resolve_target_monitor(&monitors, &cfg, false).is_none());
        // Preview manual tetap diizinkan
        assert!(resolve_target_monitor(&monitors, &cfg, true).is_some());
    }

    #[test]
    fn auto_secondary_picks_external_vga_monitor() {
        let monitors = vec![
            sample_monitor(1, true, "EDID_IGPU", "Dell Primary", "Intel(R) UHD Graphics 630"),
            sample_monitor(2, false, "EDID_TV_HDMI", "LG TV", "NVIDIA GeForce GTX 1650"),
        ];
        let cfg = AppConfig::default();
        let target = resolve_target_monitor(&monitors, &cfg, false).unwrap();
        assert_eq!(target.device_id, "EDID_TV_HDMI");
        assert_eq!(target.gpu_hint, "VGA External (Dedicated)");
    }

    #[test]
    fn specific_mode_matches_by_stable_edid_device_id() {
        let monitors = vec![
            sample_monitor(1, true, "EDID_IGPU", "Dell Primary", "Intel(R) UHD Graphics 630"),
            sample_monitor(5, false, "EDID_TV_HDMI", "LG TV", "NVIDIA GeForce GTX 1650"),
        ];
        let mut cfg = AppConfig::default();
        cfg.monitor_mode = MonitorSelectionMode::Specific;
        cfg.preferred_monitor_id = Some("EDID_TV_HDMI".to_string());
        let target = resolve_target_monitor(&monitors, &cfg, false).unwrap();
        assert_eq!(target.index, 5);
    }
}
