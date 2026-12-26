use std::collections::HashMap;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows_sys::Win32::Foundation::{BOOL, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplayMonitors, GetDC, GetDeviceCaps, GetMonitorInfoW, ReleaseDC,
    DISPLAY_DEVICEW, HDC, HMONITOR, LOGPIXELSX, MONITORINFOEXW,
};

use crate::config::{AppConfig, MonitorSelectionMode};

#[derive(Debug, Clone, PartialEq, Eq)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub index: usize,
    pub gdi_name: String,
    pub device_id: String,
    pub friendly_name: String,
    pub adapter_name: String,
    pub connector: String,
    pub gpu_hint: String,
    pub is_primary: bool,
    pub rect: MonitorRect,
    pub dpi: u32,
}

impl MonitorInfo {
    pub fn display_label(&self) -> String {
        let role = if self.is_primary {
            "LAYAR UTAMA"
        } else {
            "SECOND SCREEN"
        };
        format!(
            "Layar {} — {} ({}x{}, {}) | {} [{}]",
            self.index,
            self.friendly_name,
            self.rect.width(),
            self.rect.height(),
            self.connector,
            self.adapter_name,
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

struct CcdMonitorMeta {
    friendly_name: String,
    device_path: String,
    connector: String,
}

fn utf16_slice_to_string(slice: &[u16]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end]).trim().to_string()
}

fn format_output_technology(tech: i32) -> &'static str {
    match tech {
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
        || lower.contains("radeon hd")
        || lower.contains("arc ")
    {
        "VGA External (Dedicated)".to_string()
    } else if lower.contains("intel") || lower.contains("uhd") || lower.contains("hd graphics") {
        "Motherboard / iGPU".to_string()
    } else if lower.contains("standard vga") || lower.contains("microsoft basic") {
        "Basic VGA Driver".to_string()
    } else {
        "GPU Adapter".to_string()
    }
}

/// CCD DisplayConfig tersedia sejak Windows 7 SP1 — aman lintas Motherboard iGPU & VGA External!
fn query_ccd_metadata() -> HashMap<String, CcdMonitorMeta> {
    let mut map = HashMap::new();
    let mut num_paths: u32 = 0;
    let mut num_modes: u32 = 0;

    let status = unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes)
    };
    if status != 0 || num_paths == 0 {
        return map;
    }

    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> =
        vec![unsafe { zeroed() }; num_paths as usize];
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> =
        vec![unsafe { zeroed() }; num_modes as usize];

    let status = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut num_paths,
            paths.as_mut_ptr(),
            &mut num_modes,
            modes.as_mut_ptr(),
            null_mut(),
        )
    };
    if status != 0 {
        return map;
    }

    paths.truncate(num_paths as usize);

    for path in &paths {
        let mut source_name: DISPLAYCONFIG_SOURCE_DEVICE_NAME = unsafe { zeroed() };
        source_name.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        };

        if unsafe { DisplayConfigGetDeviceInfo(&mut source_name.header) } != 0 {
            continue;
        }
        let gdi_name = utf16_slice_to_string(&source_name.viewGdiDeviceName);
        if gdi_name.is_empty() {
            continue;
        }

        let mut target_name: DISPLAYCONFIG_TARGET_DEVICE_NAME = unsafe { zeroed() };
        target_name.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        };

        if unsafe { DisplayConfigGetDeviceInfo(&mut target_name.header) } != 0 {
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

fn query_adapter_names() -> HashMap<String, (String, String)> {
    let mut map = HashMap::new();
    let mut idx = 0u32;
    loop {
        let mut adapter: DISPLAY_DEVICEW = unsafe { zeroed() };
        adapter.cb = size_of::<DISPLAY_DEVICEW>() as u32;
        if unsafe { EnumDisplayDevicesW(null(), idx, &mut adapter, 0) } == 0 {
            break;
        }
        let gdi_name = utf16_slice_to_string(&adapter.DeviceName);
        let adapter_str = utf16_slice_to_string(&adapter.DeviceString);

        let mut mon: DISPLAY_DEVICEW = unsafe { zeroed() };
        mon.cb = size_of::<DISPLAY_DEVICEW>() as u32;
        let mon_name = if unsafe { EnumDisplayDevicesW(adapter.DeviceName.as_ptr(), 0, &mut mon, 0) } != 0 {
            utf16_slice_to_string(&mon.DeviceString)
        } else {
            String::new()
        };

        if !gdi_name.is_empty() {
            map.insert(gdi_name, (adapter_str, mon_name));
        }
        idx += 1;
    }
    map
}

fn system_dpi_win7_safe() -> u32 {
    unsafe {
        let hdc = GetDC(0);
        if hdc == 0 {
            return 96;
        }
        let dpi = GetDeviceCaps(hdc, LOGPIXELSX as i32);
        ReleaseDC(0, hdc);
        if dpi > 0 { dpi as u32 } else { 96 }
    }
}

struct EnumRaw {
    gdi_name: String,
    rect: MonitorRect,
    is_primary: bool,
}

unsafe extern "system" fn enum_monitor_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _lprect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = &mut *(lparam as *mut Vec<EnumRaw>);
    let mut mi: MONITORINFOEXW = zeroed();
    mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(hmonitor, &mut mi.monitorInfo) != 0 {
        let gdi_name = utf16_slice_to_string(&mi.szDevice);
        let rc = mi.monitorInfo.rcMonitor;
        list.push(EnumRaw {
            gdi_name,
            rect: MonitorRect {
                left: rc.left,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            },
            is_primary: (mi.monitorInfo.dwFlags & 1) != 0,
        });
    }
    1
}

pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut raws: Vec<EnumRaw> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            0,
            null(),
            Some(enum_monitor_proc),
            &mut raws as *mut Vec<EnumRaw> as LPARAM,
        );
    }

    let ccd_map = query_ccd_metadata();
    let adapter_map = query_adapter_names();
    let dpi = system_dpi_win7_safe();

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
                dpi,
            }
        })
        .collect();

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
        MonitorSelectionMode::AutoSecondary => monitors.iter().find(|m| !m.is_primary).cloned(),
        MonitorSelectionMode::Specific => {
            if let Some(ref pref_id) = config.preferred_monitor_id {
                if let Some(m) = monitors
                    .iter()
                    .find(|m| !m.is_primary && &m.device_id == pref_id)
                {
                    return Some(m.clone());
                }
            }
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

pub fn topology_signature(monitors: &[MonitorInfo]) -> String {
    monitors
        .iter()
        .map(|m| {
            format!(
                "{}|{}|{},{},{},{}",
                m.device_id,
                m.is_primary,
                m.rect.left,
                m.rect.top,
                m.rect.right,
                m.rect.bottom
            )
        })
        .collect::<Vec<_>>()
        .join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(idx: usize, primary: bool, id: &str, name: &str, adapter: &str) -> MonitorInfo {
        MonitorInfo {
            index: idx,
            gdi_name: format!(r"\\.\DISPLAY{idx}"),
            device_id: id.to_string(),
            friendly_name: name.to_string(),
            adapter_name: adapter.to_string(),
            connector: "VGA (HD15)".to_string(),
            gpu_hint: classify_gpu_hint(adapter, "VGA (HD15)"),
            is_primary: primary,
            rect: MonitorRect {
                left: if primary { 0 } else { 1366 },
                top: 0,
                right: if primary { 1366 } else { 2732 },
                bottom: 768,
            },
            dpi: 96,
        }
    }

    #[test]
    fn never_hijacks_primary_when_second_screen_disconnected() {
        let mons = vec![mk(1, true, "M1", "Monitor Kasir", "Intel(R) HD Graphics")];
        let cfg = AppConfig::default();
        assert!(resolve_target_monitor(&mons, &cfg, false).is_none());
        assert!(resolve_target_monitor(&mons, &cfg, true).unwrap().is_primary);
    }

    #[test]
    fn picks_external_vga_secondary() {
        let mons = vec![
            mk(1, true, "M1", "Monitor Kasir", "Intel(R) HD Graphics"),
            mk(2, false, "M2", "TV Ruang Tunggu", "NVIDIA GeForce GT 710"),
        ];
        let cfg = AppConfig::default();
        let target = resolve_target_monitor(&mons, &cfg, false).unwrap();
        assert_eq!(target.device_id, "M2");
    }

    #[test]
    fn specific_mode_never_hijacks_monitor_if_it_becomes_primary() {
        let mons = vec![mk(
            1,
            true,
            "M2",
            "TV Ruang Tunggu",
            "NVIDIA GeForce GT 710",
        )];
        let cfg = AppConfig {
            monitor_mode: MonitorSelectionMode::Specific,
            preferred_monitor_id: Some("M2".to_string()),
            preferred_monitor_label: Some("TV Ruang Tunggu".to_string()),
            ..AppConfig::default()
        };
        assert!(resolve_target_monitor(&mons, &cfg, false).is_none());
        assert!(resolve_target_monitor(&mons, &cfg, true).is_some());
    }
}
