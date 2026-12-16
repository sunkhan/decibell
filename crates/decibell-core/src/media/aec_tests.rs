//! Echo cancellation with the system reference, and Enhanced noise
//! suppression (audit 2, C-3). No devices: the capture chain is fed 20 ms
//! frames and its references directly, and the choice of reference runs
//! through `aec_reference::feed_aec_reference` (section 1b of the voice loop,
//! moved there for these tests) with a stand-in loopback.
//!
//! Echo: a far-end signal is the reference, the microphone hears it 40 ms
//! later at −8 dB (plus a −80 dBFS room). Echo-return-loss enhancement
//! (ERLE) = the microphone's power over the output's, measured over the last
//! seconds once AEC3 has converged. The bounds were set from measured values
//! with margin (the numbers are printed and recorded in the commit).

use super::aec_reference::{feed_aec_reference, feed_aec_reference_with_mode, AecFeedMode, AecReference, RenderSource};
use super::audio_device::OutputPullStats;
use super::capture_chain::CaptureChain;
use super::codec::FRAME_SIZE;
use super::voice_test_support::*;
use ringbuf::{traits::{Observer, Producer, Split}, HeapCons, HeapProd, HeapRb};
use std::sync::Mutex;

const ECHO_DELAY: usize = 1_920; // 40 ms
const SECS: usize = 10;

fn power(x: &[i16]) -> f64 {
    x.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>() / x.len().max(1) as f64
}

fn db(num: f64, den: f64) -> f64 {
    10.0 * (num.max(1e-9) / den.max(1e-9)).log10()
}

/// `x` delayed by `d` samples (silence before).
fn delayed(x: &[f32], d: usize, n: usize) -> f32 {
    if n >= d { x[n - d] } else { 0.0 }
}

fn room(len: usize) -> Vec<f32> {
    white(len, 99).into_iter().map(|v| v * 1.0e-4).collect()
}

/// Run the chain over `mic` (48 kHz, 20 ms frames); before each frame,
/// `refs(k)` pushes what each reference ring receives for frame k, then the
/// chain is fed from them as the loop does. The processed microphone.
fn run_chain(chain: &mut CaptureChain, mic: &[i16], mut refs: impl FnMut(usize, &mut CaptureChain)) -> Vec<i16> {
    let mut out = Vec::with_capacity(mic.len());
    for (k, frame) in mic.as_chunks::<FRAME_SIZE>().0.iter().enumerate() {
        refs(k, chain);
        let mut f = [0i16; FRAME_SIZE];
        f.copy_from_slice(frame);
        chain.process(&mut f);
        out.extend_from_slice(&f);
    }
    out
}

fn push(prod: &mut HeapProd<f32>, x: &[f32]) {
    assert_eq!(prod.push_slice(x), x.len());
}

#[test]
fn one_stage_removes_the_echo_of_its_reference() {
    let len = SECS * 48_000;
    let far = speech(len, 1, -20.0, &|t| (t % 3.0) > 2.4);
    let room = room(len);
    let mic: Vec<f32> = (0..len).map(|n| 0.4 * delayed(&far, ECHO_DELAY, n) + room[n]).collect();
    let mic = to_i16(&mic);
    let mut chain = CaptureChain::new(48_000);
    assert!(chain.set_aec(true));
    let (mut prod, mut cons) = HeapRb::<f32>::new(48_000).split();
    let out = run_chain(&mut chain, &mic, |k, chain| {
        push(&mut prod, &far[k * FRAME_SIZE..(k + 1) * FRAME_SIZE]);
        chain.feed_render(&mut cons);
    });
    let tail = (SECS - 4) * 48_000..len;
    let erle = db(power(&mic[tail.clone()]), power(&out[tail]));
    println!("one AEC3 stage: ERLE {erle:.1} dB over the last 4 s of {SECS} s");
    assert!(erle >= 20.0, "echo removed by at least 20 dB, got {erle:.1}");
}

#[test]
fn the_cascaded_stage_removes_the_second_outputs_echo() {
    let len = SECS * 48_000;
    let far1 = speech(len, 1, -20.0, &|t| (t % 3.0) > 2.4);
    // (A steady tonal mix instead of speech is not cancelled even by one
    // stage: 0.4 dB measured with `rich` as the far end; AEC3 needs speech-like
    // material to converge.)
    let far2 = speech(len, 2, -20.0, &|t| (t % 2.7) > 2.2);
    let room = room(len);
    let mic: Vec<f32> = (0..len)
        .map(|n| 0.4 * delayed(&far1, ECHO_DELAY, n) + 0.3 * delayed(&far2, 2_880, n) + room[n])
        .collect();
    let mic = to_i16(&mic);
    let mut erle = [0.0; 2];
    for (i, cascade) in [false, true].into_iter().enumerate() {
        let mut chain = CaptureChain::new(48_000);
        chain.set_aec(true);
        if cascade {
            chain.set_secondary_render_rate(48_000);
            chain.set_secondary_aec(true);
            assert!(chain.secondary_aec_active());
        }
        let (mut p1, mut c1) = HeapRb::<f32>::new(48_000).split();
        let (mut p2, mut c2) = HeapRb::<f32>::new(48_000).split();
        let out = run_chain(&mut chain, &mic, |k, chain| {
            push(&mut p1, &far1[k * FRAME_SIZE..(k + 1) * FRAME_SIZE]);
            chain.feed_render(&mut c1);
            if cascade {
                push(&mut p2, &far2[k * FRAME_SIZE..(k + 1) * FRAME_SIZE]);
                chain.feed_secondary_render(&mut c2);
            }
        });
        let tail = (SECS - 4) * 48_000..len;
        erle[i] = db(power(&mic[tail.clone()]), power(&out[tail]));
    }
    println!("two echoes: ERLE {:.1} dB with the primary stage only, {:.1} dB with the cascaded stage", erle[0], erle[1]);
    assert!(erle[1] >= 18.0, "both echoes removed by at least 18 dB, got {:.1}", erle[1]);
    assert!(erle[1] >= erle[0] + 8.0, "the second stage does the second echo's work: {:.1} vs {:.1}", erle[1], erle[0]);
}

/// With nothing in the reference (no loopback yet, nobody talking) or a
/// silent one, the near end's own speech passes at its level.
#[test]
fn near_end_speech_passes_without_a_reference() {
    let len = 6 * 48_000;
    let near = to_i16(&speech(len, 2, -24.0, &|t| (t % 2.0) > 1.6));
    let tail = 2 * 48_000..len;
    for silent_reference in [false, true] {
        let mut chain = CaptureChain::new(48_000);
        chain.set_aec(true);
        let (mut prod, mut cons) = HeapRb::<f32>::new(48_000).split();
        let out = run_chain(&mut chain, &near, |_, chain| {
            if silent_reference {
                push(&mut prod, &[0.0; FRAME_SIZE]);
            }
            chain.feed_render(&mut cons);
        });
        let change = db(power(&out[tail.clone()]), power(&near[tail.clone()]));
        println!("near-end speech with AEC on, {} reference: {change:+.2} dB", if silent_reference { "a silent" } else { "an empty" });
        assert!(change.abs() <= 1.0, "own voice kept within 1 dB, got {change:+.2}");
    }
}

/// A stand-in for the system loopback: ready, failed and its rate set by the
/// test, its ring filled by it.
struct Fake {
    prod: HeapProd<f32>,
    cons: HeapCons<f32>,
    ready: bool,
    failed: bool,
    rate: u32,
}

impl Fake {
    fn new(rate: u32) -> Self {
        let (prod, cons) = HeapRb::<f32>::new(96_000).split();
        Fake { prod, cons, ready: false, failed: false, rate }
    }
}

impl RenderSource for Fake {
    fn is_failed(&self) -> bool {
        self.failed
    }
    fn is_ready(&self) -> bool {
        self.ready && !self.failed
    }
    fn sample_rate(&self) -> u32 {
        self.rate
    }
    fn consumer_mut(&mut self) -> &mut HeapCons<f32> {
        &mut self.cons
    }
}

/// The loop's echo-reference state, as `run_audio_pipeline` keeps it, with
/// echo cancellation just switched on (the in-app tap on, both loopbacks
/// starting).
struct Loop {
    chain: CaptureChain,
    loopback: Option<Fake>,
    using_system: bool,
    render_rate: u32,
    secondary: Option<Fake>,
    secondary_active: bool,
    secondary_rate: u32,
    main_pull: OutputPullStats,
    in_app_prod: HeapProd<f32>,
    in_app: Mutex<HeapCons<f32>>,
}

const OUTPUT_RATE: u32 = 48_000;

impl Loop {
    fn new(primary_rate: u32, secondary_rate: Option<u32>) -> Self {
        let mut chain = CaptureChain::new(48_000);
        chain.set_render_rate(OUTPUT_RATE);
        chain.set_aec(true);
        let main_pull = OutputPullStats::new(None);
        main_pull.set_aec_active(true);
        let (in_app_prod, in_app) = HeapRb::<f32>::new(96_000).split();
        Loop {
            chain,
            loopback: Some(Fake::new(primary_rate)),
            using_system: false,
            render_rate: OUTPUT_RATE,
            secondary: secondary_rate.map(Fake::new),
            secondary_active: false,
            secondary_rate: 48_000,
            main_pull,
            in_app_prod,
            in_app: Mutex::new(in_app),
        }
    }

    fn tick(&mut self) {
        feed_aec_reference(
            &mut self.chain,
            AecReference {
                loopback: &mut self.loopback,
                using_system_loopback: &mut self.using_system,
                render_rate: &mut self.render_rate,
                secondary_loopback: &mut self.secondary,
                secondary_active: &mut self.secondary_active,
                secondary_render_rate: &mut self.secondary_rate,
            },
            &self.main_pull,
            &self.in_app,
            OUTPUT_RATE,
        );
    }

    fn in_app_len(&self) -> usize {
        self.in_app.lock().unwrap().occupied_len()
    }
}

/// The choice of reference, tick by tick: Decibell's own mix until the
/// loopback is ready, then the loopback (the in-app tap off and emptied, its
/// rate taken), the cascaded stage while the second loopback is ready, the
/// fallback to Decibell's own mix when the loopback fails, the second stage
/// stopped when its loopback fails.
#[test]
fn the_reference_follows_the_loopbacks_state() {
    let mut l = Loop::new(44_100, Some(48_000));
    let tone = |n: usize, rate: u32| ((n as f32) * 2_000.0 / rate as f32).sin() * 0.1;
    let fill = |l: &mut Loop| {
        let x: Vec<f32> = (0..960).map(|n| tone(n, 48_000)).collect();
        push(&mut l.in_app_prod, &x);
        let y: Vec<f32> = (0..882).map(|n| tone(n, 44_100)).collect();
        if let Some(lb) = l.loopback.as_mut() {
            push(&mut lb.prod, &y);
        }
        if let Some(lb) = l.secondary.as_mut() {
            push(&mut lb.prod, &x);
        }
    };

    // Starting: the in-app tap feeds AEC3; the loopbacks' rings are left.
    fill(&mut l);
    l.tick();
    assert!(!l.using_system && l.main_pull.aec_active());
    assert_eq!(l.in_app_len(), 0, "Decibell's own mix was fed");
    assert_eq!(l.loopback.as_ref().unwrap().cons.occupied_len(), 882, "the loopback isn't read yet");
    assert!(!l.secondary_active && !l.chain.secondary_aec_active());
    assert_eq!(l.chain.render_rates(), (OUTPUT_RATE, None));

    // The loopback is ready (44.1 kHz): it feeds AEC3, the in-app tap stops
    // and what it held is dropped.
    l.loopback.as_mut().unwrap().ready = true;
    fill(&mut l);
    l.tick();
    assert!(l.using_system && !l.main_pull.aec_active());
    assert_eq!(l.in_app_len(), 0, "the in-app reference is emptied");
    assert_eq!(l.loopback.as_ref().unwrap().cons.occupied_len(), 0, "the loopback was fed");
    assert_eq!((l.render_rate, l.chain.render_rates().0), (44_100, 44_100));
    // Next tick: the in-app ring, if anything reached it, is not read.
    fill(&mut l);
    l.tick();
    assert_eq!(l.in_app_len(), 960, "the in-app reference isn't fed while the loopback is");

    // The second output's loopback is ready: the cascaded stage starts.
    l.secondary.as_mut().unwrap().ready = true;
    fill(&mut l);
    l.tick();
    assert!(l.secondary_active && l.chain.secondary_aec_active());
    assert_eq!(l.secondary.as_ref().unwrap().cons.occupied_len(), 0);
    assert_eq!(l.chain.render_rates().1, Some(48_000));

    // The loopback fails: back to Decibell's own mix, at the output's rate,
    // in the same tick.
    l.loopback.as_mut().unwrap().failed = true;
    { let mut c = l.in_app.lock().unwrap(); while ringbuf::traits::Consumer::try_pop(&mut *c).is_some() {} }
    fill(&mut l);
    l.tick();
    assert!(l.loopback.is_none() && !l.using_system && l.main_pull.aec_active());
    assert_eq!((l.render_rate, l.chain.render_rates().0), (OUTPUT_RATE, OUTPUT_RATE));
    fill(&mut l);
    l.tick();
    assert_eq!(l.in_app_len(), 0, "Decibell's own mix feeds AEC3 again");
    assert!(l.secondary_active, "the cascaded stage is independent of the primary loopback");

    // The second loopback fails: the cascaded stage stops.
    l.secondary.as_mut().unwrap().failed = true;
    fill(&mut l);
    l.tick();
    assert!(l.secondary.is_none() && !l.secondary_active && !l.chain.secondary_aec_active());
}

/// The same choice with the echo canceller listening: a sound playing
/// elsewhere on the system (in the loopback, not in Decibell's mix) is
/// cancelled once the loopback is ready, and comes back through when the
/// loopback fails and the fallback reference (Decibell's own, silent here)
/// takes over.
#[test]
fn the_system_reference_cancels_what_only_it_carries_until_it_fails() {
    let len = 16 * 48_000;
    let system = speech(len, 6, -20.0, &|t| (t % 2.5) > 2.0);
    let room = room(len);
    let mic = to_i16(&(0..len).map(|n| 0.4 * delayed(&system, ECHO_DELAY, n) + room[n]).collect::<Vec<_>>());
    let mut l = Loop::new(48_000, None);
    let (ready_at, fail_at) = (50usize, 500usize); // 1 s, 10 s
    let mut out = Vec::with_capacity(len);
    for (k, frame) in mic.as_chunks::<FRAME_SIZE>().0.iter().enumerate() {
        if k == ready_at {
            l.loopback.as_mut().unwrap().ready = true;
        }
        if k == fail_at {
            l.loopback.as_mut().unwrap().failed = true;
        }
        // Decibell's own mix (silent here) reaches the tap only while it is on,
        // as `OutputMix` pushes it.
        if l.main_pull.aec_active() {
            push(&mut l.in_app_prod, &[0.0; FRAME_SIZE]);
        }
        if let Some(lb) = l.loopback.as_mut() {
            push(&mut lb.prod, &system[k * FRAME_SIZE..(k + 1) * FRAME_SIZE]);
        }
        l.tick();
        let mut f = [0i16; FRAME_SIZE];
        f.copy_from_slice(frame);
        l.chain.process(&mut f);
        out.extend_from_slice(&f);
    }
    let erle = |from_s: usize, to_s: usize| {
        let r = from_s * 48_000..to_s * 48_000;
        db(power(&mic[r.clone()]), power(&out[r]))
    };
    let (before, with_loopback, after_failure) = (erle(0, 1), erle(6, 10), erle(13, 16));
    println!("echo of a sound only the loopback carries: ERLE {before:.1} dB before it is ready, {with_loopback:.1} dB with it, {after_failure:.1} dB after it failed");
    assert!(before < 3.0, "not cancelled before the loopback is ready: {before:.1}");
    assert!(with_loopback >= 20.0, "cancelled with the loopback: {with_loopback:.1}");
    assert!(after_failure < 3.0, "back to Decibell's own mix, which doesn't carry it: {after_failure:.1}");
}

/// The 80 Hz high-pass as its description has it (2nd-order Butterworth,
/// RBJ biquad), in f64: the chain's own filter runs before noise
/// suppression, so the delay is measured against the input through this one.
fn high_pass_80(x: &[i16]) -> Vec<f64> {
    let w0 = 2.0 * std::f64::consts::PI * 80.0 / 48_000.0;
    let alpha = w0.sin() / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
    let a0 = 1.0 + alpha;
    let (b0, b1, b2) = ((1.0 + w0.cos()) / 2.0 / a0, -(1.0 + w0.cos()) / a0, (1.0 + w0.cos()) / 2.0 / a0);
    let (a1, a2) = (-2.0 * w0.cos() / a0, (1.0 - alpha) / a0);
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    x.iter()
        .map(|&s| {
            let x0 = s as f64 / 32768.0;
            let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
            (x2, x1, y2, y1) = (x1, x0, y1, y0);
            y0
        })
        .collect()
}

/// Normalised cross-correlation of `y` against `x` at each lag in `lags`,
/// on both signals' first differences (whitened a little, so a one-sample
/// shift shows: speech's low frequencies alone make a broad peak).
fn correlations(x: &[f64], y: &[i16], lags: std::ops::RangeInclusive<usize>, window: std::ops::Range<usize>) -> Vec<(usize, f64)> {
    lags.map(|lag| {
        let (mut xy, mut xx, mut yy) = (0.0, 0.0, 0.0);
        for n in window.clone() {
            let (a, b) = (x[n] - x[n - 1], (y[n + lag] as f64 - y[n + lag - 1] as f64) / 32768.0);
            xy += a * b;
            xx += a * a;
            yy += b * b;
        }
        (lag, xy / (xx * yy).sqrt())
    })
    .collect()
}

/// "Enhanced" (any level from 2, the client sends 3) builds DeepFilterNet3
/// (Standard RNNoise, Off nothing), and its output is the input exactly
/// 1,440 samples (30 ms) later. The marker that survives the model: after
/// digital silence DeepFilterNet3 sleeps, and the frames it wakes on are
/// its delay line only (the model warms up silently), so an impulse that
/// wakes it comes out alone, at exactly the delay: every sample before is
/// exactly zero. With speech, the cross-correlation against the high-passed
/// input peaks at the same lag.
#[test]
fn enhanced_is_deepfilternet3_delayed_by_exactly_1440_samples() {
    for (level, backend) in [(0u8, "off"), (1, "rnnoise"), (2, "deepfilternet3"), (3, "deepfilternet3")] {
        let mut chain = CaptureChain::new(48_000);
        chain.set_ns_level(level);
        assert_eq!(chain.ns_backend(), backend, "level {level}");
    }

    // The impulse, on a 20 ms frame's first sample after half a second of silence.
    let mut chain = CaptureChain::new(48_000);
    chain.set_ns_level(3);
    let mut input = vec![0i16; 48_000];
    input[24_000] = 16_000;
    let out = run_chain(&mut chain, &input, |_, _| {});
    let first = out.iter().position(|&s| s != 0).expect("the impulse came out");
    println!("Enhanced: an impulse at sample 24000 comes out first at {first} ({} there)", out[first]);
    assert_eq!(first - 24_000, 1_440, "DeepFilterNet3's output is exactly 1,440 samples late");
    assert!(out[first] > 15_000, "at the impulse's level (×0.9926 for the high-pass, ×(1 − 1/960) for the model's fade-in)");

    // Speech: the correlation peaks at the same lag.
    let len = 4 * 48_000;
    let input = to_i16(&speech(len, 3, -20.0, &|_| false));
    let reference = high_pass_80(&input);
    let mut chain = CaptureChain::new(48_000);
    chain.set_ns_level(3);
    let out = run_chain(&mut chain, &input, |_, _| {});
    let c = correlations(&reference, &out, 0..=1_700, 24_000..len - 4_000);
    let best = c.iter().copied().fold((0, f64::MIN), |a, b| if b.1 > a.1 { b } else { a });
    let at = |lag: usize| c[lag].1;
    println!(
        "Enhanced on speech: correlation {:.4} at lag 1440 ({:.4} at 1439, {:.4} at 1441), best lag {}; level {:.1} dB in, {:.1} dB out",
        at(1_440), at(1_439), at(1_441), best.0,
        10.0 * (power(&input) / 32768f64.powi(2)).log10(), 10.0 * (power(&out) / 32768f64.powi(2)).log10()
    );
    assert_eq!(best.0, 1_440);
    assert!(at(1_440) > at(1_439) && at(1_440) > at(1_441));
}

/// Regression tests for `AecFeedMode::InAppOnly` ("Hear myself" loopback must
/// bypass primary system loopback and use the in-app `OutputMix` tap so AEC3
/// doesn't cancel your own voice) and `AecFeedMode::DrainOnly` (muted mic must
/// drain all reference rings without feeding AEC3 and causing `RenderOverrun`).
#[test]
fn aec_feed_modes_protect_hear_myself_and_muted_state() {
    let mut l = Loop::new(44_100, Some(48_000));
    let tone = |n: usize, rate: u32| ((n as f32) * 2_000.0 / rate as f32).sin() * 0.1;
    let fill = |l: &mut Loop| {
        let x: Vec<f32> = (0..960).map(|n| tone(n, 48_000)).collect();
        push(&mut l.in_app_prod, &x);
        let y: Vec<f32> = (0..882).map(|n| tone(n, 44_100)).collect();
        if let Some(lb) = l.loopback.as_mut() {
            push(&mut lb.prod, &y);
        }
        if let Some(lb) = l.secondary.as_mut() {
            push(&mut lb.prod, &x);
        }
    };
    let tick_mode = |l: &mut Loop, mode: AecFeedMode| {
        feed_aec_reference_with_mode(
            &mut l.chain,
            AecReference {
                loopback: &mut l.loopback,
                using_system_loopback: &mut l.using_system,
                render_rate: &mut l.render_rate,
                secondary_loopback: &mut l.secondary,
                secondary_active: &mut l.secondary_active,
                secondary_render_rate: &mut l.secondary_rate,
            },
            &l.main_pull,
            &l.in_app,
            OUTPUT_RATE,
            mode,
        );
    };

    // Normal mode with both loopbacks ready: primary uses system loopback.
    l.loopback.as_mut().unwrap().ready = true;
    l.secondary.as_mut().unwrap().ready = true;
    fill(&mut l);
    tick_mode(&mut l, AecFeedMode::Normal);
    assert!(l.using_system && !l.main_pull.aec_active());
    assert!(l.secondary_active);

    // "Hear myself" turns ON -> InAppOnly: primary switches to in-app tap while
    // draining the primary system loopback ring (without dropping the loopback).
    fill(&mut l);
    tick_mode(&mut l, AecFeedMode::InAppOnly);
    assert!(!l.using_system, "primary must leave system loopback during Hear myself");
    assert!(l.main_pull.aec_active(), "in-app OutputMix tap must re-enable");
    assert_eq!(l.loopback.as_ref().unwrap().cons.occupied_len(), 0, "system loopback drained so ring never stalls");
    assert_eq!(l.in_app_len(), 0, "in-app tap fed to AEC3");
    assert_eq!(l.chain.render_rates().0, OUTPUT_RATE);

    // "Hear myself" turns OFF -> Normal: seamlessly resumes system loopback.
    fill(&mut l);
    tick_mode(&mut l, AecFeedMode::Normal);
    assert!(l.using_system && !l.main_pull.aec_active());
    assert_eq!(l.chain.render_rates().0, 44_100);

    // Mic muted -> DrainOnly: all rings drained without feeding AEC3 or losing state.
    fill(&mut l);
    tick_mode(&mut l, AecFeedMode::DrainOnly);
    assert_eq!(l.loopback.as_ref().unwrap().cons.occupied_len(), 0, "primary loopback drained while muted");
    assert_eq!(l.secondary.as_ref().unwrap().cons.occupied_len(), 0, "secondary loopback drained while muted");
    assert_eq!(l.in_app_len(), 0, "in-app tap drained while muted");
    assert!(l.using_system, "DrainOnly preserves system-loopback routing state across mute");
}
