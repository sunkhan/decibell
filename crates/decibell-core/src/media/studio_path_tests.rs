//! Music / Studio Mode end to end, sample-exact (audit 2, C-20).
//!
//! Sender: stereo capture frames (different material on each channel) into
//! the capture ring → `StereoCaptureChain` (pull, frames, `process_raw` at
//! input gain 1.0 and 1.5) → `StereoTxGate` (closed, opening with its
//! pre-roll, the hangover, the three closing frames) → `StereoOpusEncoder::
//! new_studio` → a `FLAG_STEREO` voice packet, plain and sealed (the frame
//! crypto pair), composed as `run_audio_pipeline`'s Studio branch composes
//! them (that branch is inline in the loop, so the test strings the same
//! calls together).
//!
//! Receiver: `on_voice_datagram` → the stereo decoder → `drain_peer_voice`'s
//! stereo branch → `push_stereo_voice_frame` → the peer's ring → `OutputMix`,
//! with a mono sender talking beside it.
//!
//! References, computed here without the code under test: the frames that
//! must reach the encoder (from the material and the gate's documented
//! edges), and what each ring must play: libopus's own decode of the very
//! packets sent, shaped by the receive path's documented rules (the
//! talkspurt's first frame faded in, its last voice frame faded out, the
//! flagged tail silent), the per-user gain, the limiter, i16. Every sample
//! is compared for equality; the mix is checked frame by frame inside
//! `Listener` (the rings' sum through the limiter).

use super::capture_chain::{rms_db, StereoCaptureChain, StereoTxGate};
use super::codec::{OpusEncoder, StereoOpusEncoder, FRAME_SIZE, MAX_OPUS_FRAME_SIZE, STEREO_FRAME_SAMPLES};
use super::frame_crypto::{AudioSealer, EpochKeys, KeyRing, Kind, SharedKeyRing, PACKET_TYPE_AUDIO_SEALED};
use super::packet::UdpAudioPacket;
use super::pipeline::{FLAG_SILENCE, FLAG_STEREO};
use super::voice_gate::Gate as VoiceGate;
use super::voice_test_support::*;
use ringbuf::{traits::{Producer, Split}, HeapRb};
use std::sync::Arc;

const STUDIO: &str = "101";
const MONO: &str = "102";
const ME: &str = "9";
const THRESHOLD_DB: f32 = -50.0;

/// Frames of the capture: quiet until `OPEN`, music until `QUIET`, quiet after.
const OPEN: usize = 6;
const QUIET: usize = 46;
const CAPTURED: usize = QUIET + 30;

/// One stereo sample pair of the material at sample index `n`: a chord on the
/// left (220 + 440 Hz), a 1 kHz tone and a slow tremolo on the right, so a
/// swap, a fold to mono or a shifted channel shows. `loud` picks the level:
/// the music (peaks at 0.63 left, 0.30 right) or a −80 dBFS room.
fn material(n: usize, loud: bool) -> (i16, i16) {
    let t = n as f64 / 48_000.0;
    let tau = 2.0 * std::f64::consts::PI;
    let (gl, gr) = if loud { (0.48, 0.30) } else { (0.000_15, 0.000_1) };
    let l = gl * ((tau * 220.0 * t).sin() + 0.45 * (tau * 440.0 * t + 0.3).sin());
    let r = gr * (tau * 1_000.0 * t).sin() * (0.75 + 0.25 * (tau * 3.0 * t).sin());
    ((l * 32767.0) as i16, (r * 32767.0) as i16)
}

fn captured_frame(f: usize) -> [i16; STEREO_FRAME_SAMPLES] {
    let loud = (OPEN..QUIET).contains(&f);
    let mut out = [0i16; STEREO_FRAME_SAMPLES];
    for (i, pair) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let (l, r) = material(f * FRAME_SIZE + i, loud);
        pair[0] = l;
        pair[1] = r;
    }
    out
}

/// `process_raw` from its description: unity gain leaves the frame alone;
/// otherwise each sample × gain (scaled by 1 / 32768), the capture limiter,
/// back to i16 at 32767.
fn processed_ref(frame: &[i16; STEREO_FRAME_SAMPLES], gain: f32) -> [i16; STEREO_FRAME_SAMPLES] {
    if gain == 1.0 {
        return *frame;
    }
    let mut out = *frame;
    for s in out.iter_mut() {
        *s = (soft_input_limit_ref((*s as f32 / 32768.0) * gain) * 32767.0).clamp(-32768.0, 32767.0) as i16;
    }
    out
}

/// What must reach the encoder, with its flags: nothing while quiet; at
/// `OPEN` the frame before it (the pre-roll, faded in over its first 10 ms:
/// × i / 480 per pair) and then `OPEN`; every frame of the music; ten more
/// quiet frames (the 200 ms hangover) as voice; then three frames faded out
/// over 60 ms (frame t of three from 1 − t/3 to 1 − (t+1)/3, linear per
/// pair), flagged silence; nothing after.
fn encoder_input_ref(gain: f32) -> Vec<([i16; STEREO_FRAME_SAMPLES], u8)> {
    let p = |f: usize| processed_ref(&captured_frame(f), gain);
    let mut out = Vec::new();
    let mut pre = p(OPEN - 1);
    for (i, pair) in pre.as_chunks_mut::<2>().0.iter_mut().take(480).enumerate() {
        let g = i as f32 / 480.0;
        pair[0] = (pair[0] as f32 * g) as i16;
        pair[1] = (pair[1] as f32 * g) as i16;
    }
    out.push((pre, FLAG_STEREO));
    for f in OPEN..QUIET + 10 {
        out.push((p(f), FLAG_STEREO));
    }
    for t in 0..3 {
        let mut fr = p(QUIET + 10 + t);
        let (g0, g1) = (1.0 - t as f32 / 3.0, 1.0 - (t + 1) as f32 / 3.0);
        for (i, pair) in fr.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let g = g0 + (g1 - g0) * (i as f32 / FRAME_SIZE as f32);
            pair[0] = (pair[0] as f32 * g) as i16;
            pair[1] = (pair[1] as f32 * g) as i16;
        }
        out.push((fr, FLAG_STEREO | FLAG_SILENCE));
    }
    out
}

fn keys() -> EpochKeys {
    EpochKeys::derive(3, &[0x5e; 32], &[STUDIO.to_string(), MONO.to_string(), ME.to_string()])
}

/// A voice datagram as the pipeline's `make_audio_packet` builds it: sealed
/// under `ring` (a channel session) or plain (a call).
fn datagram(ring: Option<&KeyRing>, from: &str, seq: u16, flagged: &[u8]) -> Vec<u8> {
    match ring {
        Some(r) => {
            let sealed = AudioSealer::new(Kind::Voice).seal(r, seq, flagged).unwrap();
            UdpAudioPacket::new_typed(PACKET_TYPE_AUDIO_SEALED, from, seq, &sealed).unwrap().to_bytes()
        }
        None => UdpAudioPacket::new_audio(from, seq, flagged).unwrap().to_bytes(),
    }
}

/// The Studio sender: the capture ring and the three stages, as the
/// pipeline's Studio branch strings them together.
struct StudioSender {
    prod: ringbuf::HeapProd<i16>,
    cons: ringbuf::HeapCons<i16>,
    chain: StereoCaptureChain,
    gate: StereoTxGate,
    enc: StereoOpusEncoder,
    seq: u16,
    ring: Option<KeyRing>,
    /// Every frame handed to the encoder, with its flags.
    encoded_in: Vec<([i16; STEREO_FRAME_SAMPLES], u8)>,
    sent: Vec<Sent>,
}

impl StudioSender {
    fn new(gain: f32, sealed: bool) -> Self {
        let (prod, cons) = HeapRb::<i16>::new(STEREO_FRAME_SAMPLES * 8).split();
        StudioSender {
            prod,
            cons,
            chain: StereoCaptureChain::new(48_000, gain),
            gate: StereoTxGate::new(),
            enc: StereoOpusEncoder::new_studio(256_000).unwrap(),
            seq: 0,
            ring: sealed.then(|| KeyRing::empty(STUDIO).rotated(keys())),
            encoded_in: Vec::new(),
            sent: Vec::new(),
        }
    }

    /// 20 ms of capture in; the datagrams that go out.
    fn capture(&mut self, frame: &[i16; STEREO_FRAME_SAMPLES]) -> Vec<Vec<u8>> {
        assert_eq!(self.prod.push_slice(frame), STEREO_FRAME_SAMPLES);
        self.chain.pull(&mut self.cons);
        let mut out = Vec::new();
        while let Some(mut frame) = self.chain.next_frame() {
            self.chain.process_raw(&mut frame);
            let level = rms_db(&frame);
            let tx = self.gate.step(&mut frame, level, THRESHOLD_DB, false, VoiceGate::Vad);
            if !(tx.transmit_voice || tx.tail_index.is_some()) {
                continue; // (a keepalive every 500 ms here, not part of this test)
            }
            let flags = FLAG_STEREO | if tx.transmit_voice { 0 } else { FLAG_SILENCE };
            for f in [tx.pre_roll, Some(frame)].into_iter().flatten() {
                let mut opus = [0u8; MAX_OPUS_FRAME_SIZE];
                let n = self.enc.encode(&f, &mut opus).unwrap();
                let mut flagged = vec![flags];
                flagged.extend_from_slice(&opus[..n]);
                out.push(datagram(self.ring.as_ref(), STUDIO, self.seq, &flagged));
                self.seq = self.seq.wrapping_add(1);
                self.encoded_in.push((f, flags));
                self.sent.push(Sent { flags, opus: opus[..n].to_vec() });
            }
        }
        out
    }
}

/// The mono sender beside it: a 300 Hz voice-band tone for `MONO_FRAMES`
/// frames from `MONO_START`, then three silence-flagged frames.
const MONO_START: usize = 9;
const MONO_FRAMES: usize = 30;

struct MonoSender {
    enc: OpusEncoder,
    seq: u16,
    ring: Option<KeyRing>,
    sent: Vec<Sent>,
}

impl MonoSender {
    fn frame(&mut self, f: usize) -> Vec<Vec<u8>> {
        if !(MONO_START..MONO_START + MONO_FRAMES + 3).contains(&f) {
            return Vec::new();
        }
        let tail = f >= MONO_START + MONO_FRAMES;
        let mut pcm = [0i16; FRAME_SIZE];
        if !tail {
            for (i, s) in pcm.iter_mut().enumerate() {
                let t = ((f - MONO_START) * FRAME_SIZE + i) as f64 / 48_000.0;
                *s = ((2.0 * std::f64::consts::PI * 300.0 * t).sin() * 6_000.0) as i16;
            }
        }
        let flags = if tail { FLAG_SILENCE } else { 0 };
        let mut opus = [0u8; MAX_OPUS_FRAME_SIZE];
        let n = self.enc.encode(&pcm, &mut opus).unwrap();
        let mut flagged = vec![flags];
        flagged.extend_from_slice(&opus[..n]);
        let d = datagram(self.ring.as_ref(), MONO, self.seq, &flagged);
        self.seq += 1;
        self.sent.push(Sent { flags, opus: opus[..n].to_vec() });
        vec![d]
    }
}

/// What a peer's ring must play, from libopus's decode of what it sent.
fn ring_ref(sent: &[Sent], stereo: bool, user_gain: f32) -> Vec<(i16, i16)> {
    let mut dec = if stereo { LibOpus::stereo() } else { LibOpus::mono() };
    let ch = if stereo { 2 } else { 1 };
    let mut out = Vec::new();
    for (j, frame) in shaped_frames(sent, &mut dec).iter().enumerate() {
        let f = gained(frame, user_gain, ch, j == 0);
        for s in f.chunks_exact(ch) {
            let l = ring_sample(s[0]);
            let r = if stereo { ring_sample(s[1]) } else { l };
            out.push((l, r));
        }
    }
    out
}

/// Energy of `x` at `freq` (Goertzel), for the channel-identity check.
fn energy_at(x: impl Iterator<Item = f32>, freq: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * freq / 48_000.0;
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for v in x {
        let s0 = v as f64 + 2.0 * w.cos() * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2
}

fn run(gain: f32, sealed: bool) {
    let what = format!("input gain {gain}, {}", if sealed { "sealed" } else { "plain" });
    // The material is where the gate's thresholds put it, with margin.
    for f in 0..CAPTURED {
        let level = level_db(&processed_ref(&captured_frame(f), gain));
        if (OPEN..QUIET).contains(&f) {
            assert!(level > THRESHOLD_DB as f64 + 20.0, "frame {f} is music: {level:.1} dB");
        } else {
            assert!(level < THRESHOLD_DB as f64 - 6.0 - 15.0, "frame {f} is the room: {level:.1} dB");
        }
    }
    if gain != 1.0 {
        // Where the chain really touches samples: the limiter is reached.
        let peak = (0..CAPTURED)
            .flat_map(|f| captured_frame(f).to_vec())
            .map(|s| (s as f32 / 32768.0 * gain).abs())
            .fold(0.0f32, f32::max);
        assert!(peak > 0.85, "{what}: the music reaches the limiter (peak {peak})");
    }

    let mut studio = StudioSender::new(gain, sealed);
    let mut mono = MonoSender {
        enc: OpusEncoder::new(64_000).unwrap(),
        seq: 0,
        ring: sealed.then(|| KeyRing::empty(MONO).rotated(keys())),
        sent: Vec::new(),
    };
    let listener_ring: Option<SharedKeyRing> =
        sealed.then(|| Arc::new(arc_swap::ArcSwap::from_pointee(KeyRing::empty(ME).rotated(keys()))));
    let mut listener = Listener::new(listener_ring, ME);
    listener.user_volumes.insert(STUDIO.into(), 0.8);
    listener.user_volumes.insert(MONO.into(), 1.25);
    for f in 0..CAPTURED + 25 {
        let mut dgrams = if f < CAPTURED { studio.capture(&captured_frame(f)) } else { Vec::new() };
        dgrams.extend(mono.frame(f));
        listener.step(dgrams);
    }

    // The sender: exactly the reference frames reached the encoder, and
    // every packet is flagged stereo.
    let want_in = encoder_input_ref(gain);
    assert_eq!(studio.encoded_in.len(), want_in.len(), "{what}: frames encoded");
    for (k, ((got, gf), (want, wf))) in studio.encoded_in.iter().zip(&want_in).enumerate() {
        assert_eq!(gf, wf, "{what}: flags of encoded frame {k}");
        if let Some(i) = got.iter().zip(want).position(|(a, b)| a != b) {
            panic!("{what}: encoded frame {k}, sample {i} (pair {}, {}): {} vs {}", i / 2, ["L", "R"][i % 2], got[i], want[i]);
        }
    }
    assert!(studio.sent.iter().all(|s| s.flags & FLAG_STEREO != 0));
    assert!(mono.sent.iter().all(|s| s.flags & FLAG_STEREO == 0));
    let studio_peer = &listener.peers[&super::pipeline::peer_key(STUDIO)];
    assert!(studio_peer.is_wire_stereo(), "{what}: the receiver took the packets as stereo");
    assert!(!listener.peers[&super::pipeline::peer_key(MONO)].is_wire_stereo());

    // The receiver: each ring played exactly the reference, as one run.
    let (studio_start, studio_played) = listener.played_run(STUDIO);
    assert_frames_eq(&format!("{what}: the Studio peer"), &studio_played, &ring_ref(&studio.sent, true, 0.8));
    let (mono_start, mono_played) = listener.played_run(MONO);
    assert_frames_eq(&format!("{what}: the mono peer"), &mono_played, &ring_ref(&mono.sent, false, 1.25));
    assert_eq!(listener.pull.short_pulls(), 0, "{what}: no ring ran short");
    assert_ne!(mono_start, studio_start, "the two rings start at different offsets");
    println!(
        "{what}: {} Studio packets ({} B on average), {} mono; played from output frame {studio_start} and {mono_start}",
        studio.sent.len(),
        studio.sent.iter().map(|s| s.opus.len()).sum::<usize>() / studio.sent.len(),
        mono.sent.len()
    );

    // Left stays left and right right (beyond matching libopus): in the music
    // the Studio peer's left channel holds the chord and not the 1 kHz tone,
    // its right the tone and not the chord. (What the device got is that ring
    // plus the mono peer's, checked frame by frame in `Listener`.)
    let music = &studio_played[2 * FRAME_SIZE..12 * FRAME_SIZE];
    let f = |s: i16| s as f32 / 32768.0;
    let l_chord = energy_at(music.iter().map(|s| f(s.0)), 220.0);
    let l_tone = energy_at(music.iter().map(|s| f(s.0)), 1_000.0);
    let r_chord = energy_at(music.iter().map(|s| f(s.1)), 220.0);
    let r_tone = energy_at(music.iter().map(|s| f(s.1)), 1_000.0);
    assert!(l_chord > 1_000.0 * l_tone && r_tone > 1_000.0 * r_chord, "{what}: L {l_chord:.3e}/{l_tone:.3e}, R {r_chord:.3e}/{r_tone:.3e}");
}

#[test]
fn studio_path_is_sample_exact_at_unity_input_gain() {
    run(1.0, false);
    run(1.0, true);
}

#[test]
fn studio_path_is_sample_exact_with_input_gain_and_the_limiter() {
    run(1.5, false);
    run(1.5, true);
}

/// Decision a9 (DTX off in normal voice), sample-exact: a 10 s steady 500 Hz
/// tone at −12 dBFS through `OpusEncoder::new(64_000)` and the real receive
/// path (plain and sealed) plays every sample libopus decodes (0 tolerance),
/// and its 500 Hz level in every second stays within 1 dB of the first second
/// instead of dropping to comfort noise after a second.
#[test]
fn a_held_tone_plays_as_sent() {
    const VOICE_FRAMES: usize = 500; // 10 s at 20 ms/frame
    let sent = encode_talkspurt(false, VOICE_FRAMES, |n| {
        let s = ((2.0 * std::f64::consts::PI * 500.0 * n as f64 / 48_000.0).sin() * 0.25 * 32767.0) as i16;
        (s, s)
    });
    assert!(
        sent[..VOICE_FRAMES].iter().all(|s| s.opus.len() > 3),
        "held tone produced a DTX-sized (<= 3 byte) Opus voice frame"
    );
    let want = ring_ref(&sent, false, 1.0);
    let tone_db = |slice: &[(i16, i16)]| -> f64 {
        let p = energy_at(slice.iter().map(|&(l, _)| l as f32 / 32768.0), 500.0).max(0.0);
        20.0 * (2.0 * p.sqrt() / slice.len() as f64).max(1e-12).log10()
    };

    for sealed in [false, true] {
        let what = if sealed { "sealed" } else { "plain" };
        let sender_ring = sealed.then(|| KeyRing::empty(MONO).rotated(keys()));
        let listener_ring: Option<SharedKeyRing> =
            sealed.then(|| Arc::new(arc_swap::ArcSwap::from_pointee(KeyRing::empty(ME).rotated(keys()))));
        let mut listener = Listener::new(listener_ring, ME);
        for step in 0..sent.len() + 25 {
            let dgrams = sent
                .get(step)
                .map(|s| vec![voice_datagram(sender_ring.as_ref(), MONO, step as u16, s)])
                .unwrap_or_default();
            listener.step(dgrams);
        }
        let (_, played) = listener.played_run(MONO);
        assert_frames_eq(&format!("{what}: held 500 Hz tone"), &played, &want);
        assert_eq!(listener.pull.short_pulls(), 0, "{what}: no ring ran short");

        let first_db = tone_db(&played[..48_000]);
        assert!(first_db > -16.0, "{what}: second 0 500 Hz level too low ({first_db:.2} dBFS)");
        for sec in 1..10 {
            let db = tone_db(&played[sec * 48_000..(sec + 1) * 48_000]);
            assert!(
                (db - first_db).abs() <= 1.0,
                "{what}: second {sec} 500 Hz level {db:.2} dBFS differs from second 0 ({first_db:.2} dBFS) by more than 1 dB"
            );
        }
    }
}
