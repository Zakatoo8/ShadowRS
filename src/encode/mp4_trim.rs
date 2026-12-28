//! ISO-BMFF MP4 Lossless Trim (keyframe-aligned stream copy across video + all audio tracks)
//! and hardware-accelerated Discord export (10 MB / 25 MB presets mixing dual audio tracks into
//! a single stereo AAC-LC track for Discord compatibility).

use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use windows::core::{Interface, PCWSTR};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Variant::VT_I8;
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType, IMFSourceReader,
    MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateSourceReaderFromURL,
    MFMediaType_Audio, MFMediaType_Video, MFShutdown, MFStartup, MFAudioFormat_Float,
    MFVideoFormat_ARGB32, MFVideoFormat_RGB32, MFSTARTUP_NOSOCKET, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_D3D_MANAGER, MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION,
};

use crate::capture::create_shared_d3d11_device;
use crate::clips::part_path_for;
use crate::clock::TICKS_PER_SECOND;
use crate::config::VideoCodec;
use crate::encode::d3d_convert::{align_even_dim, D3D11VideoConverter};
use crate::encode::mf_audio::{AudioResampler48k, MfAacEncoder, TARGET_CHANNELS, TARGET_SAMPLE_RATE};
use crate::encode::mp4_mux::write_snapshot_mp4;
use crate::encode::{create_video_encoder, VideoEncoderParams};
use crate::platform::com::ComGuard;
use crate::platform::win32::to_wide_null;
use crate::ring_buffer::{CodecHeaders, MediaPacket, ReplaySnapshot, TrackKind};

const MOVIE_TIMESCALE: u32 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordPreset {
    Limit10Mb,
    Limit25Mb,
}

impl DiscordPreset {
    /// Conservative target size in megabytes (1 MB = 1_000_000 bytes, leaving headroom below Discord's hard cap).
    pub const fn target_budget_mb(self) -> f64 {
        match self {
            Self::Limit10Mb => 9.5,
            Self::Limit25Mb => 24.0,
        }
    }

    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Limit10Mb => "discord_10mb",
            Self::Limit25Mb => "discord_25mb",
        }
    }

    pub const fn audio_bitrate_kbps(self) -> u32 {
        match self {
            Self::Limit10Mb => 96,
            Self::Limit25Mb => 128,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TrimResult {
    pub output_path: PathBuf,
    pub total_bytes: u64,
    pub snapped_in_100ns: i64,
    pub out_100ns: i64,
    pub duration_ms: u64,
    pub track_count: u32,
}

#[derive(Debug, Clone)]
pub struct DiscordExportResult {
    pub output_path: PathBuf,
    pub total_bytes: u64,
    pub duration_ms: u64,
    pub video_bitrate_kbps: u32,
}

/// Computes a safe target H.264 video bitrate (in kbps) so the resulting MP4 reliably fits
/// underneath `target_budget_mb` including 5% MP4 container & VBR overhead.
pub fn compute_discord_video_bitrate_kbps(
    duration_secs: f64,
    target_budget_mb: f64,
    audio_bitrate_kbps: u32,
) -> u32 {
    let dur = duration_secs.max(0.5);
    let total_bits = target_budget_mb * 1_000_000.0 * 8.0 * 0.95; // 5% container/VBR safety margin
    let total_kbps = total_bits / (dur * 1_000.0);
    let video_kbps = (total_kbps - (audio_bitrate_kbps as f64)).floor();
    (video_kbps as i64).clamp(250, 25_000) as u32
}

/// Generates a collision-free derived output path next to `src_path` (e.g. `clip_trim.mp4`,
/// `clip_trim_001.mp4`, `clip_discord_10mb.mp4`).
pub fn unique_derived_mp4_path(src_path: &Path, suffix: &str) -> PathBuf {
    let parent = src_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = src_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");

    let first = parent.join(format!("{stem}_{suffix}.mp4"));
    if !first.exists() && !part_path_for(&first).exists() {
        return first;
    }
    for n in 1..=999u32 {
        let cand = parent.join(format!("{stem}_{suffix}_{n:03}.mp4"));
        if !cand.exists() && !part_path_for(&cand).exists() {
            return cand;
        }
    }
    first
}

// ============================================================================
// Pure ISO-BMFF MP4 Reader + Lossless Stream-Copy Trimmer
// ============================================================================

#[derive(Debug, Clone)]
struct ParsedSampleInfo {
    offset: u64,
    size: u32,
    dts: i64,
    pts: i64,
    duration: u32,
    is_keyframe: bool,
}

#[derive(Debug, Clone)]
struct ParsedTrack {
    #[allow(dead_code)]
    track_id: u32,
    handler_type: [u8; 4],
    handler_name: String,
    timescale: u32,
    width: u32,
    height: u32,
    is_audio: bool,
    stsd_box_bytes: Vec<u8>,
    /// Initial empty-edit delay in 100-ns ticks (from `elst` when present).
    edit_delay_100ns: i64,
    samples: Vec<ParsedSampleInfo>,
}

/// Reads all audio track handler names (`moov/trak/mdia/hdlr`) from an MP4 file in track order
/// without parsing any sample tables (`stts`/`stsz`/`stco`/`ctts`), running in <0.1 ms even on
/// multi-gigabyte 5-minute recordings.
pub fn read_mp4_audio_track_names(path: &Path) -> Vec<String> {
    let Ok(mut f) = File::open(path) else {
        return Vec::new();
    };
    let Ok(meta) = f.metadata() else {
        return Vec::new();
    };
    let Ok((_ftyp, moov)) = read_ftyp_and_moov(&mut f, meta.len()) else {
        return Vec::new();
    };
    let Some(moov_body) = box_body_slice(&moov) else {
        return Vec::new();
    };

    let mut names = Vec::new();
    for (tag, _, body) in iter_child_boxes(moov_body) {
        if &tag != b"trak" {
            continue;
        }
        let Some((_, _, mdia)) = iter_child_boxes(body).into_iter().find(|(t, _, _)| t == b"mdia")
        else {
            continue;
        };
        let Some((_, _, hdlr)) = iter_child_boxes(mdia).into_iter().find(|(t, _, _)| t == b"hdlr")
        else {
            continue;
        };
        // FullBox `hdlr`: version+flags (4), pre_defined (4), handler_type (4), reserved (12), name...
        if hdlr.len() >= 12 && &hdlr[8..12] == b"soun" {
            let raw_name = if hdlr.len() > 24 {
                String::from_utf8_lossy(&hdlr[24..])
                    .trim_end_matches('\0')
                    .trim()
                    .to_string()
            } else {
                String::new()
            };
            names.push(raw_name);
        }
    }
    names
}

fn box_body_slice(raw: &[u8]) -> Option<&[u8]> {
    if raw.len() < 8 {
        return None;
    }
    let size32 = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let hdr = if size32 == 1 { 16 } else { 8 };
    raw.get(hdr..)
}

/// Performs an instant lossless trim of `[in_100ns, out_100ns]` by stream-copying compressed
/// video and ALL audio tracks without re-encoding.
pub fn lossless_trim_mp4(
    input_path: &Path,
    output_path: &Path,
    in_100ns: i64,
    out_100ns: i64,
) -> Result<TrimResult, String> {
    lossless_trim_mp4_with_excluded_tracks(input_path, output_path, in_100ns, out_100ns, &[])
}

/// Performs an instant lossless trim of `[in_100ns, out_100ns]`, optionally omitting muted audio
/// track indices (`0`-based among audio tracks) directly at the MP4 container level without re-encoding.
pub fn lossless_trim_mp4_with_excluded_tracks(
    input_path: &Path,
    output_path: &Path,
    in_100ns: i64,
    out_100ns: i64,
    excluded_audio_slots: &[usize],
) -> Result<TrimResult, String> {
    if out_100ns <= in_100ns {
        return Err("Маркер Out должен быть позже маркера In".into());
    }

    let mut src_file =
        File::open(input_path).map_err(|e| format!("Не удалось открыть '{}': {e}", input_path.display()))?;
    let file_len = src_file
        .metadata()
        .map_err(|e| format!("metadata failed: {e}"))?
        .len();

    let (ftyp_bytes, moov_bytes) = read_ftyp_and_moov(&mut src_file, file_len)?;
    let (movie_timescale, tracks) = parse_moov_tracks(&moov_bytes)?;

    let video_track = tracks
        .iter()
        .find(|t| &t.handler_type == b"vide")
        .ok_or_else(|| "В файле не найдена видеодорожка".to_string())?;
    if video_track.samples.is_empty() {
        return Err("Видеодорожка пуста".into());
    }

    // Snap `in_100ns` backward to nearest video IDR keyframe.
    let mut start_v_idx = 0usize;
    for (i, s) in video_track.samples.iter().enumerate() {
        let s_pts_100ns = sample_time_to_100ns(s.pts, video_track.timescale) + video_track.edit_delay_100ns;
        if s.is_keyframe && s_pts_100ns <= in_100ns {
            start_v_idx = i;
        }
    }
    let snapped_in_100ns =
        sample_time_to_100ns(video_track.samples[start_v_idx].pts, video_track.timescale)
            + video_track.edit_delay_100ns;

    let mut end_v_idx = start_v_idx;
    for (i, s) in video_track.samples.iter().enumerate().skip(start_v_idx) {
        let s_pts_100ns = sample_time_to_100ns(s.pts, video_track.timescale) + video_track.edit_delay_100ns;
        if s_pts_100ns <= out_100ns {
            end_v_idx = i;
        }
    }
    if end_v_idx < start_v_idx {
        end_v_idx = start_v_idx;
    }

    // Build sliced tracks (video + every audio track overlapping [snapped_in, out]).
    struct SlicedTrack<'a> {
        src: &'a ParsedTrack,
        samples: Vec<ParsedSampleInfo>,
        start_delay_ms: u64,
        total_media_dur: u64,
        duration_ms: u64,
        total_payload_bytes: u64,
    }

    let mut sliced_tracks: Vec<SlicedTrack<'_>> = Vec::with_capacity(tracks.len());

    // 1. Video slice
    {
        let v_slice: Vec<ParsedSampleInfo> = video_track.samples[start_v_idx..=end_v_idx].to_vec();
        let total_dur: u64 = v_slice.iter().map(|s| s.duration as u64).sum();
        let dur_ms = (total_dur * MOVIE_TIMESCALE as u64) / video_track.timescale.max(1) as u64;
        let payload_bytes: u64 = v_slice.iter().map(|s| s.size as u64).sum();
        sliced_tracks.push(SlicedTrack {
            src: video_track,
            samples: v_slice,
            start_delay_ms: 0,
            total_media_dur: total_dur,
            duration_ms: dur_ms,
            total_payload_bytes: payload_bytes,
        });
    }

    // 2. All non-excluded audio tracks covering [snapped_in_100ns, out_100ns]
    for (audio_slot, track) in tracks.iter().filter(|t| t.is_audio).enumerate() {
        if excluded_audio_slots.contains(&audio_slot) {
            continue;
        }
        let a_slice: Vec<ParsedSampleInfo> = track
            .samples
            .iter()
            .filter(|s| {
                let t100 = sample_time_to_100ns(s.pts, track.timescale) + track.edit_delay_100ns;
                t100 >= snapped_in_100ns && t100 <= out_100ns
            })
            .cloned()
            .collect();
        if a_slice.is_empty() {
            continue;
        }
        let first_a_100ns =
            sample_time_to_100ns(a_slice[0].pts, track.timescale) + track.edit_delay_100ns;
        let delay_ms = (first_a_100ns.saturating_sub(snapped_in_100ns).max(0) as u64) / 10_000;
        let total_dur: u64 = a_slice.iter().map(|s| s.duration as u64).sum();
        let dur_ms = (total_dur * MOVIE_TIMESCALE as u64) / track.timescale.max(1) as u64;
        let payload_bytes: u64 = a_slice.iter().map(|s| s.size as u64).sum();
        sliced_tracks.push(SlicedTrack {
            src: track,
            samples: a_slice,
            start_delay_ms: delay_ms,
            total_media_dur: total_dur,
            duration_ms: dur_ms,
            total_payload_bytes: payload_bytes,
        });
    }

    let _ = movie_timescale;
    let movie_duration_ms = sliced_tracks
        .iter()
        .map(|t| t.start_delay_ms + t.duration_ms)
        .max()
        .unwrap_or(0);
    let mdat_payload_bytes: u64 = sliced_tracks.iter().map(|t| t.total_payload_bytes).sum();

    let build_trimmed_moov = |offsets: &[u64]| -> Vec<u8> {
        let next_id = (sliced_tracks.len() as u32) + 1;
        let mut moov_body = build_mvhd(movie_duration_ms, next_id);

        for (idx, tr) in sliced_tracks.iter().enumerate() {
            let new_track_id = (idx as u32) + 1;
            let track_ms = tr.start_delay_ms + tr.duration_ms;
            let tkhd = build_tkhd(
                new_track_id,
                track_ms,
                tr.src.width,
                tr.src.height,
                tr.src.is_audio,
            );
            let edts = if tr.src.is_audio {
                Some(build_edts(tr.start_delay_ms, tr.duration_ms))
            } else {
                None
            };
            let mdhd = build_mdhd(tr.src.timescale, tr.total_media_dur);
            let hdlr = build_hdlr(&tr.src.handler_type, &tr.src.handler_name);
            let media_hdr = if tr.src.is_audio {
                wrap_box(b"smhd", &[0; 8])
            } else {
                wrap_box(b"vmhd", &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0])
            };
            let dinf = build_dinf();
            let stbl = build_trimmed_stbl(tr.src, &tr.samples, offsets[idx]);

            let mut minf_body = Vec::with_capacity(media_hdr.len() + dinf.len() + stbl.len());
            minf_body.extend_from_slice(&media_hdr);
            minf_body.extend_from_slice(&dinf);
            minf_body.extend_from_slice(&stbl);
            let minf = wrap_box(b"minf", &minf_body);

            let mut mdia_body = Vec::with_capacity(mdhd.len() + hdlr.len() + minf.len());
            mdia_body.extend_from_slice(&mdhd);
            mdia_body.extend_from_slice(&hdlr);
            mdia_body.extend_from_slice(&minf);
            let mdia = wrap_box(b"mdia", &mdia_body);

            let mut trak_body = Vec::with_capacity(tkhd.len() + mdia.len() + 64);
            trak_body.extend_from_slice(&tkhd);
            if let Some(e) = edts {
                trak_body.extend_from_slice(&e);
            }
            trak_body.extend_from_slice(&mdia);
            moov_body.extend_from_slice(&wrap_box(b"trak", &trak_body));
        }

        wrap_box(b"moov", &moov_body)
    };

    let zero_offsets = vec![0u64; sliced_tracks.len()];
    let moov_probe = build_trimmed_moov(&zero_offsets);
    let mdat_header_size: u64 = 16;
    let first_offset = ftyp_bytes.len() as u64 + moov_probe.len() as u64 + mdat_header_size;
    let mut offsets = Vec::with_capacity(sliced_tracks.len());
    let mut running = first_offset;
    for tr in &sliced_tracks {
        offsets.push(running);
        running += tr.total_payload_bytes;
    }
    let moov = build_trimmed_moov(&offsets);
    debug_assert_eq!(moov.len(), moov_probe.len());

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;
        }
    }

    let part_path = part_path_for(output_path);
    let write_res = (|| -> Result<(), String> {
        let out_file = File::create(&part_path)
            .map_err(|e| format!("create '{}': {e}", part_path.display()))?;
        let mut writer = BufWriter::with_capacity(256 * 1024, out_file);

        writer
            .write_all(&ftyp_bytes)
            .and_then(|_| writer.write_all(&moov))
            .and_then(|_| writer.write_all(&1u32.to_be_bytes()))
            .and_then(|_| writer.write_all(b"mdat"))
            .and_then(|_| writer.write_all(&(mdat_header_size + mdat_payload_bytes).to_be_bytes()))
            .map_err(|e| format!("write header failed: {e}"))?;

        let mut copy_buf = Vec::new();
        for tr in &sliced_tracks {
            for s in &tr.samples {
                let sz = s.size as usize;
                copy_buf.resize(sz, 0);
                src_file
                    .seek(SeekFrom::Start(s.offset))
                    .and_then(|_| src_file.read_exact(&mut copy_buf))
                    .map_err(|e| format!("read sample at {} failed: {e}", s.offset))?;
                writer
                    .write_all(&copy_buf)
                    .map_err(|e| format!("write sample failed: {e}"))?;
            }
        }

        writer.flush().map_err(|e| format!("flush failed: {e}"))?;
        let inner = writer.into_inner().map_err(|e| format!("into_inner: {e}"))?;
        inner.sync_all().map_err(|e| format!("sync_all failed: {e}"))?;
        drop(inner);

        fs::rename(&part_path, output_path).map_err(|e| format!("atomic rename failed: {e}"))?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&part_path);
    }
    write_res?;

    Ok(TrimResult {
        output_path: output_path.to_path_buf(),
        total_bytes: first_offset + mdat_payload_bytes,
        snapped_in_100ns,
        out_100ns,
        duration_ms: movie_duration_ms,
        track_count: sliced_tracks.len() as u32,
    })
}

fn read_ftyp_and_moov(file: &mut File, file_len: u64) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut pos = 0u64;
    let mut ftyp: Option<Vec<u8>> = None;
    let mut moov: Option<Vec<u8>> = None;
    let mut hdr = [0u8; 16];

    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))
            .map_err(|e| format!("seek failed: {e}"))?;
        let to_read = ((file_len - pos) as usize).min(16);
        file.read_exact(&mut hdr[..to_read])
            .map_err(|e| format!("read box hdr failed: {e}"))?;

        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let fourcc = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let size = if size32 == 1 && to_read >= 16 {
            u64::from_be_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ])
        } else if size32 == 0 {
            file_len - pos
        } else {
            size32
        };

        if size < 8 || pos + size > file_len {
            return Err(format!("invalid box size {size} at {pos}"));
        }

        if &fourcc == b"ftyp" && size <= 1024 * 1024 {
            let mut buf = vec![0u8; size as usize];
            file.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
            file.read_exact(&mut buf).map_err(|e| e.to_string())?;
            ftyp = Some(buf);
        } else if &fourcc == b"moov" {
            if size > 128 * 1024 * 1024 {
                return Err("moov box exceeds 128 MiB safety limit".into());
            }
            let mut buf = vec![0u8; size as usize];
            file.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
            file.read_exact(&mut buf).map_err(|e| e.to_string())?;
            moov = Some(buf);
        }

        if ftyp.is_some() && moov.is_some() {
            break;
        }
        pos += size;
    }

    let ftyp_bytes = ftyp.unwrap_or_else(|| {
        let mut b = Vec::new();
        b.extend_from_slice(b"isom\0\0\x02\0isomiso2mp41");
        wrap_box(b"ftyp", &b)
    });
    let moov_bytes = moov.ok_or_else(|| "MP4 не содержит бокс moov".to_string())?;
    Ok((ftyp_bytes, moov_bytes))
}

fn iter_child_boxes(container_body: &[u8]) -> Vec<([u8; 4], &[u8], &[u8])> {
    // Returns (fourcc, full_box_slice, body_slice)
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= container_body.len() {
        let size32 = u32::from_be_bytes([
            container_body[pos],
            container_body[pos + 1],
            container_body[pos + 2],
            container_body[pos + 3],
        ]) as usize;
        let fourcc = [
            container_body[pos + 4],
            container_body[pos + 5],
            container_body[pos + 6],
            container_body[pos + 7],
        ];
        let (hdr_len, size) = if size32 == 1 && pos + 16 <= container_body.len() {
            let s64 = u64::from_be_bytes([
                container_body[pos + 8],
                container_body[pos + 9],
                container_body[pos + 10],
                container_body[pos + 11],
                container_body[pos + 12],
                container_body[pos + 13],
                container_body[pos + 14],
                container_body[pos + 15],
            ]) as usize;
            (16, s64)
        } else if size32 == 0 {
            (8, container_body.len() - pos)
        } else {
            (8, size32)
        };
        if size < hdr_len || pos + size > container_body.len() {
            break;
        }
        out.push((
            fourcc,
            &container_body[pos..pos + size],
            &container_body[pos + hdr_len..pos + size],
        ));
        pos += size;
    }
    out
}

fn parse_moov_tracks(moov_full: &[u8]) -> Result<(u32, Vec<ParsedTrack>), String> {
    let moov_body = moov_full.get(8..).ok_or("invalid moov")?;
    let mut movie_timescale = 1_000u32;
    let mut tracks = Vec::new();

    for (tag, _, body) in iter_child_boxes(moov_body) {
        if &tag == b"mvhd" && body.len() >= 24 {
            let ver = body[0];
            movie_timescale = if ver == 1 && body.len() >= 24 {
                u32::from_be_bytes([body[20], body[21], body[22], body[23]])
            } else if body.len() >= 16 {
                u32::from_be_bytes([body[12], body[13], body[14], body[15]])
            } else {
                1_000
            }
            .max(1);
        } else if &tag == b"trak" {
            if let Ok(tr) = parse_single_trak(body, movie_timescale) {
                tracks.push(tr);
            }
        }
    }

    Ok((movie_timescale, tracks))
}

fn parse_single_trak(trak_body: &[u8], movie_timescale: u32) -> Result<ParsedTrack, String> {
    let mut track_id = 1u32;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut edit_delay_100ns = 0i64;
    let mut mdia_body: Option<&[u8]> = None;

    for (tag, _, body) in iter_child_boxes(trak_body) {
        if &tag == b"tkhd" && body.len() >= 84 {
            let ver = body[0];
            if ver == 1 && body.len() >= 96 {
                track_id = u32::from_be_bytes([body[20], body[21], body[22], body[23]]);
                width = u32::from_be_bytes([body[88], body[89], body[90], body[91]]) >> 16;
                height = u32::from_be_bytes([body[92], body[93], body[94], body[95]]) >> 16;
            } else {
                track_id = u32::from_be_bytes([body[12], body[13], body[14], body[15]]);
                width = u32::from_be_bytes([body[76], body[77], body[78], body[79]]) >> 16;
                height = u32::from_be_bytes([body[80], body[81], body[82], body[83]]) >> 16;
            }
        } else if &tag == b"edts" {
            for (etag, _, ebody) in iter_child_boxes(body) {
                if &etag == b"elst" && ebody.len() >= 8 {
                    let ver = ebody[0];
                    let cnt = u32::from_be_bytes([ebody[4], ebody[5], ebody[6], ebody[7]]);
                    if cnt >= 1 {
                        if ver == 1 && ebody.len() >= 28 {
                            let seg_dur = u64::from_be_bytes([
                                ebody[8], ebody[9], ebody[10], ebody[11], ebody[12], ebody[13],
                                ebody[14], ebody[15],
                            ]);
                            let media_time = i64::from_be_bytes([
                                ebody[16], ebody[17], ebody[18], ebody[19], ebody[20], ebody[21],
                                ebody[22], ebody[23],
                            ]);
                            if media_time == -1 {
                                edit_delay_100ns = sample_time_to_100ns(seg_dur as i64, movie_timescale);
                            }
                        } else if ver == 0 && ebody.len() >= 20 {
                            let seg_dur = u32::from_be_bytes([ebody[8], ebody[9], ebody[10], ebody[11]]);
                            let media_time = i32::from_be_bytes([ebody[12], ebody[13], ebody[14], ebody[15]]);
                            if media_time == -1 {
                                edit_delay_100ns = sample_time_to_100ns(seg_dur as i64, movie_timescale);
                            }
                        }
                    }
                }
            }
        } else if &tag == b"mdia" {
            mdia_body = Some(body);
        }
    }

    let mdia = mdia_body.ok_or("trak missing mdia")?;
    let mut timescale = 90_000u32;
    let mut handler_type = *b"vide";
    let mut handler_name = String::new();
    let mut minf_body: Option<&[u8]> = None;

    for (tag, _, body) in iter_child_boxes(mdia) {
        if &tag == b"mdhd" && body.len() >= 24 {
            let ver = body[0];
            timescale = if ver == 1 && body.len() >= 24 {
                u32::from_be_bytes([body[20], body[21], body[22], body[23]])
            } else {
                u32::from_be_bytes([body[12], body[13], body[14], body[15]])
            }
            .max(1);
        } else if &tag == b"hdlr" && body.len() >= 24 {
            handler_type = [body[8], body[9], body[10], body[11]];
            let name_bytes = &body[24..];
            let end = name_bytes.iter().position(|&b| b == 0).unwrap_or(name_bytes.len());
            handler_name = String::from_utf8_lossy(&name_bytes[..end]).into_owned();
        } else if &tag == b"minf" {
            minf_body = Some(body);
        }
    }

    let minf = minf_body.ok_or("mdia missing minf")?;
    let stbl = iter_child_boxes(minf)
        .into_iter()
        .find(|(t, _, _)| t == b"stbl")
        .map(|(_, _, b)| b)
        .ok_or("minf missing stbl")?;

    let mut stsd_box_bytes = Vec::new();
    let mut stts: Vec<(u32, u32)> = Vec::new();
    let mut ctts: Vec<(u32, i32)> = Vec::new();
    let mut stss: Option<Vec<u32>> = None;
    let mut stsc: Vec<(u32, u32)> = Vec::new(); // (first_chunk_1based, samples_per_chunk)
    let mut sample_sizes: Vec<u32> = Vec::new();
    let mut chunk_offsets: Vec<u64> = Vec::new();

    for (tag, full_box, body) in iter_child_boxes(stbl) {
        match &tag {
            b"stsd" => stsd_box_bytes = full_box.to_vec(),
            b"stts" if body.len() >= 8 => {
                let count = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
                let mut p = 8;
                for _ in 0..count {
                    if p + 8 > body.len() {
                        break;
                    }
                    let c = u32::from_be_bytes([body[p], body[p + 1], body[p + 2], body[p + 3]]);
                    let d = u32::from_be_bytes([body[p + 4], body[p + 5], body[p + 6], body[p + 7]]);
                    stts.push((c, d));
                    p += 8;
                }
            }
            b"ctts" if body.len() >= 8 => {
                let count = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
                let mut p = 8;
                for _ in 0..count {
                    if p + 8 > body.len() {
                        break;
                    }
                    let c = u32::from_be_bytes([body[p], body[p + 1], body[p + 2], body[p + 3]]);
                    let o = i32::from_be_bytes([body[p + 4], body[p + 5], body[p + 6], body[p + 7]]);
                    ctts.push((c, o));
                    p += 8;
                }
            }
            b"stss" if body.len() >= 8 => {
                let count = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
                let mut kfs = Vec::with_capacity(count);
                let mut p = 8;
                for _ in 0..count {
                    if p + 4 > body.len() {
                        break;
                    }
                    kfs.push(u32::from_be_bytes([body[p], body[p + 1], body[p + 2], body[p + 3]]));
                    p += 4;
                }
                stss = Some(kfs);
            }
            b"stsc" if body.len() >= 8 => {
                let count = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
                let mut p = 8;
                for _ in 0..count {
                    if p + 12 > body.len() {
                        break;
                    }
                    let first = u32::from_be_bytes([body[p], body[p + 1], body[p + 2], body[p + 3]]);
                    let spc = u32::from_be_bytes([body[p + 4], body[p + 5], body[p + 6], body[p + 7]]);
                    stsc.push((first, spc));
                    p += 12;
                }
            }
            b"stsz" if body.len() >= 12 => {
                let fixed_size = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                let count = u32::from_be_bytes([body[8], body[9], body[10], body[11]]) as usize;
                if fixed_size != 0 {
                    sample_sizes.resize(count, fixed_size);
                } else {
                    sample_sizes.reserve(count);
                    let mut p = 12;
                    for _ in 0..count {
                        if p + 4 > body.len() {
                            break;
                        }
                        sample_sizes.push(u32::from_be_bytes([
                            body[p],
                            body[p + 1],
                            body[p + 2],
                            body[p + 3],
                        ]));
                        p += 4;
                    }
                }
            }
            b"stco" if body.len() >= 8 => {
                let count = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
                let mut p = 8;
                for _ in 0..count {
                    if p + 4 > body.len() {
                        break;
                    }
                    chunk_offsets.push(u32::from_be_bytes([
                        body[p],
                        body[p + 1],
                        body[p + 2],
                        body[p + 3],
                    ]) as u64);
                    p += 4;
                }
            }
            b"co64" if body.len() >= 8 => {
                let count = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
                let mut p = 8;
                for _ in 0..count {
                    if p + 8 > body.len() {
                        break;
                    }
                    chunk_offsets.push(u64::from_be_bytes([
                        body[p],
                        body[p + 1],
                        body[p + 2],
                        body[p + 3],
                        body[p + 4],
                        body[p + 5],
                        body[p + 6],
                        body[p + 7],
                    ]));
                    p += 8;
                }
            }
            _ => {}
        }
    }

    if stsd_box_bytes.is_empty() || sample_sizes.is_empty() || chunk_offsets.is_empty() {
        return Err("track missing required sample tables".into());
    }

    // Expand sample durations & composition offsets.
    let mut durations = Vec::with_capacity(sample_sizes.len());
    for (cnt, delta) in stts {
        for _ in 0..cnt {
            if durations.len() >= sample_sizes.len() {
                break;
            }
            durations.push(delta);
        }
    }
    durations.resize(sample_sizes.len(), 1);

    let mut ctts_expanded = Vec::with_capacity(sample_sizes.len());
    for (cnt, off) in ctts {
        for _ in 0..cnt {
            if ctts_expanded.len() >= sample_sizes.len() {
                break;
            }
            ctts_expanded.push(off);
        }
    }

    // Map each sample index to its exact file offset via `stsc` + `stco`/`co64`.
    let mut sample_offsets = Vec::with_capacity(sample_sizes.len());
    let mut sample_idx = 0usize;
    for (chunk_idx_0, &chunk_off) in chunk_offsets.iter().enumerate() {
        let chunk_1 = (chunk_idx_0 + 1) as u32;
        let spc = stsc
            .iter()
            .rev()
            .find(|&&(first, _)| first <= chunk_1)
            .map_or(1, |&(_, spc)| spc) as usize;
        let mut cur_off = chunk_off;
        for _ in 0..spc {
            if sample_idx >= sample_sizes.len() {
                break;
            }
            sample_offsets.push(cur_off);
            cur_off += sample_sizes[sample_idx] as u64;
            sample_idx += 1;
        }
    }

    let is_audio = &handler_type == b"soun";
    let mut samples = Vec::with_capacity(sample_offsets.len());
    let mut cur_dts = 0i64;
    for i in 0..sample_offsets.len() {
        let cto = ctts_expanded.get(i).copied().unwrap_or(0) as i64;
        let is_kf = match &stss {
            Some(list) => list.binary_search(&((i + 1) as u32)).is_ok(),
            None => true,
        };
        samples.push(ParsedSampleInfo {
            offset: sample_offsets[i],
            size: sample_sizes[i],
            dts: cur_dts,
            pts: cur_dts + cto,
            duration: durations[i],
            is_keyframe: is_kf,
        });
        cur_dts += durations[i] as i64;
    }

    Ok(ParsedTrack {
        track_id,
        handler_type,
        handler_name,
        timescale,
        width,
        height,
        is_audio,
        stsd_box_bytes,
        edit_delay_100ns,
        samples,
    })
}

#[inline]
fn sample_time_to_100ns(t: i64, timescale: u32) -> i64 {
    ((t as i128 * TICKS_PER_SECOND as i128) / (timescale.max(1) as i128)) as i64
}

fn build_trimmed_stbl(
    src: &ParsedTrack,
    samples: &[ParsedSampleInfo],
    chunk_offset: u64,
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&src.stsd_box_bytes);

    // stts
    let mut stts_runs: Vec<(u32, u32)> = Vec::new();
    for s in samples {
        if let Some(last) = stts_runs.last_mut() {
            if last.1 == s.duration {
                last.0 += 1;
                continue;
            }
        }
        stts_runs.push((1, s.duration));
    }
    let mut stts_body = Vec::with_capacity(8 + stts_runs.len() * 8);
    stts_body.extend_from_slice(&[0, 0, 0, 0]);
    stts_body.extend_from_slice(&(stts_runs.len() as u32).to_be_bytes());
    for (c, d) in stts_runs {
        stts_body.extend_from_slice(&c.to_be_bytes());
        stts_body.extend_from_slice(&d.to_be_bytes());
    }
    body.extend_from_slice(&wrap_box(b"stts", &stts_body));

    // ctts (when pts != dts)
    if samples.iter().any(|s| s.pts != s.dts) {
        let mut runs: Vec<(u32, i32)> = Vec::new();
        for s in samples {
            let off = (s.pts - s.dts).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            if let Some(last) = runs.last_mut() {
                if last.1 == off {
                    last.0 += 1;
                    continue;
                }
            }
            runs.push((1, off));
        }
        let mut ctts_body = Vec::with_capacity(8 + runs.len() * 8);
        ctts_body.extend_from_slice(&[1, 0, 0, 0]);
        ctts_body.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for (c, o) in runs {
            ctts_body.extend_from_slice(&c.to_be_bytes());
            ctts_body.extend_from_slice(&o.to_be_bytes());
        }
        body.extend_from_slice(&wrap_box(b"ctts", &ctts_body));
    }

    // stss (video keyframes)
    if !src.is_audio {
        let kfs: Vec<u32> = samples
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_keyframe)
            .map(|(i, _)| (i + 1) as u32)
            .collect();
        let mut stss_body = Vec::with_capacity(8 + kfs.len() * 4);
        stss_body.extend_from_slice(&[0, 0, 0, 0]);
        stss_body.extend_from_slice(&(kfs.len() as u32).to_be_bytes());
        for k in kfs {
            stss_body.extend_from_slice(&k.to_be_bytes());
        }
        body.extend_from_slice(&wrap_box(b"stss", &stss_body));
    }

    // stsc (1 single contiguous chunk per track)
    let mut stsc_body = Vec::with_capacity(20);
    stsc_body.extend_from_slice(&[0, 0, 0, 0]);
    stsc_body.extend_from_slice(&1u32.to_be_bytes());
    stsc_body.extend_from_slice(&1u32.to_be_bytes());
    stsc_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    stsc_body.extend_from_slice(&1u32.to_be_bytes());
    body.extend_from_slice(&wrap_box(b"stsc", &stsc_body));

    // stsz
    let mut stsz_body = Vec::with_capacity(12 + samples.len() * 4);
    stsz_body.extend_from_slice(&[0, 0, 0, 0]);
    stsz_body.extend_from_slice(&0u32.to_be_bytes());
    stsz_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        stsz_body.extend_from_slice(&s.size.to_be_bytes());
    }
    body.extend_from_slice(&wrap_box(b"stsz", &stsz_body));

    // co64
    let mut co64_body = Vec::with_capacity(16);
    co64_body.extend_from_slice(&[0, 0, 0, 0]);
    co64_body.extend_from_slice(&1u32.to_be_bytes());
    co64_body.extend_from_slice(&chunk_offset.to_be_bytes());
    body.extend_from_slice(&wrap_box(b"co64", &co64_body));

    wrap_box(b"stbl", &body)
}

// ============================================================================
// Hardware Discord Export (10 MB / 25 MB, single mixed stereo AAC + NVENC H.264)
// ============================================================================

/// Transcodes `[in_100ns, out_100ns]` of `input_path` to fit inside Discord's 10 MB or 25 MB
/// file limit using hardware NVENC H.264 and mixing all audio tracks (Game + Microphone) into
/// a single stereo 48 kHz AAC-LC track so Discord plays both cleanly.
pub fn export_for_discord(
    input_path: &Path,
    output_path: &Path,
    in_100ns: i64,
    out_100ns: i64,
    preset: DiscordPreset,
    game_volume: f32,
    mic_volume: f32,
) -> Result<DiscordExportResult, String> {
    export_for_discord_with_tracks(
        input_path,
        output_path,
        in_100ns,
        out_100ns,
        preset,
        &[game_volume, mic_volume],
    )
}

/// Hardware-accelerated Discord export mixing arbitrary N audio tracks with independent per-track
/// gains (muted apps pass `0.0`) into a single 48 kHz stereo AAC-LC track.
pub fn export_for_discord_with_tracks(
    input_path: &Path,
    output_path: &Path,
    in_100ns: i64,
    out_100ns: i64,
    preset: DiscordPreset,
    track_volumes: &[f32],
) -> Result<DiscordExportResult, String> {
    if out_100ns <= in_100ns {
        return Err("Маркер Out должен быть позже маркера In".into());
    }

    let _com = ComGuard::attach_existing_or_mta().map_err(|e| e.to_string())?;
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
        .map_err(|e| format!("MFStartup(discord export): {e}"))?;

    let result = export_for_discord_inner(
        input_path,
        output_path,
        in_100ns,
        out_100ns,
        preset,
        track_volumes,
    );

    let _ = unsafe { MFShutdown() };
    result
}

fn export_for_discord_inner(
    input_path: &Path,
    output_path: &Path,
    in_100ns: i64,
    out_100ns: i64,
    preset: DiscordPreset,
    track_volumes: &[f32],
) -> Result<DiscordExportResult, String> {
    let duration_secs = ((out_100ns - in_100ns) as f64) / (TICKS_PER_SECOND as f64);
    let audio_kbps = preset.audio_bitrate_kbps();
    let video_bitrate_kbps =
        compute_discord_video_bitrate_kbps(duration_secs, preset.target_budget_mb(), audio_kbps);

    let d3d = create_shared_d3d11_device(Some(0))
        .or_else(|_| create_shared_d3d11_device(None))
        .map_err(|e| format!("D3D11 init failed: {e}"))?;

    let mut reset_token = 0u32;
    let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
    unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt) }
        .map_err(|e| format!("MFCreateDXGIDeviceManager: {e}"))?;
    let dxgi_mgr = mgr_opt.ok_or("null IMFDXGIDeviceManager")?;
    unsafe { dxgi_mgr.ResetDevice(&d3d.device, reset_token) }
        .map_err(|e| format!("ResetDevice: {e}"))?;

    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs_opt, 3) }.map_err(|e| format!("MFCreateAttributes: {e}"))?;
    let attrs = attrs_opt.ok_or("null IMFAttributes")?;
    unsafe {
        let _ = attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &dxgi_mgr);
        let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
        let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1);
    }

    let url_w = to_wide_null(&input_path.to_string_lossy());
    let reader: IMFSourceReader = unsafe { MFCreateSourceReaderFromURL(PCWSTR(url_w.as_ptr()), &attrs) }
        .map_err(|e| format!("MFCreateSourceReaderFromURL: {e}"))?;

    // Discover video stream & all audio streams.
    let mut video_stream_idx: Option<u32> = None;
    let mut audio_streams: Vec<u32> = Vec::new();
    for idx in 0..16u32 {
        let Ok(mt) = (unsafe { reader.GetNativeMediaType(idx, 0) }) else {
            break;
        };
        if let Ok(major) = unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) } {
            if major == MFMediaType_Video && video_stream_idx.is_none() {
                video_stream_idx = Some(idx);
            } else if major == MFMediaType_Audio {
                audio_streams.push(idx);
            }
        }
    }

    let v_idx = video_stream_idx.ok_or("Файл не содержит видеодорожку")?;
    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader
            .SetStreamSelection(v_idx, true)
            .map_err(|e| format!("SetStreamSelection(video): {e}"))?;
    }

    // Configure decoded video output as ARGB32 (BGRA8, fallback RGB32) on GPU for D3D11 VP -> NV12 -> NVENC H.264.
    let mut negotiated = false;
    for subtype in [MFVideoFormat_ARGB32, MFVideoFormat_RGB32] {
        let v_out_type: IMFMediaType = unsafe { MFCreateMediaType() }.map_err(|e| e.to_string())?;
        let res = unsafe {
            v_out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|_| v_out_type.SetGUID(&MF_MT_SUBTYPE, &subtype))
                .and_then(|_| reader.SetCurrentMediaType(v_idx, None, &v_out_type))
        };
        if res.is_ok() {
            negotiated = true;
            break;
        }
    }
    if !negotiated {
        return Err("SetCurrentMediaType(video ARGB32/RGB32) failed".to_string());
    }

    let cur_v_type = unsafe { reader.GetCurrentMediaType(v_idx) }.map_err(|e| e.to_string())?;
    let packed_size = unsafe { cur_v_type.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or((1920 << 32) | 1080);
    let src_w = ((packed_size >> 32) as u32).max(2);
    let src_h = ((packed_size & 0xFFFF_FFFF) as u32).max(2);

    // Downscale to max 1080p for 10 MB Discord exports when source is 1440p/4K to preserve sharpness.
    let (enc_w, enc_h) = if preset == DiscordPreset::Limit10Mb && src_h > 1080 {
        let scale = 1080.0 / (src_h as f64);
        (
            align_even_dim((src_w as f64 * scale).round() as u32),
            1080,
        )
    } else {
        (align_even_dim(src_w), align_even_dim(src_h))
    };

    // Configure all audio streams as 48 kHz stereo float PCM.
    for &a_idx in &audio_streams {
        unsafe {
            let _ = reader.SetStreamSelection(a_idx, true);
        }
        let a_type: IMFMediaType = unsafe { MFCreateMediaType() }.map_err(|e| e.to_string())?;
        unsafe {
            a_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .and_then(|_| a_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float))
                .and_then(|_| a_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, TARGET_SAMPLE_RATE))
                .and_then(|_| a_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, TARGET_CHANNELS as u32))
                .and_then(|_| reader.SetCurrentMediaType(a_idx, None, &a_type))
        }
        .map_err(|e| format!("SetCurrentMediaType(audio {a_idx}): {e}"))?;
    }

    // Seek to `in_100ns` if > 0.
    if in_100ns > 0 {
        let mut pos_var = PROPVARIANT::default();
        unsafe {
            let inner = &mut *pos_var.Anonymous.Anonymous;
            inner.vt = VT_I8;
            inner.Anonymous.hVal = in_100ns;
        }
        let _ = unsafe { reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &pos_var) };
    }

    let mut converter = D3D11VideoConverter::new_scaled(
        d3d.device.clone(),
        d3d.context.clone(),
        src_w,
        src_h,
        enc_w,
        enc_h,
        false,
        60,
    )
    .map_err(|e| format!("D3D11VideoConverter init: {e}"))?;

    let (out_w, out_h) = converter.output_dimensions();

    let enc_params = VideoEncoderParams {
        codec: VideoCodec::H264,
        nvenc_profile: crate::config::NvencProfile::Quality,
        width: out_w,
        height: out_h,
        fps: 60,
        bitrate_kbps: video_bitrate_kbps,
        is_hdr10: false,
    };
    let mut video_enc = create_video_encoder(&d3d.device, &enc_params)
        .map_err(|e| format!("Discord video encoder init: {e}"))?;
    let mut audio_enc = MfAacEncoder::new(audio_kbps * 1000)
        .map_err(|e| format!("Discord AAC encoder init: {e}"))?;

    let mut cpu_upload_tex: Option<ID3D11Texture2D> = None;
    let mut encoded_video: Vec<MediaPacket> = Vec::new();
    let mut audio_tracks_pcm: Vec<Vec<f32>> = vec![Vec::new(); audio_streams.len()];
    let mut first_video_pts: Option<i64> = None;
    let mut last_video_pts = 0i64;
    let mut force_idr = true;

    loop {
        let mut actual_stream = 0u32;
        let mut flags = 0u32;
        let mut ts_100ns = 0i64;
        let mut sample_opt = None;

        unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_ALL_STREAMS.0 as u32,
                0,
                Some(&mut actual_stream),
                Some(&mut flags),
                Some(&mut ts_100ns),
                Some(&mut sample_opt),
            )
        }
        .map_err(|e| format!("ReadSample(discord export): {e}"))?;

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }
        let Some(sample) = sample_opt else {
            continue;
        };

        if ts_100ns > out_100ns {
            if actual_stream == v_idx {
                break;
            }
            continue;
        }
        if ts_100ns < in_100ns {
            continue;
        }

        if actual_stream == v_idx {
            let rel_pts = ts_100ns - in_100ns;
            if first_video_pts.is_none() {
                first_video_pts = Some(rel_pts);
            }
            last_video_pts = rel_pts;
            let dur = unsafe { sample.GetSampleDuration() }.unwrap_or(166_667);

            let tex = extract_or_upload_video_texture(
                &d3d.device,
                &d3d.context,
                &sample,
                src_w,
                src_h,
                &mut cpu_upload_tex,
            )?;
            let nv12 = converter
                .convert(&tex)
                .map_err(|e| format!("Discord convert: {e}"))?;
            let pkts = video_enc
                .encode_texture(&nv12, rel_pts, dur, force_idr)
                .map_err(|e| format!("Discord encode_texture: {e}"))?;
            force_idr = false;
            for p in pkts {
                encoded_video.push(MediaPacket {
                    track: TrackKind::Video,
                    pts_100ns: p.pts_100ns,
                    dts_100ns: p.dts_100ns,
                    duration_100ns: p.duration_100ns,
                    is_keyframe: p.is_keyframe,
                    codec_config_gen: 1,
                    payload: p.data,
                });
            }
        } else if let Some(a_pos) = audio_streams.iter().position(|&s| s == actual_stream) {
            if let Ok(buf) = unsafe { sample.ConvertToContiguousBuffer() } {
                let mut ptr: *mut u8 = std::ptr::null_mut();
                let mut len = 0u32;
                if unsafe { buf.Lock(&mut ptr, None, Some(&mut len)) }.is_ok() {
                    if !ptr.is_null() && len >= 4 {
                        let raw = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
                        for &chunk in raw.as_chunks::<4>().0 {
                            audio_tracks_pcm[a_pos].push(f32::from_le_bytes(chunk));
                        }
                    }
                    let _ = unsafe { buf.Unlock() };
                }
            }
        }
    }

    if let Ok(tail) = video_enc.flush() {
        for p in tail {
            encoded_video.push(MediaPacket {
                track: TrackKind::Video,
                pts_100ns: p.pts_100ns,
                dts_100ns: p.dts_100ns,
                duration_100ns: p.duration_100ns,
                is_keyframe: p.is_keyframe,
                codec_config_gen: 1,
                payload: p.data,
            });
        }
    }

    if encoded_video.is_empty() {
        return Err("В выбранном диапазоне [In, Out] нет видеокадров".into());
    }

    // Mix all decoded audio tracks (Game + Microphone) into ONE stereo 48 kHz AAC-LC track!
    let max_audio_len = audio_tracks_pcm.iter().map(Vec::len).max().unwrap_or(0);
    let mut encoded_audio: Vec<MediaPacket> = Vec::new();
    if max_audio_len > 0 {
        let mut mixed_f32 = vec![0.0f32; max_audio_len];
        for (idx, track_pcm) in audio_tracks_pcm.iter().enumerate() {
            let vol = track_volumes
                .get(idx)
                .copied()
                .unwrap_or(1.0)
                .clamp(0.0, 2.0);
            if vol <= 1e-5 {
                continue;
            }
            for (dst, &s) in mixed_f32.iter_mut().zip(track_pcm.iter()) {
                *dst += s * vol;
            }
        }
        let mut resampler = AudioResampler48k::new(TARGET_SAMPLE_RATE, TARGET_CHANNELS);
        let pcm_i16 = resampler.process_to_i16_stereo(&mixed_f32, 1.0, false);
        let start_pts = first_video_pts.unwrap_or(0);
        let mut aac_pkts = audio_enc
            .encode_pcm_i16(&pcm_i16, start_pts)
            .map_err(|e| format!("Discord AAC encode: {e}"))?;
        if let Ok(flushed) = audio_enc.flush() {
            aac_pkts.extend(flushed);
        }
        for p in aac_pkts {
            encoded_audio.push(MediaPacket {
                track: TrackKind::SystemAudio,
                pts_100ns: p.pts_100ns,
                dts_100ns: p.pts_100ns,
                duration_100ns: p.duration_100ns,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: p.data,
            });
        }
    }

    let first_idr_pts = encoded_video[0].pts_100ns;
    let mut all_packets = encoded_video;
    all_packets.extend(encoded_audio);
    let total_bytes = all_packets.iter().map(|p| p.payload.len()).sum();

    let headers = Arc::new(CodecHeaders {
        generation: 1,
        video: Some(video_enc.codec_config()),
        system_audio: Some(audio_enc.codec_config()),
        mic_audio: None, // Intentionally mixed into single Track 1 for Discord!
        app_audio: Vec::new(),
    });

    let snap = ReplaySnapshot {
        codec_config_gen: 1,
        headers: Some(headers),
        first_video_idr_pts_100ns: first_idr_pts,
        last_video_pts_100ns: last_video_pts,
        packets: all_packets,
        total_bytes,
    };

    let mux = write_snapshot_mp4(&snap, output_path).map_err(|e| e.to_string())?;
    let _ = MF_SOURCE_READER_FIRST_VIDEO_STREAM;

    Ok(DiscordExportResult {
        output_path: mux.output_path,
        total_bytes: mux.total_bytes,
        duration_ms: mux.duration_ms,
        video_bitrate_kbps,
    })
}

fn extract_or_upload_video_texture(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    width: u32,
    height: u32,
    fallback_tex: &mut Option<ID3D11Texture2D>,
) -> Result<ID3D11Texture2D, String> {
    let buffer = unsafe { sample.GetBufferByIndex(0) }.map_err(|e| e.to_string())?;
    if let Ok(dxgi_buf) = buffer.cast::<IMFDXGIBuffer>() {
        let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
        if unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw) }.is_ok()
            && !raw.is_null()
        {
            let src_tex: ID3D11Texture2D = unsafe { ID3D11Texture2D::from_raw(raw) };
            let subres = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { src_tex.GetDesc(&mut src_desc) };

            if src_desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
                || src_desc.Format == DXGI_FORMAT_B8G8R8X8_UNORM
            {
                let needs_new = match fallback_tex {
                    Some(ref existing) => {
                        let mut d = D3D11_TEXTURE2D_DESC::default();
                        unsafe { existing.GetDesc(&mut d) };
                        d.Format != src_desc.Format || d.Width != width || d.Height != height
                    }
                    None => true,
                };
                if needs_new {
                    let desc = D3D11_TEXTURE2D_DESC {
                        Width: width,
                        Height: height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: src_desc.Format,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                        CPUAccessFlags: 0,
                        MiscFlags: 0,
                    };
                    let mut opt = None;
                    unsafe { device.CreateTexture2D(&desc, None, Some(&mut opt)) }
                        .map_err(|e| format!("CreateTexture2D(discord staging): {e}"))?;
                    *fallback_tex = Some(opt.ok_or("null staging texture")?);
                }
                let dst_tex = fallback_tex.as_ref().unwrap().clone();
                let copy_w = width.min(src_desc.Width);
                let copy_h = height.min(src_desc.Height);
                if copy_w > 0 && copy_h > 0 {
                    let src_box = D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: copy_w,
                        bottom: copy_h,
                        back: 1,
                    };
                    unsafe {
                        context.CopySubresourceRegion(
                            &dst_tex,
                            0,
                            0,
                            0,
                            0,
                            &src_tex,
                            subres,
                            Some(&src_box),
                        );
                    }
                    return Ok(dst_tex);
                }
            }
        }
    }

    // Software fallback upload if MF decoded on CPU or returned an unexpected GPU format.
    let dst_tex = if let Some(ref existing) = fallback_tex {
        existing.clone()
    } else {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut opt = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut opt)) }
            .map_err(|e| format!("CreateTexture2D(discord fallback): {e}"))?;
        let created = opt.ok_or("null fallback texture")?;
        *fallback_tex = Some(created.clone());
        created
    };

    let contig = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| e.to_string())?;
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut len = 0u32;
    unsafe { contig.Lock(&mut ptr, None, Some(&mut len)) }.map_err(|e| e.to_string())?;
    if !ptr.is_null() && len >= width * height * 4 {
        unsafe {
            context.UpdateSubresource(
                &dst_tex,
                0,
                None,
                ptr as *const core::ffi::c_void,
                width * 4,
                0,
            );
        }
    }
    let _ = unsafe { contig.Unlock() };
    Ok(dst_tex)
}

// Minimal ISO-BMFF helpers for trimmed moov assembly.
fn build_mvhd(duration_ms: u64, next_track_id: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(112);
    body.push(1);
    body.extend_from_slice(&[0, 0, 0]);
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
    body.extend_from_slice(&duration_ms.to_be_bytes());
    body.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    body.extend_from_slice(&0x0100u16.to_be_bytes());
    body.extend_from_slice(&[0u8; 10]);
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        body.extend_from_slice(&v.to_be_bytes());
    }
    body.extend_from_slice(&[0u8; 24]);
    body.extend_from_slice(&next_track_id.to_be_bytes());
    wrap_box(b"mvhd", &body)
}

fn build_tkhd(id: u32, duration_ms: u64, w: u32, h: u32, is_audio: bool) -> Vec<u8> {
    let mut body = Vec::with_capacity(100);
    body.push(1);
    body.extend_from_slice(&[0, 0, 0x03]);
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&id.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&duration_ms.to_be_bytes());
    body.extend_from_slice(&[0u8; 8]);
    body.extend_from_slice(&0u16.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes());
    let vol: u16 = if is_audio { 0x0100 } else { 0 };
    body.extend_from_slice(&vol.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes());
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        body.extend_from_slice(&v.to_be_bytes());
    }
    body.extend_from_slice(&(w << 16).to_be_bytes());
    body.extend_from_slice(&(h << 16).to_be_bytes());
    wrap_box(b"tkhd", &body)
}

fn build_edts(delay_ms: u64, media_ms: u64) -> Vec<u8> {
    let mut elst = Vec::with_capacity(48);
    elst.extend_from_slice(&[1, 0, 0, 0]);
    if delay_ms > 0 {
        elst.extend_from_slice(&2u32.to_be_bytes());
        elst.extend_from_slice(&delay_ms.to_be_bytes());
        elst.extend_from_slice(&(-1i64).to_be_bytes());
        elst.extend_from_slice(&1i16.to_be_bytes());
        elst.extend_from_slice(&0i16.to_be_bytes());
        elst.extend_from_slice(&media_ms.to_be_bytes());
        elst.extend_from_slice(&0i64.to_be_bytes());
        elst.extend_from_slice(&1i16.to_be_bytes());
        elst.extend_from_slice(&0i16.to_be_bytes());
    } else {
        elst.extend_from_slice(&1u32.to_be_bytes());
        elst.extend_from_slice(&media_ms.to_be_bytes());
        elst.extend_from_slice(&0i64.to_be_bytes());
        elst.extend_from_slice(&1i16.to_be_bytes());
        elst.extend_from_slice(&0i16.to_be_bytes());
    }
    wrap_box(b"edts", &wrap_box(b"elst", &elst))
}

fn build_mdhd(timescale: u32, duration: u64) -> Vec<u8> {
    let mut body = Vec::with_capacity(36);
    body.push(1);
    body.extend_from_slice(&[0, 0, 0]);
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&timescale.to_be_bytes());
    body.extend_from_slice(&duration.to_be_bytes());
    body.extend_from_slice(&0x55C4u16.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes());
    wrap_box(b"mdhd", &body)
}

fn build_hdlr(handler_type: &[u8; 4], name: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(25 + name.len());
    body.extend_from_slice(&[0, 0, 0, 0]);
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(handler_type);
    body.extend_from_slice(&[0u8; 12]);
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    wrap_box(b"hdlr", &body)
}

fn build_dinf() -> Vec<u8> {
    let url = wrap_box(b"url ", &[0, 0, 0, 1]);
    let mut dref = Vec::with_capacity(8 + url.len());
    dref.extend_from_slice(&[0, 0, 0, 0]);
    dref.extend_from_slice(&1u32.to_be_bytes());
    dref.extend_from_slice(&url);
    wrap_box(b"dinf", &wrap_box(b"dref", &dref))
}

fn wrap_box(fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let total = (8 + body.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::mp4_mux::parse_top_level_boxes;
    use crate::ring_buffer::{AudioCodecConfig, VideoCodecConfig};

    #[test]
    fn discord_bitrate_calculator_fits_under_10mb_and_25mb_budgets() {
        // 30-second clip for 10 MB preset (9.5 MB budget, 96 kbps audio)
        let v_10 = compute_discord_video_bitrate_kbps(30.0, 9.5, 96);
        let est_bytes_10 = ((v_10 + 96) as f64 * 1000.0 / 8.0) * 30.0;
        assert!(est_bytes_10 < 9_800_000.0, "est_bytes_10={est_bytes_10}");
        assert!(v_10 >= 2_000);

        // 60-second clip for 25 MB preset
        let v_25 = compute_discord_video_bitrate_kbps(60.0, 24.0, 128);
        let est_bytes_25 = ((v_25 + 128) as f64 * 1000.0 / 8.0) * 60.0;
        assert!(est_bytes_25 < 24_500_000.0, "est_bytes_25={est_bytes_25}");
    }

    #[test]
    fn lossless_trim_roundtrip_snaps_to_idr_and_preserves_all_3_tracks() {
        let dir = std::env::temp_dir().join(format!("shadowrs_trim_rt_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("source.mp4");
        let dst_path = dir.join("source_trim.mp4");

        let asc = Arc::from(vec![0x11u8, 0x90]);
        let headers = Arc::new(CodecHeaders {
            generation: 1,
            video: Some(VideoCodecConfig {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps_num: 1,
                fps_den: 1,
                is_hdr10: false,
                extra_data: Arc::from(vec![
                    0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9,
                    0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0xB0,
                ]),
            }),
            system_audio: Some(AudioCodecConfig {
                sample_rate: 48_000,
                channels: 2,
                bitrate_bps: 192_000,
                audio_specific_config: Arc::clone(&asc),
            }),
            mic_audio: Some(AudioCodecConfig {
                sample_rate: 48_000,
                channels: 2,
                bitrate_bps: 128_000,
                audio_specific_config: asc,
            }),
            app_audio: Vec::new(),
        });

        // 6 seconds of video with IDR at t=0s, t=2s, t=4s + continuous 48 kHz AAC frames (1024 samples = 21.33ms each).
        let mut packets = Vec::new();
        for sec in 0..6i64 {
            let is_kf = sec % 2 == 0;
            let nal_hdr = if is_kf { 0x65 } else { 0x41 };
            packets.push(MediaPacket {
                track: TrackKind::Video,
                pts_100ns: sec * TICKS_PER_SECOND,
                dts_100ns: sec * TICKS_PER_SECOND,
                duration_100ns: TICKS_PER_SECOND,
                is_keyframe: is_kf,
                codec_config_gen: 1,
                payload: Arc::from(vec![0, 0, 0, 1, nal_hdr, sec as u8, 0xAA, 0xBB]),
            });
        }
        // ~285 AAC frames = 6.08 seconds @ 48 kHz / 1024 samples per frame.
        for a_idx in 0..285i64 {
            let a_pts = (a_idx * 1024 * TICKS_PER_SECOND) / 48_000;
            packets.push(MediaPacket {
                track: TrackKind::SystemAudio,
                pts_100ns: a_pts,
                dts_100ns: a_pts,
                duration_100ns: 213_333,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0x21, 0x10, (a_idx & 0xFF) as u8, 0x01]),
            });
            packets.push(MediaPacket {
                track: TrackKind::MicAudio,
                pts_100ns: a_pts,
                dts_100ns: a_pts,
                duration_100ns: 213_333,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0x22, 0x10, (a_idx & 0xFF) as u8, 0x02]),
            });
        }

        let snap = ReplaySnapshot {
            codec_config_gen: 1,
            headers: Some(headers),
            first_video_idr_pts_100ns: 0,
            last_video_pts_100ns: 5 * TICKS_PER_SECOND,
            total_bytes: packets.iter().map(|p| p.payload.len()).sum(),
            packets,
        };
        write_snapshot_mp4(&snap, &src_path).expect("write source mp4");

        // Request trim [2.5s, 4.5s] -> must snap In backward to IDR at t=2.0s!
        let res = lossless_trim_mp4(
            &src_path,
            &dst_path,
            25_000_000,
            45_000_000,
        )
        .expect("lossless trim should succeed");

        assert_eq!(res.snapped_in_100ns, 20_000_000, "must snap back to 2.0s IDR");
        assert_eq!(res.track_count, 3, "must preserve Video + System + Mic");
        assert!(dst_path.exists());
        assert!(!part_path_for(&dst_path).exists());

        let trimmed_bytes = fs::read(&dst_path).unwrap();
        let top = parse_top_level_boxes(&trimmed_bytes).expect("valid MP4 boxes");
        assert_eq!(
            top.iter().map(|b| b.0).collect::<Vec<_>>(),
            vec![*b"ftyp", *b"moov", *b"mdat"]
        );
        assert_eq!(trimmed_bytes.windows(4).filter(|w| *w == b"trak").count(), 3);
        assert!(trimmed_bytes
            .windows("Основной звук".len())
            .any(|w| w == "Основной звук".as_bytes()));
        assert!(trimmed_bytes
            .windows("Микрофон".len())
            .any(|w| w == "Микрофон".as_bytes()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_app_named_tracks_roundtrip_and_muted_exclusion_on_trim() {
        use crate::ring_buffer::{AppAudioTrackHeader, AudioCodecConfig, VideoCodecConfig};

        let dir =
            std::env::temp_dir().join(format!("shadowrs_perapp_trim_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("perapp.mp4");
        let dst_path = dir.join("perapp_no_spotify.mp4");

        let asc = Arc::from(vec![0x11u8, 0x90]);
        let acfg = AudioCodecConfig {
            sample_rate: 48_000,
            channels: 2,
            bitrate_bps: 128_000,
            audio_specific_config: Arc::clone(&asc),
        };
        let headers = Arc::new(CodecHeaders {
            generation: 1,
            video: Some(VideoCodecConfig {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps_num: 1,
                fps_den: 1,
                is_hdr10: false,
                extra_data: Arc::from(vec![
                    0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9,
                    0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0xB0,
                ]),
            }),
            system_audio: None,
            mic_audio: Some(acfg.clone()),
            app_audio: vec![
                AppAudioTrackHeader {
                    slot: 0,
                    name: "CS2".into(),
                    config: acfg.clone(),
                },
                AppAudioTrackHeader {
                    slot: 1,
                    name: "Discord".into(),
                    config: acfg.clone(),
                },
                AppAudioTrackHeader {
                    slot: 2,
                    name: "Spotify".into(),
                    config: acfg,
                },
            ],
        });

        let mut packets = Vec::new();
        for sec in 0..4i64 {
            let is_kf = sec % 2 == 0;
            let nal_hdr = if is_kf { 0x65 } else { 0x41 };
            packets.push(MediaPacket {
                track: TrackKind::Video,
                pts_100ns: sec * TICKS_PER_SECOND,
                dts_100ns: sec * TICKS_PER_SECOND,
                duration_100ns: TICKS_PER_SECOND,
                is_keyframe: is_kf,
                codec_config_gen: 1,
                payload: Arc::from(vec![0, 0, 0, 1, nal_hdr, sec as u8, 0xAA, 0xBB]),
            });
        }
        let aac_step = 213_333_i64;
        for n in 0..160i64 {
            let pts = n * aac_step;
            for tk in [
                TrackKind::AppAudio(0),
                TrackKind::AppAudio(1),
                TrackKind::AppAudio(2),
                TrackKind::MicAudio,
            ] {
                packets.push(MediaPacket {
                    track: tk,
                    pts_100ns: pts,
                    dts_100ns: pts,
                    duration_100ns: aac_step,
                    is_keyframe: true,
                    codec_config_gen: 1,
                    payload: Arc::from(vec![0x21, 0x10, (n & 0xFF) as u8, 0x77]),
                });
            }
        }

        let snap = ReplaySnapshot {
            codec_config_gen: 1,
            headers: Some(headers),
            first_video_idr_pts_100ns: 0,
            last_video_pts_100ns: 3 * TICKS_PER_SECOND,
            total_bytes: packets.iter().map(|p| p.payload.len()).sum(),
            packets,
        };
        let mux = write_snapshot_mp4(&snap, &src_path).expect("mux 5-track per-app MP4");
        assert_eq!(mux.audio_track_count, 4);

        let names = read_mp4_audio_track_names(&src_path);
        assert_eq!(names, vec!["CS2", "Discord", "Spotify", "Микрофон"]);

        // Exclude muted Spotify (audio track slot 2) during lossless trim!
        let trim = lossless_trim_mp4_with_excluded_tracks(
            &src_path,
            &dst_path,
            0,
            3 * TICKS_PER_SECOND,
            &[2],
        )
        .expect("trim excluding muted Spotify should succeed");
        assert_eq!(trim.track_count, 4, "Video + CS2 + Discord + Микрофон");

        let trimmed_names = read_mp4_audio_track_names(&dst_path);
        assert_eq!(trimmed_names, vec!["CS2", "Discord", "Микрофон"]);

        let _ = fs::remove_dir_all(&dir);
    }
}
