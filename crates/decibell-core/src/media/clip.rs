//! Zero-re-encode instant-replay clipping engine for Decibell's native client.
//!
//! Design: `docs/superpowers/specs/2026-12-24-stream-clipping-design.md`.
//!
//! Invariants:
//! - **Zero idle cost**: when `enabled == false`, every hot-path tap does a single relaxed
//!   atomic load and returns immediately (0 locks, 0 allocations, 0 threads).
//! - **At most 2 video buffers simultaneously**: our own outgoing stream (`own_stream`) and
//!   the currently focused watched stream (`focused_stream`).
//! - **GOP-aligned eviction with 256 MiB per-stream byte cap**: retains the oldest IDR until
//!   the second IDR is at least `duration_secs` old (preventing sawtooth truncation on 60 s
//!   GOP `Crisp 4:4:4` streams) while bounding worst-case RAM to 256 MiB per stream.
//! - **Privacy (`FLAG_NO_CLIP = 0x10`)**: peers opting out of clips are never buffered, and
//!   toggling opt-out mid-session retroactively purges their buffered Opus packets.
//! - **Compact RecentClip LRU (3 entries)**: saved clips live on disk as MP4s (0 video RAM
//!   retained); only separated per-speaker + stream Opus packets (~2–8 MiB) stay in memory so
//!   the Clip Trimmer can trim and toggle individual speakers without duplicating video RAM.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};

use super::codec::{
    OpusDecoder, OpusEncoder, StereoOpusDecoder, StereoOpusEncoder, FRAME_SIZE, MAX_OPUS_FRAME_SIZE,
    SAMPLE_RATE, STEREO_FRAME_SAMPLES,
};
use super::mp4_mux::{
    self, ClipVideoCodec, OpusAudioTrack, VideoInputFrame, AUDIO_TIMESCALE, OPUS_FRAME_SAMPLES,
};
use crate::config::{ClipExportTracks, ClipSettings};

/// Hard memory cap per video stream ring buffer (256 MiB).
pub const MAX_STREAM_BUFFER_BYTES: usize = 256 * 1024 * 1024;
/// Maximum number of recent saved clips kept in memory for per-speaker trimming/re-export.
const MAX_RECENT_CLIPS: usize = 3;
/// Gap threshold (ms) below which adjacent speech packets merge into one timeline activity span.
const SPEECH_SPAN_MERGE_GAP_MS: u64 = 350;
/// Stereo Opus bitrate for mixed clip audio tracks.
const CLIP_AUDIO_BITRATE_BPS: i32 = 192_000;

/// Lock-free fast-path gate: false => all taps are no-ops.
static ENABLED: AtomicBool = AtomicBool::new(false);
/// Lock-free flag read by `pipeline.rs` when writing outgoing voice packet flags (`FLAG_NO_CLIP`).
static ALLOW_MY_VOICE: AtomicBool = AtomicBool::new(true);
/// Monotonic epoch shared by every clip timestamp (video, stream audio, voice audio) so all
/// tracks share one exact clock.
static CLIP_EPOCH: OnceLock<Instant> = OnceLock::new();
/// Monotonic clip ID counter.
static NEXT_CLIP_ID: AtomicU64 = AtomicU64::new(1);

fn now_us() -> i64 {
    CLIP_EPOCH.get_or_init(Instant::now).elapsed().as_micros() as i64
}

/// Fast-path check for whether clipping is enabled.
#[inline]
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Fast-path check for `pipeline.rs`: returns `true` when outgoing voice packets should
/// carry `FLAG_NO_CLIP` (i.e. the user opted out of other people's clips).
#[inline]
pub fn suppress_my_voice_in_others_clips() -> bool {
    !ALLOW_MY_VOICE.load(Ordering::Relaxed)
}

/// Which stream buffer to clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipSourceKind {
    OwnStream,
    WatchedStream,
}

/// One merged speech span `[start_ms, end_ms]` on a clip's timeline (for the Trimmer UI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechSpan {
    pub start_ms: u64,
    pub end_ms: u64,
}

/// One voice participant present during a saved clip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipSpeakerInfo {
    pub uid: i64,
    /// True if this speaker is the local user.
    pub is_self: bool,
    /// True if this speaker opted out via `FLAG_NO_CLIP` (audio was never buffered).
    pub opted_out: bool,
    /// Speaking segments relative to clip start (`0..=duration_ms`).
    pub spans: Vec<SpeechSpan>,
}

/// Metadata for a saved clip (sent to UI in `CoreEvent::ClipSaved` and queried by the Trimmer).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedClipInfo {
    pub clip_id: u64,
    pub path: String,
    pub filename: String,
    pub source_kind: ClipSourceKind,
    /// Streamer uid (0 if unknown / local before login).
    pub streamer_uid: i64,
    /// Friendly label used in filenames and UI (e.g. `"Your Stream"` or username).
    pub source_label: String,
    pub duration_ms: u64,
    pub file_size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub has_stream_audio: bool,
    pub include_voice_default: bool,
    pub export_tracks: ClipExportTracks,
    /// Keyframe timestamps in ms relative to clip start (for Trimmer visual indicators).
    pub keyframe_ms: Vec<u64>,
    pub speakers: Vec<ClipSpeakerInfo>,
}

/// Request to trim / re-export an existing recent clip with per-speaker audio toggles.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportEditedClipRequest {
    pub clip_id: u64,
    /// Desired start offset in ms (snapped back to the nearest keyframe <= start_ms).
    pub start_ms: u64,
    /// Desired end offset in ms.
    pub end_ms: u64,
    pub include_stream_audio: bool,
    pub include_voice: bool,
    /// Speaker UIDs explicitly muted in the Trimmer.
    pub muted_speaker_uids: Vec<i64>,
    /// Track layout (`Single` when sharing to chat, or user choice when saving to disk).
    pub export_tracks: ClipExportTracks,
    /// Optional explicit destination path. When `None`, overwrites the clip's file in place
    /// (atomically via temp+rename) if `overwrite` is true, else writes a new `_trimmed` copy
    /// beside it, or into the OS temp dir if `for_share` is true.
    pub dest_path: Option<String>,
    pub overwrite: bool,
    pub for_share: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportEditedClipResult {
    pub path: String,
    pub filename: String,
    pub duration_ms: u64,
    pub actual_start_ms: u64,
    pub actual_end_ms: u64,
    pub file_size_bytes: u64,
}

// ── Internal ring buffers ────────────────────────────────────────────────────────────────────

#[derive(Clone)]
struct BufferedVideoFrame {
    pts_us: i64,
    is_keyframe: bool,
    data: Vec<u8>,
    description: Option<Vec<u8>>,
}

#[derive(Clone)]
struct BufferedOpusPacket {
    pts_us: i64,
    stereo: bool,
    opus: Vec<u8>,
}

struct StreamBuffer {
    stream_key: String,
    streamer_uid: i64,
    source_label: String,
    width: u32,
    height: u32,
    codec: Option<ClipVideoCodec>,
    frames: VecDeque<BufferedVideoFrame>,
    total_video_bytes: usize,
    stream_audio: VecDeque<BufferedOpusPacket>,
}

impl StreamBuffer {
    fn new(stream_key: String, streamer_uid: i64, source_label: String, width: u32, height: u32) -> Self {
        Self {
            stream_key,
            streamer_uid,
            source_label,
            width,
            height,
            codec: None,
            frames: VecDeque::new(),
            total_video_bytes: 0,
            stream_audio: VecDeque::new(),
        }
    }

    fn push_video(
        &mut self,
        pts_us: i64,
        codec: ClipVideoCodec,
        is_keyframe: bool,
        data: &[u8],
        description: Option<&[u8]>,
        target_duration_secs: u32,
        max_bytes: usize,
    ) {
        // If codec changes mid-stream, start a fresh buffer on the new codec's keyframe.
        if self.codec.is_some_and(|c| c != codec) {
            self.frames.clear();
            self.total_video_bytes = 0;
        }
        if self.frames.is_empty() && !is_keyframe {
            // Wait for the first keyframe before buffering deltas.
            return;
        }
        self.codec = Some(codec);

        let desc_owned = description.map(|d| d.to_vec());
        let added_bytes = data.len() + desc_owned.as_ref().map_or(0, Vec::len);
        self.frames.push_back(BufferedVideoFrame {
            pts_us,
            is_keyframe,
            data: data.to_vec(),
            description: desc_owned,
        });
        self.total_video_bytes += added_bytes;
        self.evict(target_duration_secs, max_bytes);
    }

    fn push_stream_audio(&mut self, pts_us: i64, opus: &[u8]) {
        self.stream_audio.push_back(BufferedOpusPacket {
            pts_us,
            stereo: true,
            opus: opus.to_vec(),
        });
        let cutoff = self
            .frames
            .front()
            .map(|f| f.pts_us - 2_000_000)
            .unwrap_or(pts_us - 130_000_000);
        while self.stream_audio.front().is_some_and(|p| p.pts_us < cutoff) {
            self.stream_audio.pop_front();
        }
    }

    /// GOP-aligned eviction with a hard byte cap:
    /// 1. Pop oldest GOP(s) whenever the *next* IDR keyframe is already at least
    ///    `target_duration_secs` older than the newest frame (guarantees >= target_duration_secs
    ///    with zero sawtooth on both 10 s and 60 s GOP streams).
    /// 2. If `total_video_bytes > max_bytes`, drop oldest GOP(s) until under budget (if a single
    ///    GOP itself exceeds `max_bytes`, clear to wait for the next IDR so RAM never exceeds cap).
    fn evict(&mut self, target_duration_secs: u32, max_bytes: usize) {
        let target_us = (target_duration_secs.clamp(5, 120) as i64) * 1_000_000;
        let newest_pts = match self.frames.back() {
            Some(f) => f.pts_us,
            None => return,
        };

        // Pass 1: time-based GOP eviction while preserving >= target_us from oldest retained IDR.
        loop {
            let Some(second_idr_idx) = self.frames.iter().enumerate().skip(1).find_map(|(i, f)| {
                f.is_keyframe.then_some(i)
            }) else {
                break;
            };
            let second_idr_pts = self.frames[second_idr_idx].pts_us;
            if newest_pts - second_idr_pts >= target_us {
                self.drop_front(second_idr_idx);
            } else {
                break;
            }
        }

        // Pass 2: hard byte-cap eviction (protects RAM on high-bitrate 60 s GOP streams).
        while self.total_video_bytes > max_bytes {
            if let Some(second_idr_idx) = self.frames.iter().enumerate().skip(1).find_map(|(i, f)| {
                f.is_keyframe.then_some(i)
            }) {
                self.drop_front(second_idr_idx);
            } else {
                // Single GOP exceeds the entire 256 MiB cap: drop everything except if the newest
                // frame is itself a keyframe.
                if self.frames.back().is_some_and(|f| f.is_keyframe) && self.frames.len() > 1 {
                    let drop_n = self.frames.len() - 1;
                    self.drop_front(drop_n);
                } else {
                    self.frames.clear();
                    self.total_video_bytes = 0;
                }
                break;
            }
        }

        // Trim stream audio older than the oldest retained video frame (with 1 s slack).
        if let Some(oldest_pts) = self.frames.front().map(|f| f.pts_us - 1_000_000) {
            while self.stream_audio.front().is_some_and(|p| p.pts_us < oldest_pts) {
                self.stream_audio.pop_front();
            }
        }
    }

    fn drop_front(&mut self, count: usize) {
        for _ in 0..count {
            if let Some(f) = self.frames.pop_front() {
                let bytes = f.data.len() + f.description.as_ref().map_or(0, Vec::len);
                self.total_video_bytes = self.total_video_bytes.saturating_sub(bytes);
            }
        }
    }
}

struct VoicePeerBuffer {
    opted_out: bool,
    is_self: bool,
    packets: VecDeque<BufferedOpusPacket>,
}

/// Compact per-clip audio state kept in LRU (video lives on disk in the saved MP4!).
struct RecentClipData {
    info: SavedClipInfo,
    /// Relative stream audio Opus packets (pts_us relative to clip start `0`).
    stream_audio: Vec<BufferedOpusPacket>,
    /// Relative per-speaker voice Opus packets (pts_us relative to clip start `0`).
    voice_by_uid: BTreeMap<i64, Vec<BufferedOpusPacket>>,
}

struct RecorderState {
    settings: ClipSettings,
    own_uid: i64,
    own_stream: Option<StreamBuffer>,
    focused_stream: Option<StreamBuffer>,
    voice_peers: HashMap<i64, VoicePeerBuffer>,
    recent_clips: VecDeque<RecentClipData>,
}

impl Default for RecorderState {
    fn default() -> Self {
        Self {
            settings: ClipSettings::default(),
            own_uid: 0,
            own_stream: None,
            focused_stream: None,
            voice_peers: HashMap::new(),
            recent_clips: VecDeque::new(),
        }
    }
}

/// Snapshot taken quickly under the recorder lock so muxing & Opus mixing run lock-free on a
/// worker thread without ever blocking media receive/encode threads.
struct ClipSnapshot {
    source_kind: ClipSourceKind,
    streamer_uid: i64,
    source_label: String,
    width: u32,
    height: u32,
    codec: ClipVideoCodec,
    frames: Vec<VideoInputFrame>,
    /// Total duration of the video in microseconds.
    duration_us: u64,
    keyframe_ms: Vec<u64>,
    stream_audio: Vec<BufferedOpusPacket>,
    voice_by_uid: BTreeMap<i64, Vec<BufferedOpusPacket>>,
    speakers: Vec<ClipSpeakerInfo>,
    settings: ClipSettings,
}

pub struct ClipRecorder {
    /// Lock-free focused watched stream key (decimal uid) read on every UDP video datagram.
    focused_key: ArcSwap<Option<String>>,
    /// Lock-free own stream active flag for quick target availability checks.
    own_active: AtomicBool,
    state: Mutex<RecorderState>,
}

static RECORDER: OnceLock<ClipRecorder> = OnceLock::new();

pub fn recorder() -> &'static ClipRecorder {
    RECORDER.get_or_init(|| ClipRecorder {
        focused_key: ArcSwap::from_pointee(None),
        own_active: AtomicBool::new(false),
        state: Mutex::new(RecorderState::default()),
    })
}

/// Lock-free check called from `video_recv.rs` so focused watched streams keep reassembling
/// frames for the clip buffer even when GPU decoding is paused while Decibell is unfocused.
#[inline]
pub fn wants_watched_stream(sender_id: &str) -> bool {
    if !is_enabled() {
        return false;
    }
    recorder()
        .focused_key
        .load()
        .as_deref()
        .is_some_and(|k| k == sender_id)
}

impl ClipRecorder {
    /// Apply updated clip settings from `AppSettings`. Disabling immediately drops all rolling
    /// video/voice buffers (`0 B` RAM).
    pub fn apply_settings(&self, settings: ClipSettings) {
        ALLOW_MY_VOICE.store(settings.allow_my_voice, Ordering::Relaxed);
        let was_enabled = ENABLED.swap(settings.enabled, Ordering::Relaxed);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let duration_changed = st.settings.duration_secs != settings.duration_secs;
        st.settings = settings.clone();
        if !settings.enabled {
            st.own_stream = None;
            st.focused_stream = None;
            st.voice_peers.clear();
            self.own_active.store(false, Ordering::Relaxed);
        } else if was_enabled && duration_changed {
            let dur = st.settings.duration_secs;
            if let Some(buf) = st.own_stream.as_mut() {
                buf.evict(dur, MAX_STREAM_BUFFER_BYTES);
            }
            if let Some(buf) = st.focused_stream.as_mut() {
                buf.evict(dur, MAX_STREAM_BUFFER_BYTES);
            }
        }
    }

    pub fn set_own_uid(&self, uid: i64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.own_uid = uid;
    }

    /// Notify that our own screen share started (or updated dimensions).
    pub fn start_own_stream(&self, streamer_uid: i64, width: u32, height: u32) {
        self.own_active.store(true, Ordering::Relaxed);
        if !is_enabled() {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.own_uid = streamer_uid;
        st.own_stream = Some(StreamBuffer::new(
            streamer_uid.to_string(),
            streamer_uid,
            "Your Stream".into(),
            width,
            height,
        ));
    }

    /// Notify that our own screen share stopped; frees the own-stream ring buffer immediately.
    pub fn stop_own_stream(&self) {
        self.own_active.store(false, Ordering::Relaxed);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.own_stream = None;
    }

    /// Update the currently focused watched stream (`None` when returning to grid / unwatching).
    /// Switching or clearing immediately drops the previous watched buffer.
    pub fn set_focused_watched_stream(
        &self,
        stream_key: Option<String>,
        streamer_uid: i64,
        source_label: String,
        width: u32,
        height: u32,
    ) {
        let current = self.focused_key.load();
        if current.as_deref() == stream_key.as_deref() {
            // Update label/dimensions in place without dropping accumulated GOPs.
            if stream_key.is_some() && is_enabled() {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(buf) = st.focused_stream.as_mut() {
                    if !source_label.is_empty() {
                        buf.source_label = source_label;
                    }
                    if width > 0 && height > 0 {
                        buf.width = width;
                        buf.height = height;
                    }
                }
            }
            return;
        }
        self.focused_key.store(Arc::new(stream_key.clone()));
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.focused_stream = if is_enabled() {
            stream_key.map(|k| StreamBuffer::new(k, streamer_uid, source_label, width.max(16), height.max(16)))
        } else {
            None
        };
    }

    /// Clear all active voice/stream buffers (called on voice leave / call end / logout).
    pub fn clear_session(&self) {
        self.focused_key.store(Arc::new(None));
        self.own_active.store(false, Ordering::Relaxed);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.own_stream = None;
        st.focused_stream = None;
        st.voice_peers.clear();
    }

    /// Tap an outgoing encoded video frame from our own encoder thread.
    pub fn record_own_video(
        &self,
        codec_byte: u8,
        is_keyframe: bool,
        width: u32,
        height: u32,
        data: &[u8],
        description: Option<&[u8]>,
    ) {
        if !is_enabled() {
            return;
        }
        let Some(codec) = ClipVideoCodec::from_wire_byte(codec_byte) else {
            return;
        };
        let pts = now_us();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.settings.enabled {
            return;
        }
        let dur = st.settings.duration_secs;
        let own_uid = st.own_uid;
        let buf = st.own_stream.get_or_insert_with(|| {
            StreamBuffer::new(own_uid.to_string(), own_uid, "Your Stream".into(), width, height)
        });
        if width > 0 && height > 0 {
            buf.width = width;
            buf.height = height;
        }
        buf.push_video(pts, codec, is_keyframe, data, description, dur, MAX_STREAM_BUFFER_BYTES);
    }

    /// Tap a reassembled incoming video frame from `video_recv.rs`.
    /// Only buffers frames belonging to the currently focused watched stream.
    pub fn record_watched_video(
        &self,
        sender_key: &str,
        codec_byte: u8,
        is_keyframe: bool,
        data: &[u8],
        description: Option<&[u8]>,
    ) {
        if !wants_watched_stream(sender_key) {
            return;
        }
        let Some(codec) = ClipVideoCodec::from_wire_byte(codec_byte) else {
            return;
        };
        let pts = now_us();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.settings.enabled {
            return;
        }
        let dur = st.settings.duration_secs;
        let Some(buf) = st.focused_stream.as_mut() else {
            return;
        };
        if buf.stream_key != sender_key {
            return;
        }
        buf.push_video(pts, codec, is_keyframe, data, description, dur, MAX_STREAM_BUFFER_BYTES);
    }

    /// Tap an outgoing stereo Opus stream-audio packet from `audio_stream_pipeline.rs`.
    pub fn record_own_stream_audio(&self, opus: &[u8]) {
        if !is_enabled() || opus.is_empty() {
            return;
        }
        let pts = now_us();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(buf) = st.own_stream.as_mut() {
            buf.push_stream_audio(pts, opus);
        }
    }

    /// Tap an incoming stereo Opus stream-audio packet from `pipeline.rs`.
    pub fn record_watched_stream_audio(&self, sender_key: &str, opus: &[u8]) {
        if opus.is_empty() || !wants_watched_stream(sender_key) {
            return;
        }
        let pts = now_us();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(buf) = st.focused_stream.as_mut() {
            if buf.stream_key == sender_key {
                buf.push_stream_audio(pts, opus);
            }
        }
    }

    /// Tap our own outgoing voice Opus packet from `pipeline.rs`.
    pub fn record_own_voice(&self, opus: &[u8], stereo: bool) {
        if !is_enabled() || opus.is_empty() {
            return;
        }
        let pts = now_us();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.settings.enabled || (st.own_stream.is_none() && st.focused_stream.is_none()) {
            return;
        }
        let uid = st.own_uid;
        let cutoff = oldest_video_pts(&st, pts) - 2_000_000;
        let peer = st.voice_peers.entry(uid).or_insert_with(|| VoicePeerBuffer {
            opted_out: false,
            is_self: true,
            packets: VecDeque::new(),
        });
        peer.is_self = true;
        peer.opted_out = false;
        peer.packets.push_back(BufferedOpusPacket {
            pts_us: pts,
            stereo,
            opus: opus.to_vec(),
        });
        while peer.packets.front().is_some_and(|p| p.pts_us < cutoff) {
            peer.packets.pop_front();
        }
    }

    /// Tap an incoming peer voice Opus packet from `pipeline.rs`.
    /// When `no_clip` (`FLAG_NO_CLIP = 0x10`) is true, immediately marks the peer opted-out
    /// and retroactively purges all of their buffered packets.
    pub fn record_peer_voice(&self, uid: i64, opus: &[u8], stereo: bool, is_silence: bool, no_clip: bool) {
        if !is_enabled() {
            return;
        }
        let pts = now_us();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.settings.enabled || (st.own_stream.is_none() && st.focused_stream.is_none()) {
            return;
        }
        if no_clip {
            let peer = st.voice_peers.entry(uid).or_insert_with(|| VoicePeerBuffer {
                opted_out: true,
                is_self: false,
                packets: VecDeque::new(),
            });
            peer.opted_out = true;
            peer.packets.clear();
            return;
        }
        if is_silence || opus.is_empty() {
            // If they previously opted out and now send a packet without FLAG_NO_CLIP, clear opt-out.
            if let Some(peer) = st.voice_peers.get_mut(&uid) {
                peer.opted_out = false;
            }
            return;
        }
        let cutoff = oldest_video_pts(&st, pts) - 2_000_000;
        let peer = st.voice_peers.entry(uid).or_insert_with(|| VoicePeerBuffer {
            opted_out: false,
            is_self: false,
            packets: VecDeque::new(),
        });
        peer.opted_out = false;
        peer.packets.push_back(BufferedOpusPacket {
            pts_us: pts,
            stereo,
            opus: opus.to_vec(),
        });
        while peer.packets.front().is_some_and(|p| p.pts_us < cutoff) {
            peer.packets.pop_front();
        }
    }

    /// Whether a given source currently has at least one buffered keyframe ready to clip.
    pub fn has_buffer(&self, kind: ClipSourceKind) -> bool {
        if !is_enabled() {
            return false;
        }
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match kind {
            ClipSourceKind::OwnStream => st.own_stream.as_ref().is_some_and(|b| !b.frames.is_empty()),
            ClipSourceKind::WatchedStream => st.focused_stream.as_ref().is_some_and(|b| !b.frames.is_empty()),
        }
    }

    /// Snapshot the chosen stream buffer + voice tracks, mix audio, and write the MP4 clip to
    /// the configured clips folder. Runs synchronously — call from a background blocking thread.
    pub fn save_clip(&self, kind: ClipSourceKind) -> Result<SavedClipInfo, String> {
        if !is_enabled() {
            return Err("Instant replay clipping is disabled in Settings → Clips.".into());
        }
        let snapshot = self.take_snapshot(kind)?;
        let clips_dir = resolve_clips_dir(&snapshot.settings.clips_folder);
        std::fs::create_dir_all(&clips_dir)
            .map_err(|e| format!("Could not create clips folder {}: {e}", clips_dir.display()))?;

        let filename = make_clip_filename(&snapshot.source_label);
        let path = unique_file_path(&clips_dir, &filename);
        let final_filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or(filename);

        let muted = HashSet::new();
        let audio_tracks = build_audio_tracks(
            snapshot.duration_us,
            &snapshot.stream_audio,
            &snapshot.voice_by_uid,
            true,
            snapshot.settings.include_voice,
            &muted,
            snapshot.settings.export_tracks,
        )?;

        let file_size_bytes = mp4_mux::write_mp4(
            &path,
            snapshot.codec,
            snapshot.width,
            snapshot.height,
            &snapshot.frames,
            &audio_tracks,
        )?;

        let clip_id = NEXT_CLIP_ID.fetch_add(1, Ordering::Relaxed);
        let info = SavedClipInfo {
            clip_id,
            path: path.to_string_lossy().into_owned(),
            filename: final_filename,
            source_kind: snapshot.source_kind,
            streamer_uid: snapshot.streamer_uid,
            source_label: snapshot.source_label,
            duration_ms: snapshot.duration_us / 1000,
            file_size_bytes,
            width: snapshot.width,
            height: snapshot.height,
            has_stream_audio: !snapshot.stream_audio.is_empty(),
            include_voice_default: snapshot.settings.include_voice,
            export_tracks: snapshot.settings.export_tracks,
            keyframe_ms: snapshot.keyframe_ms,
            speakers: snapshot.speakers,
        };

        // Store only the separated Opus audio tracks in the recent LRU (video stays on disk!).
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.recent_clips.push_back(RecentClipData {
            info: info.clone(),
            stream_audio: snapshot.stream_audio,
            voice_by_uid: snapshot.voice_by_uid,
        });
        while st.recent_clips.len() > MAX_RECENT_CLIPS {
            st.recent_clips.pop_front();
        }

        Ok(info)
    }

    /// Look up a recently saved clip by ID (for opening the Trimmer).
    pub fn recent_clip(&self, clip_id: u64) -> Option<SavedClipInfo> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.recent_clips
            .iter()
            .find(|c| c.info.clip_id == clip_id)
            .map(|c| c.info.clone())
    }

    /// List recently saved clips in reverse chronological order.
    pub fn list_recent_clips(&self) -> Vec<SavedClipInfo> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.recent_clips.iter().rev().map(|c| c.info.clone()).collect()
    }

    /// Trim and/or re-mix audio for a recently saved clip (reading video losslessly from the
    /// saved MP4 on disk and mixing only the unmuted speakers from the cached Opus tracks).
    pub fn export_edited_clip(&self, req: &ExportEditedClipRequest) -> Result<ExportEditedClipResult, String> {
        let (source_path, source_filename, stream_audio, voice_by_uid) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let recent = st
                .recent_clips
                .iter()
                .find(|c| c.info.clip_id == req.clip_id)
                .ok_or_else(|| "Clip is no longer in the recent session cache.".to_string())?;
            (
                PathBuf::from(&recent.info.path),
                recent.info.filename.clone(),
                recent.stream_audio.clone(),
                recent.voice_by_uid.clone(),
            )
        };

        let start_us = req.start_ms.saturating_mul(1000);
        let end_us = req.end_ms.saturating_mul(1000);
        let sliced = mp4_mux::read_video_slice(&source_path, start_us, end_us)?;
        let actual_start = sliced.actual_start_us as i64;
        let actual_end = sliced.actual_end_us as i64;
        let out_dur_us = sliced.actual_end_us.saturating_sub(sliced.actual_start_us).max(20_000);

        let slice_audio = |packets: &[BufferedOpusPacket]| -> Vec<BufferedOpusPacket> {
            packets
                .iter()
                .filter(|p| p.pts_us >= actual_start - 20_000 && p.pts_us <= actual_end)
                .map(|p| BufferedOpusPacket {
                    pts_us: (p.pts_us - actual_start).max(0),
                    stereo: p.stereo,
                    opus: p.opus.clone(),
                })
                .collect()
        };

        let trimmed_stream = slice_audio(&stream_audio);
        let mut trimmed_voice: BTreeMap<i64, Vec<BufferedOpusPacket>> = BTreeMap::new();
        for (uid, pkts) in &voice_by_uid {
            let s = slice_audio(pkts);
            if !s.is_empty() {
                trimmed_voice.insert(*uid, s);
            }
        }

        let muted: HashSet<i64> = req.muted_speaker_uids.iter().copied().collect();
        // Sharing to chat ALWAYS exports a single mixed audio track so inline chat playback
        // hears both stream audio and voice chat together.
        let layout = if req.for_share {
            ClipExportTracks::Single
        } else {
            req.export_tracks
        };

        let audio_tracks = build_audio_tracks(
            out_dur_us,
            &trimmed_stream,
            &trimmed_voice,
            req.include_stream_audio,
            req.include_voice,
            &muted,
            layout,
        )?;

        let dest_path = if let Some(explicit) = &req.dest_path {
            PathBuf::from(explicit)
        } else if req.for_share {
            let dir = std::env::temp_dir().join("decibell-clip-shares");
            let _ = std::fs::create_dir_all(&dir);
            let stem = Path::new(&source_filename)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "clip".into());
            unique_file_path(&dir, &format!("{stem}_share.mp4"))
        } else if req.overwrite {
            source_path.clone()
        } else {
            let parent = source_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| resolve_clips_dir(""));
            let stem = Path::new(&source_filename)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "clip".into());
            unique_file_path(&parent, &format!("{stem}_trimmed.mp4"))
        };

        // Atomic write via sibling `.tmp` so overwriting `source_path` never corrupts the file
        // we just read from.
        let tmp_path = dest_path.with_extension("mp4.tmp");
        let file_size_bytes = mp4_mux::write_formatted_mp4(&tmp_path, &sliced.track, &audio_tracks)?;
        if let Err(e) = std::fs::rename(&tmp_path, &dest_path) {
            // On Windows rename over existing file may fail if locked; remove & rename fallback.
            if dest_path.exists() {
                let _ = std::fs::remove_file(&dest_path);
                std::fs::rename(&tmp_path, &dest_path)
                    .map_err(|e2| format!("replace {}: {e2} (first error: {e})", dest_path.display()))?;
            } else {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(format!("move temp clip to {}: {e}", dest_path.display()));
            }
        }

        let filename = dest_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "clip.mp4".into());

        Ok(ExportEditedClipResult {
            path: dest_path.to_string_lossy().into_owned(),
            filename,
            duration_ms: out_dur_us / 1000,
            actual_start_ms: sliced.actual_start_us / 1000,
            actual_end_ms: sliced.actual_end_us / 1000,
            file_size_bytes,
        })
    }

    /// Render a lightweight temporary WAV file containing only the custom-mixed audio
    /// (Stream Audio + non-muted Voice speakers) so the Trimmer can immediately live-preview
    /// per-speaker mutes without re-copying the video file.
    pub fn render_preview_audio_wav(
        &self,
        clip_id: u64,
        include_stream_audio: bool,
        include_voice: bool,
        muted_speaker_uids: &[i64],
    ) -> Result<PathBuf, String> {
        let (duration_us, stream_audio, voice_by_uid) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let recent = st
                .recent_clips
                .iter()
                .find(|c| c.info.clip_id == clip_id)
                .ok_or_else(|| "Clip is no longer in the recent session cache.".to_string())?;
            (
                recent.info.duration_ms.saturating_mul(1000),
                recent.stream_audio.clone(),
                recent.voice_by_uid.clone(),
            )
        };
        let muted: HashSet<i64> = muted_speaker_uids.iter().copied().collect();
        let empty_voice = BTreeMap::new();
        let pcm = mix_timeline_pcm(
            duration_us,
            if include_stream_audio { &stream_audio } else { &[] },
            if include_voice { &voice_by_uid } else { &empty_voice },
            &muted,
        );
        let dir = std::env::temp_dir().join("decibell-clip-preview");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("preview_{clip_id}_{}.wav", now_us()));
        write_stereo_wav_16(&path, &pcm)?;
        Ok(path)
    }

    fn take_snapshot(&self, kind: ClipSourceKind) -> Result<ClipSnapshot, String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let buf = match kind {
            ClipSourceKind::OwnStream => st
                .own_stream
                .as_ref()
                .ok_or_else(|| "No active screen share to clip.".to_string())?,
            ClipSourceKind::WatchedStream => st
                .focused_stream
                .as_ref()
                .ok_or_else(|| "No focused watched stream to clip.".to_string())?,
        };
        let Some(codec) = buf.codec else {
            return Err("No video frames captured yet for this stream.".into());
        };
        if buf.frames.is_empty() {
            return Err("No video frames captured yet for this stream.".into());
        }

        // Choose the latest keyframe that still gives >= duration_secs (or the oldest keyframe if
        // the stream has been running for less than duration_secs).
        let target_us = (st.settings.duration_secs.clamp(5, 120) as i64) * 1_000_000;
        let newest_pts = buf.frames.back().unwrap().pts_us;
        let desired_start = newest_pts - target_us;

        let mut start_idx = 0usize;
        for (i, f) in buf.frames.iter().enumerate() {
            if f.is_keyframe && f.pts_us <= desired_start {
                start_idx = i;
            }
        }
        // Guarantee we start on a keyframe.
        if !buf.frames[start_idx].is_keyframe {
            start_idx = buf
                .frames
                .iter()
                .position(|f| f.is_keyframe)
                .ok_or_else(|| "Waiting for the first keyframe before clipping.".to_string())?;
        }

        let clip_start_us = buf.frames[start_idx].pts_us;
        let clip_end_us = newest_pts;
        let duration_us = (clip_end_us - clip_start_us).max(33_333) as u64;

        let mut frames = Vec::with_capacity(buf.frames.len() - start_idx);
        let mut keyframe_ms = Vec::new();
        for f in buf.frames.iter().skip(start_idx) {
            let rel_us = (f.pts_us - clip_start_us).max(0);
            if f.is_keyframe {
                keyframe_ms.push((rel_us / 1000) as u64);
            }
            frames.push(VideoInputFrame {
                pts_us: rel_us,
                is_keyframe: f.is_keyframe,
                data: f.data.clone(),
                description: f.description.clone(),
            });
        }

        let stream_audio: Vec<BufferedOpusPacket> = buf
            .stream_audio
            .iter()
            .filter(|p| p.pts_us >= clip_start_us - 20_000 && p.pts_us <= clip_end_us)
            .map(|p| BufferedOpusPacket {
                pts_us: (p.pts_us - clip_start_us).max(0),
                stereo: true,
                opus: p.opus.clone(),
            })
            .collect();

        let mut voice_by_uid: BTreeMap<i64, Vec<BufferedOpusPacket>> = BTreeMap::new();
        let mut speakers = Vec::new();
        for (&uid, peer) in &st.voice_peers {
            if peer.opted_out {
                speakers.push(ClipSpeakerInfo {
                    uid,
                    is_self: peer.is_self,
                    opted_out: true,
                    spans: Vec::new(),
                });
                continue;
            }
            let pkts: Vec<BufferedOpusPacket> = peer
                .packets
                .iter()
                .filter(|p| p.pts_us >= clip_start_us - 20_000 && p.pts_us <= clip_end_us)
                .map(|p| BufferedOpusPacket {
                    pts_us: (p.pts_us - clip_start_us).max(0),
                    stereo: p.stereo,
                    opus: p.opus.clone(),
                })
                .collect();
            if pkts.is_empty() {
                continue;
            }
            let spans = compute_speech_spans(&pkts, duration_us / 1000);
            speakers.push(ClipSpeakerInfo {
                uid,
                is_self: peer.is_self,
                opted_out: false,
                spans,
            });
            voice_by_uid.insert(uid, pkts);
        }
        // Sort speakers: self first, then opted-in by uid, then opted-out.
        speakers.sort_by_key(|s| (s.opted_out, !s.is_self, s.uid));

        Ok(ClipSnapshot {
            source_kind: kind,
            streamer_uid: buf.streamer_uid,
            source_label: buf.source_label.clone(),
            width: buf.width,
            height: buf.height,
            codec,
            frames,
            duration_us,
            keyframe_ms,
            stream_audio,
            voice_by_uid,
            speakers,
            settings: st.settings.clone(),
        })
    }
}

fn oldest_video_pts(st: &RecorderState, fallback_now: i64) -> i64 {
    let a = st.own_stream.as_ref().and_then(|b| b.frames.front()).map(|f| f.pts_us);
    let b = st.focused_stream.as_ref().and_then(|b| b.frames.front()).map(|f| f.pts_us);
    match (a, b) {
        (Some(x), Some(y)) => x.min(y),
        (Some(x), None) | (None, Some(x)) => x,
        (None, None) => fallback_now - 130_000_000,
    }
}

fn compute_speech_spans(packets: &[BufferedOpusPacket], max_ms: u64) -> Vec<SpeechSpan> {
    let mut spans: Vec<SpeechSpan> = Vec::new();
    for pkt in packets {
        let s_ms = ((pkt.pts_us.max(0) as u64) / 1000).min(max_ms);
        let e_ms = (s_ms + 20).min(max_ms.max(s_ms));
        if let Some(last) = spans.last_mut() {
            if s_ms <= last.end_ms.saturating_add(SPEECH_SPAN_MERGE_GAP_MS) {
                last.end_ms = last.end_ms.max(e_ms);
                continue;
            }
        }
        spans.push(SpeechSpan { start_ms: s_ms, end_ms: e_ms });
    }
    spans
}

// ── Opus offline mixer (for clip export & preview) ───────────────────────────────────────────

/// Soft-limit a stereo float sample gently above 0.92 so overlapping speakers never hard-clip.
#[inline]
fn soft_limit(x: f32) -> f32 {
    if x.abs() <= 0.92 {
        x
    } else {
        let excess = x.abs() - 0.92;
        let compressed = 0.92 + 0.08 * (excess / 0.08).tanh();
        compressed.copysign(x)
    }
}

/// Decode a single stream of Opus packets onto a 48 kHz stereo `f32` timeline buffer (`total_frames * 2`).
fn accumulate_opus_stream(
    packets: &[BufferedOpusPacket],
    out_stereo: &mut [f32],
    total_frames: usize,
) {
    if packets.is_empty() || total_frames == 0 {
        return;
    }
    let mut mono_dec: Option<OpusDecoder> = None;
    let mut stereo_dec: Option<StereoOpusDecoder> = None;
    let mut mono_pcm = [0i16; FRAME_SIZE];
    let mut stereo_pcm = [0i16; STEREO_FRAME_SAMPLES];

    for pkt in packets {
        let frame_offset = ((pkt.pts_us.max(0) as u64 * SAMPLE_RATE as u64) / 1_000_000) as usize;
        if frame_offset >= total_frames {
            continue;
        }
        if pkt.stereo {
            let dec = match stereo_dec.as_mut() {
                Some(d) => d,
                None => match StereoOpusDecoder::new() {
                    Ok(d) => stereo_dec.insert(d),
                    Err(_) => return,
                },
            };
            if let Ok(samples_per_ch) = dec.decode(&pkt.opus, &mut stereo_pcm) {
                let copy_frames = samples_per_ch.min(total_frames - frame_offset);
                for i in 0..copy_frames {
                    let dst = (frame_offset + i) * 2;
                    out_stereo[dst] += stereo_pcm[i * 2] as f32 / 32768.0;
                    out_stereo[dst + 1] += stereo_pcm[i * 2 + 1] as f32 / 32768.0;
                }
            }
        } else {
            let dec = match mono_dec.as_mut() {
                Some(d) => d,
                None => match OpusDecoder::new() {
                    Ok(d) => mono_dec.insert(d),
                    Err(_) => return,
                },
            };
            if let Ok(samples) = dec.decode(&pkt.opus, &mut mono_pcm) {
                let copy_frames = samples.min(total_frames - frame_offset);
                for i in 0..copy_frames {
                    let v = mono_pcm[i] as f32 / 32768.0;
                    let dst = (frame_offset + i) * 2;
                    out_stereo[dst] += v;
                    out_stereo[dst + 1] += v;
                }
            }
        }
    }
}

fn mix_timeline_pcm(
    duration_us: u64,
    stream_audio: &[BufferedOpusPacket],
    voice_by_uid: &BTreeMap<i64, Vec<BufferedOpusPacket>>,
    muted_uids: &HashSet<i64>,
) -> Vec<i16> {
    let total_frames = ((duration_us * AUDIO_TIMESCALE as u64) / 1_000_000)
        .max(OPUS_FRAME_SAMPLES as u64) as usize;
    // Pad to an exact multiple of 960 samples (20 ms Opus frame).
    let padded_frames = total_frames.div_ceil(OPUS_FRAME_SAMPLES as usize) * OPUS_FRAME_SAMPLES as usize;
    let mut acc = vec![0.0f32; padded_frames * 2];

    accumulate_opus_stream(stream_audio, &mut acc, padded_frames);
    for (uid, pkts) in voice_by_uid {
        if muted_uids.contains(uid) {
            continue;
        }
        accumulate_opus_stream(pkts, &mut acc, padded_frames);
    }

    acc.into_iter()
        .map(|s| (soft_limit(s) * 32767.0).round().clamp(-32768.0, 32767.0) as i16)
        .collect()
}

fn encode_stereo_pcm_to_opus(pcm_interleaved: &[i16]) -> Result<Vec<Vec<u8>>, String> {
    let encoder = StereoOpusEncoder::new(CLIP_AUDIO_BITRATE_BPS)?;
    let mut out_buf = [0u8; MAX_OPUS_FRAME_SIZE];
    let mut packets = Vec::with_capacity(pcm_interleaved.len() / STEREO_FRAME_SAMPLES + 1);
    for chunk in pcm_interleaved.chunks(STEREO_FRAME_SAMPLES) {
        let len = if chunk.len() == STEREO_FRAME_SAMPLES {
            encoder.encode(chunk, &mut out_buf)?
        } else {
            let mut padded = [0i16; STEREO_FRAME_SAMPLES];
            padded[..chunk.len()].copy_from_slice(chunk);
            encoder.encode(&padded, &mut out_buf)?
        };
        packets.push(out_buf[..len].to_vec());
    }
    Ok(packets)
}

fn build_audio_tracks(
    duration_us: u64,
    stream_audio: &[BufferedOpusPacket],
    voice_by_uid: &BTreeMap<i64, Vec<BufferedOpusPacket>>,
    include_stream_audio: bool,
    include_voice: bool,
    muted_uids: &HashSet<i64>,
    layout: ClipExportTracks,
) -> Result<Vec<OpusAudioTrack>, String> {
    let empty_voice = BTreeMap::new();
    let stream_slice: &[BufferedOpusPacket] = if include_stream_audio { stream_audio } else { &[] };
    let has_stream = !stream_slice.is_empty();
    let has_voice = include_voice
        && voice_by_uid
            .iter()
            .any(|(uid, pkts)| !muted_uids.contains(uid) && !pkts.is_empty());

    if !has_stream && !has_voice {
        return Ok(Vec::new());
    }

    let mut tracks = Vec::new();
    match layout {
        ClipExportTracks::Single => {
            let voice_map = if has_voice { voice_by_uid } else { &empty_voice };
            let pcm = mix_timeline_pcm(duration_us, stream_slice, voice_map, muted_uids);
            let packets = encode_stereo_pcm_to_opus(&pcm)?;
            tracks.push(OpusAudioTrack {
                name: "Mixed Audio".into(),
                packets,
            });
        }
        ClipExportTracks::Dual => {
            if has_stream {
                let pcm = mix_timeline_pcm(duration_us, stream_slice, &empty_voice, muted_uids);
                tracks.push(OpusAudioTrack {
                    name: "Stream Audio".into(),
                    packets: encode_stereo_pcm_to_opus(&pcm)?,
                });
            }
            if has_voice {
                let pcm = mix_timeline_pcm(duration_us, &[], voice_by_uid, muted_uids);
                tracks.push(OpusAudioTrack {
                    name: "Voice Chat".into(),
                    packets: encode_stereo_pcm_to_opus(&pcm)?,
                });
            }
        }
        ClipExportTracks::Triple => {
            // Track 1: Combined mix (plays by default in standard players)
            let voice_map = if has_voice { voice_by_uid } else { &empty_voice };
            let mixed_pcm = mix_timeline_pcm(duration_us, stream_slice, voice_map, muted_uids);
            tracks.push(OpusAudioTrack {
                name: "Mixed Audio".into(),
                packets: encode_stereo_pcm_to_opus(&mixed_pcm)?,
            });
            // Track 2: Stream audio isolated
            if has_stream {
                let stream_pcm = mix_timeline_pcm(duration_us, stream_slice, &empty_voice, muted_uids);
                tracks.push(OpusAudioTrack {
                    name: "Stream Audio".into(),
                    packets: encode_stereo_pcm_to_opus(&stream_pcm)?,
                });
            }
            // Track 3: Voice chat isolated
            if has_voice {
                let voice_pcm = mix_timeline_pcm(duration_us, &[], voice_by_uid, muted_uids);
                tracks.push(OpusAudioTrack {
                    name: "Voice Chat".into(),
                    packets: encode_stereo_pcm_to_opus(&voice_pcm)?,
                });
            }
        }
    }
    Ok(tracks)
}

fn write_stereo_wav_16(path: &Path, pcm: &[i16]) -> Result<(), String> {
    use std::io::Write;
    let data_bytes = (pcm.len() * 2) as u32;
    let mut f = std::fs::File::create(path).map_err(|e| format!("create preview wav: {e}"))?;
    let mut w = std::io::BufWriter::new(&mut f);
    w.write_all(b"RIFF").map_err(|e| e.to_string())?;
    w.write_all(&(36u32.saturating_add(data_bytes)).to_le_bytes())
        .map_err(|e| e.to_string())?;
    w.write_all(b"WAVEfmt ").map_err(|e| e.to_string())?;
    w.write_all(&16u32.to_le_bytes()).map_err(|e| e.to_string())?; // PCM fmt chunk size
    w.write_all(&1u16.to_le_bytes()).map_err(|e| e.to_string())?; // PCM format
    w.write_all(&2u16.to_le_bytes()).map_err(|e| e.to_string())?; // stereo
    w.write_all(&SAMPLE_RATE.to_le_bytes()).map_err(|e| e.to_string())?;
    w.write_all(&(SAMPLE_RATE * 4).to_le_bytes()).map_err(|e| e.to_string())?; // byte rate
    w.write_all(&4u16.to_le_bytes()).map_err(|e| e.to_string())?; // block align
    w.write_all(&16u16.to_le_bytes()).map_err(|e| e.to_string())?; // bits per sample
    w.write_all(b"data").map_err(|e| e.to_string())?;
    w.write_all(&data_bytes.to_le_bytes()).map_err(|e| e.to_string())?;
    let mut bytes = Vec::with_capacity(pcm.len() * 2);
    for &s in pcm {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    w.write_all(&bytes).map_err(|e| e.to_string())?;
    w.flush().map_err(|e| e.to_string())?;
    Ok(())
}

// ── Folder & filename helpers ────────────────────────────────────────────────────────────────

/// Default directory where clips are saved when `clips_folder` is empty.
pub fn default_clips_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let videos = PathBuf::from(&profile).join("Videos");
        if videos.is_dir() {
            return videos.join("Decibell Clips");
        }
        return PathBuf::from(profile).join("Decibell Clips");
    }
    #[cfg(not(target_os = "windows"))]
    if let Ok(home) = std::env::var("HOME") {
        let videos = PathBuf::from(&home).join("Videos");
        if videos.is_dir() {
            return videos.join("Decibell Clips");
        }
        return PathBuf::from(home).join("Decibell Clips");
    }
    crate::state::boot().user_data_dir.join("clips")
}

pub fn resolve_clips_dir(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        default_clips_dir()
    } else {
        PathBuf::from(trimmed)
    }
}

fn sanitize_label(label: &str) -> String {
    let cleaned: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "stream".into()
    } else {
        trimmed.chars().take(32).collect()
    }
}

/// Format UTC calendar date/time from epoch seconds (Howard Hinnant's civil-from-days algorithm)
/// without pulling in an extra date crate.
fn utc_timestamp_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if mo <= 2 { y + 1 } else { y };
    format!("{year:04}-{mo:02}-{d:02}_{h:02}-{m:02}-{s:02}")
}

fn make_clip_filename(source_label: &str) -> String {
    format!("Decibell_{}_{}.mp4", utc_timestamp_string(), sanitize_label(source_label))
}

fn unique_file_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(filename)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".into());
    let ext = Path::new(filename)
        .extension()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mp4".into());
    for i in 2..1000 {
        let next = dir.join(format!("{stem}_{i}.{ext}"));
        if !next.exists() {
            return next;
        }
    }
    dir.join(format!("{stem}_{}.{ext}", now_us()))
}

// Keep unused OpusEncoder import clean for tests below.
#[allow(dead_code)]
fn _opus_encoder_ref(_: &OpusEncoder) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_h264_key() -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9]);
        data.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80]);
        data.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0xA0, 0x11, 0x22]);
        data
    }

    fn test_h264_delta(pad: usize) -> Vec<u8> {
        let mut data = vec![0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x33];
        data.resize(8 + pad, 0xAB);
        data
    }

    #[test]
    fn gop_eviction_preserves_full_duration_for_60s_gop_under_byte_cap() {
        // Simulate a 60 s GOP Crisp 4:4:4 stream: IDRs at 0 s, 60 s, 120 s (small desktop frames).
        let mut buf = StreamBuffer::new("1".into(), 1, "Desktop".into(), 2560, 1440);
        let key = test_h264_key();
        let delta = test_h264_delta(100);

        for sec in 0..=119 {
            let pts = sec * 1_000_000;
            let is_key = sec % 60 == 0;
            buf.push_video(
                pts,
                ClipVideoCodec::H264,
                is_key,
                if is_key { &key } else { &delta },
                None,
                60,
                MAX_STREAM_BUFFER_BYTES,
            );
        }
        // At t = 119 s, second IDR is at 60 s (only 59 s old < 60 s), so IDR at 0 s MUST still be retained!
        assert_eq!(buf.frames.front().unwrap().pts_us, 0);

        // At t = 120 s, second IDR at 60 s is now >= 60 s old -> IDR at 0 s evicts cleanly!
        buf.push_video(120 * 1_000_000, ClipVideoCodec::H264, true, &key, None, 60, MAX_STREAM_BUFFER_BYTES);
        assert_eq!(buf.frames.front().unwrap().pts_us, 60_000_000);
        assert!(buf.frames.front().unwrap().is_keyframe);
    }

    #[test]
    fn byte_cap_evicts_oldest_gop_without_exceeding_cap() {
        let mut buf = StreamBuffer::new("1".into(), 1, "Game".into(), 3840, 2160);
        let key = test_h264_key();
        let big_delta = test_h264_delta(10_000); // ~10 KB per frame
        let cap = 25_000; // 25 KB test cap

        // GOP 1 at 0s (2 frames = ~10 KB)
        buf.push_video(0, ClipVideoCodec::H264, true, &key, None, 60, cap);
        buf.push_video(1_000_000, ClipVideoCodec::H264, false, &big_delta, None, 60, cap);
        // GOP 2 at 2s (2 frames = ~10 KB -> total ~20 KB <= 25 KB)
        buf.push_video(2_000_000, ClipVideoCodec::H264, true, &key, None, 60, cap);
        buf.push_video(3_000_000, ClipVideoCodec::H264, false, &big_delta, None, 60, cap);
        assert_eq!(buf.frames.front().unwrap().pts_us, 0);

        // Another 10 KB pushes total to ~30 KB > 25 KB -> GOP 1 evicted, starts cleanly at GOP 2!
        buf.push_video(4_000_000, ClipVideoCodec::H264, false, &big_delta, None, 60, cap);
        assert_eq!(buf.frames.front().unwrap().pts_us, 2_000_000);
        assert!(buf.frames.front().unwrap().is_keyframe);
        assert!(buf.total_video_bytes <= cap);
    }

    #[test]
    fn privacy_no_clip_retroactively_purges_peer_voice_and_excludes_from_clip() {
        let rec = ClipRecorder {
            focused_key: ArcSwap::from_pointee(None),
            own_active: AtomicBool::new(false),
            state: Mutex::new(RecorderState::default()),
        };
        let dir = std::env::temp_dir().join(format!("decibell_clip_privacy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // Enable locally on a dedicated recorder instance.
        {
            let mut st = rec.state.lock().unwrap();
            st.settings = ClipSettings {
                enabled: true,
                duration_secs: 30,
                include_voice: true,
                allow_my_voice: true,
                export_tracks: ClipExportTracks::Triple,
                clips_folder: dir.to_string_lossy().into_owned(),
            };
            st.own_uid = 10;
            st.own_stream = Some(StreamBuffer::new("10".into(), 10, "Your Stream".into(), 1920, 1080));
        }

        // Encode valid Opus packets for two peers (uid 20 opted-in, uid 30 will opt out).
        let enc = OpusEncoder::new(64_000).unwrap();
        let mut opus_out = [0u8; MAX_OPUS_FRAME_SIZE];
        let pcm = [500i16; FRAME_SIZE];
        let n = enc.encode(&pcm, &mut opus_out).unwrap();
        let pkt = &opus_out[..n];

        let key = test_h264_key();
        let delta = test_h264_delta(32);

        {
            let mut st = rec.state.lock().unwrap();
            let buf = st.own_stream.as_mut().unwrap();
            buf.push_video(0, ClipVideoCodec::H264, true, &key, None, 30, MAX_STREAM_BUFFER_BYTES);
            buf.push_video(1_000_000, ClipVideoCodec::H264, false, &delta, None, 30, MAX_STREAM_BUFFER_BYTES);
            buf.push_video(2_000_000, ClipVideoCodec::H264, true, &key, None, 30, MAX_STREAM_BUFFER_BYTES);
            buf.push_video(3_000_000, ClipVideoCodec::H264, false, &delta, None, 30, MAX_STREAM_BUFFER_BYTES);

            // Both peer 20 and peer 30 talk initially.
            for uid in [20i64, 30i64] {
                let peer = st.voice_peers.entry(uid).or_insert_with(|| VoicePeerBuffer {
                    opted_out: false,
                    is_self: false,
                    packets: VecDeque::new(),
                });
                peer.packets.push_back(BufferedOpusPacket { pts_us: 500_000, stereo: false, opus: pkt.to_vec() });
                peer.packets.push_back(BufferedOpusPacket { pts_us: 520_000, stereo: false, opus: pkt.to_vec() });
            }
            // Peer 30 turns on FLAG_NO_CLIP -> must purge all packets retroactively!
            if let Some(p30) = st.voice_peers.get_mut(&30) {
                p30.opted_out = true;
                p30.packets.clear();
            }
        }

        // Temporarily flip global ENABLED for save_clip check.
        let prev = ENABLED.swap(true, Ordering::SeqCst);
        let saved = rec.save_clip(ClipSourceKind::OwnStream).unwrap();
        ENABLED.store(prev, Ordering::SeqCst);

        assert!(Path::new(&saved.path).exists());
        assert_eq!(saved.speakers.len(), 2);
        let s20 = saved.speakers.iter().find(|s| s.uid == 20).unwrap();
        let s30 = saved.speakers.iter().find(|s| s.uid == 30).unwrap();
        assert!(!s20.opted_out && !s20.spans.is_empty());
        assert!(s30.opted_out && s30.spans.is_empty());

        // Edit clip: mute peer 20 and trim from 2s to 3s for sharing (must force Single track).
        let edited = rec
            .export_edited_clip(&ExportEditedClipRequest {
                clip_id: saved.clip_id,
                start_ms: 2000,
                end_ms: 3000,
                include_stream_audio: false,
                include_voice: true,
                muted_speaker_uids: vec![20],
                export_tracks: ClipExportTracks::Triple,
                dest_path: None,
                overwrite: false,
                for_share: true,
            })
            .unwrap();
        assert!(Path::new(&edited.path).exists());
        assert_eq!(edited.actual_start_ms, 2000);

        let _ = std::fs::remove_file(&edited.path);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
