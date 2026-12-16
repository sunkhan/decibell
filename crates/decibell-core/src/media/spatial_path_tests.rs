//! 2D spatial audio, sample-exact (audit 2, C-27).
//!
//! `RefSpatial` below is the reference: written from `docs/FEATURES.md` 7.13
//! and `spatial.rs`'s own description of each cue (the per-ear delay of up
//! to 0.65 ms by linear interpolation, the far-ear head shadow, the behind-
//! you pinna shelf, the equal-power level difference with its crossfeed
//! floor, the distance rolloff, the ~26 ms glide), with its own structure:
//! the whole input history instead of a 48-sample circular buffer, the ears
//! named instead of computed from the pan's sign at each step. Same float
//! operations in the same order as the description writes them, so the
//! product must match it bit for bit (0 ULP).
//!
//! Then the cues the description promises, measured on the reference (an
//! impulse's interaural delay, the gain at the stage's edge, the glide's
//! time constant), and the receive path with spatial audio on (a mono and a
//! Studio sender, positions moved during speech) against the reference
//! applied to libopus's decode, up to the mix.

use super::codec::FRAME_SIZE;
use super::frame_crypto::{EpochKeys, KeyRing, SharedKeyRing};
use super::spatial::PeerSpatializer;
use super::voice_test_support::*;
use std::f32::consts::{FRAC_1_SQRT_2, FRAC_PI_4};
use std::sync::Arc;

/// Interaural delay at full pan: 0.65 ms at 48 kHz.
const MAX_ITD: f32 = 0.00065 * 48_000.0;
// Never more than 0.65 ms between the ears.
const _: () = assert!(MAX_ITD * 1_000.0 / 48_000.0 <= 0.65 + 1e-6);
/// The glide: each sample moves 1/1250 of the way (26 ms at 48 kHz).
const GLIDE: f32 = 1.0 / 1250.0;
const ILD_FLOOR: f32 = 0.14;

struct RefSpatial {
    /// Everything that came in, per ear (the delay reads back into it).
    hist: [Vec<f32>; 2],
    at: Option<(f32, f32)>,
    shadow: [f32; 2],
    rear: [f32; 2],
}

impl RefSpatial {
    fn new() -> Self {
        RefSpatial { hist: [Vec::new(), Vec::new()], at: None, shadow: [0.0; 2], rear: [0.0; 2] }
    }

    /// The input `d` samples ago (a fraction between two by linear
    /// interpolation); silence before the first.
    fn delayed(&self, ear: usize, d: f32) -> f32 {
        let h = &self.hist[ear];
        let now = h.len() - 1;
        let whole = d.floor() as usize;
        let frac = d - whole as f32;
        let at = |k: usize| if k <= now { h[now - k] } else { 0.0 };
        let (a, b) = (at(whole), at(whole + 1));
        a + (b - a) * frac
    }

    fn step(&mut self, in_l: f32, in_r: f32, target: [f32; 2]) -> (f32, f32) {
        // Positions outside the unit disc are moved onto its edge.
        let (mut tx, mut ty) = (target[0], target[1]);
        let reach = tx.hypot(ty);
        if reach > 1.0 {
            tx /= reach;
            ty /= reach;
        }
        // The glide (the first sample starts where it is aimed).
        let (x, y) = match self.at {
            None => (tx, ty),
            Some((x, y)) => (x + (tx - x) * GLIDE, y + (ty - y) * GLIDE),
        };
        self.at = Some((x, y));
        let dist = x.hypot(y).min(1.0);
        let dist_gain = 1.0 / (1.0 + 1.15 * dist * dist);
        let pan = (x / (dist + 0.14)).clamp(-1.0, 1.0);
        self.hist[0].push(in_l);
        self.hist[1].push(in_r);
        // The far ear: the left one when the source is to the right (or
        // straight ahead), else the right one.
        let (far, near) = if pan >= 0.0 { (0, 1) } else { (1, 0) };
        let mut ear = [0.0f32; 2];
        ear[far] = self.delayed(far, (pan.abs() * MAX_ITD).clamp(0.0, 46.0));
        ear[near] = if near == 0 { in_l } else { in_r };
        // Head shadow: a one-pole low-pass, closing on the far ear with the
        // pan; the near ear nearly open.
        let mut a = [0.0f32; 2];
        a[far] = 0.92 - pan.abs() * 0.68;
        a[near] = 0.95;
        for e in 0..2 {
            self.shadow[e] += a[e] * (ear[e] - self.shadow[e]);
        }
        // Behind the listener: a gentle treble shelf and 10 % quieter at most.
        let back = (-y).clamp(0.0, 1.0);
        let mut shaped = [0.0f32; 2];
        for e in 0..2 {
            self.rear[e] += 0.36 * (self.shadow[e] - self.rear[e]);
            shaped[e] = self.shadow[e] + (self.rear[e] - self.shadow[e]) * (0.55 * back);
        }
        let rear_gain = 1.0 - 0.10 * back;
        // Equal-power levels with a crossfeed floor, unity at the centre.
        let theta = (pan + 1.0) * FRAC_PI_4;
        let norm = 1.0 / (FRAC_1_SQRT_2 * (1.0 - ILD_FLOOR) + ILD_FLOOR);
        let ild_l = (theta.cos() * (1.0 - ILD_FLOOR) + ILD_FLOOR) * norm;
        let ild_r = (theta.sin() * (1.0 - ILD_FLOOR) + ILD_FLOOR) * norm;
        let g = dist_gain * rear_gain;
        (shaped[0] * ild_l * g, shaped[1] * ild_r * g)
    }
}

fn mono_signal(frames: usize, seed: u32) -> Vec<f32> {
    (0..frames * FRAME_SIZE).map(|n| rich(n, seed) as f32 / 32768.0).collect()
}

/// Positions named in the brief: the listener's own spot, the default arc's
/// single place, hard left / right, behind, near, the stage's edge, and one
/// outside the disc (clamped).
const PLACES: [(&str, [f32; 2]); 9] = [
    ("centre", [0.0, 0.0]),
    ("ahead", [0.0, 0.52]),
    ("hard left", [-1.0, 0.0]),
    ("hard right", [1.0, 0.0]),
    ("behind", [0.0, -0.8]),
    ("behind left", [-0.5, -0.5]),
    ("near", [0.08, 0.05]),
    ("far", [0.0, 1.0]),
    ("outside", [3.0, -4.0]),
];

#[test]
fn spatializer_matches_the_reference_sample_for_sample() {
    let mono = mono_signal(30, 1);
    let other = mono_signal(30, 2);
    for (name, at) in PLACES {
        // Mono in, stereo out: frame by frame, the state carried over.
        let mut sp = PeerSpatializer::new();
        let mut rf = RefSpatial::new();
        for (fi, frame) in mono.as_chunks::<FRAME_SIZE>().0.iter().enumerate() {
            let mut out = [0.0f32; 2 * FRAME_SIZE];
            sp.process_mono_to_stereo(frame, at, &mut out);
            for (i, (&s, pair)) in frame.iter().zip(out.as_chunks::<2>().0.iter()).enumerate() {
                let want = rf.step(s, s, at);
                assert_eq!((pair[0], pair[1]), want, "{name}: mono frame {fi} sample {i}");
            }
        }
        // Stereo in place folded to mono (a Studio sender placed with the
        // setting off, a6), different material per channel.
        let mut sp = PeerSpatializer::new();
        let mut rf = RefSpatial::new();
        for (fi, (l, r)) in mono.as_chunks::<FRAME_SIZE>().0.iter().zip(other.as_chunks::<FRAME_SIZE>().0.iter()).enumerate() {
            let mut buf: Vec<f32> = l.iter().zip(r).flat_map(|(&a, &b)| [a, b]).collect();
            sp.process_stereo_folded_in_place(&mut buf, at);
            for (i, pair) in buf.as_chunks::<2>().0.iter().enumerate() {
                let m = (l[i] + r[i]) * 0.5;
                let want = rf.step(m, m, at);
                assert_eq!((pair[0], pair[1]), want, "{name}: stereo frame {fi} sample {i}");
            }
        }
    }
}

/// A move during speech: hard left to hard right to behind, one frame apart
/// and mid-glide, then `reset` (spatial audio switched off and on) and a
/// fresh start where the new position is taken at once.
#[test]
fn a_move_glides_like_the_reference_and_reset_starts_over() {
    let x = mono_signal(40, 3);
    let mut sp = PeerSpatializer::new();
    let mut rf = RefSpatial::new();
    let at = |f: usize| match f {
        0..=9 => [-1.0, 0.0],
        10 => [1.0, 0.0],
        11..=24 => [0.0, -0.8],
        _ => [0.6, 0.6],
    };
    for (fi, frame) in x.as_chunks::<FRAME_SIZE>().0.iter().enumerate() {
        if fi == 30 {
            sp.reset();
            rf = RefSpatial::new();
        }
        let mut out = [0.0f32; 2 * FRAME_SIZE];
        sp.process_mono_to_stereo(frame, at(fi), &mut out);
        for (i, pair) in out.as_chunks::<2>().0.iter().enumerate() {
            assert_eq!((pair[0], pair[1]), rf.step(frame[i], frame[i], at(fi)), "frame {fi} sample {i}");
        }
    }
}

/// What the description promises, measured on the reference (which the
/// product matches exactly): the interaural delay of an impulse, about
/// 0.465 at the stage's edge, unity at the centre, the 26 ms glide.
#[test]
fn the_reference_has_the_described_cues() {
    // An impulse from hard left: the left ear hears it at once, the right
    // one 27.4 samples later (0.57 ms: pan 1 / 1.14 of the full 0.65 ms),
    // through linear interpolation (samples 27 and 28) and the head shadow.
    let mut rf = RefSpatial::new();
    let mut l = Vec::new();
    let mut r = Vec::new();
    for n in 0..200 {
        let x = if n == 50 { 1.0 } else { 0.0 };
        let (a, b) = rf.step(x, x, [-1.0, 0.0]);
        l.push(a);
        r.push(b);
    }
    let first = |v: &[f32]| v.iter().position(|s| s.abs() > 1e-9).unwrap();
    assert_eq!(first(&l), 50);
    let itd = (1.0f32 / 1.14) * MAX_ITD;
    assert!((27.0..28.0).contains(&itd));
    assert_eq!(first(&r), 50 + itd as usize, "the right ear starts {itd:.2} samples late");

    // Steady levels of a 1 kHz tone at the centre, ahead and at the edge.
    let level = |at: [f32; 2]| -> (f64, f64) {
        let mut rf = RefSpatial::new();
        let (mut sl, mut sr) = (0.0f64, 0.0f64);
        for n in 0..48_000 {
            let x = (2.0 * std::f32::consts::PI * 1_000.0 * n as f32 / 48_000.0).sin();
            let (a, b) = rf.step(x, x, at);
            if n >= 24_000 {
                sl += (a as f64).powi(2);
                sr += (b as f64).powi(2);
            }
        }
        ((sl / 24_000.0 * 2.0).sqrt(), (sr / 24_000.0 * 2.0).sqrt())
    };
    let (cl, cr) = level([0.0, 0.0]);
    assert!((cl - 1.0).abs() < 0.01 && (cr - 1.0).abs() < 0.01, "unity at the centre: {cl:.4} {cr:.4}");
    let (el, er) = level([0.0, 1.0]);
    assert!((el - 1.0 / 2.15).abs() < 0.01 && (er - 1.0 / 2.15).abs() < 0.01, "about 0.465 at the edge: {el:.4} {er:.4}");
    let (hl, hr) = level([-1.0, 0.0]);
    assert!(hl > 3.0 * hr, "hard left: {hl:.3} vs {hr:.3}");

    // The glide: a move from hard left to hard right is 63 % done after
    // 1,250 samples (26 ms), 95 % after three time constants.
    let mut rf = RefSpatial::new();
    rf.step(0.0, 0.0, [-1.0, 0.0]);
    let mut xs = Vec::new();
    for _ in 0..3_750 {
        rf.step(0.0, 0.0, [1.0, 0.0]);
        xs.push(rf.at.unwrap().0);
    }
    let done = |k: usize| (xs[k - 1] + 1.0) / 2.0;
    assert!((done(1_250) - 0.632).abs() < 0.002, "{}", done(1_250));
    assert!((done(3_750) - 0.950).abs() < 0.002, "{}", done(3_750));
}

const MONO_PEER: &str = "201";
const STUDIO_PEER: &str = "202";
const ME: &str = "9";

/// Where each peer is at each 20 ms step (None: no saved position, the
/// default place ahead).
fn place(peer: &str, step: usize) -> Option<[f32; 2]> {
    match (peer, step) {
        (MONO_PEER, 0..=14) => Some([-1.0, 0.0]),
        (MONO_PEER, 15..=24) => Some([0.0, -0.8]),
        (MONO_PEER, _) => Some([0.0, 1.0]),
        (_, 0..=19) => None,
        (_, 20..=29) => Some([1.0, 0.0]),
        _ => Some([0.08, 0.05]),
    }
}

fn spatial_run(sealed: bool, ignore_studio: bool) {
    let what = format!("{}, ignore_studio={ignore_studio}", if sealed { "sealed" } else { "plain" });
    const VOICE_FRAMES: usize = 40;
    let mono = encode_talkspurt(false, VOICE_FRAMES, |n| (rich(n, 7), 0));
    let studio = encode_talkspurt(true, VOICE_FRAMES, |n| (rich(n, 8), rich(n + 4_321, 9) / 2));
    let keys = EpochKeys::derive(5, &[0x77; 32], &[MONO_PEER.into(), STUDIO_PEER.into(), ME.into()]);
    let ring_of = |who: &str| sealed.then(|| KeyRing::empty(who).rotated(keys.clone()));
    let (mono_ring, studio_ring) = (ring_of(MONO_PEER), ring_of(STUDIO_PEER));
    let listener_ring: Option<SharedKeyRing> =
        sealed.then(|| Arc::new(arc_swap::ArcSwap::from_pointee(KeyRing::empty(ME).rotated(keys.clone()))));
    let mut listener = Listener::new(listener_ring, ME);
    listener.spatial = true;
    listener.spatial_ignore_studio = ignore_studio;
    listener.user_volumes.insert(MONO_PEER.into(), 1.1);
    listener.user_volumes.insert(STUDIO_PEER.into(), 0.9);
    // The Studio peer starts two frames after the mono one.
    for step in 0..VOICE_FRAMES + 30 {
        for peer in [MONO_PEER, STUDIO_PEER] {
            match place(peer, step) {
                Some(p) => listener.positions.insert(peer.into(), p),
                None => listener.positions.remove(peer),
            };
        }
        let mut dgrams = Vec::new();
        if let Some(s) = mono.get(step) {
            dgrams.push(voice_datagram(mono_ring.as_ref(), MONO_PEER, step as u16, s));
        }
        if let Some(s) = step.checked_sub(2).and_then(|k| studio.get(k)) {
            dgrams.push(voice_datagram(studio_ring.as_ref(), STUDIO_PEER, (step - 2) as u16, s));
        }
        listener.step(dgrams);
    }

    for (peer, sent, stereo, gain) in [(MONO_PEER, &mono, false, 1.1f32), (STUDIO_PEER, &studio, true, 0.9)] {
        let targets = &listener.decoded_at[peer];
        assert_eq!(targets.len(), sent.len(), "{what} {peer}: every frame decoded once");
        let want = if stereo && ignore_studio {
            ring_ref(sent, true, gain)
        } else {
            let mut dec = if stereo { LibOpus::stereo() } else { LibOpus::mono() };
            let mut lim = super::audio_device::PeakLimiter::new(48_000);
            let ch = if stereo { 2 } else { 1 };
            let mut rf = RefSpatial::new();
            let mut want = Vec::new();
            for (j, frame) in shaped_frames(sent, &mut dec).iter().enumerate() {
                let f = gained(frame, gain, ch, j == 0);
                for s in f.chunks_exact(ch) {
                    let (l, r) = if stereo {
                        let m = (s[0] + s[1]) * 0.5;
                        rf.step(m, m, targets[j])
                    } else {
                        rf.step(s[0], s[0], targets[j])
                    };
                    want.push(lim.process_stereo(l, r));
                }
            }
            want
        };
        let (_, played) = listener.played_run(peer);
        assert_frames_eq(&format!("{what}: {peer} with spatial audio"), &played, &want);
        // Positions really changed under the speech.
        let distinct: std::collections::HashSet<[u32; 2]> =
            targets.iter().map(|t| [t[0].to_bits(), t[1].to_bits()]).collect();
        assert!(distinct.len() >= 3, "{peer}: {distinct:?}");
    }
    assert_eq!(listener.pull.short_pulls(), 0);
}

#[test]
fn receive_path_with_spatial_audio_is_sample_exact() {
    for sealed in [false, true] {
        for ignore_studio in [false, true] {
            spatial_run(sealed, ignore_studio);
        }
    }
}
