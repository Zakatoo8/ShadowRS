//! Native Direct3D 11 renderer for `egui` with zero-copy `ID3D11ShaderResourceView` user
//! textures, strict SwapChain resize discipline (all RTVs released before `ResizeBuffers`),
//! and a bounded generic `LruCache` for capping VRAM usage.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;

use egui::epaint::textures::TexturesDelta;
use egui::epaint::{ClippedPrimitive, ImageData, ImageDelta, Primitive, TextureId};
use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11InputLayout,
    ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BIND_INDEX_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BIND_VERTEX_BUFFER, D3D11_BLEND_DESC, D3D11_BLEND_INV_DEST_ALPHA,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BOX, D3D11_BUFFER_DESC,
    D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE,
    D3D11_FILL_SOLID, D3D11_FILTER_ANISOTROPIC, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_INPUT_ELEMENT_DESC, D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_WRITE_DISCARD, D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC,
    D3D11_RESOURCE_MISC_GENERATE_MIPS, D3D11_SAMPLER_DESC, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_R32_UINT,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_DEVICE_RESET, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};

use crate::platform::win32::Win32Error;

const EGUI_HLSL: &str = r#"
cbuffer ScreenConstants : register(b0) {
    float2 u_screen_size;
    float2 _pad;
};

struct VsIn {
    float2 pos   : POSITION;
    float2 uv    : TEXCOORD0;
    float4 color : COLOR0;
};

struct VsOut {
    float4 pos   : SV_POSITION;
    float2 uv    : TEXCOORD0;
    float4 color : COLOR0;
};

VsOut vs_main(VsIn input) {
    VsOut o;
    float2 ndc = float2(
        2.0 * input.pos.x / max(u_screen_size.x, 1.0) - 1.0,
        1.0 - 2.0 * input.pos.y / max(u_screen_size.y, 1.0)
    );
    o.pos = float4(ndc, 0.0, 1.0);
    o.uv = input.uv;
    o.color = input.color;
    return o;
}

Texture2D    u_tex     : register(t0);
SamplerState u_sampler : register(s0);

float4 ps_main(VsOut input) : SV_TARGET {
    float4 tex_rgba = u_tex.Sample(u_sampler, input.uv);
    return input.color * tex_rgba;
}

// Forces opaque alpha = 1.0 for decoded hardware/software video frames (RGB32/BGRX8/BGRA8)
// so undefined zero alpha bytes from decoders can never blend with the background.
float4 ps_main_opaque_video(VsOut input) : SV_TARGET {
    float3 rgb = u_tex.Sample(u_sampler, input.uv).rgb;
    return input.color * float4(rgb, 1.0);
}

// HDR10 (ST.2084 PQ + BT.2020) -> SDR (BT.709 sRGB) ACES Filmic tonemapping shader for
// viewing HDR10 clips cleanly inside an SDR overlay without washed-out highlights.
float4 ps_main_hdr_tonemap(VsOut input) : SV_TARGET {
    float3 pq = clamp(u_tex.Sample(u_sampler, input.uv).rgb, 0.0, 1.0);
    const float m1 = 2610.0 / 16384.0;
    const float m2 = (2523.0 / 4096.0) * 128.0;
    const float c1 = 3424.0 / 4096.0;
    const float c2 = (2413.0 / 4096.0) * 32.0;
    const float c3 = (2392.0 / 4096.0) * 32.0;

    float3 p = pow(pq, 1.0 / m2);
    float3 lin2020 = pow(max(p - c1, 0.0) / max(c2 - c3 * p, 1e-6), 1.0 / m1) * (10000.0 / 203.0);

    // BT.2020 linear -> BT.709 linear
    float3 lin709;
    lin709.r = dot(lin2020, float3( 1.6604910, -0.5876411, -0.0728499));
    lin709.g = dot(lin2020, float3(-0.1245505,  1.1328999, -0.0083494));
    lin709.b = dot(lin2020, float3(-0.0181508, -0.1005789,  1.1187297));
    lin709 = max(lin709, 0.0);

    // ACES Filmic curve
    float3 mapped = clamp((lin709 * (2.51 * lin709 + 0.03)) / (lin709 * (2.43 * lin709 + 0.59) + 0.14), 0.0, 1.0);

    // Linear -> sRGB OETF
    float3 srgb = lerp(mapped * 12.92, 1.055 * pow(max(mapped, 1e-6), 1.0 / 2.4) - 0.055, step(0.0031308, mapped));
    return input.color * float4(srgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct GpuVertex {
    pos: [f32; 2],
    uv: [f32; 2],
    color: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ScreenConstants {
    screen_size: [f32; 2],
    _pad: [f32; 2],
}

#[derive(Debug, Clone)]
pub enum RenderError {
    Win32(Win32Error),
    ShaderCompile(String),
    DeviceLost,
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Win32(e) => write!(f, "{e}"),
            Self::ShaderCompile(msg) => write!(f, "D3D11 HLSL compile error: {msg}"),
            Self::DeviceLost => write!(f, "D3D11 device removed/reset (TDR)"),
        }
    }
}

impl std::error::Error for RenderError {}

impl From<Win32Error> for RenderError {
    fn from(value: Win32Error) -> Self {
        Self::Win32(value)
    }
}

/// Bounded Least-Recently-Used cache used to strictly cap VRAM textures (e.g. 64 thumbnails).
#[derive(Debug)]
pub struct LruCache<K, V> {
    capacity: usize,
    entries: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K, V> LruCache<K, V>
where
    K: Eq + Hash + Clone,
{
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            entries: HashMap::with_capacity(cap),
            order: VecDeque::with_capacity(cap),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// Looks up a value and marks `key` as most-recently-used.
    pub fn get(&mut self, key: &K) -> Option<&V> {
        if self.entries.contains_key(key) {
            self.touch(key);
            self.entries.get(key)
        } else {
            None
        }
    }

    /// Inserts `(key, value)`. If replacing an existing key, returns the old `(key, value)`.
    /// If the cache was full, evicts the least-recently-used item and returns it so the caller
    /// can release GPU/D3D11 resources immediately.
    pub fn insert(&mut self, key: K, value: V) -> Option<(K, V)> {
        if let Some(old_val) = self.entries.insert(key.clone(), value) {
            self.touch(&key);
            return Some((key, old_val));
        }

        self.order.push_back(key);
        if self.entries.len() > self.capacity {
            if let Some(evicted_key) = self.order.pop_front() {
                if let Some(evicted_val) = self.entries.remove(&evicted_key) {
                    return Some((evicted_key, evicted_val));
                }
            }
        }
        None
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        let removed = self.entries.remove(key)?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        Some(removed)
    }

    pub fn drain_all(&mut self) -> Vec<(K, V)> {
        self.order.clear();
        self.entries.drain().collect()
    }

    fn touch(&mut self, key: &K) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
    }
}

/// Converts an `egui` logical `clip_rect` into a clamped physical-pixel Win32 scissor `RECT`.
/// Returns `None` if the resulting scissor rect is empty.
pub fn compute_scissor_rect(
    clip_rect: egui::Rect,
    pixels_per_point: f32,
    viewport_width: u32,
    viewport_height: u32,
) -> Option<RECT> {
    if viewport_width == 0 || viewport_height == 0 || !pixels_per_point.is_finite() || pixels_per_point <= 0.0 {
        return None;
    }

    let left = (clip_rect.min.x * pixels_per_point).floor().clamp(0.0, viewport_width as f32) as i32;
    let top = (clip_rect.min.y * pixels_per_point).floor().clamp(0.0, viewport_height as f32) as i32;
    let right = (clip_rect.max.x * pixels_per_point).ceil().clamp(0.0, viewport_width as f32) as i32;
    let bottom = (clip_rect.max.y * pixels_per_point).ceil().clamp(0.0, viewport_height as f32) as i32;

    if right <= left || bottom <= top {
        return None;
    }

    Some(RECT {
        left,
        top,
        right,
        bottom,
    })
}

struct GpuTexture {
    texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    width: u32,
    height: u32,
}

/// Manages a Win32 `IDXGISwapChain1` and its `ID3D11RenderTargetView`, guaranteeing all RTV
/// references are dropped and unbound before `ResizeBuffers` is ever invoked.
pub struct D3D11SwapChainTarget {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
    width: u32,
    height: u32,
}

impl D3D11SwapChainTarget {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> Result<Self, RenderError> {
        let width = width.max(1);
        let height = height.max(1);

        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| Win32Error::from_windows_err("QueryInterface(IDXGIDevice)", e))?;
        let adapter = unsafe { dxgi_device.GetAdapter() }
            .map_err(|e| Win32Error::from_windows_err("IDXGIDevice::GetAdapter", e))?;
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }
            .map_err(|e| Win32Error::from_windows_err("IDXGIAdapter::GetParent(IDXGIFactory2)", e))?;

        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: windows::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };

        let swap_chain = unsafe { factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None) }
            .map_err(|e| Win32Error::from_windows_err("IDXGIFactory2::CreateSwapChainForHwnd", e))?;

        // Disable automatic DXGI Alt+Enter exclusive-fullscreen transitions on the overlay window.
        let _ = unsafe { factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER) };

        let mut target = Self {
            device,
            context,
            swap_chain,
            rtv: None,
            width,
            height,
        };
        target.create_rtv()?;
        Ok(target)
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn rtv(&self) -> Option<&ID3D11RenderTargetView> {
        self.rtv.as_ref()
    }

    /// Releases every RTV reference and unbinds render targets before calling `ResizeBuffers`
    /// (prevents `DXGI_ERROR_INVALID_CALL`).
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
        let width = width.max(1);
        let height = height.max(1);
        if width == self.width && height == self.height && self.rtv.is_some() {
            return Ok(());
        }

        // Critical invariant: unbind and drop RTV before ResizeBuffers!
        unsafe {
            self.context.OMSetRenderTargets(None, None);
        }
        self.rtv = None;
        unsafe {
            self.context.Flush();
        }

        let res = unsafe {
            self.swap_chain
                .ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
        };
        if let Err(err) = res {
            let code = err.code();
            if code == DXGI_ERROR_DEVICE_REMOVED || code == DXGI_ERROR_DEVICE_RESET {
                return Err(RenderError::DeviceLost);
            }
            return Err(Win32Error::from_windows_err("IDXGISwapChain1::ResizeBuffers", err).into());
        }

        self.width = width;
        self.height = height;
        self.create_rtv()?;
        Ok(())
    }

    pub fn present(&self, vsync: bool) -> Result<(), RenderError> {
        let sync_interval = u32::from(vsync);
        let hr = unsafe { self.swap_chain.Present(sync_interval, DXGI_PRESENT(0)) };
        if hr.is_ok() {
            Ok(())
        } else if hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET {
            Err(RenderError::DeviceLost)
        } else {
            Err(Win32Error::from_windows_err("IDXGISwapChain1::Present", hr.into()).into())
        }
    }

    fn create_rtv(&mut self) -> Result<(), RenderError> {
        let back_buffer: ID3D11Texture2D = unsafe { self.swap_chain.GetBuffer(0) }
            .map_err(|e| Win32Error::from_windows_err("IDXGISwapChain1::GetBuffer(0)", e))?;
        let mut rtv_opt: Option<ID3D11RenderTargetView> = None;
        unsafe {
            self.device
                .CreateRenderTargetView(&back_buffer, None, Some(&mut rtv_opt))
        }
        .map_err(|e| Win32Error::from_windows_err("ID3D11Device::CreateRenderTargetView", e))?;
        self.rtv = rtv_opt;
        Ok(())
    }
}

/// Lightweight D3D11 backend for `egui` supporting managed textures and external SRVs.
pub struct D3D11EguiRenderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    pixel_shader_opaque_video: ID3D11PixelShader,
    pixel_shader_hdr_tonemap: ID3D11PixelShader,
    input_layout: ID3D11InputLayout,
    constant_buffer: ID3D11Buffer,
    blend_state: ID3D11BlendState,
    rasterizer_state: ID3D11RasterizerState,
    sampler_state: ID3D11SamplerState,
    aniso_sampler_state: ID3D11SamplerState,
    vertex_buffer: Option<ID3D11Buffer>,
    vertex_capacity: usize,
    index_buffer: Option<ID3D11Buffer>,
    index_capacity: usize,
    managed_textures: HashMap<u64, GpuTexture>,
    user_textures: HashMap<u64, ID3D11ShaderResourceView>,
    opaque_video_textures: HashSet<u64>,
    hdr_tonemap_textures: HashSet<u64>,
    next_user_texture_id: u64,
}

impl D3D11EguiRenderer {
    pub fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self, RenderError> {
        let vs_blob = compile_hlsl(EGUI_HLSL, c"vs_main", c"vs_5_0")?;
        let ps_blob = compile_hlsl(EGUI_HLSL, c"ps_main", c"ps_5_0")?;
        let ps_opaque_blob = compile_hlsl(EGUI_HLSL, c"ps_main_opaque_video", c"ps_5_0")?;
        let ps_hdr_blob = compile_hlsl(EGUI_HLSL, c"ps_main_hdr_tonemap", c"ps_5_0")?;

        let vs_bytes = blob_as_slice(&vs_blob);
        let ps_bytes = blob_as_slice(&ps_blob);
        let ps_opaque_bytes = blob_as_slice(&ps_opaque_blob);
        let ps_hdr_bytes = blob_as_slice(&ps_hdr_blob);

        let mut vertex_shader: Option<ID3D11VertexShader> = None;
        unsafe { device.CreateVertexShader(vs_bytes, None, Some(&mut vertex_shader)) }
            .map_err(|e| Win32Error::from_windows_err("CreateVertexShader", e))?;
        let vertex_shader = vertex_shader
            .ok_or_else(|| Win32Error::custom("CreateVertexShader", "returned null"))?;

        let mut pixel_shader: Option<ID3D11PixelShader> = None;
        unsafe { device.CreatePixelShader(ps_bytes, None, Some(&mut pixel_shader)) }
            .map_err(|e| Win32Error::from_windows_err("CreatePixelShader", e))?;
        let pixel_shader = pixel_shader
            .ok_or_else(|| Win32Error::custom("CreatePixelShader", "returned null"))?;

        let mut pixel_shader_opaque_video: Option<ID3D11PixelShader> = None;
        unsafe { device.CreatePixelShader(ps_opaque_bytes, None, Some(&mut pixel_shader_opaque_video)) }
            .map_err(|e| Win32Error::from_windows_err("CreatePixelShader(OpaqueVideo)", e))?;
        let pixel_shader_opaque_video = pixel_shader_opaque_video
            .ok_or_else(|| Win32Error::custom("CreatePixelShader(OpaqueVideo)", "returned null"))?;

        let mut pixel_shader_hdr_tonemap: Option<ID3D11PixelShader> = None;
        unsafe { device.CreatePixelShader(ps_hdr_bytes, None, Some(&mut pixel_shader_hdr_tonemap)) }
            .map_err(|e| Win32Error::from_windows_err("CreatePixelShader(HDR)", e))?;
        let pixel_shader_hdr_tonemap = pixel_shader_hdr_tonemap
            .ok_or_else(|| Win32Error::custom("CreatePixelShader(HDR)", "returned null"))?;

        let layout_desc = [
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(c"POSITION".as_ptr().cast()),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 0,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(c"TEXCOORD".as_ptr().cast()),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 8,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(c"COLOR".as_ptr().cast()),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                InputSlot: 0,
                AlignedByteOffset: 16,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
        ];

        let mut input_layout: Option<ID3D11InputLayout> = None;
        unsafe { device.CreateInputLayout(&layout_desc, vs_bytes, Some(&mut input_layout)) }
            .map_err(|e| Win32Error::from_windows_err("CreateInputLayout", e))?;
        let input_layout = input_layout
            .ok_or_else(|| Win32Error::custom("CreateInputLayout", "returned null"))?;

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<ScreenConstants>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut constant_buffer: Option<ID3D11Buffer> = None;
        unsafe { device.CreateBuffer(&cb_desc, None, Some(&mut constant_buffer)) }
            .map_err(|e| Win32Error::from_windows_err("CreateBuffer(CB)", e))?;
        let constant_buffer = constant_buffer
            .ok_or_else(|| Win32Error::custom("CreateBuffer(CB)", "returned null"))?;

        let mut blend_desc = D3D11_BLEND_DESC::default();
        blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_INV_DEST_ALPHA,
            DestBlendAlpha: D3D11_BLEND_ONE,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut blend_state: Option<ID3D11BlendState> = None;
        unsafe { device.CreateBlendState(&blend_desc, Some(&mut blend_state)) }
            .map_err(|e| Win32Error::from_windows_err("CreateBlendState", e))?;
        let blend_state =
            blend_state.ok_or_else(|| Win32Error::custom("CreateBlendState", "returned null"))?;

        let rast_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            ScissorEnable: true.into(),
            DepthClipEnable: true.into(),
            ..Default::default()
        };
        let mut rasterizer_state: Option<ID3D11RasterizerState> = None;
        unsafe { device.CreateRasterizerState(&rast_desc, Some(&mut rasterizer_state)) }
            .map_err(|e| Win32Error::from_windows_err("CreateRasterizerState", e))?;
        let rasterizer_state = rasterizer_state
            .ok_or_else(|| Win32Error::custom("CreateRasterizerState", "returned null"))?;

        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler_state: Option<ID3D11SamplerState> = None;
        unsafe { device.CreateSamplerState(&sampler_desc, Some(&mut sampler_state)) }
            .map_err(|e| Win32Error::from_windows_err("CreateSamplerState", e))?;
        let sampler_state = sampler_state
            .ok_or_else(|| Win32Error::custom("CreateSamplerState", "returned null"))?;

        let aniso_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_ANISOTROPIC,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MaxAnisotropy: 8,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut aniso_sampler_state: Option<ID3D11SamplerState> = None;
        unsafe { device.CreateSamplerState(&aniso_desc, Some(&mut aniso_sampler_state)) }
            .map_err(|e| Win32Error::from_windows_err("CreateSamplerState(Aniso)", e))?;
        let aniso_sampler_state = aniso_sampler_state
            .ok_or_else(|| Win32Error::custom("CreateSamplerState(Aniso)", "returned null"))?;

        Ok(Self {
            device,
            context,
            vertex_shader,
            pixel_shader,
            pixel_shader_opaque_video,
            pixel_shader_hdr_tonemap,
            input_layout,
            constant_buffer,
            blend_state,
            rasterizer_state,
            sampler_state,
            aniso_sampler_state,
            vertex_buffer: None,
            vertex_capacity: 0,
            index_buffer: None,
            index_capacity: 0,
            managed_textures: HashMap::new(),
            user_textures: HashMap::new(),
            opaque_video_textures: HashSet::new(),
            hdr_tonemap_textures: HashSet::new(),
            next_user_texture_id: 1,
        })
    }

    /// Registers an existing D3D11 `ID3D11ShaderResourceView` as a zero-copy `egui::TextureId`.
    pub fn register_user_srv(&mut self, srv: ID3D11ShaderResourceView) -> TextureId {
        let id = self.next_user_texture_id;
        self.next_user_texture_id = self.next_user_texture_id.saturating_add(1);
        self.user_textures.insert(id, srv);
        TextureId::User(id)
    }

    /// Uploads RGBA8 pixels into a GPU-mipmapped D3D11 texture (smooth downscaling with zero
    /// aliasing for thumbnails) and returns its `TextureId::User`.
    pub fn upload_rgba_user_texture(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
    ) -> Result<TextureId, RenderError> {
        let gpu_tex = create_mipmapped_rgba_texture(&self.device, &self.context, rgba, width, height)?;
        Ok(self.register_user_srv(gpu_tex.srv))
    }

    /// Releases a previously registered user texture SRV from GPU memory.
    pub fn unregister_user_texture(&mut self, id: TextureId) {
        if let TextureId::User(key) = id {
            self.user_textures.remove(&key);
            self.opaque_video_textures.remove(&key);
            self.hdr_tonemap_textures.remove(&key);
        }
    }

    /// Marks a user SRV texture as an opaque video surface (forces alpha = 1.0 in pixel shader).
    pub fn set_user_texture_opaque_video(&mut self, id: TextureId, enabled: bool) {
        if let TextureId::User(key) = id {
            if enabled {
                self.opaque_video_textures.insert(key);
            } else {
                self.opaque_video_textures.remove(&key);
            }
        }
    }

    /// Enables or disables the HDR10 PQ -> SDR ACES Filmic tonemapping shader for a user SRV texture.
    pub fn set_user_texture_hdr_tonemap(&mut self, id: TextureId, enabled: bool) {
        if let TextureId::User(key) = id {
            if enabled {
                self.hdr_tonemap_textures.insert(key);
            } else {
                self.hdr_tonemap_textures.remove(&key);
            }
        }
    }

    pub fn user_texture_count(&self) -> usize {
        self.user_textures.len()
    }

    /// Renders a full `egui` frame (applying texture deltas before draw and freeing obsolete
    /// textures afterwards) into `target`.
    pub fn render(
        &mut self,
        target: &D3D11SwapChainTarget,
        clear_rgba: [f32; 4],
        pixels_per_point: f32,
        textures_delta: &mut TexturesDelta,
        primitives: &[ClippedPrimitive],
    ) -> Result<(), RenderError> {
        for (id, deltas) in &textures_delta.set {
            for delta in deltas {
                self.apply_texture_delta(*id, delta)?;
            }
        }

        let Some(rtv) = target.rtv() else {
            for id in &textures_delta.free {
                if let TextureId::Managed(key) = id {
                    self.managed_textures.remove(key);
                }
            }
            textures_delta.clear();
            return Ok(());
        };
        let (vp_w, vp_h) = target.size();

        unsafe {
            self.context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.context.ClearRenderTargetView(rtv, &clear_rgba);
        }

        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: vp_w as f32,
            Height: vp_h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        let logical_w = (vp_w as f32) / pixels_per_point.max(0.1);
        let logical_h = (vp_h as f32) / pixels_per_point.max(0.1);
        self.update_screen_constants(logical_w, logical_h)?;

        unsafe {
            self.context.RSSetViewports(Some(&[viewport]));
            self.context.RSSetState(&self.rasterizer_state);
            self.context.OMSetBlendState(&self.blend_state, None, 0xFFFF_FFFF);
            self.context.IASetInputLayout(&self.input_layout);
            self.context
                .IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&self.vertex_shader, None);
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(self.constant_buffer.clone())]));
            self.context.PSSetShader(&self.pixel_shader, None);
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler_state.clone())]));
        }

        // Flatten all triangle meshes for this frame into a single dynamic VB/IB upload.
        let mut vertices: Vec<GpuVertex> = Vec::new();
        let mut indices: Vec<u32> = Vec::new();
        let mut draw_calls: Vec<(RECT, TextureId, u32, u32, i32)> = Vec::new();

        for clipped in primitives {
            let Primitive::Mesh(mesh) = &clipped.primitive else {
                continue;
            };
            if mesh.vertices.is_empty() || mesh.indices.is_empty() {
                continue;
            }
            let Some(scissor) =
                compute_scissor_rect(clipped.clip_rect, pixels_per_point, vp_w, vp_h)
            else {
                continue;
            };

            let base_vertex = vertices.len() as i32;
            let start_index = indices.len() as u32;
            let index_count = mesh.indices.len() as u32;

            vertices.extend(mesh.vertices.iter().map(|v| GpuVertex {
                pos: [v.pos.x, v.pos.y],
                uv: [v.uv.x, v.uv.y],
                color: v.color.to_array(),
            }));
            indices.extend_from_slice(&mesh.indices);
            draw_calls.push((scissor, mesh.texture_id, index_count, start_index, base_vertex));
        }

        if !draw_calls.is_empty() {
            self.upload_geometry(&vertices, &indices)?;

            let stride = std::mem::size_of::<GpuVertex>() as u32;
            let offset = 0u32;
            if let (Some(vb), Some(ib)) = (&self.vertex_buffer, &self.index_buffer) {
                unsafe {
                    self.context.IASetVertexBuffers(
                        0,
                        1,
                        Some(&Some(vb.clone())),
                        Some(&stride),
                        Some(&offset),
                    );
                    self.context.IASetIndexBuffer(ib, DXGI_FORMAT_R32_UINT, 0);
                }

                #[derive(PartialEq, Eq, Clone, Copy)]
                enum ActivePs {
                    Standard,
                    OpaqueVideo,
                    HdrTonemap,
                }
                let mut active_ps = ActivePs::Standard;
                let mut active_aniso = false;
                for (scissor, tex_id, index_count, start_index, base_vertex) in draw_calls {
                    let Some(srv) = self.resolve_srv(tex_id) else {
                        continue;
                    };
                    let want_aniso = matches!(tex_id, TextureId::User(_));
                    let want_ps = match tex_id {
                        TextureId::User(k) if self.hdr_tonemap_textures.contains(&k) => {
                            ActivePs::HdrTonemap
                        }
                        TextureId::User(k) if self.opaque_video_textures.contains(&k) => {
                            ActivePs::OpaqueVideo
                        }
                        _ => ActivePs::Standard,
                    };
                    unsafe {
                        if want_aniso != active_aniso {
                            let samp = if want_aniso {
                                &self.aniso_sampler_state
                            } else {
                                &self.sampler_state
                            };
                            self.context.PSSetSamplers(0, Some(&[Some(samp.clone())]));
                            active_aniso = want_aniso;
                        }
                        if want_ps != active_ps {
                            let ps = match want_ps {
                                ActivePs::Standard => &self.pixel_shader,
                                ActivePs::OpaqueVideo => &self.pixel_shader_opaque_video,
                                ActivePs::HdrTonemap => &self.pixel_shader_hdr_tonemap,
                            };
                            self.context.PSSetShader(ps, None);
                            active_ps = want_ps;
                        }
                        self.context.RSSetScissorRects(Some(&[scissor]));
                        self.context.PSSetShaderResources(0, Some(&[Some(srv)]));
                        self.context
                            .DrawIndexed(index_count, start_index, base_vertex);
                    }
                }
                if active_aniso {
                    unsafe {
                        self.context
                            .PSSetSamplers(0, Some(&[Some(self.sampler_state.clone())]));
                    }
                }
                if active_ps != ActivePs::Standard {
                    unsafe {
                        self.context.PSSetShader(&self.pixel_shader, None);
                    }
                }
            }
        }

        // Unbind SRVs before freeing textures so D3D11 debug/runtime holds zero stale refs.
        unsafe {
            self.context.PSSetShaderResources(0, Some(&[None]));
        }

        for id in &textures_delta.free {
            if let TextureId::Managed(key) = id {
                self.managed_textures.remove(key);
            }
        }
        textures_delta.clear();

        Ok(())
    }

    fn resolve_srv(&self, id: TextureId) -> Option<ID3D11ShaderResourceView> {
        match id {
            TextureId::Managed(k) => self.managed_textures.get(&k).map(|t| t.srv.clone()),
            TextureId::User(k) => self.user_textures.get(&k).cloned(),
        }
    }

    fn apply_texture_delta(
        &mut self,
        id: TextureId,
        delta: &ImageDelta,
    ) -> Result<(), RenderError> {
        let TextureId::Managed(key) = id else {
            return Ok(());
        };

        let ImageData::Color(color_img) = &delta.image;
        let [w, h] = color_img.resolution();
        if w == 0 || h == 0 {
            return Ok(());
        }
        let rgba: Vec<u8> = color_img
            .pixels()
            .iter()
            .flat_map(|c| c.to_array())
            .collect();
        let w_u32 = w as u32;
        let h_u32 = h as u32;

        if let Some([x, y]) = delta.pos {
            if let Some(existing) = self.managed_textures.get(&key) {
                let x_u32 = x as u32;
                let y_u32 = y as u32;
                if x_u32 + w_u32 <= existing.width && y_u32 + h_u32 <= existing.height {
                    let dst_box = D3D11_BOX {
                        left: x_u32,
                        top: y_u32,
                        front: 0,
                        right: x_u32 + w_u32,
                        bottom: y_u32 + h_u32,
                        back: 1,
                    };
                    unsafe {
                        self.context.UpdateSubresource(
                            &existing.texture,
                            0,
                            Some(&dst_box),
                            rgba.as_ptr() as *const core::ffi::c_void,
                            w_u32 * 4,
                            0,
                        );
                    }
                    return Ok(());
                }
            }
        }

        let gpu_tex = create_rgba_texture(&self.device, &rgba, w_u32, h_u32)?;
        self.managed_textures.insert(key, gpu_tex);
        Ok(())
    }

    fn update_screen_constants(&self, logical_w: f32, logical_h: f32) -> Result<(), RenderError> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context.Map(
                &self.constant_buffer,
                0,
                D3D11_MAP_WRITE_DISCARD,
                0,
                Some(&mut mapped),
            )
        }
        .map_err(|e| Win32Error::from_windows_err("Map(ScreenConstants)", e))?;

        let data = ScreenConstants {
            screen_size: [logical_w, logical_h],
            _pad: [0.0, 0.0],
        };
        unsafe {
            std::ptr::copy_nonoverlapping(
                &data as *const ScreenConstants,
                mapped.pData as *mut ScreenConstants,
                1,
            );
            self.context.Unmap(&self.constant_buffer, 0);
        }
        Ok(())
    }

    fn upload_geometry(
        &mut self,
        vertices: &[GpuVertex],
        indices: &[u32],
    ) -> Result<(), RenderError> {
        if vertices.len() > self.vertex_capacity || self.vertex_buffer.is_none() {
            let new_cap = vertices.len().max(1024).next_power_of_two();
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: (new_cap * std::mem::size_of::<GpuVertex>()) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut buf: Option<ID3D11Buffer> = None;
            unsafe { self.device.CreateBuffer(&desc, None, Some(&mut buf)) }
                .map_err(|e| Win32Error::from_windows_err("CreateBuffer(VB)", e))?;
            self.vertex_buffer = buf;
            self.vertex_capacity = new_cap;
        }

        if indices.len() > self.index_capacity || self.index_buffer.is_none() {
            let new_cap = indices.len().max(2048).next_power_of_two();
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: (new_cap * std::mem::size_of::<u32>()) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_INDEX_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut buf: Option<ID3D11Buffer> = None;
            unsafe { self.device.CreateBuffer(&desc, None, Some(&mut buf)) }
                .map_err(|e| Win32Error::from_windows_err("CreateBuffer(IB)", e))?;
            self.index_buffer = buf;
            self.index_capacity = new_cap;
        }

        if let Some(ref vb) = self.vertex_buffer {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.context
                    .Map(vb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
            }
            .map_err(|e| Win32Error::from_windows_err("Map(VB)", e))?;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    vertices.as_ptr(),
                    mapped.pData as *mut GpuVertex,
                    vertices.len(),
                );
                self.context.Unmap(vb, 0);
            }
        }

        if let Some(ref ib) = self.index_buffer {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.context
                    .Map(ib, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
            }
            .map_err(|e| Win32Error::from_windows_err("Map(IB)", e))?;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    indices.as_ptr(),
                    mapped.pData as *mut u32,
                    indices.len(),
                );
                self.context.Unmap(ib, 0);
            }
        }

        Ok(())
    }
}

fn create_rgba_texture(
    device: &ID3D11Device,
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<GpuTexture, RenderError> {
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| Win32Error::custom("create_rgba_texture", "dimension overflow"))?;
    if rgba.len() < expected_len || width == 0 || height == 0 {
        return Err(Win32Error::custom(
            "create_rgba_texture",
            format!("invalid RGBA buffer length {} for {width}x{height}", rgba.len()),
        )
        .into());
    }

    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    let init_data = D3D11_SUBRESOURCE_DATA {
        pSysMem: rgba.as_ptr() as *const core::ffi::c_void,
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    };

    let mut tex_opt: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, Some(&init_data), Some(&mut tex_opt)) }
        .map_err(|e| Win32Error::from_windows_err("CreateTexture2D(RGBA)", e))?;
    let texture =
        tex_opt.ok_or_else(|| Win32Error::custom("CreateTexture2D(RGBA)", "returned null"))?;

    let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
    unsafe { device.CreateShaderResourceView(&texture, None, Some(&mut srv_opt)) }
        .map_err(|e| Win32Error::from_windows_err("CreateShaderResourceView", e))?;
    let srv =
        srv_opt.ok_or_else(|| Win32Error::custom("CreateShaderResourceView", "returned null"))?;

    Ok(GpuTexture {
        texture,
        srv,
        width,
        height,
    })
}

fn create_mipmapped_rgba_texture(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<GpuTexture, RenderError> {
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| Win32Error::custom("create_mipmapped_rgba_texture", "dimension overflow"))?;
    if rgba.len() < expected_len || width == 0 || height == 0 {
        return Err(Win32Error::custom(
            "create_mipmapped_rgba_texture",
            format!("invalid RGBA buffer length {} for {width}x{height}", rgba.len()),
        )
        .into());
    }

    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 0, // Full GPU mipmap chain for razor-sharp thumbnail downscaling
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
    };

    let mut tex_opt: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex_opt)) }
        .map_err(|e| Win32Error::from_windows_err("CreateTexture2D(MipRGBA)", e))?;
    let texture =
        tex_opt.ok_or_else(|| Win32Error::custom("CreateTexture2D(MipRGBA)", "returned null"))?;

    unsafe {
        context.UpdateSubresource(
            &texture,
            0,
            None,
            rgba.as_ptr() as *const core::ffi::c_void,
            width * 4,
            0,
        );
    }

    let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
    unsafe { device.CreateShaderResourceView(&texture, None, Some(&mut srv_opt)) }
        .map_err(|e| Win32Error::from_windows_err("CreateShaderResourceView(MipRGBA)", e))?;
    let srv = srv_opt
        .ok_or_else(|| Win32Error::custom("CreateShaderResourceView(MipRGBA)", "returned null"))?;

    unsafe {
        context.GenerateMips(&srv);
    }

    Ok(GpuTexture {
        texture,
        srv,
        width,
        height,
    })
}

fn compile_hlsl(
    source: &str,
    entry: &std::ffi::CStr,
    target: &std::ffi::CStr,
) -> Result<ID3DBlob, RenderError> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;

    let res = unsafe {
        D3DCompile(
            source.as_ptr() as *const core::ffi::c_void,
            source.len(),
            PCSTR(c"shadowrs_egui.hlsl".as_ptr().cast()),
            None,
            None,
            PCSTR(entry.as_ptr().cast()),
            PCSTR(target.as_ptr().cast()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };

    if res.is_err() {
        let msg = errors
            .as_ref()
            .map(|b| String::from_utf8_lossy(blob_as_slice(b)).into_owned())
            .unwrap_or_else(|| "unknown HLSL compiler error".to_string());
        return Err(RenderError::ShaderCompile(msg));
    }

    code.ok_or_else(|| RenderError::ShaderCompile("D3DCompile returned null bytecode".into()))
}

fn blob_as_slice(blob: &ID3DBlob) -> &[u8] {
    unsafe {
        let ptr = blob.GetBufferPointer() as *const u8;
        let len = blob.GetBufferSize();
        if ptr.is_null() || len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(ptr, len)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_cache_evicts_least_recently_used_and_caps_at_64() {
        let mut cache = LruCache::new(64);
        for i in 0..64u32 {
            assert!(cache.insert(i, i * 10).is_none());
        }
        assert_eq!(cache.len(), 64);

        // Touch key 0 so key 1 becomes the oldest entry.
        assert_eq!(cache.get(&0), Some(&0));

        // Insert 65th item -> must evict key 1, NOT key 0.
        let evicted = cache.insert(64, 640);
        assert_eq!(evicted, Some((1, 10)));
        assert_eq!(cache.len(), 64);
        assert!(cache.contains_key(&0));
        assert!(!cache.contains_key(&1));

        // Simulate scrolling through 200 clips: size must NEVER exceed 64.
        for i in 65..265u32 {
            let ev = cache.insert(i, i * 10);
            assert!(ev.is_some());
            assert_eq!(cache.len(), 64);
        }
    }

    #[test]
    fn compute_scissor_rect_clamps_and_scales_by_dpi() {
        let rect = egui::Rect::from_min_max(egui::pos2(-10.0, 20.0), egui::pos2(200.0, 500.0));
        let scissor = compute_scissor_rect(rect, 1.5, 250, 400).expect("valid scissor");
        assert_eq!(scissor.left, 0);
        assert_eq!(scissor.top, 30);
        assert_eq!(scissor.right, 250);
        assert_eq!(scissor.bottom, 400);

        // Completely off-screen rect returns None.
        let off = egui::Rect::from_min_max(egui::pos2(500.0, 500.0), egui::pos2(600.0, 600.0));
        assert!(compute_scissor_rect(off, 1.0, 250, 400).is_none());
    }
}
