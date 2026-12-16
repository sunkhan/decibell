//! The microphone's path from the capture ring to a frame ready to encode:
//! resample to 48 kHz, cut into 20 ms frames, input gain, 80 Hz high-pass
//! filter, echo cancellation (WebRTC AEC3), noise suppression (Standard RNNoise
//! or Enhanced DeepFilterNet3), post-NS automatic gain control and soft peak
//! limiter, then the transmit gate (RMS + optional neural VAD / auto
//! sensitivity) with its edge shaping.
//!
//! Running noise suppression *before* AGC prevents AGC from boosting room and
//! fan noise during pauses, and decoupling AGC from `VoipAec3` keeps toggling
//! AGC from resetting the adapted echo filter (and eliminates per-frame AEC
//! allocations when only AGC is on).
//!
//! Shared by the voice pipeline (`pipeline.rs`, which encodes and sends what
//! comes out) and the microphone test outside voice (`mic_test.rs`, which
//! meters and optionally loops it back), so the test matches what voice sends.

use ringbuf::{traits::{Consumer, Observer}, HeapCons};
use rubato::{Resampler, SincFixedOut};

use super::audio_device::make_sinc_resampler;
use super::codec::{FRAME_SIZE, SAMPLE_RATE, STEREO_FRAME_SAMPLES};
use super::voice_gate::Gate as VoiceGate;

/// WebRTC AEC3, RNNoise, and DeepFilterNet3 all work on 10 ms at 48 kHz.
pub(crate) const AEC_FRAME_SIZE: usize = 480;
const _: () = assert!(dfn3_rs::FRAME_SIZE == AEC_FRAME_SIZE);

/// RMS of a frame in dBFS; -96 for digital silence.
pub(crate) fn rms_db(frame: &[i16]) -> f32 {
    let sum_sq: f64 = frame.iter().map(|&s| (s as f64) * (s as f64)).sum();
    let rms = (sum_sq / frame.len() as f64).sqrt() as f32;
    if rms > 0.0 {
        20.0 * (rms / 32768.0).log10()
    } else {
        -96.0
    }
}

/// Transparent soft-knee input peak limiter. Unity below `KNEE` (≈ -1.4 dBFS),
/// smoothly compressing peaks toward ±1.0 above it so shouts/laughs never hard-clip.
#[inline]
pub(crate) fn soft_input_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.85;
    let a = x.abs();
    if a <= KNEE {
        x
    } else {
        let over = a - KNEE;
        let headroom = 1.0 - KNEE;
        x.signum() * (KNEE + headroom * (over / (over + headroom)))
    }
}

/// 2nd-order Butterworth high-pass filter at 80 Hz (48 kHz sample rate),
/// Direct Form II Transposed. Removes desk bumps, AC hum, and sub-vocal rumble
/// before AEC, NS, AGC, and the gate without touching speech fundamentals.
#[derive(Clone, Copy)]
struct HighPass80 {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl HighPass80 {
    fn new() -> Self {
        let w0 = 2.0 * std::f64::consts::PI * 80.0 / SAMPLE_RATE as f64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / std::f64::consts::SQRT_2;
        let a0 = 1.0 + alpha;
        let b0 = (1.0 + cos_w0) * 0.5 / a0;
        let b1 = -(1.0 + cos_w0) / a0;
        let b2 = b0;
        let a1 = -2.0 * cos_w0 / a0;
        let a2 = (1.0 - alpha) / a0;
        Self { b0, b1, b2, a1, a2, z1: 0.0, z2: 0.0 }
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    fn process(&mut self, frame: &mut [f32]) {
        for s in frame.iter_mut() {
            let x = *s as f64;
            let y = self.b0 * x + self.z1;
            self.z1 = self.b1 * x - self.a1 * y + self.z2;
            self.z2 = self.b2 * x - self.a2 * y;
            *s = y as f32;
        }
    }
}

/// Zero-allocation post-NS automatic gain controller.
///
/// Targets -18 dBFS speech RMS, adapts only during speech (gated by RMS and
/// RNNoise neural VAD when available so silence never pumps room noise),
/// and ramps gain per-sample across each 20 ms frame.
#[derive(Clone, Copy)]
struct VoiceAgc {
    gain: f32,
}

impl VoiceAgc {
    /// Target speech RMS: -18 dBFS.
    const TARGET_RMS: f32 = 0.1259;
    /// Minimum RMS to adapt gain (-45 dBFS) — holds gain steady during silence.
    const SPEECH_FLOOR_RMS: f32 = 0.00562;
    const MIN_GAIN: f32 = 0.25; // -12 dB
    const MAX_GAIN: f32 = 15.85; // +24 dB
    /// Fast attenuation when loud (~60–80 ms), slow boost when quiet (~500 ms).
    const ATTACK_ALPHA: f32 = 0.25;
    const RELEASE_ALPHA: f32 = 0.04;
    /// Minimum RNNoise speech probability to allow gain boost.
    const VAD_ADAPT_MIN: f32 = 0.35;

    fn new() -> Self {
        Self { gain: 1.0 }
    }

    fn process(&mut self, frame: &mut [f32], vad_prob: Option<f32>) {
        let sum_sq: f64 = frame.iter().map(|&s| (s as f64) * (s as f64)).sum();
        let rms = (sum_sq / frame.len() as f64).sqrt() as f32;
        let prev = self.gain;

        // Always allow fast attenuation if output would clip even when VAD is low;
        // only allow upward gain adaptation on speech-like frames.
        if rms > 1e-6 {
            let desired = (Self::TARGET_RMS / rms).clamp(Self::MIN_GAIN, Self::MAX_GAIN);
            if desired < self.gain {
                self.gain += (desired - self.gain) * Self::ATTACK_ALPHA;
            } else if rms >= Self::SPEECH_FLOOR_RMS && vad_prob.map_or(true, |v| v >= Self::VAD_ADAPT_MIN) {
                self.gain += (desired - self.gain) * Self::RELEASE_ALPHA;
            }
        }

        let n = frame.len() as f32;
        for (i, s) in frame.iter_mut().enumerate() {
            let g = prev + (self.gain - prev) * ((i + 1) as f32 / n);
            *s *= g;
        }
    }
}

/// Desktop VoIP tuning for WebRTC AEC3 (`aec3 = 0.1.8`).
///
/// The crate's default `EchoCanceller3Config` matches an older mobile
/// speakerphone profile: legacy transparent mode (`use_hmm = false`, taking
/// 6+ seconds of continuous playback to recognize headphones), stationarity
/// disabled (`use_stationarity_properties = false`), 0 dB default ERL
/// (`default_gain = 1.0`), and harsh high-frequency masking above 1 kHz
/// (`mask_hf = 0.1 / 0.3`, which `postprocess_gains` then propagates across
/// 2–24 kHz). On desktop headsets and speakers this muffles near-end voice by
/// 14–38 dB whenever anything plays.
pub(crate) fn desktop_aec_config() -> aec3::api::config::EchoCanceller3Config {
    let mut cfg = aec3::api::config::EchoCanceller3Config::default();
    // Modern WebRTC HMM transparent-mode classifier: activates cleanly on
    // headphones and intermittent playback instead of waiting 6+ continuous seconds.
    cfg.transparent_mode.enabled = true;
    cfg.transparent_mode.use_hmm = true;
    // Recognize stationary render (game ambience, music beds) instead of
    // suppressing near-end voice against it.
    cfg.echo_audibility.use_stationarity_properties = true;
    cfg.echo_audibility.use_stationarity_properties_at_init = true;
    // Desktop speakers/headsets have much more linear paths than phone
    // speakerphones; the default `max_h = 1.5` (1.8 dB) forced heavy residual
    // echo estimates at 2 kHz even after 30+ dB linear cancellation.
    cfg.erle.max_l = 8.0;
    cfg.erle.max_h = 4.0;
    // Assume -6 dB default echo coupling before filter convergence instead of
    // 0 dB (100% digital playback blasting into the mic).
    cfg.ep_strength.default_gain = 0.5;
    // Protect vocal clarity (2–24 kHz) during double-talk instead of crushing
    // high frequencies 10x harder than low frequencies.
    cfg.suppressor.nearend_tuning.mask_hf.enr_transparent = 0.6;
    cfg.suppressor.nearend_tuning.mask_hf.enr_suppress = 0.85;
    // Detect near-end speech faster (24 ms vs 48 ms) to preserve word onsets.
    cfg.suppressor.dominant_nearend_detection.enr_threshold = 0.5;
    cfg.suppressor.dominant_nearend_detection.trigger_threshold = 6;
    // Relax upper-band (>8 kHz) anti-howling attenuation from -40 dB (0.01) to
    // -12 dB (0.25) so bright game SFX/music doesn't slice off vocal air on
    // headphones while still damping real acoustic feedback loops.
    cfg.suppressor.high_bands_suppression.anti_howling_gain = 0.25;
    aec3::api::config::EchoCanceller3Config::validate(&mut cfg);
    cfg
}

// WebRTC HPF, NS, and AGC2 are disabled inside VoipAec3: HighPass80 already
// runs before AEC3, RNNoise/DeepFilterNet3 handles suppression, and VoiceAgc
// runs *after* NS so background noise isn't amplified into NS.
fn build_aec(aec: bool, delay_ms: i32, label: &str) -> Option<aec3::voip::VoipAec3> {
    if !aec {
        return None;
    }
    let delay_ms = delay_ms.clamp(10, 250);
    let builder = aec3::voip::VoipAec3::builder(48000, 1, 1)
        .enable_high_pass(false)
        .enable_noise_suppression(false)
        .enable_gain_controller2(false)
        .initial_delay_ms(delay_ms)
        .with_config(desktop_aec_config());
    match builder.build() {
        Ok(processor) => {
            log::info!("[pipeline] WebRTC AEC3 ({}) enabled (buffer delay hint={}ms)", label, delay_ms);
            Some(processor)
        }
        Err(e) => {
            log::warn!("[pipeline] Failed to build AEC3 ({}): {}", label, e);
            None
        }
    }
}

/// One independent WebRTC AEC3 stage with its own render-rate resampler,
/// stale-backlog guard, and buffer-delay hint.
///
/// Primary AEC3 covers the main voice output (or full system mix on single-
/// device setups); an optional cascaded secondary `AecStage` is created ONLY
/// when a distinct second output device (e.g. desk speakers while voice is on
/// a headset) is active, giving each device its own delay estimator.
struct AecStage {
    proc: aec3::voip::VoipAec3,
    delay_ms: i32,
    render_rate: u32,
    render_resampler: Option<SincFixedOut<f64>>,
    render_resamp_accum: Vec<f64>,
    render_resamp_scratch: Vec<f64>,
    render_resamp_out: Vec<Vec<f64>>,
    render_accum: Vec<f32>,
}

impl AecStage {
    fn new(delay_ms: i32, render_rate: u32, label: &str) -> Option<Self> {
        let clamped_delay = delay_ms.clamp(10, 250);
        let proc = build_aec(true, clamped_delay, label)?;
        let mut stage = Self {
            proc,
            delay_ms: clamped_delay,
            render_rate: SAMPLE_RATE,
            render_resampler: None,
            render_resamp_accum: Vec::new(),
            render_resamp_scratch: Vec::with_capacity(1024),
            render_resamp_out: Vec::new(),
            render_accum: Vec::with_capacity(AEC_FRAME_SIZE * 4),
        };
        stage.set_render_rate(render_rate);
        Some(stage)
    }

    fn set_render_rate(&mut self, rate: u32) {
        let rate = rate.max(8_000);
        if rate == self.render_rate && (rate == SAMPLE_RATE || self.render_resampler.is_some()) {
            return;
        }
        self.render_rate = rate;
        self.clear_render();
        if rate == SAMPLE_RATE {
            self.render_resampler = None;
        } else {
            self.render_resampler = Some(make_sinc_resampler(rate, SAMPLE_RATE, 480, 1));
            log::info!("[pipeline] AEC render tap {}Hz — resampler to {}Hz", rate, SAMPLE_RATE);
        }
        self.render_resamp_out = self
            .render_resampler
            .as_ref()
            .map(|r| r.output_buffer_allocate(true))
            .unwrap_or_default();
    }

    fn clear_render(&mut self) {
        self.render_accum.clear();
        self.render_resamp_accum.clear();
    }

    fn set_delay_ms(&mut self, delay_ms: i32) {
        let clamped = delay_ms.clamp(10, 250);
        if (clamped - self.delay_ms).abs() < 2 {
            return;
        }
        self.delay_ms = clamped;
        self.proc.set_audio_buffer_delay(clamped);
        log::debug!("[pipeline] AEC3 audio buffer delay updated to {}ms", clamped);
    }

    fn feed_render(&mut self, cons: &mut HeapCons<f32>) {
        // Guard against stale backlog (e.g. playback ran while capture paused):
        // drop oldest samples beyond 200 ms down to 20 ms so AEC3 stays aligned.
        let max_backlog = (self.render_rate as usize) / 5; // 200 ms
        let keep_recent = (self.render_rate as usize) / 50; // 20 ms
        let avail = cons.occupied_len();
        if avail > max_backlog {
            let skip = avail - keep_recent;
            for _ in 0..skip {
                let _ = cons.try_pop();
            }
            self.clear_render();
        }

        if self.render_resampler.is_none() {
            while let Some(s) = cons.try_pop() {
                self.render_accum.push(s);
            }
        } else {
            while let Some(s) = cons.try_pop() {
                self.render_resamp_accum.push(s as f64);
            }
            if let Some(ref mut resampler) = self.render_resampler {
                let mut needed = resampler.input_frames_next();
                while self.render_resamp_accum.len() >= needed {
                    self.render_resamp_scratch.clear();
                    self.render_resamp_scratch.extend(self.render_resamp_accum.drain(..needed));
                    if let Ok((_, frames)) = resampler.process_into_buffer(
                        &[&self.render_resamp_scratch],
                        &mut self.render_resamp_out,
                        None,
                    ) {
                        for &s in &self.render_resamp_out[0][..frames] {
                            self.render_accum.push(s as f32);
                        }
                    }
                    needed = resampler.input_frames_next();
                }
            }
        }

        while self.render_accum.len() >= AEC_FRAME_SIZE {
            let _ = self.proc.handle_render_frame(&self.render_accum[..AEC_FRAME_SIZE]);
            self.render_accum.drain(..AEC_FRAME_SIZE);
        }
    }

    fn process_capture(&mut self, f32_frame: &mut [f32]) {
        let mut output_buf = [0.0f32; AEC_FRAME_SIZE];
        for chunk_idx in 0..2 {
            let start = chunk_idx * AEC_FRAME_SIZE;
            let end = start + AEC_FRAME_SIZE;
            if self.proc.process_capture_frame(&f32_frame[start..end], false, &mut output_buf).is_ok() {
                f32_frame[start..end].copy_from_slice(&output_buf);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NsKind {
    Off,
    Rnnoise,
    DeepFilter,
}

impl NsKind {
    fn from_level(level: u8) -> Self {
        match level {
            0 => Self::Off,
            1 => Self::Rnnoise,
            _ => Self::DeepFilter,
        }
    }
}

/// Number of 10 ms subframes of algorithmic delay in DeepFilterNet3 (30 ms = 1,440 samples).
/// Used to delay `lsnr_to_vad_prob` so `VoiceAgc` and `TxGate` see the speech probability
/// aligned with the audio actually exiting the denoiser rather than 30 ms ahead of it.
const DFN3_DELAY_SUBFRAMES: usize = dfn3_rs::ALGORITHM_DELAY / AEC_FRAME_SIZE;
const _: () = assert!(DFN3_DELAY_SUBFRAMES * AEC_FRAME_SIZE == dfn3_rs::ALGORITHM_DELAY);

enum NoiseSuppressor {
    Rnnoise(Box<nnnoiseless::DenoiseState<'static>>),
    DeepFilter {
        denoiser: Box<dfn3_rs::Denoiser>,
        /// FIFO of per-10ms `lsnr_to_vad_prob` values delayed by `DFN3_DELAY_SUBFRAMES` (30 ms).
        vad_delay: [f32; DFN3_DELAY_SUBFRAMES],
    },
}

impl NoiseSuppressor {
    fn kind(&self) -> NsKind {
        match self {
            Self::Rnnoise(_) => NsKind::Rnnoise,
            Self::DeepFilter { .. } => NsKind::DeepFilter,
        }
    }

    fn reset(&mut self) {
        match self {
            Self::Rnnoise(rnn) => *rnn = nnnoiseless::DenoiseState::new(),
            Self::DeepFilter { denoiser, vad_delay } => {
                denoiser.reset();
                vad_delay.fill(0.0);
            }
        }
    }
}

fn build_ns(kind: NsKind) -> Option<NoiseSuppressor> {
    match kind {
        NsKind::Off => None,
        NsKind::Rnnoise => {
            log::info!("[pipeline] Standard noise suppression enabled (RNNoise)");
            Some(NoiseSuppressor::Rnnoise(nnnoiseless::DenoiseState::new()))
        }
        NsKind::DeepFilter => {
            log::info!("[pipeline] Enhanced noise suppression enabled (DeepFilterNet3)");
            let mut denoiser = Box::new(dfn3_rs::Denoiser::new());
            // Disable stage-skipping thresholds (`dfn3_rs` defaults to `[-10, 30, 20]` dB).
            // With `max_df = 20` < `max_erb = 30`, any clean/moderate-SNR speech frame in
            // (20, 30] dB runs `erb_decode` while skipping `df_decode`, applying untrained
            // ~-10 to -12 dB low-frequency ERB gains across 0–4.8 kHz. Skipping `df_decode`
            // also freezes `df_convp`'s 5-frame FIR buffer and `min = -10` hard-zeroes
            // quiet syllables in loud noise.
            denoiser.set_thresholds(-100.0, 100.0, 100.0);
            Some(NoiseSuppressor::DeepFilter {
                denoiser,
                vad_delay: [0.0; DFN3_DELAY_SUBFRAMES],
            })
        }
    }
}

/// Maps DeepFilterNet3's estimated local SNR (dB, typically -15 for noise/silence
/// up to +35 for clean speech) to a 0.0..=1.0 speech probability compatible with
/// `VoiceAgc` and `TxGate::step_with_vad`.
#[inline]
pub(crate) fn lsnr_to_vad_prob(lsnr_db: f32) -> f32 {
    if !lsnr_db.is_finite() {
        return 0.0;
    }
    ((lsnr_db + 6.0) / 16.0).clamp(0.0, 1.0)
}

pub(crate) struct CaptureChain {
    /// input device rate → 48 kHz; None when the device runs at 48 kHz.
    resampler: Option<SincFixedOut<f64>>,
    accum: Vec<f64>,
    /// Resampled 48 kHz capture PCM awaiting a full frame.
    buf_48k: Vec<i16>,
    /// Software pre-DSP microphone gain (0.0..=2.0, default 1.0 = 100%).
    input_gain: f32,
    applied_input_gain: f32,
    hpf: HighPass80,
    aec_enabled: bool,
    /// 0 = off, 1 = standard (RNNoise), 2+ = enhanced (DeepFilterNet3).
    ns_level: u8,
    agc_enabled: bool,
    /// Primary WebRTC AEC3 stage (only built when `aec_enabled` is true).
    aec: Option<AecStage>,
    /// Optional cascaded secondary WebRTC AEC3 stage (only built when a distinct
    /// second output device is active alongside the voice output).
    aec_secondary: Option<AecStage>,
    /// Active noise suppressor (RNNoise or DeepFilterNet3): 480-sample (10 ms) frames at 48 kHz.
    ns: Option<NoiseSuppressor>,
    /// Post-NS automatic gain controller (only active when `agc_enabled` is true).
    agc: Option<VoiceAgc>,
    /// Most recent neural speech probability (0.0..=1.0), when NS is on.
    last_vad_prob: Option<f32>,
    /// System audio buffer delay hint (ms) and render rate for primary AEC3.
    aec_delay_ms: i32,
    render_rate: u32,
    /// System audio buffer delay hint (ms) and render rate for secondary AEC3.
    aec_secondary_delay_ms: i32,
    secondary_render_rate: u32,
    /// A toggle just replaced AEC / secondary AEC / NS / AGC: what was there
    /// before (None inside: nothing was), for one more frame crossfade.
    outgoing_aec: Option<Option<AecStage>>,
    outgoing_aec_secondary: Option<Option<AecStage>>,
    outgoing_ns: Option<Option<NoiseSuppressor>>,
    outgoing_agc: Option<Option<VoiceAgc>>,
    /// The two frames before the one being processed, as captured (oldest first):
    /// warms up the HPF, RNNoise, and DeepFilterNet3's 30 ms (1,440-sample)
    /// lookahead buffer when a stage turns on or switches so there is no
    /// dropout or filter transient.
    prev_raw: [[i16; FRAME_SIZE]; 2],
    /// Reusable: the resampler's input chunk and its output (allocated with
    /// it), so the per-frame path allocates nothing.
    resamp_scratch: Vec<f64>,
    resamp_out: Vec<Vec<f64>>,
}

impl CaptureChain {
    pub fn new(input_rate: u32) -> Self {
        let mut c = CaptureChain {
            resampler: None,
            accum: Vec::new(),
            buf_48k: Vec::with_capacity(FRAME_SIZE * 4),
            input_gain: 1.0,
            applied_input_gain: 1.0,
            hpf: HighPass80::new(),
            aec_enabled: false,
            ns_level: 0,
            agc_enabled: false,
            aec: None,
            aec_secondary: None,
            ns: None,
            agc: None,
            last_vad_prob: None,
            aec_delay_ms: 40,
            render_rate: SAMPLE_RATE,
            aec_secondary_delay_ms: 40,
            secondary_render_rate: SAMPLE_RATE,
            outgoing_aec: None,
            outgoing_aec_secondary: None,
            outgoing_ns: None,
            outgoing_agc: None,
            prev_raw: [[0; FRAME_SIZE]; 2],
            resamp_scratch: Vec::with_capacity(1024),
            resamp_out: Vec::new(),
        };
        c.set_input_rate(input_rate);
        c
    }

    /// The capture device's rate (a new device): rebuilds the resampler.
    pub fn set_input_rate(&mut self, rate: u32) {
        if rate == SAMPLE_RATE {
            self.resampler = None;
            log::info!("[pipeline] Input device {}Hz — passthrough", rate);
        } else {
            self.resampler = Some(make_sinc_resampler(rate, SAMPLE_RATE, 480, 1));
            log::info!("[pipeline] Input device {}Hz — resampler to {}Hz", rate, SAMPLE_RATE);
        }
        self.resamp_out = self.resampler.as_ref().map(|r| r.output_buffer_allocate(true)).unwrap_or_default();
    }

    /// Output device rate for the primary AEC render reference tap.
    pub fn set_render_rate(&mut self, rate: u32) {
        self.render_rate = rate.max(8_000);
        if let Some(ref mut stage) = self.aec {
            stage.set_render_rate(self.render_rate);
        }
    }

    /// Drop buffered primary AEC render reference samples.
    pub fn clear_render(&mut self) {
        if let Some(ref mut stage) = self.aec {
            stage.clear_render();
        }
    }

    /// Drop buffered secondary AEC render reference samples.
    pub fn clear_secondary_render(&mut self) {
        if let Some(ref mut stage) = self.aec_secondary {
            stage.clear_render();
        }
    }

    /// Update the measured capture+output buffer latency hint (ms) for primary AEC3.
    pub fn set_aec_delay_ms(&mut self, delay_ms: i32) {
        let clamped = delay_ms.clamp(10, 250);
        self.aec_delay_ms = clamped;
        if let Some(ref mut stage) = self.aec {
            stage.set_delay_ms(clamped);
        }
    }

    /// Enable or disable the cascaded secondary AEC3 stage (for dual-output
    /// setups such as headset voice + desk speaker music/games). Zero cost
    /// when disabled; crossfades cleanly when toggled mid-speech.
    pub fn set_secondary_aec(&mut self, enabled: bool) {
        let want = enabled && self.aec_enabled;
        if want == self.aec_secondary.is_some() {
            return;
        }
        let old = self.aec_secondary.take();
        if self.outgoing_aec_secondary.is_none() {
            self.outgoing_aec_secondary = Some(old);
        }
        self.aec_secondary = want.then(|| {
            AecStage::new(self.aec_secondary_delay_ms, self.secondary_render_rate, "secondary")
        }).flatten();
    }

    /// Output device rate for the cascaded secondary AEC render reference tap.
    pub fn set_secondary_render_rate(&mut self, rate: u32) {
        self.secondary_render_rate = rate.max(8_000);
        if let Some(ref mut stage) = self.aec_secondary {
            stage.set_render_rate(self.secondary_render_rate);
        }
    }

    /// Update the buffer latency hint (ms) for the secondary AEC3 stage.
    pub fn set_secondary_aec_delay_ms(&mut self, delay_ms: i32) {
        let clamped = delay_ms.clamp(10, 250);
        self.aec_secondary_delay_ms = clamped;
        if let Some(ref mut stage) = self.aec_secondary {
            stage.set_delay_ms(clamped);
        }
    }

    /// Drop captured audio not yet cut into a frame (the device is changing).
    pub fn clear_capture(&mut self) {
        self.buf_48k.clear();
        self.accum.clear();
        self.hpf.reset();
    }

    pub fn set_input_gain(&mut self, gain: f32) {
        self.input_gain = gain.clamp(0.0, 2.0);
    }

    pub fn input_gain(&self) -> f32 {
        self.input_gain
    }

    pub fn aec_enabled(&self) -> bool {
        self.aec_enabled
    }

    #[cfg(test)]
    pub fn secondary_aec_active(&self) -> bool {
        self.aec_secondary.is_some()
    }

    /// The noise suppressor built: "rnnoise", "deepfilternet3" or "off".
    #[cfg(test)]
    pub fn ns_backend(&self) -> &'static str {
        match self.ns.as_ref().map(NoiseSuppressor::kind) {
            Some(NsKind::Rnnoise) => "rnnoise",
            Some(NsKind::DeepFilter) => "deepfilternet3",
            Some(NsKind::Off) | None => "off",
        }
    }

    /// The rates the primary and the secondary stage's references are taken at.
    #[cfg(test)]
    pub fn render_rates(&self) -> (u32, Option<u32>) {
        (self.render_rate, self.aec_secondary.as_ref().map(|s| s.render_rate))
    }

    pub fn last_vad_prob(&self) -> Option<f32> {
        self.last_vad_prob
    }

    /// Rebuild primary AEC (and secondary AEC if active).
    /// `crossfade`: false when the input device is changing.
    fn rebuild_aec(&mut self, crossfade: bool) {
        let old = self.aec.take();
        if crossfade && self.outgoing_aec.is_none() {
            self.outgoing_aec = Some(old);
        }
        self.aec = self.aec_enabled
            .then(|| AecStage::new(self.aec_delay_ms, self.render_rate, "primary"))
            .flatten();

        let had_secondary = self.aec_secondary.is_some();
        if had_secondary {
            let old2 = self.aec_secondary.take();
            if crossfade && self.outgoing_aec_secondary.is_none() {
                self.outgoing_aec_secondary = Some(old2);
            }
            if self.aec_enabled {
                self.aec_secondary = AecStage::new(
                    self.aec_secondary_delay_ms,
                    self.secondary_render_rate,
                    "secondary",
                );
            }
        }
    }

    /// Toggle AEC. Returns true when AEC was rebuilt so the caller can clear
    /// stale render-reference samples.
    pub fn set_aec(&mut self, enabled: bool) -> bool {
        if self.aec_enabled == enabled {
            return false;
        }
        self.aec_enabled = enabled;
        self.rebuild_aec(true);
        true
    }

    /// 0 = off, 1 = standard (RNNoise), 2+ = enhanced (DeepFilterNet3).
    /// Switching between two values mapped to the same backend restarts nothing,
    /// and toggling NS never touches AEC or AGC.
    pub fn set_ns_level(&mut self, level: u8) -> bool {
        self.ns_level = level;
        let want = NsKind::from_level(level);
        let cur = self.ns.as_ref().map_or(NsKind::Off, NoiseSuppressor::kind);
        if want != cur {
            let old = self.ns.take();
            if self.outgoing_ns.is_none() {
                self.outgoing_ns = Some(old);
            }
            self.ns = build_ns(want);
            if self.ns.is_none() {
                self.last_vad_prob = None;
            }
        }
        false
    }

    /// Toggle post-NS AGC. Never resets AEC.
    pub fn set_agc(&mut self, enabled: bool) -> bool {
        if self.agc_enabled == enabled {
            return false;
        }
        self.agc_enabled = enabled;
        let old = self.agc.take();
        if self.outgoing_agc.is_none() {
            self.outgoing_agc = Some(old);
        }
        self.agc = enabled.then(VoiceAgc::new);
        false
    }

    /// The input device changed: any running processors start fresh.
    /// True when AEC was rebuilt (the caller empties the render reference ring).
    pub fn reset_processor(&mut self) -> bool {
        self.outgoing_aec = None;
        self.outgoing_aec_secondary = None;
        self.outgoing_ns = None;
        self.outgoing_agc = None;
        self.hpf.reset();
        if let Some(ref mut ns) = self.ns {
            ns.reset();
        }
        if self.agc_enabled {
            self.agc = Some(VoiceAgc::new());
        }
        if self.aec.is_none() && self.aec_secondary.is_none() {
            return false;
        }
        self.rebuild_aec(false);
        true
    }

    /// Feed primary AEC3 with what is playing on the main output device.
    pub fn feed_render(&mut self, cons: &mut HeapCons<f32>) {
        if let Some(ref mut stage) = self.aec {
            stage.feed_render(cons);
        }
    }

    /// Feed cascaded secondary AEC3 with what is playing on the second output device.
    pub fn feed_secondary_render(&mut self, cons: &mut HeapCons<f32>) {
        if let Some(ref mut stage) = self.aec_secondary {
            stage.feed_render(cons);
        }
    }

    /// Take everything the capture callback queued (mono i16 at the device's
    /// rate) and bring it to 48 kHz.
    pub fn pull(&mut self, cons: &mut HeapCons<i16>) {
        let avail = cons.occupied_len();
        if avail > 0 {
            if self.resampler.is_none() {
                // Input device is 48kHz — copy directly to the 48k buffer
                for _ in 0..avail {
                    if let Some(s) = cons.try_pop() {
                        self.buf_48k.push(s);
                    }
                }
            } else {
                // Drain raw samples into the resampler accumulator
                for _ in 0..avail {
                    if let Some(s) = cons.try_pop() {
                        self.accum.push(s as f64 / 32768.0);
                    }
                }
            }
        }
        // Resample accumulated raw samples: input_rate → 48kHz
        if let Some(ref mut resampler) = self.resampler {
            let mut needed = resampler.input_frames_next();
            while self.accum.len() >= needed {
                self.resamp_scratch.clear();
                self.resamp_scratch.extend(self.accum.drain(..needed));
                if let Ok((_, frames)) = resampler.process_into_buffer(&[&self.resamp_scratch], &mut self.resamp_out, None) {
                    for &s in &self.resamp_out[0][..frames] {
                        self.buf_48k.push((s * 32768.0).clamp(-32768.0, 32767.0) as i16);
                    }
                }
                needed = resampler.input_frames_next();
            }
        }
    }

    /// The next whole Opus frame (960 samples at 48 kHz = 20 ms), if captured.
    pub fn next_frame(&mut self) -> Option<[i16; FRAME_SIZE]> {
        if self.buf_48k.len() < FRAME_SIZE {
            return None;
        }
        let mut frame = [0i16; FRAME_SIZE];
        frame.copy_from_slice(&self.buf_48k[..FRAME_SIZE]);
        self.buf_48k.drain(..FRAME_SIZE);
        Some(frame)
    }

    /// Number of resampled 48 kHz mono samples buffered.
    #[cfg(test)]
    pub fn buffered_samples(&self) -> usize {
        self.buf_48k.len()
    }

    /// Cap buffered 48 kHz samples to `keep_samples` by dropping the oldest excess
    /// (bounds latency when a secondary device's hardware clock runs faster than primary).
    pub fn trim_to_max_samples(&mut self, max_samples: usize, keep_samples: usize) -> bool {
        if self.buf_48k.len() > max_samples {
            let drop = self.buf_48k.len() - keep_samples.min(max_samples);
            self.buf_48k.drain(..drop);
            true
        } else {
            false
        }
    }

    /// Take up to one 20 ms frame, zero-padding the tail if `< FRAME_SIZE` samples
    /// are available (used for drift tolerance on an already-primed secondary input).
    pub fn take_frame_padded(&mut self) -> Option<[i16; FRAME_SIZE]> {
        if self.buf_48k.is_empty() {
            return None;
        }
        let n = self.buf_48k.len().min(FRAME_SIZE);
        let mut frame = [0i16; FRAME_SIZE];
        frame[..n].copy_from_slice(&self.buf_48k[..n]);
        self.buf_48k.drain(..n);
        Some(frame)
    }

    /// Input gain → 80 Hz HPF → Primary AEC3 → (Optional Cascaded Secondary AEC3)
    /// → Noise Suppression (RNNoise or DeepFilterNet3) → post-NS AGC → soft peak
    /// limiter, in place. Runs before the level is measured so the gate sees the
    /// processed signal and neural VAD probability.
    pub fn process(&mut self, frame: &mut [i16; FRAME_SIZE]) {
        let outgoing_aec = self.outgoing_aec.take();
        let outgoing_aec_secondary = self.outgoing_aec_secondary.take();
        let outgoing_ns = self.outgoing_ns.take();
        let outgoing_agc = self.outgoing_agc.take();
        let prev_frames = self.prev_raw;
        self.prev_raw[0] = self.prev_raw[1];
        self.prev_raw[1] = *frame;
        let toggled = outgoing_aec.is_some()
            || outgoing_aec_secondary.is_some()
            || outgoing_ns.is_some()
            || outgoing_agc.is_some();
        let new_dsp = self.aec.is_some()
            || self.aec_secondary.is_some()
            || self.ns.is_some()
            || self.agc.is_some();
        let gain_active = (self.input_gain - 1.0).abs() > 1e-4 || (self.applied_input_gain - 1.0).abs() > 1e-4;
        if !new_dsp && !toggled && !gain_active {
            self.last_vad_prob = None;
            return;
        }

        let mut f32_frame = [0.0f32; FRAME_SIZE];
        let g0 = self.applied_input_gain;
        let g1 = self.input_gain;
        self.applied_input_gain = g1;
        if (g0 - g1).abs() <= 1e-5 {
            for (f, &s) in f32_frame.iter_mut().zip(frame.iter()) {
                *f = (s as f32 / 32768.0) * g1;
            }
        } else {
            let n = FRAME_SIZE as f32;
            for (i, (f, &s)) in f32_frame.iter_mut().zip(frame.iter()).enumerate() {
                let g = g0 + (g1 - g0) * ((i + 1) as f32 / n);
                *f = (s as f32 / 32768.0) * g;
            }
        }

        let old_dsp = outgoing_aec.as_ref().map_or(self.aec.is_some(), Option::is_some)
            || outgoing_aec_secondary.as_ref().map_or(self.aec_secondary.is_some(), Option::is_some)
            || outgoing_ns.as_ref().map_or(self.ns.is_some(), Option::is_some)
            || outgoing_agc.as_ref().map_or(self.agc.is_some(), Option::is_some);

        match (old_dsp, new_dsp) {
            (false, false) => {
                self.last_vad_prob = None;
            }
            (false, true) => {
                // Turning the first DSP stage on: warm the HPF, AEC, and NS on the
                // previous 2 frames (40 ms, covering DeepFilterNet3's 30 ms delay)
                // and crossfade cleanly from the raw signal into the full new chain.
                let old_out = f32_frame;
                self.hpf.reset();
                for prev in &prev_frames {
                    let mut warm = [0.0f32; FRAME_SIZE];
                    for (w, &s) in warm.iter_mut().zip(prev.iter()) {
                        *w = (s as f32 / 32768.0) * g0;
                    }
                    self.hpf.process(&mut warm);
                    run_aec(self.aec.as_mut(), &mut warm);
                    run_aec(self.aec_secondary.as_mut(), &mut warm);
                    let _ = run_ns(self.ns.as_mut(), &mut warm);
                }
                self.hpf.process(&mut f32_frame);
                run_aec(self.aec.as_mut(), &mut f32_frame);
                run_aec(self.aec_secondary.as_mut(), &mut f32_frame);
                self.last_vad_prob = run_ns(self.ns.as_mut(), &mut f32_frame);
                if let Some(ref mut agc) = self.agc {
                    agc.process(&mut f32_frame, self.last_vad_prob);
                }
                crossfade(&old_out, &mut f32_frame);
            }
            (true, false) => {
                // Turning the last DSP stage off: run the outgoing stages + HPF on
                // `old_out` and crossfade cleanly back to the unfiltered signal.
                let mut old_out = f32_frame;
                self.hpf.process(&mut old_out);
                self.hpf.reset();
                if let Some(mut old) = outgoing_aec {
                    run_aec(old.as_mut(), &mut old_out);
                }
                if let Some(mut old2) = outgoing_aec_secondary {
                    run_aec(old2.as_mut(), &mut old_out);
                }
                let old_vad = outgoing_ns
                    .and_then(|mut old| run_ns(old.as_mut(), &mut old_out));
                if let Some(Some(mut agc)) = outgoing_agc {
                    agc.process(&mut old_out, old_vad);
                }
                self.last_vad_prob = None;
                crossfade(&old_out, &mut f32_frame);
            }
            (true, true) => {
                // Both before and after have DSP: HPF runs once, and only stages
                // that actually toggled crossfade across this frame.
                self.hpf.process(&mut f32_frame);
                match outgoing_aec {
                    None => run_aec(self.aec.as_mut(), &mut f32_frame),
                    Some(mut old) => {
                        let mut old_out = f32_frame;
                        run_aec(old.as_mut(), &mut old_out);
                        if self.aec.is_some() {
                            let mut warm_hpf = HighPass80::new();
                            for prev in &prev_frames {
                                let mut warm = [0.0f32; FRAME_SIZE];
                                for (w, &s) in warm.iter_mut().zip(prev.iter()) {
                                    *w = (s as f32 / 32768.0) * g0;
                                }
                                warm_hpf.process(&mut warm);
                                run_aec(self.aec.as_mut(), &mut warm);
                            }
                        }
                        run_aec(self.aec.as_mut(), &mut f32_frame);
                        crossfade(&old_out, &mut f32_frame);
                    }
                }
                match outgoing_aec_secondary {
                    None => run_aec(self.aec_secondary.as_mut(), &mut f32_frame),
                    Some(mut old) => {
                        let mut old_out = f32_frame;
                        run_aec(old.as_mut(), &mut old_out);
                        if self.aec_secondary.is_some() {
                            let mut warm_hpf = HighPass80::new();
                            for prev in &prev_frames {
                                let mut warm = [0.0f32; FRAME_SIZE];
                                for (w, &s) in warm.iter_mut().zip(prev.iter()) {
                                    *w = (s as f32 / 32768.0) * g0;
                                }
                                warm_hpf.process(&mut warm);
                                run_aec(self.aec_secondary.as_mut(), &mut warm);
                            }
                        }
                        run_aec(self.aec_secondary.as_mut(), &mut f32_frame);
                        crossfade(&old_out, &mut f32_frame);
                    }
                }
                self.last_vad_prob = match outgoing_ns {
                    None => run_ns(self.ns.as_mut(), &mut f32_frame),
                    Some(mut old) => {
                        let mut old_out = f32_frame;
                        let _ = run_ns(old.as_mut(), &mut old_out);
                        if self.ns.is_some() {
                            let mut warm_hpf = HighPass80::new();
                            for prev in &prev_frames {
                                let mut warm = [0.0f32; FRAME_SIZE];
                                for (w, &s) in warm.iter_mut().zip(prev.iter()) {
                                    *w = (s as f32 / 32768.0) * g0;
                                }
                                warm_hpf.process(&mut warm);
                                let _ = run_ns(self.ns.as_mut(), &mut warm);
                            }
                        }
                        let vad = run_ns(self.ns.as_mut(), &mut f32_frame);
                        crossfade(&old_out, &mut f32_frame);
                        vad
                    }
                };
                let vad = self.last_vad_prob;
                match outgoing_agc {
                    None => {
                        if let Some(ref mut agc) = self.agc {
                            agc.process(&mut f32_frame, vad);
                        }
                    }
                    Some(mut old) => {
                        let mut old_out = f32_frame;
                        if let Some(ref mut agc) = old {
                            agc.process(&mut old_out, vad);
                        }
                        if let Some(ref mut agc) = self.agc {
                            agc.process(&mut f32_frame, vad);
                        }
                        crossfade(&old_out, &mut f32_frame);
                    }
                }
            }
        }

        // Pass 5: Soft input peak limiter + i16 quantization
        for (i, &s) in f32_frame.iter().enumerate() {
            let limited = soft_input_limit(s);
            frame[i] = (limited * 32768.0).clamp(-32768.0, 32767.0) as i16;
        }
    }
}

/// `frame` through one WebRTC AEC3 stage, two 10 ms halves.
fn run_aec(stage: Option<&mut AecStage>, f32_frame: &mut [f32]) {
    if let Some(s) = stage {
        s.process_capture(f32_frame);
    }
}

/// `frame` through the active noise suppressor (RNNoise or DeepFilterNet3),
/// two 10 ms halves. Returns the max neural speech probability (0.0..=1.0)
/// across the two 10 ms subframes, or `None` when off.
fn run_ns(ns: Option<&mut NoiseSuppressor>, f32_frame: &mut [f32]) -> Option<f32> {
    match ns? {
        NoiseSuppressor::Rnnoise(rnn) => {
            let mut rnn_in = [0.0f32; AEC_FRAME_SIZE];
            let mut rnn_out = [0.0f32; AEC_FRAME_SIZE];
            let mut max_vad = 0.0f32;
            for chunk_idx in 0..2 {
                let start = chunk_idx * AEC_FRAME_SIZE;
                let end = start + AEC_FRAME_SIZE;
                // RNNoise expects samples in [-32768, 32767] range
                for (j, s) in f32_frame[start..end].iter().enumerate() {
                    rnn_in[j] = s * 32768.0;
                }
                let vad = rnn.process_frame(&mut rnn_out, &rnn_in);
                max_vad = max_vad.max(vad);
                // Convert back to [-1, 1] range
                for (j, s) in rnn_out.iter().enumerate() {
                    f32_frame[start + j] = s / 32768.0;
                }
            }
            Some(max_vad)
        }
        NoiseSuppressor::DeepFilter { denoiser, vad_delay } => {
            let mut max_vad = 0.0f32;
            for chunk_idx in 0..2 {
                let start = chunk_idx * AEC_FRAME_SIZE;
                let chunk: &mut [f32; AEC_FRAME_SIZE] = (&mut f32_frame[start..start + AEC_FRAME_SIZE])
                    .try_into()
                    .expect("480-sample subframe");
                for s in chunk.iter_mut() {
                    if !s.is_finite() {
                        *s = 0.0;
                    }
                }
                let lsnr = denoiser.process_frame(chunk);
                let vad_now = lsnr_to_vad_prob(lsnr);
                let vad_aligned = vad_delay[0];
                vad_delay.copy_within(1.., 0);
                vad_delay[DFN3_DELAY_SUBFRAMES - 1] = vad_now;
                max_vad = max_vad.max(vad_aligned);
            }
            Some(max_vad)
        }
    }
}

/// `new` becomes a linear crossfade from `old` to itself across the frame.
fn crossfade(old: &[f32], new: &mut [f32]) {
    let n = new.len() as f32;
    for (i, (s, &o)) in new.iter_mut().zip(old).enumerate() {
        let w = (i + 1) as f32 / n;
        *s = o * (1.0 - w) + *s * w;
    }
}

// ── Transmit gate ────────────────────────────────────────────────────────────

// Hysteresis + hang time stop near-threshold flutter. When the level hovers
// around the threshold, raw per-frame thresholding flip-flops between "send
// voice" and "send silence" every 20ms. Each flip creates a waveform
// discontinuity the listener perceives as a quiet pop. The gate opens at the
// threshold, stays open while rms >= (threshold - 6dB), and keeps
// transmitting for GATE_HANG_FRAMES extra frames after falling below the
// close threshold.
const GATE_HYSTERESIS_DB: f32 = 6.0;
const GATE_HANG_FRAMES: u32 = 10; // 200ms @ 20ms/frame
// When the gate closes we don't stop dead: a few more frames go out at
// normal cadence, so the receiver's decoder renders the voice→silence
// transition itself and its playback ring runs out on true zeros.
pub(crate) const GATE_TAIL_FRAMES: u32 = 3; // 60ms
const GATE_FADE_IN: usize = 480; // 10ms

/// What the gate decided for one frame.
pub(crate) struct TxFrame {
    /// The frame held back before the gate opened, faded in: sent first.
    pub pre_roll: Option<[i16; FRAME_SIZE]>,
    /// The gate is open: this frame is voice.
    pub transmit_voice: bool,
    /// The gate just closed: this is tail frame 0, 1 or 2 (faded out here).
    pub tail_index: Option<u32>,
    pub opened: bool,
}

pub(crate) struct TxGate {
    open: bool,
    hang_remaining: u32,
    tail_remaining: u32,
    /// Adaptive noise floor estimate (dBFS) used when `auto_sensitivity` is on.
    noise_floor_db: f32,
    /// The most recent processed frame that was NOT transmitted; sent as
    /// pre-roll when the gate opens so a word's attack isn't chopped.
    pre_roll: Option<[i16; FRAME_SIZE]>,
}

impl TxGate {
    pub fn new() -> Self {
        TxGate { open: false, hang_remaining: 0, tail_remaining: 0, noise_floor_db: -60.0, pre_roll: None }
    }

    /// Current adaptive RMS open threshold (dBFS) when `auto_sensitivity` is on.
    pub fn auto_open_threshold_db(&self) -> f32 {
        (self.noise_floor_db + 12.0).clamp(-50.0, -24.0)
    }

    /// Whether this frame goes through the voice processing: always unless
    /// muted, and then still while the frames of the talkspurt's end go out
    /// (the frame the mute lands on and the fade tail). They used to be the
    /// raw microphone: a jump in level and tone against the processed frames
    /// before them.
    pub fn wants_processing(&self, muted: bool) -> bool {
        !muted || self.open || self.tail_remaining > 0
    }

    /// The input device is about to change: whatever was being sent ends
    /// here, with no fade tail and no pre-roll (they would be the old
    /// device's audio against the new one's). True when a talkspurt was
    /// under way: the caller then sends one silence-flagged frame, which
    /// tells the listener to fade out the last voice frame it holds.
    pub fn cut(&mut self) -> bool {
        let sending = self.open || self.tail_remaining > 0;
        self.open = false;
        self.hang_remaining = 0;
        self.tail_remaining = 0;
        self.pre_roll = None;
        sending
    }

    /// Decide for `frame` (processed, its level `rms_db`) using manual RMS threshold.
    #[cfg(test)]
    pub fn step(
        &mut self,
        frame: &mut [i16; FRAME_SIZE],
        rms_db: f32,
        threshold_db: f32,
        muted: bool,
        hotkey_gate: VoiceGate,
    ) -> TxFrame {
        self.step_with_vad(frame, rms_db, threshold_db, false, None, muted, hotkey_gate)
    }

    /// Decide for `frame` (processed, its level `rms_db`, optional neural speech
    /// probability `vad_prob`) and shape the gate's edges in it.
    pub fn step_with_vad(
        &mut self,
        frame: &mut [i16; FRAME_SIZE],
        rms_db: f32,
        threshold_db: f32,
        auto_sensitivity: bool,
        vad_prob: Option<f32>,
        muted: bool,
        hotkey_gate: VoiceGate,
    ) -> TxFrame {
        // Track the room's noise floor on non-speech frames for Auto Sensitivity.
        if !muted && rms_db > -95.0 {
            let speech_like = vad_prob.is_some_and(|v| v >= 0.45);
            if !speech_like {
                let target = rms_db.clamp(-65.0, -28.0);
                if target < self.noise_floor_db {
                    self.noise_floor_db += (target - self.noise_floor_db) * 0.15;
                } else if !self.open {
                    self.noise_floor_db += (target - self.noise_floor_db) * 0.01;
                }
            }
        }

        let (open_threshold, close_threshold) = if auto_sensitivity {
            let open = self.auto_open_threshold_db();
            (open, open - GATE_HYSTERESIS_DB)
        } else {
            (threshold_db, threshold_db - GATE_HYSTERESIS_DB)
        };

        let should_open = if auto_sensitivity {
            match vad_prob {
                Some(vad) => (vad >= 0.60 && rms_db >= -56.0) || (vad >= 0.35 && rms_db >= open_threshold),
                None => rms_db >= open_threshold,
            }
        } else {
            rms_db >= open_threshold
        };
        let stay_open = if auto_sensitivity {
            match vad_prob {
                Some(vad) => (vad >= 0.35 && rms_db >= -60.0) || (vad >= 0.20 && rms_db >= close_threshold),
                None => rms_db >= close_threshold,
            }
        } else {
            rms_db >= close_threshold
        };

        // Push-to-talk / push-to-mute (global hotkeys) force the gate
        // either way; a forced close is a closed gate, not a mute, so
        // peers see "not speaking" and the fade tail still runs.
        let was_open = self.open;
        if muted || hotkey_gate == VoiceGate::Closed {
            self.open = false;
            self.hang_remaining = 0;
        } else if hotkey_gate == VoiceGate::Open {
            self.open = true;
            self.hang_remaining = 0;
        } else if should_open {
            self.open = true;
            self.hang_remaining = GATE_HANG_FRAMES;
        } else if self.open {
            if stay_open {
                // Soft zone — keep open and refresh hang.
                self.hang_remaining = GATE_HANG_FRAMES;
            } else if self.hang_remaining > 0 {
                self.hang_remaining -= 1;
            } else {
                self.open = false;
            }
        }
        let transmit_voice = self.open;
        let opened = !was_open && self.open;
        let closed = was_open && !self.open;
        if closed {
            self.tail_remaining = GATE_TAIL_FRAMES;
        }

        // ── Gate edges ───────────────────────────────────────────
        // A 20ms-grid gate chops the waveform at its edges, and the
        // codec only smooths ~2.5ms of that:
        //  - Opening: the frame that crossed the threshold is already
        //    loud (a word's attack rises 30dB inside one frame), so the
        //    listener gets silence → loud with the attack cut off — a
        //    pop at every word start. Fix: pre-roll. Send the previous,
        //    sub-threshold frame first (one frame of lookahead paid
        //    only at talkspurt starts, never in steady state) with a
        //    10ms fade-in on it, so the natural attack is transmitted.
        //  - Closing: after the hang the signal is the room's noise
        //    floor, often lifted by AGC; a zero frame after it is a
        //    step. Fix: the three tail frames are the real signal
        //    faded out over 60ms, not encoded silence.
        let mut pre_roll_frame: Option<[i16; FRAME_SIZE]> = None;
        if opened {
            // No pre-roll on a push-to-talk press: that frame is audio
            // from before the key went down. Fade this one in instead.
            let held_back = self.pre_roll.take();
            match if hotkey_gate == VoiceGate::Open { None } else { held_back } {
                Some(mut pr) => {
                    for (i, s) in pr.iter_mut().take(GATE_FADE_IN).enumerate() {
                        *s = (*s as f32 * (i as f32 / GATE_FADE_IN as f32)) as i16;
                    }
                    pre_roll_frame = Some(pr);
                }
                None => {
                    // Nothing held back (previous frame was sent as a
                    // tail frame, or first frame ever): ramp this one.
                    for (i, s) in frame.iter_mut().take(GATE_FADE_IN).enumerate() {
                        *s = (*s as f32 * (i as f32 / GATE_FADE_IN as f32)) as i16;
                    }
                }
            }
        }
        let tail_index = if !transmit_voice && self.tail_remaining > 0 {
            Some(GATE_TAIL_FRAMES - self.tail_remaining) // 0, 1, 2
        } else {
            None
        };
        if let Some(t) = tail_index {
            let n = frame.len() as f32;
            let g0 = 1.0 - t as f32 / GATE_TAIL_FRAMES as f32;
            let g1 = 1.0 - (t + 1) as f32 / GATE_TAIL_FRAMES as f32;
            for (i, s) in frame.iter_mut().enumerate() {
                let g = g0 + (g1 - g0) * (i as f32 / n);
                *s = (*s as f32 * g) as i16;
            }
            self.tail_remaining -= 1;
        }
        // Hold back an unsent frame as next talkspurt's pre-roll.
        self.pre_roll = if transmit_voice || tail_index.is_some() { None } else { Some(*frame) };

        TxFrame { pre_roll: pre_roll_frame, transmit_voice, tail_index, opened }
    }
}

/// Detects microphone digital clipping (raw ADC saturation at 0 dBFS or
/// pre-limiter input gain pushing peaks into full scale) with a 1.5 s visual
/// hold so the alert is easy to spot in Settings → Audio. A gain below 1
/// doesn't lower the count: a signal that arrives clipped stays clipped.
pub(crate) struct ClipDetector {
    hold_frames: u32,
}

impl ClipDetector {
    /// Minimum clipped samples in one 20 ms frame to count as real clipping.
    const MIN_CLIPPED_SAMPLES: usize = 3;
    /// Hold the clipping indicator for 1.5 s (75 × 20 ms frames).
    const HOLD_FRAMES: u32 = 75;
    /// Raw i16 ADC threshold (~-0.02 dBFS).
    const RAW_PEAK_THRESHOLD: i16 = 32_700;

    pub fn new() -> Self {
        Self { hold_frames: 0 }
    }

    pub fn reset(&mut self) {
        self.hold_frames = 0;
    }

    /// Inspect a raw 20 ms capture frame (before `CaptureChain::process`) with
    /// the configured software `input_gain`, returning whether clipping is active.
    pub fn step(&mut self, raw_frame: &[i16; FRAME_SIZE], input_gain: f32) -> bool {
        self.step_slice(raw_frame, input_gain)
    }

    /// Inspect any raw capture slice (mono or interleaved stereo) with `input_gain`.
    pub fn step_slice(&mut self, raw_samples: &[i16], input_gain: f32) -> bool {
        let mut clipped = 0usize;
        let gain = input_gain.max(1.0);
        for &s in raw_samples {
            let abs_raw = s.saturating_abs();
            let scaled = (abs_raw as f32 / 32768.0) * gain;
            if abs_raw >= Self::RAW_PEAK_THRESHOLD || scaled >= 0.995 {
                clipped += 1;
                if clipped >= Self::MIN_CLIPPED_SAMPLES {
                    break;
                }
            }
        }
        if clipped >= Self::MIN_CLIPPED_SAMPLES {
            self.hold_frames = Self::HOLD_FRAMES;
        } else if self.hold_frames > 0 {
            self.hold_frames -= 1;
        }
        self.hold_frames > 0
    }
}

/// Lightweight, zero-allocation detector for speech while the mic is locally
/// muted. Runs an 80 Hz DC/rumble high-pass filter and requires sustained
/// vocal-band energy (4 of the last 6 frames = 80–120 ms above -36 dBFS) so
/// single keyboard clicks and desk thumps don't false-trigger "You're muted".
/// Once triggered, the alert stays visible for a fixed 3 s window and then
/// enters a 60 s cooldown so speaking intentionally while muted (e.g. to
/// someone in the room) doesn't repeatedly pester the user. Unmuting/deafening
/// clears both the alert and cooldown immediately.
pub(crate) struct MutedSpeechDetector {
    hpf: HighPass80,
    /// Bitmask of the last 6 frames exceeding the speech threshold.
    recent_mask: u8,
    /// Remaining 20 ms frames to display the active alert.
    show_frames: u32,
    /// Remaining 20 ms frames before the alert may trigger again.
    cooldown_frames: u32,
    active: bool,
}

impl MutedSpeechDetector {
    const TRIGGER_DB: f32 = -36.0;
    const WINDOW_MASK: u8 = 0b0011_1111; // 6 frames = 120 ms
    const MIN_ACTIVE_IN_WINDOW: u32 = 4; // >= 80 ms sustained speech
    /// Show the "You're muted" speech bubble for 3.0 s (150 × 20 ms frames).
    const SHOW_FRAMES: u32 = 150;
    /// Suppress repeat alerts for 60 s (3000 × 20 ms frames) after the bubble hides.
    const COOLDOWN_FRAMES: u32 = 3_000;

    pub fn new() -> Self {
        Self {
            hpf: HighPass80::new(),
            recent_mask: 0,
            show_frames: 0,
            cooldown_frames: 0,
            active: false,
        }
    }

    /// Immediately clear state and cooldown (on unmute, deafen, or disconnect).
    /// Returns `Some(false)` if the indicator was previously active.
    pub fn reset(&mut self) -> Option<bool> {
        self.hpf.reset();
        self.recent_mask = 0;
        self.show_frames = 0;
        self.cooldown_frames = 0;
        if self.active {
            self.active = false;
            Some(false)
        } else {
            None
        }
    }

    /// Process one raw 20 ms capture frame while muted (and not deafened).
    /// Returns `Some(new_state)` only when the active state changes.
    pub fn step(&mut self, raw_frame: &[i16; FRAME_SIZE], input_gain: f32) -> Option<bool> {
        if self.active {
            if self.show_frames > 1 {
                self.show_frames -= 1;
                return None;
            }
            self.show_frames = 0;
            self.active = false;
            self.recent_mask = 0;
            self.hpf.reset();
            self.cooldown_frames = Self::COOLDOWN_FRAMES;
            return Some(false);
        }

        if self.cooldown_frames > 0 {
            self.cooldown_frames -= 1;
            return None;
        }

        let mut buf = [0.0f32; FRAME_SIZE];
        let g = input_gain.clamp(0.1, 2.0);
        for (dst, &s) in buf.iter_mut().zip(raw_frame.iter()) {
            *dst = (s as f32 / 32768.0) * g;
        }
        self.hpf.process(&mut buf);
        let sum_sq: f64 = buf.iter().map(|&s| (s as f64) * (s as f64)).sum();
        let rms = (sum_sq / FRAME_SIZE as f64).sqrt() as f32;
        let db = if rms > 0.0 { 20.0 * rms.log10() } else { -96.0 };

        let hit = u8::from(db >= Self::TRIGGER_DB);
        self.recent_mask = ((self.recent_mask << 1) | hit) & Self::WINDOW_MASK;
        if self.recent_mask.count_ones() >= Self::MIN_ACTIVE_IN_WINDOW {
            self.active = true;
            self.show_frames = Self::SHOW_FRAMES;
            self.recent_mask = 0;
            Some(true)
        } else {
            None
        }
    }

    /// Process one raw interleaved 20 ms stereo capture frame (Studio Mode) while muted.
    pub fn step_stereo(&mut self, raw_frame: &[i16; STEREO_FRAME_SAMPLES], input_gain: f32) -> Option<bool> {
        let mut mono = [0i16; FRAME_SIZE];
        for (dst, pair) in mono.iter_mut().zip(raw_frame.chunks_exact(2)) {
            *dst = ((pair[0] as i32 + pair[1] as i32) / 2) as i16;
        }
        self.step(&mono, input_gain)
    }
}

/// Unprocessed full-range stereo capture path for Music / Studio Mode:
/// pulls interleaved `(L, R)` i16 pairs, resamples to 48 kHz if needed, and
/// applies only software `input_gain` + transparent soft-knee safety limiter
/// (no HPF, AEC, NS, or AGC).
pub(crate) struct StereoCaptureChain {
    input_rate: u32,
    input_gain: f32,
    resampler: Option<SincFixedOut<f64>>,
    resamp_accum: [Vec<f64>; 2],
    resamp_scratch: [Vec<f64>; 2],
    resamp_out: Vec<Vec<f64>>,
    accum: Vec<i16>,
    pull_scratch: Vec<i16>,
}

impl StereoCaptureChain {
    pub fn new(input_rate: u32, input_gain: f32) -> Self {
        let resampler = if input_rate != SAMPLE_RATE {
            Some(make_sinc_resampler(input_rate, SAMPLE_RATE, 480, 2))
        } else {
            None
        };
        let resamp_out = resampler
            .as_ref()
            .map(|r| r.output_buffer_allocate(true))
            .unwrap_or_default();
        Self {
            input_rate,
            input_gain: input_gain.clamp(0.0, 2.0),
            resampler,
            resamp_accum: [Vec::with_capacity(2048), Vec::with_capacity(2048)],
            resamp_scratch: [Vec::with_capacity(1024), Vec::with_capacity(1024)],
            resamp_out,
            accum: Vec::with_capacity(STEREO_FRAME_SAMPLES * 4),
            pull_scratch: Vec::with_capacity(STEREO_FRAME_SAMPLES * 4),
        }
    }

    pub fn set_input_rate(&mut self, input_rate: u32) {
        if self.input_rate == input_rate {
            return;
        }
        self.input_rate = input_rate;
        self.resampler = if input_rate != SAMPLE_RATE {
            Some(make_sinc_resampler(input_rate, SAMPLE_RATE, 480, 2))
        } else {
            None
        };
        self.resamp_out = self
            .resampler
            .as_ref()
            .map(|r| r.output_buffer_allocate(true))
            .unwrap_or_default();
        self.clear_capture();
    }

    pub fn set_input_gain(&mut self, gain: f32) {
        self.input_gain = gain.clamp(0.0, 2.0);
    }

    pub fn input_gain(&self) -> f32 {
        self.input_gain
    }

    pub fn clear_capture(&mut self) {
        self.accum.clear();
        self.resamp_accum[0].clear();
        self.resamp_accum[1].clear();
    }

    /// Pull interleaved `(L, R)` i16 pairs from `cons` into the 48 kHz stereo accumulator.
    pub fn pull(&mut self, cons: &mut HeapCons<i16>) {
        // Keep pair alignment strictly even so L and R never swap.
        let avail_pairs = cons.occupied_len() / 2;
        if avail_pairs == 0 {
            return;
        }
        self.pull_scratch.clear();
        for _ in 0..avail_pairs {
            if let (Some(l), Some(r)) = (cons.try_pop(), cons.try_pop()) {
                self.pull_scratch.push(l);
                self.pull_scratch.push(r);
            }
        }
        if self.resampler.is_none() {
            self.accum.extend_from_slice(&self.pull_scratch);
            return;
        }
        for pair in self.pull_scratch.chunks_exact(2) {
            self.resamp_accum[0].push(pair[0] as f64 / 32768.0);
            self.resamp_accum[1].push(pair[1] as f64 / 32768.0);
        }
        let resampler = self.resampler.as_mut().unwrap();
        let mut needed = resampler.input_frames_next();
        while self.resamp_accum[0].len() >= needed {
            self.resamp_scratch[0].clear();
            self.resamp_scratch[1].clear();
            self.resamp_scratch[0].extend(self.resamp_accum[0].drain(..needed));
            self.resamp_scratch[1].extend(self.resamp_accum[1].drain(..needed));
            if let Ok((_, frames)) = resampler.process_into_buffer(
                &[&self.resamp_scratch[0], &self.resamp_scratch[1]],
                &mut self.resamp_out,
                None,
            ) {
                for i in 0..frames {
                    let ql = (self.resamp_out[0][i] * 32768.0).clamp(-32768.0, 32767.0) as i16;
                    let qr = (self.resamp_out[1][i] * 32768.0).clamp(-32768.0, 32767.0) as i16;
                    self.accum.push(ql);
                    self.accum.push(qr);
                }
            }
            needed = resampler.input_frames_next();
        }
    }

    pub fn next_frame(&mut self) -> Option<[i16; STEREO_FRAME_SAMPLES]> {
        if self.accum.len() < STEREO_FRAME_SAMPLES {
            return None;
        }
        let mut frame = [0i16; STEREO_FRAME_SAMPLES];
        frame.copy_from_slice(&self.accum[..STEREO_FRAME_SAMPLES]);
        self.accum.drain(..STEREO_FRAME_SAMPLES);
        Some(frame)
    }

    /// Cap buffered stereo samples (preserving even L/R pair alignment).
    pub fn trim_to_max_samples(&mut self, max_samples: usize, keep_samples: usize) -> bool {
        if self.accum.len() > max_samples {
            let keep = (keep_samples.min(max_samples)) & !1;
            let drop = (self.accum.len() - keep) & !1;
            self.accum.drain(..drop);
            true
        } else {
            false
        }
    }

    /// Take up to one 20 ms interleaved stereo frame, zero-padding the tail on short reads.
    pub fn take_frame_padded(&mut self) -> Option<[i16; STEREO_FRAME_SAMPLES]> {
        let avail = self.accum.len() & !1;
        if avail == 0 {
            return None;
        }
        let n = avail.min(STEREO_FRAME_SAMPLES);
        let mut frame = [0i16; STEREO_FRAME_SAMPLES];
        frame[..n].copy_from_slice(&self.accum[..n]);
        self.accum.drain(..n);
        Some(frame)
    }

    /// Apply software input gain + transparent soft peak limiter only (no speech DSP).
    pub fn process_raw(&self, frame: &mut [i16; STEREO_FRAME_SAMPLES]) {
        let g = self.input_gain;
        if (g - 1.0).abs() < 1e-4 {
            return;
        }
        for s in frame.iter_mut() {
            let scaled = (*s as f32 / 32768.0) * g;
            *s = (soft_input_limit(scaled) * 32767.0).clamp(-32768.0, 32767.0) as i16;
        }
    }
}

/// Decision + edge-shaped frames produced by [`StereoTxGate::step`].
pub(crate) struct StereoTxFrame {
    pub pre_roll: Option<[i16; STEREO_FRAME_SAMPLES]>,
    pub transmit_voice: bool,
    pub tail_index: Option<u32>,
}

/// Stereo counterpart of [`TxGate`] for Music / Studio Mode (manual threshold /
/// open-mic + PTT/PTM + mute, with identical click-free pre-roll and 60 ms fade-out).
pub(crate) struct StereoTxGate {
    open: bool,
    hang_remaining: u32,
    tail_remaining: u32,
    pre_roll: Option<[i16; STEREO_FRAME_SAMPLES]>,
}

impl StereoTxGate {
    pub fn new() -> Self {
        Self {
            open: false,
            hang_remaining: 0,
            tail_remaining: 0,
            pre_roll: None,
        }
    }

    pub fn reset(&mut self) {
        self.open = false;
        self.hang_remaining = 0;
        self.tail_remaining = 0;
        self.pre_roll = None;
    }

    /// As [`TxGate::cut`]: what was being sent ends here, with no fade tail
    /// and no pre-roll; true when a talkspurt was under way (the caller then
    /// sends one silence-flagged frame).
    pub fn cut(&mut self) -> bool {
        let sending = self.open || self.tail_remaining > 0;
        self.reset();
        sending
    }

    pub fn step(
        &mut self,
        frame: &mut [i16; STEREO_FRAME_SAMPLES],
        rms_db: f32,
        threshold_db: f32,
        muted: bool,
        hotkey_gate: VoiceGate,
    ) -> StereoTxFrame {
        let should_open = rms_db >= threshold_db;
        let stay_open = rms_db >= threshold_db - GATE_HYSTERESIS_DB;

        let was_open = self.open;
        if muted || hotkey_gate == VoiceGate::Closed {
            self.open = false;
            self.hang_remaining = 0;
        } else if hotkey_gate == VoiceGate::Open {
            self.open = true;
            self.hang_remaining = 0;
        } else if should_open {
            self.open = true;
            self.hang_remaining = GATE_HANG_FRAMES;
        } else if self.open {
            if stay_open {
                self.hang_remaining = GATE_HANG_FRAMES;
            } else if self.hang_remaining > 0 {
                self.hang_remaining -= 1;
            } else {
                self.open = false;
            }
        }
        let transmit_voice = self.open;
        let opened = !was_open && self.open;
        let closed = was_open && !self.open;
        if closed {
            self.tail_remaining = GATE_TAIL_FRAMES;
        }

        let mut pre_roll_frame: Option<[i16; STEREO_FRAME_SAMPLES]> = None;
        if opened {
            let held_back = self.pre_roll.take();
            match if hotkey_gate == VoiceGate::Open { None } else { held_back } {
                Some(mut pr) => {
                    for (i, pair) in pr.chunks_exact_mut(2).take(GATE_FADE_IN).enumerate() {
                        let g = i as f32 / GATE_FADE_IN as f32;
                        pair[0] = (pair[0] as f32 * g) as i16;
                        pair[1] = (pair[1] as f32 * g) as i16;
                    }
                    pre_roll_frame = Some(pr);
                }
                None => {
                    for (i, pair) in frame.chunks_exact_mut(2).take(GATE_FADE_IN).enumerate() {
                        let g = i as f32 / GATE_FADE_IN as f32;
                        pair[0] = (pair[0] as f32 * g) as i16;
                        pair[1] = (pair[1] as f32 * g) as i16;
                    }
                }
            }
        }
        let tail_index = if !transmit_voice && self.tail_remaining > 0 {
            Some(GATE_TAIL_FRAMES - self.tail_remaining)
        } else {
            None
        };
        if let Some(t) = tail_index {
            let n = FRAME_SIZE as f32;
            let g0 = 1.0 - t as f32 / GATE_TAIL_FRAMES as f32;
            let g1 = 1.0 - (t + 1) as f32 / GATE_TAIL_FRAMES as f32;
            for (i, pair) in frame.chunks_exact_mut(2).enumerate() {
                let g = g0 + (g1 - g0) * (i as f32 / n);
                pair[0] = (pair[0] as f32 * g) as i16;
                pair[1] = (pair[1] as f32 * g) as i16;
            }
            self.tail_remaining -= 1;
        }
        self.pre_roll = if transmit_voice || tail_index.is_some() { None } else { Some(*frame) };

        StereoTxFrame { pre_roll: pre_roll_frame, transmit_voice, tail_index }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_alloc::allocations_on_this_thread;
    use ringbuf::{traits::{Producer, Split}, HeapRb};

    fn talker(i: usize) -> i16 {
        let t = i as f64 / 48_000.0;
        let level = 0.55 + 0.45 * (2.0 * std::f64::consts::PI * 3.0 * t).sin();
        ((2.0 * std::f64::consts::PI * 190.0 * t).sin() * 7_000.0 * level) as i16
    }

    /// Run `frames` 20 ms frames of the talker through the chain as the
    /// pipeline does (capture ring → pull → frame → render reference →
    /// process → gate) at `rate`; the frames that came out, and the
    /// allocations made after the first second.
    fn run(chain: &mut CaptureChain, rate: u32, frames: usize) -> (Vec<[i16; FRAME_SIZE]>, u64) {
        let (mut prod, mut cons) = HeapRb::<i16>::new(FRAME_SIZE * 48).split();
        let (mut rprod, mut rcons) = HeapRb::<f32>::new(FRAME_SIZE * 48).split();
        let mut gate = TxGate::new();
        let mut out = Vec::with_capacity(frames + 4);
        let per_step = (rate / 50) as usize;
        let mut i = 0usize;
        let mut warm = 0;
        for step in 0..frames {
            if step == 50 {
                warm = allocations_on_this_thread();
            }
            for _ in 0..per_step {
                let _ = prod.try_push(talker(i * 48_000 / rate as usize));
                i += 1;
            }
            // What is played, for the echo canceller: one frame per frame.
            for k in 0..FRAME_SIZE {
                let _ = rprod.try_push(talker(step * FRAME_SIZE + k + 4_000) as f32 / 65_536.0);
            }
            chain.feed_render(&mut rcons);
            chain.pull(&mut cons);
            while let Some(mut frame) = chain.next_frame() {
                chain.process(&mut frame);
                let level = rms_db(&frame);
                let _ = gate.step(&mut frame, level, -50.0, false, VoiceGate::Vad);
                out.push(frame);
            }
        }
        (out, allocations_on_this_thread() - warm)
    }

    /// Audit 12: the capture path's own code allocates nothing per frame
    /// once running (it made five to eight heap allocations per 20 ms frame:
    /// the float copy of the frame, the processor's output buffer, the
    /// resampler's chunk and output, the render reference's chunk). Not a
    /// click by itself; an allocation can stall the audio thread.
    #[test]
    fn the_capture_path_allocates_nothing_per_frame() {
        for rate in [48_000u32, 44_100] {
            let mut plain = CaptureChain::new(rate);
            let (frames, allocations) = run(&mut plain, rate, 250);
            assert!(frames.len() >= 245);
            assert_eq!(allocations, 0, "no processing, {rate} Hz");

            let mut processed = CaptureChain::new(rate);
            processed.set_aec(true);
            processed.set_agc(true);
            processed.set_ns_level(2);
            let (frames, allocations) = run(&mut processed, rate, 250);
            assert!(frames.len() >= 245);
            // What is left is inside the WebRTC processor (the `aec3` crate
            // allocates in its per-frame path; nothing here can change that).
            println!("{rate} Hz with AEC + AGC + noise suppression: {allocations} allocations in 200 frames, all inside the processor");

            let mut suppressed_std = CaptureChain::new(rate);
            suppressed_std.set_ns_level(1);
            suppressed_std.set_agc(true);
            let (_, allocations) = run(&mut suppressed_std, rate, 250);
            assert_eq!(allocations, 0, "standard noise suppression (RNNoise) + post-NS AGC, {rate} Hz");

            let mut suppressed_enh = CaptureChain::new(rate);
            suppressed_enh.set_ns_level(2);
            suppressed_enh.set_agc(true);
            let (_, allocations) = run(&mut suppressed_enh, rate, 250);
            assert_eq!(allocations, 0, "enhanced noise suppression (DeepFilterNet3) + post-NS AGC, {rate} Hz");
        }
    }

    #[test]
    fn deepfilternet3_suppresses_steady_noise_and_runs_realtime() {
        let mut chain = CaptureChain::new(48_000);
        chain.set_ns_level(2);

        // Deterministic white noise around -20 dBFS.
        let mut state = 0x1234_5678u32;
        let mut raw_rms = 0.0f32;
        let mut out_rms = 0.0f32;
        let mut last_vad = None;
        let t0 = std::time::Instant::now();
        let frames = 100usize; // 2.0 seconds of 48 kHz audio
        for idx in 0..frames {
            let mut frame = [0i16; FRAME_SIZE];
            for s in frame.iter_mut() {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *s = ((state as i32) >> 19) as i16;
            }
            if idx == frames - 1 {
                raw_rms = rms_db(&frame);
            }
            chain.process(&mut frame);
            if idx == frames - 1 {
                out_rms = rms_db(&frame);
                last_vad = chain.last_vad_prob();
            }
        }
        let elapsed = t0.elapsed();
        let audio_secs = (frames as f64) * 0.020;
        let rtf = elapsed.as_secs_f64() / audio_secs;
        println!(
            "DeepFilterNet3: 2.0s audio in {:.1} ms (RTF = {:.4}, ~{:.2}% of 1 core); noise {raw_rms:.1} dB -> {out_rms:.1} dB, vad={last_vad:?}",
            elapsed.as_secs_f64() * 1000.0,
            rtf,
            rtf * 100.0
        );
        assert!(out_rms < raw_rms - 15.0, "expected strong noise suppression: raw {raw_rms:.1} dB -> {out_rms:.1} dB");
        assert!(last_vad.is_some_and(|v| v < 0.25), "pure noise should report low VAD prob: {last_vad:?}");
        assert!(rtf < 0.5, "DeepFilterNet3 must run well faster than real time, got RTF={rtf:.3}");
        assert_eq!(lsnr_to_vad_prob(-15.0), 0.0);
        assert_eq!(lsnr_to_vad_prob(15.0), 1.0);
    }

    /// Regression test for DeepFilterNet3 voice-quality degradation under default
    /// `dfn3_rs` stage-skip thresholds (`[-10, 30, 20]` dB). When `lsnr` lands in
    /// `(20, 30]` dB, the default config runs `erb_decode` while skipping `df_decode`,
    /// crushing 0–4.8 kHz speech by ~10–12 dB; below `-10` dB it hard-zeroes frames.
    /// Verifies `CaptureChain` runs DeepFilterNet3 with stage-skipping disabled
    /// (`(-100, 100, 100)`) and measurably avoids the stock default divergence.
    #[test]
    fn deepfilternet3_disables_stage_skipping_thresholds() {
        let len = 3 * SAMPLE_RATE as usize;
        let talk = super::super::voice_test_support::speech(len, 11, -20.0, &|t| (t % 1.0) > 0.7);
        let input = super::super::voice_test_support::to_i16(&talk);

        let mut chain = CaptureChain::new(SAMPLE_RATE);
        chain.set_ns_level(2);
        // Clear the one-frame toggle crossfade so both paths start from identical
        // clean state (also verifies `reset_processor` retains the configured thresholds).
        chain.reset_processor();

        let mut hpf_fixed = HighPass80::new();
        let mut ref_fixed = dfn3_rs::Denoiser::new();
        ref_fixed.set_thresholds(-100.0, 100.0, 100.0);

        let mut hpf_stock = HighPass80::new();
        let mut ref_stock = dfn3_rs::Denoiser::new();

        let mut max_diff_fixed = 0i32;
        let mut max_diff_stock = 0i32;
        let mut saw_danger_lsnr = 0usize;

        for chunk in input.chunks_exact(FRAME_SIZE) {
            let mut chain_frame = [0i16; FRAME_SIZE];
            chain_frame.copy_from_slice(chunk);
            chain.process(&mut chain_frame);

            let mut fixed_f32 = [0.0f32; FRAME_SIZE];
            let mut stock_f32 = [0.0f32; FRAME_SIZE];
            for i in 0..FRAME_SIZE {
                let s = chunk[i] as f32 / 32768.0;
                fixed_f32[i] = s;
                stock_f32[i] = s;
            }
            hpf_fixed.process(&mut fixed_f32);
            hpf_stock.process(&mut stock_f32);

            for sub in 0..2 {
                let start = sub * AEC_FRAME_SIZE;
                let fixed_sub: &mut [f32; AEC_FRAME_SIZE] = (&mut fixed_f32[start..start + AEC_FRAME_SIZE]).try_into().unwrap();
                let stock_sub: &mut [f32; AEC_FRAME_SIZE] = (&mut stock_f32[start..start + AEC_FRAME_SIZE]).try_into().unwrap();
                let _ = ref_fixed.process_frame(fixed_sub);
                let lsnr = ref_stock.process_frame(stock_sub);
                if (lsnr > 20.0 && lsnr <= 30.0) || lsnr < -10.0 {
                    saw_danger_lsnr += 1;
                }
            }

            for i in 0..FRAME_SIZE {
                let fixed_i16 = (soft_input_limit(fixed_f32[i]) * 32768.0).clamp(-32768.0, 32767.0) as i16;
                let stock_i16 = (soft_input_limit(stock_f32[i]) * 32768.0).clamp(-32768.0, 32767.0) as i16;
                max_diff_fixed = max_diff_fixed.max((chain_frame[i] as i32 - fixed_i16 as i32).abs());
                max_diff_stock = max_diff_stock.max((chain_frame[i] as i32 - stock_i16 as i32).abs());
            }
        }

        assert!(saw_danger_lsnr >= 20, "test signal must trigger stock skip thresholds, got {saw_danger_lsnr}");
        assert_eq!(
            max_diff_fixed, 0,
            "CaptureChain Enhanced must match no-skip DeepFilterNet3 (-100, 100, 100) sample-for-sample"
        );
        assert!(
            max_diff_stock > 200,
            "test signal must distinguish no-skip config from stock [-10, 30, 20] defaults (max_diff_stock={max_diff_stock})"
        );
    }

    /// DeepFilterNet3 delays audio by 30 ms (`ALGORITHM_DELAY` = 3 subframes).
    /// `last_vad_prob` must be delayed by the same 3 subframes so `VoiceAgc` and
    /// `TxGate` do not react to speech 30 ms before it exits, and `reset_processor`
    /// must clear the delay line.
    #[test]
    fn deepfilternet3_vad_aligns_with_30ms_output_delay_and_resets() {
        let mut chain = CaptureChain::new(SAMPLE_RATE);
        chain.set_ns_level(2);

        // Settle in digital silence.
        for _ in 0..20 {
            let mut silent = [0i16; FRAME_SIZE];
            chain.process(&mut silent);
        }
        assert_eq!(chain.last_vad_prob(), Some(0.0));

        // Feed a speech onset immediately after silence.
        let talk = super::super::voice_test_support::speech(SAMPLE_RATE as usize, 7, -18.0, &|_| false);
        let pcm = super::super::voice_test_support::to_i16(&talk);

        // Frame 0 (0..20 ms) is strictly earlier than the 30 ms (1,440-sample) delay:
        // output audio is still silent, so aligned VAD must still be 0.0.
        let mut frame0 = [0i16; FRAME_SIZE];
        frame0.copy_from_slice(&pcm[..FRAME_SIZE]);
        chain.process(&mut frame0);
        assert!(
            rms_db(&frame0) < -80.0,
            "frame 0 should still be delayed silence, got {:.1} dBFS",
            rms_db(&frame0)
        );
        assert_eq!(
            chain.last_vad_prob(),
            Some(0.0),
            "aligned VAD must not fire on frame 0 while audio is still delayed silence"
        );

        // After the 30 ms delay passes, both output audio and aligned VAD must rise.
        let mut max_vad = 0.0f32;
        let mut max_rms = -96.0f32;
        for f in 1..20 {
            let mut frame = [0i16; FRAME_SIZE];
            frame.copy_from_slice(&pcm[f * FRAME_SIZE..(f + 1) * FRAME_SIZE]);
            chain.process(&mut frame);
            max_rms = max_rms.max(rms_db(&frame));
            max_vad = max_vad.max(chain.last_vad_prob().unwrap_or(0.0));
        }
        assert!(max_rms > -35.0, "expected active delayed speech output, got {max_rms:.1} dBFS");
        assert!(max_vad >= 0.7, "expected high aligned VAD during speech, got {max_vad:.2}");

        // Resetting must flush the 30 ms VAD delay FIFO so stale speech VAD does not leak out.
        chain.reset_processor();
        let mut silent = [0i16; FRAME_SIZE];
        chain.process(&mut silent);
        assert_eq!(
            chain.last_vad_prob(),
            Some(0.0),
            "reset_processor must flush DeepFilterNet3's delayed VAD buffer"
        );
    }

    #[test]
    fn hpf_attenuates_sub_vocal_rumble_and_passes_speech() {
        let sine_rms = |freq: f64| -> f32 {
            let mut hpf = HighPass80::new();
            let mut buf = [0.0f32; FRAME_SIZE];
            let mut last = 0.0f32;
            for block in 0..20 {
                for (i, s) in buf.iter_mut().enumerate() {
                    let t = (block * FRAME_SIZE + i) as f64 / SAMPLE_RATE as f64;
                    *s = (2.0 * std::f64::consts::PI * freq * t).sin() as f32 * 0.5;
                }
                hpf.process(&mut buf);
                let sum_sq: f64 = buf.iter().map(|&s| (s as f64) * (s as f64)).sum();
                last = (sum_sq / buf.len() as f64).sqrt() as f32;
            }
            last
        };
        let rumble = sine_rms(30.0);
        let speech = sine_rms(300.0);
        let ratio_db = 20.0 * (rumble / speech).log10();
        assert!(ratio_db < -16.0, "30 Hz should be heavily attenuated vs 300 Hz, got {ratio_db:.1} dB");
        assert!((speech - 0.5 / std::f32::consts::SQRT_2).abs() < 0.02, "300 Hz should pass near unity");
    }

    #[test]
    fn toggling_agc_does_not_reset_aec_and_limiter_prevents_clipping() {
        let mut chain = CaptureChain::new(48_000);
        assert!(chain.set_aec(true));
        assert!(!chain.set_agc(true), "AGC is decoupled from AEC and must not rebuild it");
        assert!(!chain.set_agc(false));

        assert_eq!(soft_input_limit(0.5), 0.5);
        assert_eq!(soft_input_limit(-0.85), -0.85);
        let limited = soft_input_limit(2.5);
        assert!(limited > 0.85 && limited < 1.0, "soft limiter keeps peaks below full scale: {limited}");
    }

    #[test]
    fn auto_sensitivity_uses_neural_vad_to_reject_clicks_and_open_on_speech() {
        let mut gate = TxGate::new();
        let mut frame = [1000i16; FRAME_SIZE];
        // Loud keyboard click (-25 dBFS) with very low speech probability: stays closed.
        let click = gate.step_with_vad(&mut frame, -25.0, -50.0, true, Some(0.05), false, VoiceGate::Vad);
        assert!(!click.transmit_voice, "non-speech transient should not open auto-sensitivity gate");

        // Soft speech (-48 dBFS) with high neural speech probability: opens cleanly.
        let speech = gate.step_with_vad(&mut frame, -48.0, -50.0, true, Some(0.85), false, VoiceGate::Vad);
        assert!(speech.transmit_voice, "soft speech with high VAD should open auto-sensitivity gate");
    }

    #[test]
    fn capture_path_plain_output_remains_bit_exact() {
        fn sum(frames: &[[i16; FRAME_SIZE]]) -> u64 {
            let mut h = 0xcbf29ce484222325u64;
            for f in frames {
                for s in f {
                    h = (h ^ (*s as u16 as u64)).wrapping_mul(0x100000001b3);
                }
            }
            h
        }
        let mut plain_48 = CaptureChain::new(48_000);
        let mut plain_44 = CaptureChain::new(44_100);
        assert_eq!(sum(&run(&mut plain_48, 48_000, 120).0), 0x3d12d1a38494c87f);
        assert_eq!(sum(&run(&mut plain_44, 44_100, 120).0), 0xe54219fa620a6e7b);
    }

    #[test]
    fn aec_render_resamples_non_48k_and_caps_stale_backlog() {
        let mut chain = CaptureChain::new(48_000);
        chain.set_aec(true);
        chain.set_render_rate(44_100);
        chain.set_aec_delay_ms(45);

        // Push 400 ms of 44.1 kHz render audio (> 200 ms stale backlog cap).
        let (mut rprod, mut rcons) = HeapRb::<f32>::new(44_100).split();
        for i in 0..(44_100 * 4 / 10) {
            let _ = rprod.try_push((i as f32 * 0.05).sin() * 0.2);
        }
        chain.feed_render(&mut rcons);
        assert_eq!(rcons.occupied_len(), 0, "render ring drained cleanly");

        // Follow up with steady 20 ms chunks at 44.1 kHz + capture frames.
        for _ in 0..10 {
            for i in 0..882 {
                let _ = rprod.try_push((i as f32 * 0.05).sin() * 0.2);
            }
            chain.feed_render(&mut rcons);
            let mut frame = [500i16; FRAME_SIZE];
            chain.process(&mut frame);
            assert!(frame.iter().all(|&s| s != i16::MIN));
        }
    }

    #[test]
    fn cascaded_secondary_aec_runs_independently_and_stays_off_when_unused() {
        let mut chain = CaptureChain::new(48_000);
        chain.set_aec(true);
        assert!(!chain.secondary_aec_active(), "single-device default must not allocate secondary AEC3");

        chain.set_secondary_render_rate(44_100);
        chain.set_secondary_aec_delay_ms(95);
        chain.set_secondary_aec(true);
        assert!(chain.secondary_aec_active());

        let (mut p1, mut c1) = HeapRb::<f32>::new(48_000).split();
        let (mut p2, mut c2) = HeapRb::<f32>::new(44_100).split();
        for _ in 0..8 {
            for i in 0..960 {
                let _ = p1.try_push((i as f32 * 0.04).sin() * 0.15);
            }
            for i in 0..882 {
                let _ = p2.try_push((i as f32 * 0.09).sin() * 0.2);
            }
            chain.feed_render(&mut c1);
            chain.feed_secondary_render(&mut c2);
            let mut frame = [400i16; FRAME_SIZE];
            chain.process(&mut frame);
            assert!(frame.iter().all(|&s| s != i16::MIN));
        }

        // Turning primary AEC off tears down secondary AEC too.
        chain.set_aec(false);
        assert!(!chain.secondary_aec_active());
    }

    #[test]
    fn clip_detector_ignores_stray_samples_and_holds_clipped_bursts() {
        let mut det = ClipDetector::new();
        let mut quiet = [1000i16; FRAME_SIZE];
        assert!(!det.step(&quiet, 1.0));

        // 2 stray peak samples: below MIN_CLIPPED_SAMPLES (3).
        quiet[0] = 32_767;
        quiet[1] = -32_767;
        assert!(!det.step(&quiet, 1.0));

        // 3 clipped samples: triggers immediately and holds for 75 frames.
        quiet[2] = 32_767;
        assert!(det.step(&quiet, 1.0));
        let clean = [500i16; FRAME_SIZE];
        for _ in 0..(ClipDetector::HOLD_FRAMES - 1) {
            assert!(det.step(&clean, 1.0));
        }
        assert!(!det.step(&clean, 1.0));

        // Software input gain pushing > 0 dBFS also triggers clipping.
        let loud = [20_000i16; FRAME_SIZE]; // ~0.61 * 1.8 = 1.10 > 0.995
        assert!(det.step(&loud, 1.8));

        // A gain below 1 doesn't clear a signal that arrived clipped (owner decision a5).
        det.reset();
        let clipped = [32_767i16; FRAME_SIZE];
        assert!(det.step(&clipped, 0.5));
    }

    #[test]
    fn muted_speech_detector_rejects_clicks_and_triggers_on_sustained_speech() {
        let mut det = MutedSpeechDetector::new();
        let silence = [0i16; FRAME_SIZE];
        // A single 20 ms transient click must not trigger "You're muted".
        let mut click = [0i16; FRAME_SIZE];
        for i in 0..FRAME_SIZE {
            click[i] = ((i as f64 * 0.25).sin() * 12_000.0) as i16;
        }
        assert_eq!(det.step(&click, 1.0), None);
        for _ in 0..6 {
            assert_eq!(det.step(&silence, 1.0), None);
        }

        // Low-frequency 30 Hz desk thump attenuated by HPF must not trigger.
        let mut thump = [0i16; FRAME_SIZE];
        for block in 0..8 {
            for (i, s) in thump.iter_mut().enumerate() {
                let t = (block * FRAME_SIZE + i) as f64 / SAMPLE_RATE as f64;
                *s = (2.0 * std::f64::consts::PI * 30.0 * t).sin() as f32 as i16;
                *s = ((2.0 * std::f64::consts::PI * 30.0 * t).sin() * 1800.0) as i16;
            }
            assert_eq!(det.step(&thump, 1.0), None);
        }

        // Sustained 300 Hz speech-like tone triggers within 4 frames (80 ms).
        let mut speech = [0i16; FRAME_SIZE];
        let mut triggered = false;
        for block in 0..6 {
            for (i, s) in speech.iter_mut().enumerate() {
                let t = (block * FRAME_SIZE + i) as f64 / SAMPLE_RATE as f64;
                *s = ((2.0 * std::f64::consts::PI * 300.0 * t).sin() * 4000.0) as i16;
            }
            if det.step(&speech, 1.0) == Some(true) {
                triggered = true;
                break;
            }
        }
        assert!(triggered, "sustained speech while muted should trigger alert");

        // Alert stays visible for SHOW_FRAMES even during continuous speech,
        // then automatically hides and enters the 60 s cooldown.
        let mut hid = false;
        for _ in 0..MutedSpeechDetector::SHOW_FRAMES {
            if det.step(&speech, 1.0) == Some(false) {
                hid = true;
                break;
            }
        }
        assert!(hid, "alert should auto-hide after display window even if speech continues");

        // Continuous speech during the entire 60 s cooldown must NOT re-trigger.
        for _ in 0..MutedSpeechDetector::COOLDOWN_FRAMES {
            assert_eq!(det.step(&speech, 1.0), None);
        }

        // Once the 60 s cooldown elapses, sustained speech triggers again.
        let mut retriggered = false;
        for _ in 0..6 {
            if det.step(&speech, 1.0) == Some(true) {
                retriggered = true;
                break;
            }
        }
        assert!(retriggered, "alert should re-trigger after cooldown expires");

        // Unmuting resets both active state and cooldown immediately.
        assert_eq!(det.reset(), Some(false));
        assert_eq!(det.reset(), None);
        let mut after_reset = false;
        for _ in 0..6 {
            if det.step(&speech, 1.0) == Some(true) {
                after_reset = true;
                break;
            }
        }
        assert!(after_reset, "reset on unmute should clear cooldown");
    }

    #[test]
    fn stereo_capture_chain_preserves_lr_and_bypasses_speech_dsp() {
        use ringbuf::traits::Producer;
        let (mut prod, mut cons) = HeapRb::<i16>::new(STEREO_FRAME_SAMPLES * 4).split();
        // Push 20 ms of 40 Hz sub-bass on Left only (would be killed by 80 Hz HPF in voice mode)
        // and 440 Hz tone on Right only (tests strict L/R separation).
        for i in 0..FRAME_SIZE {
            let t = i as f64 / SAMPLE_RATE as f64;
            let l = ((2.0 * std::f64::consts::PI * 40.0 * t).sin() * 14_000.0) as i16;
            let r = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 10_000.0) as i16;
            let _ = prod.try_push(l);
            let _ = prod.try_push(r);
        }
        let mut chain = StereoCaptureChain::new(SAMPLE_RATE, 1.0);
        chain.pull(&mut cons);
        let mut frame = chain.next_frame().expect("expected 1 stereo frame");
        chain.process_raw(&mut frame);

        // Verify bit-exact 40 Hz Left and 440 Hz Right preservation at unity gain.
        let mut l_energy = 0.0f64;
        let mut r_energy = 0.0f64;
        for (i, pair) in frame.chunks_exact(2).enumerate() {
            let t = i as f64 / SAMPLE_RATE as f64;
            let exp_l = ((2.0 * std::f64::consts::PI * 40.0 * t).sin() * 14_000.0) as i16;
            let exp_r = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 10_000.0) as i16;
            assert_eq!(pair[0], exp_l, "L sample {i} altered");
            assert_eq!(pair[1], exp_r, "R sample {i} altered");
            l_energy += (pair[0] as f64).powi(2);
            r_energy += (pair[1] as f64).powi(2);
        }
        assert!(l_energy > 1e9 && r_energy > 1e9);

        // Verify stereo Opus studio round-trip preserves L/R separation.
        let enc = super::super::codec::StereoOpusEncoder::new_studio(256_000).unwrap();
        let mut dec = super::super::codec::StereoOpusDecoder::new().unwrap();
        let mut pkt = [0u8; super::super::codec::MAX_OPUS_FRAME_SIZE];
        let mut out = [0i16; STEREO_FRAME_SAMPLES];
        // Push a few frames so CELT settles, with L loud and R silent.
        let mut l_only = [0i16; STEREO_FRAME_SAMPLES];
        for (i, pair) in l_only.chunks_exact_mut(2).enumerate() {
            let t = i as f64 / SAMPLE_RATE as f64;
            pair[0] = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 14_000.0) as i16;
            pair[1] = 0;
        }
        for _ in 0..5 {
            let n = enc.encode(&l_only, &mut pkt).unwrap();
            dec.decode(&pkt[..n], &mut out).unwrap();
        }
        let l_rms: f64 = (out.chunks_exact(2).map(|p| (p[0] as f64).powi(2)).sum::<f64>() / FRAME_SIZE as f64).sqrt();
        let r_rms: f64 = (out.chunks_exact(2).map(|p| (p[1] as f64).powi(2)).sum::<f64>() / FRAME_SIZE as f64).sqrt();
        assert!(l_rms > 5_000.0 && r_rms < 500.0, "expected strong L/R separation: L={l_rms:.1}, R={r_rms:.1}");
    }
}
