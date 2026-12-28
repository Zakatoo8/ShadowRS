//! Direct NVIDIA NVENC hardware encoder (`C:\Windows\System32\nvEncodeAPI64.dll`)
//! via `rusty_nvenc` with zero-copy `ID3D11Texture2D` (NV12 / P010) input.
//!
//! Supports AV1 (RTX 40 series default), HEVC (8-bit & 10-bit P010), and H.264 with
//! deterministic GOP length (`fps * 2`), VBR rate control, and Spatial/Temporal AQ.

use std::sync::Arc;

use rusty_nvenc::{
    Config as NvConfig, D3d11Device, D3d11Texture, Encoder as NvEncoder, PixelFormat, Preset,
    RateControl, TextureFrame, Tuning,
};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};

use crate::config::{NvencProfile, VideoCodec, MAX_FPS, MIN_FPS};
use crate::encode::{EncodedVideoPacket, EncoderError, VideoEncoder, VideoEncoderParams};
use crate::logging::Subsystem;
use crate::ring_buffer::VideoCodecConfig;

pub struct NvencEncoder {
    encoder: NvEncoder,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    is_hdr10: bool,
    extra_data: Arc<[u8]>,
}

// SAFETY: `NvencEncoder` is owned exclusively by the dedicated capture/encode worker thread
// and never accessed concurrently across threads.
unsafe impl Send for NvencEncoder {}

impl NvencEncoder {
    pub fn new(device: &ID3D11Device, params: &VideoEncoderParams) -> Result<Self, EncoderError> {
        let width = params.width.max(2) & !1;
        let height = params.height.max(2) & !1;
        let fps = params.fps.clamp(MIN_FPS, MAX_FPS);
        let avg_bps = params.bitrate_kbps.clamp(1_000, 150_000).saturating_mul(1_000);
        let max_bps = (avg_bps.saturating_mul(3) / 2).min(180_000_000);

        // SAFETY: `device` is a valid, multithread-protected `ID3D11Device`; `from_raw` AddRefs it.
        let nv_d3d = unsafe { D3d11Device::from_raw(device.as_raw()) }
            .map_err(|e| EncoderError::InitFailed(format!("D3d11Device::from_raw: {e}")))?;

        let mut cfg = match params.codec {
            VideoCodec::Av1 => NvConfig::av1(width, height),
            VideoCodec::Hevc => NvConfig::hevc(width, height),
            VideoCodec::H264 => NvConfig::h264(width, height),
        };

        cfg.pixel_format = if params.is_hdr10 && params.codec != VideoCodec::H264 {
            PixelFormat::P010
        } else {
            PixelFormat::Nv12
        };
        cfg.frame_rate = (fps, 1);
        match params.nvenc_profile {
            NvencProfile::MaxFps => {
                // Dedicated NVENC ASIC with HighQuality VBV (zero AQ/Lookahead load on 3D gaming
                // cores -> <1% FPS impact). Scales preset smoothly so 60–120 FPS gets maximum P4
                // clarity while 144–240+ FPS stays safely inside its tight per-frame time budget.
                cfg.preset = if fps <= 120 {
                    Preset::P4
                } else if fps <= 180 {
                    Preset::P3
                } else {
                    Preset::P2
                };
                cfg.tuning = Tuning::HighQuality;
                cfg.spatial_aq = None;
                cfg.temporal_aq = Some(false);
            }
            NvencProfile::Balanced => {
                cfg.preset = Preset::P4;
                cfg.tuning = Tuning::HighQuality;
                cfg.spatial_aq = Some(2);
                cfg.temporal_aq = Some(false);
            }
            NvencProfile::Quality => {
                cfg.preset = Preset::P4;
                cfg.tuning = Tuning::HighQuality;
                cfg.spatial_aq = Some(2);
                cfg.temporal_aq = Some(true);
            }
        }
        cfg.rate_control = RateControl::vbr(avg_bps, max_bps);
        // Fixed 2-second GOP for crisp Instant Replay (`Alt+F10`) slicing.
        cfg.gop_length = Some(fps.saturating_mul(2));
        // Zero B-frames keeps Instant Replay latency minimal and DTS == PTS cleanly.
        cfg.b_frames = Some(0);

        match params.codec {
            VideoCodec::H264 => {
                cfg.h264.picture_timing_sei = Some(true);
            }
            VideoCodec::Hevc => {
                cfg.hevc.picture_timing_sei = Some(true);
            }
            VideoCodec::Av1 => {
                cfg.av1.timing_info = Some(true);
            }
        }

        let encoder = NvEncoder::with_d3d11(&cfg, &nv_d3d).map_err(|e| {
            let msg = format!("{e:?}");
            if msg.contains("UnsupportedConfig") {
                EncoderError::UnsupportedCodec(format!("NVENC {:?}: {e}", params.codec))
            } else {
                EncoderError::InitFailed(format!("NVENC {:?}: {e} ({msg})", params.codec))
            }
        })?;

        let param_sets = encoder.parameter_sets().unwrap_or_default();

        crate::log_info!(
            Subsystem::Encoder,
            "Initialized direct NVENC ({:?}, profile={:?}, {}x{}@{}fps, {} kbps VBR, gop={}, hdr10={}, param_sets={} B)",
            params.codec,
            params.nvenc_profile,
            width,
            height,
            fps,
            params.bitrate_kbps,
            encoder.gop_length(),
            params.is_hdr10,
            param_sets.len()
        );

        Ok(Self {
            encoder,
            codec: params.codec,
            width,
            height,
            fps,
            is_hdr10: params.is_hdr10,
            extra_data: Arc::from(param_sets),
        })
    }

    fn convert_packet(pkt: rusty_nvenc::Packet, fallback_dur_100ns: i64) -> EncodedVideoPacket {
        let dur = if pkt.duration > 0 {
            pkt.duration as i64
        } else {
            fallback_dur_100ns
        };
        EncodedVideoPacket {
            data: Arc::from(pkt.data),
            pts_100ns: pkt.pts as i64,
            dts_100ns: pkt.dts,
            duration_100ns: dur,
            is_keyframe: pkt.keyframe,
        }
    }
}

impl VideoEncoder for NvencEncoder {
    fn backend_name(&self) -> &'static str {
        match self.codec {
            VideoCodec::Av1 => "Аппаратный NVENC (AV1)",
            VideoCodec::Hevc => "Аппаратный NVENC (HEVC)",
            VideoCodec::H264 => "Аппаратный NVENC (H.264)",
        }
    }

    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn codec_config(&self) -> VideoCodecConfig {
        VideoCodecConfig {
            codec: self.codec,
            width: self.width,
            height: self.height,
            fps_num: self.fps,
            fps_den: 1,
            is_hdr10: self.is_hdr10,
            extra_data: Arc::clone(&self.extra_data),
        }
    }

    fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_100ns: i64,
        duration_100ns: i64,
        force_idr: bool,
    ) -> Result<Vec<EncodedVideoPacket>, EncoderError> {
        // SAFETY: `texture` is a valid VRAM NV12/P010 `ID3D11Texture2D` on the same D3D11 device.
        let nv_tex = unsafe { D3d11Texture::from_raw(texture.as_raw()) }
            .map_err(|e| EncoderError::EncodeFailed(format!("D3d11Texture::from_raw: {e}")))?;

        let mut frame = TextureFrame::new(&nv_tex, pts_100ns.max(0) as u64);
        frame.duration = duration_100ns.max(1) as u64;
        frame.force_keyframe = force_idr;

        let mut out = Vec::with_capacity(2);
        if let Some(pkt) = self
            .encoder
            .encode_texture(&frame)
            .map_err(|e| classify_nvenc_error("encode_texture", e))?
        {
            out.push(Self::convert_packet(pkt, duration_100ns));
        }

        while let Some(pkt) = self
            .encoder
            .receive_packet_now()
            .map_err(|e| classify_nvenc_error("receive_packet_now", e))?
        {
            out.push(Self::convert_packet(pkt, duration_100ns));
        }

        Ok(out)
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>, EncoderError> {
        self.encoder
            .finish()
            .map_err(|e| classify_nvenc_error("finish", e))?;
        let mut out = Vec::new();
        while let Some(pkt) = self
            .encoder
            .receive_packet()
            .map_err(|e| classify_nvenc_error("receive_packet(flush)", e))?
        {
            out.push(Self::convert_packet(pkt, 0));
        }
        Ok(out)
    }
}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        self.encoder.release_textures();
    }
}

fn classify_nvenc_error(op: &str, err: rusty_nvenc::Error) -> EncoderError {
    let text = format!("{op}: {err} ({err:?})");
    if text.contains("DeviceRemoved") || text.contains("DEVICE_REMOVED") || text.contains("Reset") {
        EncoderError::DeviceLost(text)
    } else {
        EncoderError::EncodeFailed(text)
    }
}
