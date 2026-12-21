//! Community soundboard playback mixer (in-voice & outside-voice preview).
//!
//! - While a voice output stream is live (`OutputMix`), soundboards mix directly
//!   into that stream's stereo bus before the master peak limiter and AEC3 echo
//!   reference tap — zero extra device streams, zero echo feedback into mics.
//! - Supports up to `MAX_VOICES` (32) simultaneous soundboards across users and
//!   multiple different sounds from the same user.
//! - **DJ re-trigger**: triggering the same `(uid, sound_id)` while it is still
//!   playing immediately starts a 2 ms cosine anti-click fade-out on the prior
//!   instance and begins the new instance at sample 0.
//! - **Live per-peer gain & mute**: updating a peer's soundboard volume or
//!   toggling "Mute soundboard" ramps active instances smoothly over 5 ms.
//! - **Silent tracking slots**: when a peer's soundboard is locally muted, a
//!   lightweight silent slot still tracks their active duration + re-triggers so
//!   their blue glow ring stays accurate without downloading or decoding audio.
//! - **Zero-polling active state**: emits `(uid, active)` only on `0 -> 1` and
//!   `1 -> 0` transitions per user.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::Thread;

use ringbuf::{
    traits::{Consumer, Producer, Split},
    HeapCons, HeapProd, HeapRb,
};
use rubato::Resampler;

use super::audio_device::{build_soundboard_preview_stream, make_sinc_resampler};
use super::default_device_watch::{followed_default_role, DefaultDeviceWatch, DefaultRole};
use super::ogg_opus::DecodedSoundboard;

pub const MAX_VOICES: usize = 32;
const CMD_RING_CAP: usize = 128;
const EVENT_RING_CAP: usize = 128;

/// UID used for local audition/preview plays (never triggers a blue glow ring).
pub const PREVIEW_UID: i64 = 0;

/// Smoothly clamp/resample a stereo or mono `DecodedSoundboard` to `target_rate`.
fn resample_channel(pcm: &[f32], from: u32, to: u32) -> Arc<[f32]> {
    const CHUNK: usize = 1024;
    let mut rs = make_sinc_resampler(from, to, CHUNK, 1);
    let want = (pcm.len() as u64 * to as u64).div_ceil(from as u64) as usize;
    let mut out: Vec<f32> = Vec::with_capacity(want + CHUNK);
    let mut input: Vec<f64> = Vec::new();
    let mut at = 0usize;
    while out.len() < want {
        let need = rs.input_frames_next();
        input.clear();
        input.extend((at..at + need).map(|i| pcm.get(i).copied().unwrap_or(0.0) as f64));
        at += need;
        match rs.process(&[&input], None) {
            Ok(chunk) => out.extend(chunk[0].iter().map(|&s| s.clamp(-1.0, 1.0) as f32)),
            Err(_) => break,
        }
    }
    out.truncate(want);
    out.into()
}

fn prepare_for_rate(sound: &DecodedSoundboard, rate: u32) -> (Arc<[f32]>, Arc<[f32]>, bool) {
    if rate == sound.rate {
        return (Arc::clone(&sound.pcm_l), Arc::clone(&sound.pcm_r), sound.stereo);
    }
    let l = resample_channel(&sound.pcm_l, sound.rate, rate);
    let r = if sound.stereo {
        resample_channel(&sound.pcm_r, sound.rate, rate)
    } else {
        Arc::clone(&l)
    };
    (l, r, sound.stereo)
}

enum Cmd {
    Play {
        play_id: u64,
        uid: i64,
        sound_id: i64,
        pcm_l: Arc<[f32]>,
        pcm_r: Arc<[f32]>,
        stereo: bool,
        total_frames: usize,
        clip_gain: f32,
        user_gain: f32,
        /// When true, updates `preview_pos` atomic so the cropper playhead tracks it.
        is_preview: bool,
    },
    SetUserGain {
        uid: i64,
        gain: f32,
    },
    SetMasterGain {
        gain: f32,
    },
    SetPreviewGain {
        gain: f32,
    },
    StopPreview,
    StopAll,
}

struct VoiceSlot {
    #[allow(dead_code)]
    play_id: u64,
    uid: i64,
    sound_id: i64,
    pcm_l: Arc<[f32]>,
    pcm_r: Arc<[f32]>,
    stereo: bool,
    total_frames: usize,
    pos: usize,
    clip_gain: f32,
    current_gain: f32,
    target_gain: f32,
    /// Remaining frames of the 2 ms / 5 ms anti-click fade-out when stopped or re-triggered.
    fade_left: Option<u32>,
    fade_total: u32,
    /// True once this voice is counted in `active_counts` (cleared as soon as
    /// fade-out starts on a DJ re-trigger or stop so ring ownership transfers cleanly).
    counted_active: bool,
    is_preview: bool,
}

struct BusShared {
    busy: AtomicUsize,
    idle_frames: AtomicU64,
    /// Preview playback progress: `(pos_frames << 32) | total_frames` (0 when idle).
    preview_progress: AtomicU64,
}

/// Callback-owned soundboard mixer inside `OutputMix` (or `PreviewMix` outside voice).
/// Performs zero heap allocation during `render` / `sample`.
pub(crate) struct SoundboardVoices {
    cmds: HeapCons<Cmd>,
    events: HeapProd<(i64, bool)>,
    voices: [Option<VoiceSlot>; MAX_VOICES],
    live: usize,
    /// Fixed-size active play count per `uid` (bounded by `MAX_VOICES`, zero alloc).
    active_uids: [(i64, u16); MAX_VOICES],
    active_uid_len: usize,
    master_gain: f32,
    target_master_gain: f32,
    /// Gain ramp step per sample (~5 ms).
    ramp_step: f32,
    /// DJ re-trigger micro-fade length (2 ms, in frames).
    retrigger_fade_frames: u32,
    /// Stop fade length (5 ms, in frames).
    stop_fade_frames: u32,
    /// 1 ms fade-in length for newly started voices.
    onset_fade_frames: usize,
    shared: Arc<BusShared>,
    waiter: Option<Thread>,
    linger: u64,
    lingered: bool,
    activity_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    activity_dirty: bool,
}

impl SoundboardVoices {
    fn inc_uid(&mut self, uid: i64) {
        if uid <= 0 {
            return;
        }
        for i in 0..self.active_uid_len {
            if self.active_uids[i].0 == uid {
                self.active_uids[i].1 = self.active_uids[i].1.saturating_add(1);
                return;
            }
        }
        if self.active_uid_len < MAX_VOICES {
            self.active_uids[self.active_uid_len] = (uid, 1);
            self.active_uid_len += 1;
            let _ = self.events.try_push((uid, true));
            self.activity_dirty = true;
        }
    }

    fn dec_uid(&mut self, uid: i64) {
        if uid <= 0 {
            return;
        }
        for i in 0..self.active_uid_len {
            if self.active_uids[i].0 == uid {
                if self.active_uids[i].1 <= 1 {
                    self.active_uid_len -= 1;
                    self.active_uids[i] = self.active_uids[self.active_uid_len];
                    let _ = self.events.try_push((uid, false));
                    self.activity_dirty = true;
                } else {
                    self.active_uids[i].1 -= 1;
                }
                return;
            }
        }
    }

    #[inline]
    pub fn has_live_stereo(&self) -> bool {
        if self.live == 0 {
            return false;
        }
        self.voices.iter().flatten().any(|v| v.stereo && !v.pcm_l.is_empty())
    }

    #[inline]
    pub fn begin(&mut self) {
        self.activity_dirty = false;
        while let Some(cmd) = self.cmds.try_pop() {
            match cmd {
                Cmd::Play {
                    play_id,
                    uid,
                    sound_id,
                    pcm_l,
                    pcm_r,
                    stereo,
                    total_frames,
                    clip_gain,
                    user_gain,
                    is_preview,
                } => {
                    // DJ re-trigger: immediately fade out any playing instance of
                    // the same `(uid, sound_id)` (or any prior preview if `is_preview`).
                    for idx in 0..MAX_VOICES {
                        let mut dec_target = None;
                        if let Some(v) = self.voices[idx].as_mut() {
                            let same = if is_preview {
                                v.is_preview
                            } else {
                                !v.is_preview && v.uid == uid && v.sound_id == sound_id
                            };
                            if same && v.fade_left.is_none() {
                                if v.pcm_l.is_empty() {
                                    // Silent tracking slot: finish immediately.
                                    v.pos = v.total_frames;
                                } else {
                                    v.fade_left = Some(self.retrigger_fade_frames);
                                    v.fade_total = self.retrigger_fade_frames;
                                }
                                if v.counted_active {
                                    v.counted_active = false;
                                    dec_target = Some(v.uid);
                                }
                            }
                        }
                        if let Some(target_uid) = dec_target {
                            self.dec_uid(target_uid);
                        }
                    }

                    // Pick an empty slot; if full, recycle a fading-out slot first.
                    let slot_idx = self
                        .voices
                        .iter()
                        .position(|v| v.is_none())
                        .or_else(|| self.voices.iter().position(|v| v.as_ref().is_some_and(|s| s.fade_left.is_some())));

                    if let Some(idx) = slot_idx {
                        if let Some(evicted) = self.voices[idx].take() {
                            if evicted.counted_active {
                                self.dec_uid(evicted.uid);
                            }
                            self.live = self.live.saturating_sub(1);
                            self.shared.busy.fetch_sub(1, Ordering::AcqRel);
                        }
                        let counted = !is_preview && uid > 0;
                        if counted {
                            self.inc_uid(uid);
                        }
                        if is_preview {
                            self.shared.preview_progress.store(
                                total_frames as u64 & 0xFFFF_FFFF,
                                Ordering::Release,
                            );
                        }
                        self.voices[idx] = Some(VoiceSlot {
                            play_id,
                            uid,
                            sound_id,
                            pcm_l,
                            pcm_r,
                            stereo,
                            total_frames,
                            pos: 0,
                            clip_gain,
                            current_gain: user_gain,
                            target_gain: user_gain,
                            fade_left: None,
                            fade_total: self.stop_fade_frames,
                            counted_active: counted,
                            is_preview,
                        });
                        self.live += 1;
                    } else {
                        self.shared.busy.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                Cmd::SetUserGain { uid, gain } => {
                    for v in self.voices.iter_mut().flatten() {
                        if !v.is_preview && v.uid == uid {
                            v.target_gain = gain;
                        }
                    }
                }
                Cmd::SetMasterGain { gain } => {
                    self.target_master_gain = gain;
                }
                Cmd::SetPreviewGain { gain } => {
                    for v in self.voices.iter_mut().flatten() {
                        if v.is_preview {
                            v.target_gain = gain;
                        }
                    }
                }
                Cmd::StopPreview => {
                    for v in self.voices.iter_mut().flatten() {
                        if v.is_preview && v.fade_left.is_none() {
                            v.fade_left = Some(self.stop_fade_frames);
                            v.fade_total = self.stop_fade_frames;
                        }
                    }
                    self.shared.preview_progress.store(0, Ordering::Release);
                }
                Cmd::StopAll => {
                    for idx in 0..MAX_VOICES {
                        let mut dec_target = None;
                        if let Some(v) = self.voices[idx].as_mut() {
                            if v.fade_left.is_none() {
                                if v.pcm_l.is_empty() {
                                    v.pos = v.total_frames;
                                } else {
                                    v.fade_left = Some(self.stop_fade_frames);
                                    v.fade_total = self.stop_fade_frames;
                                }
                            }
                            if v.counted_active {
                                v.counted_active = false;
                                dec_target = Some(v.uid);
                            }
                        }
                        if let Some(target_uid) = dec_target {
                            self.dec_uid(target_uid);
                        }
                    }
                    self.shared.preview_progress.store(0, Ordering::Release);
                }
            }
        }
    }

    /// Next stereo frame `(left, right)` summed across all active soundboard voices.
    #[inline]
    pub fn sample_stereo(&mut self) -> (f32, f32) {
        if self.live == 0 {
            self.master_gain = self.target_master_gain;
            return (0.0, 0.0);
        }
        // Smooth master gain ramp.
        let dm = self.target_master_gain - self.master_gain;
        if dm.abs() <= self.ramp_step {
            self.master_gain = self.target_master_gain;
        } else {
            self.master_gain += dm.signum() * self.ramp_step;
        }

        let mut sum_l = 0.0f32;
        let mut sum_r = 0.0f32;
        let mut any_preview = false;

        for idx in 0..MAX_VOICES {
            let mut finished = false;
            let mut dec_uid_val: Option<i64> = None;
            let mut clear_preview = false;

            if let Some(v) = self.voices[idx].as_mut() {
                if v.pos >= v.total_frames {
                    finished = true;
                } else {
                    // Smooth per-user gain ramp.
                    let dg = v.target_gain - v.current_gain;
                    if dg.abs() <= self.ramp_step {
                        v.current_gain = v.target_gain;
                    } else {
                        v.current_gain += dg.signum() * self.ramp_step;
                    }

                    // Only touch audio buffers if non-silent slot.
                    if !v.pcm_l.is_empty() {
                        let sl = v.pcm_l.get(v.pos).copied().unwrap_or(0.0);
                        let sr = if v.stereo {
                            v.pcm_r.get(v.pos).copied().unwrap_or(0.0)
                        } else {
                            sl
                        };
                        let mut env = 1.0f32;
                        if v.pos < self.onset_fade_frames {
                            env *= (v.pos + 1) as f32 / self.onset_fade_frames as f32;
                        }
                        if let Some(left) = v.fade_left.as_mut() {
                            if *left == 0 {
                                finished = true;
                            } else {
                                let t = *left as f32 / v.fade_total.max(1) as f32;
                                // Raised-cosine fade-out for zero click harmonics.
                                env *= 0.5 * (1.0 - (std::f32::consts::PI * t).cos());
                                *left -= 1;
                                if *left == 0 {
                                    finished = true;
                                }
                            }
                        }
                        let gain = v.clip_gain * v.current_gain * self.master_gain * env;
                        sum_l += sl * gain;
                        sum_r += sr * gain;
                    }

                    v.pos += 1;
                    if v.pos >= v.total_frames {
                        finished = true;
                    }
                    if v.is_preview && !finished {
                        any_preview = true;
                        let packed = ((v.pos as u64) << 32) | (v.total_frames as u64 & 0xFFFF_FFFF);
                        self.shared.preview_progress.store(packed, Ordering::Relaxed);
                    }
                }

                if finished {
                    if v.counted_active {
                        v.counted_active = false;
                        dec_uid_val = Some(v.uid);
                    }
                    if v.is_preview {
                        clear_preview = true;
                    }
                }
            }

            if finished {
                self.voices[idx] = None;
                self.live = self.live.saturating_sub(1);
                self.shared.busy.fetch_sub(1, Ordering::AcqRel);
                if let Some(uid) = dec_uid_val {
                    self.dec_uid(uid);
                }
                if clear_preview && !any_preview {
                    self.shared.preview_progress.store(0, Ordering::Release);
                }
            }
        }

        (sum_l, sum_r)
    }

    #[inline]
    pub fn end(&mut self, frames: usize) {
        if self.activity_dirty {
            if let Some(ref wake) = self.activity_wake {
                wake();
            }
            self.activity_dirty = false;
        }
        if self.live == 0 {
            let prev = self.shared.idle_frames.fetch_add(frames as u64, Ordering::AcqRel);
            if !self.lingered && prev + frames as u64 >= self.linger {
                self.lingered = true;
                if let Some(ref w) = self.waiter {
                    w.unpark();
                }
            }
        } else {
            self.shared.idle_frames.store(0, Ordering::Release);
            self.lingered = false;
        }
    }
}

/// Control handle to a `SoundboardVoices` instance on an output stream.
pub(crate) struct SoundboardBus {
    prod: Mutex<HeapProd<Cmd>>,
    events: Mutex<HeapCons<(i64, bool)>>,
    rate: u32,
    shared: Arc<BusShared>,
}

impl SoundboardBus {
    pub(crate) fn new(
        rate: u32,
        waiter: Option<Thread>,
        linger_frames: u64,
        activity_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> (Arc<Self>, SoundboardVoices) {
        let rate = rate.max(8_000);
        let (prod, cmds) = HeapRb::<Cmd>::new(CMD_RING_CAP).split();
        let (ev_prod, ev_cons) = HeapRb::<(i64, bool)>::new(EVENT_RING_CAP).split();
        let shared = Arc::new(BusShared {
            busy: AtomicUsize::new(0),
            idle_frames: AtomicU64::new(0),
            preview_progress: AtomicU64::new(0),
        });
        let retrigger_fade_frames = ((rate as u64 * 2) / 1000).max(16) as u32;
        let stop_fade_frames = ((rate as u64 * 5) / 1000).max(32) as u32;
        let onset_fade_frames = ((rate as u64) / 1000).max(8) as usize;
        let ramp_step = 1.0 / ((rate as f32 * 0.005).max(1.0));
        let voices = SoundboardVoices {
            cmds,
            events: ev_prod,
            voices: std::array::from_fn(|_| None),
            live: 0,
            active_uids: [(0, 0); MAX_VOICES],
            active_uid_len: 0,
            master_gain: 1.0,
            target_master_gain: 1.0,
            ramp_step,
            retrigger_fade_frames,
            stop_fade_frames,
            onset_fade_frames,
            shared: Arc::clone(&shared),
            waiter,
            linger: linger_frames,
            lingered: false,
            activity_wake,
            activity_dirty: false,
        };
        let bus = Arc::new(SoundboardBus {
            prod: Mutex::new(prod),
            events: Mutex::new(ev_cons),
            rate,
            shared,
        });
        (bus, voices)
    }

    pub fn drain_activity(&self) -> Vec<(i64, bool)> {
        let mut cons = self.events.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        while let Some(ev) = cons.try_pop() {
            out.push(ev);
        }
        out
    }

    pub fn play(
        &self,
        play_id: u64,
        uid: i64,
        sound_id: i64,
        sound: &DecodedSoundboard,
        clip_gain: f32,
        user_gain: f32,
        is_preview: bool,
    ) -> bool {
        let (pcm_l, pcm_r, stereo) = prepare_for_rate(sound, self.rate);
        let total_frames = pcm_l.len();
        if total_frames == 0 {
            return false;
        }
        self.shared.busy.fetch_add(1, Ordering::AcqRel);
        let ok = self
            .prod
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_push(Cmd::Play {
                play_id,
                uid,
                sound_id,
                pcm_l,
                pcm_r,
                stereo,
                total_frames,
                clip_gain,
                user_gain,
                is_preview,
            })
            .is_ok();
        if !ok {
            self.shared.busy.fetch_sub(1, Ordering::AcqRel);
        }
        ok
    }

    /// Track a muted peer's soundboard playback duration (0 audio output, full
    /// DJ-retrigger & blue glow ring accuracy without downloading audio).
    pub fn track_silent(&self, play_id: u64, uid: i64, sound_id: i64, duration_ms: u32) -> bool {
        let total_frames = ((duration_ms.max(50) as u64 * self.rate as u64) / 1000) as usize;
        let empty: Arc<[f32]> = Arc::from([]);
        self.shared.busy.fetch_add(1, Ordering::AcqRel);
        let ok = self
            .prod
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_push(Cmd::Play {
                play_id,
                uid,
                sound_id,
                pcm_l: Arc::clone(&empty),
                pcm_r: empty,
                stereo: false,
                total_frames,
                clip_gain: 0.0,
                user_gain: 0.0,
                is_preview: false,
            })
            .is_ok();
        if !ok {
            self.shared.busy.fetch_sub(1, Ordering::AcqRel);
        }
        ok
    }

    pub fn set_user_gain(&self, uid: i64, gain: f32) {
        let _ = self
            .prod
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_push(Cmd::SetUserGain { uid, gain });
    }

    pub fn set_master_gain(&self, gain: f32) {
        let _ = self
            .prod
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_push(Cmd::SetMasterGain { gain });
    }

    pub fn set_preview_gain(&self, gain: f32) {
        let _ = self
            .prod
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_push(Cmd::SetPreviewGain { gain });
    }

    pub fn stop_preview(&self) {
        let _ = self.prod.lock().unwrap_or_else(|e| e.into_inner()).try_push(Cmd::StopPreview);
    }

    pub fn stop_all(&self) {
        let _ = self.prod.lock().unwrap_or_else(|e| e.into_inner()).try_push(Cmd::StopAll);
    }

    pub fn busy(&self) -> usize {
        self.shared.busy.load(Ordering::Acquire)
    }

    pub fn preview_progress(&self) -> Option<(usize, usize)> {
        let v = self.shared.preview_progress.load(Ordering::Acquire);
        if v == 0 {
            return None;
        }
        let pos = (v >> 32) as usize;
        let total = (v & 0xFFFF_FFFF) as usize;
        (total > 0).then_some((pos.min(total), total))
    }
}

/// Standalone preview mix (outside voice): renders only `SoundboardVoices`.
pub(crate) struct SoundboardPreviewMix {
    n: usize,
    voices: SoundboardVoices,
}

impl SoundboardPreviewMix {
    pub(crate) fn new(out_ch: u16, voices: SoundboardVoices) -> Self {
        Self { n: out_ch.max(1) as usize, voices }
    }

    pub(crate) fn render<T>(&mut self, data: &mut [T])
    where
        T: cpal::SizedSample + cpal::FromSample<f32>,
    {
        self.voices.begin();
        for frame in data.chunks_exact_mut(self.n) {
            let (l, r) = self.voices.sample_stereo();
            if self.n >= 2 {
                let fl = T::from_sample(l.clamp(-1.0, 1.0));
                let fr = T::from_sample(r.clamp(-1.0, 1.0));
                frame[0] = fl;
                frame[1] = fr;
                for ch in &mut frame[2..] {
                    *ch = fl;
                }
            } else {
                let m = T::from_sample(((l + r) * 0.5).clamp(-1.0, 1.0));
                for ch in frame.iter_mut() {
                    *ch = m;
                }
            }
        }
        self.voices.end(data.len() / self.n);
    }
}

// ── Global Soundboard Router (live voice bus + standalone preview stream) ────

struct StandalonePreview {
    generation: u64,
    device: Option<String>,
    bus: Option<Arc<SoundboardBus>>,
    pending: Option<(DecodedSoundboard, f32)>,
}

struct SoundboardState {
    live: Option<Arc<SoundboardBus>>,
    standalone: Option<StandalonePreview>,
    next_gen: u64,
    user_gains: HashMap<i64, f32>,
    master_gain: f32,
    muted_all: bool,
    activity_sink: Option<Arc<dyn Fn(i64, bool) + Send + Sync>>,
}

impl SoundboardState {
    fn effective_master(&self) -> f32 {
        if self.muted_all { 0.0 } else { self.master_gain }
    }
}

fn state() -> &'static Mutex<SoundboardState> {
    static STATE: OnceLock<Mutex<SoundboardState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(SoundboardState {
            live: None,
            standalone: None,
            next_gen: 1,
            user_gains: HashMap::new(),
            master_gain: 1.0,
            muted_all: false,
            activity_sink: None,
        })
    })
}

/// Register the callback invoked on `(uid, active)` transitions (called once at core init).
pub fn set_activity_sink(sink: Arc<dyn Fn(i64, bool) + Send + Sync>) {
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    g.activity_sink = Some(sink);
}

/// Flush pending activity transitions from the live bus to `activity_sink`.
pub(crate) fn flush_live_activity() {
    let (events, sink) = {
        let g = state().lock().unwrap_or_else(|e| e.into_inner());
        let events = g.live.as_ref().map(|b| b.drain_activity()).unwrap_or_default();
        (events, g.activity_sink.clone())
    };
    if let Some(sink) = sink {
        for (uid, active) in events {
            sink(uid, active);
        }
    }
}

/// Build the wake closure passed to `SoundboardBus::new` for a live voice output stream.
pub(crate) fn live_activity_waker() -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(|| {
        // Defer draining off the real-time audio callback thread onto a tiny
        // non-blocking wake (or spawn only on state flip, never per frame).
        std::thread::spawn(flush_live_activity);
    })
}

pub(crate) fn register_live(bus: &Arc<SoundboardBus>) {
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    bus.set_master_gain(g.effective_master());
    for (&uid, &gain) in &g.user_gains {
        bus.set_user_gain(uid, gain);
    }
    g.live = Some(Arc::clone(bus));
}

pub(crate) fn retire_live(bus: &Arc<SoundboardBus>) {
    let (events, sink) = {
        let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
        if g.live.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, bus)) {
            bus.stop_all();
            let ev = bus.drain_activity();
            g.live = None;
            (ev, g.activity_sink.clone())
        } else {
            (Vec::new(), None)
        }
    };
    if let Some(sink) = sink {
        for (uid, active) in events {
            sink(uid, active);
        }
    }
}

pub fn set_user_gain(uid: i64, linear_gain: f32) {
    let gain = if linear_gain.is_finite() { linear_gain.clamp(0.0, 8.0) } else { 1.0 };
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    g.user_gains.insert(uid, gain);
    if let Some(ref bus) = g.live {
        bus.set_user_gain(uid, gain);
    }
}

pub fn set_master_volume(volume: f32, muted_all: bool) {
    let vol = if volume.is_finite() { volume.clamp(0.0, 2.0) } else { 1.0 };
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    g.master_gain = vol;
    g.muted_all = muted_all;
    let eff = g.effective_master();
    if let Some(ref bus) = g.live {
        bus.set_master_gain(eff);
    }
    if let Some(ref st) = g.standalone {
        if let Some(ref bus) = st.bus {
            bus.set_master_gain(eff);
        }
    }
}

pub fn set_preview_gain(linear_gain: f32) {
    let gain = if linear_gain.is_finite() { linear_gain.clamp(0.0, 2.5) } else { 1.0 };
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref bus) = g.live {
        bus.set_preview_gain(gain);
    }
    if let Some(ref mut st) = g.standalone {
        if let Some(ref bus) = st.bus {
            bus.set_preview_gain(gain);
        }
        if let Some((_, ref mut pending_gain)) = st.pending {
            *pending_gain = gain;
        }
    }
}

pub fn play_in_voice(
    play_id: u64,
    uid: i64,
    sound_id: i64,
    sound: &DecodedSoundboard,
    clip_gain: f32,
) -> bool {
    let g = state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(ref bus) = g.live else { return false };
    let user_gain = g.user_gains.get(&uid).copied().unwrap_or(1.0);
    bus.play(play_id, uid, sound_id, sound, clip_gain.clamp(0.0, 2.5), user_gain, false)
}

pub fn track_silent_in_voice(play_id: u64, uid: i64, sound_id: i64, duration_ms: u32) -> bool {
    let g = state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(ref bus) = g.live else { return false };
    bus.track_silent(play_id, uid, sound_id, duration_ms)
}

pub fn stop_all_in_voice() {
    let g = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref bus) = g.live {
        bus.stop_all();
    }
}

/// Preview a soundboard clip (or cropped buffer) locally on the chosen voice output device.
/// Uses the live voice stream if connected, else opens a short-lived preview stream.
pub fn play_preview(sound: DecodedSoundboard, gain: f32, output_device: Option<String>) {
    let gain = if gain.is_finite() { gain.clamp(0.0, 2.5) } else { 1.0 };
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref bus) = g.live {
        bus.play(0, PREVIEW_UID, 0, &sound, 1.0, gain, true);
        return;
    }
    if let Some(ref mut st) = g.standalone {
        if st.device == output_device {
            if let Some(ref bus) = st.bus {
                bus.play(0, PREVIEW_UID, 0, &sound, 1.0, gain, true);
                return;
            }
            st.pending = Some((sound, gain));
            return;
        }
        // Different output device: stop the old standalone stream and spawn a fresh one.
        if let Some(ref bus) = st.bus {
            bus.stop_preview();
        }
    }
    let generation = g.next_gen;
    g.next_gen += 1;
    g.standalone = Some(StandalonePreview {
        generation,
        device: output_device.clone(),
        bus: None,
        pending: Some((sound, gain)),
    });
    drop(g);

    let _ = std::thread::Builder::new()
        .name("decibell-sb-preview".into())
        .spawn(move || run_standalone_preview(generation, output_device));
}

pub fn stop_preview() {
    let g = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref bus) = g.live {
        bus.stop_preview();
    }
    if let Some(ref st) = g.standalone {
        if let Some(ref bus) = st.bus {
            bus.stop_preview();
        }
    }
}

/// Returns `Some((elapsed_frames, total_frames))` while a local preview is playing.
pub fn preview_progress() -> Option<(usize, usize)> {
    let g = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref bus) = g.live {
        if let Some(p) = bus.preview_progress() {
            return Some(p);
        }
    }
    if let Some(ref st) = g.standalone {
        if let Some(ref bus) = st.bus {
            return bus.preview_progress();
        }
    }
    None
}

fn run_standalone_preview(generation: u64, device_name: Option<String>) {
    let this_thread = std::thread::current();
    let holder: Arc<Mutex<Option<Arc<SoundboardBus>>>> = Arc::new(Mutex::new(None));
    let holder_cb = Arc::clone(&holder);
    let waiter = this_thread.clone();

    let stream = build_soundboard_preview_stream(
        device_name.as_deref(),
        Box::new(move |rate, out_ch| {
            let linger = (rate as u64) / 4; // 250 ms silence linger before closing
            let (bus, voices) = SoundboardBus::new(rate, Some(waiter), linger, None);
            *holder_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(bus);
            SoundboardPreviewMix::new(out_ch, voices)
        }),
    );

    let bus = holder.lock().unwrap_or_else(|e| e.into_inner()).take();
    let (Some(_stream), Some(bus)) = (stream, bus) else {
        let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
        if g.standalone.as_ref().is_some_and(|s| s.generation == generation) {
            g.standalone = None;
        }
        return;
    };

    // Optional OS default device change watch so Windows default switch closes cleanly.
    let _watch = followed_default_role(device_name.as_deref()).and_then(|role: DefaultRole| {
        let t = this_thread.clone();
        DefaultDeviceWatch::start_with(move |input, changed_role| {
            if !input && changed_role == role {
                t.unpark();
            }
            true
        })
    });

    {
        let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
        let eff_master = g.effective_master();
        let Some(st) = g.standalone.as_mut().filter(|s| s.generation == generation) else {
            return;
        };
        bus.set_master_gain(eff_master);
        st.bus = Some(Arc::clone(&bus));
        if let Some((sound, gain)) = st.pending.take() {
            bus.play(0, PREVIEW_UID, 0, &sound, 1.0, gain, true);
        }
    }

    loop {
        std::thread::park_timeout(std::time::Duration::from_secs(2));
        let superseded = {
            let g = state().lock().unwrap_or_else(|e| e.into_inner());
            !g.standalone.as_ref().is_some_and(|s| s.generation == generation)
        };
        if superseded {
            break;
        }
        if bus.busy() == 0 && bus.shared.idle_frames.load(Ordering::Acquire) >= (bus.rate as u64 / 4) {
            break;
        }
    }

    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    if g.standalone.as_ref().is_some_and(|s| s.generation == generation) {
        g.standalone = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_sound(val_l: f32, val_r: f32, frames: usize) -> DecodedSoundboard {
        DecodedSoundboard {
            pcm_l: vec![val_l; frames].into(),
            pcm_r: vec![val_r; frames].into(),
            stereo: (val_l - val_r).abs() > 1e-6,
            rate: 48_000,
            duration_ms: ((frames as u64 * 1000) / 48_000).max(1) as u32,
        }
    }

    #[test]
    fn multi_sound_and_same_user_overlap_mix_cleanly() {
        let (bus, mut voices) = SoundboardBus::new(48_000, None, u64::MAX, None);
        let s1 = test_sound(0.25, 0.25, 4800);
        let s2 = test_sound(0.15, 0.30, 4800);
        assert!(bus.play(1, 10, 100, &s1, 1.0, 1.0, false));
        assert!(bus.play(2, 10, 101, &s2, 1.0, 1.0, false)); // same user, different sound
        voices.begin();
        // Activity should emit (10, true) exactly once.
        assert_eq!(bus.drain_activity(), vec![(10, true)]);
        // Skip 1 ms onset ramp (48 samples).
        for _ in 0..64 {
            voices.sample_stereo();
        }
        let (l, r) = voices.sample_stereo();
        assert!((l - 0.40).abs() < 1e-4, "expected 0.40 left, got {l}");
        assert!((r - 0.55).abs() < 1e-4, "expected 0.55 right, got {r}");
        // Drain to completion.
        for _ in 0..5000 {
            voices.sample_stereo();
        }
        assert_eq!(bus.drain_activity(), vec![(10, false)]);
        assert_eq!(bus.busy(), 0);
    }

    #[test]
    fn dj_retrigger_fades_previous_without_clicking_and_restarts_immediately() {
        let (bus, mut voices) = SoundboardBus::new(48_000, None, u64::MAX, None);
        // Tone 1: constant +0.6; re-trigger same (uid=7, sound_id=42) mid-playback.
        let s = test_sound(0.6, 0.6, 4800);
        assert!(bus.play(1, 7, 42, &s, 1.0, 1.0, false));
        voices.begin();
        let mut prev = 0.0f32;
        for _ in 0..500 {
            let (l, _) = voices.sample_stereo();
            prev = l;
        }
        assert!((prev - 0.6).abs() < 1e-4);

        // DJ re-trigger same (uid=7, sound_id=42).
        assert!(bus.play(2, 7, 42, &s, 1.0, 1.0, false));
        voices.begin();
        let mut max_step = 0.0f32;
        for _ in 0..300 {
            let (l, _) = voices.sample_stereo();
            max_step = max_step.max((l - prev).abs());
            prev = l;
        }
        // Smooth 2 ms cosine crossfade + 1 ms onset ramp keeps every sample step tiny (no click/pop).
        assert!(max_step < 0.03, "re-trigger step too sharp (click risk): {max_step}");
        // After the 2 ms fade-out (96 samples), only the new instance remains at 0.6.
        assert!((prev - 0.6).abs() < 1e-4, "expected single new instance at 0.6, got {prev}");
    }

    #[test]
    fn live_per_peer_gain_and_mute_ramp_smoothly() {
        let (bus, mut voices) = SoundboardBus::new(48_000, None, u64::MAX, None);
        let s = test_sound(0.5, 0.5, 4800);
        assert!(bus.play(1, 5, 1, &s, 1.0, 1.0, false));
        voices.begin();
        let mut prev = 0.0f32;
        for _ in 0..200 {
            prev = voices.sample_stereo().0;
        }
        assert!((prev - 0.5).abs() < 1e-4);

        // Mute peer 5 mid-sound.
        bus.set_user_gain(5, 0.0);
        voices.begin();
        let mut max_step = 0.0f32;
        for _ in 0..400 {
            let l = voices.sample_stereo().0;
            max_step = max_step.max((l - prev).abs());
            prev = l;
        }
        assert!(max_step < 0.01, "mute ramp too sharp: {max_step}");
        assert!(prev.abs() < 1e-5, "muted peer should reach 0.0, got {prev}");
    }

    #[test]
    fn silent_tracking_slot_emits_blue_ring_transitions_without_audio() {
        let (bus, mut voices) = SoundboardBus::new(48_000, None, u64::MAX, None);
        assert!(bus.track_silent(1, 99, 7, 100)); // 100 ms = 4800 frames
        voices.begin();
        assert_eq!(bus.drain_activity(), vec![(99, true)]);
        for _ in 0..4799 {
            let (l, r) = voices.sample_stereo();
            assert_eq!(l, 0.0);
            assert_eq!(r, 0.0);
        }
        assert!(bus.drain_activity().is_empty());
        voices.sample_stereo();
        assert_eq!(bus.drain_activity(), vec![(99, false)]);
    }

    #[test]
    fn preview_respects_master_and_live_preview_gain() {
        let (bus, mut voices) = SoundboardBus::new(48_000, None, u64::MAX, None);
        let s = test_sound(0.5, 0.5, 4800);
        bus.set_master_gain(0.5);
        assert!(bus.play(0, PREVIEW_UID, 0, &s, 1.0, 1.0, true));
        voices.begin();
        let mut last = 0.0f32;
        for _ in 0..400 {
            last = voices.sample_stereo().0;
        }
        assert!((last - 0.25).abs() < 1e-4, "expected 0.5 * 0.5 = 0.25, got {last}");

        // Live preview volume slider update (e.g. 200% in upload cropper).
        bus.set_preview_gain(2.0);
        voices.begin();
        for _ in 0..400 {
            last = voices.sample_stereo().0;
        }
        assert!((last - 0.5).abs() < 1e-4, "expected 0.5 * 2.0 * 0.5 = 0.5, got {last}");

        // Live master soundboard mute zeroes the preview cleanly.
        bus.set_master_gain(0.0);
        voices.begin();
        for _ in 0..400 {
            last = voices.sample_stereo().0;
        }
        assert!(last.abs() < 1e-5, "muted master should silence preview, got {last}");
    }
}
