//! Secondary audio input capture, resampling, optional voice processing,
//! independent activity gating, and drift-bounded mixing into outgoing voice.
//!
//! Shared by both the live voice pipeline (`pipeline.rs`) and the out-of-voice
//! microphone test (`mic_test.rs`) so testing matches voice transmission 1:1.

use std::sync::{Arc, Mutex};

use ringbuf::{
    traits::{Consumer, Split},
    HeapCons, HeapProd, HeapRb,
};

use super::audio_device::{build_input_stream_with_mode, same_capture_device};
use super::capture_chain::{self, soft_input_limit, CaptureChain, StereoCaptureChain, GATE_TAIL_FRAMES};
use super::codec::{FRAME_SIZE, SAMPLE_RATE, STEREO_FRAME_SAMPLES};
use super::voice_gate::Gate as VoiceGate;

/// Maximum buffered 48 kHz frames on the secondary input before excess oldest
/// samples are trimmed (60 ms cap absorbs fast-clock drift without latency growth).
const MAX_BUFFERED_FRAMES: usize = 3;
/// Target cushion left in the buffer when trimming excess drift samples (40 ms).
const TRIM_KEEP_FRAMES: usize = 2;

/// What the secondary activity gate decided for one 20 ms frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SecondaryTx {
    /// Silent or gated off (do not mix into outgoing audio).
    Silent,
    /// Actively carrying audio.
    Active,
    /// Fade-out tail frame (0..GATE_TAIL_FRAMES); carries faded audio to avoid clicks.
    Tail(u32),
}

impl SecondaryTx {
    pub fn carries_audio(self) -> bool {
        !matches!(self, Self::Silent)
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }

    pub fn tail_index(self) -> Option<u32> {
        match self {
            Self::Tail(idx) => Some(idx),
            _ => None,
        }
    }
}

/// Independent activity gate for the secondary input.
///
/// Opens on any audio above `-60 dBFS` (6 dB hysteresis, 200 ms hangover, 60 ms
/// fade-out tail) so instruments, soundboards, and virtual cables transmit
/// whenever they produce sound — independent of the primary mic's voice gate —
/// while silent secondary devices drop back to UDP keepalive cadence.
/// Respects Mute/Deafen and Push-to-Talk/Push-to-Mute (`hotkey_gate == Closed`).
pub(crate) struct SecondaryGate {
    open: bool,
    hang_remaining: u32,
    tail_remaining: u32,
}

impl SecondaryGate {
    const OPEN_DB: f32 = -60.0;
    const CLOSE_DB: f32 = -66.0;
    const HANG_FRAMES: u32 = 10; // 200 ms
    const FADE_IN_SAMPLES: usize = 240; // 5 ms mono (or 2.5 ms stereo pairs)

    pub fn new() -> Self {
        Self {
            open: false,
            hang_remaining: 0,
            tail_remaining: 0,
        }
    }

    pub fn reset(&mut self) {
        self.open = false;
        self.hang_remaining = 0;
        self.tail_remaining = 0;
    }

    pub fn wants_processing(&self, muted: bool) -> bool {
        !muted || self.open || self.tail_remaining > 0
    }

    /// Evaluate the gate on `frame` (mono 960 or interleaved stereo 1920),
    /// applying click-free fade-in / fade-out shaping in place.
    pub fn step(&mut self, frame: &mut [i16], muted: bool, hotkey_gate: VoiceGate, stereo: bool) -> SecondaryTx {
        let rms = capture_chain::rms_db(frame);
        let blocked = muted || hotkey_gate == VoiceGate::Closed;
        let should_open = if blocked {
            false
        } else if self.open {
            if rms >= Self::CLOSE_DB {
                self.hang_remaining = Self::HANG_FRAMES;
                true
            } else if self.hang_remaining > 0 {
                self.hang_remaining -= 1;
                true
            } else {
                false
            }
        } else {
            if rms >= Self::OPEN_DB {
                self.hang_remaining = Self::HANG_FRAMES;
                true
            } else {
                false
            }
        };

        let was_open = self.open;
        self.open = should_open;

        if self.open {
            self.tail_remaining = 0;
            if !was_open {
                fade_in(frame, Self::FADE_IN_SAMPLES, stereo);
            }
            SecondaryTx::Active
        } else if was_open {
            self.tail_remaining = GATE_TAIL_FRAMES;
            let idx = 0;
            fade_tail(frame, idx, stereo);
            self.tail_remaining -= 1;
            SecondaryTx::Tail(idx)
        } else if self.tail_remaining > 0 {
            let idx = GATE_TAIL_FRAMES - self.tail_remaining;
            fade_tail(frame, idx, stereo);
            self.tail_remaining -= 1;
            SecondaryTx::Tail(idx)
        } else {
            SecondaryTx::Silent
        }
    }
}

fn fade_in(frame: &mut [i16], ramp_frames: usize, stereo: bool) {
    if stereo {
        let pairs = (frame.len() / 2).min(ramp_frames);
        let denom = pairs.max(1) as f32;
        for i in 0..pairs {
            let g = (i + 1) as f32 / denom;
            frame[i * 2] = (frame[i * 2] as f32 * g) as i16;
            frame[i * 2 + 1] = (frame[i * 2 + 1] as f32 * g) as i16;
        }
    } else {
        let n = frame.len().min(ramp_frames);
        let denom = n.max(1) as f32;
        for (i, s) in frame[..n].iter_mut().enumerate() {
            let g = (i + 1) as f32 / denom;
            *s = (*s as f32 * g) as i16;
        }
    }
}

fn fade_tail(frame: &mut [i16], tail_idx: u32, stereo: bool) {
    let g0 = 1.0 - (tail_idx as f32 / GATE_TAIL_FRAMES as f32);
    let g1 = 1.0 - ((tail_idx + 1) as f32 / GATE_TAIL_FRAMES as f32);
    if stereo {
        let pairs = frame.len() / 2;
        let denom = pairs.max(1) as f32;
        for i in 0..pairs {
            let t = i as f32 / denom;
            let g = g0 + (g1 - g0) * t;
            frame[i * 2] = (frame[i * 2] as f32 * g) as i16;
            frame[i * 2 + 1] = (frame[i * 2 + 1] as f32 * g) as i16;
        }
    } else {
        let denom = frame.len().max(1) as f32;
        for (i, s) in frame.iter_mut().enumerate() {
            let t = i as f32 / denom;
            let g = g0 + (g1 - g0) * t;
            *s = (*s as f32 * g) as i16;
        }
    }
}

/// Mix `secondary` into `primary` in place with transparent soft-knee peak limiting.
///
/// - If `!secondary_active`: leaves `primary` untouched.
/// - If `!primary_active && secondary_active`: replaces `primary` with `secondary`
///   so gated-off primary room noise never bleeds into secondary-only audio.
/// - If both are active: sums in `f32` and runs through `soft_input_limit` to
///   prevent digital hard-clipping.
pub(crate) fn mix_frames_i16(
    primary: &mut [i16],
    primary_active: bool,
    secondary: &[i16],
    secondary_active: bool,
) {
    debug_assert_eq!(primary.len(), secondary.len());
    if !secondary_active {
        return;
    }
    if !primary_active {
        primary.copy_from_slice(secondary);
        return;
    }
    for (p, &s) in primary.iter_mut().zip(secondary.iter()) {
        let sum = (*p as f32 + s as f32) / 32768.0;
        let limited = soft_input_limit(sum);
        *p = (limited * 32768.0).clamp(-32768.0, 32767.0) as i16;
    }
}

/// Manages an optional secondary capture stream, resampler/DSP chain, drift-bounded
/// buffer, and independent activity gate.
pub(crate) struct SecondaryInput {
    enabled: bool,
    device_name: Option<String>,
    volume: f32,
    processing: bool,
    stereo: bool,
    ns_level: u8,
    agc_enabled: bool,
    /// True once at least one whole frame has been captured from the current stream
    /// (prevents zero-padding startup jitter before the device delivers its first callback).
    primed: bool,
    stream: Option<cpal::Stream>,
    prod: Arc<Mutex<HeapProd<i16>>>,
    cons: Arc<Mutex<HeapCons<i16>>>,
    mono_chain: CaptureChain,
    stereo_chain: StereoCaptureChain,
    gate: SecondaryGate,
}

impl SecondaryInput {
    pub fn new(volume: f32, processing: bool, stereo: bool, ns_level: u8, agc_enabled: bool) -> Self {
        let (prod, cons) = HeapRb::<i16>::new(SAMPLE_RATE as usize * 2).split();
        let volume = volume.clamp(0.0, 2.0);
        let mut mono_chain = CaptureChain::new(SAMPLE_RATE);
        mono_chain.set_input_gain(volume);
        let stereo_chain = StereoCaptureChain::new(SAMPLE_RATE, volume);
        let mut this = Self {
            enabled: false,
            device_name: None,
            volume,
            processing,
            stereo,
            ns_level,
            agc_enabled,
            primed: false,
            stream: None,
            prod: Arc::new(Mutex::new(prod)),
            cons: Arc::new(Mutex::new(cons)),
            mono_chain,
            stereo_chain,
            gate: SecondaryGate::new(),
        };
        this.sync_processing_stages();
        this
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn device_name(&self) -> Option<&str> {
        self.device_name.as_deref()
    }

    pub fn has_stream(&self) -> bool {
        self.stream.is_some()
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 2.0);
        self.mono_chain.set_input_gain(self.volume);
        self.stereo_chain.set_input_gain(self.volume);
    }

    pub fn set_processing(&mut self, processing: bool) {
        if self.processing != processing {
            self.processing = processing;
            self.sync_processing_stages();
        }
    }

    pub fn set_primary_ns_level(&mut self, level: u8) {
        if self.ns_level != level {
            self.ns_level = level;
            self.sync_processing_stages();
        }
    }

    pub fn set_primary_agc(&mut self, enabled: bool) {
        if self.agc_enabled != enabled {
            self.agc_enabled = enabled;
            self.sync_processing_stages();
        }
    }

    fn sync_processing_stages(&mut self) {
        if self.processing && !self.stereo {
            self.mono_chain.set_ns_level(self.ns_level);
            self.mono_chain.set_agc(self.agc_enabled);
        } else {
            self.mono_chain.set_ns_level(0);
            self.mono_chain.set_agc(false);
        }
    }

    /// Close any open secondary stream and clear buffered audio.
    pub fn close(&mut self) {
        self.stream = None;
        self.primed = false;
        self.gate.reset();
        if let Ok(mut c) = self.cons.lock() {
            while c.try_pop().is_some() {}
        }
        self.mono_chain.clear_capture();
        self.stereo_chain.clear_capture();
    }

    /// Apply enabled / device / stereo settings and (re)open or close the capture
    /// stream, respecting the duplicate-device guard against `primary_device`.
    pub fn configure(
        &mut self,
        host: &cpal::Host,
        enabled: bool,
        device_name: Option<String>,
        primary_device: Option<&str>,
        stereo: bool,
        wake: Option<std::thread::Thread>,
    ) {
        self.enabled = enabled;
        self.device_name = device_name;
        self.stereo = stereo;
        self.sync_processing_stages();
        self.reopen(host, primary_device, wake);
    }

    /// Re-evaluate and reopen/close the stream (e.g., when primary device,
    /// secondary device, studio mode, or OS default input changes).
    pub fn reopen(
        &mut self,
        host: &cpal::Host,
        primary_device: Option<&str>,
        wake: Option<std::thread::Thread>,
    ) {
        self.close();
        if !self.enabled {
            return;
        }
        if same_capture_device(host, primary_device, self.device_name.as_deref()) {
            log::info!(
                "[pipeline] Secondary input ({:?}) matches primary input ({:?}) — skipping duplicate capture",
                self.device_name,
                primary_device
            );
            return;
        }
        match build_input_stream_with_mode(
            host,
            self.device_name.as_deref(),
            Arc::clone(&self.prod),
            wake,
            None,
            self.stereo,
        ) {
            Some((stream, rate)) => {
                self.stream = Some(stream);
                self.mono_chain.set_input_rate(rate);
                self.stereo_chain.set_input_rate(rate);
                log::info!(
                    "[pipeline] Secondary input opened: {:?} @ {}Hz ({}, processing={})",
                    self.device_name,
                    rate,
                    if self.stereo { "stereo" } else { "mono" },
                    self.processing && !self.stereo
                );
            }
            None => {
                log::warn!("[pipeline] Failed to open secondary input device: {:?}", self.device_name);
            }
        }
    }

    /// Pull one drift-bounded 20 ms mono frame aligned to the primary mic's cadence,
    /// run gain / optional DSP, and evaluate the secondary activity gate.
    pub fn step_mono_for_mix(
        &mut self,
        muted: bool,
        hotkey_gate: VoiceGate,
    ) -> Option<([i16; FRAME_SIZE], SecondaryTx)> {
        if self.stream.is_none() {
            return None;
        }
        self.drain_mono_bounded();
        let mut frame = if self.primed {
            self.mono_chain.take_frame_padded()?
        } else {
            let f = self.mono_chain.next_frame()?;
            self.primed = true;
            f
        };
        if self.gate.wants_processing(muted) {
            self.mono_chain.process(&mut frame);
        }
        let tx = self.gate.step(&mut frame, muted, hotkey_gate, false);
        Some((frame, tx))
    }

    /// Pull one whole 20 ms mono frame when secondary is driving cadence standalone
    /// (primary input device is absent/unplugged).
    pub fn step_mono_standalone(
        &mut self,
        muted: bool,
        hotkey_gate: VoiceGate,
    ) -> Option<([i16; FRAME_SIZE], SecondaryTx)> {
        if self.stream.is_none() {
            return None;
        }
        self.drain_mono_bounded();
        let mut frame = self.mono_chain.next_frame()?;
        self.primed = true;
        if self.gate.wants_processing(muted) {
            self.mono_chain.process(&mut frame);
        }
        let tx = self.gate.step(&mut frame, muted, hotkey_gate, false);
        Some((frame, tx))
    }

    /// Pull one drift-bounded 20 ms stereo frame aligned to the primary mic's cadence
    /// (Music / Studio Mode).
    pub fn step_stereo_for_mix(
        &mut self,
        muted: bool,
        hotkey_gate: VoiceGate,
    ) -> Option<([i16; STEREO_FRAME_SAMPLES], SecondaryTx)> {
        if self.stream.is_none() {
            return None;
        }
        self.drain_stereo_bounded();
        let mut frame = if self.primed {
            self.stereo_chain.take_frame_padded()?
        } else {
            let f = self.stereo_chain.next_frame()?;
            self.primed = true;
            f
        };
        self.stereo_chain.process_raw(&mut frame);
        let tx = self.gate.step(&mut frame, muted, hotkey_gate, true);
        Some((frame, tx))
    }

    /// Pull one whole 20 ms stereo frame when driving cadence standalone.
    pub fn step_stereo_standalone(
        &mut self,
        muted: bool,
        hotkey_gate: VoiceGate,
    ) -> Option<([i16; STEREO_FRAME_SAMPLES], SecondaryTx)> {
        if self.stream.is_none() {
            return None;
        }
        self.drain_stereo_bounded();
        let mut frame = self.stereo_chain.next_frame()?;
        self.primed = true;
        self.stereo_chain.process_raw(&mut frame);
        let tx = self.gate.step(&mut frame, muted, hotkey_gate, true);
        Some((frame, tx))
    }

    fn drain_mono_bounded(&mut self) {
        if let Ok(mut cons) = self.cons.lock() {
            self.mono_chain.pull(&mut cons);
        }
        self.mono_chain.trim_to_max_samples(
            FRAME_SIZE * MAX_BUFFERED_FRAMES,
            FRAME_SIZE * TRIM_KEEP_FRAMES,
        );
    }

    fn drain_stereo_bounded(&mut self) {
        if let Ok(mut cons) = self.cons.lock() {
            self.stereo_chain.pull(&mut cons);
        }
        self.stereo_chain.trim_to_max_samples(
            STEREO_FRAME_SAMPLES * MAX_BUFFERED_FRAMES,
            STEREO_FRAME_SAMPLES * TRIM_KEEP_FRAMES,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::traits::Producer;

    #[test]
    fn mix_frames_prevents_hard_clipping_and_avoids_primary_bleed() {
        // Primary gated off + secondary active: primary room noise is replaced, never leaked.
        let mut primary = [2000i16; FRAME_SIZE];
        let secondary = [8000i16; FRAME_SIZE];
        mix_frames_i16(&mut primary, false, &secondary, true);
        assert_eq!(primary[0], 8000);

        // Secondary silent: primary untouched.
        let mut primary2 = [5000i16; FRAME_SIZE];
        mix_frames_i16(&mut primary2, true, &secondary, false);
        assert_eq!(primary2[0], 5000);

        // Both active at near full scale: soft_input_limit compresses cleanly below i16::MAX.
        let mut hot_primary = [30_000i16; FRAME_SIZE];
        let hot_secondary = [30_000i16; FRAME_SIZE];
        mix_frames_i16(&mut hot_primary, true, &hot_secondary, true);
        assert!(hot_primary[0] > 28_000 && hot_primary[0] < i16::MAX, "soft-limited peak: {}", hot_primary[0]);

        // Stereo frame mixing works identically.
        let mut stereo_p = [12_000i16; STEREO_FRAME_SAMPLES];
        let stereo_s = [6_000i16; STEREO_FRAME_SAMPLES];
        mix_frames_i16(&mut stereo_p, true, &stereo_s, true);
        assert!((stereo_p[0] as i32 - 18_000).abs() <= 2);
    }

    #[test]
    fn secondary_gate_opens_on_audio_and_respects_mute_and_ptt() {
        let mut gate = SecondaryGate::new();
        let mut silent = [0i16; FRAME_SIZE];
        assert_eq!(gate.step(&mut silent, false, VoiceGate::Vad, false), SecondaryTx::Silent);

        // Loud audio opens immediately even in VAD mode.
        let mut loud = [10_000i16; FRAME_SIZE];
        assert_eq!(gate.step(&mut loud, false, VoiceGate::Vad, false), SecondaryTx::Active);
        // First sample was faded in smoothly.
        assert!(loud[0].abs() < 10_000);
        assert_eq!(loud[FRAME_SIZE - 1], 10_000);

        // Muting transitions cleanly through the 3-frame fade-out tail and then silences.
        let mut loud2 = [10_000i16; FRAME_SIZE];
        assert_eq!(gate.step(&mut loud2, true, VoiceGate::Vad, false), SecondaryTx::Tail(0));
        assert_eq!(gate.step(&mut loud2, true, VoiceGate::Vad, false), SecondaryTx::Tail(1));
        assert_eq!(gate.step(&mut loud2, true, VoiceGate::Vad, false), SecondaryTx::Tail(2));
        assert_eq!(gate.step(&mut loud2, true, VoiceGate::Vad, false), SecondaryTx::Silent);

        // PTT closed (VoiceGate::Closed) also blocks opening.
        let mut loud3 = [10_000i16; FRAME_SIZE];
        assert_eq!(gate.step(&mut loud3, false, VoiceGate::Closed, false), SecondaryTx::Silent);
    }

    #[test]
    fn drift_bounding_caps_fast_clock_and_pads_slow_clock() {
        let mut chain = CaptureChain::new(SAMPLE_RATE);
        let (mut prod, mut cons) = HeapRb::<i16>::new(FRAME_SIZE * 10).split();
        // Push 5 frames (100 ms) simulating fast secondary clock backlog.
        for f in 0..5i16 {
            for _ in 0..FRAME_SIZE {
                let _ = prod.try_push((f + 1) * 1000);
            }
        }
        chain.pull(&mut cons);
        assert_eq!(chain.buffered_samples(), FRAME_SIZE * 5);

        let trimmed = chain.trim_to_max_samples(FRAME_SIZE * MAX_BUFFERED_FRAMES, FRAME_SIZE * TRIM_KEEP_FRAMES);
        assert!(trimmed);
        assert_eq!(chain.buffered_samples(), FRAME_SIZE * TRIM_KEEP_FRAMES);
        // Oldest 3 frames were dropped; next frame starts with frame #4 (value 4000).
        let frame = chain.next_frame().unwrap();
        assert_eq!(frame[0], 4000);

        // Simulate slow clock: only half a frame buffered -> take_frame_padded returns full frame zero-padded.
        chain.clear_capture();
        for _ in 0..(FRAME_SIZE / 2) {
            let _ = prod.try_push(2500);
        }
        chain.pull(&mut cons);
        let padded = chain.take_frame_padded().unwrap();
        assert_eq!(padded[0], 2500);
        assert_eq!(padded[FRAME_SIZE / 2 - 1], 2500);
        assert_eq!(padded[FRAME_SIZE / 2], 0);
        assert_eq!(padded[FRAME_SIZE - 1], 0);
    }
}
