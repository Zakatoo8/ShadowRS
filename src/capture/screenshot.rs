//! GPU-to-PNG screenshot saver (`Alt+F1`) powered by native Windows Imaging Component (WIC).
//!
//! Supports both SDR (`BGRA8` / `BGRX8`) and HDR (`R16G16B16A16_FLOAT` scRGB, applying ACES
//! Filmic tonemapping + sRGB encoding so HDR game screenshots never clip to washed-out white).
//! Always writes atomically via `.png.part` -> rename.

use std::fs;
use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA,
    IWICBitmapFrameEncode, IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

use crate::clips::part_path_for;
use crate::platform::com::ComGuard;
use crate::platform::win32::to_wide_null;

#[derive(Debug, Clone)]
pub struct ScreenshotResult {
    pub output_path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub total_bytes: u64,
    pub was_hdr_tonemapped: bool,
}

/// Pure ACES Filmic tone-mapping curve (Narkowicz 2015 fit) mapping linear HDR `[0, +inf)` into `[0, 1]`.
#[inline]
pub fn aces_filmic_tonemap(x: f32) -> f32 {
    if !x.is_finite() || x <= 0.0 {
        return 0.0;
    }
    const A: f32 = 2.51;
    const B: f32 = 0.03;
    const C: f32 = 2.43;
    const D: f32 = 0.59;
    const E: f32 = 0.14;
    ((x * (A * x + B)) / (x * (C * x + D) + E)).clamp(0.0, 1.0)
}

/// Encodes a linear `[0, 1]` light value to sRGB `u8` (`0..=255`).
#[inline]
pub fn linear_to_srgb_u8(linear: f32) -> u8 {
    let c = if linear.is_finite() {
        linear.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let srgb = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Decodes an IEEE 754 binary16 (`f16`) bit pattern into `f32`.
#[inline]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits >> 15) as u32) << 31;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let frac = (bits & 0x03FF) as u32;

    let f32_bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            // Subnormal half-float -> normalize into f32.
            let mut m = frac;
            let mut e = 127 - 14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 0x1F {
        // Inf / NaN
        sign | (0xFF << 23) | (frac << 13)
    } else {
        sign | ((exp + (127 - 15)) << 23) | (frac << 13)
    };
    f32::from_bits(f32_bits)
}

struct MappedTextureGuard<'a> {
    context: &'a ID3D11DeviceContext,
    texture: &'a ID3D11Texture2D,
}

impl Drop for MappedTextureGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            self.context.Unmap(self.texture, 0);
        }
    }
}

/// Copies a VRAM capture texture (`BGRA8`, `BGRX8`, or `R16G16B16A16_FLOAT` scRGB) to CPU staging
/// memory and encodes it atomically as a PNG file via Windows Imaging Component (WIC).
pub fn save_gpu_texture_as_png(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    src_tex: &ID3D11Texture2D,
    output_path: &Path,
) -> Result<ScreenshotResult, String> {
    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src_tex.GetDesc(&mut src_desc) };
    let width = src_desc.Width;
    let height = src_desc.Height;
    if width == 0 || height == 0 {
        return Err("Screenshot source texture has zero dimensions".to_string());
    }

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: src_desc.Format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };

    let mut staging_opt: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging_opt)) }
        .map_err(|e| format!("CreateTexture2D(screenshot staging): {e}"))?;
    let staging = staging_opt.ok_or("CreateTexture2D(screenshot staging) returned null")?;

    unsafe {
        context.CopyResource(&staging, src_tex);
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(|e| format!("ID3D11DeviceContext::Map(screenshot): {e}"))?;
    let _unmap_guard = MappedTextureGuard {
        context,
        texture: &staging,
    };

    if mapped.pData.is_null() {
        return Err("Mapped staging screenshot pointer is null".to_string());
    }

    let row_pitch = mapped.RowPitch as usize;
    let total_src_bytes = row_pitch
        .checked_mul(height as usize)
        .ok_or("Screenshot buffer size overflow")?;
    let src_bytes = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, total_src_bytes) };

    let dst_stride = (width as usize) * 4;
    let mut bgra = vec![0u8; dst_stride * (height as usize)];
    let mut was_hdr_tonemapped = false;

    if src_desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM || src_desc.Format == DXGI_FORMAT_B8G8R8X8_UNORM
    {
        for y in 0..height as usize {
            let src_row = &src_bytes[y * row_pitch..y * row_pitch + dst_stride];
            let dst_row = &mut bgra[y * dst_stride..(y + 1) * dst_stride];
            dst_row.copy_from_slice(src_row);
            // Force opaque alpha so PNG screenshots never appear transparent in viewers.
            for px in dst_row.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        }
    } else if src_desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
        was_hdr_tonemapped = true;
        let src_row_bytes = (width as usize) * 8;
        for y in 0..height as usize {
            let src_row = &src_bytes[y * row_pitch..y * row_pitch + src_row_bytes];
            let dst_row = &mut bgra[y * dst_stride..(y + 1) * dst_stride];
            for x in 0..width as usize {
                let s = x * 8;
                let r_lin = f16_to_f32(u16::from_le_bytes([src_row[s], src_row[s + 1]]));
                let g_lin = f16_to_f32(u16::from_le_bytes([src_row[s + 2], src_row[s + 3]]));
                let b_lin = f16_to_f32(u16::from_le_bytes([src_row[s + 4], src_row[s + 5]]));

                // scRGB 1.0 = 80 nits SDR white; apply gentle exposure + ACES Filmic -> sRGB.
                let r_tm = aces_filmic_tonemap(r_lin * 0.6);
                let g_tm = aces_filmic_tonemap(g_lin * 0.6);
                let b_tm = aces_filmic_tonemap(b_lin * 0.6);

                let d = x * 4;
                dst_row[d] = linear_to_srgb_u8(b_tm);
                dst_row[d + 1] = linear_to_srgb_u8(g_tm);
                dst_row[d + 2] = linear_to_srgb_u8(r_tm);
                dst_row[d + 3] = 255;
            }
        }
    } else {
        return Err(format!(
            "Unsupported screenshot source DXGI_FORMAT: {:?}",
            src_desc.Format
        ));
    }

    drop(_unmap_guard);

    let total_bytes = write_bgra_png_atomic(&bgra, width, height, output_path)?;
    Ok(ScreenshotResult {
        output_path: output_path.to_path_buf(),
        width,
        height,
        total_bytes,
        was_hdr_tonemapped,
    })
}

/// Encodes a tight `width x height` 32-bpp BGRA buffer to PNG via Windows Imaging Component (WIC)
/// using `.png.part` -> atomic rename so half-written screenshots never pollute the clips folder.
pub fn write_bgra_png_atomic(
    bgra: &[u8],
    width: u32,
    height: u32,
    output_path: &Path,
) -> Result<u64, String> {
    let stride = width
        .checked_mul(4)
        .ok_or("PNG stride overflow")?;
    let expected = (stride as usize)
        .checked_mul(height as usize)
        .ok_or("PNG buffer size overflow")?;
    if bgra.len() < expected || width == 0 || height == 0 {
        return Err(format!(
            "Invalid BGRA buffer for PNG ({} bytes, expected >= {expected} for {width}x{height})",
            bgra.len()
        ));
    }

    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create screenshot directory: {e}"))?;
    }

    let part_path = part_path_for(output_path);
    let _com = ComGuard::attach_existing_or_mta().map_err(|e| e.to_string())?;

    let write_res: Result<(), String> = (|| {
        let factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| format!("CoCreateInstance(WICImagingFactory): {e}"))?;

        let stream = unsafe { factory.CreateStream() }
            .map_err(|e| format!("IWICImagingFactory::CreateStream: {e}"))?;
        let part_w = to_wide_null(&part_path.to_string_lossy());
        unsafe { stream.InitializeFromFilename(PCWSTR(part_w.as_ptr()), GENERIC_WRITE.0) }
            .map_err(|e| format!("IWICStream::InitializeFromFilename: {e}"))?;

        let encoder = unsafe { factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()) }
            .map_err(|e| format!("IWICImagingFactory::CreateEncoder(PNG): {e}"))?;
        unsafe { encoder.Initialize(&stream, WICBitmapEncoderNoCache) }
            .map_err(|e| format!("IWICBitmapEncoder::Initialize: {e}"))?;

        let mut frame_opt: Option<IWICBitmapFrameEncode> = None;
        unsafe { encoder.CreateNewFrame(&mut frame_opt, std::ptr::null_mut()) }
            .map_err(|e| format!("IWICBitmapEncoder::CreateNewFrame: {e}"))?;
        let frame = frame_opt.ok_or("CreateNewFrame returned null")?;

        unsafe { frame.Initialize(None) }
            .map_err(|e| format!("IWICBitmapFrameEncode::Initialize: {e}"))?;
        unsafe { frame.SetSize(width, height) }
            .map_err(|e| format!("IWICBitmapFrameEncode::SetSize: {e}"))?;

        let mut pixel_fmt = GUID_WICPixelFormat32bppBGRA;
        unsafe { frame.SetPixelFormat(&mut pixel_fmt) }
            .map_err(|e| format!("IWICBitmapFrameEncode::SetPixelFormat: {e}"))?;
        unsafe { frame.WritePixels(height, stride, &bgra[..expected]) }
            .map_err(|e| format!("IWICBitmapFrameEncode::WritePixels: {e}"))?;
        unsafe { frame.Commit() }.map_err(|e| format!("IWICBitmapFrameEncode::Commit: {e}"))?;
        unsafe { encoder.Commit() }.map_err(|e| format!("IWICBitmapEncoder::Commit: {e}"))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }

    fs::rename(&part_path, output_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        format!("Failed to finalize PNG '{}': {e}", output_path.display())
    })?;

    let size = fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);
    Ok(size)
}

/// Captures a single screenshot on demand when Instant Replay is turned off, using a short-lived
/// WGC monitor session (with HDR10 ACES tonemapping support) on a multithread-protected D3D11 device.
pub fn capture_desktop_screenshot_on_demand(
    monitor_device_name: Option<&str>,
    capture_cursor: bool,
    clock: crate::clock::QpcClock,
    output_path: &Path,
) -> Result<ScreenshotResult, String> {
    use std::time::{Duration, Instant};

    use crate::capture::wgc::{WgcMonitorCapture, WgcPollOutcome};
    use crate::capture::{create_shared_d3d11_device, resolve_monitor};

    let _com = ComGuard::attach_existing_or_mta().map_err(|e| e.to_string())?;
    let monitor = resolve_monitor(monitor_device_name);
    let adapter_idx = monitor.as_ref().map(|m| m.adapter_index).unwrap_or(0);
    let hmon = monitor.as_ref().map(|m| m.hmonitor());
    let is_hdr = monitor.as_ref().is_some_and(|m| m.is_hdr);

    let d3d = create_shared_d3d11_device(Some(adapter_idx))
        .or_else(|_| create_shared_d3d11_device(Some(0)))
        .or_else(|_| create_shared_d3d11_device(None))
        .map_err(|e| format!("Не удалось инициализировать D3D11 для снимка: {e}"))?;

    let mut wgc = WgcMonitorCapture::start_for_monitor(
        d3d.device.clone(),
        d3d.context.clone(),
        hmon,
        capture_cursor,
        is_hdr,
        clock,
    )
    .map_err(|e| format!("Не удалось захватить экран для снимка: {e}"))?;

    let deadline = Instant::now() + Duration::from_millis(800);
    while Instant::now() < deadline {
        match wgc.poll_latest_frame() {
            WgcPollOutcome::Frame(frame) => {
                return save_gpu_texture_as_png(
                    &d3d.device,
                    &d3d.context,
                    &frame.texture,
                    output_path,
                );
            }
            WgcPollOutcome::NoNewFrame | WgcPollOutcome::Resized { .. } => {
                std::thread::sleep(Duration::from_millis(12));
            }
            WgcPollOutcome::Error(err) => {
                return Err(format!("Ошибка захвата кадра для снимка: {err}"));
            }
        }
    }

    Err("Не удалось получить кадр экрана за отведённое время".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aces_tonemap_is_monotonic_bounded_and_handles_edge_values() {
        assert_eq!(aces_filmic_tonemap(0.0), 0.0);
        assert_eq!(aces_filmic_tonemap(-1.0), 0.0);
        assert_eq!(aces_filmic_tonemap(f32::NAN), 0.0);

        let v1 = aces_filmic_tonemap(0.18);
        let v2 = aces_filmic_tonemap(1.0);
        let v3 = aces_filmic_tonemap(10.0);
        assert!(v1 > 0.0 && v1 < v2 && v2 < v3 && v3 <= 1.0);
    }

    #[test]
    fn f16_decoder_matches_ieee754_reference_values() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert!((f16_to_f32(0x3C00) - 1.0).abs() < 1e-6);
        assert!((f16_to_f32(0x4000) - 2.0).abs() < 1e-6);
        assert!((f16_to_f32(0xBC00) - (-1.0)).abs() < 1e-6);
        assert!((f16_to_f32(0x3800) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn wic_png_encoder_writes_valid_png_signature_and_dimensions() {
        let dir = std::env::temp_dir().join(format!("shadowrs_png_test_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test_shot.png");

        let w = 64u32;
        let h = 32u32;
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                bgra[off] = (x * 4) as u8;
                bgra[off + 1] = (y * 8) as u8;
                bgra[off + 2] = 200;
                bgra[off + 3] = 255;
            }
        }

        let size = write_bgra_png_atomic(&bgra, w, h, &path).expect("WIC PNG encode");
        assert!(size > 64);
        assert!(!part_path_for(&path).exists());

        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[0..8], b"\x89PNG\r\n\x1a\n");
        // IHDR width & height live at bytes 16..24 (big-endian).
        assert_eq!(u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]), w);
        assert_eq!(u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]), h);

        let _ = fs::remove_dir_all(&dir);
    }
}
