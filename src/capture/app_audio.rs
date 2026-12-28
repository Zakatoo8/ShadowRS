//! Per-application audio session discovery (`IAudioSessionManager2`) and Windows 11 WASAPI
//! Process Loopback capture (`ActivateAudioInterfaceAsync` + `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`).
//!
//! Enables capturing every active audio-producing application (games, Discord, Spotify, browsers,
//! voice chats, etc.) into its own independent AAC audio track inside saved MP4 clips so each
//! application can be individually muted or volume-adjusted later in the clip player and exporter.

use std::collections::BTreeMap;
use std::mem::{size_of, ManuallyDrop};

use windows::core::{implement, Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, S_OK, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    eConsole, eRender, ActivateAudioInterfaceAsync, AudioSessionStateActive,
    AudioSessionStateExpired, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IAudioSessionControl2, IAudioSessionManager2,
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, IAgileObject, IAgileObject_Impl, BLOB, CLSCTX_ALL,
};
use windows::Win32::System::Threading::{
    CreateEventW, OpenProcess, QueryFullProcessImageNameW, SetEvent, WaitForMultipleObjects,
    WaitForSingleObject, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::VT_BLOB;

use crate::capture::audio::{
    compute_peak_and_rms, decode_pcm_to_f32, AudioError, AudioPcmChunk, AudioReadOutcome,
    ParsedWaveFormat, SampleFormat,
};
use crate::clock::QpcClock;
use crate::platform::com::ComGuard;
use crate::platform::win32::Win32Error;

/// Maximum concurrent per-application audio tracks recorded alongside Microphone.
pub const MAX_APP_AUDIO_TRACKS: usize = 16;

const LOOPBACK_SAMPLE_RATE: u32 = 48_000;
const LOOPBACK_CHANNELS: u16 = 2;
const LOOPBACK_BUFFER_100NS: i64 = 1_000_000; // 100 ms shared-mode ring buffer

/// Metadata for a single application currently holding an audio session on the default render device.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveAudioApp {
    /// Representative PID of the active audio session (used as `TargetProcessId`).
    pub pid: u32,
    /// Stable lowercased executable key (e.g. `"discord.exe"`, `"spotify.exe"`).
    pub exe_key: String,
    /// Clean human-readable label (e.g. `"Discord"`, `"Spotify"`, `"Chrome"`).
    pub display_name: String,
    /// `true` when WASAPI reports `AudioSessionStateActive`.
    pub is_active: bool,
    /// Instantaneous peak output level `0.0..=1.0` from `IAudioMeterInformation`.
    pub peak_level: f32,
}

/// Enumerates non-system applications that currently have an audio session on the default
/// Windows render endpoint, deduplicated by executable name and sorted by activity.
pub fn enumerate_audio_apps() -> Vec<ActiveAudioApp> {
    let _com = ComGuard::mta().ok();
    let self_pid = std::process::id();

    let Ok(enumerator) =
        (unsafe { CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) })
    else {
        return Vec::new();
    };
    let Ok(device) = (unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }) else {
        return Vec::new();
    };
    let Ok(mgr) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }) else {
        return Vec::new();
    };
    let Ok(session_enum) = (unsafe { mgr.GetSessionEnumerator() }) else {
        return Vec::new();
    };
    let Ok(count) = (unsafe { session_enum.GetCount() }) else {
        return Vec::new();
    };

    let mut by_exe: BTreeMap<String, ActiveAudioApp> = BTreeMap::new();

    for i in 0..count {
        let Ok(ctrl) = (unsafe { session_enum.GetSession(i) }) else {
            continue;
        };
        let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
            continue;
        };

        // Skip Windows system sounds pseudo-session.
        if unsafe { ctrl2.IsSystemSoundsSession() } == S_OK {
            continue;
        }
        let Ok(pid) = (unsafe { ctrl2.GetProcessId() }) else {
            continue;
        };
        if pid == 0 || pid == self_pid {
            continue;
        }

        let state = unsafe { ctrl.GetState() }.unwrap_or(AudioSessionStateExpired);
        if state == AudioSessionStateExpired {
            continue;
        }
        let is_active = state == AudioSessionStateActive;

        let peak_level = ctrl
            .cast::<IAudioMeterInformation>()
            .ok()
            .and_then(|m| unsafe { m.GetPeakValue() }.ok())
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 1.0))
            .unwrap_or(0.0);

        let session_label = unsafe { ctrl.GetDisplayName() }
            .ok()
            .and_then(|pwstr| {
                let text = unsafe { pwstr.to_string() }.ok();
                unsafe { CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void)) };
                text
            })
            .unwrap_or_default();

        let session_id = unsafe { ctrl2.GetSessionIdentifier() }
            .ok()
            .and_then(|pwstr| {
                let text = unsafe { pwstr.to_string() }.ok();
                unsafe { CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void)) };
                text
            })
            .unwrap_or_default();

        // Prefer OpenProcess image name; fall back to WASAPI SessionIdentifier (works even when
        // anti-cheat blocks OpenProcess on protected game processes!).
        let exe_file = query_process_exe_name(pid)
            .or_else(|| extract_exe_name_from_session_id(&session_id))
            .unwrap_or_else(|| format!("pid_{pid}.exe"));
        let exe_key = exe_file.to_lowercase();
        let display_name = friendly_app_name(&exe_file, &session_label);

        let entry = ActiveAudioApp {
            pid,
            exe_key: exe_key.clone(),
            display_name,
            is_active,
            peak_level,
        };

        // Deduplicate multi-process apps (browsers, Discord, Electron) keeping the loudest/active PID.
        match by_exe.get_mut(&exe_key) {
            Some(existing) => {
                let replace_pid = (entry.is_active && !existing.is_active)
                    || (entry.is_active == existing.is_active
                        && entry.peak_level > existing.peak_level + 0.001);
                if replace_pid {
                    existing.pid = entry.pid;
                }
                existing.is_active |= entry.is_active;
                if entry.peak_level > existing.peak_level {
                    existing.peak_level = entry.peak_level;
                }
            }
            None => {
                by_exe.insert(exe_key, entry);
            }
        }
    }

    let mut apps: Vec<ActiveAudioApp> = by_exe.into_values().collect();
    apps.sort_by(|a, b| {
        b.is_active
            .cmp(&a.is_active)
            .then_with(|| {
                b.peak_level
                    .partial_cmp(&a.peak_level)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
    });
    apps
}

fn query_process_exe_name(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0u16; 520];
    let mut len = buf.len() as u32;
    let res = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.ok()?;
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    full.rsplit(['\\', '/']).next().map(ToOwned::to_owned)
}

/// Extracts the `.exe` filename from a WASAPI `IAudioSessionControl2::GetSessionIdentifier` string
/// (e.g. `"{0.0.0.00000000}.{guid}|\\Device\\HarddiskVolume3\\Games\\CS2\\cs2.exe%b{...}"`).
/// Works even for anti-cheat-protected games where `OpenProcess` returns `ERROR_ACCESS_DENIED`.
pub fn extract_exe_name_from_session_id(session_id: &str) -> Option<String> {
    let after_pipe = session_id.split('|').nth(1).unwrap_or(session_id);
    let before_pct = after_pipe.split("%b").next().unwrap_or(after_pipe);
    let candidate = before_pct.rsplit(['\\', '/']).next()?.trim();
    if candidate.to_ascii_lowercase().ends_with(".exe") && candidate.len() > 4 {
        Some(candidate.to_string())
    } else {
        None
    }
}

/// Converts a raw executable name + optional WASAPI session display name into a clean Russian/UI label.
pub fn friendly_app_name(exe_name: &str, session_display_name: &str) -> String {
    let lower = exe_name.trim().to_lowercase();
    let known = match lower.as_str() {
        "discord.exe" | "discordptb.exe" | "discordcanary.exe" => Some("Discord"),
        "spotify.exe" => Some("Spotify"),
        "chrome.exe" => Some("Chrome"),
        "msedge.exe" => Some("Edge"),
        "firefox.exe" => Some("Firefox"),
        "opera.exe" | "opera_gx.exe" => Some("Opera"),
        "brave.exe" => Some("Brave"),
        "browser.exe" => Some("Яндекс Браузер"),
        "telegram.exe" => Some("Telegram"),
        "yandexmusic.exe" | "яндекс музыка.exe" => Some("Яндекс Музыка"),
        "ts3client_win64.exe" | "teamspeak.exe" => Some("TeamSpeak"),
        "steam.exe" | "steamwebhelper.exe" => Some("Steam"),
        "vlc.exe" => Some("VLC"),
        "foobar2000.exe" => Some("foobar2000"),
        "aimp.exe" => Some("AIMP"),
        "obs64.exe" => Some("OBS Studio"),
        "cs2.exe" => Some("CS2"),
        "dota2.exe" => Some("Dota 2"),
        "valorant-win64-shipping.exe" => Some("VALORANT"),
        _ => None,
    };
    if let Some(name) = known {
        return name.to_string();
    }

    let trimmed_sess = session_display_name.trim();
    if !trimmed_sess.is_empty() && !trimmed_sess.starts_with('@') {
        return trimmed_sess.to_string();
    }

    let stem = exe_name
        .trim()
        .strip_suffix(".exe")
        .or_else(|| exe_name.trim().strip_suffix(".EXE"))
        .unwrap_or(exe_name.trim());
    if stem.is_empty() {
        return "Приложение".to_string();
    }
    let mut chars = stem.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => "Приложение".to_string(),
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ActivationCompletionHandler {
    done_event: isize,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationCompletionHandler_Impl {
    fn ActivateCompleted(
        &self,
        _activateoperation: windows_core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        if self.done_event != 0 {
            let h = HANDLE(self.done_event as *mut core::ffi::c_void);
            unsafe {
                let _ = SetEvent(h);
            }
        }
        Ok(())
    }
}

impl IAgileObject_Impl for ActivationCompletionHandler_Impl {}

/// Active Windows 11 WASAPI Process Loopback capture stream isolating audio produced by
/// `target_pid` (and its child process tree) into 48 kHz stereo `f32` chunks.
pub struct ProcessLoopbackCapture {
    target_pid: u32,
    audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    sample_event: HANDLE,
    format: ParsedWaveFormat,
    started: bool,
}

impl ProcessLoopbackCapture {
    /// Activates a Windows 11 `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` stream for `target_pid`
    /// using `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`.
    ///
    /// Must be called on a COM MTA thread.
    pub fn open(target_pid: u32) -> Result<Self, Win32Error> {
        if target_pid == 0 {
            return Err(Win32Error::custom(
                "ProcessLoopbackCapture::open",
                "PID 0 cannot be captured with process loopback",
            ));
        }

        let done_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|e| Win32Error::from_windows_err("CreateEventW(process_loopback)", e))?;

        let handler: IActivateAudioInterfaceCompletionHandler = ActivationCompletionHandler {
            done_event: done_event.0 as isize,
        }
        .into();

        let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: target_pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };

        // Wrap in ManuallyDrop so PROPVARIANT::drop never calls CoTaskMemFree on our stack struct.
        let prop_var = ManuallyDrop::new(PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                            pBlobData: (&mut activation_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS)
                                as *mut u8,
                        },
                    },
                }),
            },
        });

        let op_res = unsafe {
            ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*prop_var as *const PROPVARIANT),
                &handler,
            )
        };

        let op = match op_res {
            Ok(o) => o,
            Err(err) => {
                unsafe {
                    let _ = CloseHandle(done_event);
                }
                return Err(Win32Error::from_windows_err(
                    "ActivateAudioInterfaceAsync(ProcessLoopback)",
                    err,
                ));
            }
        };

        let wait_res = unsafe { WaitForSingleObject(done_event, 2_000) };
        unsafe {
            let _ = CloseHandle(done_event);
        }
        if wait_res != WAIT_OBJECT_0 {
            return Err(Win32Error::custom(
                "ActivateAudioInterfaceAsync",
                "timed out waiting for Windows process loopback activation",
            ));
        }

        let mut activate_hr = windows::core::HRESULT(0);
        let mut activated_unknown = None;
        unsafe { op.GetActivateResult(&mut activate_hr, &mut activated_unknown) }
            .map_err(|e| Win32Error::from_windows_err("GetActivateResult", e))?;
        activate_hr.ok().map_err(|e| {
            Win32Error::from_windows_err("ActivateAudioInterfaceAsync(result)", e)
        })?;

        let unknown = activated_unknown.ok_or_else(|| {
            Win32Error::custom("GetActivateResult", "returned null IAudioClient")
        })?;
        let audio_client: IAudioClient = unknown
            .cast()
            .map_err(|e| Win32Error::from_windows_err("cast(IAudioClient)", e))?;

        // Process loopback virtual devices do not implement GetMixFormat; specify 48kHz stereo f32.
        let block_align = LOOPBACK_CHANNELS * 4;
        let wfx = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
            nChannels: LOOPBACK_CHANNELS,
            nSamplesPerSec: LOOPBACK_SAMPLE_RATE,
            nAvgBytesPerSec: LOOPBACK_SAMPLE_RATE * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: 32,
            cbSize: 0,
        };

        let stream_flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                stream_flags,
                LOOPBACK_BUFFER_100NS,
                0,
                &wfx,
                None,
            )
        }
        .map_err(|e| {
            Win32Error::from_windows_err("IAudioClient::Initialize(ProcessLoopback)", e)
        })?;

        let sample_event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|e| Win32Error::from_windows_err("CreateEventW(sample_event)", e))?;

        if let Err(err) = unsafe { audio_client.SetEventHandle(sample_event) } {
            unsafe {
                let _ = CloseHandle(sample_event);
            }
            return Err(Win32Error::from_windows_err(
                "IAudioClient::SetEventHandle(ProcessLoopback)",
                err,
            ));
        }

        let capture_client: IAudioCaptureClient = match unsafe { audio_client.GetService() } {
            Ok(c) => c,
            Err(err) => {
                unsafe {
                    let _ = CloseHandle(sample_event);
                }
                return Err(Win32Error::from_windows_err(
                    "IAudioClient::GetService(IAudioCaptureClient)",
                    err,
                ));
            }
        };

        if let Err(err) = unsafe { audio_client.Start() } {
            unsafe {
                let _ = CloseHandle(sample_event);
            }
            return Err(Win32Error::from_windows_err(
                "IAudioClient::Start(ProcessLoopback)",
                err,
            ));
        }

        let format = ParsedWaveFormat {
            sample_rate: LOOPBACK_SAMPLE_RATE,
            channels: LOOPBACK_CHANNELS,
            block_align,
            bits_per_sample: 32,
            valid_bits_per_sample: 32,
            sample_format: SampleFormat::F32,
        };

        Ok(Self {
            target_pid,
            audio_client,
            capture_client,
            sample_event,
            format,
            started: true,
        })
    }

    pub fn target_pid(&self) -> u32 {
        self.target_pid
    }

    pub fn format(&self) -> ParsedWaveFormat {
        self.format
    }

    pub fn wait_for_data(&self, stop_event: Option<HANDLE>, timeout_ms: u32) {
        match stop_event {
            Some(stop_h) => {
                let handles = [stop_h, self.sample_event];
                let _ = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
            }
            None => {
                let _ = unsafe { WaitForSingleObject(self.sample_event, timeout_ms) };
            }
        }
    }

    pub fn read_next_chunk(&self, clock: &QpcClock) -> AudioReadOutcome {
        let packet_frames = match unsafe { self.capture_client.GetNextPacketSize() } {
            Ok(n) => n,
            Err(err) => {
                if err.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    return AudioReadOutcome::DeviceInvalidated;
                }
                return AudioReadOutcome::Error(AudioError::Win32(Win32Error::from_windows_err(
                    "GetNextPacketSize(ProcessLoopback)",
                    err,
                )));
            }
        };
        if packet_frames == 0 {
            return AudioReadOutcome::NoData;
        }

        let mut data_ptr: *mut u8 = std::ptr::null_mut();
        let mut num_frames = 0u32;
        let mut flags = 0u32;
        let mut qpc_pos = 0u64;

        let res = unsafe {
            self.capture_client.GetBuffer(
                &mut data_ptr,
                &mut num_frames,
                &mut flags,
                None,
                Some(&mut qpc_pos),
            )
        };
        if let Err(err) = res {
            if err.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                return AudioReadOutcome::DeviceInvalidated;
            }
            return AudioReadOutcome::Error(AudioError::Win32(Win32Error::from_windows_err(
                "GetBuffer(ProcessLoopback)",
                err,
            )));
        }

        let is_silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();
        let byte_len = (num_frames as usize).saturating_mul(self.format.block_align as usize);
        let raw_slice = if is_silent || byte_len == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(data_ptr, byte_len) }
        };

        let decode_res = decode_pcm_to_f32(raw_slice, &self.format, num_frames as usize, is_silent);
        let _ = unsafe { self.capture_client.ReleaseBuffer(num_frames) };

        match decode_res {
            Ok(samples) => {
                let (peak_level, rms_level) = compute_peak_and_rms(&samples);
                let qpc_100ns = if qpc_pos != 0 {
                    clock
                        .convert_qpc_to_100ns(qpc_pos as i64)
                        .unwrap_or_else(|| clock.now_100ns())
                } else {
                    clock.now_100ns()
                };
                AudioReadOutcome::Packet(AudioPcmChunk {
                    qpc_100ns,
                    sample_rate: self.format.sample_rate,
                    channels: self.format.channels,
                    frame_count: num_frames as usize,
                    is_silent,
                    peak_level,
                    rms_level,
                    samples,
                })
            }
            Err(err) => AudioReadOutcome::Error(err),
        }
    }
}

impl Drop for ProcessLoopbackCapture {
    fn drop(&mut self) {
        if self.started {
            let _ = unsafe { self.audio_client.Stop() };
            self.started = false;
        }
        if !self.sample_event.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.sample_event);
            }
            self.sample_event = HANDLE::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friendly_app_name_formats_known_and_custom_executables() {
        assert_eq!(friendly_app_name("Discord.exe", ""), "Discord");
        assert_eq!(friendly_app_name("spotify.exe", ""), "Spotify");
        assert_eq!(friendly_app_name("chrome.exe", ""), "Chrome");
        assert_eq!(friendly_app_name("cs2.exe", ""), "CS2");
        assert_eq!(friendly_app_name("mygame.exe", ""), "Mygame");
        assert_eq!(
            friendly_app_name("custom.exe", "My Voice Chat"),
            "My Voice Chat"
        );
        // Resource string paths like @%SystemRoot%... must be ignored in favor of exe stem.
        assert_eq!(
            friendly_app_name("helper.exe", "@%SystemRoot%\\System32\\AudioSrv.Dll,-202"),
            "Helper"
        );
    }

    #[test]
    fn extracts_exe_name_from_wasapi_session_identifier() {
        let sid = r"{0.0.0.00000000}.{1234}|\Device\HarddiskVolume3\Games\VALORANT-Win64-Shipping.exe%b{0000}";
        let exe = extract_exe_name_from_session_id(sid).expect("must extract exe");
        assert_eq!(exe, "VALORANT-Win64-Shipping.exe");
        assert_eq!(friendly_app_name(&exe, ""), "VALORANT");
        assert_eq!(extract_exe_name_from_session_id("{0.0.0}|#%b{00}"), None);
    }

    #[test]
    fn process_loopback_activates_cleanly_on_windows_11() {
        let _com = ComGuard::mta().expect("MTA COM init");
        // Verify enumeration runs without crashing on this Windows 11 host.
        let _apps = enumerate_audio_apps();

        // Activate process loopback against our own test process PID to prove Windows 11
        // ActivateAudioInterfaceAsync + VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK works end-to-end.
        let cap = ProcessLoopbackCapture::open(std::process::id())
            .expect("Windows 11 ProcessLoopbackCapture::open should succeed");
        assert_eq!(cap.format().sample_rate, 48_000);
        assert_eq!(cap.format().channels, 2);
        assert_eq!(cap.format().sample_format, SampleFormat::F32);
    }
}
