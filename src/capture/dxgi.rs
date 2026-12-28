//! DXGI Desktop Duplication fallback capture (`IDXGIOutput5::DuplicateOutput1` with
//! `IDXGIOutput1::DuplicateOutput` fallback).
//!
//! Reliability invariants:
//! - Holds `Option<IDXGIOutputDuplication>` and drops the old duplication BEFORE creating a new one.
//! - Recreates the full `ID3D11Device` + `ID3D11Multithread::SetMultithreadProtected(TRUE)` on TDR
//!   (`DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET`).
//! - Uses RAII `AcquiredFrame<'_>` so `ReleaseFrame()` is guaranteed on every exit path.
//! - Filters out cursor/metadata-only packets where `LastPresentTime == 0`.

use windows::core::{Interface, HRESULT};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_ACCESS_DENIED, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

use crate::capture::{create_shared_d3d11_device, utf16_array_to_string, AdapterInfo};
use crate::clock::QpcClock;
use crate::logging::Subsystem;
use crate::platform::win32::Win32Error;

#[derive(Debug, Clone)]
pub struct OutputInfo {
    pub device_name: String,
    pub width: u32,
    pub height: u32,
    pub adapter_index: u32,
    pub output_index: u32,
}

#[derive(Debug, Clone)]
pub enum DxgiCaptureError {
    Win32(Win32Error),
    NoActiveDuplication,
}

impl std::fmt::Display for DxgiCaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Win32(e) => write!(f, "{e}"),
            Self::NoActiveDuplication => write!(f, "DXGI output duplication is not initialized"),
        }
    }
}

impl std::error::Error for DxgiCaptureError {}

impl From<Win32Error> for DxgiCaptureError {
    fn from(value: Win32Error) -> Self {
        Self::Win32(value)
    }
}

/// RAII guard for an acquired DXGI Desktop Duplication frame.
///
/// Guarantees `IDXGIOutputDuplication::ReleaseFrame()` is called on drop regardless of early
/// returns or errors while processing the frame.
pub struct AcquiredFrame<'a> {
    duplication: &'a IDXGIOutputDuplication,
    texture: ID3D11Texture2D,
    frame_info: DXGI_OUTDUPL_FRAME_INFO,
    capture_qpc_100ns: i64,
}

impl<'a> AcquiredFrame<'a> {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn frame_info(&self) -> &DXGI_OUTDUPL_FRAME_INFO {
        &self.frame_info
    }

    /// Frame timestamp in the unified 100-ns QPC timeline.
    pub fn capture_qpc_100ns(&self) -> i64 {
        self.capture_qpc_100ns
    }
}

impl Drop for AcquiredFrame<'_> {
    fn drop(&mut self) {
        // SAFETY: Paired 1:1 with a successful `AcquireNextFrame` call on `self.duplication`.
        let _ = unsafe { self.duplication.ReleaseFrame() };
    }
}

/// Result of attempting to acquire the next desktop frame.
pub enum AcquireOutcome<'a> {
    /// A real presented desktop image (`LastPresentTime != 0`).
    Frame(AcquiredFrame<'a>),
    /// Timeout elapsed without a new desktop update.
    Timeout,
    /// Desktop Duplication returned a cursor-only / metadata-only packet (`LastPresentTime == 0`);
    /// the frame has already been released.
    NoNewFrame,
    /// Mode switch / desktop switch (`DXGI_ERROR_ACCESS_LOST`): call `try_reinit(false)`.
    AccessLost,
    /// Protected content / secure desktop / UAC (`ACCESS_DENIED`): enter `ProtectedContent`/`Recovering`.
    AccessDenied,
    /// GPU TDR or driver reset (`DEVICE_REMOVED` / `DEVICE_RESET`): call `try_reinit(true)`.
    DeviceRemoved(HRESULT),
    /// Unexpected DXGI error.
    Error(DxgiCaptureError),
}

/// Resilient DXGI Desktop Duplication capture session.
pub struct DxgiDuplicator {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    adapter_info: Option<AdapterInfo>,
    duplication: Option<IDXGIOutputDuplication>,
    adapter_index: u32,
    output_index: u32,
    output_info: Option<OutputInfo>,
    clock: QpcClock,
}

impl DxgiDuplicator {
    /// Creates a new DXGI Desktop Duplication session for the given adapter and output indices.
    pub fn new(adapter_index: u32, output_index: u32, clock: QpcClock) -> Result<Self, DxgiCaptureError> {
        let shared = create_shared_d3d11_device(Some(adapter_index))?;
        let mut this = Self {
            device: shared.device,
            context: shared.context,
            adapter_info: shared.adapter_info,
            duplication: None,
            adapter_index,
            output_index,
            output_info: None,
            clock,
        };
        this.try_reinit(false)?;
        Ok(this)
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn adapter_info(&self) -> Option<&AdapterInfo> {
        self.adapter_info.as_ref()
    }

    pub fn output_info(&self) -> Option<&OutputInfo> {
        self.output_info.as_ref()
    }

    /// Reinitializes Desktop Duplication cleanly.
    ///
    /// - **Always** drops the existing `IDXGIOutputDuplication` before creating the new one.
    /// - When `recreate_device` is `true` (e.g. after TDR `DXGI_ERROR_DEVICE_REMOVED`),
    ///   recreates `ID3D11Device` + `ID3D11DeviceContext` with multithread protection enabled.
    pub fn try_reinit(&mut self, recreate_device: bool) -> Result<(), DxgiCaptureError> {
        // Step 1: Drop the old duplication FIRST so DXGI releases exclusive ownership of the output.
        self.duplication = None;

        // Step 2: Optionally recreate D3D11 device + context after GPU reset/TDR.
        if recreate_device {
            crate::log_warn!(
                Subsystem::Capture,
                "Recreating D3D11 device for DXGI duplicator (adapter={}, output={})",
                self.adapter_index,
                self.output_index
            );
            let shared = create_shared_d3d11_device(Some(self.adapter_index))?;
            self.device = shared.device;
            self.context = shared.context;
            self.adapter_info = shared.adapter_info;
        }

        // Step 3: Resolve IDXGIOutput on the device's parent adapter.
        let dxgi_device: IDXGIDevice = self
            .device
            .cast()
            .map_err(|e| Win32Error::from_windows_err("QueryInterface(IDXGIDevice)", e))?;
        let adapter = unsafe { dxgi_device.GetAdapter() }
            .map_err(|e| Win32Error::from_windows_err("IDXGIDevice::GetAdapter", e))?;
        let output: IDXGIOutput = unsafe { adapter.EnumOutputs(self.output_index) }
            .map_err(|e| Win32Error::from_windows_err("IDXGIAdapter::EnumOutputs", e))?;

        let desc = unsafe { output.GetDesc() }
            .map_err(|e| Win32Error::from_windows_err("IDXGIOutput::GetDesc", e))?;
        let rect = desc.DesktopCoordinates;
        let width = rect.right.saturating_sub(rect.left).max(0) as u32;
        let height = rect.bottom.saturating_sub(rect.top).max(0) as u32;

        // Step 4: Prefer IDXGIOutput5::DuplicateOutput1 (supports HDR FP16 + BGRA8),
        // falling back to IDXGIOutput1::DuplicateOutput if Output5 is unavailable.
        let dup = if let Ok(output5) = output.cast::<IDXGIOutput5>() {
            let formats = [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT];
            match unsafe { output5.DuplicateOutput1(&self.device, 0, &formats) } {
                Ok(d) => d,
                Err(_) => {
                    let output1: IDXGIOutput1 = output.cast().map_err(|e| {
                        Win32Error::from_windows_err("QueryInterface(IDXGIOutput1)", e)
                    })?;
                    unsafe { output1.DuplicateOutput(&self.device) }.map_err(|e| {
                        Win32Error::from_windows_err("IDXGIOutput1::DuplicateOutput", e)
                    })?
                }
            }
        } else {
            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|e| Win32Error::from_windows_err("QueryInterface(IDXGIOutput1)", e))?;
            unsafe { output1.DuplicateOutput(&self.device) }
                .map_err(|e| Win32Error::from_windows_err("IDXGIOutput1::DuplicateOutput", e))?
        };

        self.output_info = Some(OutputInfo {
            device_name: utf16_array_to_string(&desc.DeviceName),
            width,
            height,
            adapter_index: self.adapter_index,
            output_index: self.output_index,
        });
        self.duplication = Some(dup);
        Ok(())
    }

    /// Acquires the next presented desktop frame.
    ///
    /// Automatically filters out cursor-only updates (`LastPresentTime == 0`) while guaranteeing
    /// `ReleaseFrame()` is called via `AcquiredFrame`'s `Drop`.
    pub fn acquire_next_frame(&self, timeout_ms: u32) -> AcquireOutcome<'_> {
        let Some(ref dup) = self.duplication else {
            return AcquireOutcome::Error(DxgiCaptureError::NoActiveDuplication);
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource_opt: Option<IDXGIResource> = None;

        // SAFETY: `frame_info` and `resource_opt` are valid out-pointers.
        let res = unsafe { dup.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource_opt) };
        if let Err(err) = res {
            let code = err.code();
            return classify_acquire_hresult(code, err);
        }

        // From this point on, Desktop Duplication holds an acquired frame lock; we MUST ensure
        // `ReleaseFrame()` runs even if `LastPresentTime == 0` or QI fails.
        let Some(resource) = resource_opt else {
            let _ = unsafe { dup.ReleaseFrame() };
            return AcquireOutcome::Error(DxgiCaptureError::Win32(Win32Error::custom(
                "AcquireNextFrame",
                "succeeded with null IDXGIResource",
            )));
        };

        let texture: ID3D11Texture2D = match resource.cast() {
            Ok(tex) => tex,
            Err(e) => {
                let _ = unsafe { dup.ReleaseFrame() };
                return AcquireOutcome::Error(DxgiCaptureError::Win32(
                    Win32Error::from_windows_err("IDXGIResource::cast(ID3D11Texture2D)", e),
                ));
            }
        };

        let capture_qpc_100ns = if frame_info.LastPresentTime > 0 {
            self.clock
                .convert_qpc_to_100ns(frame_info.LastPresentTime)
                .unwrap_or_else(|| self.clock.now_100ns())
        } else {
            self.clock.now_100ns()
        };

        let acquired = AcquiredFrame {
            duplication: dup,
            texture,
            frame_info,
            capture_qpc_100ns,
        };

        // Filter out non-present packets (mouse pointer move / metadata only).
        // Dropping `acquired` automatically calls `ReleaseFrame()`.
        if acquired.frame_info.LastPresentTime == 0 {
            drop(acquired);
            return AcquireOutcome::NoNewFrame;
        }

        AcquireOutcome::Frame(acquired)
    }
}

fn classify_acquire_hresult<'a>(code: HRESULT, err: windows::core::Error) -> AcquireOutcome<'a> {
    if code == DXGI_ERROR_WAIT_TIMEOUT {
        AcquireOutcome::Timeout
    } else if code == DXGI_ERROR_ACCESS_LOST {
        AcquireOutcome::AccessLost
    } else if code == DXGI_ERROR_DEVICE_REMOVED || code == DXGI_ERROR_DEVICE_RESET {
        AcquireOutcome::DeviceRemoved(code)
    } else if code == DXGI_ERROR_ACCESS_DENIED || code == E_ACCESSDENIED {
        AcquireOutcome::AccessDenied
    } else {
        AcquireOutcome::Error(DxgiCaptureError::Win32(Win32Error::from_windows_err(
            "IDXGIOutputDuplication::AcquireNextFrame",
            err,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_dxgi_acquire_error_codes_accurately() {
        assert!(matches!(
            classify_acquire_hresult(DXGI_ERROR_WAIT_TIMEOUT, DXGI_ERROR_WAIT_TIMEOUT.into()),
            AcquireOutcome::Timeout
        ));
        assert!(matches!(
            classify_acquire_hresult(DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_ACCESS_LOST.into()),
            AcquireOutcome::AccessLost
        ));
        assert!(matches!(
            classify_acquire_hresult(DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_REMOVED.into()),
            AcquireOutcome::DeviceRemoved(_)
        ));
        assert!(matches!(
            classify_acquire_hresult(DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_DEVICE_RESET.into()),
            AcquireOutcome::DeviceRemoved(_)
        ));
        assert!(matches!(
            classify_acquire_hresult(DXGI_ERROR_ACCESS_DENIED, DXGI_ERROR_ACCESS_DENIED.into()),
            AcquireOutcome::AccessDenied
        ));
        assert!(matches!(
            classify_acquire_hresult(E_ACCESSDENIED, E_ACCESSDENIED.into()),
            AcquireOutcome::AccessDenied
        ));
    }
}
