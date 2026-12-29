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
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};

use super::clip_annotations::{
    self, AnnotationTimeline, ClipAnnotationEvent, ClipAnnotatorInfo, compute_annotators,
    slice_annotations_for_trim,
};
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
/// Maximum number of annotation events kept per rolling stream buffer (~10 min / <512 KiB).
const MAX_STREAM_ANNOTATIONS: usize = 2048;
/// Retention window for stream annotations (10 min so pinned drawings drawn before clip start survive).
const ANNOTATION_RETENTION_US: i64 = 10 * 60 * 1_000_000;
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
/// Monotonic counter for unique temporary MP4 / WAV filenames across concurrent operations.
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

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
    /// Channel frequencies (`0..=9`) this speaker spoke on during the clip (sorted, unique).
    #[serde(default)]
    pub frequencies: Vec<u8>,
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
    /// All distinct voice channel frequencies (`0..=9`) present across speakers in this clip.
    #[serde(default)]
    pub frequencies: Vec<u8>,
    /// Participants who drew annotations visible during this clip (for per-user toggles).
    #[serde(default)]
    pub annotators: Vec<ClipAnnotatorInfo>,
}

/// Metadata for importing a server-frozen `.dcdvr` clip into the local Clip Trimmer.
#[derive(Debug, Clone)]
pub struct ServerDvrClipMeta {
    pub server_clip_id: i64,
    pub streamer_uid: i64,
    pub source_label: String,
    pub width: u32,
    pub height: u32,
    pub codec_wire: u8,
    pub own_uid: i64,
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
    /// Channel frequencies (`0..=9`) explicitly excluded in the Trimmer (server clips).
    #[serde(default)]
    pub excluded_frequencies: Vec<u8>,
    /// When `true` and visible annotations exist in `[start_ms, end_ms]`, burns active
    /// stream annotations into the exported MP4 video frames.
    #[serde(default)]
    pub include_annotations: bool,
    /// Annotator UIDs explicitly hidden in the Trimmer.
    #[serde(default)]
    pub hidden_annotator_uids: Vec<i64>,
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
    /// Populated when `overwrite == true` so the Trimmer UI can refresh its cached clip
    /// duration, keyframes, speakers, and preview baseline without reopening.
    #[serde(default)]
    pub updated_clip: Option<SavedClipInfo>,
}

// ── Internal ring buffers ────────────────────────────────────────────────────────────────────

#[derive(Clone)]
struct BufferedVideoFrame {
    pts_us: i64,
    is_keyframe: bool,
    data: Arc<[u8]>,
    description: Option<Arc<[u8]>>,
}

#[derive(Clone)]
struct BufferedOpusPacket {
    pts_us: i64,
    seq: Option<u16>,
    stereo: bool,
    /// True when one or more `FLAG_SILENCE` packets (VAD fade-out tails / keepalives)
    /// were observed before this packet, marking a deliberate talkspurt boundary so the
    /// offline mixer resets the decoder instead of running PLC/FEC across silence.
    talkspurt_break: bool,
    /// Optional `FLAG_SILENCE` sequence number that preceded `talkspurt_break`, letting
    /// insertion sort distinguish post-silence reordered bursts (`[seq+2, seq, seq+1]`)
    /// from late pre-silence tail frames swapping across a silence boundary.
    break_after_seq: Option<u16>,
    /// Voice channel frequency (`0..=9`) this packet was spoken on (0 for stream audio / default).
    frequency: u8,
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
    /// Sequence index of `frames.front()` for O(1) keyframe lookups.
    head_seq: u64,
    /// Next sequence index to assign on push.
    next_seq: u64,
    /// Monotonic sequence indices of keyframes currently inside `frames`.
    keyframe_seqs: VecDeque<u64>,
    /// Parameter-set fingerprint (SPS/PPS/VPS/av1C/seq header) of the active GOP sequence.
    param_fingerprint: Option<Vec<u8>>,
    total_video_bytes: usize,
    stream_audio: VecDeque<BufferedOpusPacket>,
    annotations: VecDeque<ClipAnnotationEvent>,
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
            head_seq: 0,
            next_seq: 0,
            keyframe_seqs: VecDeque::new(),
            param_fingerprint: None,
            total_video_bytes: 0,
            stream_audio: VecDeque::new(),
            annotations: VecDeque::new(),
        }
    }

    fn push_annotation(&mut self, pts_us: i64, from_uid: i64, body: &[u8]) {
        self.annotations.push_back(ClipAnnotationEvent {
            pts_us,
            from_uid,
            body: body.to_vec(),
        });
        let cutoff = pts_us - ANNOTATION_RETENTION_US;
        while self.annotations.len() > MAX_STREAM_ANNOTATIONS
            || self.annotations.front().is_some_and(|a| a.pts_us < cutoff)
        {
            self.annotations.pop_front();
        }
    }

    fn reset_video(&mut self) {
        self.frames.clear();
        self.head_seq = 0;
        self.next_seq = 0;
        self.keyframe_seqs.clear();
        self.param_fingerprint = None;
        self.total_video_bytes = 0;
    }

    #[inline]
    fn oldest_pts_us(&self) -> i64 {
        self.frames.front().map_or(i64::MAX, |f| f.pts_us)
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
            self.reset_video();
        }
        // If parameter sets change on a new keyframe (e.g. mid-stream resolution/encoder
        // restart), reset prior GOPs so the MP4 moov config box matches every frame in mdat.
        if is_keyframe {
            let fp = mp4_mux::keyframe_param_fingerprint(codec, data, description);
            if let (Some(old), Some(new)) = (self.param_fingerprint.as_ref(), fp.as_ref()) {
                if old != new {
                    self.reset_video();
                }
            }
            if fp.is_some() {
                self.param_fingerprint = fp;
            }
        }
        if self.frames.is_empty() && !is_keyframe {
            // Wait for the first keyframe before buffering deltas.
            return;
        }
        self.codec = Some(codec);

        let data_arc: Arc<[u8]> = Arc::from(data);
        let desc_arc: Option<Arc<[u8]>> = description.map(Arc::from);
        let added_bytes = data_arc.len() + desc_arc.as_ref().map_or(0, |d| d.len());
        let seq = self.next_seq;
        self.next_seq += 1;
        if is_keyframe {
            self.keyframe_seqs.push_back(seq);
        }
        self.frames.push_back(BufferedVideoFrame {
            pts_us,
            is_keyframe,
            data: data_arc,
            description: desc_arc,
        });
        self.total_video_bytes += added_bytes;
        self.evict(target_duration_secs, max_bytes);
    }

    fn push_stream_audio(&mut self, pts_us: i64, seq: Option<u16>, opus: &[u8]) {
        self.stream_audio.push_back(BufferedOpusPacket {
            pts_us,
            seq,
            stereo: true,
            talkspurt_break: false,
            break_after_seq: None,
            frequency: 0,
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

    /// O(1) GOP-aligned eviction with a hard byte cap:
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
        while self.keyframe_seqs.len() >= 2 {
            let second_idr_idx = (self.keyframe_seqs[1] - self.head_seq) as usize;
            let second_idr_pts = self.frames[second_idr_idx].pts_us;
            if newest_pts - second_idr_pts >= target_us {
                self.drop_front(second_idr_idx);
            } else {
                break;
            }
        }

        // Pass 2: hard byte-cap eviction (protects RAM on high-bitrate 60 s GOP streams).
        while self.total_video_bytes > max_bytes {
            if self.keyframe_seqs.len() >= 2 {
                let second_idr_idx = (self.keyframe_seqs[1] - self.head_seq) as usize;
                self.drop_front(second_idr_idx);
            } else {
                // Single GOP exceeds the entire 256 MiB cap: drop everything except if the newest
                // frame is itself a keyframe.
                if self.frames.back().is_some_and(|f| f.is_keyframe) && self.frames.len() > 1 {
                    let drop_n = self.frames.len() - 1;
                    self.drop_front(drop_n);
                } else {
                    self.reset_video();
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
        let actual = count.min(self.frames.len());
        for _ in 0..actual {
            if let Some(f) = self.frames.pop_front() {
                let bytes = f.data.len() + f.description.as_ref().map_or(0, |d| d.len());
                self.total_video_bytes = self.total_video_bytes.saturating_sub(bytes);
            }
        }
        self.head_seq += actual as u64;
        while self.keyframe_seqs.front().is_some_and(|&s| s < self.head_seq) {
            self.keyframe_seqs.pop_front();
        }
    }
}

const SILENCE_REORDER_WINDOW_US: i64 = 500_000;
const OPTOUT_REORDER_WINDOW_US: i64 = 2_000_000;
const VOICE_PRUNE_INTERVAL_US: i64 = 30_000_000;

struct VoicePeerBuffer {
    opted_out: bool,
    /// `(seq, pts_us)` of the newest `FLAG_NO_CLIP` packet while `opted_out == true`, so
    /// UDP-reordered pre-opt-out packets arriving right behind it cannot clear `opted_out`.
    opt_out_seq: Option<(u16, i64)>,
    is_self: bool,
    /// `(seq, pts_us)` of the newest `FLAG_SILENCE` frame seen from this peer, so out-of-order
    /// voiced frames arriving *behind* a tail silence frame don't consume the break, while
    /// silences older than `SILENCE_REORDER_WINDOW_US` (e.g. after a peer rejoins at `seq = 0`)
    /// still count as strictly preceding `sequence`.
    last_silence_seq: Option<(u16, i64)>,
    /// Unconditional talkspurt break (e.g. after `no_clip` purge or local mic/studio switch).
    force_break: bool,
    last_seen_us: i64,
    packets: VecDeque<BufferedOpusPacket>,
}

/// Compact per-clip audio & vector annotation state kept in LRU (video lives on disk!).
struct RecentClipData {
    info: SavedClipInfo,
    /// Relative stream audio Opus packets (pts_us relative to clip start `0`).
    stream_audio: Vec<BufferedOpusPacket>,
    /// Relative per-speaker voice Opus packets (pts_us relative to clip start `0`).
    voice_by_uid: BTreeMap<i64, Vec<BufferedOpusPacket>>,
    /// Relative stream annotation events (may include `pts_us < 0` for pre-clip pinned items).
    annotations: Vec<ClipAnnotationEvent>,
}

/// Snapshot taken quickly under the recorder locks so muxing & Opus mixing run lock-free on a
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
    annotations: Vec<ClipAnnotationEvent>,
    annotators: Vec<ClipAnnotatorInfo>,
    settings: ClipSettings,
}

const ACTIVE_BIT_OWN: u8 = 1 << 0;
const ACTIVE_BIT_FOCUSED: u8 = 1 << 1;

pub struct ClipRecorder {
    /// Lock-free focused watched stream key (decimal uid) read on every UDP video datagram.
    focused_key: ArcSwap<Option<String>>,
    /// True while our own screen share is actively live; prevents stale in-flight encoder
    /// frames from resurrecting `own_stream` after `stop_own_stream` / channel leave.
    own_stream_live: AtomicBool,
    /// Lock-free bitmask of active stream buffers (`ACTIVE_BIT_OWN | ACTIVE_BIT_FOCUSED`).
    /// When `0`, voice audio taps return before calling `now_us()` or acquiring any lock.
    active_streams: AtomicU8,
    /// Cached `settings.duration_secs` for lock-free reads on video tap threads.
    duration_secs: AtomicU32,
    /// Cached signed-in UID for lock-free reads on media tap threads.
    own_uid: AtomicI64,
    /// Cached own-stream dimensions so toggling Clipping OFF -> ON mid-WebCodecs stream
    /// initializes `own_stream` with the real width/height instead of `16x16`.
    own_width: AtomicU32,
    own_height: AtomicU32,
    /// Lock-free oldest video PTS per stream (`i64::MAX` when empty/inactive) for voice cutoff.
    own_oldest_pts_us: AtomicI64,
    focused_oldest_pts_us: AtomicI64,
    /// Last periodic voice-peer pruning timestamp so departed peers don't retain stale Opus
    /// buffers in long sessions where the user rarely presses Save Clip.
    last_voice_prune_us: AtomicI64,
    // Lock order (whenever acquiring more than one):
    // settings -> own_stream -> focused_stream -> voice_peers -> recent_clips
    settings: Mutex<ClipSettings>,
    /// Last focused watched-stream metadata so toggling clipping OFF -> ON mid-watch can
    /// immediately re-create `focused_stream` with the right label and dimensions.
    focused_meta: Mutex<Option<(String, i64, String, u32, u32)>>,
    own_stream: Mutex<Option<StreamBuffer>>,
    focused_stream: Mutex<Option<StreamBuffer>>,
    voice_peers: Mutex<HashMap<i64, VoicePeerBuffer>>,
    recent_clips: Mutex<VecDeque<RecentClipData>>,
    /// Serializes `export_edited_clip` read → write → rename → `recent_clips` updates so
    /// overlapping in-place overwrites on the same clip can never clobber each other.
    export_lock: Mutex<()>,
}

static RECORDER: OnceLock<ClipRecorder> = OnceLock::new();

pub fn recorder() -> &'static ClipRecorder {
    RECORDER.get_or_init(ClipRecorder::new_instance)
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
    fn new_instance() -> Self {
        let default_settings = ClipSettings::default();
        let dur = default_settings.duration_secs;
        Self {
            focused_key: ArcSwap::from_pointee(None),
            own_stream_live: AtomicBool::new(false),
            active_streams: AtomicU8::new(0),
            duration_secs: AtomicU32::new(dur),
            own_uid: AtomicI64::new(0),
            own_width: AtomicU32::new(0),
            own_height: AtomicU32::new(0),
            own_oldest_pts_us: AtomicI64::new(i64::MAX),
            focused_oldest_pts_us: AtomicI64::new(i64::MAX),
            last_voice_prune_us: AtomicI64::new(0),
            settings: Mutex::new(default_settings),
            focused_meta: Mutex::new(None),
            own_stream: Mutex::new(None),
            focused_stream: Mutex::new(None),
            voice_peers: Mutex::new(HashMap::new()),
            recent_clips: Mutex::new(VecDeque::new()),
            export_lock: Mutex::new(()),
        }
    }

    #[inline]
    fn set_active_bit(&self, bit: u8, active: bool) {
        if active {
            self.active_streams.fetch_or(bit, Ordering::Relaxed);
        } else {
            self.active_streams.fetch_and(!bit, Ordering::Relaxed);
        }
    }

    #[inline]
    fn oldest_video_pts_lockfree(&self, fallback_now: i64) -> i64 {
        let a = self.own_oldest_pts_us.load(Ordering::Relaxed);
        let b = self.focused_oldest_pts_us.load(Ordering::Relaxed);
        let min = a.min(b);
        if min == i64::MAX {
            fallback_now - 130_000_000
        } else {
            min
        }
    }

    fn maybe_prune_stale_voice_peers(
        &self,
        peers: &mut HashMap<i64, VoicePeerBuffer>,
        pts: i64,
        cutoff: i64,
    ) {
        let last = self.last_voice_prune_us.load(Ordering::Relaxed);
        if pts.saturating_sub(last) < VOICE_PRUNE_INTERVAL_US {
            return;
        }
        if self
            .last_voice_prune_us
            .compare_exchange(last, pts, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        peers.retain(|_, buf| {
            while buf.packets.front().is_some_and(|p| p.pts_us < cutoff) {
                buf.packets.pop_front();
            }
            // Match `take_snapshot`'s `oldest_video_pts - 10_000_000` retention (`cutoff` is
            // `oldest_video_pts - 2_000_000`) so departed opted-out peers keep their "Opted out"
            // badge across >60 s GOP-aligned clip windows and prune faster on 15 s clips.
            !buf.packets.is_empty() || buf.last_seen_us >= cutoff - 8_000_000
        });
    }

    /// Apply updated clip settings from `AppSettings`. Disabling immediately drops all rolling
    /// video/voice buffers (`0 B` RAM).
    pub fn apply_settings(&self, settings: ClipSettings) {
        ALLOW_MY_VOICE.store(settings.allow_my_voice, Ordering::Relaxed);
        self.duration_secs.store(settings.duration_secs, Ordering::Relaxed);
        let was_enabled = ENABLED.swap(settings.enabled, Ordering::Relaxed);
        let duration_changed = {
            let mut cfg = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let changed = cfg.duration_secs != settings.duration_secs;
            *cfg = settings.clone();
            changed
        };
        if !settings.enabled {
            {
                let mut own = self.own_stream.lock().unwrap_or_else(|e| e.into_inner());
                *own = None;
                self.own_oldest_pts_us.store(i64::MAX, Ordering::Relaxed);
                self.set_active_bit(ACTIVE_BIT_OWN, false);
            }
            {
                let mut focused = self.focused_stream.lock().unwrap_or_else(|e| e.into_inner());
                *focused = None;
                self.focused_oldest_pts_us.store(i64::MAX, Ordering::Relaxed);
                self.set_active_bit(ACTIVE_BIT_FOCUSED, false);
            }
            self.voice_peers.lock().unwrap_or_else(|e| e.into_inner()).clear();
        } else if !was_enabled {
            // Re-enabled while already streaming or watching: re-arm active stream buffers.
            if self.own_stream_live.load(Ordering::Acquire) {
                let uid = self.own_uid.load(Ordering::Relaxed);
                let w = self.own_width.load(Ordering::Relaxed).max(16);
                let h = self.own_height.load(Ordering::Relaxed).max(16);
                let mut own = self.own_stream.lock().unwrap_or_else(|e| e.into_inner());
                if is_enabled() && self.own_stream_live.load(Ordering::Acquire) {
                    if own.is_none() {
                        *own = Some(StreamBuffer::new(
                            uid.to_string(),
                            uid,
                            "Your Stream".into(),
                            w,
                            h,
                        ));
                    }
                    self.set_active_bit(ACTIVE_BIT_OWN, true);
                }
            }
            let meta = self.focused_meta.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some((k, suid, label, w, h)) = meta {
                let mut focused = self.focused_stream.lock().unwrap_or_else(|e| e.into_inner());
                if is_enabled() && self.focused_key.load().as_deref() == Some(k.as_str()) {
                    if focused.is_none() {
                        *focused = Some(StreamBuffer::new(k, suid, label, w.max(16), h.max(16)));
                    }
                    self.set_active_bit(ACTIVE_BIT_FOCUSED, true);
                }
            }
        } else if was_enabled && duration_changed {
            let dur = settings.duration_secs;
            {
                let mut own = self.own_stream.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(buf) = own.as_mut() {
                    buf.evict(dur, MAX_STREAM_BUFFER_BYTES);
                    self.own_oldest_pts_us.store(buf.oldest_pts_us(), Ordering::Relaxed);
                }
            }
            {
                let mut focused = self.focused_stream.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(buf) = focused.as_mut() {
                    buf.evict(dur, MAX_STREAM_BUFFER_BYTES);
                    self.focused_oldest_pts_us.store(buf.oldest_pts_us(), Ordering::Relaxed);
                }
            }
        }
    }

    pub fn set_own_uid(&self, uid: i64) {
        self.own_uid.store(uid, Ordering::Relaxed);
    }

    /// Notify that our own screen share started (or updated dimensions).
    pub fn start_own_stream(&self, streamer_uid: i64, width: u32, height: u32) {
        self.own_uid.store(streamer_uid, Ordering::Relaxed);
        if width > 0 && height > 0 {
            self.own_width.store(width, Ordering::Relaxed);
            self.own_height.store(height, Ordering::Relaxed);
        }
        self.own_stream_live.store(true, Ordering::Release);
        if !is_enabled() {
            return;
        }
        let mut own = self.own_stream.lock().unwrap_or_else(|e| e.into_inner());
        if !is_enabled() || !self.own_stream_live.load(Ordering::Acquire) {
            return;
        }
        let eff_w = if width > 0 { width } else { self.own_width.load(Ordering::Relaxed) }.max(16);
        let eff_h = if height > 0 { height } else { self.own_height.load(Ordering::Relaxed) }.max(16);
        match own.as_mut() {
            Some(buf) if buf.streamer_uid == streamer_uid => {
                // Preserve any Frame #0 IDR already buffered if the encoder started just
                // before dimensions were confirmed; only update dimensions in place.
                if width > 0 && height > 0 {
                    buf.width = width;
                    buf.height = height;
                }
            }
            _ => {
                *own = Some(StreamBuffer::new(
                    streamer_uid.to_string(),
                    streamer_uid,
                    "Your Stream".into(),
                    eff_w,
                    eff_h,
                ));
                self.own_oldest_pts_us.store(i64::MAX, Ordering::Relaxed);
            }
        }
        self.set_active_bit(ACTIVE_BIT_OWN, true);
    }

    /// Notify that our own screen share stopped; frees the own-stream ring buffer immediately.
    pub fn stop_own_stream(&self) {
        self.own_stream_live.store(false, Ordering::Release);
        self.own_width.store(0, Ordering::Relaxed);
        self.own_height.store(0, Ordering::Relaxed);
        {
            let mut own = self.own_stream.lock().unwrap_or_else(|e| e.into_inner());
            *own = None;
            self.own_oldest_pts_us.store(i64::MAX, Ordering::Relaxed);
            self.set_active_bit(ACTIVE_BIT_OWN, false);
        }
        if self.active_streams.load(Ordering::Relaxed) == 0 {
            self.voice_peers.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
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
        {
            let mut meta = self.focused_meta.lock().unwrap_or_else(|e| e.into_inner());
            *meta = stream_key
                .as_ref()
                .map(|k| (k.clone(), streamer_uid, source_label.clone(), width, height));
        }
        let current = self.focused_key.load();
        if current.as_deref() == stream_key.as_deref() {
            // Update label/dimensions in place without dropping accumulated GOPs, and
            // initialize the buffer if clipping was just re-enabled while watching.
            if let Some(key) = stream_key {
                if is_enabled() {
                    let mut focused = self.focused_stream.lock().unwrap_or_else(|e| e.into_inner());
                    if !is_enabled() || self.focused_key.load().as_deref() != Some(key.as_str()) {
                        return;
                    }
                    match focused.as_mut() {
                        Some(buf) => {
                            if !source_label.is_empty() {
                                buf.source_label = source_label;
                            }
                            if width > 0 && height > 0 {
                                buf.width = width;
                                buf.height = height;
                            }
                        }
                        None => {
                            *focused = Some(StreamBuffer::new(
                                key,
                                streamer_uid,
                                source_label,
                                width.max(16),
                                height.max(16),
                            ));
                        }
                    }
                    self.set_active_bit(ACTIVE_BIT_FOCUSED, true);
                }
            }
            return;
        }
        self.focused_key.store(Arc::new(stream_key.clone()));
        {
            let mut focused = self.focused_stream.lock().unwrap_or_else(|e| e.into_inner());
            let active = is_enabled()
                && stream_key.is_some()
                && self.focused_key.load().as_deref() == stream_key.as_deref();
            *focused = if active {
                stream_key.map(|k| StreamBuffer::new(k, streamer_uid, source_label, width.max(16), height.max(16)))
            } else {
                None
            };
            self.focused_oldest_pts_us.store(i64::MAX, Ordering::Relaxed);
            self.set_active_bit(ACTIVE_BIT_FOCUSED, active);
        }
        if self.active_streams.load(Ordering::Relaxed) == 0 {
            self.voice_peers.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }

    /// Clear all active voice/stream buffers (called on voice leave / call end).
    pub fn clear_session(&self) {
        self.own_stream_live.store(false, Ordering::Release);
        self.own_width.store(0, Ordering::Relaxed);
        self.own_height.store(0, Ordering::Relaxed);
        self.focused_key.store(Arc::new(None));
        *self.focused_meta.lock().unwrap_or_else(|e| e.into_inner()) = None;
        {
            let mut own = self.own_stream.lock().unwrap_or_else(|e| e.into_inner());
            *own = None;
            self.own_oldest_pts_us.store(i64::MAX, Ordering::Relaxed);
            self.set_active_bit(ACTIVE_BIT_OWN, false);
        }
        {
            let mut focused = self.focused_stream.lock().unwrap_or_else(|e| e.into_inner());
            *focused = None;
            self.focused_oldest_pts_us.store(i64::MAX, Ordering::Relaxed);
            self.set_active_bit(ACTIVE_BIT_FOCUSED, false);
        }
        self.voice_peers.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Clear previous-channel buffers on a voice channel switch/move.
    /// Keeps `own_stream` only when the user is carrying their stream into the new channel.
    pub fn clear_channel_switch(&self, keep_own_stream: bool) {
        self.focused_key.store(Arc::new(None));
        *self.focused_meta.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if !keep_own_stream {
            self.own_stream_live.store(false, Ordering::Release);
            self.own_width.store(0, Ordering::Relaxed);
            self.own_height.store(0, Ordering::Relaxed);
            let mut own = self.own_stream.lock().unwrap_or_else(|e| e.into_inner());
            *own = None;
            self.own_oldest_pts_us.store(i64::MAX, Ordering::Relaxed);
            self.set_active_bit(ACTIVE_BIT_OWN, false);
        }
        {
            let mut focused = self.focused_stream.lock().unwrap_or_else(|e| e.into_inner());
            *focused = None;
            self.focused_oldest_pts_us.store(i64::MAX, Ordering::Relaxed);
            self.set_active_bit(ACTIVE_BIT_FOCUSED, false);
        }
        self.voice_peers.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Clear all session buffers AND cached `recent_clips` (called on logout / account switch).
    pub fn clear_all(&self) {
        self.clear_session();
        self.recent_clips.lock().unwrap_or_else(|e| e.into_inner()).clear();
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
        if !is_enabled() || !self.own_stream_live.load(Ordering::Acquire) {
            return;
        }
        let Some(codec) = ClipVideoCodec::from_wire_byte(codec_byte) else {
            return;
        };
        let pts = now_us();
        let dur = self.duration_secs.load(Ordering::Relaxed);
        let own_uid = self.own_uid.load(Ordering::Relaxed);
        let mut own = self.own_stream.lock().unwrap_or_else(|e| e.into_inner());
        if !is_enabled() || !self.own_stream_live.load(Ordering::Acquire) {
            return;
        }
        let init_w = if width > 0 { width } else { self.own_width.load(Ordering::Relaxed) }.max(16);
        let init_h = if height > 0 { height } else { self.own_height.load(Ordering::Relaxed) }.max(16);
        let buf = own.get_or_insert_with(|| {
            StreamBuffer::new(own_uid.to_string(), own_uid, "Your Stream".into(), init_w, init_h)
        });
        if width > 0 && height > 0 {
            self.own_width.store(width, Ordering::Relaxed);
            self.own_height.store(height, Ordering::Relaxed);
            if !buf.frames.is_empty() && buf.width > 16 && buf.height > 16 && (buf.width != width || buf.height != height) {
                buf.reset_video();
            }
            buf.width = width;
            buf.height = height;
        }
        buf.push_video(pts, codec, is_keyframe, data, description, dur, MAX_STREAM_BUFFER_BYTES);
        self.own_oldest_pts_us.store(buf.oldest_pts_us(), Ordering::Relaxed);
        self.set_active_bit(ACTIVE_BIT_OWN, true);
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
        let dur = self.duration_secs.load(Ordering::Relaxed);
        let mut focused = self.focused_stream.lock().unwrap_or_else(|e| e.into_inner());
        if !is_enabled() {
            return;
        }
        let Some(buf) = focused.as_mut() else {
            return;
        };
        if buf.stream_key != sender_key {
            return;
        }
        buf.push_video(pts, codec, is_keyframe, data, description, dur, MAX_STREAM_BUFFER_BYTES);
        self.focused_oldest_pts_us.store(buf.oldest_pts_us(), Ordering::Relaxed);
    }

    /// Tap an outgoing stereo Opus stream-audio packet from `audio_stream_pipeline.rs`.
    pub fn record_own_stream_audio(&self, sequence: u16, opus: &[u8]) {
        if !is_enabled() || opus.is_empty() || (self.active_streams.load(Ordering::Relaxed) & ACTIVE_BIT_OWN) == 0 {
            return;
        }
        let pts = now_us();
        let mut own = self.own_stream.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(buf) = own.as_mut() {
            buf.push_stream_audio(pts, Some(sequence), opus);
        }
    }

    /// Tap an incoming stereo Opus stream-audio packet from `pipeline.rs`.
    pub fn record_watched_stream_audio(&self, sender_key: &str, sequence: u16, opus: &[u8]) {
        if opus.is_empty() || !wants_watched_stream(sender_key) {
            return;
        }
        let pts = now_us();
        let mut focused = self.focused_stream.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(buf) = focused.as_mut() {
            if buf.stream_key == sender_key {
                buf.push_stream_audio(pts, Some(sequence), opus);
            }
        }
    }

    /// Mark a deliberate talkspurt boundary for our own voice (e.g. mic hot-swap or Studio Mode
    /// toggle sending a `FLAG_SILENCE` cut frame) so the offline mixer resets instead of running FEC.
    pub fn mark_own_voice_break(&self) {
        if !is_enabled() || self.active_streams.load(Ordering::Relaxed) == 0 {
            return;
        }
        let uid = self.own_uid.load(Ordering::Relaxed);
        let mut peers = self.voice_peers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(peer) = peers.get_mut(&uid) {
            peer.force_break = true;
        }
    }

    /// Tap our own outgoing voice Opus packet from `pipeline.rs`.
    pub fn record_own_voice(&self, sequence: u16, opus: &[u8], stereo: bool) {
        if !is_enabled() || opus.is_empty() || self.active_streams.load(Ordering::Relaxed) == 0 {
            return;
        }
        let pts = now_us();
        let uid = self.own_uid.load(Ordering::Relaxed);
        let cutoff = self.oldest_video_pts_lockfree(pts) - 2_000_000;
        let mut peers = self.voice_peers.lock().unwrap_or_else(|e| e.into_inner());
        if !is_enabled() || self.active_streams.load(Ordering::Relaxed) == 0 {
            return;
        }
        let peer = peers.entry(uid).or_insert_with(|| VoicePeerBuffer {
            opted_out: false,
            opt_out_seq: None,
            is_self: true,
            last_silence_seq: None,
            force_break: false,
            last_seen_us: pts,
            packets: VecDeque::new(),
        });
        peer.is_self = true;
        peer.opted_out = false;
        peer.opt_out_seq = None;
        peer.last_seen_us = pts;
        let talkspurt_break = std::mem::take(&mut peer.force_break);
        peer.packets.push_back(BufferedOpusPacket {
            pts_us: pts,
            seq: Some(sequence),
            stereo,
            talkspurt_break,
            break_after_seq: None,
            frequency: 0,
            opus: opus.to_vec(),
        });
        while peer.packets.front().is_some_and(|p| p.pts_us < cutoff) {
            peer.packets.pop_front();
        }
        self.maybe_prune_stale_voice_peers(&mut peers, pts, cutoff);
    }

    /// Tap an incoming peer voice Opus packet from `pipeline.rs`.
    /// When `no_clip` (`FLAG_NO_CLIP = 0x10`) is true, immediately marks the peer opted-out
    /// and retroactively purges all of their buffered packets.
    pub fn record_peer_voice(
        &self,
        uid: i64,
        sequence: u16,
        opus: &[u8],
        stereo: bool,
        is_silence: bool,
        no_clip: bool,
    ) {
        if !is_enabled() || self.active_streams.load(Ordering::Relaxed) == 0 {
            return;
        }
        let pts = now_us();
        let cutoff = self.oldest_video_pts_lockfree(pts) - 2_000_000;
        let mut peers = self.voice_peers.lock().unwrap_or_else(|e| e.into_inner());
        if !is_enabled() || self.active_streams.load(Ordering::Relaxed) == 0 {
            return;
        }
        if no_clip {
            let peer = peers.entry(uid).or_insert_with(|| VoicePeerBuffer {
                opted_out: true,
                opt_out_seq: Some((sequence, pts)),
                is_self: false,
                last_silence_seq: Some((sequence, pts)),
                force_break: true,
                last_seen_us: pts,
                packets: VecDeque::new(),
            });
            peer.opted_out = true;
            if peer.opt_out_seq.is_none_or(|(prev_seq, prev_pts)| {
                pts.saturating_sub(prev_pts) > OPTOUT_REORDER_WINDOW_US
                    || (sequence.wrapping_sub(prev_seq) as i16) > 0
            }) {
                peer.opt_out_seq = Some((sequence, pts));
            }
            peer.last_silence_seq = Some((sequence, pts));
            peer.force_break = true;
            peer.last_seen_us = pts;
            peer.packets.clear();
            self.maybe_prune_stale_voice_peers(&mut peers, pts, cutoff);
            return;
        }
        // Ignore UDP-reordered pre-opt-out packets arriving right behind `FLAG_NO_CLIP`.
        if let Some(peer) = peers.get(&uid) {
            if peer.opted_out
                && peer.opt_out_seq.is_some_and(|(opt_seq, opt_pts)| {
                    let diff = sequence.wrapping_sub(opt_seq) as i16;
                    pts.saturating_sub(opt_pts) <= OPTOUT_REORDER_WINDOW_US
                        && (-64..=0).contains(&diff)
                })
            {
                return;
            }
        }
        if is_silence || opus.is_empty() {
            // If they previously opted out and now send a packet without FLAG_NO_CLIP, clear opt-out.
            // Track the newest silence `(seq, pts_us)` so out-of-order tail frames don't consume
            // the break while a peer rejoining at `seq = 0` after >500 ms still resets cleanly.
            if let Some(peer) = peers.get_mut(&uid) {
                peer.opted_out = false;
                peer.opt_out_seq = None;
                if peer.last_silence_seq.is_none_or(|(prev_seq, prev_pts)| {
                    pts.saturating_sub(prev_pts) > SILENCE_REORDER_WINDOW_US
                        || (sequence.wrapping_sub(prev_seq) as i16) > 0
                }) {
                    peer.last_silence_seq = Some((sequence, pts));
                }
                peer.last_seen_us = pts;
            }
            self.maybe_prune_stale_voice_peers(&mut peers, pts, cutoff);
            return;
        }
        let peer = peers.entry(uid).or_insert_with(|| VoicePeerBuffer {
            opted_out: false,
            opt_out_seq: None,
            is_self: false,
            last_silence_seq: None,
            force_break: false,
            last_seen_us: pts,
            packets: VecDeque::new(),
        });
        peer.opted_out = false;
        peer.opt_out_seq = None;
        peer.last_seen_us = pts;
        let after_silence = peer.last_silence_seq.is_some_and(|(ls, ls_pts)| {
            pts.saturating_sub(ls_pts) > SILENCE_REORDER_WINDOW_US
                || (sequence.wrapping_sub(ls) as i16) > 0
        });
        let break_after_seq = if after_silence {
            peer.last_silence_seq
                .filter(|&(_, ls_pts)| pts.saturating_sub(ls_pts) <= SILENCE_REORDER_WINDOW_US)
                .map(|(ls, _)| ls)
        } else {
            None
        };
        let talkspurt_break = std::mem::take(&mut peer.force_break) || after_silence;
        if after_silence {
            peer.last_silence_seq = None;
        }
        peer.packets.push_back(BufferedOpusPacket {
            pts_us: pts,
            seq: Some(sequence),
            stereo,
            talkspurt_break,
            break_after_seq,
            frequency: 0,
            opus: opus.to_vec(),
        });
        while peer.packets.front().is_some_and(|p| p.pts_us < cutoff) {
            peer.packets.pop_front();
        }
        self.maybe_prune_stale_voice_peers(&mut peers, pts, cutoff);
    }

    /// Whether a given source currently has at least one buffered keyframe ready to clip.
    /// Record an inbound or outbound live stream annotation for any actively buffered stream
    /// (local clipping hot path — lock-free immediate return when disabled or idle).
    pub fn record_annotation(&self, stream_owner_uid: i64, from_uid: i64, body: &[u8]) {
        if !is_enabled() || body.is_empty() || from_uid <= 0 {
            return;
        }
        let active = self.active_streams.load(Ordering::Relaxed);
        if active == 0 {
            return;
        }
        let ts = now_us();
        let own_uid = self.own_uid.load(Ordering::Relaxed);
        if (active & ACTIVE_BIT_OWN) != 0
            && (stream_owner_uid == 0 || (own_uid > 0 && stream_owner_uid == own_uid))
        {
            if let Some(buf) = self.own_stream.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                buf.push_annotation(ts, from_uid, body);
            }
        }
        if (active & ACTIVE_BIT_FOCUSED) != 0 && stream_owner_uid > 0 {
            if let Some(buf) = self.focused_stream.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                if buf.streamer_uid == stream_owner_uid {
                    buf.push_annotation(ts, from_uid, body);
                }
            }
        }
    }

    pub fn has_buffer(&self, kind: ClipSourceKind) -> bool {
        if !is_enabled() {
            return false;
        }
        match kind {
            ClipSourceKind::OwnStream => self
                .own_stream
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|b| !b.frames.is_empty()),
            ClipSourceKind::WatchedStream => self
                .focused_stream
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|b| !b.frames.is_empty()),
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

        // Write to a unique sibling `.tmp` first so concurrent `save_clip` calls never
        // collide on the same destination filename and failed writes never leave truncated MP4s.
        let temp_seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let tmp_path = clips_dir.join(format!(".clip.{}.{temp_seq}.mp4.tmp", std::process::id()));
        let file_size_bytes = match mp4_mux::write_mp4(
            &tmp_path,
            snapshot.codec,
            snapshot.width,
            snapshot.height,
            &snapshot.frames,
            &audio_tracks,
        ) {
            Ok(sz) => sz,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e);
            }
        };

        let path = {
            let _publish_guard = self.export_lock.lock().unwrap_or_else(|e| e.into_inner());
            let final_path = unique_file_path(&clips_dir, &filename);
            replace_file_with_retry(&tmp_path, &final_path)?;
            final_path
        };
        let final_filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or(filename);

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
            frequencies: collect_all_speaker_frequencies(&snapshot.speakers),
            speakers: snapshot.speakers,
            annotators: snapshot.annotators,
        };

        // Store only the separated Opus audio tracks & compact vector annotations in the LRU.
        let mut recent = self.recent_clips.lock().unwrap_or_else(|e| e.into_inner());
        recent.push_back(RecentClipData {
            info: info.clone(),
            stream_audio: snapshot.stream_audio,
            voice_by_uid: snapshot.voice_by_uid,
            annotations: snapshot.annotations,
        });
        while recent.len() > MAX_RECENT_CLIPS {
            recent.pop_front();
        }

        Ok(info)
    }

    /// Look up a recently saved clip by ID (for opening the Trimmer).
    pub fn recent_clip(&self, clip_id: u64) -> Option<SavedClipInfo> {
        let recent = self.recent_clips.lock().unwrap_or_else(|e| e.into_inner());
        recent
            .iter()
            .find(|c| c.info.clip_id == clip_id)
            .map(|c| c.info.clone())
    }

    /// Fetch the recorded annotation timeline for a recent clip (for Trimmer live preview).
    pub fn recent_clip_annotations(&self, clip_id: u64) -> Vec<ClipAnnotationEvent> {
        let recent = self.recent_clips.lock().unwrap_or_else(|e| e.into_inner());
        recent
            .iter()
            .find(|c| c.info.clip_id == clip_id)
            .map(|c| c.annotations.clone())
            .unwrap_or_default()
    }

    /// List recently saved clips in reverse chronological order.
    pub fn list_recent_clips(&self) -> Vec<SavedClipInfo> {
        let recent = self.recent_clips.lock().unwrap_or_else(|e| e.into_inner());
        recent.iter().rev().map(|c| c.info.clone()).collect()
    }

    /// Trim and/or re-mix audio for a recently saved clip (streaming video losslessly from the
    /// saved MP4 on disk and mixing only the unmuted speakers from the cached Opus tracks).
    pub fn export_edited_clip(&self, req: &ExportEditedClipRequest) -> Result<ExportEditedClipResult, String> {
        let _export_guard = self.export_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (source_path, source_filename, stream_audio, voice_by_uid, annotations) = {
            let recent_list = self.recent_clips.lock().unwrap_or_else(|e| e.into_inner());
            let recent = recent_list
                .iter()
                .find(|c| c.info.clip_id == req.clip_id)
                .ok_or_else(|| "Clip is no longer in the recent session cache.".to_string())?;
            (
                PathBuf::from(&recent.info.path),
                recent.info.filename.clone(),
                recent.stream_audio.clone(),
                recent.voice_by_uid.clone(),
                recent.annotations.clone(),
            )
        };

        let start_us = req.start_ms.saturating_mul(1000);
        let end_us = req.end_ms.saturating_mul(1000);
        let trimmed = mp4_mux::read_video_slice_meta(&source_path, start_us, end_us)?;
        let actual_start = trimmed.actual_start_us as i64;
        let actual_end = trimmed.actual_end_us as i64;
        let out_dur_us = trimmed.actual_end_us.saturating_sub(trimmed.actual_start_us).max(20_000);

        let slice_audio = |packets: &[BufferedOpusPacket]| -> Vec<BufferedOpusPacket> {
            packets
                .iter()
                .filter(|p| p.pts_us >= actual_start - 20_000 && p.pts_us <= actual_end)
                .map(|p| BufferedOpusPacket {
                    pts_us: p.pts_us - actual_start,
                    seq: p.seq,
                    stereo: p.stereo,
                    talkspurt_break: p.talkspurt_break,
                    break_after_seq: p.break_after_seq,
                    frequency: p.frequency,
                    opus: p.opus.clone(),
                })
                .collect()
        };

        let trimmed_stream = slice_audio(&stream_audio);
        let excluded_freqs: HashSet<u8> = req.excluded_frequencies.iter().copied().collect();
        let mut trimmed_voice: BTreeMap<i64, Vec<BufferedOpusPacket>> = BTreeMap::new();
        for (uid, pkts) in &voice_by_uid {
            let mut s = slice_audio(pkts);
            if !excluded_freqs.is_empty() {
                s.retain(|p| !excluded_freqs.contains(&p.frequency));
            }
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

        let is_inplace_overwrite = req.overwrite && !req.for_share && req.dest_path.is_none();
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

        // Atomic streaming write via unique sibling `.tmp` so overwriting `source_path` never
        // corrupts the file we are reading from or collides with concurrent exports, and uses
        // ~256 KiB instead of buffering the whole video.
        let temp_seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let stem = dest_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "clip".into());
        let tmp_path = dest_path.with_file_name(format!(
            ".{stem}.{}.{temp_seq}.mp4.tmp",
            std::process::id()
        ));
        let hidden_ann: HashSet<i64> = req.hidden_annotator_uids.iter().copied().collect();
        let timeline = if req.include_annotations && !annotations.is_empty() {
            Some(AnnotationTimeline::from_events(&annotations))
        } else {
            None
        };
        let burn_in = timeline
            .as_ref()
            .is_some_and(|tl| tl.has_visible_content_in_range(actual_start, actual_end, &hidden_ann));

        let (file_size_bytes, out_keyframes) = if burn_in {
            match clip_annotations::burn_in_annotations_mp4(
                &source_path,
                &tmp_path,
                trimmed.actual_start_us,
                trimmed.actual_end_us,
                timeline.as_ref().unwrap(),
                &hidden_ann,
                &audio_tracks,
            ) {
                Ok(res) => res,
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(e);
                }
            }
        } else {
            match mp4_mux::write_trimmed_mp4(&source_path, &tmp_path, &trimmed, &audio_tracks) {
                Ok(sz) => (sz, trimmed.keyframe_ms),
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(e);
                }
            }
        };
        replace_file_with_retry(&tmp_path, &dest_path)?;

        let out_dur_ms = out_dur_us / 1000;
        let updated_clip = if is_inplace_overwrite {
            let own_uid = self.own_uid.load(Ordering::Relaxed);
            let mut recent_list = self.recent_clips.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(recent) = recent_list.iter_mut().find(|c| c.info.clip_id == req.clip_id) {
                recent.info.duration_ms = out_dur_ms;
                recent.info.file_size_bytes = file_size_bytes;
                recent.info.keyframe_ms = out_keyframes;
                recent.info.has_stream_audio = req.include_stream_audio && !trimmed_stream.is_empty();
                recent.info.include_voice_default = req.include_voice;
                recent.info.export_tracks = layout;
                recent.stream_audio = if req.include_stream_audio {
                    trimmed_stream
                } else {
                    Vec::new()
                };
                if req.include_voice {
                    trimmed_voice.retain(|uid, _| !muted.contains(uid));
                    recent.voice_by_uid = trimmed_voice;
                } else {
                    recent.voice_by_uid.clear();
                }
                if burn_in || !req.include_annotations {
                    // Either baked permanently into pixels or deliberately stripped.
                    recent.annotations.clear();
                    recent.info.annotators.clear();
                } else {
                    let sliced = slice_annotations_for_trim(&annotations, actual_start, actual_end, &hidden_ann);
                    recent.info.annotators = compute_annotators(&sliced, out_dur_ms, own_uid);
                    recent.annotations = sliced;
                }
                let old_speakers = std::mem::take(&mut recent.info.speakers);
                let mut new_speakers = Vec::with_capacity(old_speakers.len());
                for mut sp in old_speakers {
                    if sp.opted_out {
                        sp.spans.clear();
                        new_speakers.push(sp);
                    } else if let Some(pkts) = recent.voice_by_uid.get(&sp.uid) {
                        sp.spans = compute_speech_spans(pkts, out_dur_ms);
                        sp.frequencies = collect_packet_frequencies(pkts);
                        new_speakers.push(sp);
                    }
                }
                recent.info.frequencies = collect_all_speaker_frequencies(&new_speakers);
                recent.info.speakers = new_speakers;
                Some(recent.info.clone())
            } else {
                None
            }
        } else {
            None
        };

        let filename = dest_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "clip.mp4".into());

        Ok(ExportEditedClipResult {
            path: dest_path.to_string_lossy().into_owned(),
            filename,
            duration_ms: out_dur_ms,
            actual_start_ms: trimmed.actual_start_us / 1000,
            actual_end_ms: trimmed.actual_end_us / 1000,
            file_size_bytes,
            updated_clip,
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
        excluded_frequencies: &[u8],
    ) -> Result<PathBuf, String> {
        let (duration_us, stream_audio, mut voice_by_uid) = {
            let recent_list = self.recent_clips.lock().unwrap_or_else(|e| e.into_inner());
            let recent = recent_list
                .iter()
                .find(|c| c.info.clip_id == clip_id)
                .ok_or_else(|| "Clip is no longer in the recent session cache.".to_string())?;
            (
                recent.info.duration_ms.saturating_mul(1000),
                recent.stream_audio.clone(),
                recent.voice_by_uid.clone(),
            )
        };
        if !excluded_frequencies.is_empty() {
            let excluded: HashSet<u8> = excluded_frequencies.iter().copied().collect();
            for pkts in voice_by_uid.values_mut() {
                pkts.retain(|p| !excluded.contains(&p.frequency));
            }
            voice_by_uid.retain(|_, pkts| !pkts.is_empty());
        }
        let muted: HashSet<i64> = muted_speaker_uids.iter().copied().collect();
        let empty_voice = BTreeMap::new();
        let f32_mix = mix_timeline_f32(
            duration_us,
            if include_stream_audio { &stream_audio } else { &[] },
            if include_voice { &voice_by_uid } else { &empty_voice },
            &muted,
        );
        let dir = std::env::temp_dir().join("decibell-clip-preview");
        let _ = std::fs::create_dir_all(&dir);
        let temp_seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("preview_{clip_id}_{}_{temp_seq}.wav", std::process::id()));
        write_stereo_wav_f32(&path, &f32_mix)?;
        Ok(path)
    }

    /// Decrypt and import a server-frozen `.dcdvr` clip using the unsealed MLS epoch
    /// exporters (`[(epoch_u32, exporter_32B)]`). Reassembles video + FEC, decrypts
    /// stream audio and per-speaker voice audio (strictly enforcing `FLAG_NO_CLIP`
    /// with retroactive purge), writes a playable faststart MP4 to the local cache
    /// directory, and registers the separated tracks in `recent_clips` so the Clip
    /// Trimmer & Per-Speaker Audio Mixer opens it identically to a local clip.
    pub fn import_server_dvr_clip(
        &self,
        dvr_path: &Path,
        epochs: &[(u32, [u8; 32])],
        meta: &ServerDvrClipMeta,
    ) -> Result<SavedClipInfo, String> {
        use std::io::Read as _;

        use super::frame_crypto::{
            open_annotation_with_exporter, open_audio_with_exporter, open_video_frame_with_exporter,
            Kind, PACKET_TYPE_ANNOTATION_SEALED, PACKET_TYPE_AUDIO_SEALED,
            PACKET_TYPE_STREAM_AUDIO_SEALED, PACKET_TYPE_VIDEO_SEALED,
        };
        use super::packet::{UdpAudioPacket, PACKET_TYPE_AUDIO, PACKET_TYPE_STREAM_AUDIO};
        use super::pipeline::{FLAG_NO_CLIP, FLAG_SILENCE, FLAG_STEREO};
        use super::video_packet::{
            FecFragment, VideoFragment, PACKET_TYPE_FEC, PACKET_TYPE_VIDEO, WIRE_DESCRIPTION_MAGIC,
        };
        use super::video_receiver::VideoReceiver;

        let mut file = std::fs::File::open(dvr_path)
            .map_err(|e| format!("Failed to open server clip file: {e}"))?;
        let mut magic = [0u8; 8];
        file.read_exact(&mut magic)
            .map_err(|_| "Server clip file is truncated or invalid.".to_string())?;
        if &magic != b"DCDVR1\0\0" {
            return Err("Unsupported server clip file format.".into());
        }

        let epoch_map: HashMap<u32, [u8; 32]> = epochs.iter().copied().collect();
        let mut receiver = VideoReceiver::new();
        let mut ready = Vec::new();

        let mut detected_codec = ClipVideoCodec::from_wire_byte(meta.codec_wire);
        let mut video_frames: Vec<VideoInputFrame> = Vec::new();
        let mut stream_audio: Vec<BufferedOpusPacket> = Vec::new();
        let mut voice_by_uid: BTreeMap<i64, Vec<BufferedOpusPacket>> = BTreeMap::new();
        let mut opted_out_uids: HashSet<i64> = HashSet::new();
        let mut silence_break_by_uid: HashMap<i64, Option<u16>> = HashMap::new();
        let mut annotations: Vec<ClipAnnotationEvent> = Vec::new();

        let mut hdr = [0u8; 19];
        let mut raw = Vec::with_capacity(1400);

        loop {
            match file.read_exact(&mut hdr) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(format!("Failed reading server clip file: {e}")),
            }
            // Note: annotation records may carry negative `ts_us` (pre-clip pinned shapes).
            let ts_us = i64::from_le_bytes(hdr[0..8].try_into().unwrap());
            let pkt_type = hdr[8];
            let sender_uid = i64::from_le_bytes(hdr[9..17].try_into().unwrap());
            let len = u16::from_le_bytes([hdr[17], hdr[18]]) as usize;
            let max_len = if pkt_type == PACKET_TYPE_ANNOTATION_SEALED {
                16_400
            } else {
                1600
            };
            if len == 0 || len > max_len {
                continue;
            }
            raw.resize(len, 0);
            if file.read_exact(&mut raw).is_err() {
                break;
            }

            match pkt_type {
                PACKET_TYPE_VIDEO_SEALED | PACKET_TYPE_VIDEO | PACKET_TYPE_FEC => {
                    if pkt_type == PACKET_TYPE_FEC {
                        if let Some(fec) = FecFragment::parse(&raw) {
                            receiver.process_fec(&fec, &mut ready);
                        }
                    } else if let Some(frag) = VideoFragment::parse(&raw) {
                        receiver.process_fragment(&frag, &mut ready);
                    }
                    for frame in ready.drain(..) {
                        let codec_opt = ClipVideoCodec::from_wire_byte(frame.codec);
                        if detected_codec.is_none() {
                            detected_codec = codec_opt;
                        }
                        let plain_bytes = if pkt_type == PACKET_TYPE_VIDEO {
                            frame.data.to_vec()
                        } else {
                            let bytes: &[u8] = &frame.data;
                            if bytes.len() < 4 {
                                continue;
                            }
                            let epoch = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                            let Some(exporter) = epoch_map.get(&epoch) else {
                                continue;
                            };
                            let Some(opened) = open_video_frame_with_exporter(
                                exporter,
                                &frame.streamer_id,
                                frame.frame_id,
                                frame.is_keyframe,
                                frame.codec,
                                bytes,
                            ) else {
                                continue;
                            };
                            opened
                        };

                        // Strip optional in-band decoder description (`WIRE_DESCRIPTION_MAGIC`).
                        let (data, description) = if plain_bytes.len() >= 8
                            && plain_bytes[0..4] == WIRE_DESCRIPTION_MAGIC
                        {
                            let desc_len = u32::from_be_bytes(plain_bytes[4..8].try_into().unwrap()) as usize;
                            if 8 + desc_len <= plain_bytes.len() {
                                (
                                    Arc::<[u8]>::from(&plain_bytes[8 + desc_len..]),
                                    Some(Arc::<[u8]>::from(&plain_bytes[8..8 + desc_len])),
                                )
                            } else {
                                (Arc::<[u8]>::from(plain_bytes.as_slice()), None)
                            }
                        } else {
                            (Arc::<[u8]>::from(plain_bytes.as_slice()), None)
                        };

                        video_frames.push(VideoInputFrame {
                            pts_us: ts_us,
                            is_keyframe: frame.is_keyframe,
                            data,
                            description,
                        });
                    }
                }
                PACKET_TYPE_STREAM_AUDIO_SEALED | PACKET_TYPE_STREAM_AUDIO => {
                    let Some(pkt) = UdpAudioPacket::from_bytes(&raw) else { continue };
                    let sender_str = pkt.sender_id_str();
                    let payload = pkt.payload_data();
                    let opus = if pkt_type == PACKET_TYPE_STREAM_AUDIO {
                        payload.to_vec()
                    } else {
                        if payload.len() < 4 { continue; }
                        let epoch = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                        let Some(exporter) = epoch_map.get(&epoch) else { continue };
                        let Some(opened) = open_audio_with_exporter(
                            exporter,
                            Kind::StreamAudio,
                            &sender_str,
                            pkt.sequence,
                            payload,
                        ) else { continue };
                        opened
                    };
                    if !opus.is_empty() {
                        stream_audio.push(BufferedOpusPacket {
                            pts_us: ts_us,
                            seq: Some(pkt.sequence),
                            stereo: true,
                            talkspurt_break: false,
                            break_after_seq: None,
                            frequency: 0,
                            opus,
                        });
                    }
                }
                PACKET_TYPE_AUDIO_SEALED | PACKET_TYPE_AUDIO | 33..=41 => {
                    if sender_uid <= 0 || opted_out_uids.contains(&sender_uid) {
                        continue;
                    }
                    let frequency: u8 = if (33..=41).contains(&pkt_type) {
                        pkt_type - 32
                    } else {
                        0
                    };
                    let Some(pkt) = UdpAudioPacket::from_bytes(&raw) else { continue };
                    let sender_str = pkt.sender_id_str();
                    let payload = pkt.payload_data();
                    let opened = if pkt_type == PACKET_TYPE_AUDIO {
                        payload.to_vec()
                    } else {
                        if payload.len() < 4 { continue; }
                        let epoch = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                        let Some(exporter) = epoch_map.get(&epoch) else { continue };
                        let Some(plain) = open_audio_with_exporter(
                            exporter,
                            Kind::Voice,
                            &sender_str,
                            pkt.sequence,
                            payload,
                        ) else { continue };
                        plain
                    };
                    let (flags, opus_data) = if opened.len() > 1 {
                        (opened[0], &opened[1..])
                    } else {
                        (0u8, opened.as_slice())
                    };
                    // Cryptographic ground-truth opt-out enforcement (retroactive purge).
                    if flags & FLAG_NO_CLIP != 0 {
                        opted_out_uids.insert(sender_uid);
                        voice_by_uid.remove(&sender_uid);
                        continue;
                    }
                    if flags & FLAG_SILENCE != 0 || opus_data.is_empty() {
                        silence_break_by_uid.insert(sender_uid, Some(pkt.sequence));
                        continue;
                    }
                    let break_seq = silence_break_by_uid.remove(&sender_uid).flatten();
                    voice_by_uid.entry(sender_uid).or_default().push(BufferedOpusPacket {
                        pts_us: ts_us,
                        seq: Some(pkt.sequence),
                        stereo: flags & FLAG_STEREO != 0,
                        talkspurt_break: break_seq.is_some(),
                        break_after_seq: break_seq,
                        frequency,
                        opus: opus_data.to_vec(),
                    });
                }
                PACKET_TYPE_ANNOTATION_SEALED => {
                    // Format: [target_uid: i64 LE][seq: u64 LE][mls_sealed_payload...]
                    if sender_uid <= 0 || raw.len() < 16 + 4 {
                        continue;
                    }
                    let target_uid = i64::from_le_bytes(raw[0..8].try_into().unwrap());
                    let seq = u64::from_le_bytes(raw[8..16].try_into().unwrap());
                    let sealed = &raw[16..];
                    let epoch = u32::from_le_bytes(sealed[0..4].try_into().unwrap());
                    let Some(exporter) = epoch_map.get(&epoch) else {
                        continue;
                    };
                    let sender_str = sender_uid.to_string();
                    let Some(body) = open_annotation_with_exporter(
                        exporter,
                        &sender_str,
                        sender_uid,
                        meta.streamer_uid,
                        target_uid,
                        seq,
                        sealed,
                    ) else {
                        continue;
                    };
                    if !body.is_empty() {
                        annotations.push(ClipAnnotationEvent {
                            pts_us: ts_us,
                            from_uid: sender_uid,
                            body,
                        });
                    }
                }
                _ => {}
            }
        }

        let codec = detected_codec.ok_or_else(|| "Unsupported or missing video codec in server clip.".to_string())?;
        let first_key = video_frames
            .iter()
            .position(|f| f.is_keyframe)
            .ok_or_else(|| "Server clip could not be decrypted (no decryptable keyframe found).".to_string())?;
        let frames: Vec<VideoInputFrame> = video_frames[first_key..].to_vec();
        if frames.is_empty() {
            return Err("Server clip contains no video frames.".into());
        }

        // Normalize timestamps so the first keyframe sits at t = 0.
        let base_us = frames[0].pts_us;
        let norm_frames: Vec<VideoInputFrame> = frames
            .into_iter()
            .map(|mut f| {
                f.pts_us = (f.pts_us - base_us).max(0);
                f
            })
            .collect();
        let last_pts_us = norm_frames.last().map_or(0, |f| f.pts_us) as u64;
        let duration_us = mp4_mux::compute_video_duration_us(&norm_frames)
            .max(last_pts_us + 33_333)
            .max(100_000);
        let duration_ms = duration_us / 1000;

        let norm_stream_audio: Vec<BufferedOpusPacket> = stream_audio
            .into_iter()
            .filter(|p| p.pts_us >= base_us - 20_000)
            .map(|mut p| {
                p.pts_us -= base_us;
                p
            })
            .collect();

        let mut norm_voice: BTreeMap<i64, Vec<BufferedOpusPacket>> = BTreeMap::new();
        for (uid, pkts) in voice_by_uid {
            if opted_out_uids.contains(&uid) {
                continue;
            }
            let kept: Vec<BufferedOpusPacket> = pkts
                .into_iter()
                .filter(|p| p.pts_us >= base_us - 20_000)
                .map(|mut p| {
                    p.pts_us -= base_us;
                    p
                })
                .collect();
            if !kept.is_empty() {
                norm_voice.insert(uid, kept);
            }
        }

        let keyframe_ms: Vec<u64> = norm_frames
            .iter()
            .filter(|f| f.is_keyframe)
            .map(|f| (f.pts_us.max(0) as u64) / 1000)
            .collect();

        let mut speakers: Vec<ClipSpeakerInfo> = Vec::new();
        for (uid, pkts) in &norm_voice {
            speakers.push(ClipSpeakerInfo {
                uid: *uid,
                is_self: *uid == meta.own_uid,
                opted_out: false,
                spans: compute_speech_spans(pkts, duration_ms),
                frequencies: collect_packet_frequencies(pkts),
            });
        }
        for uid in &opted_out_uids {
            speakers.push(ClipSpeakerInfo {
                uid: *uid,
                is_self: *uid == meta.own_uid,
                opted_out: true,
                spans: Vec::new(),
                frequencies: Vec::new(),
            });
        }

        let settings = self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let muted = HashSet::new();
        let audio_tracks = build_audio_tracks(
            duration_us,
            &norm_stream_audio,
            &norm_voice,
            true,
            settings.include_voice,
            &muted,
            ClipExportTracks::Single,
        )?;

        let out_dir = std::env::temp_dir().join("decibell-server-clips");
        let _ = std::fs::create_dir_all(&out_dir);
        let temp_seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let filename = format!("server_clip_{}_{temp_seq}.mp4", meta.server_clip_id);
        let dest_path = out_dir.join(&filename);
        let tmp_path = out_dir.join(format!(".{filename}.tmp"));

        let file_size_bytes = match mp4_mux::write_mp4(
            &tmp_path,
            codec,
            meta.width.max(16),
            meta.height.max(16),
            &norm_frames,
            &audio_tracks,
        ) {
            Ok(sz) => sz,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e);
            }
        };
        replace_file_with_retry(&tmp_path, &dest_path)?;

        let norm_annotations: Vec<ClipAnnotationEvent> = annotations
            .into_iter()
            .filter(|a| a.pts_us <= base_us + (duration_us as i64) + 200_000)
            .map(|mut a| {
                a.pts_us -= base_us;
                a
            })
            .collect();
        let annotators = compute_annotators(&norm_annotations, duration_ms, meta.own_uid);

        let clip_id = NEXT_CLIP_ID.fetch_add(1, Ordering::Relaxed);
        let info = SavedClipInfo {
            clip_id,
            path: dest_path.to_string_lossy().into_owned(),
            filename,
            source_kind: if meta.streamer_uid == meta.own_uid {
                ClipSourceKind::OwnStream
            } else {
                ClipSourceKind::WatchedStream
            },
            streamer_uid: meta.streamer_uid,
            source_label: meta.source_label.clone(),
            duration_ms,
            file_size_bytes,
            width: meta.width.max(16),
            height: meta.height.max(16),
            has_stream_audio: !norm_stream_audio.is_empty(),
            include_voice_default: settings.include_voice,
            export_tracks: settings.export_tracks,
            keyframe_ms,
            frequencies: collect_all_speaker_frequencies(&speakers),
            speakers,
            annotators,
        };

        let mut recent = self.recent_clips.lock().unwrap_or_else(|e| e.into_inner());
        recent.push_back(RecentClipData {
            info: info.clone(),
            stream_audio: norm_stream_audio,
            voice_by_uid: norm_voice,
            annotations: norm_annotations,
        });
        while recent.len() > MAX_RECENT_CLIPS {
            recent.pop_front();
        }
        Ok(info)
    }

    fn take_snapshot(&self, kind: ClipSourceKind) -> Result<ClipSnapshot, String> {
        // Acquire locks in canonical order: settings -> (own_stream | focused_stream) -> voice_peers.
        let settings = self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let stream_guard = match kind {
            ClipSourceKind::OwnStream => self.own_stream.lock().unwrap_or_else(|e| e.into_inner()),
            ClipSourceKind::WatchedStream => self.focused_stream.lock().unwrap_or_else(|e| e.into_inner()),
        };
        let buf = stream_guard.as_ref().ok_or_else(|| match kind {
            ClipSourceKind::OwnStream => "No active screen share to clip.".to_string(),
            ClipSourceKind::WatchedStream => "No focused watched stream to clip.".to_string(),
        })?;
        let Some(codec) = buf.codec else {
            return Err("No video frames captured yet for this stream.".into());
        };
        if buf.frames.is_empty() {
            return Err("No video frames captured yet for this stream.".into());
        }

        // Choose the latest keyframe that still gives >= duration_secs (or the oldest keyframe if
        // the stream has been running for less than duration_secs) in O(K).
        let target_us = (settings.duration_secs.clamp(5, 120) as i64) * 1_000_000;
        let newest_pts = buf.frames.back().unwrap().pts_us;
        let desired_start = newest_pts - target_us;

        let mut start_idx = 0usize;
        for &kf_seq in &buf.keyframe_seqs {
            let idx = (kf_seq - buf.head_seq) as usize;
            if buf.frames[idx].pts_us <= desired_start {
                start_idx = idx;
            }
        }
        // Guarantee we start on a keyframe.
        if !buf.frames[start_idx].is_keyframe {
            start_idx = buf
                .keyframe_seqs
                .front()
                .map(|&s| (s - buf.head_seq) as usize)
                .ok_or_else(|| "Waiting for the first keyframe before clipping.".to_string())?;
        }

        let clip_start_us = buf.frames[start_idx].pts_us;
        let clip_end_us = newest_pts;

        let mut frames = Vec::with_capacity(buf.frames.len() - start_idx);
        let mut keyframe_ms = Vec::with_capacity(buf.keyframe_seqs.len());
        for f in buf.frames.iter().skip(start_idx) {
            let rel_us = (f.pts_us - clip_start_us).max(0);
            if f.is_keyframe {
                keyframe_ms.push((rel_us / 1000) as u64);
            }
            // Zero-copy Arc clone for video payloads!
            frames.push(VideoInputFrame {
                pts_us: rel_us,
                is_keyframe: f.is_keyframe,
                data: Arc::clone(&f.data),
                description: f.description.as_ref().map(Arc::clone),
            });
        }
        // Match the MP4 muxer's exact total duration (including the final frame's display
        // duration `fallback_delta`) so `SavedClipInfo.duration_ms`, audio tracks, and
        // un-trimmed re-exports never drop the last video frame.
        let duration_us = mp4_mux::compute_video_duration_us(&frames)
            .max((clip_end_us - clip_start_us).max(33_333) as u64);

        let stream_audio: Vec<BufferedOpusPacket> = buf
            .stream_audio
            .iter()
            .filter(|p| p.pts_us >= clip_start_us - 20_000 && p.pts_us <= clip_end_us)
            .map(|p| BufferedOpusPacket {
                pts_us: p.pts_us - clip_start_us,
                seq: p.seq,
                stereo: true,
                talkspurt_break: p.talkspurt_break,
                break_after_seq: p.break_after_seq,
                frequency: 0,
                opus: p.opus.clone(),
            })
            .collect();

        let annotations: Vec<ClipAnnotationEvent> = buf
            .annotations
            .iter()
            .filter(|a| a.pts_us <= clip_end_us + 200_000)
            .map(|a| ClipAnnotationEvent {
                pts_us: a.pts_us - clip_start_us,
                from_uid: a.from_uid,
                body: a.body.clone(),
            })
            .collect();
        let own_uid = self.own_uid.load(Ordering::Relaxed);
        let annotators = compute_annotators(&annotations, duration_us / 1000, own_uid);

        let streamer_uid = buf.streamer_uid;
        let source_label = buf.source_label.clone();
        let width = buf.width;
        let height = buf.height;
        drop(stream_guard);

        let mut peers = self.voice_peers.lock().unwrap_or_else(|e| e.into_inner());
        let mut voice_by_uid: BTreeMap<i64, Vec<BufferedOpusPacket>> = BTreeMap::new();
        let mut speakers = Vec::new();
        for (&uid, peer) in peers.iter() {
            if peer.opted_out {
                // Only list opted-out peers who were active within/near the clip window.
                if peer.last_seen_us >= clip_start_us - 5_000_000 {
                    speakers.push(ClipSpeakerInfo {
                        uid,
                        is_self: peer.is_self,
                        opted_out: true,
                        spans: Vec::new(),
                        frequencies: Vec::new(),
                    });
                }
                continue;
            }
            let pkts: Vec<BufferedOpusPacket> = peer
                .packets
                .iter()
                .filter(|p| p.pts_us >= clip_start_us - 20_000 && p.pts_us <= clip_end_us)
                .map(|p| BufferedOpusPacket {
                    pts_us: p.pts_us - clip_start_us,
                    seq: p.seq,
                    stereo: p.stereo,
                    talkspurt_break: p.talkspurt_break,
                    break_after_seq: p.break_after_seq,
                    frequency: p.frequency,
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
                frequencies: collect_packet_frequencies(&pkts),
            });
            voice_by_uid.insert(uid, pkts);
        }
        // Periodically prune departed/silent peers that have fallen completely behind the buffer.
        let prune_before = self.oldest_video_pts_lockfree(clip_end_us) - 10_000_000;
        peers.retain(|_, p| p.last_seen_us >= prune_before);
        drop(peers);

        // Sort speakers: self first, then opted-in by uid, then opted-out.
        speakers.sort_by_key(|s| (s.opted_out, !s.is_self, s.uid));

        Ok(ClipSnapshot {
            source_kind: kind,
            streamer_uid,
            source_label,
            width,
            height,
            codec,
            frames,
            duration_us,
            keyframe_ms,
            stream_audio,
            voice_by_uid,
            speakers,
            annotations,
            annotators,
            settings,
        })
    }
}

/// Atomically move `tmp_path` into `dest_path`, retrying briefly on Windows sharing violations
/// (e.g. while an embedded video player finishes releasing a handle to the overwritten clip).
/// Never pre-deletes `dest_path`, so the original clip remains intact if replacement fails.
fn replace_file_with_retry(tmp_path: &Path, dest_path: &Path) -> Result<(), String> {
    let mut last_err = None;
    // Retry up to ~2.5 s so Windows audio/demux handle release (`Control::close` settle)
    // never causes spurious sharing-violation errors on in-place clip overwrites.
    for attempt in 0..25u32 {
        match std::fs::rename(tmp_path, dest_path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let is_retryable = e.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(e.raw_os_error(), Some(5 | 32 | 33));
                last_err = Some(e);
                if is_retryable && attempt < 24 {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                break;
            }
        }
    }
    let _ = std::fs::remove_file(tmp_path);
    Err(format!(
        "replace {}: {}",
        dest_path.display(),
        last_err.map_or_else(|| "unknown error".into(), |e| e.to_string())
    ))
}

/// Remove temporary clip preview WAVs and chat-share MP4s older than 24 hours.
pub fn cleanup_stale_temp_files() {
    let max_age = Duration::from_secs(24 * 3600);
    let now = SystemTime::now();
    for subdir in ["decibell-clip-preview", "decibell-clip-shares"] {
        let dir = std::env::temp_dir().join(subdir);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if now.duration_since(modified).is_ok_and(|age| age > max_age) {
                let _ = std::fs::remove_file(&path);
            }
        }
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
///
/// Uses sequence-paced talkspurt placement:
/// - Locally reorders out-of-order UDP packets within a short lookback window.
/// - Anchors the start of each talkspurt to wall-clock `pts_us`, then advances contiguous
///   sequence-numbered packets (`seq_diff == 1`, within ±100 ms of wall clock) by exact 960
///   samples so UDP jitter, bursts, and VAD pre-roll frames never overlap or introduce clicks.
/// - Preserves natural pauses (> 100 ms) and skips leading samples cleanly when a packet starts
///   slightly before `t = 0` (`pts_us < 0`).
fn accumulate_opus_stream(
    packets: &[BufferedOpusPacket],
    out_stereo: &mut [f32],
    total_frames: usize,
) {
    if packets.is_empty() || total_frames == 0 {
        return;
    }

    // Build an index order with bounded local reordering for out-of-order UDP sequence numbers.
    // Carry `breaks` by position so when a reordered pre-roll packet swaps ahead of the packet
    // that arrived first after silence, the talkspurt boundary stays on the earliest packet.
    let mut order: Vec<usize> = (0..packets.len()).collect();
    let mut breaks: Vec<bool> = packets.iter().map(|p| p.talkspurt_break).collect();
    let mut break_after: Vec<Option<u16>> = packets.iter().map(|p| p.break_after_seq).collect();
    for i in 1..order.len() {
        let mut j = i;
        let max_back = i.saturating_sub(16);
        while j > max_back {
            let prev = &packets[order[j - 1]];
            let curr = &packets[order[j]];
            let swap_diff = match (prev.seq, curr.seq) {
                (Some(ps), Some(cs)) if (curr.pts_us - prev.pts_us).abs() <= 250_000 => {
                    let diff = cs.wrapping_sub(ps) as i16;
                    if diff < 0 && diff > -64 {
                        Some(diff)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(diff) = swap_diff {
                order.swap(j - 1, j);
                let curr_after_silence = if let Some(sil_seq) = break_after[j - 1] {
                    curr.seq
                        .is_some_and(|cs| (cs.wrapping_sub(sil_seq) as i16) > 0)
                } else {
                    diff == -1 || breaks[j]
                };
                if breaks[j - 1] && curr_after_silence {
                    // Reordered post-silence frame (including 3-packet `[seq+2, seq, seq+1]`
                    // bursts): keep the talkspurt boundary on the earliest post-silence packet.
                    breaks[j - 1] = true;
                    break_after[j - 1] = break_after[j - 1].or(break_after[j]);
                    breaks[j] = false;
                    break_after[j] = None;
                } else {
                    // Late pre-silence frame swapping across a silence gap: preserve each
                    // packet's own break flag so the post-silence packet still resets cleanly.
                    breaks.swap(j - 1, j);
                    break_after.swap(j - 1, j);
                }
                j -= 1;
            } else {
                break;
            }
        }
    }

    let mut mono_dec: Option<OpusDecoder> = None;
    let mut stereo_dec: Option<StereoOpusDecoder> = None;
    let mut mono_pcm = [0i16; FRAME_SIZE];
    let mut stereo_pcm = [0i16; STEREO_FRAME_SAMPLES];

    const CONTIGUOUS_DRIFT_SAMPLES: i64 = 4_800; // ±100 ms at 48 kHz
    let mut prev_end_signed: Option<i64> = None;
    let mut prev_seq: Option<u16> = None;
    let mut prev_pts_us: Option<i64> = None;
    let mut prev_stereo: Option<bool> = None;

    let mix_stereo = |out: &mut [f32], pcm: &[i16], samples_per_ch: usize, start: i64| {
        let skip = if start < 0 { (-start) as usize } else { 0 };
        let dst_start = start.max(0) as usize;
        if skip < samples_per_ch && dst_start < total_frames {
            let copy_frames = (samples_per_ch - skip).min(total_frames - dst_start);
            for i in 0..copy_frames {
                let src = (skip + i) * 2;
                let dst = (dst_start + i) * 2;
                out[dst] += pcm[src] as f32 / 32768.0;
                out[dst + 1] += pcm[src + 1] as f32 / 32768.0;
            }
        }
    };
    let mix_mono = |out: &mut [f32], pcm: &[i16], samples: usize, start: i64| {
        let skip = if start < 0 { (-start) as usize } else { 0 };
        let dst_start = start.max(0) as usize;
        if skip < samples && dst_start < total_frames {
            let copy_frames = (samples - skip).min(total_frames - dst_start);
            for i in 0..copy_frames {
                let v = pcm[skip + i] as f32 / 32768.0;
                let dst = (dst_start + i) * 2;
                out[dst] += v;
                out[dst + 1] += v;
            }
        }
    };

    let mut pending_break = false;
    for (pos, idx) in order.into_iter().enumerate() {
        let pkt = &packets[idx];
        let format_changed = prev_stereo.is_some_and(|ps| ps != pkt.stereo);
        let is_break = breaks[pos] || pending_break || format_changed;
        let wall_offset = (pkt.pts_us * SAMPLE_RATE as i64) / 1_000_000;
        // (start_sample, missing_slots_before_pkt): earlier slots use PLC, last slot uses FEC.
        let mut recovery_span: Option<(i64, usize)> = None;
        let mut reset_decoder = format_changed;
        let signed_start = match prev_end_signed {
            None => wall_offset,
            Some(prev_end) => {
                // Always run duplicate/late suppression BEFORE talkspurt-break handling so a
                // duplicate packet arriving after silence never decodes twice.
                if let (Some(ps), Some(cs)) = (prev_seq, pkt.seq) {
                    let seq_diff = cs.wrapping_sub(ps) as i16;
                    if seq_diff <= 0
                        && prev_pts_us.is_some_and(|pp| (pkt.pts_us - pp).abs() <= 250_000)
                    {
                        pending_break |= breaks[pos];
                        continue;
                    }
                }
                if is_break {
                    // One or more `FLAG_SILENCE` fade-out/keepalive frames or a mono<->stereo
                    // format switch preceded this packet: anchor cleanly to wall clock and
                    // reset decoder state instead of synthesizing PLC/FEC across silence.
                    reset_decoder = true;
                    wall_offset.max(prev_end)
                } else {
                    let start = match (prev_seq, pkt.seq) {
                        (Some(ps), Some(cs)) => {
                            let seq_diff = cs.wrapping_sub(ps) as i16;
                            if seq_diff == 1 && (wall_offset - prev_end).abs() <= CONTIGUOUS_DRIFT_SAMPLES {
                                prev_end
                            } else if (2..=4).contains(&seq_diff) {
                                let missing = (seq_diff - 1) as usize;
                                let predicted = prev_end + (missing as i64) * OPUS_FRAME_SAMPLES as i64;
                                if (wall_offset - predicted).abs() <= CONTIGUOUS_DRIFT_SAMPLES {
                                    recovery_span = Some((prev_end, missing));
                                    predicted
                                } else {
                                    wall_offset.max(prev_end)
                                }
                            } else {
                                wall_offset.max(prev_end)
                            }
                        }
                        _ => {
                            if wall_offset >= prev_end - 1_920 && wall_offset <= prev_end + 2_880 {
                                prev_end
                            } else {
                                wall_offset.max(prev_end)
                            }
                        }
                    };
                    if recovery_span.is_none() && start > prev_end + CONTIGUOUS_DRIFT_SAMPLES {
                        reset_decoder = true;
                    }
                    start
                }
            }
        };

        if signed_start >= total_frames as i64
            && recovery_span.is_none_or(|(s, _)| s >= total_frames as i64)
        {
            continue;
        }

        let decoded_frames = if pkt.stereo {
            let dec = match stereo_dec.as_mut() {
                Some(d) => d,
                None => match StereoOpusDecoder::new() {
                    Ok(d) => stereo_dec.insert(d),
                    Err(_) => return,
                },
            };
            if reset_decoder {
                dec.reset();
            }
            if let Some((mut slot_start, missing)) = recovery_span {
                // PLC for any earlier missing frames in a 2-3 packet burst, then LBRR FEC for
                // the slot immediately preceding `pkt`.
                for _ in 0..missing.saturating_sub(1) {
                    if let Ok(n) = dec.decode(&[], &mut stereo_pcm) {
                        mix_stereo(out_stereo, &stereo_pcm, n, slot_start);
                    }
                    slot_start += OPUS_FRAME_SAMPLES as i64;
                }
                if let Ok(n) = dec.decode_fec(&pkt.opus, &mut stereo_pcm) {
                    mix_stereo(out_stereo, &stereo_pcm, n, slot_start);
                }
            }
            match dec.decode(&pkt.opus, &mut stereo_pcm) {
                Ok(samples_per_ch) => {
                    mix_stereo(out_stereo, &stereo_pcm, samples_per_ch, signed_start);
                    samples_per_ch
                }
                Err(_) => {
                    pending_break |= is_break;
                    continue;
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
            if reset_decoder {
                dec.reset();
            }
            if let Some((mut slot_start, missing)) = recovery_span {
                for _ in 0..missing.saturating_sub(1) {
                    if let Ok(n) = dec.decode(&[], &mut mono_pcm) {
                        mix_mono(out_stereo, &mono_pcm, n, slot_start);
                    }
                    slot_start += OPUS_FRAME_SAMPLES as i64;
                }
                if let Ok(n) = dec.decode_fec(&pkt.opus, &mut mono_pcm) {
                    mix_mono(out_stereo, &mono_pcm, n, slot_start);
                }
            }
            match dec.decode(&pkt.opus, &mut mono_pcm) {
                Ok(samples) => {
                    mix_mono(out_stereo, &mono_pcm, samples, signed_start);
                    samples
                }
                Err(_) => {
                    pending_break |= is_break;
                    continue;
                }
            }
        };

        pending_break = false;
        prev_end_signed = Some(signed_start + decoded_frames as i64);
        prev_seq = pkt.seq;
        prev_pts_us = Some(pkt.pts_us);
        prev_stereo = Some(pkt.stereo);
    }
}

fn collect_packet_frequencies(packets: &[BufferedOpusPacket]) -> Vec<u8> {
    let mut mask = 0u16;
    for p in packets {
        if p.frequency <= 9 {
            mask |= 1u16 << p.frequency;
        }
    }
    (0u8..=9).filter(|&f| (mask & (1u16 << f)) != 0).collect()
}

fn collect_all_speaker_frequencies(speakers: &[ClipSpeakerInfo]) -> Vec<u8> {
    let mut mask = 0u16;
    for sp in speakers {
        for &f in &sp.frequencies {
            if f <= 9 {
                mask |= 1u16 << f;
            }
        }
    }
    (0u8..=9).filter(|&f| (mask & (1u16 << f)) != 0).collect()
}

fn padded_audio_frames(duration_us: u64) -> usize {
    let total_frames = ((duration_us * AUDIO_TIMESCALE as u64) / 1_000_000)
        .max(OPUS_FRAME_SAMPLES as u64) as usize;
    total_frames.div_ceil(OPUS_FRAME_SAMPLES as usize) * OPUS_FRAME_SAMPLES as usize
}

#[inline]
fn f32_to_i16_sample(s: f32) -> i16 {
    (soft_limit(s) * 32767.0).round().clamp(-32768.0, 32767.0) as i16
}

fn mix_timeline_f32(
    duration_us: u64,
    stream_audio: &[BufferedOpusPacket],
    voice_by_uid: &BTreeMap<i64, Vec<BufferedOpusPacket>>,
    muted_uids: &HashSet<i64>,
) -> Vec<f32> {
    let padded_frames = padded_audio_frames(duration_us);
    let mut acc = vec![0.0f32; padded_frames * 2];

    accumulate_opus_stream(stream_audio, &mut acc, padded_frames);
    for (uid, pkts) in voice_by_uid {
        if muted_uids.contains(uid) {
            continue;
        }
        accumulate_opus_stream(pkts, &mut acc, padded_frames);
    }

    acc
}

fn encode_stereo_f32_to_opus(acc: &[f32]) -> Result<Vec<Vec<u8>>, String> {
    let encoder = StereoOpusEncoder::new_offline(CLIP_AUDIO_BITRATE_BPS)?;
    let mut out_buf = [0u8; MAX_OPUS_FRAME_SIZE];
    let mut frame_i16 = [0i16; STEREO_FRAME_SAMPLES];
    let mut packets = Vec::with_capacity(acc.len() / STEREO_FRAME_SAMPLES + 1);
    for chunk in acc.chunks(STEREO_FRAME_SAMPLES) {
        for (dst, &s) in frame_i16.iter_mut().zip(chunk.iter()) {
            *dst = f32_to_i16_sample(s);
        }
        if chunk.len() < STEREO_FRAME_SAMPLES {
            frame_i16[chunk.len()..].fill(0);
        }
        let len = encoder.encode(&frame_i16, &mut out_buf)?;
        packets.push(out_buf[..len].to_vec());
    }
    Ok(packets)
}

fn encode_stereo_f32_sum_to_opus(a: &[f32], b: &[f32]) -> Result<Vec<Vec<u8>>, String> {
    let encoder = StereoOpusEncoder::new_offline(CLIP_AUDIO_BITRATE_BPS)?;
    let mut out_buf = [0u8; MAX_OPUS_FRAME_SIZE];
    let mut frame_i16 = [0i16; STEREO_FRAME_SAMPLES];
    let total = a.len().min(b.len());
    let mut packets = Vec::with_capacity(total / STEREO_FRAME_SAMPLES + 1);
    for (ca, cb) in a[..total]
        .chunks(STEREO_FRAME_SAMPLES)
        .zip(b[..total].chunks(STEREO_FRAME_SAMPLES))
    {
        for ((dst, &sa), &sb) in frame_i16.iter_mut().zip(ca.iter()).zip(cb.iter()) {
            *dst = f32_to_i16_sample(sa + sb);
        }
        if ca.len() < STEREO_FRAME_SAMPLES {
            frame_i16[ca.len()..].fill(0);
        }
        let len = encoder.encode(&frame_i16, &mut out_buf)?;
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
            let acc = mix_timeline_f32(duration_us, stream_slice, voice_map, muted_uids);
            let packets = encode_stereo_f32_to_opus(&acc)?;
            tracks.push(OpusAudioTrack {
                name: "Mixed Audio".into(),
                packets,
            });
        }
        ClipExportTracks::Dual => {
            if has_stream {
                let acc = mix_timeline_f32(duration_us, stream_slice, &empty_voice, muted_uids);
                tracks.push(OpusAudioTrack {
                    name: "Stream Audio".into(),
                    packets: encode_stereo_f32_to_opus(&acc)?,
                });
            }
            if has_voice {
                let acc = mix_timeline_f32(duration_us, &[], voice_by_uid, muted_uids);
                tracks.push(OpusAudioTrack {
                    name: "Voice Chat".into(),
                    packets: encode_stereo_f32_to_opus(&acc)?,
                });
            }
        }
        ClipExportTracks::Triple => {
            // Decode stream and voice at most once each; stream-convert f32 -> i16 per 20 ms
            // frame directly into stack buffers (zero full-clip Vec<i16> allocations).
            let padded_frames = padded_audio_frames(duration_us);
            let stream_f32 = if has_stream {
                let mut buf = vec![0.0f32; padded_frames * 2];
                accumulate_opus_stream(stream_slice, &mut buf, padded_frames);
                Some(buf)
            } else {
                None
            };
            let voice_f32 = if has_voice {
                let mut buf = vec![0.0f32; padded_frames * 2];
                for (uid, pkts) in voice_by_uid {
                    if !muted_uids.contains(uid) {
                        accumulate_opus_stream(pkts, &mut buf, padded_frames);
                    }
                }
                Some(buf)
            } else {
                None
            };

            match (stream_f32, voice_f32) {
                (Some(s_buf), Some(v_buf)) => {
                    tracks.push(OpusAudioTrack {
                        name: "Mixed Audio".into(),
                        packets: encode_stereo_f32_sum_to_opus(&s_buf, &v_buf)?,
                    });
                    tracks.push(OpusAudioTrack {
                        name: "Stream Audio".into(),
                        packets: encode_stereo_f32_to_opus(&s_buf)?,
                    });
                    drop(s_buf);
                    tracks.push(OpusAudioTrack {
                        name: "Voice Chat".into(),
                        packets: encode_stereo_f32_to_opus(&v_buf)?,
                    });
                }
                (Some(s_buf), None) => {
                    let encoded = encode_stereo_f32_to_opus(&s_buf)?;
                    tracks.push(OpusAudioTrack {
                        name: "Mixed Audio".into(),
                        packets: encoded.clone(),
                    });
                    tracks.push(OpusAudioTrack {
                        name: "Stream Audio".into(),
                        packets: encoded,
                    });
                }
                (None, Some(v_buf)) => {
                    let encoded = encode_stereo_f32_to_opus(&v_buf)?;
                    tracks.push(OpusAudioTrack {
                        name: "Mixed Audio".into(),
                        packets: encoded.clone(),
                    });
                    tracks.push(OpusAudioTrack {
                        name: "Voice Chat".into(),
                        packets: encoded,
                    });
                }
                (None, None) => {}
            }
        }
    }
    Ok(tracks)
}

fn write_stereo_wav_f32(path: &Path, acc: &[f32]) -> Result<(), String> {
    use std::io::Write;
    let data_bytes = (acc.len() * 2) as u32;
    let mut f = std::fs::File::create(path).map_err(|e| format!("create preview wav: {e}"))?;
    let mut w = std::io::BufWriter::with_capacity(64 * 1024, &mut f);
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
    let mut chunk_bytes = [0u8; 4096];
    for samples in acc.chunks(2048) {
        for (i, &s) in samples.iter().enumerate() {
            let le = f32_to_i16_sample(s).to_le_bytes();
            chunk_bytes[i * 2] = le[0];
            chunk_bytes[i * 2 + 1] = le[1];
        }
        w.write_all(&chunk_bytes[..samples.len() * 2])
            .map_err(|e| e.to_string())?;
    }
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
        let rec = ClipRecorder::new_instance();
        let dir = std::env::temp_dir().join(format!("decibell_clip_privacy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // Enable locally on a dedicated recorder instance.
        {
            *rec.settings.lock().unwrap() = ClipSettings {
                enabled: true,
                duration_secs: 30,
                include_voice: true,
                allow_my_voice: true,
                export_tracks: ClipExportTracks::Triple,
                clips_folder: dir.to_string_lossy().into_owned(),
            };
            rec.own_uid.store(10, Ordering::Relaxed);
            *rec.own_stream.lock().unwrap() =
                Some(StreamBuffer::new("10".into(), 10, "Your Stream".into(), 1920, 1080));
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
            let mut own = rec.own_stream.lock().unwrap();
            let buf = own.as_mut().unwrap();
            buf.push_video(0, ClipVideoCodec::H264, true, &key, None, 30, MAX_STREAM_BUFFER_BYTES);
            buf.push_video(1_000_000, ClipVideoCodec::H264, false, &delta, None, 30, MAX_STREAM_BUFFER_BYTES);
            buf.push_video(2_000_000, ClipVideoCodec::H264, true, &key, None, 30, MAX_STREAM_BUFFER_BYTES);
            buf.push_video(3_000_000, ClipVideoCodec::H264, false, &delta, None, 30, MAX_STREAM_BUFFER_BYTES);
        }
        {
            let mut peers = rec.voice_peers.lock().unwrap();
            // Both peer 20 and peer 30 talk initially.
            for uid in [20i64, 30i64] {
                let peer = peers.entry(uid).or_insert_with(|| VoicePeerBuffer {
                    opted_out: false,
                    opt_out_seq: None,
                    is_self: false,
                    last_silence_seq: None,
                    force_break: false,
                    last_seen_us: 520_000,
                    packets: VecDeque::new(),
                });
                peer.packets.push_back(BufferedOpusPacket {
                    pts_us: 500_000,
                    seq: Some(1),
                    stereo: false,
                    talkspurt_break: false,
                    break_after_seq: None,
                    frequency: 0,
                    opus: pkt.to_vec(),
                });
                peer.packets.push_back(BufferedOpusPacket {
                    pts_us: 520_000,
                    seq: Some(2),
                    stereo: false,
                    talkspurt_break: false,
                    break_after_seq: None,
                    frequency: 0,
                    opus: pkt.to_vec(),
                });
            }
            // Peer 30 turns on FLAG_NO_CLIP -> must purge all packets retroactively!
            if let Some(p30) = peers.get_mut(&30) {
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
                excluded_frequencies: vec![],
                include_annotations: false,
                hidden_annotator_uids: vec![],
                export_tracks: ClipExportTracks::Triple,
                dest_path: None,
                overwrite: false,
                for_share: true,
            })
            .unwrap();
        assert!(Path::new(&edited.path).exists());
        assert_eq!(edited.actual_start_ms, 2000);
        assert!(edited.updated_clip.is_none());

        // In-place overwrite must update recent_clips cache and return updated_clip!
        let overwritten = rec
            .export_edited_clip(&ExportEditedClipRequest {
                clip_id: saved.clip_id,
                start_ms: 2000,
                end_ms: 3000,
                include_stream_audio: false,
                include_voice: true,
                muted_speaker_uids: vec![],
                excluded_frequencies: vec![],
                include_annotations: false,
                hidden_annotator_uids: vec![],
                export_tracks: ClipExportTracks::Single,
                dest_path: None,
                overwrite: true,
                for_share: false,
            })
            .unwrap();
        let upd = overwritten.updated_clip.expect("overwrite must return updated_clip");
        assert_eq!(upd.duration_ms, overwritten.duration_ms);
        assert_eq!(upd.keyframe_ms, vec![0]);
        assert_eq!(rec.recent_clip(saved.clip_id).unwrap().duration_ms, upd.duration_ms);

        let _ = std::fs::remove_file(&edited.path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn param_set_change_resets_video_buffer_cleanly() {
        let mut buf = StreamBuffer::new("1".into(), 1, "Desktop".into(), 1920, 1080);
        let key_a = test_h264_key();
        let delta = test_h264_delta(32);
        // Second keyframe with a different SPS level byte (simulates resolution/encoder change).
        let mut key_b = Vec::new();
        key_b.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x33, 0xAC, 0xD9]);
        key_b.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80]);
        key_b.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0xA0, 0x11, 0x22]);

        buf.push_video(0, ClipVideoCodec::H264, true, &key_a, None, 30, MAX_STREAM_BUFFER_BYTES);
        buf.push_video(33_000, ClipVideoCodec::H264, false, &delta, None, 30, MAX_STREAM_BUFFER_BYTES);
        assert_eq!(buf.frames.len(), 2);

        buf.push_video(66_000, ClipVideoCodec::H264, true, &key_b, None, 30, MAX_STREAM_BUFFER_BYTES);
        assert_eq!(buf.frames.len(), 1);
        assert_eq!(buf.frames.front().unwrap().pts_us, 66_000);
        assert_eq!(buf.keyframe_seqs.len(), 1);
    }

    #[test]
    fn sequence_paced_mixer_handles_preroll_and_out_of_order_without_overlap() {
        let enc = OpusEncoder::new(64_000).unwrap();
        let mut opus_out = [0u8; MAX_OPUS_FRAME_SIZE];
        let mut tone = [0i16; FRAME_SIZE];
        for (i, s) in tone.iter_mut().enumerate() {
            *s = ((i as f32 * 0.1).sin() * 10_000.0) as i16;
        }
        let n = enc.encode(&tone, &mut opus_out).unwrap();
        let pkt = opus_out[..n].to_vec();

        // Simulate VAD pre-roll (seq 10 and seq 11 share identical pts_us = 100_000),
        // followed by out-of-order seq 13 arriving before seq 12, then a 300 ms silence pause
        // before seq 14 at pts_us = 480_000.
        let packets = vec![
            BufferedOpusPacket { pts_us: 100_000, seq: Some(10), stereo: false, talkspurt_break: false, break_after_seq: None, frequency: 0, opus: pkt.clone() },
            BufferedOpusPacket { pts_us: 100_000, seq: Some(11), stereo: false, talkspurt_break: false, break_after_seq: None, frequency: 0, opus: pkt.clone() },
            BufferedOpusPacket { pts_us: 145_000, seq: Some(13), stereo: false, talkspurt_break: false, break_after_seq: None, frequency: 0, opus: pkt.clone() },
            BufferedOpusPacket { pts_us: 140_000, seq: Some(12), stereo: false, talkspurt_break: false, break_after_seq: None, frequency: 0, opus: pkt.clone() },
            BufferedOpusPacket { pts_us: 480_000, seq: Some(14), stereo: false, talkspurt_break: true, break_after_seq: None, frequency: 0, opus: pkt },
        ];
        let total_frames = 48_000; // 1.0 s
        let mut out = vec![0.0f32; total_frames * 2];
        accumulate_opus_stream(&packets, &mut out, total_frames);

        // Talkspurt 1 occupies [100ms, 180ms) = frames [4800, 8640) — non-zero energy across all 4 frames!
        let energy = |start_frame: usize, end_frame: usize| -> f32 {
            out[start_frame * 2..end_frame * 2].iter().map(|v| v * v).sum()
        };
        assert!(energy(4800, 5760) > 0.5, "frame 0 (pre-roll) should be audible");
        assert!(energy(5760, 6720) > 0.5, "frame 1 should follow without overlapping frame 0");
        assert!(energy(6720, 7680) > 0.5, "reordered frame 2 should land at 140ms");
        assert!(energy(7680, 8640) > 0.5, "frame 3 should land at 160ms");
        // Silence gap [200ms, 450ms) = frames [9600, 21600) must remain completely silent!
        assert_eq!(energy(9600, 21600), 0.0, "300ms pause must be preserved");
        // Talkspurt 2 at 480ms = frame 23040 must be audible!
        assert!(energy(23040, 24000) > 0.5, "post-pause frame should re-anchor at 480ms");
    }

    #[test]
    fn import_server_dvr_clip_decrypts_video_and_enforces_no_clip_flag() {
        use std::io::Write as _;
        use super::super::frame_crypto::{
            AudioSealer, EpochKeys, KeyRing, Kind, seal_video_frame,
            PACKET_TYPE_ANNOTATION_SEALED, PACKET_TYPE_AUDIO_SEALED, PACKET_TYPE_VIDEO_SEALED,
        };
        use super::super::packet::UdpAudioPacket;
        use super::super::pipeline::FLAG_NO_CLIP;
        use super::super::video_packet::{UdpVideoPacket, CODEC_H264_HW};

        let exporter = [0x42u8; 32];
        let epoch_keys = EpochKeys::derive(9, &exporter, &["100".into(), "200".into(), "300".into()]);
        let streamer_ring = KeyRing::empty("100").rotated(epoch_keys.clone());
        let speaker_ok_ring = KeyRing::empty("200").rotated(epoch_keys.clone());
        let speaker_optout_ring = KeyRing::empty("300").rotated(epoch_keys);

        let dir = std::env::temp_dir().join(format!("decibell-dcdvr-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let dvr_path = dir.join("sample.dcdvr");
        let mut f = std::fs::File::create(&dvr_path).unwrap();
        f.write_all(b"DCDVR1\0\0").unwrap();

        let write_rec = |f: &mut std::fs::File, ts_us: i64, pkt_type: u8, uid: i64, raw: &[u8]| {
            f.write_all(&ts_us.to_le_bytes()).unwrap();
            f.write_all(&[pkt_type]).unwrap();
            f.write_all(&uid.to_le_bytes()).unwrap();
            f.write_all(&(raw.len() as u16).to_le_bytes()).unwrap();
            f.write_all(raw).unwrap();
        };

        // 2 sealed video frames (keyframe + delta) from uid 100.
        for (idx, (pts, is_kf, payload)) in [
            (0i64, true, test_h264_key()),
            (33_333i64, false, test_h264_delta(24)),
        ]
        .into_iter()
        .enumerate()
        {
            let sealed = seal_video_frame(&streamer_ring, 77, idx as u32, is_kf, CODEC_H264_HW, &payload).unwrap();
            let mut pkt = UdpVideoPacket::new_with_codec("100", idx as u32, 0, 1, is_kf, CODEC_H264_HW, &sealed);
            pkt.packet_type = PACKET_TYPE_VIDEO_SEALED;
            write_rec(&mut f, pts, PACKET_TYPE_VIDEO_SEALED, 100, &pkt.to_bytes());
        }

        // Voice packet from uid 200 (allowed) and uid 300 (FLAG_NO_CLIP).
        let enc = OpusEncoder::new(64_000).unwrap();
        let mut opus_out = [0u8; MAX_OPUS_FRAME_SIZE];
        let n = enc.encode(&[1000i16; FRAME_SIZE], &mut opus_out).unwrap();
        let mut plain_ok = vec![0u8];
        plain_ok.extend_from_slice(&opus_out[..n]);
        let sealed_ok = AudioSealer::new(Kind::Voice).seal(&speaker_ok_ring, 1, &plain_ok).unwrap();
        let udp_ok = UdpAudioPacket::new_typed(PACKET_TYPE_AUDIO_SEALED, "200", 1, &sealed_ok).unwrap();
        write_rec(&mut f, 10_000, PACKET_TYPE_AUDIO_SEALED, 200, &udp_ok.to_bytes());

        let mut plain_no = vec![FLAG_NO_CLIP];
        plain_no.extend_from_slice(&opus_out[..n]);
        let sealed_no = AudioSealer::new(Kind::Voice).seal(&speaker_optout_ring, 1, &plain_no).unwrap();
        let udp_no = UdpAudioPacket::new_typed(PACKET_TYPE_AUDIO_SEALED, "300", 1, &sealed_no).unwrap();
        write_rec(&mut f, 15_000, PACKET_TYPE_AUDIO_SEALED, 300, &udp_no.to_bytes());

        // MLS-sealed annotations:
        // 1) Pre-clip pinned arrow by streamer 100 at ts_us = -20_000_000 (20 s before clip start)
        let pre_body = crate::annotations::AnnotationMsg::StrokeUpdate {
            id: 1,
            kind: crate::annotations::StrokeKind::Arrow,
            pinned: true,
            finished: true,
            color: 0,
            points: vec![(0.1, 0.2), (0.6, 0.4)],
        }
        .encode();
        let sealed_ann_pre = streamer_ring.seal_annotation(100, 100, 0, 1, &pre_body).unwrap();
        let mut ann_rec_pre = Vec::with_capacity(16 + sealed_ann_pre.len());
        ann_rec_pre.extend_from_slice(&0i64.to_le_bytes());
        ann_rec_pre.extend_from_slice(&1u64.to_le_bytes());
        ann_rec_pre.extend_from_slice(&sealed_ann_pre);
        write_rec(&mut f, -20_000_000, PACKET_TYPE_ANNOTATION_SEALED, 100, &ann_rec_pre);

        // 2) Mid-clip text callout by viewer 200 at ts_us = 15_000
        let mid_body = crate::annotations::AnnotationMsg::TextNote {
            id: 5,
            pinned: false,
            color: 2,
            u: 0.4,
            v: 0.5,
            text: "Look here".into(),
        }
        .encode();
        let sealed_ann_mid = speaker_ok_ring.seal_annotation(200, 100, 0, 2, &mid_body).unwrap();
        let mut ann_rec_mid = Vec::with_capacity(16 + sealed_ann_mid.len());
        ann_rec_mid.extend_from_slice(&0i64.to_le_bytes());
        ann_rec_mid.extend_from_slice(&2u64.to_le_bytes());
        ann_rec_mid.extend_from_slice(&sealed_ann_mid);
        write_rec(&mut f, 15_000, PACKET_TYPE_ANNOTATION_SEALED, 200, &ann_rec_mid);
        drop(f);

        let rec = ClipRecorder::new_instance();
        let saved = rec
            .import_server_dvr_clip(
                &dvr_path,
                &[(9u32, exporter)],
                &ServerDvrClipMeta {
                    server_clip_id: 42,
                    streamer_uid: 100,
                    source_label: "Alice".into(),
                    width: 1280,
                    height: 720,
                    codec_wire: CODEC_H264_HW,
                    own_uid: 200,
                },
            )
            .unwrap();

        assert!(saved.file_size_bytes > 100);
        assert!(Path::new(&saved.path).exists());
        let sp_ok = saved.speakers.iter().find(|s| s.uid == 200).expect("uid 200 present");
        assert!(!sp_ok.opted_out);
        let sp_no = saved.speakers.iter().find(|s| s.uid == 300).expect("uid 300 marked opted_out");
        assert!(sp_no.opted_out);
        assert!(sp_no.spans.is_empty(), "opted-out speaker must have zero audio spans");

        // Both the pre-clip pinned streamer annotation and mid-clip viewer text note must survive!
        assert_eq!(saved.annotators.len(), 2, "expected 2 annotators, got {:?}", saved.annotators);
        assert!(saved.annotators.iter().any(|a| a.uid == 100 && !a.is_self));
        assert!(saved.annotators.iter().any(|a| a.uid == 200 && a.is_self));
        let raw_anns = rec.recent_clip_annotations(saved.clip_id);
        assert_eq!(raw_anns.len(), 2);
        assert!(raw_anns.iter().any(|a| a.from_uid == 100 && a.pts_us < 0));
        assert!(raw_anns.iter().any(|a| a.from_uid == 200 && a.pts_us >= 0));

        let _ = std::fs::remove_file(&saved.path);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
