//! 48 kHz stereo PCM resampler + Media Foundation AAC-LC audio encoder (`mf_audio`).
//!
//! Normalizes arbitrary WASAPI input sample rates/channel layouts into continuous 48 kHz
//! stereo 16-bit PCM, applies gain/mute without dropping timeline continuity, and encodes
//! raw AAC-LC access units (1024 samples/frame) with QPC 100-ns timestamps for MP4 `mp4a`.

use std::sync::Arc;

use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaType, IMFSample, IMFTransform, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFShutdown, MFStartup, MFTEnumEx, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFMediaType_Audio, MFSTARTUP_NOSOCKET, MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA, MF_VERSION,
};
use windows::Win32::System::Com::CoTaskMemFree;

use crate::clock::TICKS_PER_SECOND;
use crate::logging::Subsystem;
use crate::platform::win32::Win32Error;
use crate::ring_buffer::AudioCodecConfig;

pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const TARGET_CHANNELS: u16 = 2;
pub const AAC_FRAME_SAMPLES: usize = 1024;
/// Exact duration of one 1024-sample AAC-LC frame at 48 kHz in 100-ns ticks (`213_333` = 21.333 ms).
pub const AAC_FRAME_DURATION_100NS: i64 =
    (AAC_FRAME_SAMPLES as i64 * TICKS_PER_SECOND) / (TARGET_SAMPLE_RATE as i64);

#[derive(Debug, Clone)]
pub enum AudioEncoderError {
    InitFailed(String),
    EncodeFailed(String),
}

impl std::fmt::Display for AudioEncoderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InitFailed(m) => write!(f, "audio AAC encoder init failed: {m}"),
            Self::EncodeFailed(m) => write!(f, "audio AAC encode failed: {m}"),
        }
    }
}

impl std::error::Error for AudioEncoderError {}

#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub data: Arc<[u8]>,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
}

/// Builds a standard 2-byte ISO/IEC 14496-3 `AudioSpecificConfig` for AAC-LC.
pub fn build_aac_lc_audio_specific_config(sample_rate: u32, channels: u16) -> [u8; 2] {
    let freq_idx: u8 = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        _ => 3, // default 48 kHz
    };
    let object_type: u8 = 2; // AAC-LC
    let ch_cfg: u8 = (channels as u8).clamp(1, 7);
    let b0 = (object_type << 3) | (freq_idx >> 1);
    let b1 = ((freq_idx & 1) << 7) | (ch_cfg << 3);
    [b0, b1]
}

/// Stateful linear stereo resampler converting arbitrary input sample rate & channel count
/// into continuous 48 kHz stereo `i16` PCM without boundary clicks.
pub struct AudioResampler48k {
    src_rate: u32,
    src_channels: u16,
    phase: f64,
    prev_stereo: [f32; 2],
    has_prev: bool,
}

impl AudioResampler48k {
    pub fn new(src_rate: u32, src_channels: u16) -> Self {
        Self {
            src_rate: src_rate.max(8_000),
            src_channels: src_channels.max(1),
            phase: 0.0,
            prev_stereo: [0.0, 0.0],
            has_prev: false,
        }
    }

    pub fn reset(&mut self, src_rate: u32, src_channels: u16) {
        self.src_rate = src_rate.max(8_000);
        self.src_channels = src_channels.max(1);
        self.phase = 0.0;
        self.prev_stereo = [0.0, 0.0];
        self.has_prev = false;
    }

    /// Converts interleaved `f32` input samples (`src_rate`, `src_channels`) into interleaved
    /// 48 kHz stereo `i16` samples, applying `volume` (`0.0..=2.0`) and `muted` (emitting
    /// exact silence while preserving exact output sample count).
    pub fn process_to_i16_stereo(
        &mut self,
        input: &[f32],
        volume: f32,
        muted: bool,
    ) -> Vec<i16> {
        let ch = self.src_channels as usize;
        let in_frames = input.len() / ch;
        if in_frames == 0 {
            return Vec::new();
        }

        let gain = if muted || !volume.is_finite() {
            0.0f32
        } else {
            volume.clamp(0.0, 2.0)
        };

        // Fast exact 1:1 path when input is already 48 kHz.
        if self.src_rate == TARGET_SAMPLE_RATE {
            let mut out = Vec::with_capacity(in_frames * 2);
            if gain == 0.0 {
                out.resize(in_frames * 2, 0);
                self.prev_stereo = [0.0, 0.0];
                self.has_prev = true;
                return out;
            }
            for f in 0..in_frames {
                let [l, r] = mix_frame_to_stereo(&input[f * ch..(f + 1) * ch], ch);
                out.push(f32_to_i16(l * gain));
                out.push(f32_to_i16(r * gain));
                self.prev_stereo = [l, r];
            }
            self.has_prev = true;
            return out;
        }

        // Convert input frames to stereo float first.
        let mut stereo_in = Vec::with_capacity(in_frames);
        if gain == 0.0 {
            stereo_in.resize(in_frames, [0.0f32; 2]);
        } else {
            for f in 0..in_frames {
                stereo_in.push(mix_frame_to_stereo(&input[f * ch..(f + 1) * ch], ch));
            }
        }

        let step = (self.src_rate as f64) / (TARGET_SAMPLE_RATE as f64);
        let est_out = ((in_frames as f64 / step).ceil() as usize) + 4;
        let mut out = Vec::with_capacity(est_out * 2);

        let mut pos = self.phase;
        let len_f = stereo_in.len() as f64;

        while pos < len_f {
            let idx = pos.floor() as isize;
            let frac = (pos - idx as f64) as f32;

            let s0 = if idx < 0 {
                if self.has_prev {
                    self.prev_stereo
                } else {
                    stereo_in[0]
                }
            } else {
                stereo_in[idx as usize]
            };
            let s1 = if idx + 1 < stereo_in.len() as isize {
                stereo_in[(idx + 1) as usize]
            } else {
                stereo_in[stereo_in.len() - 1]
            };

            let l = (s0[0] + (s1[0] - s0[0]) * frac) * gain;
            let r = (s0[1] + (s1[1] - s0[1]) * frac) * gain;
            out.push(f32_to_i16(l));
            out.push(f32_to_i16(r));

            pos += step;
        }

        self.phase = pos - len_f;
        self.prev_stereo = *stereo_in.last().unwrap_or(&[0.0, 0.0]);
        self.has_prev = true;
        out
    }
}

#[inline]
fn mix_frame_to_stereo(frame: &[f32], ch: usize) -> [f32; 2] {
    match ch {
        1 => [frame[0], frame[0]],
        2 => [frame[0], frame[1]],
        // Standard Windows 5.1/7.1 channel order: FL, FR, FC, LFE, BL, BR, (SL, SR).
        n if n >= 6 => {
            let fl = frame[0];
            let fr = frame[1];
            let fc = frame[2] * std::f32::consts::FRAC_1_SQRT_2;
            let bl = frame[4] * 0.5;
            let br = frame[5] * 0.5;
            let (sl, sr) = if n >= 8 {
                (frame[6] * 0.5, frame[7] * 0.5)
            } else {
                (0.0, 0.0)
            };
            [fl + fc + bl + sl, fr + fc + br + sr]
        }
        _ => [frame[0], frame[1]],
    }
}

#[inline]
fn f32_to_i16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    let clamped = sample.clamp(-1.0, 1.0);
    (clamped * 32767.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

struct MfAudioStartupGuard;

impl MfAudioStartupGuard {
    fn init() -> Result<Self, AudioEncoderError> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(|e| {
            AudioEncoderError::InitFailed(Win32Error::from_windows_err("MFStartup(audio)", e).to_string())
        })?;
        Ok(Self)
    }
}

impl Drop for MfAudioStartupGuard {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

/// Media Foundation AAC-LC encoder (48 kHz stereo) emitting raw AAC access units stamped in
/// the unified 100-ns QPC timeline.
pub struct MfAacEncoder {
    _mf_guard: MfAudioStartupGuard,
    transform: IMFTransform,
    mft_provides_output_samples: bool,
    output_buffer_size: u32,
    bitrate_bps: u32,
    audio_specific_config: Arc<[u8]>,
    pcm_fifo: Vec<i16>,
    /// QPC 100-ns timestamp corresponding to `pcm_fifo[0]`.
    fifo_head_qpc_100ns: Option<i64>,
}

// SAFETY: Owned exclusively by its dedicated MTA audio capture+encode worker thread.
unsafe impl Send for MfAacEncoder {}

impl MfAacEncoder {
    /// Creates a Media Foundation AAC-LC encoder at `48 000 Hz`, stereo, `bitrate_bps`
    /// (Microsoft AAC MFT supports 96_000, 128_000, 160_000, 192_000 bps).
    pub fn new(bitrate_bps: u32) -> Result<Self, AudioEncoderError> {
        let mf_guard = MfAudioStartupGuard::init()?;

        // Snap to officially supported Microsoft Media Foundation AAC-LC stereo bitrates.
        let snapped_bps = match bitrate_bps {
            0..=112_000 => 96_000,
            112_001..=144_000 => 128_000,
            144_001..=176_000 => 160_000,
            _ => 192_000,
        };

        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_PCM,
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_AAC,
        };

        let transform = activate_first_aac_mft(&in_info, &out_info)?;

        // Input type: 48 kHz, 2ch, 16-bit PCM.
        let in_type: IMFMediaType = unsafe { MFCreateMediaType() }.map_err(|e| {
            AudioEncoderError::InitFailed(
                Win32Error::from_windows_err("MFCreateMediaType(AAC in)", e).to_string(),
            )
        })?;
        let block_align = (TARGET_CHANNELS as u32) * 2;
        let avg_bytes_in = TARGET_SAMPLE_RATE * block_align;
        unsafe {
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .and_then(|_| in_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM))
                .and_then(|_| in_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16))
                .and_then(|_| in_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, TARGET_SAMPLE_RATE))
                .and_then(|_| in_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, TARGET_CHANNELS as u32))
                .and_then(|_| in_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align))
                .and_then(|_| in_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_in))
        }
        .map_err(|e| {
            AudioEncoderError::InitFailed(
                Win32Error::from_windows_err("SetInputType attrs(AAC)", e).to_string(),
            )
        })?;

        unsafe { transform.SetInputType(0, &in_type, 0) }.map_err(|e| {
            AudioEncoderError::InitFailed(
                Win32Error::from_windows_err("IMFTransform::SetInputType(AAC)", e).to_string(),
            )
        })?;

        // Output type: raw AAC-LC (payload type 0 = raw frames for MP4 mp4a).
        let out_type: IMFMediaType = unsafe { MFCreateMediaType() }.map_err(|e| {
            AudioEncoderError::InitFailed(
                Win32Error::from_windows_err("MFCreateMediaType(AAC out)", e).to_string(),
            )
        })?;
        unsafe {
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .and_then(|_| out_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC))
                .and_then(|_| out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16))
                .and_then(|_| out_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, TARGET_SAMPLE_RATE))
                .and_then(|_| out_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, TARGET_CHANNELS as u32))
                .and_then(|_| out_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, snapped_bps / 8))
                .and_then(|_| out_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0))
                .and_then(|_| out_type.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29))
        }
        .map_err(|e| {
            AudioEncoderError::InitFailed(
                Win32Error::from_windows_err("SetOutputType attrs(AAC)", e).to_string(),
            )
        })?;

        unsafe { transform.SetOutputType(0, &out_type, 0) }.map_err(|e| {
            AudioEncoderError::InitFailed(
                Win32Error::from_windows_err("IMFTransform::SetOutputType(AAC)", e).to_string(),
            )
        })?;

        // Extract AudioSpecificConfig from negotiated output type's MF_MT_USER_DATA (skipping
        // 12-byte HEAACWAVEINFO prefix), falling back cleanly to ISO 14496-3 [0x11, 0x90].
        let asc = extract_asc_from_mft(&transform)
            .unwrap_or_else(|| build_aac_lc_audio_specific_config(TARGET_SAMPLE_RATE, TARGET_CHANNELS).to_vec());

        let stream_info = unsafe { transform.GetOutputStreamInfo(0) }.map_err(|e| {
            AudioEncoderError::InitFailed(
                Win32Error::from_windows_err("GetOutputStreamInfo(AAC)", e).to_string(),
            )
        })?;
        let mft_provides_output_samples =
            (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_buffer_size = stream_info.cbSize.max(4096);

        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .and_then(|_| transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))
        }
        .map_err(|e| {
            AudioEncoderError::InitFailed(
                Win32Error::from_windows_err("MFT_MESSAGE_START(AAC)", e).to_string(),
            )
        })?;

        crate::log_info!(
            Subsystem::Encoder,
            "Initialized Media Foundation AAC-LC encoder (48kHz stereo, {} kbps, ASC={:02X?})",
            snapped_bps / 1000,
            asc
        );

        Ok(Self {
            _mf_guard: mf_guard,
            transform,
            mft_provides_output_samples,
            output_buffer_size,
            bitrate_bps: snapped_bps,
            audio_specific_config: Arc::from(asc),
            pcm_fifo: Vec::with_capacity(AAC_FRAME_SAMPLES * 4),
            fifo_head_qpc_100ns: None,
        })
    }

    pub fn codec_config(&self) -> AudioCodecConfig {
        AudioCodecConfig {
            sample_rate: TARGET_SAMPLE_RATE,
            channels: TARGET_CHANNELS,
            bitrate_bps: self.bitrate_bps,
            audio_specific_config: Arc::clone(&self.audio_specific_config),
        }
    }

    /// Feeds interleaved 48 kHz stereo `i16` PCM samples stamped with `chunk_qpc_100ns`
    /// and returns any newly completed raw AAC-LC packets.
    ///
    /// Detects large QPC discontinuities (> 120 ms, e.g. after device reconnect) and re-anchors
    /// the FIFO head timestamp so audio never drifts relative to video.
    pub fn encode_pcm_i16(
        &mut self,
        pcm_stereo_i16: &[i16],
        chunk_qpc_100ns: i64,
    ) -> Result<Vec<EncodedAudioPacket>, AudioEncoderError> {
        if pcm_stereo_i16.is_empty() {
            return Ok(Vec::new());
        }

        let fifo_frames = self.pcm_fifo.len() / 2;
        if let Some(head) = self.fifo_head_qpc_100ns {
            let expected_chunk_pts =
                head + ((fifo_frames as i64 * TICKS_PER_SECOND) / TARGET_SAMPLE_RATE as i64);
            let drift = chunk_qpc_100ns.saturating_sub(expected_chunk_pts).abs();
            // Re-anchor smoothly if drift exceeds 120 ms (e.g. device hot-swap or wake from sleep).
            if drift > 1_200_000 {
                self.pcm_fifo.clear();
                self.fifo_head_qpc_100ns = Some(chunk_qpc_100ns);
            }
        } else {
            self.fifo_head_qpc_100ns = Some(chunk_qpc_100ns);
        }

        self.pcm_fifo.extend_from_slice(pcm_stereo_i16);

        let frame_i16_len = AAC_FRAME_SAMPLES * (TARGET_CHANNELS as usize);
        let mut packets = Vec::new();

        while self.pcm_fifo.len() >= frame_i16_len {
            let pts = self.fifo_head_qpc_100ns.unwrap_or(chunk_qpc_100ns);
            let frame_slice: Vec<i16> = self.pcm_fifo.drain(..frame_i16_len).collect();
            self.fifo_head_qpc_100ns = Some(pts + AAC_FRAME_DURATION_100NS);

            self.submit_pcm_frame(&frame_slice, pts)?;
            while let Some(pkt) = self.pull_one_output()? {
                packets.push(pkt);
            }
        }

        Ok(packets)
    }

    pub fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>, AudioEncoderError> {
        let _ = unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
        };
        let _ = unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
        };
        let mut out = Vec::new();
        for _ in 0..16 {
            match self.pull_one_output() {
                Ok(Some(pkt)) => out.push(pkt),
                _ => break,
            }
        }
        Ok(out)
    }

    fn submit_pcm_frame(&self, samples: &[i16], pts_100ns: i64) -> Result<(), AudioEncoderError> {
        let byte_len = samples.len() * 2;
        let buffer = unsafe { MFCreateMemoryBuffer(byte_len as u32) }
            .map_err(|e| AudioEncoderError::EncodeFailed(format!("MFCreateMemoryBuffer: {e}")))?;

        let mut dst_ptr: *mut u8 = std::ptr::null_mut();
        unsafe { buffer.Lock(&mut dst_ptr, None, None) }
            .map_err(|e| AudioEncoderError::EncodeFailed(format!("IMFMediaBuffer::Lock: {e}")))?;
        unsafe {
            std::ptr::copy_nonoverlapping(samples.as_ptr() as *const u8, dst_ptr, byte_len);
            buffer.Unlock().and_then(|_| buffer.SetCurrentLength(byte_len as u32))
        }
        .map_err(|e| AudioEncoderError::EncodeFailed(format!("IMFMediaBuffer write: {e}")))?;

        let sample: IMFSample = unsafe { MFCreateSample() }
            .map_err(|e| AudioEncoderError::EncodeFailed(format!("MFCreateSample: {e}")))?;
        unsafe {
            sample
                .AddBuffer(&buffer)
                .and_then(|_| sample.SetSampleTime(pts_100ns))
                .and_then(|_| sample.SetSampleDuration(AAC_FRAME_DURATION_100NS))
        }
        .map_err(|e| AudioEncoderError::EncodeFailed(format!("IMFSample setup: {e}")))?;

        unsafe { self.transform.ProcessInput(0, &sample, 0) }
            .map_err(|e| AudioEncoderError::EncodeFailed(format!("ProcessInput(AAC): {e}")))
    }

    fn pull_one_output(&self) -> Result<Option<EncodedAudioPacket>, AudioEncoderError> {
        let mut out_sample: Option<IMFSample> = if self.mft_provides_output_samples {
            None
        } else {
            let s = unsafe { MFCreateSample() }
                .map_err(|e| AudioEncoderError::EncodeFailed(format!("MFCreateSample(out): {e}")))?;
            let buf = unsafe { MFCreateMemoryBuffer(self.output_buffer_size) }.map_err(|e| {
                AudioEncoderError::EncodeFailed(format!("MFCreateMemoryBuffer(out): {e}"))
            })?;
            unsafe { s.AddBuffer(&buf) }
                .map_err(|e| AudioEncoderError::EncodeFailed(format!("AddBuffer(out): {e}")))?;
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

        let produced = unsafe { std::mem::ManuallyDrop::take(&mut output_buffers[0].pSample) };
        let _events = unsafe { std::mem::ManuallyDrop::take(&mut output_buffers[0].pEvents) };

        match res {
            Ok(()) => {
                let Some(sample) = produced else {
                    return Ok(None);
                };
                let pts = unsafe { sample.GetSampleTime() }.unwrap_or(0);
                let dur = unsafe { sample.GetSampleDuration() }.unwrap_or(AAC_FRAME_DURATION_100NS);
                let buf = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| {
                    AudioEncoderError::EncodeFailed(format!("ConvertToContiguousBuffer: {e}"))
                })?;

                let mut ptr: *mut u8 = std::ptr::null_mut();
                let mut cur_len: u32 = 0;
                unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len)) }
                    .map_err(|e| AudioEncoderError::EncodeFailed(format!("Lock(out): {e}")))?;
                let bytes = if ptr.is_null() || cur_len == 0 {
                    Vec::new()
                } else {
                    unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) }.to_vec()
                };
                let _ = unsafe { buf.Unlock() };

                if bytes.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(EncodedAudioPacket {
                        data: Arc::from(bytes),
                        pts_100ns: pts,
                        duration_100ns: dur,
                    }))
                }
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) => Err(AudioEncoderError::EncodeFailed(format!(
                "ProcessOutput(AAC): {e}"
            ))),
        }
    }
}

fn activate_first_aac_mft(
    in_info: &MFT_REGISTER_TYPE_INFO,
    out_info: &MFT_REGISTER_TYPE_INFO,
) -> Result<IMFTransform, AudioEncoderError> {
    let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    let mut pp_activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;

    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            flags,
            Some(in_info),
            Some(out_info),
            &mut pp_activates,
            &mut count,
        )
    }
    .map_err(|e| {
        AudioEncoderError::InitFailed(Win32Error::from_windows_err("MFTEnumEx(AAC)", e).to_string())
    })?;

    if count == 0 || pp_activates.is_null() {
        return Err(AudioEncoderError::InitFailed(
            "MFTEnumEx found no AAC audio encoder MFT".into(),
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
        AudioEncoderError::InitFailed("AAC MFT(s) found but could not be activated".into())
    })
}

fn extract_asc_from_mft(transform: &IMFTransform) -> Option<Vec<u8>> {
    let out_type = unsafe { transform.GetOutputCurrentType(0) }.ok()?;
    let blob_len = unsafe { out_type.GetBlobSize(&MF_MT_USER_DATA) }.ok()? as usize;
    // Microsoft AAC MFT stores a 12-byte HEAACWAVEINFO prefix followed by AudioSpecificConfig.
    if blob_len <= 12 {
        return None;
    }
    let mut blob = vec![0u8; blob_len];
    unsafe { out_type.GetBlob(&MF_MT_USER_DATA, &mut blob, None) }.ok()?;
    Some(blob[12..].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::com::ComGuard;

    #[test]
    fn builds_spec_accurate_aac_lc_audio_specific_config() {
        assert_eq!(build_aac_lc_audio_specific_config(48_000, 2), [0x11, 0x90]);
        assert_eq!(build_aac_lc_audio_specific_config(44_100, 2), [0x12, 0x10]);
        assert_eq!(build_aac_lc_audio_specific_config(48_000, 1), [0x11, 0x88]);
    }

    #[test]
    fn resampler_handles_44100_to_48000_mono_surround_and_mute_continuity() {
        // 1. 44.1 kHz mono -> 48 kHz stereo: 4410 frames (100 ms) -> ~4800 stereo frames (9600 i16).
        let mut r = AudioResampler48k::new(44_100, 1);
        let mono: Vec<f32> = (0..4410).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        let out = r.process_to_i16_stereo(&mono, 1.0, false);
        let out_frames = out.len() / 2;
        assert!(
            (4798..=4802).contains(&out_frames),
            "expected ~4800 frames for 100ms @ 48kHz, got {out_frames}"
        );
        // Mono duplicated equally to L and R.
        assert_eq!(out[100], out[101]);

        // 2. Mute must output exact zeros while preserving exact frame count!
        let muted = r.process_to_i16_stereo(&mono, 1.0, true);
        assert!(muted.len() / 2 >= 4798);
        assert!(muted.iter().all(|&s| s == 0));

        // 3. 5.1 surround downmix preserves center channel energy in both L and R.
        let mut r51 = AudioResampler48k::new(48_000, 6);
        let frame51 = [0.0f32, 0.0, 1.0, 0.0, 0.0, 0.0]; // Center = 1.0
        let out51 = r51.process_to_i16_stereo(&frame51, 1.0, false);
        assert_eq!(out51.len(), 2);
        assert!(out51[0] > 20_000 && out51[0] == out51[1]);
    }

    #[test]
    fn mf_aac_encoder_encodes_live_48khz_stereo_pcm_on_windows() {
        let _com = ComGuard::attach_existing_or_mta().expect("COM init");
        let mut enc = MfAacEncoder::new(192_000).expect("Windows MF AAC-LC encoder should init");
        let cfg = enc.codec_config();
        assert_eq!(cfg.sample_rate, 48_000);
        assert_eq!(cfg.channels, 2);
        assert!(cfg.audio_specific_config.len() >= 2);

        // Feed 4096 stereo frames (4 AAC frames = 85.3 ms) of 440 Hz sine wave.
        let mut pcm = Vec::with_capacity(4096 * 2);
        for i in 0..4096 {
            let s = ((i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 12_000.0) as i16;
            pcm.push(s);
            pcm.push(s);
        }
        let mut packets = enc.encode_pcm_i16(&pcm, 1_000_000).expect("encode_pcm_i16");
        packets.extend(enc.flush().expect("flush"));
        assert!(
            packets.len() >= 3,
            "expected at least 3 AAC packets from 4096 samples, got {}",
            packets.len()
        );
        assert!(packets.iter().all(|p| !p.data.is_empty()));
    }
}
