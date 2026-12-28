//! Hardware GPU-only color conversion:
//! - SDR (`BGRA8 -> NV12`): D3D11 Video Processor (`ID3D11VideoContext::VideoProcessorBlt`)
//! - HDR10 (`R16G16B16A16_FLOAT` scRGB -> `P010` BT.2020 + PQ ST.2084): HLSL Compute Shader (`cs_5_0`)
//!   writing directly into `P010` Y (`R16_UNORM`) and UV (`R16G16_UNORM`) UAV planes in VRAM,
//!   with automatic fallback to D3D11 Video Processor if the GPU does not allow P010 UAV binding.

use windows::core::{Interface, PCSTR};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_SRV_DIMENSION_TEXTURE2D};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11ComputeShader, ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11UnorderedAccessView, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS, D3D11_BUFFER_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA,
    D3D11_TEX2D_SRV, D3D11_TEX2D_UAV, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_UAV_DIMENSION_TEXTURE2D, D3D11_UNORDERED_ACCESS_VIEW_DESC,
    D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT, D3D11_USAGE_IMMUTABLE,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16_UNORM, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};

use crate::logging::Subsystem;
use crate::platform::win32::Win32Error;

const OUTPUT_RING_SLOTS: usize = 3;
const INPUT_VIEW_CACHE_CAP: usize = 8;

/// HLSL cs_5_0 compute shader converting scRGB linear FP16 (`1.0 = 80 nits`, BT.709 primaries)
/// directly to limited-range 10-bit `P010` (BT.2020 NCL + SMPTE ST.2084 PQ) in 2x2 pixel blocks.
const SCRGB_TO_P010_HLSL: &str = r#"
cbuffer Params : register(b0) {
    uint u_width;
    uint u_height;
    uint _pad0;
    uint _pad1;
};

Texture2D<float4>   src_scrgb : register(t0);
RWTexture2D<float>  dst_y     : register(u0);
RWTexture2D<float2> dst_uv    : register(u1);

float3 scrgb_to_pq_bt2020(float3 scrgb) {
    // scRGB 1.0 = 80 nits; normalize to 10,000 nits reference peak.
    float3 lin709 = max(scrgb, 0.0) * (80.0 / 10000.0);

    // ITU-R BT.709 linear -> BT.2020 linear matrix.
    float3 lin2020;
    lin2020.r = dot(lin709, float3(0.6274040, 0.3292820, 0.0433136));
    lin2020.g = dot(lin709, float3(0.0690970, 0.9195400, 0.0113612));
    lin2020.b = dot(lin709, float3(0.0163916, 0.0880132, 0.8955950));
    lin2020 = clamp(lin2020, 0.0, 1.0);

    // SMPTE ST.2084 PQ OETF.
    const float m1 = 2610.0 / 16384.0;
    const float m2 = (2523.0 / 4096.0) * 128.0;
    const float c1 = 3424.0 / 4096.0;
    const float c2 = (2413.0 / 4096.0) * 32.0;
    const float c3 = (2392.0 / 4096.0) * 32.0;

    float3 ym = pow(lin2020, m1);
    return pow((c1 + c2 * ym) / (1.0 + c3 * ym), m2);
}

float3 rgb2020_to_ycbcr(float3 rgb) {
    const float Kr = 0.2627;
    const float Kg = 0.6780;
    const float Kb = 0.0593;
    float y  = Kr * rgb.r + Kg * rgb.g + Kb * rgb.b;
    float cb = (rgb.b - y) / (2.0 * (1.0 - Kb));
    float cr = (rgb.r - y) / (2.0 * (1.0 - Kr));
    return float3(y, cb, cr);
}

float pack_10bit_y_unorm(float y) {
    float q = round(clamp(64.0 + 876.0 * y, 64.0, 940.0));
    return (q * 64.0) / 65535.0;
}

float pack_10bit_c_unorm(float c) {
    float q = round(clamp(512.0 + 896.0 * c, 64.0, 960.0));
    return (q * 64.0) / 65535.0;
}

[numthreads(8, 8, 1)]
void cs_main(uint3 tid : SV_DispatchThreadID) {
    uint x = tid.x * 2;
    uint y = tid.y * 2;
    if (x + 1 >= u_width || y + 1 >= u_height) {
        return;
    }

    float3 yuv00 = rgb2020_to_ycbcr(scrgb_to_pq_bt2020(src_scrgb.Load(int3(x,     y,     0)).rgb));
    float3 yuv10 = rgb2020_to_ycbcr(scrgb_to_pq_bt2020(src_scrgb.Load(int3(x + 1, y,     0)).rgb));
    float3 yuv01 = rgb2020_to_ycbcr(scrgb_to_pq_bt2020(src_scrgb.Load(int3(x,     y + 1, 0)).rgb));
    float3 yuv11 = rgb2020_to_ycbcr(scrgb_to_pq_bt2020(src_scrgb.Load(int3(x + 1, y + 1, 0)).rgb));

    dst_y[uint2(x,     y    )] = pack_10bit_y_unorm(yuv00.x);
    dst_y[uint2(x + 1, y    )] = pack_10bit_y_unorm(yuv10.x);
    dst_y[uint2(x,     y + 1)] = pack_10bit_y_unorm(yuv01.x);
    dst_y[uint2(x + 1, y + 1)] = pack_10bit_y_unorm(yuv11.x);

    float avg_cb = 0.25 * (yuv00.y + yuv10.y + yuv01.y + yuv11.y);
    float avg_cr = 0.25 * (yuv00.z + yuv10.z + yuv01.z + yuv11.z);
    dst_uv[tid.xy] = float2(pack_10bit_c_unorm(avg_cb), pack_10bit_c_unorm(avg_cr));
}
"#;

/// Aligns a video frame dimension down to the nearest even pixel count >= 2 (required by NV12/P010
/// 4:2:0 subsampling and hardware encoders).
#[inline]
pub const fn align_even_dim(dim: u32) -> u32 {
    let even = dim & !1;
    if even < 2 { 2 } else { even }
}

/// Pure reference CPU implementation of the scRGB linear (`1.0 = 80 nits`) -> limited-range 10-bit
/// BT.2020 ST.2084 PQ `(Y, Cb, Cr)` conversion (values in `64..=960`), matching `SCRGB_TO_P010_HLSL`.
pub fn scrgb_linear_to_pq_bt2020_10bit(r: f32, g: f32, b: f32) -> (u16, u16, u16) {
    let r709 = if r.is_finite() { r.max(0.0) } else { 0.0 } * (80.0 / 10_000.0);
    let g709 = if g.is_finite() { g.max(0.0) } else { 0.0 } * (80.0 / 10_000.0);
    let b709 = if b.is_finite() { b.max(0.0) } else { 0.0 } * (80.0 / 10_000.0);

    let r2020 = (0.627_404 * r709 + 0.329_282 * g709 + 0.043_313_6 * b709).clamp(0.0, 1.0);
    let g2020 = (0.069_097_0 * r709 + 0.919_54 * g709 + 0.011_361_2 * b709).clamp(0.0, 1.0);
    let b2020 = (0.016_391_6 * r709 + 0.088_013_2 * g709 + 0.895_595 * b709).clamp(0.0, 1.0);

    let pq = |v: f32| -> f32 {
        const M1: f32 = 2610.0 / 16384.0;
        const M2: f32 = (2523.0 / 4096.0) * 128.0;
        const C1: f32 = 3424.0 / 4096.0;
        const C2: f32 = (2413.0 / 4096.0) * 32.0;
        const C3: f32 = (2392.0 / 4096.0) * 32.0;
        let ym = v.powf(M1);
        ((C1 + C2 * ym) / (1.0 + C3 * ym)).powf(M2)
    };

    let pr = pq(r2020);
    let pg = pq(g2020);
    let pb = pq(b2020);

    const KR: f32 = 0.2627;
    const KG: f32 = 0.6780;
    const KB: f32 = 0.0593;

    let y = KR * pr + KG * pg + KB * pb;
    let cb = (pb - y) / (2.0 * (1.0 - KB));
    let cr = (pr - y) / (2.0 * (1.0 - KR));

    let y10 = (64.0 + 876.0 * y).round().clamp(64.0, 940.0) as u16;
    let cb10 = (512.0 + 896.0 * cb).round().clamp(64.0, 960.0) as u16;
    let cr10 = (512.0 + 896.0 * cr).round().clamp(64.0, 960.0) as u16;
    (y10, cb10, cr10)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HdrCsParams {
    width: u32,
    height: u32,
    _pad0: u32,
    _pad1: u32,
}

struct HdrComputeBackend {
    shader: ID3D11ComputeShader,
    params_cb: ID3D11Buffer,
    input_tex: ID3D11Texture2D,
    input_srv: ID3D11ShaderResourceView,
    cached_input_srvs: Vec<(usize, ID3D11Texture2D, ID3D11ShaderResourceView)>,
    output_ring: Vec<(ID3D11Texture2D, ID3D11UnorderedAccessView, ID3D11UnorderedAccessView)>,
}

struct VideoProcessorBackend {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input_tex: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    cached_input_views: Vec<(usize, ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    output_ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
}

enum ConverterBackend {
    VideoProcessor(VideoProcessorBackend),
    HdrCompute(HdrComputeBackend),
}

/// GPU-only `BGRA/FP16 -> NV12/P010` converter (D3D11 Video Processor for SDR, HLSL Compute
/// Shader scRGB -> BT.2020 PQ P010 for HDR10).
pub struct D3D11VideoConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    backend: ConverterBackend,
    input_width: u32,
    input_height: u32,
    output_width: u32,
    output_height: u32,
    output_format: DXGI_FORMAT,
    cursor: usize,
}

impl D3D11VideoConverter {
    /// Creates a GPU converter mapping `input_width x input_height` BGRA8 -> NV12 (`output_p010 = false`)
    /// or scRGB FP16 -> BT.2020 PQ P010 (`output_p010 = true`).
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        input_width: u32,
        input_height: u32,
        output_p010: bool,
        fps: u32,
    ) -> Result<Self, Win32Error> {
        let out_w = align_even_dim(input_width.max(2));
        let out_h = align_even_dim(input_height.max(2));
        Self::new_scaled(
            device,
            context,
            input_width,
            input_height,
            out_w,
            out_h,
            output_p010,
            fps,
        )
    }

    /// Creates a GPU converter with independent hardware-scaled output dimensions (e.g. 1440p -> 1080p
    /// for 10 MB Discord exports via `ID3D11VideoProcessor`).
    #[allow(clippy::too_many_arguments)]
    pub fn new_scaled(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        output_p010: bool,
        fps: u32,
    ) -> Result<Self, Win32Error> {
        let in_w = input_width.max(2);
        let in_h = input_height.max(2);
        let out_w = align_even_dim(output_width.max(2));
        let out_h = align_even_dim(output_height.max(2));
        let output_format = if output_p010 {
            DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        };

        if output_p010 && in_w == out_w && in_h == out_h {
            match create_hdr_compute_backend(&device, in_w, in_h, out_w, out_h) {
                Ok(hdr_cs) => {
                    crate::log_info!(
                        Subsystem::Encoder,
                        "Initialized HDR10 scRGB->P010 compute shader ({in_w}x{in_h} -> {out_w}x{out_h} BT.2020 PQ)"
                    );
                    return Ok(Self {
                        device,
                        context,
                        backend: ConverterBackend::HdrCompute(hdr_cs),
                        input_width: in_w,
                        input_height: in_h,
                        output_width: out_w,
                        output_height: out_h,
                        output_format,
                        cursor: 0,
                    });
                }
                Err(err) => {
                    crate::log_warn!(
                        Subsystem::Encoder,
                        "HDR10 P010 compute shader unavailable ({err}); falling back to D3D11 Video Processor"
                    );
                }
            }
        }

        let vp = create_video_processor_backend(
            &device,
            &context,
            in_w,
            in_h,
            out_w,
            out_h,
            output_p010,
            fps,
        )?;
        Ok(Self {
            device,
            context,
            backend: ConverterBackend::VideoProcessor(vp),
            input_width: in_w,
            input_height: in_h,
            output_width: out_w,
            output_height: out_h,
            output_format,
            cursor: 0,
        })
    }

    pub fn input_dimensions(&self) -> (u32, u32) {
        (self.input_width, self.input_height)
    }

    pub fn output_dimensions(&self) -> (u32, u32) {
        (self.output_width, self.output_height)
    }

    pub fn output_format(&self) -> DXGI_FORMAT {
        self.output_format
    }

    pub fn is_compute_hdr(&self) -> bool {
        matches!(self.backend, ConverterBackend::HdrCompute(_))
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// Converts an input `BGRA8`/`FP16` GPU texture directly into the next VRAM `NV12`/`P010`
    /// ring texture with zero CPU copies and zero intermediate VRAM `CopyResource` whenever
    /// `src_tex` supports direct SRV/VPIV binding (which WGC/DXGI capture rings always do).
    pub fn convert(&mut self, src_tex: &ID3D11Texture2D) -> Result<ID3D11Texture2D, Win32Error> {
        let slot = self.cursor;
        self.cursor = (self.cursor + 1) % OUTPUT_RING_SLOTS;
        let src_key = src_tex.as_raw() as usize;

        match &mut self.backend {
            ConverterBackend::HdrCompute(cs) => {
                let active_srv = if let Some((_, _, srv)) =
                    cs.cached_input_srvs.iter().find(|(k, _, _)| *k == src_key)
                {
                    srv.clone()
                } else {
                    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
                        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_SRV {
                                MostDetailedMip: 0,
                                MipLevels: 1,
                            },
                        },
                    };
                    let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
                    let direct_ok = unsafe {
                        self.device
                            .CreateShaderResourceView(src_tex, Some(&srv_desc), Some(&mut srv_opt))
                    }
                    .is_ok();
                    if let (true, Some(srv)) = (direct_ok, srv_opt) {
                        if cs.cached_input_srvs.len() >= INPUT_VIEW_CACHE_CAP {
                            cs.cached_input_srvs.remove(0);
                        }
                        cs.cached_input_srvs
                            .push((src_key, src_tex.clone(), srv.clone()));
                        srv
                    } else {
                        unsafe {
                            self.context.CopyResource(&cs.input_tex, src_tex);
                        }
                        cs.input_srv.clone()
                    }
                };
                let (ref out_tex, ref y_uav, ref uv_uav) = cs.output_ring[slot];
                let groups_x = (self.output_width / 2).div_ceil(8);
                let groups_y = (self.output_height / 2).div_ceil(8);
                unsafe {
                    self.context.CSSetShader(&cs.shader, None);
                    self.context
                        .CSSetConstantBuffers(0, Some(&[Some(cs.params_cb.clone())]));
                    self.context
                        .CSSetShaderResources(0, Some(&[Some(active_srv)]));
                    self.context.CSSetUnorderedAccessViews(
                        0,
                        2,
                        Some([Some(y_uav.clone()), Some(uv_uav.clone())].as_ptr()),
                        None,
                    );
                    self.context.Dispatch(groups_x, groups_y, 1);

                    // Unbind SRV/UAV immediately so NVENC can read the P010 surface without hazards.
                    self.context.CSSetShaderResources(0, Some(&[None]));
                    self.context.CSSetUnorderedAccessViews(
                        0,
                        2,
                        Some([None, None].as_ptr()),
                        None,
                    );
                }
                Ok(out_tex.clone())
            }
            ConverterBackend::VideoProcessor(vp) => {
                let active_input_view = if let Some((_, _, view)) =
                    vp.cached_input_views.iter().find(|(k, _, _)| *k == src_key)
                {
                    view.clone()
                } else {
                    let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        FourCC: 0,
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_VPIV {
                                MipSlice: 0,
                                ArraySlice: 0,
                            },
                        },
                    };
                    let mut vpiv_opt: Option<ID3D11VideoProcessorInputView> = None;
                    let direct_ok = unsafe {
                        vp.video_device.CreateVideoProcessorInputView(
                            src_tex,
                            &vp.enumerator,
                            &vpiv_desc,
                            Some(&mut vpiv_opt),
                        )
                    }
                    .is_ok();
                    if let (true, Some(view)) = (direct_ok, vpiv_opt) {
                        if vp.cached_input_views.len() >= INPUT_VIEW_CACHE_CAP {
                            vp.cached_input_views.remove(0);
                        }
                        vp.cached_input_views
                            .push((src_key, src_tex.clone(), view.clone()));
                        view
                    } else {
                        unsafe {
                            self.context.CopyResource(&vp.input_tex, src_tex);
                        }
                        vp.input_view.clone()
                    }
                };
                let (ref out_tex, ref out_view) = vp.output_ring[slot];
                let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    OutputIndex: 0,
                    InputFrameOrField: 0,
                    PastFrames: 0,
                    FutureFrames: 0,
                    ppPastSurfaces: std::ptr::null_mut(),
                    pInputSurface: std::mem::ManuallyDrop::new(Some(active_input_view)),
                    ppFutureSurfaces: std::ptr::null_mut(),
                    ppPastSurfacesRight: std::ptr::null_mut(),
                    pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                    ppFutureSurfacesRight: std::ptr::null_mut(),
                };

                let streams = [stream];
                let blt_res = unsafe {
                    vp.video_context
                        .VideoProcessorBlt(&vp.processor, out_view, 0, &streams)
                };

                let mut owned_streams = streams;
                unsafe {
                    std::mem::ManuallyDrop::drop(&mut owned_streams[0].pInputSurface);
                    std::mem::ManuallyDrop::drop(&mut owned_streams[0].pInputSurfaceRight);
                }

                blt_res.map_err(|e| {
                    Win32Error::from_windows_err("ID3D11VideoContext::VideoProcessorBlt", e)
                })?;

                Ok(out_tex.clone())
            }
        }
    }
}

fn create_hdr_compute_backend(
    device: &ID3D11Device,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
) -> Result<HdrComputeBackend, Win32Error> {
    let mut code_blob: Option<ID3DBlob> = None;
    let mut err_blob: Option<ID3DBlob> = None;
    let hr = unsafe {
        D3DCompile(
            SCRGB_TO_P010_HLSL.as_ptr().cast(),
            SCRGB_TO_P010_HLSL.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(c"cs_main".as_ptr().cast()),
            PCSTR(c"cs_5_0".as_ptr().cast()),
            0,
            0,
            &mut code_blob,
            Some(&mut err_blob),
        )
    };
    if let Err(e) = hr {
        let msg = err_blob
            .as_ref()
            .map(|b| unsafe {
                let ptr = b.GetBufferPointer() as *const u8;
                let len = b.GetBufferSize();
                String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned()
            })
            .unwrap_or_else(|| e.to_string());
        return Err(Win32Error::custom("D3DCompile(HDR cs_5_0)", msg));
    }
    let blob = code_blob.ok_or_else(|| Win32Error::custom("D3DCompile(HDR)", "null blob"))?;
    let bytecode = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    };

    let mut shader_opt: Option<ID3D11ComputeShader> = None;
    unsafe { device.CreateComputeShader(bytecode, None, Some(&mut shader_opt)) }
        .map_err(|e| Win32Error::from_windows_err("CreateComputeShader(HDR)", e))?;
    let shader =
        shader_opt.ok_or_else(|| Win32Error::custom("CreateComputeShader(HDR)", "null"))?;

    let params = HdrCsParams {
        width: out_w,
        height: out_h,
        _pad0: 0,
        _pad1: 0,
    };
    let cb_desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<HdrCsParams>() as u32,
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let cb_init = D3D11_SUBRESOURCE_DATA {
        pSysMem: (&params as *const HdrCsParams).cast(),
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };
    let mut cb_opt: Option<ID3D11Buffer> = None;
    unsafe { device.CreateBuffer(&cb_desc, Some(&cb_init), Some(&mut cb_opt)) }
        .map_err(|e| Win32Error::from_windows_err("CreateBuffer(HDR CB)", e))?;
    let params_cb = cb_opt.ok_or_else(|| Win32Error::custom("CreateBuffer(HDR CB)", "null"))?;

    let in_desc = D3D11_TEXTURE2D_DESC {
        Width: in_w,
        Height: in_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut in_tex_opt: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&in_desc, None, Some(&mut in_tex_opt)) }
        .map_err(|e| Win32Error::from_windows_err("CreateTexture2D(HDR FP16 in)", e))?;
    let input_tex =
        in_tex_opt.ok_or_else(|| Win32Error::custom("CreateTexture2D(HDR FP16 in)", "null"))?;

    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
    unsafe { device.CreateShaderResourceView(&input_tex, Some(&srv_desc), Some(&mut srv_opt)) }
        .map_err(|e| Win32Error::from_windows_err("CreateShaderResourceView(HDR FP16)", e))?;
    let input_srv =
        srv_opt.ok_or_else(|| Win32Error::custom("CreateShaderResourceView(HDR FP16)", "null"))?;

    let mut output_ring = Vec::with_capacity(OUTPUT_RING_SLOTS);
    for _ in 0..OUTPUT_RING_SLOTS {
        let p010_desc = D3D11_TEXTURE2D_DESC {
            Width: out_w,
            Height: out_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_P010,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_UNORDERED_ACCESS
                | D3D11_BIND_SHADER_RESOURCE
                | D3D11_BIND_RENDER_TARGET)
                .0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&p010_desc, None, Some(&mut tex_opt)) }
            .map_err(|e| Win32Error::from_windows_err("CreateTexture2D(P010 UAV)", e))?;
        let tex =
            tex_opt.ok_or_else(|| Win32Error::custom("CreateTexture2D(P010 UAV)", "null"))?;

        let y_uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R16_UNORM,
            ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
            },
        };
        let mut y_uav_opt: Option<ID3D11UnorderedAccessView> = None;
        unsafe { device.CreateUnorderedAccessView(&tex, Some(&y_uav_desc), Some(&mut y_uav_opt)) }
            .map_err(|e| Win32Error::from_windows_err("CreateUnorderedAccessView(P010 Y)", e))?;
        let y_uav = y_uav_opt
            .ok_or_else(|| Win32Error::custom("CreateUnorderedAccessView(P010 Y)", "null"))?;

        let uv_uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R16G16_UNORM,
            ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
            },
        };
        let mut uv_uav_opt: Option<ID3D11UnorderedAccessView> = None;
        unsafe { device.CreateUnorderedAccessView(&tex, Some(&uv_uav_desc), Some(&mut uv_uav_opt)) }
            .map_err(|e| Win32Error::from_windows_err("CreateUnorderedAccessView(P010 UV)", e))?;
        let uv_uav = uv_uav_opt
            .ok_or_else(|| Win32Error::custom("CreateUnorderedAccessView(P010 UV)", "null"))?;

        output_ring.push((tex, y_uav, uv_uav));
    }

    Ok(HdrComputeBackend {
        shader,
        params_cb,
        input_tex,
        input_srv,
        cached_input_srvs: Vec::with_capacity(INPUT_VIEW_CACHE_CAP),
        output_ring,
    })
}

#[allow(clippy::too_many_arguments)]
fn create_video_processor_backend(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    output_p010: bool,
    fps: u32,
) -> Result<VideoProcessorBackend, Win32Error> {
    let video_device: ID3D11VideoDevice = device
        .cast()
        .map_err(|e| Win32Error::from_windows_err("QueryInterface(ID3D11VideoDevice)", e))?;
    let video_context: ID3D11VideoContext = context
        .cast()
        .map_err(|e| Win32Error::from_windows_err("QueryInterface(ID3D11VideoContext)", e))?;

    let input_format = if output_p010 {
        DXGI_FORMAT_R16G16B16A16_FLOAT
    } else {
        DXGI_FORMAT_B8G8R8A8_UNORM
    };
    let output_format = if output_p010 {
        DXGI_FORMAT_P010
    } else {
        DXGI_FORMAT_NV12
    };

    let rate = DXGI_RATIONAL {
        Numerator: fps.max(1),
        Denominator: 1,
    };
    let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: rate,
        InputWidth: in_w,
        InputHeight: in_h,
        OutputFrameRate: rate,
        OutputWidth: out_w,
        OutputHeight: out_h,
        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    };

    let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) }
        .map_err(|e| Win32Error::from_windows_err("CreateVideoProcessorEnumerator", e))?;
    let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
        .map_err(|e| Win32Error::from_windows_err("CreateVideoProcessor", e))?;

    let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 };
    let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        _bitfield: (1 << 2) | (1 << 4),
    };
    unsafe {
        video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
        video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
    }

    let in_tex_desc = D3D11_TEXTURE2D_DESC {
        Width: in_w,
        Height: in_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: input_format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut in_tex_opt: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&in_tex_desc, None, Some(&mut in_tex_opt)) }
        .map_err(|e| Win32Error::from_windows_err("CreateTexture2D(VP input)", e))?;
    let input_tex = in_tex_opt
        .ok_or_else(|| Win32Error::custom("CreateTexture2D(VP input)", "returned null"))?;

    let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
        FourCC: 0,
        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPIV {
                MipSlice: 0,
                ArraySlice: 0,
            },
        },
    };
    let mut vpiv_opt: Option<ID3D11VideoProcessorInputView> = None;
    unsafe {
        video_device.CreateVideoProcessorInputView(
            &input_tex,
            &enumerator,
            &vpiv_desc,
            Some(&mut vpiv_opt),
        )
    }
    .map_err(|e| Win32Error::from_windows_err("CreateVideoProcessorInputView", e))?;
    let input_view = vpiv_opt
        .ok_or_else(|| Win32Error::custom("CreateVideoProcessorInputView", "returned null"))?;

    let mut output_ring = Vec::with_capacity(OUTPUT_RING_SLOTS);
    for _ in 0..OUTPUT_RING_SLOTS {
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: out_w,
            Height: out_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: output_format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&tex_desc, None, Some(&mut tex_opt)) }
            .map_err(|e| Win32Error::from_windows_err("CreateTexture2D(NV12/P010)", e))?;
        let tex = tex_opt.ok_or_else(|| {
            Win32Error::custom("CreateTexture2D(NV12/P010)", "returned null texture")
        })?;

        let vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut vpov_opt: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            video_device.CreateVideoProcessorOutputView(
                &tex,
                &enumerator,
                &vpov_desc,
                Some(&mut vpov_opt),
            )
        }
        .map_err(|e| Win32Error::from_windows_err("CreateVideoProcessorOutputView", e))?;
        let vpov = vpov_opt
            .ok_or_else(|| Win32Error::custom("CreateVideoProcessorOutputView", "returned null"))?;

        output_ring.push((tex, vpov));
    }

    Ok(VideoProcessorBackend {
        video_device,
        video_context,
        enumerator,
        processor,
        input_tex,
        input_view,
        cached_input_views: Vec::with_capacity(INPUT_VIEW_CACHE_CAP),
        output_ring,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::create_shared_d3d11_device;

    #[test]
    fn align_even_dim_produces_valid_even_dimensions() {
        assert_eq!(align_even_dim(1920), 1920);
        assert_eq!(align_even_dim(2560), 2560);
        assert_eq!(align_even_dim(1365), 1364);
        assert_eq!(align_even_dim(1), 2);
        assert_eq!(align_even_dim(0), 2);
    }

    #[test]
    fn scrgb_to_pq_bt2020_reference_hits_exact_black_white_and_peak() {
        // Black (0 nits) -> limited-range 10-bit Y=64, neutral chroma 512.
        let (y0, cb0, cr0) = scrgb_linear_to_pq_bt2020_10bit(0.0, 0.0, 0.0);
        assert_eq!((y0, cb0, cr0), (64, 512, 512));

        // 80 nits SDR white (scRGB = 1.0) -> PQ ~0.485 -> Y ~489, neutral chroma 512.
        let (y80, cb80, cr80) = scrgb_linear_to_pq_bt2020_10bit(1.0, 1.0, 1.0);
        assert!((475..=505).contains(&y80), "expected ~489, got {y80}");
        assert_eq!((cb80, cr80), (512, 512));

        // 10,000 nits peak white (scRGB = 125.0) -> Y=940, neutral chroma 512.
        let (y_peak, cb_peak, cr_peak) = scrgb_linear_to_pq_bt2020_10bit(125.0, 125.0, 125.0);
        assert_eq!((y_peak, cb_peak, cr_peak), (940, 512, 512));
    }

    #[test]
    fn hdr10_compute_converter_runs_on_d3d11_gpu() {
        let Ok(d3d) = create_shared_d3d11_device(Some(0)).or_else(|_| create_shared_d3d11_device(None))
        else {
            return;
        };
        let mut conv = D3D11VideoConverter::new(d3d.device.clone(), d3d.context.clone(), 64, 64, true, 60)
            .expect("HDR P010 converter init");
        assert_eq!(conv.output_format(), DXGI_FORMAT_P010);

        // Create a dummy FP16 input surface and convert it to P010 in VRAM.
        let fp16_desc = D3D11_TEXTURE2D_DESC {
            Width: 64,
            Height: 64,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut fp16_opt: Option<ID3D11Texture2D> = None;
        unsafe { d3d.device.CreateTexture2D(&fp16_desc, None, Some(&mut fp16_opt)) }.unwrap();
        let fp16_tex = fp16_opt.unwrap();

        let p010_tex = conv.convert(&fp16_tex).expect("FP16 -> P010 GPU convert");
        let mut out_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { p010_tex.GetDesc(&mut out_desc) };
        assert_eq!(out_desc.Format, DXGI_FORMAT_P010);
        assert_eq!((out_desc.Width, out_desc.Height), (64, 64));
    }
}
