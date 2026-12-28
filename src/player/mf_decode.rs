//! Hardware-accelerated MP4 decoder via Media Foundation `IMFSourceReader` bound to the
//! shared `ID3D11Device` (`IMFDXGIDeviceManager`, NVDEC on NVIDIA GPUs).
//!
//! Decoded video frames stay in VRAM and are copied GPU-to-GPU (`CopySubresourceRegion`) into
//! a persistent `DXGI_FORMAT_B8G8R8A8_UNORM` texture whose `ID3D11ShaderResourceView` is
//! bound directly into `egui` with zero CPU frame copies. All audio tracks (e.g. Track 0
//! System/Game and Track 1 Microphone) are decoded to interleaved 48 kHz stereo `f32`.

use std::path::Path;

use windows::core::{GUID, Interface, PCWSTR};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView, ID3D11Texture2D,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Variant::{VT_I8, VT_UI8};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType, IMFSample, IMFSourceReader,
    MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateSourceReaderFromURL,
    MFMediaType_Audio, MFMediaType_Video, MFShutdown, MFStartup, MFAudioFormat_Float,
    MFVideoFormat_ARGB32, MFVideoFormat_RGB32, MFSTARTUP_NOSOCKET, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_PRIMARIES,
    MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_MEDIASOURCE, MF_VERSION,
};

use crate::encode::mf_audio::{AudioResampler48k, TARGET_CHANNELS, TARGET_SAMPLE_RATE};
use crate::encode::mp4_trim::read_mp4_audio_track_names;
use crate::logging::Subsystem;
use crate::platform::win32::to_wide_null;

const MAX_PROBE_STREAMS: u32 = 16;
const MAX_AUDIO_TRACKS: usize = 10;

#[derive(Debug, Clone)]
pub struct DecodedMediaInfo {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub duration_100ns: i64,
    pub video_stream_index: u32,
    pub audio_stream_indices: Vec<u32>,
    /// Human-readable display name for each decoded audio track (from MP4 `hdlr` box).
    pub audio_track_names: Vec<String>,
    pub hardware_accel: bool,
    pub is_hdr10: bool,
}

impl DecodedMediaInfo {
    pub fn fps_f64(&self) -> f64 {
        if self.fps_num == 0 || self.fps_den == 0 {
            60.0
        } else {
            (self.fps_num as f64) / (self.fps_den as f64)
        }
    }

    pub fn frame_duration_100ns(&self) -> i64 {
        let fps = self.fps_f64().clamp(1.0, 240.0);
        (10_000_000.0 / fps).round() as i64
    }
}

/// A decoded video sample held until its exact presentation timestamp (`pts_100ns`) arrives,
/// preventing premature overwrites of the displayed GPU texture before pacing wait completes.
pub struct PendingVideoSample {
    sample: IMFSample,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
}

pub enum VideoReadResult {
    Frame(PendingVideoSample),
    NoData,
    EndOfStream,
}

pub enum AudioReadResult {
    Chunk {
        pts_100ns: i64,
        duration_100ns: i64,
        samples_48k_stereo: Vec<f32>,
    },
    NoData,
    EndOfStream,
}

#[derive(Debug)]
pub enum DecodedSample {
    /// A decoded video frame has been copied into the persistent D3D11 output texture.
    VideoFrame { pts_100ns: i64, duration_100ns: i64 },
    /// Stream tick or non-media event; caller may continue reading.
    NoData,
    /// Reached end of media stream.
    EndOfStream,
}

struct AudioTrackState {
    stream_index: u32,
    sample_rate: u32,
    channels: u32,
    resampler: AudioResampler48k,
}

/// Hardware-backed Media Foundation reader outputting video frames directly into a shared
/// `ID3D11Texture2D` / `ID3D11ShaderResourceView` and decoding up to 2 audio tracks to 48 kHz stereo `f32`.
pub struct MfVideoDecoder {
    mf_started: bool,
    dxgi_manager: Option<IMFDXGIDeviceManager>,
    reader: Option<IMFSourceReader>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output_tex: ID3D11Texture2D,
    output_srv: ID3D11ShaderResourceView,
    output_format: DXGI_FORMAT,
    srv_version: u64,
    info: DecodedMediaInfo,
    video_stride: i32,
    audio_tracks: Vec<AudioTrackState>,
    cpu_flip_scratch: Vec<u8>,
}

impl MfVideoDecoder {
    /// Opens `path` using `IMFSourceReader` bound to the shared `ID3D11Device`.
    /// Must be called on a COM MTA thread.
    pub fn open(
        path: &Path,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Self, String> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .map_err(|e| format!("MFStartup failed: {e}"))?;

        let init = Self::open_inner(path, device, context);
        if init.is_err() {
            unsafe {
                let _ = MFShutdown();
            }
        }
        init
    }

    fn open_inner(
        path: &Path,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Self, String> {
        // 1. Bind shared D3D11 device into IMFDXGIDeviceManager for zero-copy NVDEC output.
        let mut reset_token: u32 = 0;
        let mut manager_opt: Option<IMFDXGIDeviceManager> = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager_opt) }
            .map_err(|e| format!("MFCreateDXGIDeviceManager failed: {e}"))?;
        let dxgi_manager = manager_opt
            .ok_or_else(|| "MFCreateDXGIDeviceManager returned null".to_string())?;
        unsafe { dxgi_manager.ResetDevice(device, reset_token) }
            .map_err(|e| format!("IMFDXGIDeviceManager::ResetDevice failed: {e}"))?;

        // 2. Configure SourceReader for hardware decoding + GPU color conversion (NV12 -> BGRA).
        let mut attrs_opt: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut attrs_opt, 4) }
            .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
        let attrs = attrs_opt.ok_or_else(|| "MFCreateAttributes returned null".to_string())?;

        let mut hardware_accel = true;
        if let Err(err) = unsafe { attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &dxgi_manager) } {
            crate::log_warn!(
                Subsystem::Ui,
                "MF_SOURCE_READER_D3D_MANAGER set failed ({err}); falling back to CPU decode"
            );
            hardware_accel = false;
        }
        let _ = unsafe { attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1) };
        let _ = unsafe { attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1) };

        let wide = to_wide_null(&path.to_string_lossy());
        let reader = match unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs) } {
            Ok(r) => r,
            Err(hw_err) => {
                // Retry without D3D manager in case a specific codec lacks DXVA support on this GPU.
                crate::log_warn!(
                    Subsystem::Ui,
                    "HW IMFSourceReader open failed for '{}': {hw_err}; retrying software fallback",
                    path.display()
                );
                hardware_accel = false;
                let mut sw_attrs_opt: Option<IMFAttributes> = None;
                unsafe { MFCreateAttributes(&mut sw_attrs_opt, 2) }
                    .map_err(|e| format!("MFCreateAttributes(SW) failed: {e}"))?;
                let sw_attrs = sw_attrs_opt
                    .ok_or_else(|| "MFCreateAttributes(SW) returned null".to_string())?;
                let _ = unsafe {
                    sw_attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
                };
                unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &sw_attrs) }
                    .map_err(|e| format!("Failed to open '{}': {e}", path.display()))?
            }
        };

        // 3. Query container duration via presentation descriptor attribute.
        let duration_100ns = query_reader_duration_100ns(&reader);

        // 4. Discover video and audio streams.
        let mut video_stream_index: Option<u32> = None;
        let mut audio_streams: Vec<u32> = Vec::new();
        for stream_idx in 0..MAX_PROBE_STREAMS {
            let Ok(native_mt) = (unsafe { reader.GetNativeMediaType(stream_idx, 0) }) else {
                break;
            };
            let Ok(major) = (unsafe { native_mt.GetGUID(&MF_MT_MAJOR_TYPE) }) else {
                continue;
            };
            if major == MFMediaType_Video && video_stream_index.is_none() {
                video_stream_index = Some(stream_idx);
            } else if major == MFMediaType_Audio && audio_streams.len() < MAX_AUDIO_TRACKS {
                audio_streams.push(stream_idx);
            }
        }

        let video_stream_index =
            video_stream_index.ok_or_else(|| "MP4 file contains no video stream".to_string())?;

        // Detect HDR10 from native MediaType transfer/primaries (BT.2020 = 9, PQ ST.2084 = 15)
        // or container `colr`/`nclx` (9/16/9).
        let mut is_hdr10 = probe_mp4_colr_hdr10(path);
        if let Ok(native_vmt) = unsafe { reader.GetNativeMediaType(video_stream_index, 0) } {
            let tf = unsafe { native_vmt.GetUINT32(&MF_MT_TRANSFER_FUNCTION) }.unwrap_or(0);
            let prim = unsafe { native_vmt.GetUINT32(&MF_MT_VIDEO_PRIMARIES) }.unwrap_or(0);
            // MFVideoTransFunc_2084 == 15, MFVideoPrimaries_BT2020 == 9
            if tf == 15 || prim == 9 {
                is_hdr10 = true;
            }
        }

        // Deselect all streams first, then enable only discovered video + up to 2 audio tracks.
        let _ = unsafe { reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false) };
        unsafe { reader.SetStreamSelection(video_stream_index, true) }
            .map_err(|e| format!("SetStreamSelection(video) failed: {e}"))?;

        // 5. Configure video output type: prefer ARGB32 (BGRA8 with opaque alpha), fallback RGB32.
        configure_video_output_type(&reader, video_stream_index)?;

        let cur_vmt = unsafe { reader.GetCurrentMediaType(video_stream_index) }
            .map_err(|e| format!("GetCurrentMediaType(video) failed: {e}"))?;
        let frame_size = unsafe { cur_vmt.GetUINT64(&MF_MT_FRAME_SIZE) }
            .map_err(|e| format!("MF_MT_FRAME_SIZE missing: {e}"))?;
        let width = ((frame_size >> 32) as u32).max(2);
        let height = ((frame_size & 0xFFFF_FFFF) as u32).max(2);

        let (fps_num, fps_den) = unsafe { cur_vmt.GetUINT64(&MF_MT_FRAME_RATE) }
            .map(|packed| {
                let n = (packed >> 32) as u32;
                let d = (packed & 0xFFFF_FFFF) as u32;
                if n > 0 && d > 0 { (n, d) } else { (60, 1) }
            })
            .unwrap_or((60, 1));

        let video_stride = unsafe { cur_vmt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .map(|raw| raw as i32)
            .unwrap_or((width * 4) as i32);

        // 6. Configure all discovered audio streams to IEEE float PCM.
        let mut audio_tracks = Vec::new();
        for &a_idx in &audio_streams {
            if unsafe { reader.SetStreamSelection(a_idx, true) }.is_err() {
                continue;
            }
            if configure_audio_output_type(&reader, a_idx).is_err() {
                let _ = unsafe { reader.SetStreamSelection(a_idx, false) };
                continue;
            }
            let cur_amt = match unsafe { reader.GetCurrentMediaType(a_idx) } {
                Ok(mt) => mt,
                Err(_) => {
                    let _ = unsafe { reader.SetStreamSelection(a_idx, false) };
                    continue;
                }
            };
            let sample_rate = unsafe { cur_amt.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) }
                .unwrap_or(TARGET_SAMPLE_RATE);
            let channels = unsafe { cur_amt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) }
                .unwrap_or(TARGET_CHANNELS as u32);

            audio_tracks.push(AudioTrackState {
                stream_index: a_idx,
                sample_rate: sample_rate.max(8_000),
                channels: channels.clamp(1, 8),
                resampler: AudioResampler48k::new(sample_rate.max(8_000), 2),
            });
        }

        let (output_tex, output_srv) =
            create_player_output_surface(device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM)?;

        let active_audio_indices: Vec<u32> = audio_tracks.iter().map(|t| t.stream_index).collect();
        let raw_track_names = read_mp4_audio_track_names(path);
        let audio_track_names: Vec<String> = (0..active_audio_indices.len())
            .map(|idx| {
                let raw = raw_track_names.get(idx).map(String::as_str).unwrap_or("");
                normalize_track_display_name(raw, idx, active_audio_indices.len())
            })
            .collect();
        let info = DecodedMediaInfo {
            width,
            height,
            fps_num,
            fps_den,
            duration_100ns,
            video_stream_index,
            audio_stream_indices: active_audio_indices,
            audio_track_names,
            hardware_accel,
            is_hdr10,
        };

        Ok(Self {
            mf_started: true,
            dxgi_manager: Some(dxgi_manager),
            reader: Some(reader),
            device: device.clone(),
            context: context.clone(),
            output_tex,
            output_srv,
            output_format: DXGI_FORMAT_B8G8R8A8_UNORM,
            srv_version: 1,
            info,
            video_stride,
            audio_tracks,
            cpu_flip_scratch: Vec::new(),
        })
    }

    pub fn info(&self) -> &DecodedMediaInfo {
        &self.info
    }

    /// Returns a cloned handle to the persistent `ID3D11ShaderResourceView` that receives
    /// every decoded video frame via GPU-to-GPU copy.
    pub fn video_srv(&self) -> ID3D11ShaderResourceView {
        self.output_srv.clone()
    }

    pub fn srv_version(&self) -> u64 {
        self.srv_version
    }

    /// Seeks all selected streams to `pos_100ns` (clamped to `>= 0`).
    pub fn seek(&mut self, pos_100ns: i64) -> Result<(), String> {
        let Some(ref reader) = self.reader else {
            return Err("Decoder is closed".to_string());
        };
        let clamped = pos_100ns.max(0);
        let mut prop = PROPVARIANT::default();
        unsafe {
            let inner = &mut *prop.Anonymous.Anonymous;
            inner.vt = VT_I8;
            inner.Anonymous.hVal = clamped;
        }
        unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &prop) }
            .map_err(|e| format!("IMFSourceReader::SetCurrentPosition({clamped}) failed: {e}"))?;
        for track in &mut self.audio_tracks {
            track.resampler.reset(track.sample_rate, 2);
        }
        Ok(())
    }

    /// Reads the next decoded sample strictly from the video stream without overwriting the
    /// live displayed GPU texture yet. Call [`Self::present_video_sample`] right when due.
    pub fn read_next_video_sample(&mut self) -> Result<VideoReadResult, String> {
        let Some(ref reader) = self.reader else {
            return Err("Decoder is closed".to_string());
        };
        let video_idx = self.info.video_stream_index;
        let mut actual_stream: u32 = 0;
        let mut flags: u32 = 0;
        let mut timestamp: i64 = 0;
        let mut sample_opt = None;

        unsafe {
            reader.ReadSample(
                video_idx,
                0,
                Some(&mut actual_stream),
                Some(&mut flags),
                Some(&mut timestamp),
                Some(&mut sample_opt),
            )
        }
        .map_err(|e| format!("IMFSourceReader::ReadSample(video) failed: {e}"))?;

        if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0 {
            if let Ok(cur_mt) = unsafe { reader.GetCurrentMediaType(video_idx) } {
                if let Ok(raw_stride) = unsafe { cur_mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) } {
                    self.video_stride = raw_stride as i32;
                }
            }
        }

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            return Ok(VideoReadResult::EndOfStream);
        }

        let Some(sample) = sample_opt else {
            return Ok(VideoReadResult::NoData);
        };

        let dur = unsafe { sample.GetSampleDuration() }
            .unwrap_or_else(|_| self.info.frame_duration_100ns());
        Ok(VideoReadResult::Frame(PendingVideoSample {
            sample,
            pts_100ns: timestamp.max(0),
            duration_100ns: dur.max(1),
        }))
    }

    /// Copies a previously decoded [`PendingVideoSample`] into the persistent displayed GPU texture.
    pub fn present_video_sample(&mut self, pending: &PendingVideoSample) -> Result<(), String> {
        self.copy_video_sample_to_output(&pending.sample)
    }

    /// Reads the next decoded video frame and immediately copies it to the displayed GPU texture.
    pub fn read_next_video(&mut self) -> Result<DecodedSample, String> {
        match self.read_next_video_sample()? {
            VideoReadResult::Frame(pending) => {
                self.present_video_sample(&pending)?;
                Ok(DecodedSample::VideoFrame {
                    pts_100ns: pending.pts_100ns,
                    duration_100ns: pending.duration_100ns,
                })
            }
            VideoReadResult::NoData => Ok(DecodedSample::NoData),
            VideoReadResult::EndOfStream => Ok(DecodedSample::EndOfStream),
        }
    }

    /// Reads the next decoded audio chunk strictly from audio track `slot`, handling dynamic
    /// Media Foundation format updates (`MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED`) cleanly
    /// so SBR/HE-AAC or channel changes never alter playback speed.
    pub fn read_next_audio_track(&mut self, slot: usize) -> Result<AudioReadResult, String> {
        let Some(ref reader) = self.reader else {
            return Err("Decoder is closed".to_string());
        };
        let Some(stream_idx) = self.audio_tracks.get(slot).map(|t| t.stream_index) else {
            return Ok(AudioReadResult::EndOfStream);
        };

        let mut actual_stream: u32 = 0;
        let mut flags: u32 = 0;
        let mut timestamp: i64 = 0;
        let mut sample_opt = None;

        unsafe {
            reader.ReadSample(
                stream_idx,
                0,
                Some(&mut actual_stream),
                Some(&mut flags),
                Some(&mut timestamp),
                Some(&mut sample_opt),
            )
        }
        .map_err(|e| format!("IMFSourceReader::ReadSample(audio[{slot}]) failed: {e}"))?;

        if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0 {
            if let Ok(cur_mt) = unsafe { reader.GetCurrentMediaType(stream_idx) } {
                let new_rate = unsafe { cur_mt.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) }
                    .unwrap_or(self.audio_tracks[slot].sample_rate)
                    .max(8_000);
                let new_ch = unsafe { cur_mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) }
                    .unwrap_or(self.audio_tracks[slot].channels)
                    .clamp(1, 8);
                let track = &mut self.audio_tracks[slot];
                if track.sample_rate != new_rate || track.channels != new_ch {
                    track.sample_rate = new_rate;
                    track.channels = new_ch;
                    track.resampler.reset(new_rate, 2);
                }
            }
        }

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            return Ok(AudioReadResult::EndOfStream);
        }

        let Some(sample) = sample_opt else {
            return Ok(AudioReadResult::NoData);
        };

        let samples_48k_stereo = self.decode_audio_sample(slot, &sample)?;
        let frames_48k = (samples_48k_stereo.len() / 2) as i64;
        let computed_dur = (frames_48k.saturating_mul(10_000_000)) / (TARGET_SAMPLE_RATE as i64);
        let dur = unsafe { sample.GetSampleDuration() }
            .ok()
            .filter(|&d| d > 0)
            .unwrap_or(computed_dur)
            .max(computed_dur.max(1));

        Ok(AudioReadResult::Chunk {
            pts_100ns: timestamp.max(0),
            duration_100ns: dur,
            samples_48k_stereo,
        })
    }

    fn copy_video_sample_to_output(
        &mut self,
        sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    ) -> Result<(), String> {
        let buffer = unsafe { sample.GetBufferByIndex(0) }
            .or_else(|_| unsafe { sample.ConvertToContiguousBuffer() })
            .map_err(|e| format!("Video sample buffer error: {e}"))?;

        // Fast zero-copy path: NVDEC / DXVA decoded texture stays in VRAM on our shared ID3D11Device.
        if let Ok(dxgi_buf) = buffer.cast::<IMFDXGIBuffer>() {
            let mut raw_tex: *mut core::ffi::c_void = std::ptr::null_mut();
            if unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw_tex) }.is_ok()
                && !raw_tex.is_null()
            {
                let src_tex: ID3D11Texture2D = unsafe { ID3D11Texture2D::from_raw(raw_tex) };
                let subres = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);
                let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { src_tex.GetDesc(&mut src_desc) };

                // Match exact DXGI format (B8G8R8A8_UNORM vs B8G8R8X8_UNORM): D3D11 silently
                // turns CopySubresourceRegion into a no-op across different typeless families!
                if (src_desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
                    || src_desc.Format == DXGI_FORMAT_B8G8R8X8_UNORM)
                    && src_desc.Format != self.output_format
                {
                    let (new_tex, new_srv) = create_player_output_surface(
                        &self.device,
                        self.info.width,
                        self.info.height,
                        src_desc.Format,
                    )?;
                    self.output_tex = new_tex;
                    self.output_srv = new_srv;
                    self.output_format = src_desc.Format;
                    self.srv_version = self.srv_version.saturating_add(1);
                }

                let copy_w = self.info.width.min(src_desc.Width);
                let copy_h = self.info.height.min(src_desc.Height);
                if src_desc.Format == self.output_format && copy_w > 0 && copy_h > 0 {
                    let src_box = D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: copy_w,
                        bottom: copy_h,
                        back: 1,
                    };
                    unsafe {
                        self.context.CopySubresourceRegion(
                            &self.output_tex,
                            0,
                            0,
                            0,
                            0,
                            &src_tex,
                            subres,
                            Some(&src_box),
                        );
                    }
                    return Ok(());
                }
            }
        }

        // Software fallback path: upload CPU BGRA buffer directly into output_tex.
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len: u32 = 0;
        unsafe { buffer.Lock(&mut ptr, None, Some(&mut cur_len)) }
            .map_err(|e| format!("IMFMediaBuffer::Lock(video) failed: {e}"))?;

        let width = self.info.width as usize;
        let height = self.info.height as usize;
        let row_bytes = width * 4;
        let stride = self.video_stride;
        let abs_stride = stride.unsigned_abs() as usize;
        let effective_stride = if abs_stride >= row_bytes {
            abs_stride
        } else {
            row_bytes
        };

        let required = effective_stride.saturating_mul(height);
        let copy_res = if !ptr.is_null() && (cur_len as usize) >= required {
            let src = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
            if stride < 0 {
                // Bottom-up RGB32 buffer -> flip vertically into tight top-down scratch.
                let needed = row_bytes * height;
                if self.cpu_flip_scratch.len() != needed {
                    self.cpu_flip_scratch.resize(needed, 0);
                }
                for y in 0..height {
                    let src_y = height - 1 - y;
                    let src_off = src_y * effective_stride;
                    let dst_off = y * row_bytes;
                    self.cpu_flip_scratch[dst_off..dst_off + row_bytes]
                        .copy_from_slice(&src[src_off..src_off + row_bytes]);
                }
                unsafe {
                    self.context.UpdateSubresource(
                        &self.output_tex,
                        0,
                        None,
                        self.cpu_flip_scratch.as_ptr().cast(),
                        row_bytes as u32,
                        0,
                    );
                }
            } else {
                unsafe {
                    self.context.UpdateSubresource(
                        &self.output_tex,
                        0,
                        None,
                        src.as_ptr().cast(),
                        effective_stride as u32,
                        0,
                    );
                }
            }
            Ok(())
        } else {
            Err(format!(
                "Decoded CPU video buffer too small ({cur_len} < {required})"
            ))
        };

        let _ = unsafe { buffer.Unlock() };
        copy_res
    }

    fn decode_audio_sample(
        &mut self,
        slot: usize,
        sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    ) -> Result<Vec<f32>, String> {
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(|e| format!("Audio ConvertToContiguousBuffer failed: {e}"))?;

        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len: u32 = 0;
        unsafe { buffer.Lock(&mut ptr, None, Some(&mut cur_len)) }
            .map_err(|e| format!("IMFMediaBuffer::Lock(audio) failed: {e}"))?;

        let track = &mut self.audio_tracks[slot];
        let channels = track.channels as usize;
        let out = if !ptr.is_null() && cur_len >= 4 {
            let bytes = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
            let float_count = bytes.len() / 4;
            let frame_count = float_count / channels.max(1);
            let mut stereo = Vec::with_capacity(frame_count * 2);
            for f in 0..frame_count {
                let base = f * channels * 4;
                let l = f32::from_le_bytes([
                    bytes[base],
                    bytes[base + 1],
                    bytes[base + 2],
                    bytes[base + 3],
                ]);
                let r = if channels >= 2 {
                    let rb = base + 4;
                    f32::from_le_bytes([bytes[rb], bytes[rb + 1], bytes[rb + 2], bytes[rb + 3]])
                } else {
                    l
                };
                stereo.push(if l.is_finite() { l.clamp(-1.0, 1.0) } else { 0.0 });
                stereo.push(if r.is_finite() { r.clamp(-1.0, 1.0) } else { 0.0 });
            }
            if track.sample_rate == TARGET_SAMPLE_RATE {
                stereo
            } else {
                track
                    .resampler
                    .process_to_i16_stereo(&stereo, 1.0, false)
                    .into_iter()
                    .map(|s| (s as f32) / 32768.0)
                    .collect()
            }
        } else {
            Vec::new()
        };

        let _ = unsafe { buffer.Unlock() };
        Ok(out)
    }
}

impl Drop for MfVideoDecoder {
    fn drop(&mut self) {
        // Release reader & DXGI device manager explicitly BEFORE MFShutdown so file handles close immediately.
        self.reader = None;
        self.dxgi_manager = None;
        if self.mf_started {
            unsafe {
                let _ = MFShutdown();
            }
            self.mf_started = false;
        }
    }
}

fn create_player_output_surface(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView), String> {
    let tex_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex_opt: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&tex_desc, None, Some(&mut tex_opt)) }
        .map_err(|e| format!("CreateTexture2D(player output {format:?}) failed: {e}"))?;
    let output_tex =
        tex_opt.ok_or_else(|| "CreateTexture2D(player output) returned null".to_string())?;

    let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
    unsafe { device.CreateShaderResourceView(&output_tex, None, Some(&mut srv_opt)) }
        .map_err(|e| format!("CreateShaderResourceView(player output {format:?}) failed: {e}"))?;
    let output_srv = srv_opt
        .ok_or_else(|| "CreateShaderResourceView(player output) returned null".to_string())?;

    Ok((output_tex, output_srv))
}

fn configure_video_output_type(reader: &IMFSourceReader, stream_idx: u32) -> Result<(), String> {
    for subtype in [MFVideoFormat_ARGB32, MFVideoFormat_RGB32] {
        let mt: IMFMediaType = unsafe { MFCreateMediaType() }
            .map_err(|e| format!("MFCreateMediaType(video) failed: {e}"))?;
        unsafe {
            let _ = mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
            let _ = mt.SetGUID(&MF_MT_SUBTYPE, &subtype);
        }
        if unsafe { reader.SetCurrentMediaType(stream_idx, None, &mt) }.is_ok() {
            return Ok(());
        }
    }
    Err("Failed to negotiate ARGB32/RGB32 video output from IMFSourceReader".to_string())
}

fn configure_audio_output_type(reader: &IMFSourceReader, stream_idx: u32) -> Result<(), String> {
    let mt: IMFMediaType = unsafe { MFCreateMediaType() }
        .map_err(|e| format!("MFCreateMediaType(audio) failed: {e}"))?;
    unsafe {
        let _ = mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
        let _ = mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float);
        let _ = mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, TARGET_SAMPLE_RATE);
        let _ = mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, TARGET_CHANNELS as u32);
    }
    if unsafe { reader.SetCurrentMediaType(stream_idx, None, &mt) }.is_ok() {
        return Ok(());
    }

    // Fallback: request Float PCM at the stream's native sample rate / channels and resample in Rust.
    let mt_fallback: IMFMediaType = unsafe { MFCreateMediaType() }
        .map_err(|e| format!("MFCreateMediaType(audio fallback) failed: {e}"))?;
    unsafe {
        let _ = mt_fallback.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
        let _ = mt_fallback.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float);
    }
    unsafe { reader.SetCurrentMediaType(stream_idx, None, &mt_fallback) }
        .map_err(|e| format!("SetCurrentMediaType(audio) failed: {e}"))
}

fn query_reader_duration_100ns(reader: &IMFSourceReader) -> i64 {
    let Ok(prop) = (unsafe {
        reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
    }) else {
        return 0;
    };
    unsafe {
        let inner = &*prop.Anonymous.Anonymous;
        if inner.vt == VT_I8 {
            inner.Anonymous.hVal.max(0)
        } else if inner.vt == VT_UI8 {
            i64::try_from(inner.Anonymous.uhVal).unwrap_or(i64::MAX).max(0)
        } else {
            0
        }
    }
}

/// Lightweight check for an ISO-BMFF `colr`/`nclx` HDR10 signature (`9/16/9`: BT.2020 + PQ ST.2084)
/// scanning both the start (faststart `moov`) and tail (streaming `Alt+F9` `moov`) of the MP4 file.
fn probe_mp4_colr_hdr10(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    const HDR10_NCLX: &[u8] = b"colrnclx\x00\x09\x00\x10\x00\x09";

    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let file_len = f.metadata().map(|m| m.len()).unwrap_or(0);

    let mut head = vec![0u8; 64 * 1024];
    let n = f.read(&mut head).unwrap_or(0);
    if head[..n].windows(HDR10_NCLX.len()).any(|w| w == HDR10_NCLX) {
        return true;
    }

    if file_len > (64 * 1024) {
        let tail_len = file_len.min(128 * 1024);
        if f.seek(SeekFrom::End(-(tail_len as i64))).is_ok() {
            let mut tail = vec![0u8; tail_len as usize];
            let m = f.read(&mut tail).unwrap_or(0);
            if tail[..m].windows(HDR10_NCLX.len()).any(|w| w == HDR10_NCLX) {
                return true;
            }
        }
    }
    false
}

fn normalize_track_display_name(raw: &str, idx: usize, total: usize) -> String {
    let trimmed = raw.trim();
    match trimmed {
        "" | "SoundHandler" => {
            if total == 2 && idx == 0 {
                "Основной звук".to_string()
            } else if total == 2 && idx == 1 {
                "Микрофон".to_string()
            } else {
                format!("Дорожка {}", idx + 1)
            }
        }
        "System / Game" | "Система / Игра" | "Основной звук" => "Основной звук".to_string(),
        "Microphone" | "Микрофон" => "Микрофон".to_string(),
        other => other.to_string(),
    }
}
