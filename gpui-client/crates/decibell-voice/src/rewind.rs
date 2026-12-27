//! Ephemeral in-memory Live Stream Rewind engine for focused community streams.
//!
//! Design: `docs/superpowers/specs/2026-12-27-live-stream-rewind-design.md`.
//!
//! Invariants:
//! - **Zero idle cost**: nothing in this module is allocated, spawned, or running while
//!   the user is watching Live. A [`RewindSession`] is created only when the user scrubs
//!   back or pauses, and is dropped completely on returning to Live or unfocusing.
//! - **No disk I/O, no MP4 muxing**: fetches standalone 2 s `.dcdvr` segments over the
//!   pinned HTTPS/1.1 keep-alive pool (`decibell-attachments::dvr`), decrypts MLS-sealed
//!   video + stream audio in memory via `decibell-core::media::dvr_decode`, and pushes
//!   directly into `decibell-video`'s low-delay timed decoder (`Stream::set_timing_low_delay`)
//!   + `decibell-media`'s slewed zero-pop audio renderer (`Renderer` / `Feed`).
//! - **Bounded 64 MiB compressed LRU**: caches fetched segments so repeat scrubs inside the
//!   window are instant (`0 ms` network), evicting segments furthest from the playhead first.
//! - **Continuous tailing & pause edge-nudge**: refreshes `/dvr/meta` every 2 s while active
//!   so playback behind live runs smoothly without hitting a wall, and nudges a paused
//!   playhead forward if it reaches the trailing edge of the server's rolling window.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use decibell_attachments::dvr::{DvrFetchError, DvrMeta, DvrSegmentMeta, DvrSegmentPayload};
use decibell_attachments::Attachments;
use decibell_core::media::codec::{StereoOpusDecoder, SAMPLE_RATE as OPUS_RATE, STEREO_FRAME_SAMPLES};
use decibell_core::media::dvr_decode::{DecodedDvrSegment, DvrStreamDecoder};
use decibell_core::media::frame_crypto;
use decibell_media::output::{AudioOutput, OutputStream, renderer_cell};
use decibell_media::render::{CHANNELS, Feed, Shared as AudioShared};
use decibell_video::{Admit, Codec, Packet, Stream, StreamEvent, TimedFrame, TimedPush, Timing, VideoHub, Viewer};

/// Hard ceiling for the ephemeral compressed segment cache while rewound.
pub const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Scrub release within this distance of the live edge snaps directly back to Live.
pub const LIVE_SNAP_MS: u64 = 750;
/// Periodic `/dvr/meta` refresh cadence while actively rewound.
const META_REFRESH_INTERVAL: Duration = Duration::from_secs(2);
/// Prefetch this many segments ahead of the current playhead / target segment (~4 s).
const PREFETCH_AHEAD: u64 = 2;
/// Max concurrent segment HTTP downloads (matches server per-user cap).
const MAX_CONCURRENT_FETCHES: usize = 2;
/// Drop video frames that fall further behind the media clock than this.
const LATE_DROP_US: i64 = 150_000;
/// Minimum seconds of decryptable history before the scrubber bar appears.
pub const MIN_REWIND_SECS: f32 = 2.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RewindPhase {
    Loading,
    Playing,
    Paused,
    Scrubbing,
    Ended(String),
}

/// Snapshot of the active rewind session read by `RewindBar` and `FocusView`.
#[derive(Clone, Debug)]
pub struct RewindStatus {
    pub phase: RewindPhase,
    /// Server DVR configured ceiling in seconds (15 / 30 / 45 / 60).
    pub dvr_max_secs: u32,
    /// Estimated current live edge in server monotonic microseconds.
    pub server_now_us: i64,
    /// Oldest decryptable buffered timestamp in server monotonic microseconds.
    pub earliest_us: i64,
    /// Current playback/scrub head in server monotonic microseconds.
    pub playhead_us: i64,
    /// Requested offset behind live before the first `/dvr/meta` anchors `server_now_us`,
    /// so rapid `←` / `→` presses accumulate accurately from frame 0.
    pub pending_offset_ms: u64,
    /// True once the rewind decoder has presented at least one picture.
    pub has_picture: bool,
    /// Cached segment spans `[start_us, end_us]` for scrubber track tinting.
    pub cached_ranges_us: Vec<(i64, i64)>,
    /// Briefly true when pause hit the trailing rolling edge and nudged forward.
    pub edge_nudged: bool,
    /// Monotonic instant when `server_now_us` was anchored (for smooth UI interpolation).
    pub updated_at: Instant,
}

impl RewindStatus {
    /// Current distance behind the estimated live edge, in milliseconds.
    pub fn behind_live_ms(&self) -> u64 {
        if self.server_now_us <= 0 || self.playhead_us <= 0 {
            return self.pending_offset_ms;
        }
        let now_us = self.estimated_live_us();
        now_us.saturating_sub(self.playhead_us).max(0) as u64 / 1000
    }

    /// Interpolated live-edge timestamp in server monotonic microseconds.
    pub fn estimated_live_us(&self) -> i64 {
        let dt = self.updated_at.elapsed().as_micros() as i64;
        self.server_now_us.saturating_add(dt)
    }

    /// Available rewind span in milliseconds (`min(dvr_max_secs, live - earliest)`).
    pub fn window_ms(&self) -> u64 {
        let max_ms = (self.dvr_max_secs as u64).saturating_mul(1000);
        if self.earliest_us <= 0 || self.server_now_us <= self.earliest_us {
            return max_ms;
        }
        let actual_ms = (self.estimated_live_us().saturating_sub(self.earliest_us)).max(0) as u64 / 1000;
        actual_ms.min(max_ms).max(1)
    }
}

/// Parameters required to open a rewind session for one focused watched stream.
pub struct RewindOpen {
    pub server_id: String,
    pub channel_id: String,
    pub streamer_uid: i64,
    pub has_audio: bool,
    pub dvr_max_secs: u32,
    pub initial_offset_ms: u64,
    pub start_paused: bool,
    pub volume: f32,
    pub muted: bool,
    pub video_hub: VideoHub,
    pub attachments: Arc<Attachments>,
    pub output: Arc<dyn AudioOutput>,
    pub on_change: Arc<dyn Fn() + Send + Sync>,
}

enum Cmd {
    SeekPreview { offset_from_live_ms: u64 },
    SeekExact { offset_from_live_ms: u64, resume: bool },
    SetPaused(bool),
    SetVolume { volume: f32, muted: bool },
    Stop,
}

enum NetMsg {
    Meta { result: Result<DvrMeta, DvrFetchError>, fetched_at: Instant },
    Segment { seq: u64, result: Result<DvrSegmentPayload, DvrFetchError> },
}

/// Ephemeral rewind playback handle owned by `FocusView` while rewound.
pub struct RewindSession {
    hub: VideoHub,
    hub_key: String,
    viewer: Viewer,
    cmd_tx: mpsc::Sender<Cmd>,
    status: Arc<Mutex<RewindStatus>>,
    stopped: Arc<AtomicBool>,
    timing: Arc<RewindTiming>,
    thread: Option<JoinHandle<()>>,
}

impl RewindSession {
    pub fn open(open: RewindOpen) -> Self {
        let hub_key = format!("rewind:{}", open.streamer_uid);
        let stream = open.video_hub.stream(&hub_key);

        let now = Instant::now();
        let status = Arc::new(Mutex::new(RewindStatus {
            phase: if open.start_paused { RewindPhase::Paused } else { RewindPhase::Loading },
            dvr_max_secs: open.dvr_max_secs.clamp(15, 60),
            server_now_us: 0,
            earliest_us: 0,
            playhead_us: 0,
            pending_offset_ms: open.initial_offset_ms,
            has_picture: false,
            cached_ranges_us: Vec::new(),
            edge_nudged: false,
            updated_at: now,
        }));

        let stopped = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (net_tx, net_rx) = mpsc::channel();

        let timing = Arc::new(RewindTiming::new(
            status.clone(),
            open.on_change.clone(),
            stopped.clone(),
        ));
        stream.set_timing_low_delay(Some(timing.clone()));
        let viewer = stream.viewer();

        let hub_clone = open.video_hub.clone();
        let status_t = status.clone();
        let stopped_t = stopped.clone();
        let timing_t = timing.clone();

        let handle = thread::Builder::new()
            .name(format!("decibell-rewind-{}", open.streamer_uid))
            .spawn(move || {
                let mut runner = RewindRunner::new(
                    open,
                    stream,
                    cmd_rx,
                    net_tx,
                    net_rx,
                    status_t,
                    stopped_t,
                    timing_t,
                );
                runner.run();
            })
            .ok();

        Self {
            hub: hub_clone,
            hub_key,
            viewer,
            cmd_tx,
            status,
            stopped,
            timing,
            thread: handle,
        }
    }

    pub fn viewer(&self) -> Viewer {
        self.viewer.clone()
    }

    pub fn status(&self) -> RewindStatus {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn seek_preview(&self, offset_from_live_ms: u64) {
        if let Ok(mut s) = self.status.lock() {
            s.pending_offset_ms = offset_from_live_ms;
        }
        let _ = self.cmd_tx.send(Cmd::SeekPreview { offset_from_live_ms });
        self.unpark();
    }

    pub fn seek_exact(&self, offset_from_live_ms: u64, resume: bool) {
        if let Ok(mut s) = self.status.lock() {
            s.pending_offset_ms = offset_from_live_ms;
            if s.server_now_us > 0 {
                let live_us = s.estimated_live_us();
                s.playhead_us = live_us.saturating_sub((offset_from_live_ms as i64) * 1000);
            }
        }
        let _ = self.cmd_tx.send(Cmd::SeekExact { offset_from_live_ms, resume });
        self.unpark();
    }

    pub fn set_paused(&self, paused: bool) {
        let _ = self.cmd_tx.send(Cmd::SetPaused(paused));
        self.unpark();
    }

    pub fn set_volume(&self, volume: f32, muted: bool) {
        let _ = self.cmd_tx.send(Cmd::SetVolume { volume, muted });
        self.unpark();
    }

    fn unpark(&self) {
        if let Some(ref h) = self.thread {
            h.thread().unpark();
        }
    }
}

impl Drop for RewindSession {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.timing.shutdown();
        let _ = self.cmd_tx.send(Cmd::Stop);
        self.unpark();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        self.hub.remove(&self.hub_key);
    }
}

// ── Video Timing & Clock Synchronization ────────────────────────────────────────────────────

struct ClockState {
    epoch: u32,
    paused: bool,
    drag_preview: bool,
    seek_target_us: Option<i64>,
    first_picture_shown: bool,
    /// Wall-clock anchor used whenever audio is absent, silent, or not yet running.
    wall_anchor: Option<(i64, Instant)>,
    audio_shared: Option<Arc<AudioShared>>,
    keyframe_needed: bool,
    shutdown: bool,
}

struct RewindTiming {
    state: Mutex<ClockState>,
    cv: Condvar,
    status: Arc<Mutex<RewindStatus>>,
    on_change: Arc<dyn Fn() + Send + Sync>,
    stopped: Arc<AtomicBool>,
    /// Control thread handle to unpark when decoder consumes a frame.
    ctrl_thread: Mutex<Option<thread::Thread>>,
}

impl RewindTiming {
    fn new(
        status: Arc<Mutex<RewindStatus>>,
        on_change: Arc<dyn Fn() + Send + Sync>,
        stopped: Arc<AtomicBool>,
    ) -> Self {
        Self {
            state: Mutex::new(ClockState {
                epoch: 0,
                paused: false,
                drag_preview: false,
                seek_target_us: None,
                first_picture_shown: false,
                wall_anchor: None,
                audio_shared: None,
                keyframe_needed: false,
                shutdown: false,
            }),
            cv: Condvar::new(),
            status,
            on_change,
            stopped,
            ctrl_thread: Mutex::new(None),
        }
    }

    fn attach_control_thread(&self, t: thread::Thread) {
        *self.ctrl_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
    }

    fn wake_control(&self) {
        if let Some(ref t) = *self.ctrl_thread.lock().unwrap_or_else(|e| e.into_inner()) {
            t.unpark();
        }
    }

    fn set_audio(&self, shared: Option<Arc<AudioShared>>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.audio_shared = shared;
        self.cv.notify_all();
    }

    fn begin_epoch(&self, epoch: u32, seek_target_us: Option<i64>, paused: bool, drag_preview: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.epoch = epoch;
        st.paused = paused;
        st.drag_preview = drag_preview;
        st.seek_target_us = seek_target_us;
        st.first_picture_shown = false;
        st.wall_anchor = None;
        st.keyframe_needed = false;
        self.cv.notify_all();
    }

    fn is_fast_forwarding(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !st.first_picture_shown && st.seek_target_us.is_some()
    }

    fn set_paused(&self, paused: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.paused == paused {
            return;
        }
        let now = Instant::now();
        if paused {
            if let Some(cur) = Self::clock_pts_locked(&mut st, now) {
                st.wall_anchor = Some((cur, now));
            }
        } else if let Some((pts, _)) = st.wall_anchor {
            st.wall_anchor = Some((pts, now));
        }
        st.paused = paused;
        if let Some(ref a) = st.audio_shared {
            a.set_playing(!paused && !st.drag_preview);
        }
        self.cv.notify_all();
    }

    fn take_keyframe_needed(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut st.keyframe_needed, false)
    }

    fn current_media_pts(&self) -> Option<i64> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::clock_pts_locked(&mut st, Instant::now())
    }

    /// Reads the active media clock. Only trusts the audio clock when it is actively
    /// `running` on the current `epoch` — when the stream has no audio or hits a silent
    /// gap (`running == false`), falls back seamlessly to the monotonic `wall_anchor`
    /// clock so video never freezes.
    fn clock_pts_locked(st: &mut ClockState, now: Instant) -> Option<i64> {
        if let Some(ref audio) = st.audio_shared {
            if let Some((pts, running, ep)) = audio.now(now) {
                if ep == st.epoch && running {
                    // Keep wall_anchor tracking audio so a silent audio gap continues smoothly.
                    st.wall_anchor = Some((pts, now));
                    return Some(pts);
                }
            }
        }
        st.wall_anchor.map(|(pts, at)| {
            if st.paused || st.drag_preview {
                pts
            } else {
                pts + now.saturating_duration_since(at).as_micros() as i64
            }
        })
    }
}

impl Timing for RewindTiming {
    fn admit(&self, epoch: u32, pts: i64) -> Admit {
        // Wake the control thread so it can refill the 3-frame timed queue immediately.
        self.wake_control();

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.shutdown || self.stopped.load(Ordering::Acquire) || epoch != st.epoch {
                return Admit::Skip;
            }

            // Drag preview: show the first decoded IDR frame immediately, then skip the rest.
            if st.drag_preview {
                if !st.first_picture_shown {
                    st.first_picture_shown = true;
                    st.wall_anchor = Some((pts, Instant::now()));
                    drop(st);
                    {
                        let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
                        s.playhead_us = pts;
                        s.has_picture = true;
                    }
                    (self.on_change)();
                    return Admit::Show;
                }
                return Admit::Skip;
            }

            // Exact seek decode-and-skip until reaching target timestamp.
            if let Some(target) = st.seek_target_us {
                if pts + 8_000 < target {
                    return Admit::Skip;
                }
                st.seek_target_us = None;
            }

            // First admitted frame of this epoch: present immediately, anchor clock & open audio gate.
            if !st.first_picture_shown {
                st.first_picture_shown = true;
                let now = Instant::now();
                st.wall_anchor = Some((pts, now));
                if let Some(ref audio) = st.audio_shared {
                    audio.set_gate(true);
                    audio.set_playing(!st.paused);
                }
                drop(st);
                {
                    let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
                    s.playhead_us = pts;
                    s.has_picture = true;
                }
                (self.on_change)();
                return Admit::Show;
            }

            // Paused: park the decoder thread cleanly until resumed, sought, or stopped.
            if st.paused {
                st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                continue;
            }

            let now = Instant::now();
            let clock_pts = Self::clock_pts_locked(&mut st, now).unwrap_or(pts);
            let wait_us = pts - clock_pts;
            if wait_us <= 2_000 {
                let late = -wait_us > LATE_DROP_US;
                drop(st);
                if !late {
                    let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
                    s.playhead_us = pts;
                }
                return if late { Admit::Skip } else { Admit::Show };
            }

            let wait = Duration::from_micros(wait_us.min(250_000) as u64);
            let (guard, _) = self.cv.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }

    fn idle(&self) -> bool {
        // Keep the decoder warm while paused/buffering so unpause/seek stays instant.
        false
    }

    fn keyframe_needed(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.keyframe_needed = true;
        drop(st);
        self.wake_control();
    }

    fn event(&self, event: StreamEvent) {
        if matches!(event, StreamEvent::Picture { .. }) {
            let mut changed = false;
            {
                let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
                if !s.has_picture {
                    s.has_picture = true;
                    changed = true;
                }
            }
            if changed {
                (self.on_change)();
            }
        }
    }

    fn shutdown(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.shutdown = true;
        self.cv.notify_all();
    }
}

// ── Bounded 64 MiB Ephemeral Compressed Segment Cache ───────────────────────────────────────

pub(crate) struct SegmentCache {
    entries: BTreeMap<u64, Arc<DecodedDvrSegment>>,
    total_bytes: usize,
    cap_bytes: usize,
}

impl SegmentCache {
    pub(crate) fn new(cap_bytes: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            total_bytes: 0,
            cap_bytes,
        }
    }

    pub(crate) fn get(&self, seq: u64) -> Option<&Arc<DecodedDvrSegment>> {
        self.entries.get(&seq)
    }

    pub(crate) fn contains(&self, seq: u64) -> bool {
        self.entries.contains_key(&seq)
    }

    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub(crate) fn insert(&mut self, seg: Arc<DecodedDvrSegment>, anchor_seq: u64) {
        if let Some(old) = self.entries.insert(seg.seq, seg.clone()) {
            self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes);
        }
        self.total_bytes += seg.approx_bytes;

        while self.total_bytes > self.cap_bytes && self.entries.len() > 1 {
            // Evict the segment furthest from the current playhead segment.
            let victim = self
                .entries
                .keys()
                .copied()
                .filter(|&k| k != seg.seq)
                .max_by_key(|&k| k.abs_diff(anchor_seq));
            let Some(k) = victim else { break };
            if let Some(removed) = self.entries.remove(&k) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
            }
        }
    }

    pub(crate) fn cached_ranges_us(&self) -> Vec<(i64, i64)> {
        let mut out: Vec<(i64, i64)> = Vec::new();
        for seg in self.entries.values() {
            if seg.start_us <= 0 || seg.end_us < seg.start_us {
                continue;
            }
            if let Some(last) = out.last_mut() {
                if seg.start_us <= last.1 + 250_000 {
                    last.1 = last.1.max(seg.end_us);
                    continue;
                }
            }
            out.push((seg.start_us, seg.end_us));
        }
        out
    }
}

// ── Lightweight Fractional Stereo Resampler (48 kHz Opus → Device Rate) ─────────────────────

struct StereoResampler {
    in_rate: u32,
    out_rate: u32,
    frac: f64,
    prev: [f32; 2],
    has_prev: bool,
}

impl StereoResampler {
    fn new(in_rate: u32, out_rate: u32) -> Self {
        Self {
            in_rate: in_rate.max(8000),
            out_rate: out_rate.max(8000),
            frac: 0.0,
            prev: [0.0, 0.0],
            has_prev: false,
        }
    }

    fn reset(&mut self) {
        self.frac = 0.0;
        self.prev = [0.0, 0.0];
        self.has_prev = false;
    }

    fn push_i16_stereo(&mut self, pcm: &[i16], out: &mut Vec<f32>) {
        let frames = pcm.len() / 2;
        if frames == 0 {
            return;
        }
        if self.in_rate == self.out_rate {
            out.reserve(pcm.len());
            for &s in pcm {
                out.push(s as f32 * (1.0 / 32768.0));
            }
            return;
        }
        let step = self.in_rate as f64 / self.out_rate as f64;
        let sample = |idx: isize| -> [f32; 2] {
            if idx < 0 {
                if self.has_prev {
                    self.prev
                } else {
                    [pcm[0] as f32 * (1.0 / 32768.0), pcm[1] as f32 * (1.0 / 32768.0)]
                }
            } else {
                let i = (idx as usize).min(frames - 1) * 2;
                [pcm[i] as f32 * (1.0 / 32768.0), pcm[i + 1] as f32 * (1.0 / 32768.0)]
            }
        };

        let limit = frames as f64;
        while self.frac < limit {
            let base = self.frac.floor() as isize;
            let t = (self.frac - base as f64) as f32;
            let a = sample(base - 1);
            let b = sample(base);
            out.push(a[0] + (b[0] - a[0]) * t);
            out.push(a[1] + (b[1] - a[1]) * t);
            self.frac += step;
        }
        self.frac -= limit;
        self.prev = sample((frames - 1) as isize);
        self.has_prev = true;
    }
}

// ── Background Rewind Control Thread ────────────────────────────────────────────────────────

struct AudioPipeline {
    shared: Arc<AudioShared>,
    feed: Feed,
    _device: Box<dyn OutputStream>,
    opus: StereoOpusDecoder,
    resampler: StereoResampler,
    backlog: Vec<f32>,
    backlog_pos: usize,
    pcm_scratch: [i16; STEREO_FRAME_SAMPLES],
    began_epoch: u32,
}

impl AudioPipeline {
    fn open(
        output: &Arc<dyn AudioOutput>,
        volume: f32,
        muted: bool,
        wake: Box<dyn Fn() + Send + Sync>,
    ) -> Option<Self> {
        let rate = output.rate().ok()?;
        let shared = AudioShared::new(rate, wake);
        shared.set_volume(if muted { 0.0 } else { volume });
        shared.set_gate(false);
        shared.set_playing(false);
        let cell = renderer_cell(shared.clone());
        let dev = output.open(cell, rate, Arc::new(|| {})).ok()?;
        let opus = StereoOpusDecoder::new().ok()?;
        Some(Self {
            feed: Feed::new(shared.clone()),
            shared,
            _device: dev,
            opus,
            resampler: StereoResampler::new(OPUS_RATE, rate),
            backlog: Vec::with_capacity(4096),
            backlog_pos: 0,
            pcm_scratch: [0i16; STEREO_FRAME_SAMPLES],
            began_epoch: 0,
        })
    }

    fn reset_for_seek(&mut self, playing: bool) {
        self.backlog.clear();
        self.backlog_pos = 0;
        self.resampler.reset();
        if let Ok(fresh) = StereoOpusDecoder::new() {
            self.opus = fresh;
        }
        self.shared.set_gate(false);
        self.shared.set_playing(playing);
        self.began_epoch = 0;
    }

    fn ensure_began(&mut self, epoch: u32, first_pts_us: i64) {
        if self.began_epoch != epoch {
            self.feed.begin(epoch, first_pts_us);
            self.began_epoch = epoch;
        }
    }

    fn set_volume(&self, volume: f32, muted: bool) {
        self.shared.set_volume(if muted { 0.0 } else { volume });
    }

    fn flush_backlog(&mut self) -> bool {
        if self.backlog_pos >= self.backlog.len() {
            self.backlog.clear();
            self.backlog_pos = 0;
            return true;
        }
        let written = self.feed.write(&self.backlog[self.backlog_pos..]);
        self.backlog_pos += written * CHANNELS;
        if self.backlog_pos >= self.backlog.len() {
            self.backlog.clear();
            self.backlog_pos = 0;
            true
        } else {
            self.feed.want_room();
            false
        }
    }

    fn push_opus(&mut self, epoch: u32, pts_us: i64, opus_bytes: &[u8]) -> bool {
        if !self.flush_backlog() {
            return false;
        }
        self.ensure_began(epoch, pts_us);
        match self.opus.decode(opus_bytes, &mut self.pcm_scratch) {
            Ok(frames) if frames > 0 => {
                let samples = (frames * 2).min(STEREO_FRAME_SAMPLES);
                self.backlog.clear();
                self.backlog_pos = 0;
                self.resampler.push_i16_stereo(&self.pcm_scratch[..samples], &mut self.backlog);
                self.flush_backlog();
                true
            }
            _ => true,
        }
    }
}

struct PendingSeek {
    offset_from_live_ms: u64,
    drag_preview: bool,
    resume: bool,
}

struct RewindRunner {
    server_id: String,
    channel_id: String,
    streamer_uid: i64,
    has_audio: bool,
    dvr_max_secs: u32,
    attachments: Arc<Attachments>,
    output: Arc<dyn AudioOutput>,
    on_change: Arc<dyn Fn() + Send + Sync>,
    stream: Stream,
    cmd_rx: mpsc::Receiver<Cmd>,
    net_tx: mpsc::Sender<NetMsg>,
    net_rx: mpsc::Receiver<NetMsg>,
    status: Arc<Mutex<RewindStatus>>,
    stopped: Arc<AtomicBool>,
    timing: Arc<RewindTiming>,

    meta: Option<DvrMeta>,
    meta_fetched_at: Instant,
    meta_inflight: bool,
    last_meta_req: Instant,

    epochs: HashMap<u32, [u8; 32]>,
    known_max_epoch: u32,
    decoder: DvrStreamDecoder,
    last_decoded_seq: Option<u64>,
    /// Raw segments that finished downloading ahead of their predecessor; drained strictly
    /// in sequential `seq` order so frames straddling a 2 s boundary reassemble cleanly.
    raw_pending: BTreeMap<u64, DvrSegmentPayload>,

    cache: SegmentCache,
    inflight_segs: HashSet<u64>,

    epoch: u32,
    paused: bool,
    drag_preview: bool,
    volume: f32,
    muted: bool,
    audio: Option<AudioPipeline>,

    pending_seek: Option<PendingSeek>,
    /// Independent video & audio segment cursors so a full audio ring never stalls video.
    video_seq: u64,
    video_idx: usize,
    audio_seq: u64,
    audio_idx: usize,
    /// Segment containing `target_pts_us` (guides prefetch during multi-segment GOP seeks).
    target_seq: u64,
    /// True once the first IDR keyframe of the current `epoch` has been queued.
    epoch_sent_keyframe: bool,
    /// Last `frame_id` queued to the video decoder in this epoch (detects true UDP loss gaps).
    last_pushed_frame_id: Option<u32>,
    /// Set true when a true streamer→server frame loss gap is detected; skips broken deltas
    /// until the next IDR keyframe so H.264 never decodes missing-reference frames.
    awaiting_recovery_keyframe: bool,
    /// Single video frame waiting for room in `decibell-video`'s 3-deep timed queue.
    /// `video_idx` is ALREADY incremented past this frame so it is never pushed twice.
    queued_frame: Option<TimedFrame>,
    /// Target timestamp for the active seek/playback cursor.
    target_pts_us: i64,
    seek_applied: bool,
    /// Only one IDR sent in drag preview mode.
    drag_preview_sent: bool,
    /// When an active (unsealed) segment is reached, refresh its snapshot at most every 400 ms.
    last_active_refresh: Instant,
}

impl RewindRunner {
    #[allow(clippy::too_many_arguments)]
    fn new(
        open: RewindOpen,
        stream: Stream,
        cmd_rx: mpsc::Receiver<Cmd>,
        net_tx: mpsc::Sender<NetMsg>,
        net_rx: mpsc::Receiver<NetMsg>,
        status: Arc<Mutex<RewindStatus>>,
        stopped: Arc<AtomicBool>,
        timing: Arc<RewindTiming>,
    ) -> Self {
        let epochs: HashMap<u32, [u8; 32]> = frame_crypto::snapshot_clip_epochs().into_iter().collect();
        let known_max_epoch = epochs.keys().copied().max().unwrap_or(0);
        let now = Instant::now();
        Self {
            server_id: open.server_id,
            channel_id: open.channel_id,
            streamer_uid: open.streamer_uid,
            has_audio: open.has_audio,
            dvr_max_secs: open.dvr_max_secs.clamp(15, 60),
            attachments: open.attachments,
            output: open.output,
            on_change: open.on_change,
            stream,
            cmd_rx,
            net_tx,
            net_rx,
            status,
            stopped,
            timing,
            meta: None,
            meta_fetched_at: now,
            meta_inflight: false,
            last_meta_req: now - META_REFRESH_INTERVAL,
            epochs,
            known_max_epoch,
            decoder: DvrStreamDecoder::new(),
            last_decoded_seq: None,
            raw_pending: BTreeMap::new(),
            cache: SegmentCache::new(MAX_CACHE_BYTES),
            inflight_segs: HashSet::new(),
            epoch: 0,
            paused: open.start_paused,
            drag_preview: false,
            volume: open.volume,
            muted: open.muted,
            audio: None,
            pending_seek: Some(PendingSeek {
                offset_from_live_ms: open.initial_offset_ms,
                drag_preview: false,
                resume: !open.start_paused,
            }),
            video_seq: 0,
            video_idx: 0,
            audio_seq: 0,
            audio_idx: 0,
            target_seq: 0,
            epoch_sent_keyframe: false,
            last_pushed_frame_id: None,
            awaiting_recovery_keyframe: false,
            queued_frame: None,
            target_pts_us: 0,
            seek_applied: false,
            drag_preview_sent: false,
            last_active_refresh: now - Duration::from_secs(1),
        }
    }

    fn run(&mut self) {
        let cur_thread = thread::current();
        self.timing.attach_control_thread(cur_thread.clone());

        if self.has_audio {
            let t = cur_thread.clone();
            let wake: Box<dyn Fn() + Send + Sync> = Box::new(move || t.unpark());
            self.audio = AudioPipeline::open(&self.output, self.volume, self.muted, wake);
            self.timing
                .set_audio(self.audio.as_ref().map(|a| a.shared.clone()));
        }

        self.request_meta();

        while !self.stopped.load(Ordering::Acquire) {
            if !self.drain_commands() {
                break;
            }
            self.drain_net();

            if self.timing.take_keyframe_needed() && self.meta.is_some() {
                // Decoder lost state: re-seek from current playhead.
                let behind_ms = self
                    .status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .behind_live_ms();
                self.pending_seek = Some(PendingSeek {
                    offset_from_live_ms: behind_ms,
                    drag_preview: false,
                    resume: !self.paused,
                });
                self.seek_applied = false;
            }

            // Periodic meta refresh for continuous tailing & pause edge-nudge.
            if !self.meta_inflight && self.last_meta_req.elapsed() >= META_REFRESH_INTERVAL {
                self.request_meta();
            }

            if self.meta.is_some() {
                if !self.seek_applied {
                    self.apply_pending_seek();
                }
                self.drain_raw_pending();
                self.schedule_prefetches();
                self.pump_media();
            }

            // Compute next wake timeout (fast wakeup while fast-forwarding a GOP; sleepy when paused).
            let meta_due = META_REFRESH_INTERVAL.saturating_sub(self.last_meta_req.elapsed());
            let sleep = if self.timing.is_fast_forwarding() {
                Duration::from_millis(4).min(meta_due)
            } else if self.queued_frame.is_some() || !self.inflight_segs.is_empty() || self.meta_inflight {
                Duration::from_millis(16).min(meta_due)
            } else if self.paused {
                meta_due.min(Duration::from_millis(250))
            } else {
                Duration::from_millis(25).min(meta_due)
            };
            thread::park_timeout(sleep);
        }

        // Cleanly fade audio out on exit.
        if let Some(ref audio) = self.audio {
            audio.shared.set_playing(false);
        }
        self.timing.set_audio(None);
    }

    fn drain_commands(&mut self) -> bool {
        let mut latest_preview: Option<u64> = None;
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                Cmd::Stop => return false,
                Cmd::SeekPreview { offset_from_live_ms } => {
                    latest_preview = Some(offset_from_live_ms);
                }
                Cmd::SeekExact { offset_from_live_ms, resume } => {
                    latest_preview = None;
                    self.paused = !resume;
                    self.drag_preview = false;
                    self.pending_seek = Some(PendingSeek {
                        offset_from_live_ms,
                        drag_preview: false,
                        resume,
                    });
                    self.seek_applied = false;
                }
                Cmd::SetPaused(p) => {
                    self.paused = p;
                    self.drag_preview = false;
                    self.timing.set_paused(p);
                    {
                        let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
                        if !matches!(s.phase, RewindPhase::Ended(_)) {
                            s.phase = if p { RewindPhase::Paused } else { RewindPhase::Playing };
                            s.edge_nudged = false;
                        }
                    }
                    (self.on_change)();
                }
                Cmd::SetVolume { volume, muted } => {
                    self.volume = volume;
                    self.muted = muted;
                    if let Some(ref audio) = self.audio {
                        audio.set_volume(volume, muted);
                    }
                }
            }
        }
        if let Some(offset_ms) = latest_preview {
            self.drag_preview = true;
            self.pending_seek = Some(PendingSeek {
                offset_from_live_ms: offset_ms,
                drag_preview: true,
                resume: false,
            });
            self.seek_applied = false;
        }
        true
    }

    fn drain_net(&mut self) {
        while let Ok(msg) = self.net_rx.try_recv() {
            match msg {
                NetMsg::Meta { result, fetched_at } => {
                    self.meta_inflight = false;
                    match result {
                        Ok(meta) => {
                            let max_ep = meta.segments.iter().map(|s| s.max_epoch).max().unwrap_or(0);
                            if max_ep > self.known_max_epoch {
                                self.refresh_epochs();
                            }
                            let earliest = meta.segments.first().map_or(0, |s| s.start_us);
                            self.dvr_max_secs = meta.dvr_max_secs.clamp(15, 60) as u32;
                            let server_now_us = meta.server_now_us;
                            self.meta = Some(meta);
                            self.meta_fetched_at = fetched_at;
                            {
                                let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
                                s.dvr_max_secs = self.dvr_max_secs;
                                s.server_now_us = server_now_us;
                                s.earliest_us = earliest;
                                s.updated_at = fetched_at;
                            }
                            // Check pause edge-nudge when paused near the oldest trailing edge.
                            if self.paused && !self.drag_preview && self.seek_applied && earliest > 0 {
                                let playhead = self.timing.current_media_pts().unwrap_or(self.target_pts_us);
                                if playhead < earliest + 1_000_000 {
                                    let nudge_target = earliest + 2_000_000;
                                    if let Some(seq) = self.find_keyframe_seq_near(nudge_target, true) {
                                        let target_seq = self.find_seq_containing(nudge_target).unwrap_or(seq);
                                        self.start_playback_at(seq, target_seq, nudge_target, true, false);
                                        let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
                                        s.edge_nudged = true;
                                    }
                                }
                            }
                            (self.on_change)();
                        }
                        Err(DvrFetchError::Unavailable) => {
                            self.mark_ended("Live rewind is no longer available for this stream.");
                        }
                        Err(DvrFetchError::RateLimited) | Err(DvrFetchError::Network(_)) | Err(DvrFetchError::Gone) => {
                            // Transient: retry on next 2 s tick.
                        }
                    }
                }
                NetMsg::Segment { seq, result } => {
                    self.inflight_segs.remove(&seq);
                    match result {
                        Ok(payload) => {
                            self.raw_pending.insert(seq, payload);
                        }
                        Err(DvrFetchError::Gone) => {
                            self.request_meta();
                            if seq == self.video_seq {
                                self.video_seq = self.video_seq.saturating_add(1);
                                self.video_idx = 0;
                                self.awaiting_recovery_keyframe = true;
                            }
                            if seq == self.audio_seq {
                                self.audio_seq = self.audio_seq.saturating_add(1);
                                self.audio_idx = 0;
                            }
                        }
                        Err(DvrFetchError::Unavailable) => {
                            self.mark_ended("Stream ended or server DVR was disabled.");
                        }
                        Err(DvrFetchError::RateLimited) | Err(DvrFetchError::Network(_)) => {}
                    }
                }
            }
        }
    }

    /// Decode pending raw segments strictly in sequential `seq` order so video frames
    /// whose UDP fragments straddle a 2 s segment boundary reassemble cleanly without
    /// ever dropping reference frames.
    fn drain_raw_pending(&mut self) {
        if self.raw_pending.is_empty() {
            return;
        }
        loop {
            let next_seq = if self.video_seq > 0 && self.raw_pending.contains_key(&self.video_seq) {
                Some(self.video_seq)
            } else if let Some(prev) = self.last_decoded_seq {
                if self.raw_pending.contains_key(&(prev + 1)) {
                    Some(prev + 1)
                } else {
                    None
                }
            } else {
                // No predecessor yet: wait until `video_seq` arrives unless it's not inflight.
                let min_k = *self.raw_pending.keys().next().unwrap();
                if self.video_seq == 0 || !self.inflight_segs.contains(&self.video_seq) {
                    Some(min_k)
                } else {
                    None
                }
            };
            let Some(seq) = next_seq else {
                break;
            };
            let Some(payload) = self.raw_pending.remove(&seq) else {
                break;
            };
            self.decode_one_segment(seq, payload);
        }
    }

    fn decode_one_segment(&mut self, seq: u64, payload: DvrSegmentPayload) {
        let seg_max_ep = self
            .meta
            .as_ref()
            .and_then(|m| m.segments.iter().find(|s| s.seq == seq))
            .map_or(0, |s| s.max_epoch);
        if seg_max_ep > self.known_max_epoch {
            self.refresh_epochs();
        }
        if self.last_decoded_seq.map_or(true, |prev| seq != prev + 1) {
            self.decoder.reset();
        }
        match self.decoder.decode_segment(seq, payload.sealed, &payload.bytes, &self.epochs) {
            Ok(decoded) => {
                self.last_decoded_seq = Some(seq);
                let anchor = self.video_seq.max(seq);
                self.cache.insert(Arc::new(decoded), anchor);
                let ranges = self.cache.cached_ranges_us();
                {
                    let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
                    s.cached_ranges_us = ranges;
                }
                (self.on_change)();
            }
            Err(e) => {
                log::warn!("[rewind] decode segment {seq} failed: {e}");
            }
        }
    }

    fn refresh_epochs(&mut self) {
        self.epochs = frame_crypto::snapshot_clip_epochs().into_iter().collect();
        self.known_max_epoch = self.epochs.keys().copied().max().unwrap_or(self.known_max_epoch);
    }

    fn mark_ended(&mut self, msg: &str) {
        {
            let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
            s.phase = RewindPhase::Ended(msg.to_string());
        }
        (self.on_change)();
    }

    fn request_meta(&mut self) {
        if self.meta_inflight {
            return;
        }
        self.meta_inflight = true;
        self.last_meta_req = Instant::now();
        let min_epoch = frame_crypto::earliest_clip_epoch().map_or(0, |(ep, _)| ep);
        let att = self.attachments.clone();
        let sid = self.server_id.clone();
        let cid = self.channel_id.clone();
        let uid = self.streamer_uid;
        let tx = self.net_tx.clone();
        let ctrl = thread::current();
        let rt = decibell_core::rt::handle();
        rt.spawn(async move {
            let result = att.fetch_dvr_meta(&sid, &cid, uid, min_epoch).await;
            let _ = tx.send(NetMsg::Meta { result, fetched_at: Instant::now() });
            ctrl.unpark();
        });
    }

    fn request_segment(&mut self, seq: u64) {
        if seq == 0
            || self.inflight_segs.contains(&seq)
            || self.raw_pending.contains_key(&seq)
            || self.inflight_segs.len() >= MAX_CONCURRENT_FETCHES
        {
            return;
        }
        self.inflight_segs.insert(seq);
        let att = self.attachments.clone();
        let sid = self.server_id.clone();
        let cid = self.channel_id.clone();
        let uid = self.streamer_uid;
        let tx = self.net_tx.clone();
        let ctrl = thread::current();
        let rt = decibell_core::rt::handle();
        rt.spawn(async move {
            let result = att.fetch_dvr_segment(&sid, &cid, uid, seq).await;
            let _ = tx.send(NetMsg::Segment { seq, result });
            ctrl.unpark();
        });
    }

    fn estimated_server_now_us(&self) -> i64 {
        let Some(ref m) = self.meta else { return 0 };
        m.server_now_us + self.meta_fetched_at.elapsed().as_micros() as i64
    }

    fn find_seq_containing(&self, target_us: i64) -> Option<u64> {
        let meta = self.meta.as_ref()?;
        for seg in &meta.segments {
            if target_us >= seg.start_us && target_us <= seg.end_us {
                return Some(seg.seq);
            }
        }
        meta.segments.last().map(|s| s.seq)
    }

    /// Pick the segment containing the best IDR keyframe for `target_us`.
    /// When `forward_fallback` is true, prefers the earliest IDR `>= target_us` if none precedes it.
    fn find_keyframe_seq_near(&self, target_us: i64, forward_fallback: bool) -> Option<u64> {
        let meta = self.meta.as_ref()?;
        if meta.segments.is_empty() {
            return None;
        }
        let mut best_before: Option<&DvrSegmentMeta> = None;
        for seg in &meta.segments {
            if seg.has_keyframe && seg.first_keyframe_us <= target_us {
                best_before = Some(seg);
            }
        }
        if let Some(s) = best_before {
            return Some(s.seq);
        }
        if forward_fallback {
            if let Some(s) = meta.segments.iter().find(|s| s.has_keyframe) {
                return Some(s.seq);
            }
        }
        meta.segments.first().map(|s| s.seq)
    }

    fn apply_pending_seek(&mut self) {
        let Some(seek) = self.pending_seek.take() else {
            return;
        };
        let Some(ref meta) = self.meta else {
            self.pending_seek = Some(seek);
            return;
        };
        if meta.segments.is_empty() {
            self.mark_ended("No buffered stream data yet.");
            return;
        }

        let live_us = self.estimated_server_now_us();
        let earliest = meta.segments.first().map_or(0, |s| s.start_us);
        let latest = meta.segments.last().map_or(live_us, |s| s.end_us);
        let desired_us = (live_us - (seek.offset_from_live_ms as i64) * 1000).clamp(earliest, latest);

        let Some(start_seq) = self.find_keyframe_seq_near(desired_us, true) else {
            return;
        };
        let target_seq = self.find_seq_containing(desired_us).unwrap_or(start_seq).max(start_seq);
        self.start_playback_at(start_seq, target_seq, desired_us, !seek.resume, seek.drag_preview);
    }

    fn start_playback_at(
        &mut self,
        start_seq: u64,
        target_seq: u64,
        target_pts_us: i64,
        paused: bool,
        drag_preview: bool,
    ) {
        self.epoch = self.epoch.wrapping_add(1).max(1);
        self.video_seq = start_seq;
        self.video_idx = 0;
        self.audio_seq = target_seq;
        self.audio_idx = 0;
        self.target_seq = target_seq;
        self.epoch_sent_keyframe = false;
        self.last_pushed_frame_id = None;
        self.awaiting_recovery_keyframe = false;
        self.queued_frame = None;
        self.target_pts_us = target_pts_us;
        self.paused = paused;
        self.drag_preview = drag_preview;
        self.drag_preview_sent = false;
        self.seek_applied = true;

        self.stream.reset_timed();
        if let Some(ref mut audio) = self.audio {
            audio.reset_for_seek(!paused && !drag_preview);
        }
        self.timing.begin_epoch(
            self.epoch,
            if drag_preview { None } else { Some(target_pts_us) },
            paused,
            drag_preview,
        );
        {
            let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
            s.playhead_us = target_pts_us;
            s.edge_nudged = false;
            s.phase = if drag_preview {
                RewindPhase::Scrubbing
            } else if paused {
                RewindPhase::Paused
            } else {
                RewindPhase::Playing
            };
        }
        (self.on_change)();
    }

    fn schedule_prefetches(&mut self) {
        let Some(ref meta) = self.meta else { return };
        if self.video_seq == 0 {
            return;
        }
        let max_seq = meta.segments.last().map_or(0, |s| s.seq);
        let active_seq = meta.active_seq;

        // Priority 1: current video segment (and refresh active unsealed tail every 400 ms).
        let need_cur = match self.cache.get(self.video_seq) {
            None => true,
            Some(seg) if !seg.sealed && self.last_active_refresh.elapsed() >= Duration::from_millis(400) => {
                self.last_active_refresh = Instant::now();
                true
            }
            _ => false,
        };
        if need_cur && self.video_seq <= max_seq {
            self.request_segment(self.video_seq);
        }

        if self.drag_preview {
            return; // Only fetch the single preview segment while dragging!
        }

        // Priority 2: pipeline every segment from `video_seq` through `max(video_seq, target_seq) + PREFETCH_AHEAD`
        // so long GOP seeks (e.g. 10 s GOP from older streamer clients) finish rapidly without stalling.
        let horizon = self.video_seq.max(self.target_seq).saturating_add(PREFETCH_AHEAD).min(max_seq);
        for seq in (self.video_seq + 1)..=horizon {
            if self.inflight_segs.len() >= MAX_CONCURRENT_FETCHES {
                break;
            }
            if seq == active_seq && self.cache.contains(seq) {
                continue;
            }
            if !self.cache.contains(seq) && !self.raw_pending.contains_key(&seq) {
                self.request_segment(seq);
            }
        }
    }

    fn pump_media(&mut self) {
        // 1. Pump audio independently from `audio_seq` (never blocks video).
        if !self.drag_preview {
            self.pump_audio();
        }

        // 2. Retry any previously full-queued video frame first (`video_idx` is ALREADY past it).
        if let Some(frame) = self.queued_frame.take() {
            match self.stream.push_timed(frame) {
                TimedPush::Queued => {}
                TimedPush::Full(f) => {
                    self.queued_frame = Some(f);
                    return;
                }
                TimedPush::NeedKeyframe => {
                    self.awaiting_recovery_keyframe = true;
                }
                TimedPush::Closed => return,
            }
        }

        let Some(seg) = self.cache.get(self.video_seq).cloned() else {
            return;
        };

        // Drag preview: push ONLY the first keyframe of this segment and stop.
        if self.drag_preview {
            if self.drag_preview_sent {
                return;
            }
            if let Some(kf) = seg.video.iter().find(|f| f.is_keyframe) {
                if let Some(codec) = Codec::from_wire(kf.codec) {
                    let tf = TimedFrame {
                        codec,
                        keyframe: true,
                        timestamp: kf.pts_us,
                        data: Packet::from(kf.data.to_vec()),
                        description: kf.description.clone(),
                        epoch: self.epoch,
                    };
                    match self.stream.push_timed(tf) {
                        TimedPush::Queued => self.drag_preview_sent = true,
                        TimedPush::Full(f) => self.queued_frame = Some(f),
                        TimedPush::NeedKeyframe | TimedPush::Closed => {}
                    }
                }
            }
            return;
        }

        // Feed video frames into the 3-deep timed queue.
        while self.video_idx < seg.video.len() {
            let vf = &seg.video[self.video_idx];

            // Before the very first frame of an epoch, advance to the first keyframe.
            if !self.epoch_sent_keyframe && !vf.is_keyframe {
                self.video_idx += 1;
                continue;
            }

            // Guard against true packet-loss gaps on the streamer→server UDP leg:
            // never feed broken delta frames whose reference frame was lost to H.264/HEVC.
            if self.epoch_sent_keyframe && !vf.is_keyframe {
                let gap = self
                    .last_pushed_frame_id
                    .is_some_and(|prev| vf.frame_id != prev.wrapping_add(1));
                if self.awaiting_recovery_keyframe || gap {
                    self.awaiting_recovery_keyframe = true;
                    self.video_idx += 1;
                    continue;
                }
            }

            let Some(codec) = Codec::from_wire(vf.codec) else {
                self.video_idx += 1;
                continue;
            };

            let tf = TimedFrame {
                codec,
                keyframe: vf.is_keyframe,
                timestamp: vf.pts_us,
                data: Packet::from(vf.data.to_vec()),
                description: vf.description.clone(),
                epoch: self.epoch,
            };
            let is_kf = vf.is_keyframe;
            let fid = vf.frame_id;
            // Advance `video_idx` BEFORE `push_timed` so `TimedPush::Full` never re-pushes
            // this frame on the next tick (fixing duplicate H.264 frame_num corruption).
            self.video_idx += 1;

            match self.stream.push_timed(tf) {
                TimedPush::Queued => {
                    if is_kf {
                        self.epoch_sent_keyframe = true;
                        self.awaiting_recovery_keyframe = false;
                    }
                    self.last_pushed_frame_id = Some(fid);
                }
                TimedPush::Full(f) => {
                    if is_kf {
                        self.epoch_sent_keyframe = true;
                        self.awaiting_recovery_keyframe = false;
                    }
                    self.last_pushed_frame_id = Some(fid);
                    self.queued_frame = Some(f);
                    return;
                }
                TimedPush::NeedKeyframe => {
                    self.awaiting_recovery_keyframe = true;
                }
                TimedPush::Closed => return,
            }
        }

        // Advance video cursor to next sealed segment independently of audio.
        if self.video_idx >= seg.video.len() {
            let max_seq = self
                .meta
                .as_ref()
                .and_then(|m| m.segments.last())
                .map_or(0, |s| s.seq);
            if seg.sealed && self.video_seq < max_seq {
                self.video_seq += 1;
                self.video_idx = 0;
            } else if !self.meta_inflight && self.last_meta_req.elapsed() >= Duration::from_millis(500) {
                self.request_meta();
            }
        }
    }

    fn pump_audio(&mut self) {
        let Some(ref mut audio) = self.audio else {
            return;
        };
        if !audio.flush_backlog() {
            return;
        }
        let Some(seg) = self.cache.get(self.audio_seq).cloned() else {
            return;
        };
        while self.audio_idx < seg.audio.len() {
            let pkt = &seg.audio[self.audio_idx];
            if pkt.pts_us + 20_000 < self.target_pts_us {
                self.audio_idx += 1;
                continue;
            }
            if audio.feed.room() < 1024 {
                audio.feed.want_room();
                return;
            }
            if !audio.push_opus(self.epoch, pkt.pts_us, &pkt.opus) {
                return;
            }
            self.audio_idx += 1;
        }
        if self.audio_idx >= seg.audio.len() {
            let max_seq = self
                .meta
                .as_ref()
                .and_then(|m| m.segments.last())
                .map_or(0, |s| s.seq);
            if seg.sealed && self.audio_seq < max_seq {
                self.audio_seq += 1;
                self.audio_idx = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_seg(seq: u64, start_us: i64, end_us: i64, approx_bytes: usize) -> Arc<DecodedDvrSegment> {
        Arc::new(DecodedDvrSegment {
            seq,
            start_us,
            end_us,
            sealed: true,
            video: Vec::new(),
            audio: Vec::new(),
            approx_bytes,
        })
    }

    #[test]
    fn segment_cache_evicts_furthest_from_anchor_under_cap() {
        let mut cache = SegmentCache::new(300);
        cache.insert(fake_seg(1, 100, 200, 100), 5);
        cache.insert(fake_seg(4, 400, 500, 100), 5);
        cache.insert(fake_seg(5, 500, 600, 100), 5);
        assert_eq!(cache.total_bytes(), 300);

        cache.insert(fake_seg(6, 600, 700, 100), 5);
        assert!(!cache.contains(1));
        assert!(cache.contains(4));
        assert!(cache.contains(5));
        assert!(cache.contains(6));
        assert_eq!(cache.total_bytes(), 300);
    }

    #[test]
    fn segment_cache_merges_contiguous_ranges() {
        let mut cache = SegmentCache::new(10_000);
        cache.insert(fake_seg(1, 1_000_000, 3_000_000, 100), 1);
        cache.insert(fake_seg(2, 3_050_000, 5_000_000, 100), 2);
        cache.insert(fake_seg(5, 9_000_000, 11_000_000, 100), 5);
        assert_eq!(
            cache.cached_ranges_us(),
            vec![(1_000_000, 5_000_000), (9_000_000, 11_000_000)]
        );
    }

    #[test]
    fn stereo_resampler_preserves_length_ratio() {
        let mut r = StereoResampler::new(48_000, 44_100);
        let input = vec![1000i16; 960 * 2];
        let mut out = Vec::new();
        r.push_i16_stereo(&input, &mut out);
        let frames = out.len() / 2;
        assert!((880..=884).contains(&frames), "expected ~882 frames, got {frames}");
    }

    #[test]
    fn clock_falls_back_to_wall_anchor_when_audio_ring_is_not_running() {
        let audio = AudioShared::new(48_000, Box::new(|| {}));
        // Audio clock has epoch 1 begun, but zero samples written -> running == false.
        let mut feed = Feed::new(audio.clone());
        feed.begin(1, 1_000_000);

        let t0 = Instant::now();
        let mut st = ClockState {
            epoch: 1,
            paused: false,
            drag_preview: false,
            seek_target_us: None,
            first_picture_shown: true,
            wall_anchor: Some((1_000_000, t0)),
            audio_shared: Some(audio),
            keyframe_needed: false,
            shutdown: false,
        };
        let t1 = t0 + Duration::from_millis(50);
        let pts = RewindTiming::clock_pts_locked(&mut st, t1).expect("clock pts");
        assert!(pts >= 1_049_000, "clock must advance via wall_anchor when audio is silent, got {pts}");
    }

    #[test]
    fn behind_live_uses_pending_offset_before_meta_arrives() {
        let now = Instant::now();
        let mut st = RewindStatus {
            phase: RewindPhase::Loading,
            dvr_max_secs: 30,
            server_now_us: 0,
            earliest_us: 0,
            playhead_us: 0,
            pending_offset_ms: 5_000,
            has_picture: false,
            cached_ranges_us: Vec::new(),
            edge_nudged: false,
            updated_at: now,
        };
        assert_eq!(st.behind_live_ms(), 5_000);
        st.server_now_us = 20_000_000;
        st.earliest_us = 1_000_000;
        st.playhead_us = 10_000_000;
        assert!(st.behind_live_ms() >= 10_000);
    }
}
