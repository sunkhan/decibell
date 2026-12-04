//! Automatic input sensitivity with the real detector (audit 2, C-12): the
//! capture chain at the defaults a new profile has (echo cancellation on,
//! noise suppression Standard, gain control on; and Enhanced) feeding its
//! speech probability and the processed level to the real `TxGate`, frame by
//! frame as `run_audio_pipeline` does. Synthetic speech (a glottal pulse
//! train through moving formants; the repository has no speech fixture)
//! must open the gate within a bounded time; keyboard clicks, a fan's steady
//! noise and a slammed door must not open it at all. With noise suppression
//! off there is no speech probability and the gate falls back to an adaptive
//! level threshold (C-13, a question for the owner): what it does is measured
//! and printed, and only the floor's not creeping into speech is asserted.

use super::capture_chain::{rms_db, CaptureChain, TxGate};
use super::codec::FRAME_SIZE;
use super::voice_gate::Gate as VoiceGate;
use super::voice_test_support::*;

const FS: usize = 48_000;
/// Two seconds of a quiet room (−80 dBFS) before anything happens.
const SETTLE: usize = 2 * FS;

fn room(len: usize, seed: u32) -> Vec<f32> {
    white(len, seed).into_iter().map(|v| v * 1.7e-4).collect()
}

/// Typing: 2.5 ms clicks (a noise burst and a 2.4 kHz knock, both decaying)
/// at `peak` (full scale 1), 110–260 ms apart.
fn keyboard(len: usize, peak: f32) -> Vec<f32> {
    let noise = white(len, 7);
    let mut out = vec![0.0f32; len];
    let mut at = 0usize;
    let mut k = 0u32;
    while at < len {
        for i in 0..(FS / 400).min(len - at) {
            let t = i as f32 / FS as f32;
            let env = (-t / 0.000_6).exp();
            out[at + i] = peak * env * (0.7 * noise[at + i] + 0.3 * (2.0 * std::f32::consts::PI * 2_400.0 * t).sin());
        }
        k = k.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        at += FS * (110 + (k >> 16) as usize % 150) / 1_000;
    }
    out
}

/// Loud typing: −12 dBFS peaks (a keyboard close to a desk microphone).
const LOUD_KEYS: f32 = 0.25;
/// Typing further off: −24 dBFS peaks.
const QUIET_KEYS: f32 = 0.06;

/// A fan: steady white noise at −40 dBFS rms.
fn fan(len: usize) -> Vec<f32> {
    white(len, 8).into_iter().map(|v| v * 0.0173).collect()
}

/// A door slammed: a low thump (50 / 85 / 130 Hz, decaying over 120 ms) at
/// −6 dBFS, a crack (a noise burst over 20 ms) and a rattle, every 1.5 s.
fn door(len: usize) -> Vec<f32> {
    let noise = white(len, 9);
    let tau = 2.0 * std::f32::consts::PI;
    (0..len)
        .map(|n| {
            let t = (n % (3 * FS / 2)) as f32 / FS as f32;
            let thump = 0.5 * (-t / 0.12).exp() * ((tau * 50.0 * t).sin() + 0.6 * (tau * 85.0 * t).sin() + 0.4 * (tau * 130.0 * t).sin()) / 2.0;
            let crack = 0.4 * (-t / 0.02).exp() * noise[n];
            let rattle = 0.05 * (-t / 0.3).exp() * noise[n] * (tau * 31.0 * t).sin().abs();
            thump + crack + rattle
        })
        .collect()
}

/// The chain and gate over `x` (48 kHz); per 20 ms frame: transmitted?, the
/// speech probability, and the gate's open threshold.
fn gate_run(ns_level: u8, x: &[f32]) -> Vec<(bool, Option<f32>, f32)> {
    let mut chain = CaptureChain::new(48_000);
    chain.set_aec(true);
    chain.set_ns_level(ns_level);
    chain.set_agc(true);
    let mut gate = TxGate::new();
    let pcm = to_i16(x);
    pcm.as_chunks::<FRAME_SIZE>().0.iter()
        .map(|f| {
            let mut frame = [0i16; FRAME_SIZE];
            frame.copy_from_slice(f);
            // As the loop does: process (nothing in the echo reference: no
            // one else is talking), then gate on the processed frame.
            chain.process(&mut frame);
            let vad = chain.last_vad_prob();
            let level = rms_db(&frame);
            let tx = gate.step_with_vad(&mut frame, level, -50.0, true, vad, false, VoiceGate::Vad);
            (tx.transmit_voice, vad, gate.auto_open_threshold_db())
        })
        .collect()
}

/// `SETTLE` of room, then `event` mixed over more room.
fn scene(event: &[f32]) -> Vec<f32> {
    let len = SETTLE + event.len();
    let r = room(len, 3);
    (0..len).map(|n| r[n] + if n >= SETTLE { event[n - SETTLE] } else { 0.0 }).collect()
}

const STANDARD: (u8, &str) = (1, "Standard (RNNoise)");
const ENHANCED: (u8, &str) = (3, "Enhanced (DeepFilterNet3)");

#[test]
fn speech_opens_the_gate_within_200_ms() {
    let secs = 6 * FS;
    let talk = speech(secs, 4, -24.0, &|t| (t % 2.0) > 1.5);
    let onsets: Vec<usize> = (0..3).map(|i| (SETTLE + i * 2 * FS) / FRAME_SIZE).collect();
    for (level, name) in [STANDARD, ENHANCED] {
        let frames = gate_run(level, &scene(&talk));
        assert!(frames[..SETTLE / FRAME_SIZE].iter().all(|f| !f.0), "{name}: the room alone never opens it");
        let mut waits = Vec::new();
        for &on in &onsets {
            let wait = frames[on..].iter().position(|f| f.0).expect("speech opened the gate");
            waits.push(wait * 20);
        }
        // During the talking (1.5 s of every 2 s), the frames go out.
        let talking: Vec<bool> = (0..3)
            .flat_map(|i| onsets[i] + 10..onsets[i] + 70)
            .map(|k| frames[k].0)
            .collect();
        let sent = talking.iter().filter(|s| **s).count() * 100 / talking.len();
        let vad_speech: f32 = (onsets[1] + 10..onsets[1] + 70).filter_map(|k| frames[k].1).sum::<f32>() / 60.0;
        println!("{name}: speech opens the gate {waits:?} ms after each talkspurt begins; {sent} % of its frames sent; mean speech probability {vad_speech:.2}");
        assert!(waits.iter().all(|&w| w <= 200), "{name}: opens within 200 ms: {waits:?}");
        assert!(sent >= 90, "{name}: {sent} % of the talking sent");
    }
}

/// What must stay out, and what each suppressor's detector made of it.
fn stays_out(level: u8, name: &str, what: &str, event: &[f32]) -> usize {
    let frames = gate_run(level, &scene(event));
    let opened = frames.iter().filter(|f| f.0).count();
    let vad_max = frames[SETTLE / FRAME_SIZE..].iter().filter_map(|f| f.1).fold(0.0f32, f32::max);
    let level_db = level_db(&to_i16(event));
    println!("{name}: {what} ({level_db:.1} dBFS rms): {opened} of {} frames sent, highest speech probability {vad_max:.2}", event.len() / FRAME_SIZE);
    opened
}

#[test]
fn a_fan_quiet_typing_and_with_enhanced_any_of_them_never_open_it() {
    let secs = 6 * FS;
    let mut sent = Vec::new();
    for (level, name) in [STANDARD, ENHANCED] {
        sent.push((name, "fan", stays_out(level, name, "a fan", &fan(secs))));
        sent.push((name, "quiet typing", stays_out(level, name, "typing at -24 dBFS peaks", &keyboard(secs, QUIET_KEYS))));
    }
    sent.push((ENHANCED.1, "door", stays_out(ENHANCED.0, ENHANCED.1, "a slammed door", &door(secs))));
    sent.push((ENHANCED.1, "loud typing", stays_out(ENHANCED.0, ENHANCED.1, "typing at -12 dBFS peaks", &keyboard(secs, LOUD_KEYS))));
    for (name, what, n) in sent {
        assert_eq!(n, 0, "{name}: {what} opened the gate");
    }
}

/// Measured: RNNoise rates a door's slam and loud clicks as speech now and
/// then (up to 0.99 and 0.90), one such frame opens the gate (probability
/// ≥ 0.6 at any level above −56 dBFS) and what follows holds it open (≥ 0.35
/// and above −60 dBFS refreshes the 200 ms hangover). FEATURES 7.5 says
/// clicks and bumps stay out; with Enhanced they do.
#[test]
#[ignore = "audit 2 finding (C-12): with Standard noise suppression (the default) a slammed door and loud typing open automatic sensitivity: 56 and 179 of 300 frames sent; Enhanced keeps both out"]
fn a_door_and_loud_typing_never_open_it_with_standard_noise_suppression() {
    let secs = 6 * FS;
    let door = stays_out(STANDARD.0, STANDARD.1, "a slammed door", &door(secs));
    let keys = stays_out(STANDARD.0, STANDARD.1, "typing at -12 dBFS peaks", &keyboard(secs, LOUD_KEYS));
    assert_eq!((door, keys), (0, 0));
}

/// Noise suppression off: no speech probability, an adaptive level
/// threshold (the room's floor + 12 dB, kept within −50 … −24 dB). Asserted:
/// talking in a quiet room for 30 s, the floor stays near the room and every
/// talkspurt still opens the gate. Measured for C-13 (printed): what clicks,
/// a fan and a door do, and where the threshold goes with talking over a fan.
#[test]
fn without_noise_suppression_the_floor_stays_below_speech() {
    let secs = 30 * FS;
    let talk = speech(secs, 5, -24.0, &|t| (t % 2.0) > 1.5);
    let frames = gate_run(0, &scene(&talk));
    let thresholds: Vec<f32> = frames.iter().map(|f| f.2).collect();
    let top = thresholds.iter().copied().fold(f32::MIN, f32::max);
    let last = *thresholds.last().unwrap();
    let opened_every = (0..15).all(|i| {
        let on = (SETTLE + i * 2 * FS) / FRAME_SIZE;
        frames[on..on + 10].iter().any(|f| f.0)
    });
    println!("NS off, 30 s of talking at -24 dBFS in a -80 dBFS room: open threshold at most {top:.1} dB (last {last:.1}); every talkspurt opened it: {opened_every}");
    assert!(frames.iter().all(|f| f.1.is_none()), "no speech probability without noise suppression");
    assert!(top <= -40.0, "the floor stays well below speech: threshold reached {top:.1} dB");
    assert!(opened_every);

    // C-13, measured only (a question for the owner, not changed here).
    let six = 6 * FS;
    for (what, event) in [("loud typing", keyboard(six, LOUD_KEYS)), ("quiet typing", keyboard(six, QUIET_KEYS)), ("fan", fan(six)), ("door", door(six))] {
        let frames = gate_run(0, &scene(&event));
        let opened = frames.iter().filter(|f| f.0).count();
        let event_frames = six / FRAME_SIZE;
        println!("NS off, {what}: {opened} of {event_frames} frames sent");
    }
    let over_fan: Vec<f32> = {
        let f = fan(secs);
        talk.iter().zip(&f).map(|(a, b)| a + b).collect()
    };
    let frames = gate_run(0, &scene(&over_fan));
    let th: Vec<f32> = frames.iter().map(|f| f.2).collect();
    let sent = frames.iter().filter(|f| f.0).count() * 100 / frames.len();
    println!(
        "NS off, talking at -24 dBFS over a -40 dBFS fan: open threshold {:.1} dB after 2 s, {:.1} dB at the end; {sent} % of all frames sent",
        th[SETTLE / FRAME_SIZE + 100],
        th[th.len() - 1]
    );
}
