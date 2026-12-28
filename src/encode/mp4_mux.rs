//! Spec-compliant multi-track ISO-BMFF MP4 faststart muxer (`ftyp` -> `moov` -> `mdat`).
//!
//! Supports:
//! - Track 1: Video — H.264 (`avc1`/`avcC`), HEVC (`hvc1`/`hvcC`), or AV1 (`av01`/`av1C`)
//! - Track 2 (optional): System / Game audio — AAC-LC (`mp4a`/`esds`) with `elst` A/V alignment
//! - Track 3 (optional): Microphone audio — AAC-LC (`mp4a`/`esds`) with `elst` A/V alignment
//! - `co64` 64-bit chunk offsets for all tracks, `stss` sync-sample index, `ctts` when `pts != dts`
//! - Atomic persistence: writes `<path>.part` -> `flush()` -> `sync_all()` -> atomic `rename`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::clips::part_path_for;
use crate::clock::TICKS_PER_SECOND;
use crate::config::VideoCodec;
use crate::encode::mf_audio::{
    build_aac_lc_audio_specific_config, AAC_FRAME_SAMPLES, TARGET_CHANNELS, TARGET_SAMPLE_RATE,
};
use crate::ring_buffer::{AudioCodecConfig, MediaPacket, ReplaySnapshot, TrackKind, VideoCodecConfig};

/// Media timescale used for the video track (90 kHz standard MPEG/MP4 clock).
const VIDEO_TIMESCALE: u32 = 90_000;
/// Movie header timescale (1000 Hz = milliseconds).
const MOVIE_TIMESCALE: u32 = 1_000;

#[derive(Debug)]
pub enum MuxError {
    MissingVideoHeaders,
    NoVideoSamples,
    MissingCodecConfig(&'static str),
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
}

impl std::fmt::Display for MuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingVideoHeaders => write!(f, "snapshot is missing VideoCodecConfig headers"),
            Self::NoVideoSamples => write!(f, "snapshot contains no video packets to mux"),
            Self::MissingCodecConfig(what) => write!(f, "missing codec configuration record: {what}"),
            Self::Io {
                action,
                path,
                source,
            } => write!(f, "MP4 mux {action} failed for '{}': {source}", path.display()),
        }
    }
}

impl std::error::Error for MuxError {}

#[derive(Debug, Clone)]
pub struct MuxResult {
    pub output_path: PathBuf,
    pub total_bytes: u64,
    pub video_sample_count: u32,
    pub keyframe_count: u32,
    pub audio_track_count: u32,
    pub system_audio_samples: u32,
    pub mic_audio_samples: u32,
    pub duration_ms: u64,
}

struct PreparedSample {
    data: Vec<u8>,
    dts_90k: i64,
    pts_90k: i64,
    duration_90k: u32,
    is_keyframe: bool,
}

struct PreparedAudioTrack {
    track_id: u32,
    name: String,
    sample_rate: u32,
    channels: u16,
    bitrate_bps: u32,
    audio_specific_config: Vec<u8>,
    /// Delay in movie-timescale milliseconds from `first_video_idr_pts` to the first audio sample
    /// (written into `edts/elst` as an empty edit when `> 0`).
    start_delay_ms: u64,
    total_duration_samples: u64,
    duration_ms: u64,
    samples: Vec<(Vec<u8>, u32)>, // (raw AAC frame bytes, duration in sample_rate ticks = 1024)
    total_payload_bytes: u64,
}

/// Muxes a zero-copy `ReplaySnapshot` (video + up to 2 independent AAC audio tracks) into a
/// faststart `.mp4` file atomically (`.mp4.part` -> `sync_all()` -> `rename`).
pub fn write_snapshot_mp4(
    snapshot: &ReplaySnapshot,
    final_path: &Path,
) -> Result<MuxResult, MuxError> {
    let headers = snapshot
        .headers
        .as_ref()
        .ok_or(MuxError::MissingVideoHeaders)?;
    let video_cfg = headers
        .video
        .as_ref()
        .ok_or(MuxError::MissingVideoHeaders)?;

    let video_packets: Vec<&MediaPacket> = snapshot
        .packets
        .iter()
        .filter(|p| p.track == TrackKind::Video)
        .collect();
    if video_packets.is_empty() {
        return Err(MuxError::NoVideoSamples);
    }

    // 1. Prepare video track (`avc1`/`hvc1`/`av01`).
    let (sample_entry_box, video_samples) = prepare_video_track(video_cfg, &video_packets)?;
    let video_duration_90k: u64 = video_samples.iter().map(|s| s.duration_90k as u64).sum();
    let video_duration_ms =
        (video_duration_90k * MOVIE_TIMESCALE as u64) / (VIDEO_TIMESCALE as u64);
    let video_payload_bytes: u64 = video_samples.iter().map(|s| s.data.len() as u64).sum();
    let keyframe_count = video_samples.iter().filter(|s| s.is_keyframe).count() as u32;

    // 2. Prepare independent audio tracks, strictly aligned to `first_video_idr_pts_100ns` via `elst`.
    //    Track 2 is always the main audio mix ("Основной звук", either SystemLoopback or software
    //    mix of unchecked apps), followed by any user-split per-application tracks ("Discord",
    //    "Spotify", etc.), and finally "Микрофон".
    let mut audio_tracks: Vec<PreparedAudioTrack> = Vec::with_capacity(4);
    let mut next_track_id = 2u32;

    let sys_packets: Vec<&MediaPacket> = snapshot
        .packets
        .iter()
        .filter(|p| {
            p.track == TrackKind::SystemAudio && p.pts_100ns >= snapshot.first_video_idr_pts_100ns
        })
        .collect();
    if !sys_packets.is_empty() {
        let track = prepare_audio_track(
            next_track_id,
            "Основной звук".to_string(),
            headers.system_audio.as_ref(),
            &sys_packets,
            snapshot.first_video_idr_pts_100ns,
        );
        audio_tracks.push(track);
        next_track_id += 1;
    }

    let mut app_packets_by_slot: BTreeMap<u16, Vec<&MediaPacket>> = BTreeMap::new();
    for pkt in &snapshot.packets {
        if let TrackKind::AppAudio(slot) = pkt.track {
            if pkt.pts_100ns >= snapshot.first_video_idr_pts_100ns {
                app_packets_by_slot.entry(slot).or_default().push(pkt);
            }
        }
    }

    for (slot, pkts) in &app_packets_by_slot {
        if pkts.is_empty() {
            continue;
        }
        let hdr = headers.app_audio.iter().find(|h| h.slot == *slot);
        let label = hdr
            .map(|h| h.name.clone())
            .unwrap_or_else(|| format!("Приложение {}", slot + 1));
        let track = prepare_audio_track(
            next_track_id,
            label,
            hdr.map(|h| &h.config),
            pkts,
            snapshot.first_video_idr_pts_100ns,
        );
        audio_tracks.push(track);
        next_track_id += 1;
    }

    let mic_packets: Vec<&MediaPacket> = snapshot
        .packets
        .iter()
        .filter(|p| {
            p.track == TrackKind::MicAudio && p.pts_100ns >= snapshot.first_video_idr_pts_100ns
        })
        .collect();
    if !mic_packets.is_empty() {
        let track = prepare_audio_track(
            next_track_id,
            "Микрофон".to_string(),
            headers.mic_audio.as_ref(),
            &mic_packets,
            snapshot.first_video_idr_pts_100ns,
        );
        audio_tracks.push(track);
    }

    let system_audio_samples = audio_tracks
        .iter()
        .filter(|t| t.name != "Микрофон" && t.name != "Microphone")
        .map(|t| t.samples.len() as u32)
        .sum();
    let mic_audio_samples = audio_tracks
        .iter()
        .find(|t| t.name == "Микрофон" || t.name == "Microphone")
        .map_or(0, |t| t.samples.len() as u32);

    let movie_duration_ms = audio_tracks
        .iter()
        .map(|t| t.start_delay_ms.saturating_add(t.duration_ms))
        .fold(video_duration_ms, u64::max);

    let mdat_payload_bytes: u64 = video_payload_bytes
        + audio_tracks
            .iter()
            .map(|t| t.total_payload_bytes)
            .sum::<u64>();

    // 3. Build `ftyp` and compute exact `moov` size using placeholder zero offsets.
    let ftyp = build_ftyp_box(video_cfg.codec);
    let zero_audio_offsets = vec![0u64; audio_tracks.len()];
    let moov_probe = build_moov_box(
        video_cfg,
        &sample_entry_box,
        &video_samples,
        video_duration_90k,
        video_duration_ms,
        movie_duration_ms,
        0,
        &audio_tracks,
        &zero_audio_offsets,
    );

    // Extended 64-bit `mdat` header is always 16 bytes ([size=1][b"mdat"][u64 total_box_size]).
    let mdat_header_size: u64 = 16;
    let video_chunk_offset = ftyp.len() as u64 + moov_probe.len() as u64 + mdat_header_size;
    let mut running_offset = video_chunk_offset + video_payload_bytes;
    let mut audio_offsets = Vec::with_capacity(audio_tracks.len());
    for track in &audio_tracks {
        audio_offsets.push(running_offset);
        running_offset += track.total_payload_bytes;
    }

    let moov = build_moov_box(
        video_cfg,
        &sample_entry_box,
        &video_samples,
        video_duration_90k,
        video_duration_ms,
        movie_duration_ms,
        video_chunk_offset,
        &audio_tracks,
        &audio_offsets,
    );
    debug_assert_eq!(moov.len(), moov_probe.len());

    // 4. Atomic write: `<final_path>.part` -> flush -> sync_all -> rename.
    if let Some(parent) = final_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|source| MuxError::Io {
                action: "create_dir_all",
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }

    let part_path = part_path_for(final_path);
    let total_file_bytes = video_chunk_offset + mdat_payload_bytes;

    let write_res = (|| -> Result<(), MuxError> {
        let file = File::create(&part_path).map_err(|source| MuxError::Io {
            action: "create_part",
            path: part_path.clone(),
            source,
        })?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);

        writer.write_all(&ftyp).map_err(|source| MuxError::Io {
            action: "write_ftyp",
            path: part_path.clone(),
            source,
        })?;
        writer.write_all(&moov).map_err(|source| MuxError::Io {
            action: "write_moov",
            path: part_path.clone(),
            source,
        })?;

        // 64-bit extended `mdat` header.
        let mdat_total_size = mdat_header_size + mdat_payload_bytes;
        writer.write_all(&1u32.to_be_bytes()).map_err(|source| MuxError::Io {
            action: "write_mdat_hdr",
            path: part_path.clone(),
            source,
        })?;
        writer.write_all(b"mdat").map_err(|source| MuxError::Io {
            action: "write_mdat_tag",
            path: part_path.clone(),
            source,
        })?;
        writer
            .write_all(&mdat_total_size.to_be_bytes())
            .map_err(|source| MuxError::Io {
                action: "write_mdat_size",
                path: part_path.clone(),
                source,
            })?;

        // Track 1 (Video) chunk.
        for s in &video_samples {
            writer.write_all(&s.data).map_err(|source| MuxError::Io {
                action: "write_video_sample",
                path: part_path.clone(),
                source,
            })?;
        }
        // Track 2+ (Audio) chunks in exact `audio_offsets` order.
        for track in &audio_tracks {
            for (data, _) in &track.samples {
                writer.write_all(data).map_err(|source| MuxError::Io {
                    action: "write_audio_sample",
                    path: part_path.clone(),
                    source,
                })?;
            }
        }

        writer.flush().map_err(|source| MuxError::Io {
            action: "flush_part",
            path: part_path.clone(),
            source,
        })?;
        let file = writer.into_inner().map_err(|e| MuxError::Io {
            action: "into_inner",
            path: part_path.clone(),
            source: e.into_error(),
        })?;
        file.sync_all().map_err(|source| MuxError::Io {
            action: "sync_all",
            path: part_path.clone(),
            source,
        })?;
        drop(file);

        fs::rename(&part_path, final_path).map_err(|source| MuxError::Io {
            action: "atomic_rename",
            path: final_path.to_path_buf(),
            source,
        })?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&part_path);
    }
    write_res?;

    Ok(MuxResult {
        output_path: final_path.to_path_buf(),
        total_bytes: total_file_bytes,
        video_sample_count: video_samples.len() as u32,
        keyframe_count,
        audio_track_count: audio_tracks.len() as u32,
        system_audio_samples,
        mic_audio_samples,
        duration_ms: movie_duration_ms,
    })
}

fn prepare_audio_track(
    track_id: u32,
    name: String,
    cfg: Option<&AudioCodecConfig>,
    packets: &[&MediaPacket],
    first_video_idr_pts_100ns: i64,
) -> PreparedAudioTrack {
    let sample_rate = cfg.map_or(TARGET_SAMPLE_RATE, |c| c.sample_rate.max(8_000));
    let channels = cfg.map_or(TARGET_CHANNELS, |c| c.channels.max(1));
    let bitrate_bps = cfg.map_or(192_000, |c| c.bitrate_bps.max(64_000));
    let asc = cfg
        .filter(|c| !c.audio_specific_config.is_empty())
        .map(|c| c.audio_specific_config.to_vec())
        .unwrap_or_else(|| build_aac_lc_audio_specific_config(sample_rate, channels).to_vec());

    let first_audio_pts = packets[0].pts_100ns;
    let delta_100ns = first_audio_pts.saturating_sub(first_video_idr_pts_100ns).max(0);
    let start_delay_ms = (delta_100ns as u64) / 10_000;

    // Each raw AAC-LC access unit decodes to 1024 PCM samples.
    let mut samples = Vec::with_capacity(packets.len());
    let mut total_payload_bytes = 0u64;
    let mut total_duration_samples = 0u64;

    for p in packets {
        let dur_samples = 1024u32;
        total_payload_bytes += p.payload.len() as u64;
        total_duration_samples += dur_samples as u64;
        samples.push((p.payload.to_vec(), dur_samples));
    }

    let duration_ms = (total_duration_samples * MOVIE_TIMESCALE as u64) / (sample_rate as u64);

    PreparedAudioTrack {
        track_id,
        name,
        sample_rate,
        channels,
        bitrate_bps,
        audio_specific_config: asc,
        start_delay_ms,
        total_duration_samples,
        duration_ms,
        samples,
        total_payload_bytes,
    }
}

fn prepare_video_track(
    cfg: &VideoCodecConfig,
    packets: &[&MediaPacket],
) -> Result<(Vec<u8>, Vec<PreparedSample>), MuxError> {
    let base_dts = packets[0].dts_100ns;
    let default_dur_90k = if cfg.fps_num > 0 {
        ((VIDEO_TIMESCALE as u64 * cfg.fps_den.max(1) as u64) / cfg.fps_num as u64).max(1) as u32
    } else {
        1500
    };

    let mut dts_list = Vec::with_capacity(packets.len());
    let mut pts_list = Vec::with_capacity(packets.len());
    for p in packets {
        let rel_dts = p.dts_100ns.saturating_sub(base_dts);
        let rel_pts = p.pts_100ns.saturating_sub(base_dts);
        dts_list.push(ticks_100ns_to_90k(rel_dts));
        pts_list.push(ticks_100ns_to_90k(rel_pts));
    }

    for i in 1..dts_list.len() {
        if dts_list[i] <= dts_list[i - 1] {
            dts_list[i] = dts_list[i - 1] + 1;
        }
    }

    let mut samples = Vec::with_capacity(packets.len());
    let mut collected_sps: Vec<Vec<u8>> = Vec::new();
    let mut collected_pps: Vec<Vec<u8>> = Vec::new();
    let mut collected_vps: Vec<Vec<u8>> = Vec::new();
    let mut av1_seq_hdr_obu: Option<Vec<u8>> = None;

    match cfg.codec {
        VideoCodec::H264 => {
            for nal in split_annex_b_nals(&cfg.extra_data) {
                let nal_type = nal[0] & 0x1F;
                if nal_type == 7 && !collected_sps.iter().any(|s| s.as_slice() == nal) {
                    collected_sps.push(nal.to_vec());
                } else if nal_type == 8 && !collected_pps.iter().any(|p| p.as_slice() == nal) {
                    collected_pps.push(nal.to_vec());
                }
            }
        }
        VideoCodec::Hevc => {
            for nal in split_annex_b_nals(&cfg.extra_data) {
                let nal_type = (nal[0] >> 1) & 0x3F;
                if nal_type == 32 && !collected_vps.iter().any(|v| v.as_slice() == nal) {
                    collected_vps.push(nal.to_vec());
                } else if nal_type == 33 && !collected_sps.iter().any(|s| s.as_slice() == nal) {
                    collected_sps.push(nal.to_vec());
                } else if nal_type == 34 && !collected_pps.iter().any(|p| p.as_slice() == nal) {
                    collected_pps.push(nal.to_vec());
                }
            }
        }
        VideoCodec::Av1 => {
            av1_seq_hdr_obu = find_av1_sequence_header_obu(&cfg.extra_data);
        }
    }

    for (idx, p) in packets.iter().enumerate() {
        let dur_90k = if idx + 1 < dts_list.len() {
            (dts_list[idx + 1] - dts_list[idx]).clamp(1, u32::MAX as i64) as u32
        } else if p.duration_100ns > 0 {
            ticks_100ns_to_90k(p.duration_100ns).clamp(1, u32::MAX as i64) as u32
        } else {
            default_dur_90k
        };

        let sample_bytes = match cfg.codec {
            VideoCodec::H264 => {
                let mut out = Vec::with_capacity(p.payload.len() + 16);
                for nal in split_annex_b_nals(&p.payload) {
                    let nal_type = nal[0] & 0x1F;
                    if nal_type == 7 && !collected_sps.iter().any(|s| s.as_slice() == nal) {
                        collected_sps.push(nal.to_vec());
                    } else if nal_type == 8 && !collected_pps.iter().any(|x| x.as_slice() == nal) {
                        collected_pps.push(nal.to_vec());
                    }
                    if nal_type == 9 {
                        continue;
                    }
                    out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    out.extend_from_slice(nal);
                }
                if out.is_empty() {
                    p.payload.to_vec()
                } else {
                    out
                }
            }
            VideoCodec::Hevc => {
                let mut out = Vec::with_capacity(p.payload.len() + 16);
                for nal in split_annex_b_nals(&p.payload) {
                    let nal_type = (nal[0] >> 1) & 0x3F;
                    if nal_type == 32 && !collected_vps.iter().any(|v| v.as_slice() == nal) {
                        collected_vps.push(nal.to_vec());
                    } else if nal_type == 33 && !collected_sps.iter().any(|s| s.as_slice() == nal) {
                        collected_sps.push(nal.to_vec());
                    } else if nal_type == 34 && !collected_pps.iter().any(|x| x.as_slice() == nal) {
                        collected_pps.push(nal.to_vec());
                    }
                    if nal_type == 35 {
                        continue;
                    }
                    out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    out.extend_from_slice(nal);
                }
                if out.is_empty() {
                    p.payload.to_vec()
                } else {
                    out
                }
            }
            VideoCodec::Av1 => {
                if av1_seq_hdr_obu.is_none() {
                    av1_seq_hdr_obu = find_av1_sequence_header_obu(&p.payload);
                }
                strip_av1_temporal_delimiters(&p.payload)
            }
        };

        samples.push(PreparedSample {
            data: sample_bytes,
            dts_90k: dts_list[idx],
            pts_90k: pts_list[idx],
            duration_90k: dur_90k,
            is_keyframe: p.is_keyframe,
        });
    }

    let sample_entry_box = match cfg.codec {
        VideoCodec::H264 => {
            if collected_sps.is_empty() || collected_pps.is_empty() {
                return Err(MuxError::MissingCodecConfig("H.264 SPS/PPS for avcC"));
            }
            let avcc = build_avcc_box(&collected_sps, &collected_pps);
            build_visual_sample_entry(b"avc1", cfg.width, cfg.height, &avcc, cfg.is_hdr10)
        }
        VideoCodec::Hevc => {
            if collected_sps.is_empty() || collected_pps.is_empty() {
                return Err(MuxError::MissingCodecConfig("HEVC VPS/SPS/PPS for hvcC"));
            }
            let hvcc = build_hvcc_box(&collected_vps, &collected_sps, &collected_pps, cfg.is_hdr10);
            build_visual_sample_entry(b"hvc1", cfg.width, cfg.height, &hvcc, cfg.is_hdr10)
        }
        VideoCodec::Av1 => {
            let seq_obu = av1_seq_hdr_obu
                .ok_or(MuxError::MissingCodecConfig("AV1 Sequence Header OBU for av1C"))?;
            let av1c = build_av1c_box(&seq_obu, cfg.is_hdr10);
            build_visual_sample_entry(b"av01", cfg.width, cfg.height, &av1c, cfg.is_hdr10)
        }
    };

    Ok((sample_entry_box, samples))
}

#[inline]
fn ticks_100ns_to_90k(ticks: i64) -> i64 {
    ((ticks as i128 * VIDEO_TIMESCALE as i128) / TICKS_PER_SECOND as i128) as i64
}

/// Splits an Annex-B byte stream (`00 00 01` / `00 00 00 01`) into raw NAL unit slices.
pub fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nals = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let payload_start = starts[idx].1;
        let payload_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if payload_end > payload_start {
            nals.push(&data[payload_start..payload_end]);
        }
    }
    nals
}

fn nal_to_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0u32;
    for &b in nal {
        if zeros == 2 && b == 3 {
            zeros = 0;
            continue;
        }
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        out.push(b);
    }
    out
}

fn build_avcc_box(sps_list: &[Vec<u8>], pps_list: &[Vec<u8>]) -> Vec<u8> {
    let sps0 = &sps_list[0];
    let profile = *sps0.get(1).unwrap_or(&100);
    let compat = *sps0.get(2).unwrap_or(&0);
    let level = *sps0.get(3).unwrap_or(&41);

    let mut body = vec![
        1,       // configurationVersion
        profile,
        compat,
        level,
        0xFF,    // 6 reserved 1-bits + lengthSizeMinusOne (3 => 4 bytes)
    ];

    let sps_count = sps_list.len().min(31);
    body.push(0xE0 | (sps_count as u8));
    for sps in sps_list.iter().take(sps_count) {
        body.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        body.extend_from_slice(sps);
    }

    let pps_count = pps_list.len().min(255);
    body.push(pps_count as u8);
    for pps in pps_list.iter().take(pps_count) {
        body.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        body.extend_from_slice(pps);
    }

    wrap_box(b"avcC", &body)
}

fn build_hvcc_box(
    vps_list: &[Vec<u8>],
    sps_list: &[Vec<u8>],
    pps_list: &[Vec<u8>],
    is_hdr10: bool,
) -> Vec<u8> {
    let rbsp = nal_to_rbsp(&sps_list[0]);
    let ptl_byte0 = *rbsp.get(3).unwrap_or(if is_hdr10 { &2 } else { &1 });
    let profile_compat = [
        *rbsp.get(4).unwrap_or(&0x60),
        *rbsp.get(5).unwrap_or(&0),
        *rbsp.get(6).unwrap_or(&0),
        *rbsp.get(7).unwrap_or(&0),
    ];
    let constraint_flags = [
        *rbsp.get(8).unwrap_or(&0x90),
        *rbsp.get(9).unwrap_or(&0),
        *rbsp.get(10).unwrap_or(&0),
        *rbsp.get(11).unwrap_or(&0),
        *rbsp.get(12).unwrap_or(&0),
        *rbsp.get(13).unwrap_or(&0),
    ];
    let general_level_idc = *rbsp.get(14).unwrap_or(&120);

    // bitDepthLumaMinus8 / bitDepthChromaMinus8: 0 (0xF8) for 8-bit SDR, 2 (0xFA) for 10-bit HDR10.
    let bit_depth_byte = if is_hdr10 { 0xFA } else { 0xF8 };

    let mut body = Vec::with_capacity(64);
    body.push(1);
    body.push(ptl_byte0);
    body.extend_from_slice(&profile_compat);
    body.extend_from_slice(&constraint_flags);
    body.push(general_level_idc);
    body.extend_from_slice(&0xF000u16.to_be_bytes());
    body.push(0xFC);
    body.push(0xFD);
    body.push(bit_depth_byte);
    body.push(bit_depth_byte);
    body.extend_from_slice(&0u16.to_be_bytes());
    body.push(0x0F);

    let mut num_arrays = 0u8;
    if !vps_list.is_empty() {
        num_arrays += 1;
    }
    if !sps_list.is_empty() {
        num_arrays += 1;
    }
    if !pps_list.is_empty() {
        num_arrays += 1;
    }
    body.push(num_arrays);

    let mut push_array = |nal_type: u8, items: &[Vec<u8>]| {
        if items.is_empty() {
            return;
        }
        body.push(0x80 | (nal_type & 0x3F));
        body.extend_from_slice(&(items.len() as u16).to_be_bytes());
        for nal in items {
            body.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            body.extend_from_slice(nal);
        }
    };

    push_array(32, vps_list);
    push_array(33, sps_list);
    push_array(34, pps_list);

    wrap_box(b"hvcC", &body)
}

pub fn find_av1_sequence_header_obu(data: &[u8]) -> Option<Vec<u8>> {
    let mut offset = 0usize;
    while offset < data.len() {
        let (obu_type, obu_slice, next_offset) = parse_next_obu(data, offset)?;
        if obu_type == 1 {
            return Some(obu_slice.to_vec());
        }
        offset = next_offset;
    }
    None
}

pub fn strip_av1_temporal_delimiters(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut offset = 0usize;
    while offset < data.len() {
        let Some((obu_type, obu_slice, next_offset)) = parse_next_obu(data, offset) else {
            out.extend_from_slice(&data[offset..]);
            break;
        };
        if obu_type != 2 {
            out.extend_from_slice(obu_slice);
        }
        offset = next_offset;
    }
    out
}

fn parse_next_obu(data: &[u8], start: usize) -> Option<(u8, &[u8], usize)> {
    let hdr = *data.get(start)?;
    let obu_type = (hdr >> 3) & 0x0F;
    let has_ext = ((hdr >> 2) & 1) != 0;
    let has_size = ((hdr >> 1) & 1) != 0;

    let mut pos = start + 1;
    if has_ext {
        if pos >= data.len() {
            return None;
        }
        pos += 1;
    }

    let payload_len = if has_size {
        let (val, consumed) = read_leb128(&data[pos..])?;
        pos += consumed;
        val as usize
    } else {
        data.len().checked_sub(pos)?
    };

    let end = pos.checked_add(payload_len)?;
    if end > data.len() {
        return None;
    }
    Some((obu_type, &data[start..end], end))
}

fn read_leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for (i, &byte) in data.iter().take(8).enumerate() {
        value |= ((byte & 0x7F) as u64) << (i * 7);
        if (byte & 0x80) == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bits(&mut self, count: usize) -> Option<u32> {
        let mut val = 0u32;
        for _ in 0..count {
            let byte_idx = self.bit_pos / 8;
            let bit_idx = 7 - (self.bit_pos % 8);
            let byte = *self.data.get(byte_idx)?;
            val = (val << 1) | (((byte >> bit_idx) & 1) as u32);
            self.bit_pos += 1;
        }
        Some(val)
    }

    fn read_bit(&mut self) -> Option<bool> {
        Some(self.read_bits(1)? != 0)
    }
}

fn build_av1c_box(seq_hdr_obu: &[u8], is_hdr10: bool) -> Vec<u8> {
    let payload = extract_obu_payload(seq_hdr_obu).unwrap_or(seq_hdr_obu);
    let mut br = BitReader::new(payload);

    let seq_profile = br.read_bits(3).unwrap_or(0) as u8;
    let _still_picture = br.read_bit().unwrap_or(false);
    let reduced_still = br.read_bit().unwrap_or(false);

    let (seq_level_idx_0, seq_tier_0) = if reduced_still {
        (br.read_bits(5).unwrap_or(13) as u8, 0u8)
    } else {
        let timing_info_present = br.read_bit().unwrap_or(false);
        let mut decoder_model_present = false;
        let mut buffer_delay_len_minus_1 = 0usize;
        if timing_info_present {
            let _num_units = br.read_bits(32);
            let _time_scale = br.read_bits(32);
            let equal_pic = br.read_bit().unwrap_or(false);
            if equal_pic {
                let _ = skip_uvlc(&mut br);
            }
            decoder_model_present = br.read_bit().unwrap_or(false);
            if decoder_model_present {
                buffer_delay_len_minus_1 = br.read_bits(5).unwrap_or(0) as usize;
                let _ = br.read_bits(32);
                let _ = br.read_bits(10);
            }
        }
        let initial_display_present = br.read_bit().unwrap_or(false);
        let op_points_cnt_minus_1 = br.read_bits(5).unwrap_or(0);
        let mut level0 = 13u8;
        let mut tier0 = 0u8;
        for i in 0..=op_points_cnt_minus_1 {
            let _idc = br.read_bits(12);
            let lvl = br.read_bits(5).unwrap_or(13) as u8;
            let tier = if lvl > 7 {
                br.read_bits(1).unwrap_or(0) as u8
            } else {
                0
            };
            if i == 0 {
                level0 = lvl;
                tier0 = tier;
            }
            if decoder_model_present && br.read_bit().unwrap_or(false) {
                let n = buffer_delay_len_minus_1 + 1;
                let _ = br.read_bits(n);
                let _ = br.read_bits(n);
                let _ = br.read_bit();
            }
            if initial_display_present && br.read_bit().unwrap_or(false) {
                let _ = br.read_bits(4);
            }
        }
        (level0, tier0)
    };

    let high_bitdepth: u8 = u8::from(is_hdr10);
    let twelve_bit: u8 = 0;
    let monochrome: u8 = 0;
    let chroma_sub_x: u8 = 1;
    let chroma_sub_y: u8 = 1;
    let chroma_pos: u8 = 0;

    let mut body = Vec::with_capacity(4 + seq_hdr_obu.len());
    body.push(0x81);
    body.push(((seq_profile & 0x07) << 5) | (seq_level_idx_0 & 0x1F));
    body.push(
        ((seq_tier_0 & 1) << 7)
            | ((high_bitdepth & 1) << 6)
            | ((twelve_bit & 1) << 5)
            | ((monochrome & 1) << 4)
            | ((chroma_sub_x & 1) << 3)
            | ((chroma_sub_y & 1) << 2)
            | (chroma_pos & 0x03),
    );
    body.push(0x00);
    body.extend_from_slice(seq_hdr_obu);

    wrap_box(b"av1C", &body)
}

fn extract_obu_payload(obu: &[u8]) -> Option<&[u8]> {
    let hdr = *obu.first()?;
    let has_ext = ((hdr >> 2) & 1) != 0;
    let has_size = ((hdr >> 1) & 1) != 0;
    let mut pos = 1usize;
    if has_ext {
        pos += 1;
    }
    if has_size {
        let (_, consumed) = read_leb128(obu.get(pos..)?)?;
        pos += consumed;
    }
    obu.get(pos..)
}

fn skip_uvlc(br: &mut BitReader<'_>) -> Option<()> {
    let mut leading_zeros = 0usize;
    while !br.read_bit()? {
        leading_zeros += 1;
        if leading_zeros >= 32 {
            return Some(());
        }
    }
    if leading_zeros > 0 {
        let _ = br.read_bits(leading_zeros);
    }
    Some(())
}

fn build_ftyp_box(codec: VideoCodec) -> Vec<u8> {
    let mut body = Vec::with_capacity(24);
    body.extend_from_slice(b"isom");
    body.extend_from_slice(&0x0000_0200u32.to_be_bytes());
    body.extend_from_slice(b"isom");
    body.extend_from_slice(b"iso2");
    body.extend_from_slice(b"mp41");
    match codec {
        VideoCodec::H264 => body.extend_from_slice(b"avc1"),
        VideoCodec::Hevc => body.extend_from_slice(b"hvc1"),
        VideoCodec::Av1 => body.extend_from_slice(b"av01"),
    }
    wrap_box(b"ftyp", &body)
}

#[allow(clippy::too_many_arguments)]
fn build_moov_box(
    video_cfg: &VideoCodecConfig,
    sample_entry_box: &[u8],
    video_samples: &[PreparedSample],
    video_duration_90k: u64,
    video_duration_ms: u64,
    movie_duration_ms: u64,
    video_chunk_offset: u64,
    audio_tracks: &[PreparedAudioTrack],
    audio_offsets: &[u64],
) -> Vec<u8> {
    let next_track_id = 2 + audio_tracks.len() as u32;
    let mvhd = build_mvhd_box(movie_duration_ms, next_track_id);
    let video_trak = build_video_trak_box(
        video_cfg,
        sample_entry_box,
        video_samples,
        video_duration_90k,
        video_duration_ms,
        video_chunk_offset,
    );

    let mut body = Vec::with_capacity(mvhd.len() + video_trak.len() + audio_tracks.len() * 1024);
    body.extend_from_slice(&mvhd);
    body.extend_from_slice(&video_trak);

    for (track, &offset) in audio_tracks.iter().zip(audio_offsets.iter()) {
        let atrak = build_audio_trak_box(track, offset);
        body.extend_from_slice(&atrak);
    }

    wrap_box(b"moov", &body)
}

fn build_mvhd_box(duration_ms: u64, next_track_id: u32) -> Vec<u8> {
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

fn build_video_trak_box(
    video_cfg: &VideoCodecConfig,
    sample_entry_box: &[u8],
    samples: &[PreparedSample],
    total_duration_90k: u64,
    duration_ms: u64,
    first_sample_offset: u64,
) -> Vec<u8> {
    let tkhd = build_tkhd_box(1, duration_ms, video_cfg.width, video_cfg.height, false);
    let mdia = build_video_mdia_box(
        sample_entry_box,
        samples,
        total_duration_90k,
        first_sample_offset,
    );
    let mut body = Vec::with_capacity(tkhd.len() + mdia.len());
    body.extend_from_slice(&tkhd);
    body.extend_from_slice(&mdia);
    wrap_box(b"trak", &body)
}

fn build_audio_trak_box(track: &PreparedAudioTrack, chunk_offset: u64) -> Vec<u8> {
    let total_track_ms = track.start_delay_ms.saturating_add(track.duration_ms);
    let tkhd = build_tkhd_box(track.track_id, total_track_ms, 0, 0, true);
    let edts = build_audio_edts_box(track.start_delay_ms, track.duration_ms);
    let mdia = build_audio_mdia_box(track, chunk_offset);

    let mut body = Vec::with_capacity(tkhd.len() + edts.len() + mdia.len());
    body.extend_from_slice(&tkhd);
    body.extend_from_slice(&edts);
    body.extend_from_slice(&mdia);
    wrap_box(b"trak", &body)
}

/// Builds an `edts` -> `elst` (version 1) box aligning an audio track cleanly to the exact
/// timestamp of the first video IDR frame.
fn build_audio_edts_box(start_delay_ms: u64, media_duration_ms: u64) -> Vec<u8> {
    let mut elst_body = Vec::with_capacity(48);
    elst_body.extend_from_slice(&[1, 0, 0, 0]); // version 1 (64-bit durations & media_time)
    if start_delay_ms > 0 {
        elst_body.extend_from_slice(&2u32.to_be_bytes());
        // Entry 1: empty edit padding initial gap before first audio frame.
        elst_body.extend_from_slice(&start_delay_ms.to_be_bytes());
        elst_body.extend_from_slice(&(-1i64).to_be_bytes());
        elst_body.extend_from_slice(&1i16.to_be_bytes()); // media_rate_integer
        elst_body.extend_from_slice(&0i16.to_be_bytes()); // media_rate_fraction
        // Entry 2: active audio media starting at media_time = 0.
        elst_body.extend_from_slice(&media_duration_ms.to_be_bytes());
        elst_body.extend_from_slice(&0i64.to_be_bytes());
        elst_body.extend_from_slice(&1i16.to_be_bytes());
        elst_body.extend_from_slice(&0i16.to_be_bytes());
    } else {
        elst_body.extend_from_slice(&1u32.to_be_bytes());
        elst_body.extend_from_slice(&media_duration_ms.to_be_bytes());
        elst_body.extend_from_slice(&0i64.to_be_bytes());
        elst_body.extend_from_slice(&1i16.to_be_bytes());
        elst_body.extend_from_slice(&0i16.to_be_bytes());
    }
    wrap_box(b"edts", &wrap_box(b"elst", &elst_body))
}

fn build_tkhd_box(
    track_id: u32,
    duration_ms: u64,
    width: u32,
    height: u32,
    is_audio: bool,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(100);
    body.push(1);
    body.extend_from_slice(&[0, 0, 0x03]); // track_enabled | track_in_movie
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&track_id.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&duration_ms.to_be_bytes());
    body.extend_from_slice(&[0u8; 8]);
    body.extend_from_slice(&0u16.to_be_bytes()); // layer
    body.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    let volume: u16 = if is_audio { 0x0100 } else { 0 };
    body.extend_from_slice(&volume.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes());
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        body.extend_from_slice(&v.to_be_bytes());
    }
    body.extend_from_slice(&(width << 16).to_be_bytes());
    body.extend_from_slice(&(height << 16).to_be_bytes());
    wrap_box(b"tkhd", &body)
}

fn build_video_mdia_box(
    sample_entry_box: &[u8],
    samples: &[PreparedSample],
    total_duration_90k: u64,
    first_sample_offset: u64,
) -> Vec<u8> {
    let mdhd = build_mdhd_box(VIDEO_TIMESCALE, total_duration_90k);
    let hdlr = build_hdlr_box(b"vide", "ShadowRS Video");
    let minf = build_video_minf_box(sample_entry_box, samples, first_sample_offset);
    let mut body = Vec::with_capacity(mdhd.len() + hdlr.len() + minf.len());
    body.extend_from_slice(&mdhd);
    body.extend_from_slice(&hdlr);
    body.extend_from_slice(&minf);
    wrap_box(b"mdia", &body)
}

fn build_audio_mdia_box(track: &PreparedAudioTrack, chunk_offset: u64) -> Vec<u8> {
    let mdhd = build_mdhd_box(track.sample_rate, track.total_duration_samples);
    let hdlr = build_hdlr_box(b"soun", &track.name);
    let minf = build_audio_minf_box(track, chunk_offset);
    let mut body = Vec::with_capacity(mdhd.len() + hdlr.len() + minf.len());
    body.extend_from_slice(&mdhd);
    body.extend_from_slice(&hdlr);
    body.extend_from_slice(&minf);
    wrap_box(b"mdia", &body)
}

fn build_mdhd_box(timescale: u32, duration: u64) -> Vec<u8> {
    let mut body = Vec::with_capacity(36);
    body.push(1);
    body.extend_from_slice(&[0, 0, 0]);
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&timescale.to_be_bytes());
    body.extend_from_slice(&duration.to_be_bytes());
    body.extend_from_slice(&0x55C4u16.to_be_bytes()); // "und"
    body.extend_from_slice(&0u16.to_be_bytes());
    wrap_box(b"mdhd", &body)
}

fn build_hdlr_box(handler_type: &[u8; 4], name: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(25 + name.len());
    body.extend_from_slice(&[0, 0, 0, 0]);
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(handler_type);
    body.extend_from_slice(&[0u8; 12]);
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    wrap_box(b"hdlr", &body)
}

fn build_dinf_box() -> Vec<u8> {
    let url = wrap_box(b"url ", &[0, 0, 0, 1]);
    let mut dref_body = Vec::with_capacity(8 + url.len());
    dref_body.extend_from_slice(&[0, 0, 0, 0]);
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url);
    wrap_box(b"dinf", &wrap_box(b"dref", &dref_body))
}

fn build_video_minf_box(
    sample_entry_box: &[u8],
    samples: &[PreparedSample],
    first_sample_offset: u64,
) -> Vec<u8> {
    let vmhd = wrap_box(b"vmhd", &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    let dinf = build_dinf_box();
    let stbl = build_video_stbl_box(sample_entry_box, samples, first_sample_offset);
    let mut body = Vec::with_capacity(vmhd.len() + dinf.len() + stbl.len());
    body.extend_from_slice(&vmhd);
    body.extend_from_slice(&dinf);
    body.extend_from_slice(&stbl);
    wrap_box(b"minf", &body)
}

fn build_audio_minf_box(track: &PreparedAudioTrack, chunk_offset: u64) -> Vec<u8> {
    let smhd = wrap_box(b"smhd", &[0, 0, 0, 0, 0, 0, 0, 0]);
    let dinf = build_dinf_box();
    let stbl = build_audio_stbl_box(track, chunk_offset);
    let mut body = Vec::with_capacity(smhd.len() + dinf.len() + stbl.len());
    body.extend_from_slice(&smhd);
    body.extend_from_slice(&dinf);
    body.extend_from_slice(&stbl);
    wrap_box(b"minf", &body)
}

fn build_mp4a_sample_entry(track: &PreparedAudioTrack) -> Vec<u8> {
    let esds = build_esds_box(track.track_id as u16, track.bitrate_bps, &track.audio_specific_config);
    let mut body = Vec::with_capacity(28 + esds.len());
    body.extend_from_slice(&[0u8; 6]); // reserved
    body.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    body.extend_from_slice(&[0u8; 8]); // reserved
    body.extend_from_slice(&track.channels.to_be_bytes()); // channelcount
    body.extend_from_slice(&16u16.to_be_bytes()); // samplesize
    body.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    body.extend_from_slice(&0u16.to_be_bytes()); // reserved
    body.extend_from_slice(&(track.sample_rate << 16).to_be_bytes()); // 16.16 fixed point rate
    body.extend_from_slice(&esds);
    wrap_box(b"mp4a", &body)
}

/// Builds an ISO/IEC 14496-14 `esds` box wrapping an AAC-LC `AudioSpecificConfig`.
fn build_esds_box(es_id: u16, bitrate_bps: u32, asc: &[u8]) -> Vec<u8> {
    // DecoderSpecificInfo (tag 0x05)
    let dsi_len = asc.len() as u8;
    let mut dec_cfg = Vec::with_capacity(15 + asc.len());
    dec_cfg.push(0x40); // objectTypeIndication = MPEG-4 Audio
    dec_cfg.push(0x15); // streamType = 5 (AudioStream), upStream = 0, reserved = 1
    dec_cfg.extend_from_slice(&[0x00, 0x18, 0x00]); // bufferSizeDB = 6144
    dec_cfg.extend_from_slice(&bitrate_bps.to_be_bytes()); // maxBitrate
    dec_cfg.extend_from_slice(&bitrate_bps.to_be_bytes()); // avgBitrate
    dec_cfg.push(0x05); // DecoderSpecificInfoTag
    dec_cfg.push(dsi_len);
    dec_cfg.extend_from_slice(asc);

    // ES_Descriptor (tag 0x03)
    let mut es_desc = Vec::with_capacity(8 + dec_cfg.len());
    es_desc.extend_from_slice(&es_id.to_be_bytes());
    es_desc.push(0x00); // flags
    es_desc.push(0x04); // DecoderConfigDescrTag
    es_desc.push(dec_cfg.len() as u8);
    es_desc.extend_from_slice(&dec_cfg);
    // SLConfigDescriptor (tag 0x06, len 1, predefined = 2)
    es_desc.extend_from_slice(&[0x06, 0x01, 0x02]);

    let mut body = Vec::with_capacity(6 + es_desc.len());
    body.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    body.push(0x03); // ES_DescrTag
    body.push(es_desc.len() as u8);
    body.extend_from_slice(&es_desc);
    wrap_box(b"esds", &body)
}

fn build_audio_stbl_box(track: &PreparedAudioTrack, chunk_offset: u64) -> Vec<u8> {
    let mp4a = build_mp4a_sample_entry(track);
    let mut stsd_body = Vec::with_capacity(8 + mp4a.len());
    stsd_body.extend_from_slice(&[0, 0, 0, 0]);
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&mp4a);
    let stsd = wrap_box(b"stsd", &stsd_body);

    // stts (all AAC-LC frames are 1024 samples)
    let mut stts_runs: Vec<(u32, u32)> = Vec::new();
    for &(_, dur) in &track.samples {
        if let Some(last) = stts_runs.last_mut() {
            if last.1 == dur {
                last.0 += 1;
                continue;
            }
        }
        stts_runs.push((1, dur));
    }
    let mut stts_body = Vec::with_capacity(8 + stts_runs.len() * 8);
    stts_body.extend_from_slice(&[0, 0, 0, 0]);
    stts_body.extend_from_slice(&(stts_runs.len() as u32).to_be_bytes());
    for (cnt, delta) in stts_runs {
        stts_body.extend_from_slice(&cnt.to_be_bytes());
        stts_body.extend_from_slice(&delta.to_be_bytes());
    }
    let stts = wrap_box(b"stts", &stts_body);

    let mut stsc_body = Vec::with_capacity(20);
    stsc_body.extend_from_slice(&[0, 0, 0, 0]);
    stsc_body.extend_from_slice(&1u32.to_be_bytes());
    stsc_body.extend_from_slice(&1u32.to_be_bytes());
    stsc_body.extend_from_slice(&(track.samples.len() as u32).to_be_bytes());
    stsc_body.extend_from_slice(&1u32.to_be_bytes());
    let stsc = wrap_box(b"stsc", &stsc_body);

    let mut stsz_body = Vec::with_capacity(12 + track.samples.len() * 4);
    stsz_body.extend_from_slice(&[0, 0, 0, 0]);
    stsz_body.extend_from_slice(&0u32.to_be_bytes());
    stsz_body.extend_from_slice(&(track.samples.len() as u32).to_be_bytes());
    for (data, _) in &track.samples {
        stsz_body.extend_from_slice(&(data.len() as u32).to_be_bytes());
    }
    let stsz = wrap_box(b"stsz", &stsz_body);

    let mut co64_body = Vec::with_capacity(16);
    co64_body.extend_from_slice(&[0, 0, 0, 0]);
    co64_body.extend_from_slice(&1u32.to_be_bytes());
    co64_body.extend_from_slice(&chunk_offset.to_be_bytes());
    let co64 = wrap_box(b"co64", &co64_body);

    let mut body = Vec::with_capacity(stsd.len() + stts.len() + stsc.len() + stsz.len() + co64.len());
    body.extend_from_slice(&stsd);
    body.extend_from_slice(&stts);
    body.extend_from_slice(&stsc);
    body.extend_from_slice(&stsz);
    body.extend_from_slice(&co64);
    wrap_box(b"stbl", &body)
}

fn build_video_stbl_box(
    sample_entry_box: &[u8],
    samples: &[PreparedSample],
    first_sample_offset: u64,
) -> Vec<u8> {
    let mut stsd_body = Vec::with_capacity(8 + sample_entry_box.len());
    stsd_body.extend_from_slice(&[0, 0, 0, 0]);
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(sample_entry_box);
    let stsd = wrap_box(b"stsd", &stsd_body);

    let mut stts_runs: Vec<(u32, u32)> = Vec::new();
    for s in samples {
        if let Some(last) = stts_runs.last_mut() {
            if last.1 == s.duration_90k {
                last.0 += 1;
                continue;
            }
        }
        stts_runs.push((1, s.duration_90k));
    }
    let mut stts_body = Vec::with_capacity(8 + stts_runs.len() * 8);
    stts_body.extend_from_slice(&[0, 0, 0, 0]);
    stts_body.extend_from_slice(&(stts_runs.len() as u32).to_be_bytes());
    for (cnt, delta) in stts_runs {
        stts_body.extend_from_slice(&cnt.to_be_bytes());
        stts_body.extend_from_slice(&delta.to_be_bytes());
    }
    let stts = wrap_box(b"stts", &stts_body);

    let has_ctts = samples.iter().any(|s| s.pts_90k != s.dts_90k);
    let ctts = if has_ctts {
        let mut runs: Vec<(u32, i32)> = Vec::new();
        for s in samples {
            let offset = (s.pts_90k - s.dts_90k).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            if let Some(last) = runs.last_mut() {
                if last.1 == offset {
                    last.0 += 1;
                    continue;
                }
            }
            runs.push((1, offset));
        }
        let mut ctts_body = Vec::with_capacity(8 + runs.len() * 8);
        ctts_body.extend_from_slice(&[1, 0, 0, 0]);
        ctts_body.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for (cnt, off) in runs {
            ctts_body.extend_from_slice(&cnt.to_be_bytes());
            ctts_body.extend_from_slice(&off.to_be_bytes());
        }
        Some(wrap_box(b"ctts", &ctts_body))
    } else {
        None
    };

    let keyframes: Vec<u32> = samples
        .iter()
        .enumerate()
        .filter(|(_, s)| s.is_keyframe)
        .map(|(i, _)| (i + 1) as u32)
        .collect();
    let mut stss_body = Vec::with_capacity(8 + keyframes.len() * 4);
    stss_body.extend_from_slice(&[0, 0, 0, 0]);
    stss_body.extend_from_slice(&(keyframes.len() as u32).to_be_bytes());
    for kf in keyframes {
        stss_body.extend_from_slice(&kf.to_be_bytes());
    }
    let stss = wrap_box(b"stss", &stss_body);

    let mut stsc_body = Vec::with_capacity(20);
    stsc_body.extend_from_slice(&[0, 0, 0, 0]);
    stsc_body.extend_from_slice(&1u32.to_be_bytes());
    stsc_body.extend_from_slice(&1u32.to_be_bytes());
    stsc_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    stsc_body.extend_from_slice(&1u32.to_be_bytes());
    let stsc = wrap_box(b"stsc", &stsc_body);

    let mut stsz_body = Vec::with_capacity(12 + samples.len() * 4);
    stsz_body.extend_from_slice(&[0, 0, 0, 0]);
    stsz_body.extend_from_slice(&0u32.to_be_bytes());
    stsz_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        stsz_body.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
    }
    let stsz = wrap_box(b"stsz", &stsz_body);

    let mut co64_body = Vec::with_capacity(16);
    co64_body.extend_from_slice(&[0, 0, 0, 0]);
    co64_body.extend_from_slice(&1u32.to_be_bytes());
    co64_body.extend_from_slice(&first_sample_offset.to_be_bytes());
    let co64 = wrap_box(b"co64", &co64_body);

    let mut body = Vec::with_capacity(
        stsd.len() + stts.len() + stss.len() + stsc.len() + stsz.len() + co64.len() + 64,
    );
    body.extend_from_slice(&stsd);
    body.extend_from_slice(&stts);
    if let Some(ref c) = ctts {
        body.extend_from_slice(c);
    }
    body.extend_from_slice(&stss);
    body.extend_from_slice(&stsc);
    body.extend_from_slice(&stsz);
    body.extend_from_slice(&co64);
    wrap_box(b"stbl", &body)
}

fn build_visual_sample_entry(
    fourcc: &[u8; 4],
    width: u32,
    height: u32,
    codec_config_box: &[u8],
    is_hdr10: bool,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(78 + codec_config_box.len() + if is_hdr10 { 80 } else { 0 });
    body.extend_from_slice(&[0u8; 6]);
    body.extend_from_slice(&1u16.to_be_bytes());
    body.extend_from_slice(&[0u8; 16]);
    body.extend_from_slice(&(width as u16).to_be_bytes());
    body.extend_from_slice(&(height as u16).to_be_bytes());
    body.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    body.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&1u16.to_be_bytes());
    body.extend_from_slice(&[0u8; 32]);
    body.extend_from_slice(&0x0018u16.to_be_bytes());
    body.extend_from_slice(&(-1i16).to_be_bytes());
    body.extend_from_slice(codec_config_box);
    if is_hdr10 {
        body.extend_from_slice(&build_hdr10_colr_box());
        body.extend_from_slice(&build_hdr10_mdcv_box());
        body.extend_from_slice(&build_hdr10_clli_box());
    }
    wrap_box(fourcc, &body)
}

/// ISO/IEC 14496-12 `colr` box (`nclx`) signaling HDR10: BT.2020 primaries (9),
/// SMPTE ST.2084 PQ transfer (16), BT.2020 NCL matrix (9), limited range (0).
fn build_hdr10_colr_box() -> Vec<u8> {
    let mut body = Vec::with_capacity(11);
    body.extend_from_slice(b"nclx");
    body.extend_from_slice(&9u16.to_be_bytes()); // colour_primaries: BT.2020
    body.extend_from_slice(&16u16.to_be_bytes()); // transfer_characteristics: PQ ST.2084
    body.extend_from_slice(&9u16.to_be_bytes()); // matrix_coefficients: BT.2020 NCL
    body.push(0x00); // full_range_flag = 0 (limited range 64..940)
    wrap_box(b"colr", &body)
}

/// SMPTE ST.2086 `mdcv` (Mastering Display Colour Volume) box for BT.2020 D65 1000-nit mastering display.
fn build_hdr10_mdcv_box() -> Vec<u8> {
    let mut body = Vec::with_capacity(24);
    // Display primaries in 0.00002 units: G, B, R (BT.2020 standard coordinates).
    for v in [
        8_500u16, 39_850, // Green (0.170, 0.797)
        6_550, 2_300, // Blue  (0.131, 0.046)
        35_400, 14_600, // Red   (0.708, 0.292)
        15_635, 16_450, // White point D65 (0.3127, 0.3290)
    ] {
        body.extend_from_slice(&v.to_be_bytes());
    }
    // Max luminance 1000 cd/m^2 (in 0.0001 cd/m^2 units = 10_000_000), min 0.005 cd/m^2 (= 50).
    body.extend_from_slice(&10_000_000u32.to_be_bytes());
    body.extend_from_slice(&50u32.to_be_bytes());
    wrap_box(b"mdcv", &body)
}

/// Content Light Level Information (`clli`) box: MaxCLL = 1000 nits, MaxFALL = 400 nits.
fn build_hdr10_clli_box() -> Vec<u8> {
    let mut body = Vec::with_capacity(4);
    body.extend_from_slice(&1000u16.to_be_bytes());
    body.extend_from_slice(&400u16.to_be_bytes());
    wrap_box(b"clli", &body)
}

#[derive(Debug, Clone, Copy)]
struct StreamSampleMeta {
    file_offset: u64,
    size: u32,
    pts_100ns: i64,
    dts_100ns: i64,
    duration_100ns: i64,
    is_keyframe: bool,
}

/// Zero-RAM-payload streaming MP4 writer for manual `Alt+F9` recordings sharing the live
/// NVENC + dual AAC packet stream with `ReplayRingBuffer`.
///
/// Writes `ftyp` + 64-bit `mdat` incrementally to `<output>.mp4.part` and appends `moov`
/// (with 64-bit `co64` offsets, `elst` audio sync, and HDR10 `colr`/`mdcv`/`clli`) on `finish()`,
/// followed by `sync_all()` + atomic rename.
pub struct StreamingMp4Writer {
    output_path: PathBuf,
    part_path: PathBuf,
    writer: Option<BufWriter<File>>,
    mdat_header_offset: u64,
    bytes_written: u64,
    video_cfg: VideoCodecConfig,
    sys_audio_cfg: Option<AudioCodecConfig>,
    mic_audio_cfg: Option<AudioCodecConfig>,
    app_audio_cfgs: BTreeMap<u16, (String, AudioCodecConfig)>,
    collected_vps: Vec<Vec<u8>>,
    collected_sps: Vec<Vec<u8>>,
    collected_pps: Vec<Vec<u8>>,
    av1_seq_hdr_obu: Option<Vec<u8>>,
    video_samples: Vec<StreamSampleMeta>,
    sys_audio_samples: Vec<StreamSampleMeta>,
    mic_audio_samples: Vec<StreamSampleMeta>,
    app_audio_samples: BTreeMap<u16, Vec<StreamSampleMeta>>,
    first_video_pts_100ns: Option<i64>,
    finalized: bool,
}

impl StreamingMp4Writer {
    pub fn create(
        output_path: PathBuf,
        video_cfg: VideoCodecConfig,
        sys_audio_cfg: Option<AudioCodecConfig>,
        mic_audio_cfg: Option<AudioCodecConfig>,
    ) -> Result<Self, MuxError> {
        let io_err = |action: &'static str, path: &Path, source: std::io::Error| MuxError::Io {
            action,
            path: path.to_path_buf(),
            source,
        };
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err("create_dir_all", parent, e))?;
        }
        let part_path = part_path_for(&output_path);
        let file = File::create(&part_path).map_err(|e| io_err("create", &part_path, e))?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);

        let ftyp = build_ftyp_box(video_cfg.codec);
        writer
            .write_all(&ftyp)
            .map_err(|e| io_err("write(ftyp)", &part_path, e))?;
        let mdat_header_offset = ftyp.len() as u64;

        // 64-bit extended-size mdat header (`size32 = 1`, `mdat`, `size64 = placeholder 16`).
        writer
            .write_all(&1u32.to_be_bytes())
            .and_then(|_| writer.write_all(b"mdat"))
            .and_then(|_| writer.write_all(&16u64.to_be_bytes()))
            .map_err(|e| io_err("write(mdat header)", &part_path, e))?;
        let bytes_written = mdat_header_offset + 16;

        let mut collected_vps = Vec::new();
        let mut collected_sps = Vec::new();
        let mut collected_pps = Vec::new();
        let mut av1_seq_hdr_obu = None;

        match video_cfg.codec {
            VideoCodec::H264 => {
                for nal in split_annex_b_nals(&video_cfg.extra_data) {
                    match nal.first().map(|b| b & 0x1F) {
                        Some(7) => push_unique_vec(&mut collected_sps, nal),
                        Some(8) => push_unique_vec(&mut collected_pps, nal),
                        _ => {}
                    }
                }
            }
            VideoCodec::Hevc => {
                for nal in split_annex_b_nals(&video_cfg.extra_data) {
                    match nal.first().map(|b| (b >> 1) & 0x3F) {
                        Some(32) => push_unique_vec(&mut collected_vps, nal),
                        Some(33) => push_unique_vec(&mut collected_sps, nal),
                        Some(34) => push_unique_vec(&mut collected_pps, nal),
                        _ => {}
                    }
                }
            }
            VideoCodec::Av1 => {
                av1_seq_hdr_obu = find_av1_sequence_header_obu(&video_cfg.extra_data);
            }
        }

        Ok(Self {
            output_path,
            part_path,
            writer: Some(writer),
            mdat_header_offset,
            bytes_written,
            video_cfg,
            sys_audio_cfg,
            mic_audio_cfg,
            app_audio_cfgs: BTreeMap::new(),
            collected_vps,
            collected_sps,
            collected_pps,
            av1_seq_hdr_obu,
            video_samples: Vec::with_capacity(1024),
            sys_audio_samples: Vec::with_capacity(1024),
            mic_audio_samples: Vec::with_capacity(1024),
            app_audio_samples: BTreeMap::new(),
            first_video_pts_100ns: None,
            finalized: false,
        })
    }

    pub fn update_audio_config(&mut self, track: TrackKind, cfg: AudioCodecConfig) {
        match track {
            TrackKind::SystemAudio => self.sys_audio_cfg = Some(cfg),
            TrackKind::MicAudio => self.mic_audio_cfg = Some(cfg),
            TrackKind::Video | TrackKind::AppAudio(_) => {}
        }
    }

    pub fn update_app_audio_config(&mut self, slot: u16, name: String, cfg: AudioCodecConfig) {
        self.app_audio_cfgs.insert(slot, (name, cfg));
    }

    pub fn elapsed_secs(&self) -> f32 {
        let Some(first) = self.first_video_pts_100ns else {
            return 0.0;
        };
        let Some(last) = self.video_samples.last() else {
            return 0.0;
        };
        let dur_100ns = last
            .pts_100ns
            .saturating_sub(first)
            .saturating_add(last.duration_100ns)
            .max(0);
        (dur_100ns as f32) / (TICKS_PER_SECOND as f32)
    }

    pub fn push_packet(&mut self, pkt: &MediaPacket) -> Result<(), MuxError> {
        let Some(ref mut writer) = self.writer else {
            return Ok(());
        };
        match pkt.track {
            TrackKind::Video => {
                // Wait for the first IDR keyframe so manual recordings always start cleanly.
                if self.first_video_pts_100ns.is_none() {
                    if !pkt.is_keyframe {
                        return Ok(());
                    }
                    self.first_video_pts_100ns = Some(pkt.pts_100ns);
                }

                let sample_bytes = match self.video_cfg.codec {
                    VideoCodec::H264 => {
                        let mut out = Vec::with_capacity(pkt.payload.len() + 16);
                        for nal in split_annex_b_nals(&pkt.payload) {
                            match nal.first().map(|b| b & 0x1F) {
                                Some(7) => push_unique_vec(&mut self.collected_sps, nal),
                                Some(8) => push_unique_vec(&mut self.collected_pps, nal),
                                _ => {
                                    out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                                    out.extend_from_slice(nal);
                                }
                            }
                        }
                        out
                    }
                    VideoCodec::Hevc => {
                        let mut out = Vec::with_capacity(pkt.payload.len() + 16);
                        for nal in split_annex_b_nals(&pkt.payload) {
                            match nal.first().map(|b| (b >> 1) & 0x3F) {
                                Some(32) => push_unique_vec(&mut self.collected_vps, nal),
                                Some(33) => push_unique_vec(&mut self.collected_sps, nal),
                                Some(34) => push_unique_vec(&mut self.collected_pps, nal),
                                _ => {
                                    out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                                    out.extend_from_slice(nal);
                                }
                            }
                        }
                        out
                    }
                    VideoCodec::Av1 => {
                        if self.av1_seq_hdr_obu.is_none() {
                            self.av1_seq_hdr_obu = find_av1_sequence_header_obu(&pkt.payload);
                        }
                        strip_av1_temporal_delimiters(&pkt.payload)
                    }
                };

                if sample_bytes.is_empty() {
                    return Ok(());
                }

                let file_offset = self.bytes_written;
                writer.write_all(&sample_bytes).map_err(|e| MuxError::Io {
                    action: "write(video sample)",
                    path: self.part_path.clone(),
                    source: e,
                })?;
                self.bytes_written += sample_bytes.len() as u64;

                self.video_samples.push(StreamSampleMeta {
                    file_offset,
                    size: sample_bytes.len() as u32,
                    pts_100ns: pkt.pts_100ns,
                    dts_100ns: pkt.dts_100ns,
                    duration_100ns: pkt.duration_100ns,
                    is_keyframe: pkt.is_keyframe,
                });
                Ok(())
            }
            TrackKind::SystemAudio | TrackKind::MicAudio | TrackKind::AppAudio(_) => {
                // Only record audio once the initial video IDR has anchored the timeline.
                let Some(first_v) = self.first_video_pts_100ns else {
                    return Ok(());
                };
                if pkt.pts_100ns < first_v || pkt.payload.is_empty() {
                    return Ok(());
                }

                let file_offset = self.bytes_written;
                writer.write_all(&pkt.payload).map_err(|e| MuxError::Io {
                    action: "write(audio sample)",
                    path: self.part_path.clone(),
                    source: e,
                })?;
                self.bytes_written += pkt.payload.len() as u64;

                let meta = StreamSampleMeta {
                    file_offset,
                    size: pkt.payload.len() as u32,
                    pts_100ns: pkt.pts_100ns,
                    dts_100ns: pkt.pts_100ns,
                    duration_100ns: pkt.duration_100ns,
                    is_keyframe: true,
                };
                match pkt.track {
                    TrackKind::SystemAudio => self.sys_audio_samples.push(meta),
                    TrackKind::MicAudio => self.mic_audio_samples.push(meta),
                    TrackKind::AppAudio(slot) => {
                        self.app_audio_samples.entry(slot).or_default().push(meta);
                    }
                    TrackKind::Video => {}
                }
                Ok(())
            }
        }
    }

    /// Finalizes `mdat` size, appends `moov` with `co64` tables, syncs to disk, and atomically
    /// renames `.mp4.part` -> `.mp4`.
    pub fn finish(mut self) -> Result<MuxResult, MuxError> {
        let Some(mut writer) = self.writer.take() else {
            return Err(MuxError::NoVideoSamples);
        };
        if self.video_samples.is_empty() {
            self.finalized = true;
            drop(writer);
            let _ = fs::remove_file(&self.part_path);
            return Err(MuxError::NoVideoSamples);
        }

        let sample_entry_box = match self.video_cfg.codec {
            VideoCodec::H264 => {
                if self.collected_sps.is_empty() || self.collected_pps.is_empty() {
                    return Err(MuxError::MissingCodecConfig("H.264 SPS/PPS for streaming avcC"));
                }
                let avcc = build_avcc_box(&self.collected_sps, &self.collected_pps);
                build_visual_sample_entry(
                    b"avc1",
                    self.video_cfg.width,
                    self.video_cfg.height,
                    &avcc,
                    self.video_cfg.is_hdr10,
                )
            }
            VideoCodec::Hevc => {
                if self.collected_sps.is_empty() || self.collected_pps.is_empty() {
                    return Err(MuxError::MissingCodecConfig("HEVC VPS/SPS/PPS for streaming hvcC"));
                }
                let hvcc = build_hvcc_box(
                    &self.collected_vps,
                    &self.collected_sps,
                    &self.collected_pps,
                    self.video_cfg.is_hdr10,
                );
                build_visual_sample_entry(
                    b"hvc1",
                    self.video_cfg.width,
                    self.video_cfg.height,
                    &hvcc,
                    self.video_cfg.is_hdr10,
                )
            }
            VideoCodec::Av1 => {
                let seq_obu = self
                    .av1_seq_hdr_obu
                    .as_ref()
                    .ok_or(MuxError::MissingCodecConfig("AV1 Sequence Header for streaming av1C"))?;
                let av1c = build_av1c_box(seq_obu, self.video_cfg.is_hdr10);
                build_visual_sample_entry(
                    b"av01",
                    self.video_cfg.width,
                    self.video_cfg.height,
                    &av1c,
                    self.video_cfg.is_hdr10,
                )
            }
        };

        let mdat_total_size = self.bytes_written - self.mdat_header_offset;
        writer.flush().map_err(|e| MuxError::Io {
            action: "flush(mdat)",
            path: self.part_path.clone(),
            source: e,
        })?;
        let mut file = writer.into_inner().map_err(|e| MuxError::Io {
            action: "into_inner(mdat)",
            path: self.part_path.clone(),
            source: e.into_error(),
        })?;
        file.seek(SeekFrom::Start(self.mdat_header_offset + 8))
            .and_then(|_| file.write_all(&mdat_total_size.to_be_bytes()))
            .and_then(|_| file.seek(SeekFrom::End(0)))
            .map_err(|e| MuxError::Io {
                action: "patch(mdat size)",
                path: self.part_path.clone(),
                source: e,
            })?;

        let first_v_pts = self.first_video_pts_100ns.unwrap_or(0);
        let default_v_dur_90k =
            (VIDEO_TIMESCALE as u64 * self.video_cfg.fps_den.max(1) as u64
                / self.video_cfg.fps_num.max(1) as u64)
                .max(1) as u32;

        // Compute normalized video sample timing.
        let mut v_durs_90k = Vec::with_capacity(self.video_samples.len());
        let mut v_ctts_90k = Vec::with_capacity(self.video_samples.len());
        let mut total_v_dur_90k = 0u64;
        let mut keyframe_count = 0u32;
        let mut has_nonzero_ctts = false;

        for idx in 0..self.video_samples.len() {
            let s = self.video_samples[idx];
            if s.is_keyframe {
                keyframe_count += 1;
            }
            let dts_90k = ticks_100ns_to_90k(s.dts_100ns.saturating_sub(first_v_pts)).max(0);
            let pts_90k = ticks_100ns_to_90k(s.pts_100ns.saturating_sub(first_v_pts)).max(0);
            let ctts = (pts_90k - dts_90k).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            if ctts != 0 {
                has_nonzero_ctts = true;
            }
            v_ctts_90k.push(ctts);

            let dur_90k = if idx + 1 < self.video_samples.len() {
                let next_dts = ticks_100ns_to_90k(
                    self.video_samples[idx + 1]
                        .dts_100ns
                        .saturating_sub(first_v_pts),
                );
                let delta = next_dts - dts_90k;
                if delta > 0 && delta < (VIDEO_TIMESCALE as i64) * 5 {
                    delta as u32
                } else {
                    default_v_dur_90k
                }
            } else {
                let explicit = ticks_100ns_to_90k(s.duration_100ns);
                if explicit > 0 {
                    explicit as u32
                } else {
                    default_v_dur_90k
                }
            };
            v_durs_90k.push(dur_90k.max(1));
            total_v_dur_90k += dur_90k.max(1) as u64;
        }

        let video_duration_ms = (total_v_dur_90k * MOVIE_TIMESCALE as u64) / VIDEO_TIMESCALE as u64;

        let video_trak = build_streaming_video_trak(
            &self.video_cfg,
            &sample_entry_box,
            &self.video_samples,
            &v_durs_90k,
            if has_nonzero_ctts { Some(&v_ctts_90k) } else { None },
            total_v_dur_90k,
            video_duration_ms,
        );

        let mut audio_traks = Vec::new();
        let mut movie_duration_ms = video_duration_ms;
        let mut next_track_id = 2u32;

        if let Some(ref cfg) = self.sys_audio_cfg {
            if !self.sys_audio_samples.is_empty() {
                let delay_ms = (self.sys_audio_samples[0]
                    .pts_100ns
                    .saturating_sub(first_v_pts)
                    .max(0) as u64)
                    / 10_000;
                let total_media_ticks =
                    (self.sys_audio_samples.len() as u64) * (AAC_FRAME_SAMPLES as u64);
                let dur_ms = (total_media_ticks * MOVIE_TIMESCALE as u64)
                    / cfg.sample_rate.max(1) as u64;
                movie_duration_ms = movie_duration_ms.max(delay_ms + dur_ms);
                audio_traks.push(build_streaming_audio_trak(
                    next_track_id,
                    "Основной звук",
                    cfg,
                    &self.sys_audio_samples,
                    delay_ms,
                    total_media_ticks,
                    dur_ms,
                ));
                next_track_id += 1;
            }
        }

        for (slot, samples) in &self.app_audio_samples {
            if samples.is_empty() {
                continue;
            }
            if let Some((label, cfg)) = self.app_audio_cfgs.get(slot) {
                let delay_ms = (samples[0]
                    .pts_100ns
                    .saturating_sub(first_v_pts)
                    .max(0) as u64)
                    / 10_000;
                let total_media_ticks = (samples.len() as u64) * (AAC_FRAME_SAMPLES as u64);
                let dur_ms =
                    (total_media_ticks * MOVIE_TIMESCALE as u64) / cfg.sample_rate.max(1) as u64;
                movie_duration_ms = movie_duration_ms.max(delay_ms + dur_ms);
                audio_traks.push(build_streaming_audio_trak(
                    next_track_id,
                    label,
                    cfg,
                    samples,
                    delay_ms,
                    total_media_ticks,
                    dur_ms,
                ));
                next_track_id += 1;
            }
        }

        if let Some(ref cfg) = self.mic_audio_cfg {
            if !self.mic_audio_samples.is_empty() {
                let delay_ms = (self.mic_audio_samples[0]
                    .pts_100ns
                    .saturating_sub(first_v_pts)
                    .max(0) as u64)
                    / 10_000;
                let total_media_ticks =
                    (self.mic_audio_samples.len() as u64) * (AAC_FRAME_SAMPLES as u64);
                let dur_ms = (total_media_ticks * MOVIE_TIMESCALE as u64)
                    / cfg.sample_rate.max(1) as u64;
                movie_duration_ms = movie_duration_ms.max(delay_ms + dur_ms);
                audio_traks.push(build_streaming_audio_trak(
                    next_track_id,
                    "Микрофон",
                    cfg,
                    &self.mic_audio_samples,
                    delay_ms,
                    total_media_ticks,
                    dur_ms,
                ));
                next_track_id += 1;
            }
        }

        let mvhd = build_mvhd_box(movie_duration_ms, next_track_id);
        let mut moov_body = Vec::with_capacity(mvhd.len() + video_trak.len() + audio_traks.len() * 1024);
        moov_body.extend_from_slice(&mvhd);
        moov_body.extend_from_slice(&video_trak);
        for at in &audio_traks {
            moov_body.extend_from_slice(at);
        }
        let moov = wrap_box(b"moov", &moov_body);

        file.write_all(&moov)
            .and_then(|_| file.flush())
            .and_then(|_| file.sync_all())
            .map_err(|e| MuxError::Io {
                action: "write(moov)",
                path: self.part_path.clone(),
                source: e,
            })?;
        let total_bytes = file
            .metadata()
            .map_err(|e| MuxError::Io {
                action: "metadata",
                path: self.part_path.clone(),
                source: e,
            })?
            .len();
        drop(file);

        fs::rename(&self.part_path, &self.output_path).map_err(|e| MuxError::Io {
            action: "rename",
            path: self.output_path.clone(),
            source: e,
        })?;
        self.finalized = true;

        Ok(MuxResult {
            output_path: self.output_path.clone(),
            total_bytes,
            video_sample_count: self.video_samples.len() as u32,
            keyframe_count,
            audio_track_count: audio_traks.len() as u32,
            system_audio_samples: self.sys_audio_samples.len() as u32,
            mic_audio_samples: self.mic_audio_samples.len() as u32,
            duration_ms: movie_duration_ms,
        })
    }

    pub fn abort(mut self) {
        self.finalized = true;
        drop(self.writer.take());
        let _ = fs::remove_file(&self.part_path);
    }
}

impl Drop for StreamingMp4Writer {
    fn drop(&mut self) {
        if !self.finalized {
            if let Some(mut w) = self.writer.take() {
                let _ = w.flush();
            }
            let _ = fs::remove_file(&self.part_path);
        }
    }
}

fn push_unique_vec(dst: &mut Vec<Vec<u8>>, item: &[u8]) {
    if !dst.iter().any(|existing| existing.as_slice() == item) {
        dst.push(item.to_vec());
    }
}

fn build_streaming_stsc_and_co64(samples: &[StreamSampleMeta]) -> (Vec<u8>, Vec<u8>) {
    // One sample per chunk guarantees exact 64-bit offsets even when video & audio packets interleave.
    let mut stsc_body = Vec::with_capacity(20);
    stsc_body.extend_from_slice(&[0, 0, 0, 0]);
    stsc_body.extend_from_slice(&1u32.to_be_bytes());
    stsc_body.extend_from_slice(&1u32.to_be_bytes()); // first_chunk = 1
    stsc_body.extend_from_slice(&1u32.to_be_bytes()); // samples_per_chunk = 1
    stsc_body.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index = 1
    let stsc = wrap_box(b"stsc", &stsc_body);

    let mut co64_body = Vec::with_capacity(8 + samples.len() * 8);
    co64_body.extend_from_slice(&[0, 0, 0, 0]);
    co64_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        co64_body.extend_from_slice(&s.file_offset.to_be_bytes());
    }
    let co64 = wrap_box(b"co64", &co64_body);
    (stsc, co64)
}

fn build_streaming_video_trak(
    video_cfg: &VideoCodecConfig,
    sample_entry_box: &[u8],
    samples: &[StreamSampleMeta],
    durations_90k: &[u32],
    ctts_90k: Option<&[i32]>,
    total_duration_90k: u64,
    duration_ms: u64,
) -> Vec<u8> {
    let tkhd = build_tkhd_box(1, duration_ms, video_cfg.width, video_cfg.height, false);
    let mdhd = build_mdhd_box(VIDEO_TIMESCALE, total_duration_90k);
    let hdlr = build_hdlr_box(b"vide", "ShadowRS Video");

    let mut stsd_body = Vec::with_capacity(8 + sample_entry_box.len());
    stsd_body.extend_from_slice(&[0, 0, 0, 0]);
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(sample_entry_box);
    let stsd = wrap_box(b"stsd", &stsd_body);

    let mut stts_runs: Vec<(u32, u32)> = Vec::new();
    for &d in durations_90k {
        if let Some(last) = stts_runs.last_mut() {
            if last.1 == d {
                last.0 += 1;
                continue;
            }
        }
        stts_runs.push((1, d));
    }
    let mut stts_body = Vec::with_capacity(8 + stts_runs.len() * 8);
    stts_body.extend_from_slice(&[0, 0, 0, 0]);
    stts_body.extend_from_slice(&(stts_runs.len() as u32).to_be_bytes());
    for (cnt, d) in stts_runs {
        stts_body.extend_from_slice(&cnt.to_be_bytes());
        stts_body.extend_from_slice(&d.to_be_bytes());
    }
    let stts = wrap_box(b"stts", &stts_body);

    let ctts = ctts_90k.map(|offsets| {
        let mut runs: Vec<(u32, i32)> = Vec::new();
        for &o in offsets {
            if let Some(last) = runs.last_mut() {
                if last.1 == o {
                    last.0 += 1;
                    continue;
                }
            }
            runs.push((1, o));
        }
        let mut b = Vec::with_capacity(8 + runs.len() * 8);
        b.extend_from_slice(&[1, 0, 0, 0]);
        b.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for (c, o) in runs {
            b.extend_from_slice(&c.to_be_bytes());
            b.extend_from_slice(&o.to_be_bytes());
        }
        wrap_box(b"ctts", &b)
    });

    let mut kf_indices = Vec::new();
    for (idx, s) in samples.iter().enumerate() {
        if s.is_keyframe {
            kf_indices.push((idx + 1) as u32);
        }
    }
    let mut stss_body = Vec::with_capacity(8 + kf_indices.len() * 4);
    stss_body.extend_from_slice(&[0, 0, 0, 0]);
    stss_body.extend_from_slice(&(kf_indices.len() as u32).to_be_bytes());
    for kf in kf_indices {
        stss_body.extend_from_slice(&kf.to_be_bytes());
    }
    let stss = wrap_box(b"stss", &stss_body);

    let (stsc, co64) = build_streaming_stsc_and_co64(samples);

    let mut stsz_body = Vec::with_capacity(12 + samples.len() * 4);
    stsz_body.extend_from_slice(&[0, 0, 0, 0]);
    stsz_body.extend_from_slice(&0u32.to_be_bytes());
    stsz_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        stsz_body.extend_from_slice(&s.size.to_be_bytes());
    }
    let stsz = wrap_box(b"stsz", &stsz_body);

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&stts);
    if let Some(ref c) = ctts {
        stbl_body.extend_from_slice(c);
    }
    stbl_body.extend_from_slice(&stss);
    stbl_body.extend_from_slice(&stsc);
    stbl_body.extend_from_slice(&stsz);
    stbl_body.extend_from_slice(&co64);
    let stbl = wrap_box(b"stbl", &stbl_body);

    let vmhd = wrap_box(b"vmhd", &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    let dinf = build_dinf_box();
    let mut minf_body = Vec::with_capacity(vmhd.len() + dinf.len() + stbl.len());
    minf_body.extend_from_slice(&vmhd);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = wrap_box(b"minf", &minf_body);

    let mut mdia_body = Vec::with_capacity(mdhd.len() + hdlr.len() + minf.len());
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = wrap_box(b"mdia", &mdia_body);

    let mut trak_body = Vec::with_capacity(tkhd.len() + mdia.len());
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&mdia);
    wrap_box(b"trak", &trak_body)
}

fn build_streaming_audio_trak(
    track_id: u32,
    name: &str,
    cfg: &AudioCodecConfig,
    samples: &[StreamSampleMeta],
    delay_ms: u64,
    total_media_ticks: u64,
    duration_ms: u64,
) -> Vec<u8> {
    let tkhd = build_tkhd_box(track_id, delay_ms + duration_ms, 0, 0, true);
    let edts = build_audio_edts_box(delay_ms, duration_ms);
    let mdhd = build_mdhd_box(cfg.sample_rate, total_media_ticks);
    let hdlr = build_hdlr_box(b"soun", name);

    let esds = build_esds_box(track_id as u16, cfg.bitrate_bps, &cfg.audio_specific_config);
    let mut mp4a_body = Vec::with_capacity(28 + esds.len());
    mp4a_body.extend_from_slice(&[0u8; 6]);
    mp4a_body.extend_from_slice(&1u16.to_be_bytes());
    mp4a_body.extend_from_slice(&[0u8; 8]);
    mp4a_body.extend_from_slice(&cfg.channels.to_be_bytes());
    mp4a_body.extend_from_slice(&16u16.to_be_bytes());
    mp4a_body.extend_from_slice(&0u16.to_be_bytes());
    mp4a_body.extend_from_slice(&0u16.to_be_bytes());
    mp4a_body.extend_from_slice(&(cfg.sample_rate << 16).to_be_bytes());
    mp4a_body.extend_from_slice(&esds);
    let mp4a = wrap_box(b"mp4a", &mp4a_body);

    let mut stsd_body = Vec::with_capacity(8 + mp4a.len());
    stsd_body.extend_from_slice(&[0, 0, 0, 0]);
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&mp4a);
    let stsd = wrap_box(b"stsd", &stsd_body);

    let mut stts_body = Vec::with_capacity(16);
    stts_body.extend_from_slice(&[0, 0, 0, 0]);
    stts_body.extend_from_slice(&1u32.to_be_bytes());
    stts_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    stts_body.extend_from_slice(&AAC_FRAME_SAMPLES.to_be_bytes());
    let stts = wrap_box(b"stts", &stts_body);

    let (stsc, co64) = build_streaming_stsc_and_co64(samples);

    let mut stsz_body = Vec::with_capacity(12 + samples.len() * 4);
    stsz_body.extend_from_slice(&[0, 0, 0, 0]);
    stsz_body.extend_from_slice(&0u32.to_be_bytes());
    stsz_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        stsz_body.extend_from_slice(&s.size.to_be_bytes());
    }
    let stsz = wrap_box(b"stsz", &stsz_body);

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&stts);
    stbl_body.extend_from_slice(&stsc);
    stbl_body.extend_from_slice(&stsz);
    stbl_body.extend_from_slice(&co64);
    let stbl = wrap_box(b"stbl", &stbl_body);

    let smhd = wrap_box(b"smhd", &[0, 0, 0, 0, 0, 0, 0, 0]);
    let dinf = build_dinf_box();
    let mut minf_body = Vec::with_capacity(smhd.len() + dinf.len() + stbl.len());
    minf_body.extend_from_slice(&smhd);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = wrap_box(b"minf", &minf_body);

    let mut mdia_body = Vec::with_capacity(mdhd.len() + hdlr.len() + minf.len());
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = wrap_box(b"mdia", &mdia_body);

    let mut trak_body = Vec::with_capacity(tkhd.len() + edts.len() + mdia.len());
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&edts);
    trak_body.extend_from_slice(&mdia);
    wrap_box(b"trak", &trak_body)
}

fn wrap_box(fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let total = (8 + body.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(body);
    out
}

/// Inspects top-level ISO-BMFF boxes of an MP4 buffer (used for validation and unit tests).
pub fn parse_top_level_boxes(data: &[u8]) -> Result<Vec<([u8; 4], u64, u64)>, String> {
    let mut boxes = Vec::new();
    let mut pos = 0u64;
    let total = data.len() as u64;
    while pos < total {
        if pos + 8 > total {
            return Err(format!("truncated MP4 box header at offset {pos}"));
        }
        let p = pos as usize;
        let size32 = u32::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]) as u64;
        let fourcc = [data[p + 4], data[p + 5], data[p + 6], data[p + 7]];
        let size = if size32 == 1 {
            if pos + 16 > total {
                return Err(format!("truncated 64-bit MP4 box header at offset {pos}"));
            }
            u64::from_be_bytes([
                data[p + 8],
                data[p + 9],
                data[p + 10],
                data[p + 11],
                data[p + 12],
                data[p + 13],
                data[p + 14],
                data[p + 15],
            ])
        } else if size32 == 0 {
            total - pos
        } else {
            size32
        };
        if size < 8 || pos + size > total {
            return Err(format!(
                "invalid box '{}' size {size} at offset {pos} (file len {total})",
                String::from_utf8_lossy(&fourcc)
            ));
        }
        boxes.push((fourcc, pos, size));
        pos += size;
    }
    Ok(boxes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring_buffer::CodecHeaders;
    use std::sync::Arc;

    fn make_test_snapshot(
        codec: VideoCodec,
        extra_data: Vec<u8>,
        packets_data: Vec<(Vec<u8>, i64, i64, bool)>,
    ) -> ReplaySnapshot {
        let headers = Arc::new(CodecHeaders {
            generation: 1,
            video: Some(VideoCodecConfig {
                codec,
                width: 1920,
                height: 1080,
                fps_num: 60,
                fps_den: 1,
                is_hdr10: false,
                extra_data: Arc::from(extra_data),
            }),
            system_audio: None,
            mic_audio: None,
            app_audio: Vec::new(),
        });

        let packets: Vec<MediaPacket> = packets_data
            .into_iter()
            .map(|(data, pts, dts, kf)| MediaPacket {
                track: TrackKind::Video,
                pts_100ns: pts,
                dts_100ns: dts,
                duration_100ns: 166_667,
                is_keyframe: kf,
                codec_config_gen: 1,
                payload: Arc::from(data),
            })
            .collect();

        let total_bytes = packets.iter().map(|p| p.payload.len()).sum();
        ReplaySnapshot {
            codec_config_gen: 1,
            headers: Some(headers),
            first_video_idr_pts_100ns: packets[0].pts_100ns,
            last_video_pts_100ns: packets.last().unwrap().pts_100ns,
            packets,
            total_bytes,
        }
    }

    #[test]
    fn muxes_valid_faststart_h264_mp4_with_avcc_and_ctts() {
        let dir = std::env::temp_dir().join(format!("shadowrs_mux_h264_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let out_path = dir.join("test_h264.mp4");

        let extra = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0xB0,
        ];
        let idr = vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x11, 0x22];
        let p_frame = vec![0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x33];

        let snap = make_test_snapshot(
            VideoCodec::H264,
            extra,
            vec![
                (idr, 166_667, 0, true),
                (p_frame, 333_334, 166_667, false),
            ],
        );

        let res = write_snapshot_mp4(&snap, &out_path).expect("H264 mux should succeed");
        assert!(out_path.exists());
        assert!(!part_path_for(&out_path).exists());
        assert_eq!(res.video_sample_count, 2);
        assert_eq!(res.keyframe_count, 1);
        assert_eq!(res.audio_track_count, 0);

        let bytes = fs::read(&out_path).unwrap();
        assert_eq!(bytes.len() as u64, res.total_bytes);

        let top = parse_top_level_boxes(&bytes).expect("valid top-level MP4 boxes");
        let tags: Vec<[u8; 4]> = top.iter().map(|b| b.0).collect();
        assert_eq!(tags, vec![*b"ftyp", *b"moov", *b"mdat"]);
        assert!(bytes.windows(4).any(|w| w == b"avc1"));
        assert!(bytes.windows(4).any(|w| w == b"avcC"));
        assert!(bytes.windows(4).any(|w| w == b"ctts"));
        assert!(bytes.windows(4).any(|w| w == b"co64"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn muxes_valid_faststart_hevc_and_av1_mp4_boxes() {
        let dir = std::env::temp_dir().join(format!("shadowrs_mux_hevc_av1_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let hevc_extra = vec![
            0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01,
            0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x78,
            0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x73,
        ];
        let hevc_idr = vec![0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x10];
        let hevc_snap = make_test_snapshot(
            VideoCodec::Hevc,
            hevc_extra,
            vec![(hevc_idr, 0, 0, true)],
        );
        let hevc_path = dir.join("test_hevc.mp4");
        write_snapshot_mp4(&hevc_snap, &hevc_path).expect("HEVC mux should succeed");
        let hevc_bytes = fs::read(&hevc_path).unwrap();
        let top = parse_top_level_boxes(&hevc_bytes).unwrap();
        assert_eq!(top.iter().map(|b| b.0).collect::<Vec<_>>(), vec![*b"ftyp", *b"moov", *b"mdat"]);
        assert!(hevc_bytes.windows(4).any(|w| w == b"hvc1"));
        assert!(hevc_bytes.windows(4).any(|w| w == b"hvcC"));

        let td_obu = [0x12u8, 0x00];
        let seq_obu = [0x0Au8, 0x04, 0x08, 0x00, 0x00, 0x00];
        let frame_obu = [0x32u8, 0x03, 0xAA, 0xBB, 0xCC];
        let mut av1_pkt = Vec::new();
        av1_pkt.extend_from_slice(&td_obu);
        av1_pkt.extend_from_slice(&seq_obu);
        av1_pkt.extend_from_slice(&frame_obu);

        let stripped = strip_av1_temporal_delimiters(&av1_pkt);
        assert_eq!(stripped.len(), seq_obu.len() + frame_obu.len());

        let av1_snap = make_test_snapshot(
            VideoCodec::Av1,
            seq_obu.to_vec(),
            vec![(av1_pkt, 0, 0, true)],
        );
        let av1_path = dir.join("test_av1.mp4");
        write_snapshot_mp4(&av1_snap, &av1_path).expect("AV1 mux should succeed");
        let av1_bytes = fs::read(&av1_path).unwrap();
        let top_av1 = parse_top_level_boxes(&av1_bytes).unwrap();
        assert_eq!(
            top_av1.iter().map(|b| b.0).collect::<Vec<_>>(),
            vec![*b"ftyp", *b"moov", *b"mdat"]
        );
        assert!(av1_bytes.windows(4).any(|w| w == b"av01"));
        assert!(av1_bytes.windows(4).any(|w| w == b"av1C"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn muxes_3_track_video_plus_dual_aac_with_elst_and_esds() {
        let dir = std::env::temp_dir().join(format!("shadowrs_mux_3track_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let out_path = dir.join("test_3track.mp4");

        let asc = Arc::from(vec![0x11u8, 0x90]);
        let headers = Arc::new(CodecHeaders {
            generation: 1,
            video: Some(VideoCodecConfig {
                codec: VideoCodec::H264,
                width: 2560,
                height: 1440,
                fps_num: 60,
                fps_den: 1,
                is_hdr10: false,
                extra_data: Arc::from(vec![
                    0, 0, 0, 1, 0x67, 0x64, 0x00, 0x32, 0xAC, 0xD9,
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

        let video_start = 10_000_000_i64; // 1.0s
        let packets = vec![
            MediaPacket {
                track: TrackKind::Video,
                pts_100ns: video_start,
                dts_100ns: video_start,
                duration_100ns: 166_667,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x11]),
            },
            // System audio starts 50ms after video IDR -> triggers 2-entry elst!
            MediaPacket {
                track: TrackKind::SystemAudio,
                pts_100ns: video_start + 500_000,
                dts_100ns: video_start + 500_000,
                duration_100ns: 213_333,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]),
            },
            // Mic audio starts aligned at video IDR
            MediaPacket {
                track: TrackKind::MicAudio,
                pts_100ns: video_start,
                dts_100ns: video_start,
                duration_100ns: 213_333,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0x21, 0x10, 0x04, 0x60, 0x8C, 0x1D]),
            },
        ];

        let snap = ReplaySnapshot {
            codec_config_gen: 1,
            headers: Some(headers),
            first_video_idr_pts_100ns: video_start,
            last_video_pts_100ns: video_start,
            total_bytes: packets.iter().map(|p| p.payload.len()).sum(),
            packets,
        };

        let res = write_snapshot_mp4(&snap, &out_path).expect("3-track mux should succeed");
        assert_eq!(res.audio_track_count, 2);
        assert_eq!(res.system_audio_samples, 1);
        assert_eq!(res.mic_audio_samples, 1);

        let bytes = fs::read(&out_path).unwrap();
        assert_eq!(bytes.len() as u64, res.total_bytes);
        let top = parse_top_level_boxes(&bytes).unwrap();
        assert_eq!(top.iter().map(|b| b.0).collect::<Vec<_>>(), vec![*b"ftyp", *b"moov", *b"mdat"]);

        // Confirm all 3 tracks, track names, mp4a, esds, and elst boxes exist.
        assert_eq!(bytes.windows(4).filter(|w| *w == b"trak").count(), 3);
        assert_eq!(bytes.windows(4).filter(|w| *w == b"mp4a").count(), 2);
        assert_eq!(bytes.windows(4).filter(|w| *w == b"esds").count(), 2);
        assert_eq!(bytes.windows(4).filter(|w| *w == b"elst").count(), 2);
        assert!(bytes
            .windows("Основной звук".len())
            .any(|w| w == "Основной звук".as_bytes()));
        assert!(bytes
            .windows("Микрофон".len())
            .any(|w| w == "Микрофон".as_bytes()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mp4_mux_coexists_main_mix_split_apps_and_mic_tracks() {
        let dir = std::env::temp_dir().join(format!("shadowrs_mux_split_mix_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let out_path = dir.join("split_mix_4track.mp4");

        let acfg = AudioCodecConfig {
            sample_rate: 48_000,
            channels: 2,
            bitrate_bps: 192_000,
            audio_specific_config: Arc::from(vec![0x11u8, 0x90]),
        };
        let headers = Arc::new(CodecHeaders {
            generation: 1,
            video: Some(VideoCodecConfig {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps_num: 60,
                fps_den: 1,
                is_hdr10: false,
                extra_data: Arc::from(vec![
                    0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9,
                    0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0xB0,
                ]),
            }),
            system_audio: Some(acfg.clone()),
            mic_audio: Some(acfg.clone()),
            app_audio: vec![crate::ring_buffer::AppAudioTrackHeader {
                slot: 0,
                name: "Discord".into(),
                config: acfg,
            }],
        });

        let t0 = TICKS_PER_SECOND;
        let packets = vec![
            MediaPacket {
                track: TrackKind::Video,
                pts_100ns: t0,
                dts_100ns: t0,
                duration_100ns: 166_667,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0, 0, 0, 1, 0x65, 0x88, 0x01, 0x02]),
            },
            MediaPacket {
                track: TrackKind::SystemAudio,
                pts_100ns: t0,
                dts_100ns: t0,
                duration_100ns: 213_333,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0x21, 0x10, 0x04, 0xAA]),
            },
            MediaPacket {
                track: TrackKind::AppAudio(0),
                pts_100ns: t0,
                dts_100ns: t0,
                duration_100ns: 213_333,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0x21, 0x10, 0x04, 0xBB]),
            },
            MediaPacket {
                track: TrackKind::MicAudio,
                pts_100ns: t0,
                dts_100ns: t0,
                duration_100ns: 213_333,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0x21, 0x10, 0x04, 0xCC]),
            },
        ];

        let snap = ReplaySnapshot {
            codec_config_gen: 1,
            headers: Some(headers),
            first_video_idr_pts_100ns: t0,
            last_video_pts_100ns: t0,
            total_bytes: packets.iter().map(|p| p.payload.len()).sum(),
            packets,
        };

        let res = write_snapshot_mp4(&snap, &out_path).expect("4-track split+mix mux");
        assert_eq!(res.audio_track_count, 3);
        let bytes = fs::read(&out_path).unwrap();
        assert_eq!(bytes.windows(4).filter(|w| *w == b"trak").count(), 4);
        assert!(bytes
            .windows("Основной звук".len())
            .any(|w| w == "Основной звук".as_bytes()));
        assert!(bytes.windows(7).any(|w| w == b"Discord"));
        assert!(bytes
            .windows("Микрофон".len())
            .any(|w| w == "Микрофон".as_bytes()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hdr10_mp4_contains_colr_mdcv_clli_and_preserves_through_lossless_trim() {
        use crate::encode::mp4_trim::lossless_trim_mp4;

        let dir = std::env::temp_dir().join(format!("shadowrs_hdr10_mux_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("hdr10.mp4");
        let trim_path = dir.join("hdr10_trim.mp4");

        let hevc_extra = vec![
            0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01,
            0, 0, 0, 1, 0x42, 0x01, 0x01, 0x02, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x99,
            0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72,
        ];
        let headers = Arc::new(CodecHeaders {
            generation: 1,
            video: Some(VideoCodecConfig {
                codec: VideoCodec::Hevc,
                width: 2560,
                height: 1440,
                fps_num: 60,
                fps_den: 1,
                is_hdr10: true,
                extra_data: Arc::from(hevc_extra),
            }),
            system_audio: None,
            mic_audio: None,
            app_audio: Vec::new(),
        });
        let packets = vec![
            MediaPacket {
                track: TrackKind::Video,
                pts_100ns: 0,
                dts_100ns: 0,
                duration_100ns: TICKS_PER_SECOND,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x01]),
            },
            MediaPacket {
                track: TrackKind::Video,
                pts_100ns: TICKS_PER_SECOND,
                dts_100ns: TICKS_PER_SECOND,
                duration_100ns: TICKS_PER_SECOND,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x02]),
            },
        ];
        let snap = ReplaySnapshot {
            codec_config_gen: 1,
            headers: Some(headers),
            first_video_idr_pts_100ns: 0,
            last_video_pts_100ns: TICKS_PER_SECOND,
            total_bytes: packets.iter().map(|p| p.payload.len()).sum(),
            packets,
        };

        write_snapshot_mp4(&snap, &src_path).expect("write HDR10 MP4");
        let src_bytes = fs::read(&src_path).unwrap();
        assert!(src_bytes.windows(4).any(|w| w == b"colr"), "missing colr");
        assert!(src_bytes.windows(4).any(|w| w == b"nclx"), "missing nclx");
        assert!(src_bytes.windows(4).any(|w| w == b"mdcv"), "missing mdcv");
        assert!(src_bytes.windows(4).any(|w| w == b"clli"), "missing clli");
        // Verify hvcC encodes 10-bit luma/chroma depth (0xFA, 0xFA).
        assert!(
            src_bytes.windows(4).any(|w| w == [0xFC, 0xFD, 0xFA, 0xFA]),
            "HDR10 hvcC must signal 10-bit depth (0xFA)"
        );

        // Verify Lossless Trim preserves colr/mdcv/clli verbatim inside stsd.
        lossless_trim_mp4(&src_path, &trim_path, 0, 2 * TICKS_PER_SECOND)
            .expect("lossless trim HDR10");
        let trim_bytes = fs::read(&trim_path).unwrap();
        assert!(trim_bytes.windows(4).any(|w| w == b"colr"), "trim lost colr");
        assert!(trim_bytes.windows(4).any(|w| w == b"mdcv"), "trim lost mdcv");
        assert!(trim_bytes.windows(4).any(|w| w == b"clli"), "trim lost clli");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_mp4_writer_records_3_tracks_atomically_with_zero_ram_payload() {
        let dir = std::env::temp_dir().join(format!("shadowrs_stream_mp4_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let out_path = dir.join("manual_rec.mp4");

        let vcfg = VideoCodecConfig {
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            fps_num: 60,
            fps_den: 1,
            is_hdr10: false,
            extra_data: Arc::from(vec![
                0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9,
                0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0xB0,
            ]),
        };
        let acfg = AudioCodecConfig {
            sample_rate: 48_000,
            channels: 2,
            bitrate_bps: 192_000,
            audio_specific_config: Arc::from(vec![0x11u8, 0x90]),
        };

        let mut writer = StreamingMp4Writer::create(
            out_path.clone(),
            vcfg,
            Some(acfg.clone()),
            Some(acfg),
        )
        .expect("create StreamingMp4Writer");

        // Pre-IDR P-frame must be skipped automatically.
        writer
            .push_packet(&MediaPacket {
                track: TrackKind::Video,
                pts_100ns: 100_000,
                dts_100ns: 100_000,
                duration_100ns: 166_667,
                is_keyframe: false,
                codec_config_gen: 1,
                payload: Arc::from(vec![0, 0, 0, 1, 0x41, 0x9A, 0x00]),
            })
            .unwrap();

        // IDR at t=1.0s + 2nd frame + System & Mic audio packets.
        writer
            .push_packet(&MediaPacket {
                track: TrackKind::Video,
                pts_100ns: TICKS_PER_SECOND,
                dts_100ns: TICKS_PER_SECOND,
                duration_100ns: 166_667,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0, 0, 0, 1, 0x65, 0x88, 0x01, 0x02]),
            })
            .unwrap();
        writer
            .push_packet(&MediaPacket {
                track: TrackKind::SystemAudio,
                pts_100ns: TICKS_PER_SECOND + 100_000,
                dts_100ns: TICKS_PER_SECOND + 100_000,
                duration_100ns: 213_333,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0x21, 0x10, 0x04, 0xAA]),
            })
            .unwrap();
        writer
            .push_packet(&MediaPacket {
                track: TrackKind::MicAudio,
                pts_100ns: TICKS_PER_SECOND + 100_000,
                dts_100ns: TICKS_PER_SECOND + 100_000,
                duration_100ns: 213_333,
                is_keyframe: true,
                codec_config_gen: 1,
                payload: Arc::from(vec![0x22, 0x10, 0x04, 0xBB]),
            })
            .unwrap();

        let mux = writer.finish().expect("finish StreamingMp4Writer");
        assert_eq!(mux.video_sample_count, 1);
        assert_eq!(mux.keyframe_count, 1);
        assert_eq!(mux.audio_track_count, 2);
        assert!(!part_path_for(&out_path).exists());

        let bytes = fs::read(&out_path).unwrap();
        let top = parse_top_level_boxes(&bytes).expect("valid streaming MP4 boxes");
        assert_eq!(
            top.iter().map(|b| b.0).collect::<Vec<_>>(),
            vec![*b"ftyp", *b"mdat", *b"moov"]
        );
        assert_eq!(bytes.windows(4).filter(|w| *w == b"trak").count(), 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mp4_mux_preserves_exact_165_fps_duration_and_framerate() {
        let dir = std::env::temp_dir().join(format!("shadowrs_mp4_fps165_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let out_path = dir.join("replay_165fps.mp4");
        let fps = 165u32;
        let total_frames = fps * 2; // exactly 2.000 seconds = 330 frames
        let origin_qpc = 50_000_000i64;

        let mut packets = Vec::with_capacity(total_frames as usize);
        let mut total_bytes = 0usize;
        let mut last_pts = origin_qpc;
        for k in 0..total_frames {
            let p0 = crate::engine::cfr_frame_pts_100ns(origin_qpc, k as u64, fps);
            let p1 = crate::engine::cfr_frame_pts_100ns(origin_qpc, (k + 1) as u64, fps);
            let payload: Arc<[u8]> = if k == 0 {
                Arc::from(vec![0, 0, 0, 1, 0x65, 0x88, 0x01, 0x02])
            } else {
                Arc::from(vec![0, 0, 0, 1, 0x41, 0x9A, 0x01, 0x02])
            };
            total_bytes += payload.len();
            last_pts = p0;
            packets.push(MediaPacket {
                track: TrackKind::Video,
                pts_100ns: p0,
                dts_100ns: p0,
                duration_100ns: (p1 - p0).max(1),
                is_keyframe: k == 0,
                codec_config_gen: 1,
                payload,
            });
        }

        let snapshot = ReplaySnapshot {
            codec_config_gen: 1,
            headers: Some(Arc::new(crate::ring_buffer::CodecHeaders {
                generation: 1,
                video: Some(VideoCodecConfig {
                    codec: VideoCodec::H264,
                    width: 2560,
                    height: 1440,
                    fps_num: fps,
                    fps_den: 1,
                    is_hdr10: false,
                    extra_data: Arc::from(vec![
                        0, 0, 0, 1, 0x67, 0x64, 0x00, 0x33, 0xAC, 0xD9, 0x40, 0, 0, 0, 1, 0x68,
                        0xEE, 0x3C, 0x80,
                    ]),
                }),
                system_audio: None,
                mic_audio: None,
                app_audio: Vec::new(),
            })),
            packets,
            first_video_idr_pts_100ns: origin_qpc,
            last_video_pts_100ns: last_pts,
            total_bytes,
        };

        let mux = write_snapshot_mp4(&snapshot, &out_path).expect("165 fps MP4 mux");
        assert_eq!(mux.video_sample_count, total_frames);
        let avg_fps = (mux.video_sample_count as f64) / (mux.duration_ms as f64 / 1000.0);
        assert!(
            (avg_fps - 165.0).abs() < 0.25,
            "expected ~165.0 fps, got {avg_fps:.3} fps (duration_ms={})",
            mux.duration_ms
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
