//! How late may echo cancellation's reference be? (audit 2, C-46's question.)
//!
//! A far-end signal plays; the microphone hears it `echo` ms later at −8 dB
//! (a room's path: the output's latency, the air, the input's latency); the
//! reference ring receives the far end `reference` ms after it was played (the
//! in-app tap at once, a system loopback after its own buffering). AEC3 (the
//! capture chain's, as the voice loop feeds it, no delay hint) is measured by
//! its echo-return-loss enhancement over the last 4 s of 10, for references
//! from 600 ms ahead of the echo to 160 ms behind it.
//!
//! Measured (2026-12-04): a reference from 0 to 400 ms ahead of the echo,
//! 63.5 to 64.9 dB; 600 ms ahead, 0.7 dB (past AEC3's delay range, without
//! the loop's delay hint); 5 ms behind, 5.8 dB; 10 ms, 5.0; 20 ms, 3.8; 40 ms,
//! 2.4; 80 ms and more, about 1. AEC3 cancels an echo whose reference came
//! first, by up to about half a second; a reference that comes even 5 ms
//! after the echo cancels nothing. A system loopback records the output
//! device's monitor, which carries what is sent to the device before the
//! device's own latency (a Bluetooth sink's hundreds of milliseconds are on
//! the echo's side), so it comes late only if its own buffering outlasts the
//! whole echo path; with a Bluetooth sink the danger is the other side: an
//! echo path past half a second.

use super::capture_chain::CaptureChain;
use super::codec::FRAME_SIZE;
use super::voice_test_support::*;
use ringbuf::{traits::{Producer, Split}, HeapRb};

fn power(x: &[i16]) -> f64 {
    x.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>() / x.len().max(1) as f64
}

/// ERLE (dB) with the echo `echo_ms` and the reference `reference_ms` after
/// the far end was played.
fn erle(echo_ms: usize, reference_ms: usize) -> f64 {
    const SECS: usize = 10;
    let len = SECS * 48_000;
    let far = speech(len, 1, -20.0, &|t| (t % 3.0) > 2.4);
    let room: Vec<f32> = white(len, 99).into_iter().map(|v| v * 1.0e-4).collect();
    let at = |x: &[f32], d: usize, n: usize| if n >= d { x[n - d] } else { 0.0 };
    let (e, r) = (echo_ms * 48, reference_ms * 48);
    let mic = to_i16(&(0..len).map(|n| 0.4 * at(&far, e, n) + room[n]).collect::<Vec<_>>());
    let reference: Vec<f32> = (0..len).map(|n| at(&far, r, n)).collect();
    let mut chain = CaptureChain::new(48_000);
    assert!(chain.set_aec(true));
    let (mut prod, mut cons) = HeapRb::<f32>::new(48_000).split();
    let mut out = Vec::with_capacity(len);
    for (k, frame) in mic.as_chunks::<FRAME_SIZE>().0.iter().enumerate() {
        prod.push_slice(&reference[k * FRAME_SIZE..(k + 1) * FRAME_SIZE]);
        chain.feed_render(&mut cons);
        let mut f = *frame;
        chain.process(&mut f);
        out.extend_from_slice(&f);
    }
    let tail = (SECS - 4) * 48_000..len;
    10.0 * (power(&mic[tail.clone()]).max(1e-9) / power(&out[tail]).max(1e-9)).log10()
}

#[test]
fn how_late_may_the_reference_be() {
    // (echo after the far end, reference after the far end), ms.
    let cases = [
        (600, 0),
        (400, 0),
        (200, 0),
        (40, 0),
        (40, 20),
        (40, 35),
        (40, 40),
        (40, 45),
        (40, 50),
        (40, 60),
        (40, 80),
        (40, 120),
        (40, 200),
    ];
    let mut table = Vec::new();
    for (echo, reference) in cases {
        let e = erle(echo, reference);
        let lead = echo as i64 - reference as i64;
        println!("echo {echo:3} ms, reference {reference:3} ms after the far end (the reference {}): ERLE {e:5.1} dB", if lead >= 0 { format!("{lead} ms ahead") } else { format!("{} ms late", -lead) });
        table.push((lead, e));
    }
    for &(lead, e) in &table {
        if (0..=400).contains(&lead) {
            assert!(e >= 20.0, "a reference {lead} ms ahead of the echo: ERLE {e:.1} dB");
        }
        if lead <= -5 {
            assert!(e < 10.0, "a reference {} ms behind the echo still cancelled it ({e:.1} dB): the description is wrong", -lead);
        }
        if lead >= 600 {
            assert!(e < 10.0, "a reference {lead} ms ahead still cancelled ({e:.1} dB): the description is wrong");
        }
    }
}

/// The self-test's case in the core (C-46): a short sound every 1.5 s (0.6 s
/// of speech-like bursts), its echo 150 ms later, and the loop's delay hint
/// moving every 2 s as the device pulls are re-read. AEC3 converges within
/// three bursts and holds (measured: 38 34 57 68 67 64 69 70 65 73 68 67 72 dB
/// per burst), the same to the sample with the hint moving or not: the hint
/// is not what made `voice-echo-room` lose the echo at 150 ms after a few
/// plays in two runs of three (there the echo goes through the sound server's
/// loopback module, whose delay drifts as it matches rates: not reproduced
/// here, not found).
#[test]
fn sparse_sounds_with_a_long_echo_converge_whatever_the_delay_hint_does() {
    const SECS: usize = 20;
    let len = SECS * 48_000;
    let s = speech(len, 3, -20.0, &|_| false);
    let far: Vec<f32> = (0..len).map(|n| if (n % 72_000) < 28_800 { s[n] } else { 0.0 }).collect();
    let room: Vec<f32> = white(len, 7).into_iter().map(|v| v * 1.0e-4).collect();
    let e = 150 * 48;
    let at = |x: &[f32], d: usize, n: usize| if n >= d { x[n - d] } else { 0.0 };
    let mic = to_i16(&(0..len).map(|n| 0.4 * at(&far, e, n) + room[n]).collect::<Vec<_>>());
    let run = |hints: &[(usize, i32)]| -> Vec<i16> {
        let mut chain = CaptureChain::new(48_000);
        assert!(chain.set_aec(true));
        let (mut prod, mut cons) = HeapRb::<f32>::new(48_000).split();
        let mut out = Vec::with_capacity(len);
        for (k, frame) in mic.as_chunks::<FRAME_SIZE>().0.iter().enumerate() {
            if let Some(&(_, h)) = hints.iter().find(|(at, _)| *at == k) {
                chain.set_aec_delay_ms(h);
            }
            prod.push_slice(&far[k * FRAME_SIZE..(k + 1) * FRAME_SIZE]);
            chain.feed_render(&mut cons);
            let mut f = *frame;
            chain.process(&mut f);
            out.extend_from_slice(&f);
        }
        out
    };
    let steady = run(&[]);
    let moving = run(&[(100, 31), (200, 47), (300, 33), (400, 52)]);
    assert!(steady == moving, "the delay hint changed what AEC3 did");
    let per_burst: Vec<f64> = (0..len / 72_000)
        .map(|b| {
            let r = b * 72_000 + e..(b * 72_000 + e + 28_800).min(len);
            10.0 * (power(&mic[r.clone()]).max(1e-9) / power(&steady[r]).max(1e-9)).log10()
        })
        .collect();
    println!("echo 150 ms, a burst every 1.5 s: ERLE per burst {:?}", per_burst.iter().map(|e| format!("{e:.0}")).collect::<Vec<_>>());
    assert!(per_burst[2..].iter().all(|e| *e >= 30.0), "AEC3 lost the echo after converging: {per_burst:.0?}");
}

/// Regression test: desktop VoIP AEC3 config must pass WebRTC validation and
/// preserve near-end vocal clarity (2–14 kHz) on headphones (zero echo) when
/// peer speech or loud broadband game/music audio plays, instead of creating
/// the -14 to -38 dB high-frequency cliff seen with default mobile settings.
#[test]
fn aec_preserves_near_end_voice_on_headphones() {
    let mut cfg = super::capture_chain::desktop_aec_config();
    assert!(
        aec3::api::config::EchoCanceller3Config::validate(&mut cfg),
        "desktop_aec_config must already satisfy EchoCanceller3Config::validate"
    );

    const SECS: usize = 6;
    let len = SECS * 48_000;
    let mut near = vec![0.0f32; len];
    for n in 0..len {
        let t = n as f64 / 48_000.0;
        let env = if (t % 0.45) < 0.32 { 1.0 } else { 0.05 };
        let mut s = 0.0f64;
        for &(freq, amp) in &[
            (180.0, 0.08),
            (720.0, 0.06),
            (2400.0, 0.04),
            (6000.0, 0.025),
            (10000.0, 0.02),
        ] {
            s += amp * (2.0 * std::f64::consts::PI * freq * t).sin();
        }
        near[n] = (s * env) as f32;
    }
    let far_speech = speech(len, 42, -18.0, &|_| false);
    let far_game: Vec<f32> = white(len, 123).into_iter().map(|v| v * 0.25).collect();

    let band_db = |sig: &[i16], ref_sig: &[i16], freq: f64| -> f64 {
        let goertzel = |x: &[i16]| -> f64 {
            let mut re = 0.0f64;
            let mut im = 0.0f64;
            for (i, &v) in x.iter().enumerate() {
                let ph = 2.0 * std::f64::consts::PI * freq * (i as f64) / 48_000.0;
                re += (v as f64) * ph.cos();
                im += (v as f64) * ph.sin();
            }
            (re * re + im * im).sqrt() / x.len() as f64
        };
        20.0 * (goertzel(sig).max(1e-9) / goertzel(ref_sig).max(1e-9)).log10()
    };

    let run = |render: &[f32]| -> Vec<i16> {
        let mic = to_i16(&near);
        let mut chain = CaptureChain::new(48_000);
        assert!(chain.set_aec(true));
        let (mut prod, mut cons) = HeapRb::<f32>::new(48_000).split();
        let mut out = Vec::with_capacity(len);
        for (k, frame) in mic.as_chunks::<FRAME_SIZE>().0.iter().enumerate() {
            prod.push_slice(&render[k * FRAME_SIZE..(k + 1) * FRAME_SIZE]);
            chain.feed_render(&mut cons);
            let mut f = *frame;
            chain.process(&mut f);
            out.extend_from_slice(&f);
        }
        out
    };

    let ref_i16 = to_i16(&near);
    let tail = 3 * 48_000..len;

    // 1. Headphones + peer speech (-18 dBFS): previously -14 to -18 dB at 2.4–10 kHz.
    let out_sp = run(&far_speech);
    for freq in [720.0, 2400.0, 6000.0, 10000.0] {
        let db = band_db(&out_sp[tail.clone()], &ref_i16[tail.clone()], freq);
        assert!(
            db > -7.0,
            "headphones + far speech attenuated {freq} Hz too aggressively: {db:+.1} dB"
        );
    }

    // 2. Headphones + loud broadband game/music (-14 dBFS): previously -26 to -38 dB.
    let out_gm = run(&far_game);
    for freq in [720.0, 2400.0, 6000.0] {
        let db = band_db(&out_gm[tail.clone()], &ref_i16[tail.clone()], freq);
        assert!(
            db > -3.0,
            "headphones + loud game attenuated {freq} Hz too aggressively: {db:+.1} dB"
        );
    }
    let db_10k = band_db(&out_gm[tail.clone()], &ref_i16[tail], 10000.0);
    assert!(
        db_10k > -8.0,
        "headphones + loud game attenuated 10 kHz vocal air too aggressively: {db_10k:+.1} dB"
    );
}
