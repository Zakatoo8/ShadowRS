//! Zero-copy (`Arc<[u8]>`) GOP-aware replay ring buffer with versioned `CodecHeaders`,
//! separate PTS/DTS, per-track duration tracking, and a hard `max_bytes` OOM ceiling.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::config::VideoCodec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TrackKind {
    Video,
    SystemAudio,
    MicAudio,
    /// Per-application audio track (slot `0..8`) captured via Windows 11 Process Loopback.
    AppAudio(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppAudioTrackHeader {
    pub slot: u16,
    pub name: String,
    pub config: AudioCodecConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoCodecConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub is_hdr10: bool,
    /// Codec configuration record bytes (`SPS/PPS`, `VPS/SPS/PPS`, or `AV1 SeqHeader/av1C`).
    pub extra_data: Arc<[u8]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioCodecConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate_bps: u32,
    /// `AudioSpecificConfig` bytes for MP4 `esds`.
    pub audio_specific_config: Arc<[u8]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecHeaders {
    pub generation: u64,
    pub video: Option<VideoCodecConfig>,
    pub system_audio: Option<AudioCodecConfig>,
    pub mic_audio: Option<AudioCodecConfig>,
    pub app_audio: Vec<AppAudioTrackHeader>,
}

/// Encoded packet stored in the replay ring buffer.
///
/// Payload is reference-counted (`Arc<[u8]>`) so `snapshot_last()` performs zero payload copies.
#[derive(Debug, Clone)]
pub struct MediaPacket {
    pub track: TrackKind,
    pub pts_100ns: i64,
    pub dts_100ns: i64,
    pub duration_100ns: i64,
    pub is_keyframe: bool,
    pub codec_config_gen: u64,
    pub payload: Arc<[u8]>,
}

/// Immutable zero-copy snapshot ready for asynchronous MP4 muxing.
#[derive(Debug, Clone)]
pub struct ReplaySnapshot {
    pub codec_config_gen: u64,
    pub headers: Option<Arc<CodecHeaders>>,
    pub first_video_idr_pts_100ns: i64,
    pub last_video_pts_100ns: i64,
    pub packets: Vec<MediaPacket>,
    pub total_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingBufferStats {
    pub packet_count: usize,
    pub video_keyframe_count: usize,
    pub total_bytes: usize,
    pub max_bytes: usize,
    pub video_duration_100ns: i64,
    pub current_generation: u64,
    pub emergency_evictions: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    Accepted {
        evicted_packets: usize,
        emergency_evicted: usize,
    },
    RejectedOversizedPacket {
        packet_bytes: usize,
        max_bytes: usize,
    },
}

/// GOP-aware multi-track replay ring buffer with a strict upper bound on RAM usage.
pub struct ReplayRingBuffer {
    packets: VecDeque<MediaPacket>,
    headers_by_gen: BTreeMap<u64, Arc<CodecHeaders>>,
    current_generation: u64,
    max_duration_100ns: i64,
    max_bytes: usize,
    total_bytes: usize,
    video_keyframe_count: usize,
    emergency_evictions: u64,
}

impl ReplayRingBuffer {
    pub fn new(max_duration_100ns: i64, max_bytes: usize) -> Self {
        Self {
            packets: VecDeque::new(),
            headers_by_gen: BTreeMap::new(),
            current_generation: 0,
            max_duration_100ns: max_duration_100ns.max(1),
            max_bytes: max_bytes.max(1),
            total_bytes: 0,
            video_keyframe_count: 0,
            emergency_evictions: 0,
        }
    }

    pub fn current_generation(&self) -> u64 {
        self.current_generation
    }

    pub fn headers_for_generation(&self, generation: u64) -> Option<Arc<CodecHeaders>> {
        self.headers_by_gen.get(&generation).cloned()
    }

    /// Registers a new codec configuration (e.g. resolution/FPS/HDR/codec change),
    /// incrementing `codec_config_gen` and returning the new generation ID.
    pub fn update_codec_headers(
        &mut self,
        video: Option<VideoCodecConfig>,
        system_audio: Option<AudioCodecConfig>,
        mic_audio: Option<AudioCodecConfig>,
    ) -> u64 {
        let app_audio = self
            .headers_by_gen
            .get(&self.current_generation)
            .map(|h| h.app_audio.clone())
            .unwrap_or_default();
        self.current_generation = self.current_generation.saturating_add(1);
        let gen = self.current_generation;
        let headers = Arc::new(CodecHeaders {
            generation: gen,
            video,
            system_audio,
            mic_audio,
            app_audio,
        });
        self.headers_by_gen.insert(gen, headers);
        self.prune_unused_headers();
        gen
    }

    /// Registers a new video codec configuration (e.g. resolution/FPS/HDR/codec change),
    /// incrementing `codec_config_gen` while preserving any active system/mic audio configs.
    pub fn update_video_codec_headers(&mut self, video: VideoCodecConfig) -> u64 {
        let (sys_audio, mic_audio) = self
            .headers_by_gen
            .get(&self.current_generation)
            .map(|h| (h.system_audio.clone(), h.mic_audio.clone()))
            .unwrap_or((None, None));
        self.update_codec_headers(Some(video), sys_audio, mic_audio)
    }

    /// Attaches or updates an audio track's `AudioCodecConfig` on the current generation
    /// without bumping `codec_config_gen` or invalidating buffered video GOPs.
    pub fn set_audio_codec_config(&mut self, track: TrackKind, audio: AudioCodecConfig) {
        let gen = self.current_generation;
        let existing = self.headers_by_gen.get(&gen).cloned();
        let mut video = existing.as_ref().and_then(|h| h.video.clone());
        let mut system_audio = existing.as_ref().and_then(|h| h.system_audio.clone());
        let mut mic_audio = existing.as_ref().and_then(|h| h.mic_audio.clone());
        let app_audio = existing
            .as_ref()
            .map(|h| h.app_audio.clone())
            .unwrap_or_default();

        match track {
            TrackKind::SystemAudio => system_audio = Some(audio),
            TrackKind::MicAudio => mic_audio = Some(audio),
            TrackKind::Video | TrackKind::AppAudio(_) => {
                let _ = &mut video;
                return;
            }
        }

        self.headers_by_gen.insert(
            gen,
            Arc::new(CodecHeaders {
                generation: gen,
                video,
                system_audio,
                mic_audio,
                app_audio,
            }),
        );
    }

    /// Registers or updates a named per-application audio track (`TrackKind::AppAudio(slot)`)
    /// on the current generation without bumping `codec_config_gen`.
    pub fn set_app_audio_codec_config(
        &mut self,
        slot: u16,
        name: String,
        audio: AudioCodecConfig,
    ) {
        let gen = self.current_generation;
        let existing = self.headers_by_gen.get(&gen).cloned();
        let video = existing.as_ref().and_then(|h| h.video.clone());
        let system_audio = existing.as_ref().and_then(|h| h.system_audio.clone());
        let mic_audio = existing.as_ref().and_then(|h| h.mic_audio.clone());
        let mut app_audio = existing
            .as_ref()
            .map(|h| h.app_audio.clone())
            .unwrap_or_default();

        if let Some(entry) = app_audio.iter_mut().find(|a| a.slot == slot) {
            entry.name = name;
            entry.config = audio;
        } else {
            app_audio.push(AppAudioTrackHeader {
                slot,
                name,
                config: audio,
            });
            app_audio.sort_by_key(|a| a.slot);
        }

        self.headers_by_gen.insert(
            gen,
            Arc::new(CodecHeaders {
                generation: gen,
                video,
                system_audio,
                mic_audio,
                app_audio,
            }),
        );
    }

    /// Pushes an encoded audio packet tagged with the buffer's current active generation.
    pub fn push_audio_current_gen(&mut self, mut packet: MediaPacket) -> PushOutcome {
        packet.codec_config_gen = self.current_generation;
        self.push(packet)
    }

    /// Updates limits dynamically (e.g. after user changes config) and enforces them immediately.
    pub fn reconfigure(&mut self, max_duration_100ns: i64, max_bytes: usize) {
        self.max_duration_100ns = max_duration_100ns.max(1);
        self.max_bytes = max_bytes.max(1);
        let _ = self.enforce_limits();
    }

    pub fn clear(&mut self) {
        self.packets.clear();
        self.total_bytes = 0;
        self.video_keyframe_count = 0;
        self.prune_unused_headers();
    }

    /// Pushes an encoded packet into the ring buffer, enforcing both GOP duration and hard RAM limits.
    pub fn push(&mut self, packet: MediaPacket) -> PushOutcome {
        let pkt_len = packet.payload.len();
        if pkt_len > self.max_bytes {
            return PushOutcome::RejectedOversizedPacket {
                packet_bytes: pkt_len,
                max_bytes: self.max_bytes,
            };
        }

        if packet.track == TrackKind::Video && packet.is_keyframe {
            self.video_keyframe_count += 1;
        }
        self.total_bytes = self.total_bytes.saturating_add(pkt_len);
        self.packets.push_back(packet);

        let (evicted_packets, emergency_evicted) = self.enforce_limits();
        PushOutcome::Accepted {
            evicted_packets,
            emergency_evicted,
        }
    }

    /// Computes duration in 100-ns ticks for a specific track independently of other tracks.
    pub fn track_duration_100ns(&self, track: TrackKind) -> i64 {
        let mut first: Option<i64> = None;
        let mut last: Option<i64> = None;

        for pkt in &self.packets {
            if pkt.track == track {
                if first.is_none() {
                    first = Some(pkt.pts_100ns);
                }
                last = Some(pkt.pts_100ns);
            }
        }

        match (first, last) {
            (Some(start), Some(end)) if end >= start => end.saturating_sub(start),
            _ => 0,
        }
    }

    /// Returns the buffered video span in 100-ns ticks.
    pub fn video_duration_100ns(&self) -> i64 {
        self.track_duration_100ns(TrackKind::Video)
    }

    pub fn stats(&self) -> RingBufferStats {
        RingBufferStats {
            packet_count: self.packets.len(),
            video_keyframe_count: self.video_keyframe_count,
            total_bytes: self.total_bytes,
            max_bytes: self.max_bytes,
            video_duration_100ns: self.video_duration_100ns(),
            current_generation: self.current_generation,
            emergency_evictions: self.emergency_evictions,
        }
    }

    /// Produces a zero-copy snapshot of the trailing `duration_100ns` of the latest
    /// video codec generation, guaranteed to begin on a video IDR keyframe.
    pub fn snapshot_last(&self, duration_100ns: i64) -> Option<ReplaySnapshot> {
        let requested_duration = duration_100ns.max(0);

        // Find the newest video packet to establish the target generation and end PTS.
        let newest_video = self
            .packets
            .iter()
            .rev()
            .find(|p| p.track == TrackKind::Video)?;
        let target_gen = newest_video.codec_config_gen;
        let newest_video_pts = newest_video.pts_100ns;
        let target_start_pts = newest_video_pts.saturating_sub(requested_duration);

        // Collect indices of video keyframes in the latest generation.
        let mut selected_idr_idx: Option<usize> = None;
        let mut earliest_idr_idx: Option<usize> = None;

        for (idx, pkt) in self.packets.iter().enumerate() {
            if pkt.track == TrackKind::Video
                && pkt.is_keyframe
                && pkt.codec_config_gen == target_gen
            {
                if earliest_idr_idx.is_none() {
                    earliest_idr_idx = Some(idx);
                }
                if pkt.pts_100ns <= target_start_pts {
                    selected_idr_idx = Some(idx);
                }
            }
        }

        // Prefer the latest IDR at-or-before `target_start_pts`; if the buffer holds less
        // than `requested_duration` in this generation, fall back to the earliest IDR of `target_gen`.
        let start_idx = selected_idr_idx.or(earliest_idr_idx)?;
        let first_video_idr_pts_100ns = self.packets[start_idx].pts_100ns;

        let mut packets = Vec::with_capacity(self.packets.len().saturating_sub(start_idx));
        let mut total_bytes = 0usize;

        for pkt in self.packets.iter().skip(start_idx) {
            if pkt.codec_config_gen != target_gen {
                continue;
            }
            // Drop audio packets stamped strictly before the first video IDR so A/V start aligned.
            if pkt.track != TrackKind::Video && pkt.pts_100ns < first_video_idr_pts_100ns {
                continue;
            }
            total_bytes = total_bytes.saturating_add(pkt.payload.len());
            // Zero-copy clone: clones only metadata + Arc refcount increment.
            packets.push(pkt.clone());
        }

        if packets.is_empty() {
            return None;
        }

        Some(ReplaySnapshot {
            codec_config_gen: target_gen,
            headers: self.headers_by_gen.get(&target_gen).cloned(),
            first_video_idr_pts_100ns,
            last_video_pts_100ns: newest_video_pts,
            packets,
            total_bytes,
        })
    }

    fn enforce_limits(&mut self) -> (usize, usize) {
        let mut evicted_total = 0usize;
        let mut emergency_evicted = 0usize;

        // 1. Standard GOP-aligned eviction while over duration or byte limit AND >= 2 video IDRs exist.
        while self.video_keyframe_count >= 2
            && (self.total_bytes > self.max_bytes
                || self.video_duration_100ns() > self.max_duration_100ns)
        {
            if let Some(second_idr_idx) = self.find_nth_video_keyframe_index(1) {
                let removed = self.drop_front_n(second_idr_idx);
                evicted_total += removed;
                if removed == 0 {
                    break;
                }
            } else {
                break;
            }
        }

        // 2. Emergency OOM protection: if total_bytes STILL exceeds max_bytes (for example,
        // video capture stalled while audio continues arriving, so < 2 video IDRs exist),
        // unconditionally drop oldest packets until we are back under max_bytes.
        while self.total_bytes > self.max_bytes {
            if self.pop_front_one().is_some() {
                evicted_total += 1;
                emergency_evicted += 1;
                self.emergency_evictions = self.emergency_evictions.saturating_add(1);
            } else {
                break;
            }
        }

        if evicted_total > 0 {
            self.prune_unused_headers();
        }

        (evicted_total, emergency_evicted)
    }

    fn find_nth_video_keyframe_index(&self, target_zero_based: usize) -> Option<usize> {
        let mut seen = 0usize;
        for (idx, pkt) in self.packets.iter().enumerate() {
            if pkt.track == TrackKind::Video && pkt.is_keyframe {
                if seen == target_zero_based {
                    return Some(idx);
                }
                seen += 1;
            }
        }
        None
    }

    fn drop_front_n(&mut self, count: usize) -> usize {
        let mut dropped = 0usize;
        for _ in 0..count {
            if self.pop_front_one().is_some() {
                dropped += 1;
            } else {
                break;
            }
        }
        dropped
    }

    fn pop_front_one(&mut self) -> Option<MediaPacket> {
        let pkt = self.packets.pop_front()?;
        self.total_bytes = self.total_bytes.saturating_sub(pkt.payload.len());
        if pkt.track == TrackKind::Video && pkt.is_keyframe {
            self.video_keyframe_count = self.video_keyframe_count.saturating_sub(1);
        }
        Some(pkt)
    }

    fn prune_unused_headers(&mut self) {
        let min_live_gen = self
            .packets
            .iter()
            .map(|p| p.codec_config_gen)
            .min()
            .unwrap_or(self.current_generation);
        let keep_floor = min_live_gen.min(self.current_generation);
        self.headers_by_gen
            .retain(|&gen, _| gen >= keep_floor || gen == self.current_generation);
    }
}

/// Thread-safe handle around `ReplayRingBuffer`.
///
/// The internal `parking_lot::Mutex` is held only for O(1) pushes and zero-copy `Arc` snapshots.
#[derive(Clone)]
pub struct SharedReplayRingBuffer {
    inner: Arc<Mutex<ReplayRingBuffer>>,
}

impl SharedReplayRingBuffer {
    pub fn new(max_duration_100ns: i64, max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ReplayRingBuffer::new(
                max_duration_100ns,
                max_bytes,
            ))),
        }
    }

    pub fn update_codec_headers(
        &self,
        video: Option<VideoCodecConfig>,
        system_audio: Option<AudioCodecConfig>,
        mic_audio: Option<AudioCodecConfig>,
    ) -> u64 {
        self.inner
            .lock()
            .update_codec_headers(video, system_audio, mic_audio)
    }

    pub fn update_video_codec_headers(&self, video: VideoCodecConfig) -> u64 {
        self.inner.lock().update_video_codec_headers(video)
    }

    pub fn set_audio_codec_config(&self, track: TrackKind, audio: AudioCodecConfig) {
        self.inner.lock().set_audio_codec_config(track, audio);
    }

    pub fn set_app_audio_codec_config(&self, slot: u16, name: String, audio: AudioCodecConfig) {
        self.inner
            .lock()
            .set_app_audio_codec_config(slot, name, audio);
    }

    pub fn push_audio_current_gen(&self, packet: MediaPacket) -> PushOutcome {
        self.inner.lock().push_audio_current_gen(packet)
    }

    pub fn push(&self, packet: MediaPacket) -> PushOutcome {
        self.inner.lock().push(packet)
    }

    pub fn snapshot_last(&self, duration_100ns: i64) -> Option<ReplaySnapshot> {
        self.inner.lock().snapshot_last(duration_100ns)
    }

    pub fn stats(&self) -> RingBufferStats {
        self.inner.lock().stats()
    }

    pub fn current_headers(&self) -> Option<Arc<CodecHeaders>> {
        let guard = self.inner.lock();
        let gen_id = guard.current_generation();
        guard.headers_for_generation(gen_id)
    }

    pub fn reconfigure(&self, max_duration_100ns: i64, max_bytes: usize) {
        self.inner.lock().reconfigure(max_duration_100ns, max_bytes);
    }

    pub fn clear(&self) {
        self.inner.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::TICKS_PER_SECOND;

    fn make_video_pkt(
        sec: i64,
        dts_offset: i64,
        keyframe: bool,
        gen: u64,
        size: usize,
    ) -> MediaPacket {
        let pts = sec * TICKS_PER_SECOND;
        MediaPacket {
            track: TrackKind::Video,
            pts_100ns: pts,
            dts_100ns: pts + dts_offset,
            duration_100ns: TICKS_PER_SECOND,
            is_keyframe: keyframe,
            codec_config_gen: gen,
            payload: Arc::from(vec![0xABu8; size]),
        }
    }

    fn make_audio_pkt(track: TrackKind, pts_100ns: i64, gen: u64, size: usize) -> MediaPacket {
        MediaPacket {
            track,
            pts_100ns,
            dts_100ns: pts_100ns,
            duration_100ns: 200_000,
            is_keyframe: true,
            codec_config_gen: gen,
            payload: Arc::from(vec![0x33u8; size]),
        }
    }

    fn sample_video_cfg(width: u32, height: u32, tag: u8) -> VideoCodecConfig {
        VideoCodecConfig {
            codec: VideoCodec::Av1,
            width,
            height,
            fps_num: 60,
            fps_den: 1,
            is_hdr10: false,
            extra_data: Arc::from(vec![tag; 16]),
        }
    }

    #[test]
    fn evicts_full_gops_by_duration_and_starts_snapshot_on_idr() {
        // Max duration: 4 seconds, generous byte budget.
        let mut rb = ReplayRingBuffer::new(4 * TICKS_PER_SECOND, 10 * 1024 * 1024);
        let gen = rb.update_codec_headers(Some(sample_video_cfg(1920, 1080, 1)), None, None);

        // Push 10 seconds of video with IDR every 2 seconds (0, 2, 4, 6, 8).
        for sec in 0..10 {
            let is_idr = sec % 2 == 0;
            rb.push(make_video_pkt(sec, 0, is_idr, gen, 1024));
        }

        let stats = rb.stats();
        assert!(
            stats.video_duration_100ns <= 4 * TICKS_PER_SECOND,
            "duration {} exceeded max {}",
            stats.video_duration_100ns,
            4 * TICKS_PER_SECOND
        );

        let snap = rb
            .snapshot_last(3 * TICKS_PER_SECOND)
            .expect("snapshot should exist");
        assert!(snap.packets[0].is_keyframe, "snapshot must begin on IDR");
        assert_eq!(snap.packets[0].track, TrackKind::Video);
        assert_eq!(snap.codec_config_gen, gen);
        assert!(snap.headers.is_some());
    }

    #[test]
    fn hard_max_bytes_oom_guard_triggers_without_second_idr() {
        // Simulates stalled video capture (only 1 IDR ever arrived) while audio keeps streaming.
        let max_bytes = 4096;
        let mut rb = ReplayRingBuffer::new(120 * TICKS_PER_SECOND, max_bytes);
        let gen = rb.update_codec_headers(Some(sample_video_cfg(2560, 1440, 2)), None, None);

        // One single video keyframe.
        rb.push(make_video_pkt(0, 0, true, gen, 512));

        // Stream 100 KB of audio packets with no more video keyframes.
        for i in 0..200 {
            let outcome = rb.push(make_audio_pkt(
                TrackKind::SystemAudio,
                i * 200_000,
                gen,
                512,
            ));
            assert!(matches!(outcome, PushOutcome::Accepted { .. }));
            assert!(
                rb.stats().total_bytes <= max_bytes,
                "total_bytes {} breached max_bytes {} at packet {}",
                rb.stats().total_bytes,
                max_bytes,
                i
            );
        }

        assert!(
            rb.stats().emergency_evictions > 0,
            "emergency OOM eviction counter should have incremented"
        );
    }

    #[test]
    fn rejects_single_packet_larger_than_max_bytes() {
        let mut rb = ReplayRingBuffer::new(10 * TICKS_PER_SECOND, 1024);
        let gen = rb.update_codec_headers(None, None, None);
        let res = rb.push(make_video_pkt(0, 0, true, gen, 2048));
        assert_eq!(
            res,
            PushOutcome::RejectedOversizedPacket {
                packet_bytes: 2048,
                max_bytes: 1024
            }
        );
        assert_eq!(rb.stats().total_bytes, 0);
    }

    #[test]
    fn codec_config_gen_change_isolates_snapshot_and_headers() {
        let mut rb = ReplayRingBuffer::new(60 * TICKS_PER_SECOND, 10 * 1024 * 1024);

        let gen1 = rb.update_codec_headers(Some(sample_video_cfg(1920, 1080, 0x11)), None, None);
        rb.push(make_video_pkt(0, 0, true, gen1, 500));
        rb.push(make_video_pkt(1, 0, false, gen1, 300));
        rb.push(make_audio_pkt(TrackKind::SystemAudio, TICKS_PER_SECOND, gen1, 100));

        // Game switches resolution (e.g. 4:3 stretched in CS2).
        let gen2 = rb.update_codec_headers(Some(sample_video_cfg(1280, 960, 0x22)), None, None);
        assert!(gen2 > gen1);
        rb.push(make_video_pkt(2, 0, true, gen2, 600));
        rb.push(make_audio_pkt(TrackKind::SystemAudio, 2 * TICKS_PER_SECOND, gen2, 120));
        rb.push(make_video_pkt(3, 0, false, gen2, 400));

        let snap = rb
            .snapshot_last(30 * TICKS_PER_SECOND)
            .expect("snapshot for gen2");
        assert_eq!(snap.codec_config_gen, gen2);
        assert!(snap.packets.iter().all(|p| p.codec_config_gen == gen2));
        let video_hdr = snap
            .headers
            .as_ref()
            .and_then(|h| h.video.as_ref())
            .expect("gen2 video headers");
        assert_eq!(video_hdr.width, 1280);
        assert_eq!(video_hdr.height, 960);
        assert_eq!(video_hdr.extra_data.as_ref(), &[0x22u8; 16]);
    }

    #[test]
    fn snapshot_is_zero_copy_arc_clone() {
        let mut rb = ReplayRingBuffer::new(30 * TICKS_PER_SECOND, 1024 * 1024);
        let gen = rb.update_codec_headers(Some(sample_video_cfg(1920, 1080, 1)), None, None);

        let payload: Arc<[u8]> = Arc::from(vec![0x7Fu8; 4096]);
        let payload_ref = Arc::clone(&payload);

        rb.push(MediaPacket {
            track: TrackKind::Video,
            pts_100ns: 10 * TICKS_PER_SECOND,
            dts_100ns: 9 * TICKS_PER_SECOND,
            duration_100ns: TICKS_PER_SECOND,
            is_keyframe: true,
            codec_config_gen: gen,
            payload,
        });

        let snap = rb.snapshot_last(10 * TICKS_PER_SECOND).unwrap();
        assert_eq!(snap.packets.len(), 1);
        assert!(
            Arc::ptr_eq(&payload_ref, &snap.packets[0].payload),
            "snapshot payload must share the exact same Arc allocation (zero-copy)"
        );
        // Verify separate PTS and DTS preserved.
        assert_eq!(snap.packets[0].pts_100ns, 10 * TICKS_PER_SECOND);
        assert_eq!(snap.packets[0].dts_100ns, 9 * TICKS_PER_SECOND);
    }

    #[test]
    fn multitrack_order_and_independent_track_durations() {
        let mut rb = ReplayRingBuffer::new(60 * TICKS_PER_SECOND, 1024 * 1024);
        let gen = rb.update_codec_headers(Some(sample_video_cfg(1920, 1080, 1)), None, None);

        // Pre-IDR audio should not pollute video duration and should be trimmed from snapshot.
        rb.push(make_audio_pkt(TrackKind::SystemAudio, 500_000, gen, 64));
        rb.push(make_audio_pkt(TrackKind::MicAudio, 600_000, gen, 64));

        // Video starts at t = 1s and ends at t = 4s (3s duration).
        rb.push(make_video_pkt(1, 0, true, gen, 256));
        rb.push(make_audio_pkt(TrackKind::SystemAudio, TICKS_PER_SECOND, gen, 64));
        rb.push(make_audio_pkt(TrackKind::MicAudio, TICKS_PER_SECOND + 100_000, gen, 64));
        rb.push(make_video_pkt(2, 0, false, gen, 256));
        rb.push(make_audio_pkt(TrackKind::SystemAudio, 2 * TICKS_PER_SECOND, gen, 64));
        rb.push(make_video_pkt(4, 0, false, gen, 256));
        rb.push(make_audio_pkt(TrackKind::MicAudio, 6 * TICKS_PER_SECOND, gen, 64));

        // Video duration is 3s (4s - 1s), NOT 5.5s (6s - 0.5s)!
        assert_eq!(rb.video_duration_100ns(), 3 * TICKS_PER_SECOND);
        assert_eq!(
            rb.track_duration_100ns(TrackKind::SystemAudio),
            2 * TICKS_PER_SECOND - 500_000
        );
        assert_eq!(
            rb.track_duration_100ns(TrackKind::MicAudio),
            6 * TICKS_PER_SECOND - 600_000
        );

        let snap = rb.snapshot_last(10 * TICKS_PER_SECOND).unwrap();
        assert_eq!(snap.first_video_idr_pts_100ns, TICKS_PER_SECOND);
        // Every packet in snapshot must be >= first_video_idr_pts_100ns.
        assert!(snap
            .packets
            .iter()
            .all(|p| p.pts_100ns >= snap.first_video_idr_pts_100ns));
        // Order of interleaved tracks is preserved.
        let kinds: Vec<TrackKind> = snap.packets.iter().map(|p| p.track).collect();
        assert_eq!(
            kinds,
            vec![
                TrackKind::Video,
                TrackKind::SystemAudio,
                TrackKind::MicAudio,
                TrackKind::Video,
                TrackKind::SystemAudio,
                TrackKind::Video,
                TrackKind::MicAudio,
            ]
        );
    }
}
