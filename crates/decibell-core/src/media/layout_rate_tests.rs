//! A listener's layout switches at the output device's own rate (audit 2,
//! C-45), and each line of the switch (C-21's Studio Mode, C-28's Spatial
//! Audio) with the case that fails without it.
//!
//! `voice-spatial` heard perf4's 500 Hz tone gone after Spatial Audio was
//! switched in a session (−45 to −65 dBFS at 500 Hz, the broadband level
//! still there, for the rest of the session; the device at 44,100 Hz). What
//! the tests here found:
//! - The receive path is not where the tone went: switched either way, at
//!   48 kHz or at 44.1 kHz, the peer plays, from shortly after the switch on,
//!   exactly the samples of a path that started in the new layout
//!   (`a_spatial_switch_ends_as_if_the_path_had_started_in_its_new_layout`).
//!   The tone went at the talker: the voice encoder (Opus, then with DTX on)
//!   coded a steady tone as background noise after about a second. DTX was
//!   later turned off in a9 (`a_steady_tone_is_coded_as_it_is`); the
//!   self-test's talker keeps swinging its tone's level so the recorded
//!   measurements stay comparable.
//! - At 44.1 kHz the switch's fade-out was cut short: the faded frame's last
//!   resampler chunk stayed in the accumulator and the change emptied it, so
//!   the ring ended mid-fade (a step 2.3 times the tone's own). The resampler,
//!   and Studio Mode's stereo decoder, of the layout switched to carried what
//!   they had before an earlier switch; a Studio talker's ring (stereo either
//!   way) kept what it held and the next frame never faded in after it; a
//!   change made while the old format's concealment ran left that
//!   concealment's level and expansion behind (a step of 0.036, and the new
//!   format's first frame unfaded).
//!
//! The listener (`RateRx`) is the real receive path (`on_voice_datagram`,
//! `drain_peer_voice`, each peer's ring, `OutputMix`) at any device rate, the
//! device pulling 10 ms per callback after each 10 ms drain, rendered inline.
//! The talker is `layout_click_tests`' (the pipeline's capture, gates and
//! encoders, and the loop's own `studio_switch`).

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;

use super::audio_device::{OutputCtl, OutputMix, OutputPullStats, PeerList};
use super::click_tests::max_step;
use super::codec::{OpusDecoder, OpusEncoder, FRAME_SIZE, MAX_OPUS_FRAME_SIZE};
use super::cue::CueBus;
use super::layout_click_tests::{Closing, Ear, Mic, Talker, PEER};
use super::packet::UdpAudioPacket;
use super::peer::{PeerAudio, PeerOutput};
use super::pipeline::{drain_peer_voice, low_water_samples, on_voice_datagram, peer_key, Datagram, PeerKey, VoiceDrain, VoiceEvent, VoiceRx};

/// The device rates the tests run at: this machine's sinks, and the rate
/// the engine's output stream ran at in the self-tests.
const RATES: [u32; 2] = [48_000, 44_100];

/// The level of the `hz` component of `x` (dBFS of its amplitude), by Goertzel.
fn tone_db(x: &[f32], hz: f64, rate: u32) -> f64 {
    let w = 2.0 * std::f64::consts::PI * hz / rate as f64;
    let c = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &v in x {
        let s0 = v as f64 + c * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let p = (s1 * s1 + s2 * s2 - c * s1 * s2).max(0.0);
    20.0 * (2.0 * p.sqrt() / x.len() as f64).max(1e-12).log10()
}

fn rms_db(x: &[f32]) -> f64 {
    let s: f64 = x.iter().map(|&v| (v as f64) * (v as f64)).sum();
    10.0 * (s / x.len().max(1) as f64).max(1e-24).log10()
}

/// The self-test's talker: 500 Hz at −12 dBFS, its level swinging ±25 % three
/// times a second as syllables do (needed while the voice encoder used DTX,
/// until a9; kept so the recorded measurements stay comparable).
fn swung_tone(i: usize) -> i16 {
    let t = i as f64 / 48_000.0;
    let level = 0.75 + 0.25 * (2.0 * std::f64::consts::PI * 3.0 * t).sin();
    ((2.0 * std::f64::consts::PI * 500.0 * t).sin() * 0.25 * level * 32767.0) as i16
}

/// A listener at `rate`: the real receive path and mix, rendered inline.
pub(crate) struct RateRx {
    rate: u32,
    peers: HashMap<PeerKey, PeerAudio>,
    list: PeerList,
    mix: OutputMix,
    _cues: Arc<CueBus>,
    event_tx: mpsc::Sender<VoiceEvent>,
    _event_rx: mpsc::Receiver<VoiceEvent>,
    user_volumes: HashMap<String, f32>,
    pub positions: HashMap<String, [f32; 2]>,
    pub ignore_studio: bool,
    t0: Instant,
    step: u32,
    low_water: usize,
    prime: usize,
    pull: usize,
    /// Every frame the device was handed (L, R).
    pub out: Vec<(f32, f32)>,
    /// What plays: the device pulls (`Pulling`), it stopped calling back
    /// (`Stopped`: the rings are still paced by it), there is none (`None`:
    /// the drain runs on the 20 ms clock), or we are deafened.
    pub device: Device,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Device {
    Pulling,
    Stopped,
    None,
    Deafened,
}

impl RateRx {
    pub(crate) fn new(rate: u32) -> Self {
        let list: PeerList = Arc::new(ArcSwap::from_pointee(Vec::new()));
        let ctl = OutputCtl::new(rate);
        let (cues, voices) = CueBus::new(rate, std::thread::current(), u64::MAX);
        let mix = OutputMix::new(2, Arc::clone(&list), None, Arc::new(OutputPullStats::new(None)), ctl, voices);
        let (event_tx, event_rx) = mpsc::channel();
        let pull = (rate / 100) as usize;
        // As the pipeline computes them from the observed pull.
        let low_water = low_water_samples(pull, rate, 1);
        let frame = (FRAME_SIZE as u64 * rate as u64 / 48_000) as usize;
        let prime = low_water.div_ceil(frame) + 1;
        // Somewhere off-centre, so the two ears differ.
        let positions = [(PEER.to_string(), [-0.7, 0.4])].into_iter().collect();
        RateRx {
            rate,
            peers: HashMap::new(),
            list,
            mix,
            _cues: cues,
            event_tx,
            _event_rx: event_rx,
            user_volumes: HashMap::new(),
            positions,
            ignore_studio: false,
            t0: Instant::now(),
            step: 0,
            low_water,
            prime,
            pull,
            out: Vec::new(),
            device: Device::Pulling,
        }
    }

    fn now(&self) -> Instant {
        self.t0 + Duration::from_millis(20) * self.step
    }

    pub(crate) fn left(&self) -> Vec<f32> {
        self.out.iter().map(|f| f.0).collect()
    }

    fn peer(&self) -> &PeerAudio {
        &self.peers[&peer_key(PEER)]
    }
}

impl Ear for RateRx {
    fn deliver(&mut self, seq: u16, flagged: &[u8]) {
        let now = self.now();
        let mut d = UdpAudioPacket::new_audio(PEER, seq, flagged).unwrap().to_bytes();
        let rx = VoiceRx { ring: None, self_key: &peer_key("9"), output_rate: self.rate, event_tx: &self.event_tx };
        if on_voice_datagram(&mut d, &rx, &mut self.peers, &move || now) == Datagram::NewPeer {
            let snapshot: Vec<PeerOutput> = self.peers.values().map(|p| p.output_handle()).collect();
            self.list.store(Arc::new(snapshot));
        }
    }

    fn play(&mut self, spatial: bool) {
        self.step += 1;
        for half in 0..2 {
            // The loop's clock: a drain every 10 ms.
            let now = self.t0 + Duration::from_millis(20) * (self.step - 1) + Duration::from_millis(10) * half;
            for peer in self.peers.values_mut() {
                drain_peer_voice(
                    peer,
                    &mut VoiceDrain {
                        now,
                        // As the pipeline's `voice_ring_paced`.
                        ring_paced: matches!(self.device, Device::Pulling | Device::Stopped),
                        low_water: self.low_water,
                        prime: self.prime,
                        deafened: self.device == Device::Deafened,
                        output_volume: 1.0,
                        user_volumes: &self.user_volumes,
                        spatial_enabled: spatial,
                        spatial_ignore_studio: self.ignore_studio,
                        spatial_positions: Some(&self.positions),
                        event_tx: &self.event_tx,
                        dump: None,
                    },
                );
            }
            if self.device == Device::Pulling {
                let mut buf = vec![0f32; 2 * self.pull];
                self.mix.render(&mut buf);
                self.out.extend(buf.as_chunks::<2>().0.iter().map(|f| (f[0], f[1])));
            }
        }
    }
}

/// `frames` 20 ms voice packets of `signal` from the voice encoder, as a
/// mono talker with its gate open sends them.
fn voice_packets(frames: usize, signal: fn(usize) -> i16) -> Vec<Vec<u8>> {
    let enc = OpusEncoder::new(OpusEncoder::DEFAULT_BITRATE_BPS).unwrap();
    (0..frames)
        .map(|f| {
            let mut pcm = [0i16; FRAME_SIZE];
            for (i, s) in pcm.iter_mut().enumerate() {
                *s = signal(f * FRAME_SIZE + i);
            }
            let mut opus = [0u8; MAX_OPUS_FRAME_SIZE];
            let n = enc.encode(&pcm, &mut opus).unwrap();
            let mut flagged = vec![0u8];
            flagged.extend_from_slice(&opus[..n]);
            flagged
        })
        .collect()
}

/// Originally the DTX record of audit 2, C-45: with Opus DTX on, a steady
/// 500 Hz tone at −12 dBFS through the voice encoder (64 kbps) dropped to
/// 1–3 byte packets and comfort noise after the first second while the swung
/// tone stayed voice. With DTX turned off (owner, 2026-12-05, a9), both the
/// steady tone and the swung tone are coded as sent in every second, with no
/// DTX-sized packets.
#[test]
fn a_steady_tone_is_coded_as_it_is() {
    fn steady(i: usize) -> i16 {
        ((2.0 * std::f64::consts::PI * 500.0 * i as f64 / 48_000.0).sin() * 0.25 * 32767.0) as i16
    }
    for (name, signal) in [("steady", steady as fn(usize) -> i16), ("swung", swung_tone)] {
        let packets = voice_packets(50 * 10, signal);
        let mut dec = OpusDecoder::new().unwrap();
        let mut heard = Vec::new();
        for p in &packets {
            let mut pcm = [0i16; FRAME_SIZE];
            dec.decode(&p[1..], &mut pcm).unwrap();
            heard.extend(pcm.iter().map(|&s| s as f32 / 32768.0));
        }
        for sec in 0..10 {
            let w = &heard[sec * 48_000..(sec + 1) * 48_000];
            let tiny = packets[sec * 50..(sec + 1) * 50].iter().filter(|p| p.len() <= 4).count();
            let (at_tone, rms) = (tone_db(w, 500.0, 48_000), rms_db(w));
            println!("{name}, second {sec}: 500 Hz at {at_tone:.1} dBFS, rms {rms:.1} dBFS, {tiny} of 50 packets ≤ 3 bytes");
            if sec == 0 {
                assert!(at_tone > -16.0 && tiny == 0, "{name}: the tone is heard at first ({at_tone:.1} dBFS, {tiny} tiny packets)");
            } else {
                assert!(at_tone > -17.0 && tiny == 0, "{name}, second {sec}: coded as sent ({at_tone:.1} dBFS, {tiny} tiny packets)");
            }
        }
    }
}

/// Where `got` from `from` on matches `want` shifted by a lag in `-max..=max`
/// within sub-16-bit precision (`< 1e-5` ≈ −100 dBFS, both ears): the lag, or None.
fn exact_lag(got: &[(f32, f32)], want: &[(f32, f32)], from: usize, to: usize, max: i64) -> Option<i64> {
    const EPS: f32 = 1e-5;
    (-max..=max).find(|&d| {
        (from..to).all(|t| {
            let u = t as i64 - d;
            u >= 0
                && (u as usize) < want.len()
                && (got[t].0 - want[u as usize].0).abs() <= EPS
                && (got[t].1 - want[u as usize].1).abs() <= EPS
        })
    })
}

/// Audit 2, C-45: Spatial Audio switched while the peer talks, at 48 kHz and
/// at 44.1 kHz, off → on, on → off, and back again (the resampler of the
/// layout switched to was used before). From 400 ms after the last switch on,
/// the device is handed exactly what a listener that started in the final
/// layout is handed, sample for sample in both ears: nothing of the old
/// layout (a resampler's channel count or phase, the spatializer's delay
/// lines, the ring's frame alignment) outlives the switch, and the tone is
/// where it was.
#[test]
fn a_spatial_switch_ends_as_if_the_path_had_started_in_its_new_layout() {
    let packets = voice_packets(300, swung_tone);
    for rate in RATES {
        let per_step = rate as usize / 50;
        for layouts in [[false, true, true], [true, false, false], [true, false, true], [false, true, false]] {
            // Switched at steps 100 and 160 (the second only when it changes).
            let layout_at = |k: usize| if k < 100 { layouts[0] } else if k < 160 { layouts[1] } else { layouts[2] };
            let last_switch = if layouts[1] != layouts[2] { 160 } else { 100 };
            let mut switched = RateRx::new(rate);
            let mut reference = RateRx::new(rate);
            for (k, p) in packets.iter().enumerate() {
                switched.deliver(k as u16, p);
                switched.play(layout_at(k));
                reference.deliver(k as u16, p);
                reference.play(layouts[2]);
            }
            let from = (last_switch + 20) * per_step;
            let what = format!("{rate} Hz, Spatial Audio {layouts:?}");
            let lag = exact_lag(&switched.out, &reference.out, from, switched.out.len(), 4 * per_step as i64);
            let ears = |out: &[(f32, f32)]| {
                let (l, r): (Vec<f32>, Vec<f32>) = out[from..].iter().copied().unzip();
                (tone_db(&l, 500.0, rate), tone_db(&r, 500.0, rate))
            };
            println!("{what}: the reference's samples from {} ms after the switch at lag {lag:?}; 500 Hz (L, R) {:?} against {:?}", 400, ears(&switched.out), ears(&reference.out));
            assert!(lag.is_some(), "{what}: after the switch the peer isn't played as a path started in its layout");
        }
    }
}

/// No step in `heard` beyond what the steady signal makes, measured on
/// `steady` stretches (one each side of the switch).
fn assert_clean(heard: &[f32], steady: &[std::ops::Range<usize>], fresh: f32, what: &str) {
    let own = steady.iter().map(|r| max_step(&heard[r.clone()]).0).fold(fresh, f32::max);
    let (step, at) = max_step(heard);
    assert!(own > 0.001, "{what}: nothing was heard in the steady stretches");
    assert!(
        step <= 1.6 * own + 4.0 / 32768.0,
        "{what}: a step of {:.4} ({:.0} of 32768) at frame {at}, where the steady signal's largest is {:.4}",
        step,
        step * 32768.0,
        own
    );
}

/// Audit 2, C-45 (the 48 kHz mono case is `layout_click_tests`' C-28 test):
/// the listener switches Spatial Audio, both ways, while the peer talks and in
/// a pause, at each device rate, a mono talker and a Studio Mode one (whose
/// ring stays stereo: only the spatializer comes and goes, and the frame after
/// the switch fades in all the same). Before: at 44.1 kHz the faded-out
/// frame's last resampler chunk never reached the ring, which then ended
/// mid-fade.
#[test]
fn switching_spatial_audio_is_clean_at_every_rate() {
    for rate in RATES {
        let per_step = rate as usize / 50;
        for studio in [false, true] {
        let fresh = fresh_start_step(rate, studio);
        for to_spatial in [true, false] {
            for mic in [Mic::Talking, Mic::Silent] {
                for at in [90usize, 91, 92, 93, 94] {
                    let what = format!(
                        "{rate} Hz, a {} talker, Spatial Audio {} at step {at} ({})",
                        if studio { "Studio Mode" } else { "mono" },
                        if to_spatial { "on" } else { "off" },
                        if mic == Mic::Talking { "talking" } else { "in a pause" }
                    );
                    let mut rx = RateRx::new(rate);
                    let mut tx = Talker::new(studio);
                    tx.run(&mut rx, at - 20, !to_spatial);
                    tx.set_mic(mic);
                    tx.run(&mut rx, 20, !to_spatial);
                    tx.set_mic(Mic::Talking);
                    tx.run(&mut rx, 80, to_spatial);
                    let heard = rx.left();
                    assert!(heard[heard.len() - 20 * per_step..].iter().any(|s| s.abs() > 0.05), "{what}: the talker is heard after the switch");
                    assert_clean(&heard, &[(at - 40) * per_step..(at - 22) * per_step, heard.len() - 40 * per_step..heard.len()], fresh, &what);
                }
            }
        }
        }
    }
}

/// The largest step a talker of this path makes from its very first frame,
/// with no switch: the first frames of Studio Mode's encoder carry codec
/// noise up to about twice the tone's own slope, which isn't the switch's.
fn fresh_start_step(rate: u32, studio: bool) -> f32 {
    let mut rx = RateRx::new(rate);
    let mut tx = Talker::new(studio);
    tx.run(&mut rx, 40, false);
    max_step(&rx.left()).0
}

/// Audit 2, C-21 at each device rate, with the talkspurt's closing frame
/// received, lost on the way, or never sent (a talker from before it), the
/// talker's capture taking 0 to 3 steps to reopen, both ways, mid-word.
/// What each case stands on: the listener waiting for its ring to play out
/// before it changes the decoder (`layout_step`; a lost closing frame), the
/// last frame of a format faded when the next one is buffered behind it
/// (`format_ends`), and the old decoder's concealment faded out when it isn't
/// (`conceal_out`; a capture that reopens slowly).
#[test]
fn switching_studio_mode_is_clean_however_the_talkspurt_ends() {
    for rate in RATES {
        let per_step = rate as usize / 50;
        let fresh = fresh_start_step(rate, true).max(fresh_start_step(rate, false));
        for closing in [Closing::Arrives, Closing::Lost, Closing::NotSent] {
            for to_studio in [true, false] {
                for at in [90usize, 91, 93] {
                    for gap in [0usize, 1, 3] {
                        let what = format!(
                            "{rate} Hz, Studio Mode {} at step {at}, closing frame {closing:?}, {} ms to reopen",
                            if to_studio { "on" } else { "off" },
                            gap * 20
                        );
                        let mut rx = RateRx::new(rate);
                        let mut tx = Talker::new(!to_studio);
                        tx.closing = closing;
                        tx.run(&mut rx, at, false);
                        tx.switch_studio(&mut rx, to_studio, gap);
                        tx.run(&mut rx, 80, false);
                        let heard = rx.left();
                        assert!(heard[heard.len() - 20 * per_step..].iter().any(|s| s.abs() > 0.1), "{what}: the talker is heard after the switch");
                        assert_eq!(rx.peer().is_wire_stereo(), to_studio, "{what}: the packets changed format");
                        let own = [(at - 40) * per_step..(at - 22) * per_step, heard.len() - 40 * per_step..heard.len()]
                            .iter()
                            .map(|r| max_step(&heard[r.clone()]).0)
                            .fold(fresh, f32::max);
                        let (step, at_frame) = max_step(&heard);
                        assert!(
                            step <= 1.6 * own + 4.0 / 32768.0,
                            "{what}: a step of {step:.4} ({:.0} of 32768) at frame {at_frame}, where the steady signal's largest is {own:.4}",
                            step * 32768.0
                        );
                    }
                }
            }
        }
    }
}

/// Audit 2, C-21, the talker's half (`studio_switch`, the loop's own
/// `SetStudioMode` arm): mid-word, a switch sends one frame, silence-flagged,
/// in the format being sent (`FLAG_STEREO` when it was Studio Mode); in a
/// pause it sends nothing. Either way the capture's buffered audio is gone (a
/// callback's samples were waiting in its ring), both gates are shut, and the
/// encoder is the new format's.
#[test]
fn the_studio_switch_closes_the_talkspurt_in_the_format_being_sent() {
    use super::pipeline::{FLAG_SILENCE, FLAG_STEREO};
    for from_studio in [false, true] {
        for talking in [true, false] {
            let what = format!("Studio Mode {} {}", if from_studio { "off" } else { "on" }, if talking { "mid-word" } else { "in a pause" });
            let mut rx = RateRx::new(48_000);
            let mut tx = Talker::new(from_studio);
            tx.run(&mut rx, 40, false);
            if !talking {
                tx.set_mic(Mic::Silent);
                tx.run(&mut rx, 30, false);
            }
            // A callback's samples wait in the capture ring as the switch comes.
            tx.capture_only(441);
            let sent = tx.switch_studio(&mut rx, !from_studio, 0);
            if talking {
                assert_eq!(sent.len(), 1, "{what}: one closing frame");
                let f = &sent[0];
                assert_eq!(f[0] & FLAG_SILENCE, FLAG_SILENCE, "{what}: the closing frame is silence-flagged");
                assert_eq!(f[0] & FLAG_STEREO != 0, from_studio, "{what}: the closing frame is in the format being sent");
            } else {
                assert!(sent.is_empty(), "{what}: nothing to close");
            }
            let (empty, shut, studio_encoder) = tx.after_switch();
            assert!(empty && shut, "{what}: the capture emptied ({empty}) and both gates shut ({shut})");
            assert_eq!(studio_encoder, !from_studio, "{what}: the new format's encoder");
        }
    }
}

/// Two listeners hearing one talker: `b` only from the moment `b_listens`.
struct Both {
    a: RateRx,
    b: RateRx,
    b_listens: bool,
}

impl Ear for Both {
    fn deliver(&mut self, seq: u16, flagged: &[u8]) {
        self.a.deliver(seq, flagged);
        if self.b_listens {
            self.b.deliver(seq, flagged);
        }
    }
    fn play(&mut self, spatial: bool) {
        self.a.play(spatial);
        self.b.play(spatial);
    }
}

/// Silence threshold below 16-bit LSB (`1/32768 ≈ 3.05e-5`, −90 dBFS): with f32
/// peer rings, fade tails and sinc-resampler ringing decay below −90 dBFS without
/// truncating to exact `0.0`.
const SILENCE_EPS: f32 = 1.0 / 32768.0;

/// Where the talkspurt that starts at or after `start` begins: the first
/// sound after at least 1 ms of silence (a listener that heard the talker
/// before plays the old talkspurt out first).
fn new_talkspurt(out: &[(f32, f32)], start: usize) -> Option<usize> {
    let mut zeros = 0usize;
    for (i, f) in out.iter().enumerate().skip(start) {
        if f.0.abs() < SILENCE_EPS && f.1.abs() < SILENCE_EPS {
            zeros += 1;
        } else if zeros >= 48 {
            return Some(i);
        } else {
            zeros = 0;
        }
    }
    None
}

/// Audit 2, C-21 / C-45: the talker switches Studio Mode on, off, and on
/// again (its Studio encoder a new one each time, as `studio_switch` makes
/// it), each talkspurt ending as the case says. From the second switch on our
/// ears get exactly what a listener gets who started listening at that moment
/// (a peer, decoder and resampler of its own, the talkspurt fading in),
/// sample for sample: nothing of the first Studio period (the stereo decoder's
/// state, the stereo resampler's history) or of the mono one between them is
/// in it, and the new format's first packet is decoded by its own decoder even
/// when the old format's concealment was running (`conceal_out`; the
/// concealment's level starts nothing). At 48 kHz and at 44.1 kHz.
#[test]
fn a_studio_switch_ends_as_if_the_talker_had_started_in_studio_mode() {
    for rate in RATES {
        let per_step = rate as usize / 50;
        // How the first Studio period ends, how the mono one ends, and the
        // capture's reopening time at the second switch.
        for (first_end, second_end, gap) in [
            (Closing::Arrives, Closing::Arrives, 0),
            (Closing::Lost, Closing::Arrives, 1),
            (Closing::Arrives, Closing::Lost, 1),
            (Closing::Arrives, Closing::NotSent, 0),
            (Closing::Arrives, Closing::NotSent, 3),
            (Closing::NotSent, Closing::NotSent, 3),
            (Closing::NotSent, Closing::Arrives, 1),
            (Closing::NotSent, Closing::NotSent, 0),
            (Closing::NotSent, Closing::NotSent, 1),
            (Closing::Lost, Closing::NotSent, 3),
            (Closing::NotSent, Closing::Lost, 1),
            (Closing::Arrives, Closing::Lost, 3),
        ] {
            let mut ears = Both { a: RateRx::new(rate), b: RateRx::new(rate), b_listens: false };
            let mut tx = Talker::new(false);
            tx.run(&mut ears, 60, false);
            tx.switch_studio(&mut ears, true, 1);
            tx.run(&mut ears, 60, false);
            tx.closing = first_end;
            tx.switch_studio(&mut ears, false, 1);
            tx.run(&mut ears, 60, false);
            // The second switch on: the closing frame is the old format's, so
            // `b` starts listening after it.
            tx.closing = second_end;
            tx.switch_studio(&mut ears, true, gap);
            ears.b_listens = true;
            let start = ears.a.out.len() - gap * 2 * ears.a.pull;
            tx.run(&mut ears, 120, false);
            let what = format!("{rate} Hz, Studio Mode switched on again (Studio ended: {first_end:?}, mono ended: {second_end:?}, {} ms to reopen)", gap * 20);
            let (fa, fb) = (new_talkspurt(&ears.a.out, start).expect("a heard it"), new_talkspurt(&ears.b.out, start).expect("b heard it"));
            let n = 80 * per_step;
            let differ = (0..n)
                .filter(|&i| {
                    (ears.a.out[fa + i].0 - ears.b.out[fb + i].0).abs() > 1e-5
                        || (ears.a.out[fa + i].1 - ears.b.out[fb + i].1).abs() > 1e-5
                })
                .count();
            println!(
                "{what}: our ears from the first sample of the new talkspurt ({} ms after the switch) against a fresh listener's: {differ} of {n} frames differ",
                (fa - start) * 1000 / rate as usize
            );
            assert_eq!(differ, 0, "{what}: {differ} of {n} frames differ from a listener who started there");
        }
    }
}

/// Audit 2, C-21: a talker that switches Studio Mode without the closing
/// frame (`Closing::NotSent`), its next packet already in the other format.
/// The old format ends with its last decoded frame faded out (`format_ends`),
/// as a talkspurt that ended with a closing frame does: nothing concealed is
/// played after it (before: 20 ms of the old decoder's concealment).
#[test]
fn the_last_frame_of_a_format_is_faded_not_concealed() {
    for rate in RATES {
        let span = |closing: Closing| {
            let mut rx = RateRx::new(rate);
            let mut tx = Talker::new(false);
            tx.run(&mut rx, 70, false);
            tx.closing = closing;
            tx.switch_studio(&mut rx, true, 0);
            tx.run(&mut rx, 40, false);
            // The old talkspurt: from its first sound to the silence after it.
            let first = rx.out.iter().position(|f| f.0.abs() >= SILENCE_EPS).expect("heard");
            let end = rx.out[first..].windows(48).position(|w| w.iter().all(|f| f.0.abs() < SILENCE_EPS)).expect("a gap") + first;
            end - first
        };
        let (ended, switched) = (span(Closing::Arrives), span(Closing::NotSent));
        println!("{rate} Hz: the mono talkspurt lasts {ended} frames with a closing frame, {switched} without");
        assert!(switched.abs_diff(ended) <= 2, "{rate} Hz: without its closing frame the old format played {switched} frames, with it {ended}");
    }
}

/// Audit 2, C-28: a Studio Mode talker placed on the stage, Spatial Audio
/// switched off, the talker moved meanwhile, Spatial Audio on again: from the
/// second frame after the switch on, our ears get exactly what a listener with
/// it on from the start and the talker at the new place gets. (A Studio
/// talker's ring is stereo either way, so only `apply_layout` resets the
/// spatializer: else it glided from where the talker was before.)
#[test]
fn spatial_audio_switched_on_again_starts_at_the_new_place() {
    for rate in RATES {
        let per_step = rate as usize / 50;
        let mut ears = Both { a: RateRx::new(rate), b: RateRx::new(rate), b_listens: true };
        let here = [0.6, -0.3];
        ears.b.positions.insert(PEER.to_string(), here);
        let mut tx = Talker::new(true);
        // `a` with Spatial Audio on at the RateRx's place, then off, then on;
        // `b` on all along at the new place.
        let step = |ears: &mut Both, tx: &mut Talker, a_spatial: bool| {
            tx.step(&mut OnlyA(&mut ears.a, a_spatial, &mut ears.b), true);
        };
        for k in 0..200 {
            if k == 100 {
                ears.a.positions.insert(PEER.to_string(), here);
            }
            step(&mut ears, &mut tx, !(60..120).contains(&k));
        }
        let from = new_talkspurt(&ears.a.out, 120 * 2 * ears.a.pull).map(|i| i + 2 * per_step);
        let what = format!("{rate} Hz, Spatial Audio on again with the talker moved");
        let from = from.unwrap_or(130 * per_step);
        let lag = exact_lag(&ears.a.out, &ears.b.out, from, ears.a.out.len(), 4 * per_step as i64);
        println!("{what}: the reference's samples from the second frame after the switch on at lag {lag:?}");
        assert!(lag.is_some(), "{what}: not where a listener that had it on all along hears the talker");
    }
}

/// A talker's packets to two listeners, `a` with Spatial Audio as given and
/// `b` with it on.
struct OnlyA<'a>(&'a mut RateRx, bool, &'a mut RateRx);

impl Ear for OnlyA<'_> {
    fn deliver(&mut self, seq: u16, flagged: &[u8]) {
        self.0.deliver(seq, flagged);
        self.2.deliver(seq, flagged);
    }
    fn play(&mut self, _spatial: bool) {
        self.0.play(self.1);
        self.2.play(true);
    }
}

/// Audit 2, C-28: switched while the device had stopped calling back (made
/// after 150 ms, the ring then holding the old layout's samples). A mono
/// talker's ring changes layout: it was emptied as it changed, so the device
/// back plays nothing of the old layout, the new one's fade-in from silence
/// first. A Studio Mode talker's ring is stereo either way: it keeps what it
/// held (the frame faded out before the wait last), and the new layout's
/// first frame fades in after it.
#[test]
fn a_device_back_after_a_switch_plays_nothing_of_the_old_layout() {
    for rate in RATES {
        let per_step = rate as usize / 50;
        for studio in [false, true] {
            let what = format!("{rate} Hz, a {} talker", if studio { "Studio Mode" } else { "mono" });
            let mut rx = RateRx::new(rate);
            let mut tx = Talker::new(studio);
            tx.run(&mut rx, 60, false);
            let steady = max_step(&rx.left()[40 * per_step..]).0.max(fresh_start_step(rate, studio));
            rx.device = Device::Stopped;
            while !rx.peer().ring_spatial() {
                tx.step(&mut rx, true);
            }
            let back = rx.out.len();
            rx.device = Device::Pulling;
            tx.run(&mut rx, 20, true);
            println!("{what}: the device back after the switch starts with {:?}", &rx.out[back..back + 2]);
            if !studio {
                assert!(
                    rx.out[back].0.abs() < SILENCE_EPS && rx.out[back].1.abs() < SILENCE_EPS,
                    "{what}: the device back played the old layout's samples first: {:?}",
                    rx.out[back]
                );
            }
            let (step, at) = max_step(&rx.left()[back..]);
            assert!(step <= 1.6 * steady + 4.0 / 32768.0, "{what}: a step of {step:.4} at frame {} after the device came back (steady {steady:.4})", back + at);
        }
    }
}

/// A talking peer, our listener in `device`'s state, switched to Spatial
/// Audio: the drains (10 ms each) until its ring is laid out in stereo.
fn drains_until_switched(rate: u32, device: Device, pause: bool) -> usize {
    let mut rx = RateRx::new(rate);
    let mut tx = Talker::new(false);
    tx.run(&mut rx, 60, false);
    if pause {
        // The talker stops; its talkspurt ends and plays out.
        tx.set_mic(Mic::Silent);
        tx.run(&mut rx, 30, false);
    }
    rx.device = device;
    for half_steps in 1..=40 {
        if half_steps % 2 == 1 {
            tx.step(&mut rx, true);
        }
        if rx.peer().ring_is_stereo() {
            return half_steps;
        }
    }
    usize::MAX
}

/// Audit 2, C-28, `layout_step`'s other ways out: with nothing to fade (no
/// device, deafened, or the talker in a pause with the ring played out) the
/// change is made at the first drain; with a device that stopped calling back
/// it is made after at most 150 ms (else the peer would never be heard again
/// on the next device). Talking, with a device, it waits for the fade (the
/// click tests).
#[test]
fn a_layout_change_waits_only_when_there_is_something_to_fade() {
    for rate in RATES {
        for (device, pause, at_most, at_least) in [
            (Device::None, false, 2, 1),
            (Device::Deafened, false, 2, 1),
            (Device::Pulling, true, 2, 1),
            (Device::Stopped, false, 2 * 9, 2 * 7),
            (Device::Pulling, false, 6, 2),
        ] {
            let drains = drains_until_switched(rate, device, pause);
            let what = format!("{rate} Hz, {device:?}{}", if pause { ", the talker in a pause" } else { ", talking" });
            println!("{what}: switched after {drains} drain(s) of 10 ms");
            assert!(drains <= at_most && drains >= at_least, "{what}: switched after {drains} drains, expected {at_least} to {at_most}");
        }
    }
}

/// `frames` 20 ms stereo Studio Mode packets of `signal` (right channel at 0.8x),
/// flagged `FLAG_STEREO`.
fn studio_packets(frames: usize, signal: fn(usize) -> i16) -> Vec<Vec<u8>> {
    use super::codec::{StereoOpusEncoder, STEREO_FRAME_SAMPLES};
    use super::pipeline::FLAG_STEREO;
    let enc = StereoOpusEncoder::new_studio(128_000).unwrap();
    (0..frames)
        .map(|f| {
            let mut pcm = [0i16; STEREO_FRAME_SAMPLES];
            for (i, pair) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let s = signal(f * FRAME_SIZE + i);
                pair[0] = s;
                pair[1] = (s as f32 * 0.8) as i16;
            }
            let mut opus = [0u8; MAX_OPUS_FRAME_SIZE];
            let n = enc.encode(&pcm, &mut opus).unwrap();
            let mut flagged = vec![FLAG_STEREO];
            flagged.extend_from_slice(&opus[..n]);
            flagged
        })
        .collect()
}

/// Decision a6: switching "Ignore spatial position for Studio Mode" while a
/// Studio Mode talker plays with Spatial Audio on, both ways, talking and in
/// a pause, at 48 kHz and 44.1 kHz, fades out and back in without a step.
#[test]
fn switching_the_studio_setting_is_clean_at_every_rate() {
    for rate in RATES {
        let per_step = rate as usize / 50;
        let fresh = fresh_start_step(rate, true);
        for to_ignore in [false, true] {
            for mic in [Mic::Talking, Mic::Silent] {
                for at in [90usize, 91, 92, 93, 94] {
                    let what = format!(
                        "{rate} Hz, Studio talker, spatial_ignore_studio {} at step {at} ({})",
                        if to_ignore { "on" } else { "off" },
                        if mic == Mic::Talking { "talking" } else { "in a pause" }
                    );
                    let mut rx = RateRx::new(rate);
                    rx.ignore_studio = !to_ignore;
                    let mut tx = Talker::new(true);
                    tx.run(&mut rx, at - 20, true);
                    tx.set_mic(mic);
                    tx.run(&mut rx, 20, true);
                    rx.ignore_studio = to_ignore;
                    tx.set_mic(Mic::Talking);
                    tx.run(&mut rx, 80, true);
                    let heard = rx.left();
                    assert!(
                        heard[heard.len() - 20 * per_step..].iter().any(|s| s.abs() > 0.05),
                        "{what}: the talker is heard after the switch"
                    );
                    assert_clean(
                        &heard,
                        &[(at - 40) * per_step..(at - 22) * per_step, heard.len() - 40 * per_step..heard.len()],
                        fresh,
                        &what,
                    );
                }
            }
        }
    }
}

/// Decision a6: after switching "Ignore spatial position for Studio Mode" once
/// or twice while a Studio Mode talker plays with Spatial Audio on, from 400 ms
/// after the last switch on the device is handed the exact samples (both ears)
/// of a listener that had the final setting from the start, and not those of a
/// listener that had the other setting (so an engine that ignored the setting
/// fails here: review of a6), the talker placed exactly when the setting is off.
#[test]
fn the_studio_setting_switch_ends_as_if_the_path_had_started_that_way() {
    let packets = studio_packets(300, swung_tone);
    for rate in RATES {
        let per_step = rate as usize / 50;
        for settings in [[false, true, true], [true, false, false], [true, false, true], [false, true, false]] {
            let setting_at = |k: usize| if k < 100 { settings[0] } else if k < 160 { settings[1] } else { settings[2] };
            let last_switch = if settings[1] != settings[2] { 160 } else { 100 };
            let mut switched = RateRx::new(rate);
            let mut reference = RateRx::new(rate);
            reference.ignore_studio = settings[2];
            let mut other = RateRx::new(rate);
            other.ignore_studio = !settings[2];
            for (k, p) in packets.iter().enumerate() {
                switched.ignore_studio = setting_at(k);
                for rx in [&mut switched, &mut reference, &mut other] {
                    rx.deliver(k as u16, p);
                    rx.play(true);
                }
            }
            let from = (last_switch + 20) * per_step;
            let what = format!("{rate} Hz, spatial_ignore_studio {settings:?}");
            let lag = exact_lag(&switched.out, &reference.out, from, switched.out.len(), 4 * per_step as i64);
            println!("{what}: matches reference from 400 ms after last switch at lag {lag:?}");
            assert!(lag.is_some(), "{what}: after the switch the peer isn't played as a path started that way");
            assert_eq!(switched.peer().ring_spatial(), !settings[2], "{what}: placed exactly when the setting is off");
            assert_eq!(other.peer().ring_spatial(), settings[2], "{what}: the other setting's listener");
            let as_other = exact_lag(&switched.out, &other.out, from, switched.out.len(), 4 * per_step as i64);
            assert!(as_other.is_none(), "{what}: the two settings sound the same (lag {as_other:?}): the comparison proves nothing");
        }
    }
}

/// Decision a6, rule 5: "Ignore spatial position for Studio Mode" switched
/// while a Studio Mode talker is in a pause (its talkspurt played out) is made
/// at the first drain; while it talks, the change waits for the faded frame to
/// play out (`layout_step`), both ways, at both rates.
#[test]
fn the_studio_setting_waits_only_when_there_is_something_to_fade() {
    for rate in RATES {
        for pause in [true, false] {
            for to_ignore in [true, false] {
                let what = format!(
                    "{rate} Hz, setting {} {}",
                    if to_ignore { "on" } else { "off" },
                    if pause { "in a pause" } else { "while talking" }
                );
                let mut rx = RateRx::new(rate);
                rx.ignore_studio = !to_ignore;
                let mut tx = Talker::new(true);
                tx.run(&mut rx, 60, true);
                if pause {
                    tx.set_mic(Mic::Silent);
                    tx.run(&mut rx, 30, true);
                }
                assert_eq!(rx.peer().ring_spatial(), to_ignore, "{what}: placed before the switch exactly when the setting was off");
                rx.ignore_studio = to_ignore;
                let mut steps = 0;
                while rx.peer().ring_spatial() == to_ignore && steps < 20 {
                    tx.step(&mut rx, true);
                    steps += 1;
                }
                println!("{what}: switched after {steps} step(s) of 20 ms");
                if pause {
                    assert_eq!(steps, 1, "{what}: nothing to fade, yet the change waited");
                } else {
                    assert!((2..=5).contains(&steps), "{what}: switched after {steps} steps, expected 2 to 5 (the fade played out first)");
                }
            }
        }
    }
}

/// Decision a6: switching "Ignore spatial position for Studio Mode" while a
/// mono talker plays with Spatial Audio on leaves the mono talker completely
/// untouched (sample-identical in both ears, no fade).
#[test]
fn the_studio_setting_leaves_mono_talkers_alone() {
    let packets = voice_packets(240, swung_tone);
    for rate in RATES {
        let mut switched = RateRx::new(rate);
        let mut steady = RateRx::new(rate);
        steady.ignore_studio = false;
        for (k, p) in packets.iter().enumerate() {
            switched.ignore_studio = matches!(k, 40..80 | 120..160 | 200..220);
            switched.deliver(k as u16, p);
            switched.play(true);
            steady.deliver(k as u16, p);
            steady.play(true);
        }
        assert!(switched.out.iter().any(|f| f.0.abs() > 0.05), "{rate} Hz: mono talker was heard");
        assert_eq!(switched.out, steady.out, "{rate} Hz: switching ignore_studio touched a mono talker");
    }
}

/// Decision a6: a talker switching Studio Mode on and off while the listener
/// has Spatial Audio on and `spatial_ignore_studio` on changes format and
/// placement at the same packet (one fade-out, gap, fade-in), clean across all
/// `Closing` cases and matching a fresh listener from the new talkspurt on.
#[test]
fn a_studio_switch_with_spatial_audio_on_is_one_fade() {
    for rate in RATES {
        let per_step = rate as usize / 50;
        let fresh = fresh_start_step(rate, true).max(fresh_start_step(rate, false));
        // Cleanliness both ways, across every Closing mode and capture gap.
        for closing in [Closing::Arrives, Closing::Lost, Closing::NotSent] {
            for to_studio in [true, false] {
                for at in [90usize, 91, 93] {
                    for gap in [0usize, 1, 3] {
                        let what = format!(
                            "{rate} Hz, Spatial+ignore on, Studio Mode {} at step {at}, closing {closing:?}, {} ms gap",
                            if to_studio { "on" } else { "off" },
                            gap * 20
                        );
                        let mut rx = RateRx::new(rate);
                        rx.ignore_studio = true;
                        let mut tx = Talker::new(!to_studio);
                        tx.closing = closing;
                        tx.run(&mut rx, at, true);
                        tx.switch_studio_spatial(&mut rx, to_studio, gap, true);
                        tx.run(&mut rx, 80, true);
                        let heard = rx.left();
                        assert!(
                            heard[heard.len() - 20 * per_step..].iter().any(|s| s.abs() > 0.05),
                            "{what}: the talker is heard after the switch"
                        );
                        assert_eq!(rx.peer().is_wire_stereo(), to_studio, "{what}: format switched");
                        assert_eq!(rx.peer().ring_spatial(), !to_studio, "{what}: spatial followed format");
                        assert_clean(
                            &heard,
                            &[(at - 40) * per_step..(at - 22) * per_step, heard.len() - 40 * per_step..heard.len()],
                            fresh,
                            &what,
                        );
                    }
                }
            }
        }
        // Sample-exact against a fresh listener from the new talkspurt on (one fade,
        // no second switch or leftover state), switching into Studio and back out.
        for (closing, gap) in [
            (Closing::Arrives, 0),
            (Closing::Arrives, 1),
            (Closing::Lost, 1),
            (Closing::NotSent, 0),
            (Closing::NotSent, 3),
        ] {
            // Mono -> Studio -> Mono -> Studio (new Studio encoder matches fresh listener).
            let mut a = RateRx::new(rate);
            let mut b = RateRx::new(rate);
            a.ignore_studio = true;
            b.ignore_studio = true;
            let mut ears = Both { a, b, b_listens: false };
            let mut tx = Talker::new(false);
            tx.run(&mut ears, 60, true);
            tx.switch_studio_spatial(&mut ears, true, 1, true);
            tx.run(&mut ears, 60, true);
            tx.closing = closing;
            tx.switch_studio_spatial(&mut ears, false, 1, true);
            tx.run(&mut ears, 60, true);
            tx.closing = closing;
            tx.switch_studio_spatial(&mut ears, true, gap, true);
            ears.b_listens = true;
            let start = ears.a.out.len() - gap * 2 * ears.a.pull;
            tx.run(&mut ears, 120, true);
            let what = format!("{rate} Hz, Spatial+ignore on, mono->Studio ({closing:?}, {} ms gap)", gap * 20);
            let (fa, fb) = (
                new_talkspurt(&ears.a.out, start).expect("a heard Studio"),
                new_talkspurt(&ears.b.out, start).expect("b heard Studio"),
            );
            let n = 80 * per_step;
            let differ = (0..n).filter(|&i| ears.a.out[fa + i] != ears.b.out[fb + i]).count();
            assert_eq!(differ, 0, "{what}: {differ} of {n} frames differ from a fresh listener");

            // Studio -> Mono (fresh mono encoder matches fresh listener).
            let mut a = RateRx::new(rate);
            let mut b = RateRx::new(rate);
            a.ignore_studio = true;
            b.ignore_studio = true;
            let mut ears = Both { a, b, b_listens: false };
            let mut tx = Talker::new(true);
            tx.run(&mut ears, 60, true);
            tx.closing = closing;
            tx.switch_studio_spatial(&mut ears, false, gap, true);
            ears.b_listens = true;
            let start = ears.a.out.len() - gap * 2 * ears.a.pull;
            tx.run(&mut ears, 120, true);
            let what = format!("{rate} Hz, Spatial+ignore on, Studio->mono ({closing:?}, {} ms gap)", gap * 20);
            let (fa, fb) = (
                new_talkspurt(&ears.a.out, start).expect("a heard mono"),
                new_talkspurt(&ears.b.out, start).expect("b heard mono"),
            );
            let differ = (0..n).filter(|&i| ears.a.out[fa + i] != ears.b.out[fb + i]).count();
            assert_eq!(differ, 0, "{what}: {differ} of {n} frames differ from a fresh listener");
        }
    }
}
