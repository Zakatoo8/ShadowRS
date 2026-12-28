//! Video encoding pipeline: GPU color conversion (`d3d_convert`), direct NVENC (`nvenc`,
//! primary for AV1/HEVC/H.264 on NVIDIA GPUs), Media Foundation HW MFT (`mf_video`, fallback),
//! and faststart ISO-BMFF MP4 muxing (`mp4_mux`).

pub mod d3d_convert;
pub mod mf_audio;
pub mod mf_video;
pub mod mp4_mux;
pub mod mp4_trim;
pub mod nvenc;

use std::sync::Arc;

use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};

use crate::config::{NvencProfile, VideoCodec};
use crate::logging::Subsystem;
use crate::ring_buffer::VideoCodecConfig;

#[derive(Debug, Clone)]
pub struct VideoEncoderParams {
    pub codec: VideoCodec,
    pub nvenc_profile: NvencProfile,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub is_hdr10: bool,
}

#[derive(Debug, Clone)]
pub struct EncodedVideoPacket {
    pub data: Arc<[u8]>,
    pub pts_100ns: i64,
    pub dts_100ns: i64,
    pub duration_100ns: i64,
    pub is_keyframe: bool,
}

#[derive(Debug, Clone)]
pub enum EncoderError {
    InitFailed(String),
    UnsupportedCodec(String),
    EncodeFailed(String),
    DeviceLost(String),
}

impl std::fmt::Display for EncoderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InitFailed(m) => write!(f, "video encoder init failed: {m}"),
            Self::UnsupportedCodec(m) => write!(f, "unsupported video codec: {m}"),
            Self::EncodeFailed(m) => write!(f, "video encode failed: {m}"),
            Self::DeviceLost(m) => write!(f, "D3D11 device lost during encode: {m}"),
        }
    }
}

impl std::error::Error for EncoderError {}

/// Unified hardware video encoder interface accepting VRAM-resident `NV12` / `P010` textures.
pub trait VideoEncoder: Send {
    fn backend_name(&self) -> &'static str;
    fn codec(&self) -> VideoCodec;
    fn codec_config(&self) -> VideoCodecConfig;
    fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_100ns: i64,
        duration_100ns: i64,
        force_idr: bool,
    ) -> Result<Vec<EncodedVideoPacket>, EncoderError>;
    fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>, EncoderError>;
}

/// Builds the best available hardware video encoder for the current GPU:
/// 1. Direct NVENC (`nvEncodeAPI64.dll`) with requested codec (automatic AV1 -> HEVC -> H.264
///    capability fallback if an older NVIDIA GPU lacks AV1/HEVC).
/// 2. Media Foundation HW/Sync MFT H.264 fallback if NVENC is unavailable.
pub fn create_video_encoder(
    device: &ID3D11Device,
    params: &VideoEncoderParams,
) -> Result<Box<dyn VideoEncoder>, EncoderError> {
    let codec_order = match params.codec {
        VideoCodec::Av1 => [VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
        VideoCodec::Hevc => [VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1],
        VideoCodec::H264 => [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1],
    };

    let mut last_nvenc_err: Option<EncoderError> = None;
    for codec in codec_order {
        let mut attempt = params.clone();
        attempt.codec = codec;
        match nvenc::NvencEncoder::new(device, &attempt) {
            Ok(enc) => {
                if codec != params.codec {
                    crate::log_warn!(
                        Subsystem::Encoder,
                        "Requested NVENC codec {:?} unavailable; fell back to {:?}",
                        params.codec,
                        codec
                    );
                }
                return Ok(Box::new(enc));
            }
            Err(err) => {
                crate::log_warn!(
                    Subsystem::Encoder,
                    "NVENC init for {:?} failed: {err}",
                    codec
                );
                last_nvenc_err = Some(err);
                // If NVENC driver itself is absent, no need to probe other NVENC codecs.
                if matches!(last_nvenc_err, Some(EncoderError::InitFailed(ref s)) if s.contains("NoDriver") || s.contains("Unsupported")) {
                    break;
                }
            }
        }
    }

    crate::log_warn!(
        Subsystem::Encoder,
        "NVENC unavailable ({}); falling back to Media Foundation H.264 MFT",
        last_nvenc_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".into())
    );

    let mut mf_params = params.clone();
    mf_params.codec = VideoCodec::H264;
    let mf = mf_video::MfVideoEncoder::new(device, &mf_params)?;
    Ok(Box::new(mf))
}
