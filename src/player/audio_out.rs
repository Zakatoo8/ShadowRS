//! WASAPI shared-mode audio output for the built-in clip player with real-time dual-track
//! mixing (separate Game/System and Microphone volume sliders).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, WAVEFORMATEX,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};

use crate::capture::audio::{parse_wave_format_ptr, ParsedWaveFormat, SampleFormat};
use crate::encode::mf_audio::TARGET_SAMPLE_RATE;
use crate::platform::win32::Win32Error;

const RENDER_BUFFER_100NS: i64 = 1_000_000; // 100 ms shared-mode buffer

/// Maximum independent audio tracks supported in the real-time clip player mixer.
pub const MAX_MIXER_TRACKS: usize = 18;

/// Thread-safe mixer controls shared between the Player UI sliders and the playback thread.
/// Supports up to `MAX_MIXER_TRACKS` independent audio tracks (per-application tracks + Microphone).
pub struct PlayerAudioControls {
    track_vol_bits: [AtomicU32; MAX_MIXER_TRACKS],
    track_muted: [AtomicBool; MAX_MIXER_TRACKS],
    master_vol_bits: AtomicU32,
    muted: AtomicBool,
}

impl Default for PlayerAudioControls {
    fn default() -> Self {
        Self::new()
    }
}

impl PlayerAudioControls {
    pub fn new() -> Self {
        Self {
            track_vol_bits: std::array::from_fn(|_| AtomicU32::new(1.0f32.to_bits())),
            track_muted: std::array::from_fn(|_| AtomicBool::new(false)),
            master_vol_bits: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
        }
    }

    pub fn set_track_volume(&self, track_idx: usize, v: f32) {
        if let Some(slot) = self.track_vol_bits.get(track_idx) {
            slot.store(v.clamp(0.0, 1.5).to_bits(), Ordering::Relaxed);
        }
    }

    pub fn set_track_muted(&self, track_idx: usize, muted: bool) {
        if let Some(slot) = self.track_muted.get(track_idx) {
            slot.store(muted, Ordering::Release);
        }
    }

    pub fn track_volume(&self, track_idx: usize) -> f32 {
        self.track_vol_bits
            .get(track_idx)
            .map(|slot| f32::from_bits(slot.load(Ordering::Relaxed)))
            .unwrap_or(1.0)
    }

    pub fn is_track_muted(&self, track_idx: usize) -> bool {
        self.track_muted
            .get(track_idx)
            .map(|slot| slot.load(Ordering::Acquire))
            .unwrap_or(false)
    }

    pub fn set_game_volume(&self, v: f32) {
        self.set_track_volume(0, v);
    }

    pub fn set_mic_volume(&self, v: f32) {
        self.set_track_volume(1, v);
    }

    pub fn set_master_volume(&self, v: f32) {
        self.master_vol_bits
            .store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    pub fn game_volume(&self) -> f32 {
        self.track_volume(0)
    }

    pub fn mic_volume(&self) -> f32 {
        self.track_volume(1)
    }

    pub fn master_volume(&self) -> f32 {
        f32::from_bits(self.master_vol_bits.load(Ordering::Relaxed))
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }
}

/// Mixes an arbitrary number of interleaved stereo `f32` audio tracks with independent per-track
/// gains and mute switches, master gain, and master mute, clamping cleanly to `[-1.0, 1.0]`.
pub fn mix_multi_stereo_f32(
    tracks: &[&[f32]],
    volumes: &[f32],
    muted_flags: &[bool],
    master_vol: f32,
    master_muted: bool,
) -> Vec<f32> {
    let len = tracks.iter().map(|t| t.len()).max().unwrap_or(0);
    if len == 0 {
        return Vec::new();
    }
    if master_muted || master_vol <= 0.0 || !master_vol.is_finite() {
        return vec![0.0; len];
    }
    let mvol = master_vol.clamp(0.0, 2.0);
    let mut out = vec![0.0f32; len];

    for (idx, track) in tracks.iter().enumerate() {
        if muted_flags.get(idx).copied().unwrap_or(false) {
            continue;
        }
        let raw_v = volumes.get(idx).copied().unwrap_or(1.0);
        let gain = if raw_v.is_finite() {
            raw_v.clamp(0.0, 2.0) * mvol
        } else {
            0.0
        };
        if gain <= 1e-6 {
            continue;
        }
        for (dst, &s) in out.iter_mut().zip(track.iter()) {
            if s.is_finite() {
                *dst += s * gain;
            }
        }
    }

    for s in &mut out {
        *s = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
    }
    out
}

/// Mixes up to two interleaved stereo `f32` audio buffers (`game` and `mic`) with independent
/// track gains, master gain, and mute flag, clamping cleanly to `[-1.0, 1.0]`.
pub fn mix_dual_stereo_f32(
    game: &[f32],
    mic: &[f32],
    game_vol: f32,
    mic_vol: f32,
    master_vol: f32,
    muted: bool,
) -> Vec<f32> {
    mix_multi_stereo_f32(
        &[game, mic],
        &[game_vol, mic_vol],
        &[false, false],
        master_vol,
        muted,
    )
}

struct CoTaskMemWaveFormat(*mut WAVEFORMATEX);

impl Drop for CoTaskMemWaveFormat {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0 as *const core::ffi::c_void));
            }
        }
    }
}

/// Active WASAPI shared-mode render output used on the player decode thread (COM MTA).
pub struct WasapiAudioOut {
    audio_client: IAudioClient,
    render_client: IAudioRenderClient,
    format: ParsedWaveFormat,
    buffer_frames: u32,
    started: bool,
}

impl WasapiAudioOut {
    pub fn open_default() -> Result<Self, Win32Error> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|e| {
                Win32Error::from_windows_err("CoCreateInstance(MMDeviceEnumerator)", e)
            })?;
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|e| {
            Win32Error::from_windows_err("GetDefaultAudioEndpoint(eRender)", e)
        })?;
        let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| Win32Error::from_windows_err("IMMDevice::Activate(IAudioClient)", e))?;

        let mix_ptr = unsafe { audio_client.GetMixFormat() }
            .map_err(|e| Win32Error::from_windows_err("IAudioClient::GetMixFormat", e))?;
        let _mix_guard = CoTaskMemWaveFormat(mix_ptr);
        let format = unsafe { parse_wave_format_ptr(mix_ptr) }
            .map_err(|e| Win32Error::custom("parse_wave_format_ptr(render)", e.to_string()))?;

        unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                RENDER_BUFFER_100NS,
                0,
                mix_ptr,
                None,
            )
        }
        .map_err(|e| Win32Error::from_windows_err("IAudioClient::Initialize(render)", e))?;

        let buffer_frames = unsafe { audio_client.GetBufferSize() }
            .map_err(|e| Win32Error::from_windows_err("IAudioClient::GetBufferSize", e))?;
        let render_client: IAudioRenderClient = unsafe { audio_client.GetService() }
            .map_err(|e| Win32Error::from_windows_err("IAudioClient::GetService(Render)", e))?;

        unsafe { audio_client.Start() }
            .map_err(|e| Win32Error::from_windows_err("IAudioClient::Start(render)", e))?;

        Ok(Self {
            audio_client,
            render_client,
            format,
            buffer_frames,
            started: true,
        })
    }

    /// Writes interleaved 48 kHz stereo `f32` PCM into the WASAPI render ring buffer,
    /// adapting sample rate/channels/sample format to the endpoint's mix format.
    pub fn write_48k_stereo(&self, stereo_48k: &[f32]) -> Result<usize, Win32Error> {
        let in_frames = stereo_48k.len() / 2;
        if in_frames == 0 {
            return Ok(0);
        }

        let padding = unsafe { self.audio_client.GetCurrentPadding() }
            .map_err(|e| Win32Error::from_windows_err("GetCurrentPadding", e))?;
        let avail_frames = self.buffer_frames.saturating_sub(padding) as usize;
        if avail_frames == 0 {
            return Ok(0);
        }

        let dst_rate = self.format.sample_rate;
        let ratio = (TARGET_SAMPLE_RATE as f64) / (dst_rate as f64);
        let needed_dst = ((in_frames as f64) / ratio).floor() as usize;
        let to_write = needed_dst.min(avail_frames);
        if to_write == 0 {
            return Ok(0);
        }

        let dst_ptr = unsafe { self.render_client.GetBuffer(to_write as u32) }
            .map_err(|e| Win32Error::from_windows_err("IAudioRenderClient::GetBuffer", e))?;

        let dst_ch = self.format.channels as usize;
        let frame_bytes = self.format.block_align as usize;
        let out_slice =
            unsafe { std::slice::from_raw_parts_mut(dst_ptr, to_write * frame_bytes) };

        for f in 0..to_write {
            let src_pos = (f as f64) * ratio;
            let idx0 = (src_pos.floor() as usize).min(in_frames - 1);
            let idx1 = (idx0 + 1).min(in_frames - 1);
            let frac = (src_pos - idx0 as f64) as f32;
            let l = stereo_48k[idx0 * 2] + (stereo_48k[idx1 * 2] - stereo_48k[idx0 * 2]) * frac;
            let r = stereo_48k[idx0 * 2 + 1]
                + (stereo_48k[idx1 * 2 + 1] - stereo_48k[idx0 * 2 + 1]) * frac;

            let base = f * frame_bytes;
            for c in 0..dst_ch {
                let val = match c {
                    0 => l,
                    1 => r,
                    _ => 0.0,
                };
                write_sample_to_endpoint(&mut out_slice[base..], c, val, self.format.sample_format);
            }
        }

        unsafe { self.render_client.ReleaseBuffer(to_write as u32, 0) }
            .map_err(|e| Win32Error::from_windows_err("IAudioRenderClient::ReleaseBuffer", e))?;

        let consumed_in = (((to_write as f64) * ratio).round() as usize).min(in_frames);
        Ok(consumed_in * 2)
    }

    pub fn flush(&mut self) {
        if self.started {
            let _ = unsafe { self.audio_client.Stop() };
            let _ = unsafe { self.audio_client.Reset() };
            let _ = unsafe { self.audio_client.Start() };
        }
    }

    pub fn stop(&mut self) {
        if self.started {
            let _ = unsafe { self.audio_client.Stop() };
            self.started = false;
        }
    }
}

impl Drop for WasapiAudioOut {
    fn drop(&mut self) {
        self.stop();
    }
}

#[inline]
fn write_sample_to_endpoint(frame_bytes: &mut [u8], ch: usize, sample: f32, fmt: SampleFormat) {
    let s = if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    match fmt {
        SampleFormat::F32 => {
            let off = ch * 4;
            frame_bytes[off..off + 4].copy_from_slice(&s.to_le_bytes());
        }
        SampleFormat::I16 => {
            let off = ch * 2;
            let v = (s * 32767.0).round() as i16;
            frame_bytes[off..off + 2].copy_from_slice(&v.to_le_bytes());
        }
        SampleFormat::I24Packed => {
            let off = ch * 3;
            let v = (s * 8_388_607.0).round() as i32;
            let b = v.to_le_bytes();
            frame_bytes[off..off + 3].copy_from_slice(&b[0..3]);
        }
        SampleFormat::I32 => {
            let off = ch * 4;
            let v = (s * 2_147_483_647.0).round() as i32;
            frame_bytes[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
    }
}

pub type SharedPlayerAudioControls = Arc<PlayerAudioControls>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_stereo_mixer_supports_independent_tracks_solo_and_mute() {
        let game = [0.5f32, -0.5, 0.25, 0.25];
        let mic = [0.25f32, 0.5, -0.5, 0.75];

        // Full mix (1.0 + 1.0)
        let mixed = mix_dual_stereo_f32(&game, &mic, 1.0, 1.0, 1.0, false);
        assert!((mixed[0] - 0.75).abs() < 1e-6);
        assert!((mixed[1] - 0.0).abs() < 1e-6);
        assert!((mixed[2] - (-0.25)).abs() < 1e-6);
        assert!((mixed[3] - 1.0).abs() < 1e-6);

        // Solo mic only (game_vol = 0.0)
        let solo_mic = mix_dual_stereo_f32(&game, &mic, 0.0, 1.0, 1.0, false);
        assert_eq!(solo_mic, mic);

        // Muted outputs exact silence
        let muted = mix_dual_stereo_f32(&game, &mic, 1.0, 1.0, 1.0, true);
        assert_eq!(muted, vec![0.0; 4]);
    }
}
