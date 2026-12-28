//! Shared capture state machine types, D3D11 shared device creation (with multithread
//! protection), bounded GPU frame ring (`cap = 3`, drop-oldest), monitor enumeration with
//! human-friendly names (`QueryDisplayConfig`), WGC primary capture, DXGI fallback, and WASAPI audio.

pub mod app_audio;
pub mod audio;
pub mod dxgi;
pub mod screenshot;
pub mod wgc;

use std::collections::{HashMap, VecDeque};

use parking_lot::Mutex;
use windows::core::Interface;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput6,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW, ENUM_CURRENT_SETTINGS, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

use crate::platform::win32::Win32Error;

/// Fixed capacity of the raw GPU frame queue between capture and encoder.
pub const GPU_FRAME_RING_CAPACITY: usize = 3;

/// Shared lifecycle states for video/audio capture workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureState {
    Stopped,
    Starting,
    Armed,
    ProtectedContent,
    Recovering,
}

impl CaptureState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "Выкл",
            Self::Starting => "Запуск",
            Self::Armed => "Вкл",
            Self::ProtectedContent => "Защита контента",
            Self::Recovering => "Восстановление",
        }
    }
}

/// Captured raw GPU frame living strictly in VRAM (never copied to system RAM).
#[derive(Clone)]
pub struct CapturedGpuFrame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub is_hdr_fp16: bool,
    pub qpc_100ns: i64,
}

/// Bounded drop-oldest ring buffer (`cap = 3`) for passing raw GPU frames from capture to encoder
/// without ever growing system RAM or VRAM when the encoder temporarily lags.
pub struct BoundedDropOldestQueue<T> {
    capacity: usize,
    inner: Mutex<DropOldestInner<T>>,
}

struct DropOldestInner<T> {
    items: VecDeque<T>,
    dropped_count: u64,
}

impl<T> BoundedDropOldestQueue<T> {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            inner: Mutex::new(DropOldestInner {
                items: VecDeque::with_capacity(cap),
                dropped_count: 0,
            }),
        }
    }

    pub fn push_drop_oldest(&self, item: T) -> bool {
        let mut guard = self.inner.lock();
        let mut dropped = false;
        while guard.items.len() >= self.capacity {
            guard.items.pop_front();
            guard.dropped_count = guard.dropped_count.saturating_add(1);
            dropped = true;
        }
        guard.items.push_back(item);
        dropped
    }

    pub fn pop_oldest(&self) -> Option<T> {
        self.inner.lock().items.pop_front()
    }

    pub fn pop_latest_discarding_stale(&self) -> Option<T> {
        let mut guard = self.inner.lock();
        let latest = guard.items.pop_back()?;
        let stale = guard.items.len() as u64;
        if stale > 0 {
            guard.items.clear();
            guard.dropped_count = guard.dropped_count.saturating_add(stale);
        }
        Some(latest)
    }

    pub fn clear(&self) {
        self.inner.lock().items.clear();
    }

    pub fn len(&self) -> usize {
        self.inner.lock().items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn dropped_count(&self) -> u64 {
        self.inner.lock().dropped_count
    }
}

#[derive(Debug, Clone)]
pub struct AdapterInfo {
    pub description: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub dedicated_video_memory_bytes: usize,
}

#[derive(Debug, Clone)]
pub struct SharedD3D11Context {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub feature_level: D3D_FEATURE_LEVEL,
    pub adapter_info: Option<AdapterInfo>,
}

/// Creates a shared D3D11 device with `BGRA_SUPPORT | VIDEO_SUPPORT` and enables
/// `ID3D11Multithread::SetMultithreadProtected(TRUE)` so capture, encoder, decoder, and
/// UI renderer can safely share the device across threads.
pub fn create_shared_d3d11_device(
    adapter_index: Option<u32>,
) -> Result<SharedD3D11Context, Win32Error> {
    let (adapter_opt, driver_type, adapter_info) = if let Some(idx) = adapter_index {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }
            .map_err(|e| Win32Error::from_windows_err("CreateDXGIFactory1", e))?;
        let adapter1: IDXGIAdapter1 = unsafe { factory.EnumAdapters1(idx) }
            .map_err(|e| Win32Error::from_windows_err("IDXGIFactory1::EnumAdapters1", e))?;
        let desc = unsafe { adapter1.GetDesc1() }
            .map_err(|e| Win32Error::from_windows_err("IDXGIAdapter1::GetDesc1", e))?;
        let info = AdapterInfo {
            description: utf16_array_to_string(&desc.Description),
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            dedicated_video_memory_bytes: desc.DedicatedVideoMemory,
        };
        (Some(adapter1.into()), D3D_DRIVER_TYPE_UNKNOWN, Some(info))
    } else {
        (None, D3D_DRIVER_TYPE_HARDWARE, None)
    };

    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];

    let mut device_opt: Option<ID3D11Device> = None;
    let mut context_opt: Option<ID3D11DeviceContext> = None;
    let mut actual_level = D3D_FEATURE_LEVEL_11_0;

    // SAFETY: `HMODULE::default()` is passed for hardware driver type per Win32 docs.
    unsafe {
        D3D11CreateDevice(
            adapter_opt.as_ref(),
            driver_type,
            HMODULE::default(),
            flags,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device_opt),
            Some(&mut actual_level),
            Some(&mut context_opt),
        )
    }
    .map_err(|e| Win32Error::from_windows_err("D3D11CreateDevice", e))?;

    let device = device_opt
        .ok_or_else(|| Win32Error::custom("D3D11CreateDevice", "returned null ID3D11Device"))?;
    let context = context_opt.ok_or_else(|| {
        Win32Error::custom("D3D11CreateDevice", "returned null ID3D11DeviceContext")
    })?;

    // Mandatory multithread protection on the shared device.
    let multithread: ID3D11Multithread = device
        .cast()
        .map_err(|e| Win32Error::from_windows_err("QueryInterface(ID3D11Multithread)", e))?;
    // SAFETY: Enabling D3D11 multithread protection on the newly created device.
    unsafe {
        let _ = multithread.SetMultithreadProtected(true);
    }

    Ok(SharedD3D11Context {
        device,
        context,
        feature_level: actual_level,
        adapter_info,
    })
}

#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub adapter_index: u32,
    pub output_index: u32,
    pub display_index: u32,
    pub device_name: String,
    pub friendly_name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_rate_hz: u32,
    pub is_primary: bool,
    pub is_hdr: bool,
    pub max_luminance_nits: f32,
    pub hmonitor_raw: isize,
}

impl MonitorInfo {
    pub fn hmonitor(&self) -> HMONITOR {
        HMONITOR(self.hmonitor_raw as *mut core::ffi::c_void)
    }

    /// Clean human-readable label: `ASUS VG27AQ (2560×1440)` (fallback `Монитор 1 (2560×1440)`).
    pub fn display_label(&self) -> String {
        let name = self.friendly_name.trim();
        if !name.is_empty() {
            format!("{name} ({}×{})", self.width, self.height)
        } else {
            format!(
                "Монитор {} ({}×{})",
                self.display_index.max(1),
                self.width,
                self.height
            )
        }
    }
}

/// Queries friendly EDID/WDDM monitor names via Win32 `QueryDisplayConfig` +
/// `DisplayConfigGetDeviceInfo(GET_SOURCE_NAME / GET_TARGET_NAME)`, keyed by uppercased GDI
/// device name (e.g. `\\.\DISPLAY1`).
fn query_friendly_monitor_names() -> HashMap<String, String> {
    let mut map = HashMap::new();

    let mut num_paths = 0u32;
    let mut num_modes = 0u32;
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO>;
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO>;

    let mut ok = false;
    paths = Vec::new();
    for _ in 0..3 {
        let err = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes)
        };
        if err != ERROR_SUCCESS || num_paths == 0 {
            return map;
        }
        paths = vec![DISPLAYCONFIG_PATH_INFO::default(); num_paths as usize];
        modes = vec![DISPLAYCONFIG_MODE_INFO::default(); num_modes as usize];
        let qerr = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut num_paths,
                paths.as_mut_ptr(),
                &mut num_modes,
                modes.as_mut_ptr(),
                None,
            )
        };
        if qerr == ERROR_SUCCESS {
            paths.truncate(num_paths as usize);
            ok = true;
            break;
        }
        if qerr != ERROR_INSUFFICIENT_BUFFER {
            return map;
        }
    }
    if !ok {
        return map;
    }

    for path in &paths {
        let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        let src_ok = unsafe {
            DisplayConfigGetDeviceInfo(&mut src.header as *mut DISPLAYCONFIG_DEVICE_INFO_HEADER)
        } == 0;
        if !src_ok {
            continue;
        }
        let gdi_name = utf16_array_to_string(&src.viewGdiDeviceName);
        if gdi_name.is_empty() {
            continue;
        }

        let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        let tgt_ok = unsafe {
            DisplayConfigGetDeviceInfo(&mut target.header as *mut DISPLAYCONFIG_DEVICE_INFO_HEADER)
        } == 0;
        if !tgt_ok {
            continue;
        }
        let friendly = utf16_array_to_string(&target.monitorFriendlyDeviceName)
            .trim()
            .to_string();
        if !friendly.is_empty() {
            map.insert(gdi_name.to_ascii_uppercase(), friendly);
        }
    }

    map
}

/// Enumerates all attached desktop monitors via DXGI `IDXGIOutput6::GetDesc1`, resolving human
/// friendly monitor names via `QueryDisplayConfig` and live Windows HDR10 metadata.
pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut out = Vec::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return out;
    };
    let friendly_names = query_friendly_monitor_names();

    for adapter_idx in 0..8u32 {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_idx) }) else {
            break;
        };
        for output_idx in 0..16u32 {
            let Ok(output) = (unsafe { adapter.EnumOutputs(output_idx) }) else {
                break;
            };
            let (device_name, rect, hmon, is_hdr, max_nits) =
                if let Ok(output6) = output.cast::<IDXGIOutput6>() {
                    match unsafe { output6.GetDesc1() } {
                        Ok(d1) => (
                            utf16_array_to_string(&d1.DeviceName),
                            d1.DesktopCoordinates,
                            d1.Monitor,
                            d1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                            d1.MaxLuminance,
                        ),
                        Err(_) => continue,
                    }
                } else {
                    match unsafe { output.GetDesc() } {
                        Ok(d0) => (
                            utf16_array_to_string(&d0.DeviceName),
                            d0.DesktopCoordinates,
                            d0.Monitor,
                            false,
                            80.0,
                        ),
                        Err(_) => continue,
                    }
                };

            let w = (rect.right - rect.left).max(0) as u32;
            let h = (rect.bottom - rect.top).max(0) as u32;
            if w == 0 || h == 0 || hmon.0.is_null() {
                continue;
            }

            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let is_primary = unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool()
                && (mi.dwFlags & MONITORINFOF_PRIMARY) != 0;

            let refresh_rate_hz = query_monitor_refresh_hz(&device_name).unwrap_or(60);
            let friendly_name = friendly_names
                .get(&device_name.to_ascii_uppercase())
                .cloned()
                .unwrap_or_default();

            out.push(MonitorInfo {
                adapter_index: adapter_idx,
                output_index: output_idx,
                display_index: 1,
                device_name,
                friendly_name,
                width: w,
                height: h,
                refresh_rate_hz,
                is_primary,
                is_hdr,
                max_luminance_nits: max_nits,
                hmonitor_raw: hmon.0 as isize,
            });
        }
    }

    out.sort_by_key(|m| (!m.is_primary, m.adapter_index, m.output_index));
    for (idx, mon) in out.iter_mut().enumerate() {
        mon.display_index = (idx as u32) + 1;
    }
    out
}

/// Resolves a configured monitor by `device_name` (e.g. `\\.\DISPLAY1`), falling back to the primary monitor.
pub fn resolve_monitor(device_name: Option<&str>) -> Option<MonitorInfo> {
    let monitors = enumerate_monitors();
    if let Some(target) = device_name {
        if let Some(found) = monitors
            .iter()
            .find(|m| m.device_name.eq_ignore_ascii_case(target))
        {
            return Some(found.clone());
        }
    }
    monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .cloned()
}

fn query_monitor_refresh_hz(device_name: &str) -> Option<u32> {
    let mut name_w: Vec<u16> = device_name.encode_utf16().collect();
    name_w.push(0);
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let ok = unsafe {
        EnumDisplaySettingsW(
            windows::core::PCWSTR(name_w.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
        )
    }
    .as_bool();
    if ok && dm.dmDisplayFrequency >= 15 && dm.dmDisplayFrequency <= 1000 {
        Some(dm.dmDisplayFrequency)
    } else {
        None
    }
}

pub(crate) fn utf16_array_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_frame_ring_drops_oldest_and_respects_capacity_3() {
        let q = BoundedDropOldestQueue::new(GPU_FRAME_RING_CAPACITY);
        assert!(!q.push_drop_oldest(1));
        assert!(!q.push_drop_oldest(2));
        assert!(!q.push_drop_oldest(3));
        assert_eq!(q.len(), 3);
        assert_eq!(q.dropped_count(), 0);

        // 4th frame drops frame 1.
        assert!(q.push_drop_oldest(4));
        assert_eq!(q.len(), 3);
        assert_eq!(q.dropped_count(), 1);
        assert_eq!(q.pop_oldest(), Some(2));
        assert_eq!(q.pop_latest_discarding_stale(), Some(4));
        assert_eq!(q.dropped_count(), 2); // frame 3 discarded as stale
        assert!(q.is_empty());
    }

    #[test]
    fn monitor_display_label_uses_friendly_name_with_clean_fallback() {
        let named = MonitorInfo {
            adapter_index: 0,
            output_index: 0,
            display_index: 1,
            device_name: r"\\.\DISPLAY1".into(),
            friendly_name: "ASUS VG27AQ".into(),
            width: 2560,
            height: 1440,
            refresh_rate_hz: 165,
            is_primary: true,
            is_hdr: false,
            max_luminance_nits: 400.0,
            hmonitor_raw: 0,
        };
        assert_eq!(named.display_label(), "ASUS VG27AQ (2560×1440)");

        let fallback = MonitorInfo {
            friendly_name: String::new(),
            display_index: 2,
            width: 1920,
            height: 1080,
            ..named
        };
        assert_eq!(fallback.display_label(), "Монитор 2 (1920×1080)");
    }
}
