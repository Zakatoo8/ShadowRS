//! Media Foundation Hardware / Sync H.264 MFT video encoder fallback.
//!
//! Used automatically when direct NVENC is unavailable (non-NVIDIA GPU or driver error).
//! Accepts VRAM-resident `NV12` `ID3D11Texture2D` frames via `IMFDXGIDeviceManager` +
//! `MFCreateDXGISurfaceBuffer`.

use std::sync::Arc;

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType,
    IMFSample, IMFTransform, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFShutdown, MFStartup, MFTEnumEx,
    MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFSTARTUP_NOSOCKET, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFSampleExtension_CleanPoint,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformHaveOutput, METransformNeedInput,
    eAVEncH264VProfile_High,
};
use windows::Win32::System::Com::CoTaskMemFree;

use crate::config::{VideoCodec, MAX_FPS, MIN_FPS};
use crate::encode::mp4_mux::split_annex_b_nals;
use crate::encode::{EncodedVideoPacket, EncoderError, VideoEncoder, VideoEncoderParams};
use crate::logging::Subsystem;
use crate::platform::win32::Win32Error;
use crate::ring_buffer::VideoCodecConfig;

struct MfStartupGuard;

impl MfStartupGuard {
    fn init() -> Result<Self, EncoderError> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .map_err(|e| EncoderError::InitFailed(Win32Error::from_windows_err("MFStartup", e).to_string()))?;
        Ok(Self)
    }
}

impl Drop for MfStartupGuard {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

pub struct MfVideoEncoder {
    _mf_guard: MfStartupGuard,
    _dxgi_mgr: IMFDXGIDeviceManager,
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    mft_provides_output_samples: bool,
    output_buffer_size: u32,
    width: u32,
    height: u32,
    fps: u32,
    extra_data: Arc<[u8]>,
}

// SAFETY: Exclusively owned by the dedicated encode worker thread.
unsafe impl Send for MfVideoEncoder {}

impl MfVideoEncoder {
    pub fn new(device: &ID3D11Device, params: &VideoEncoderParams) -> Result<Self, EncoderError> {
        let mf_guard = MfStartupGuard::init()?;
        let width = params.width.max(2) & !1;
        let height = params.height.max(2) & !1;
        let fps = params.fps.clamp(MIN_FPS, MAX_FPS);
        let bitrate_bps = params.bitrate_kbps.clamp(1_000, 150_000).saturating_mul(1_000);

        let mut reset_token: u32 = 0;
        let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt) }.map_err(|e| {
            EncoderError::InitFailed(
                Win32Error::from_windows_err("MFCreateDXGIDeviceManager", e).to_string(),
            )
        })?;
        let dxgi_mgr = mgr_opt
            .ok_or_else(|| EncoderError::InitFailed("MFCreateDXGIDeviceManager returned null".into()))?;
        unsafe { dxgi_mgr.ResetDevice(device, reset_token) }.map_err(|e| {
            EncoderError::InitFailed(
                Win32Error::from_windows_err("IMFDXGIDeviceManager::ResetDevice", e).to_string(),
            )
        })?;

        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let transform = activate_first_encoder_mft(&input_info, &output_info)?;

        // Check whether this MFT is asynchronous and unlock it if required.
        let mut is_async = false;
        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            if unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0 {
                let _ = unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
                is_async = true;
            }
        }

        // Attach shared D3D11 device manager (best-effort for software sync fallback MFTs).
        let _ = unsafe {
            transform.ProcessMessage(
                MFT_MESSAGE_SET_D3D_MANAGER,
                dxgi_mgr.as_raw() as usize,
            )
        };

        let frame_size = pack_u64(width, height);
        let frame_rate = pack_u64(fps, 1);

        // Output type: H.264
        let out_type: IMFMediaType = unsafe { MFCreateMediaType() }.map_err(|e| {
            EncoderError::InitFailed(Win32Error::from_windows_err("MFCreateMediaType(out)", e).to_string())
        })?;
        unsafe {
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|_| out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264))
                .and_then(|_| out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps))
                .and_then(|_| out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32))
                .and_then(|_| out_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size))
                .and_then(|_| out_type.SetUINT64(&MF_MT_FRAME_RATE, frame_rate))
                .and_then(|_| out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32))
        }
        .map_err(|e| EncoderError::InitFailed(Win32Error::from_windows_err("SetOutputType attrs", e).to_string()))?;

        unsafe { transform.SetOutputType(0, &out_type, 0) }.map_err(|e| {
            EncoderError::InitFailed(Win32Error::from_windows_err("IMFTransform::SetOutputType", e).to_string())
        })?;

        // Input type: NV12
        let in_type: IMFMediaType = unsafe { MFCreateMediaType() }.map_err(|e| {
            EncoderError::InitFailed(Win32Error::from_windows_err("MFCreateMediaType(in)", e).to_string())
        })?;
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|_| in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12))
                .and_then(|_| in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32))
                .and_then(|_| in_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size))
                .and_then(|_| in_type.SetUINT64(&MF_MT_FRAME_RATE, frame_rate))
        }
        .map_err(|e| EncoderError::InitFailed(Win32Error::from_windows_err("SetInputType attrs", e).to_string()))?;

        unsafe { transform.SetInputType(0, &in_type, 0) }.map_err(|e| {
            EncoderError::InitFailed(Win32Error::from_windows_err("IMFTransform::SetInputType", e).to_string())
        })?;

        let stream_info = unsafe { transform.GetOutputStreamInfo(0) }.map_err(|e| {
            EncoderError::InitFailed(Win32Error::from_windows_err("GetOutputStreamInfo", e).to_string())
        })?;
        let mft_provides_output_samples =
            (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_buffer_size = stream_info.cbSize.max(width * height);

        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .and_then(|_| transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))
        }
        .map_err(|e| EncoderError::InitFailed(Win32Error::from_windows_err("MFT_MESSAGE_START", e).to_string()))?;

        let event_gen = if is_async {
            transform.cast::<IMFMediaEventGenerator>().ok()
        } else {
            None
        };

        crate::log_info!(
            Subsystem::Encoder,
            "Initialized Media Foundation H.264 MFT fallback ({}x{}@{}fps, {} kbps, async={})",
            width,
            height,
            fps,
            params.bitrate_kbps,
            event_gen.is_some()
        );

        Ok(Self {
            _mf_guard: mf_guard,
            _dxgi_mgr: dxgi_mgr,
            transform,
            event_gen,
            mft_provides_output_samples,
            output_buffer_size,
            width,
            height,
            fps,
            extra_data: Arc::from(Vec::new()),
        })
    }

    fn pull_one_output(&mut self) -> Result<Option<EncodedVideoPacket>, EncoderError> {
        let mut out_sample: Option<IMFSample> = if self.mft_provides_output_samples {
            None
        } else {
            let s = unsafe { MFCreateSample() }
                .map_err(|e| EncoderError::EncodeFailed(format!("MFCreateSample(out): {e}")))?;
            let buf = unsafe { MFCreateMemoryBuffer(self.output_buffer_size) }
                .map_err(|e| EncoderError::EncodeFailed(format!("MFCreateMemoryBuffer: {e}")))?;
            unsafe { s.AddBuffer(&buf) }
                .map_err(|e| EncoderError::EncodeFailed(format!("AddBuffer(out): {e}")))?;
            Some(s)
        };

        let mut output_buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(out_sample.take()),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status: u32 = 0;

        let res = unsafe { self.transform.ProcessOutput(0, &mut output_buffers, &mut status) };

        let produced_sample = unsafe { std::mem::ManuallyDrop::take(&mut output_buffers[0].pSample) };
        let _events = unsafe { std::mem::ManuallyDrop::take(&mut output_buffers[0].pEvents) };

        match res {
            Ok(()) => {
                let Some(sample) = produced_sample else {
                    return Ok(None);
                };
                let pkt = extract_mf_sample(&sample)?;
                if self.extra_data.is_empty() && pkt.is_keyframe {
                    let sps_pps = extract_h264_sps_pps(&pkt.data);
                    if !sps_pps.is_empty() {
                        self.extra_data = Arc::from(sps_pps);
                    }
                }
                Ok(Some(pkt))
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) => Err(EncoderError::EncodeFailed(format!(
                "IMFTransform::ProcessOutput: {e}"
            ))),
        }
    }
}

impl VideoEncoder for MfVideoEncoder {
    fn backend_name(&self) -> &'static str {
        "Media Foundation (H.264)"
    }

    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn codec_config(&self) -> VideoCodecConfig {
        VideoCodecConfig {
            codec: VideoCodec::H264,
            width: self.width,
            height: self.height,
            fps_num: self.fps,
            fps_den: 1,
            is_hdr10: false,
            extra_data: Arc::clone(&self.extra_data),
        }
    }

    fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_100ns: i64,
        duration_100ns: i64,
        _force_idr: bool,
    ) -> Result<Vec<EncodedVideoPacket>, EncoderError> {
        let buffer: IMFMediaBuffer = unsafe {
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)
        }
        .map_err(|e| EncoderError::EncodeFailed(format!("MFCreateDXGISurfaceBuffer: {e}")))?;

        let sample: IMFSample = unsafe { MFCreateSample() }
            .map_err(|e| EncoderError::EncodeFailed(format!("MFCreateSample: {e}")))?;
        unsafe {
            sample.AddBuffer(&buffer)
                .and_then(|_| sample.SetSampleTime(pts_100ns))
                .and_then(|_| sample.SetSampleDuration(duration_100ns.max(1)))
        }
        .map_err(|e| EncoderError::EncodeFailed(format!("IMFSample setup: {e}")))?;

        let mut packets = Vec::new();

        if let Some(ref ev_gen) = self.event_gen.clone() {
            // Async MFT event pump: drain output events until NeedInput arrives.
            loop {
                let ev = unsafe { ev_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                    .map_err(|e| EncoderError::EncodeFailed(format!("GetEvent(async MFT): {e}")))?;
                let ev_type = unsafe { ev.GetType() }
                    .map_err(|e| EncoderError::EncodeFailed(format!("IMFMediaEvent::GetType: {e}")))?;
                if ev_type == METransformNeedInput.0 as u32 {
                    unsafe { self.transform.ProcessInput(0, &sample, 0) }
                        .map_err(|e| EncoderError::EncodeFailed(format!("ProcessInput(async): {e}")))?;
                    break;
                } else if ev_type == METransformHaveOutput.0 as u32 {
                    if let Some(pkt) = self.pull_one_output()? {
                        packets.push(pkt);
                    }
                }
            }
        } else {
            unsafe { self.transform.ProcessInput(0, &sample, 0) }
                .map_err(|e| EncoderError::EncodeFailed(format!("ProcessInput(sync): {e}")))?;
            while let Some(pkt) = self.pull_one_output()? {
                packets.push(pkt);
            }
        }

        Ok(packets)
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>, EncoderError> {
        let _ = unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
        };
        let _ = unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
        };
        let mut packets = Vec::new();
        for _ in 0..64 {
            match self.pull_one_output() {
                Ok(Some(pkt)) => packets.push(pkt),
                _ => break,
            }
        }
        Ok(packets)
    }
}

fn activate_first_encoder_mft(
    input_info: &MFT_REGISTER_TYPE_INFO,
    output_info: &MFT_REGISTER_TYPE_INFO,
) -> Result<IMFTransform, EncoderError> {
    let flags = MFT_ENUM_FLAG_HARDWARE
        | MFT_ENUM_FLAG_ASYNCMFT
        | MFT_ENUM_FLAG_SYNCMFT
        | MFT_ENUM_FLAG_SORTANDFILTER;

    let mut pp_activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;

    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(input_info),
            Some(output_info),
            &mut pp_activates,
            &mut count,
        )
    }
    .map_err(|e| EncoderError::InitFailed(Win32Error::from_windows_err("MFTEnumEx", e).to_string()))?;

    if count == 0 || pp_activates.is_null() {
        return Err(EncoderError::InitFailed(
            "MFTEnumEx found no H.264 encoder MFT".into(),
        ));
    }

    let slice = unsafe { std::slice::from_raw_parts_mut(pp_activates, count as usize) };
    let mut activated: Option<IMFTransform> = None;
    for slot in slice.iter_mut() {
        if let Some(act) = slot.take() {
            if activated.is_none() {
                if let Ok(t) = unsafe { act.ActivateObject::<IMFTransform>() } {
                    activated = Some(t);
                }
            }
        }
    }
    unsafe {
        CoTaskMemFree(Some(pp_activates as *const core::ffi::c_void));
    }

    activated.ok_or_else(|| {
        EncoderError::InitFailed("Found H.264 MFT(s) but none could be activated".into())
    })
}

fn extract_mf_sample(sample: &IMFSample) -> Result<EncodedVideoPacket, EncoderError> {
    let pts = unsafe { sample.GetSampleTime() }.unwrap_or(0);
    let dur = unsafe { sample.GetSampleDuration() }.unwrap_or(166_667);
    let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;

    let buf = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|e| EncoderError::EncodeFailed(format!("ConvertToContiguousBuffer: {e}")))?;

    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut cur_len: u32 = 0;
    unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len)) }
        .map_err(|e| EncoderError::EncodeFailed(format!("IMFMediaBuffer::Lock: {e}")))?;

    let bytes = if ptr.is_null() || cur_len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) }.to_vec()
    };
    let _ = unsafe { buf.Unlock() };

    let is_keyframe = clean_point
        || split_annex_b_nals(&bytes)
            .iter()
            .any(|nal| (nal[0] & 0x1F) == 5);

    Ok(EncodedVideoPacket {
        data: Arc::from(bytes),
        pts_100ns: pts,
        dts_100ns: pts,
        duration_100ns: dur,
        is_keyframe,
    })
}

fn extract_h264_sps_pps(annex_b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in split_annex_b_nals(annex_b) {
        let t = nal[0] & 0x1F;
        if t == 7 || t == 8 {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
    }
    out
}

#[inline]
const fn pack_u64(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}
