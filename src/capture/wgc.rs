//! Windows Graphics Capture (WGC) primary desktop/monitor capture.
//!
//! Uses `IGraphicsCaptureItemInterop::CreateForMonitor` + `Direct3D11CaptureFramePool::CreateFreeThreaded`
//! with `IsBorderRequired = false` (Windows 11 borderless capture), optional cursor capture,
//! automatic pool recreation on resolution changes, and zero-copy `ID3D11Texture2D` output.

use windows::core::{factory, Interface};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, HMONITOR, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use crate::capture::{CapturedGpuFrame, GPU_FRAME_RING_CAPACITY};
use crate::clock::QpcClock;
use crate::logging::Subsystem;
use crate::platform::win32::Win32Error;

#[derive(Debug, Clone)]
pub enum WgcError {
    Win32(Win32Error),
    InvalidSize { width: i32, height: i32 },
}

impl std::fmt::Display for WgcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Win32(e) => write!(f, "{e}"),
            Self::InvalidSize { width, height } => {
                write!(f, "WGC reported invalid capture size: {width}x{height}")
            }
        }
    }
}

impl std::error::Error for WgcError {}

impl From<Win32Error> for WgcError {
    fn from(value: Win32Error) -> Self {
        Self::Win32(value)
    }
}

pub enum WgcPollOutcome {
    Frame(CapturedGpuFrame),
    NoNewFrame,
    Resized { width: u32, height: u32 },
    Error(WgcError),
}

/// Primary WGC monitor capture session producing VRAM-resident `ID3D11Texture2D` frames.
pub struct WgcMonitorCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pixel_format: DirectXPixelFormat,
    is_hdr_fp16: bool,
    pool_size: SizeInt32,
    staging_ring: Vec<ID3D11Texture2D>,
    staging_cursor: usize,
    clock: QpcClock,
}

impl WgcMonitorCapture {
    /// Creates and starts a free-threaded WGC capture session for `hmonitor` (or the primary
    /// monitor when `None`), sharing the caller's multithread-protected `ID3D11Device`.
    pub fn start_for_monitor(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        hmonitor: Option<HMONITOR>,
        capture_cursor: bool,
        hdr_fp16: bool,
        clock: QpcClock,
    ) -> Result<Self, WgcError> {
        let monitor = hmonitor.unwrap_or_else(|| unsafe {
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
        });
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(|e| {
            Win32Error::from_windows_err("RoGetActivationFactory(IGraphicsCaptureItemInterop)", e)
        })?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor) }
            .map_err(|e| Win32Error::from_windows_err("IGraphicsCaptureItemInterop::CreateForMonitor", e))?;
        Self::start_from_item(device, context, item, capture_cursor, hdr_fp16, clock)
    }

    /// Creates and starts a free-threaded WGC capture session targeting a specific game/app `HWND`.
    pub fn start_for_window(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        hwnd: HWND,
        capture_cursor: bool,
        hdr_fp16: bool,
        clock: QpcClock,
    ) -> Result<Self, WgcError> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(|e| {
            Win32Error::from_windows_err("RoGetActivationFactory(IGraphicsCaptureItemInterop)", e)
        })?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
            .map_err(|e| Win32Error::from_windows_err("IGraphicsCaptureItemInterop::CreateForWindow", e))?;
        Self::start_from_item(device, context, item, capture_cursor, hdr_fp16, clock)
    }

    fn start_from_item(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        item: GraphicsCaptureItem,
        capture_cursor: bool,
        hdr_fp16: bool,
        clock: QpcClock,
    ) -> Result<Self, WgcError> {
        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| Win32Error::from_windows_err("QueryInterface(IDXGIDevice)", e))?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .map_err(|e| Win32Error::from_windows_err("CreateDirect3D11DeviceFromDXGIDevice", e))?;
        let winrt_device: IDirect3DDevice = inspectable
            .cast()
            .map_err(|e| Win32Error::from_windows_err("Cast(IDirect3DDevice)", e))?;

        let size = item
            .Size()
            .map_err(|e| Win32Error::from_windows_err("GraphicsCaptureItem::Size", e))?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err(WgcError::InvalidSize {
                width: size.Width,
                height: size.Height,
            });
        }

        let pixel_format = if hdr_fp16 {
            DirectXPixelFormat::R16G16B16A16Float
        } else {
            DirectXPixelFormat::B8G8R8A8UIntNormalized
        };

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            pixel_format,
            GPU_FRAME_RING_CAPACITY as i32,
            size,
        )
        .map_err(|e| Win32Error::from_windows_err("Direct3D11CaptureFramePool::CreateFreeThreaded", e))?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| Win32Error::from_windows_err("Direct3D11CaptureFramePool::CreateCaptureSession", e))?;

        // Disable the Windows yellow capture border when supported (Windows 11 21H2+).
        if let Err(err) = session.SetIsBorderRequired(false) {
            crate::log_debug!(
                Subsystem::Capture,
                "WGC SetIsBorderRequired(false) not applied: {err}"
            );
        }
        if let Err(err) = session.SetIsCursorCaptureEnabled(capture_cursor) {
            crate::log_debug!(
                Subsystem::Capture,
                "WGC SetIsCursorCaptureEnabled({capture_cursor}) not applied: {err}"
            );
        }

        session
            .StartCapture()
            .map_err(|e| Win32Error::from_windows_err("GraphicsCaptureSession::StartCapture", e))?;

        let staging_ring = create_gpu_copy_ring(
            &device,
            size.Width as u32,
            size.Height as u32,
            hdr_fp16,
        )?;

        Ok(Self {
            device,
            context,
            winrt_device,
            _item: item,
            frame_pool,
            session,
            pixel_format,
            is_hdr_fp16: hdr_fp16,
            pool_size: size,
            staging_ring,
            staging_cursor: 0,
            clock,
        })
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.pool_size.Width.max(1) as u32, self.pool_size.Height.max(1) as u32)
    }

    /// Drains the WGC frame pool and returns the newest available desktop frame copied
    /// GPU-to-GPU into our fixed 3-slot VRAM ring (releasing the WGC pool buffer immediately).
    pub fn poll_latest_frame(&mut self) -> WgcPollOutcome {
        // Drain to newest available frame so WGC never stalls on old queued frames.
        let mut latest_frame = None;
        while let Ok(frame) = self.frame_pool.TryGetNextFrame() {
            latest_frame = Some(frame);
        }

        let Some(frame) = latest_frame else {
            return WgcPollOutcome::NoNewFrame;
        };

        let content_size = match frame.ContentSize() {
            Ok(s) => s,
            Err(e) => {
                let _ = frame.Close();
                return WgcPollOutcome::Error(
                    Win32Error::from_windows_err("Direct3D11CaptureFrame::ContentSize", e).into(),
                );
            }
        };

        if content_size.Width <= 0 || content_size.Height <= 0 {
            let _ = frame.Close();
            return WgcPollOutcome::NoNewFrame;
        }

        if content_size.Width != self.pool_size.Width || content_size.Height != self.pool_size.Height
        {
            let _ = frame.Close();
            if let Err(err) = self.recreate_pool(content_size) {
                return WgcPollOutcome::Error(err);
            }
            return WgcPollOutcome::Resized {
                width: content_size.Width as u32,
                height: content_size.Height as u32,
            };
        }

        let surface = match frame.Surface() {
            Ok(s) => s,
            Err(e) => {
                let _ = frame.Close();
                return WgcPollOutcome::Error(
                    Win32Error::from_windows_err("Direct3D11CaptureFrame::Surface", e).into(),
                );
            }
        };

        let access: IDirect3DDxgiInterfaceAccess = match surface.cast() {
            Ok(a) => a,
            Err(e) => {
                let _ = frame.Close();
                return WgcPollOutcome::Error(
                    Win32Error::from_windows_err("Cast(IDirect3DDxgiInterfaceAccess)", e).into(),
                );
            }
        };

        let src_tex: ID3D11Texture2D = match unsafe { access.GetInterface() } {
            Ok(t) => t,
            Err(e) => {
                let _ = frame.Close();
                return WgcPollOutcome::Error(
                    Win32Error::from_windows_err("IDirect3DDxgiInterfaceAccess::GetInterface", e)
                        .into(),
                );
            }
        };

        // Copy GPU->GPU into our own VRAM ring slot so we can close the WGC frame immediately
        // and keep the last frame valid for CFR duplication on static desktops.
        let dst_tex = self.staging_ring[self.staging_cursor].clone();
        self.staging_cursor = (self.staging_cursor + 1) % self.staging_ring.len();
        unsafe {
            self.context.CopyResource(&dst_tex, &src_tex);
        }

        // Release WGC pool slot promptly.
        let _ = frame.Close();

        let qpc_100ns = self.clock.now_100ns();
        WgcPollOutcome::Frame(CapturedGpuFrame {
            texture: dst_tex,
            width: content_size.Width as u32,
            height: content_size.Height as u32,
            is_hdr_fp16: self.is_hdr_fp16,
            qpc_100ns,
        })
    }

    fn recreate_pool(&mut self, new_size: SizeInt32) -> Result<(), WgcError> {
        self.frame_pool
            .Recreate(
                &self.winrt_device,
                self.pixel_format,
                GPU_FRAME_RING_CAPACITY as i32,
                new_size,
            )
            .map_err(|e| Win32Error::from_windows_err("Direct3D11CaptureFramePool::Recreate", e))?;
        self.staging_ring = create_gpu_copy_ring(
            &self.device,
            new_size.Width as u32,
            new_size.Height as u32,
            self.is_hdr_fp16,
        )?;
        self.staging_cursor = 0;
        self.pool_size = new_size;
        Ok(())
    }
}

impl Drop for WgcMonitorCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

fn create_gpu_copy_ring(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    hdr_fp16: bool,
) -> Result<Vec<ID3D11Texture2D>, WgcError> {
    let format = if hdr_fp16 {
        DXGI_FORMAT_R16G16B16A16_FLOAT
    } else {
        DXGI_FORMAT_B8G8R8A8_UNORM
    };
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width.max(2),
        Height: height.max(2),
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    let mut ring = Vec::with_capacity(GPU_FRAME_RING_CAPACITY);
    for _ in 0..GPU_FRAME_RING_CAPACITY {
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex_opt)) }
            .map_err(|e| Win32Error::from_windows_err("CreateTexture2D(WGC ring)", e))?;
        let tex = tex_opt.ok_or_else(|| {
            Win32Error::custom("CreateTexture2D(WGC ring)", "returned null texture")
        })?;
        ring.push(tex);
    }
    Ok(ring)
}
