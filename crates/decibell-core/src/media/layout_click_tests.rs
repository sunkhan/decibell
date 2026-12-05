//! Sample-exact click tests of a listener's ring changing layout (audit 2,
//! C-21, C-28): Studio Mode switched by the talker (their packets turn stereo
//! or back), Spatial Audio switched by the listener. Both used to empty the
//! peer's playback ring under its lock mid-wave, and Studio Mode left the
//! talkspurt open on the wire. Built on `click_tests.rs`' receiver (the real
//! `on_voice_datagram`, `drain_peer_voice`, `OutputMix` on a device thread),
//! with a sender that runs the pipeline's own capture, gate and encoders and,
//! at a Studio Mode switch, the loop's own `studio_switch`. The talker also
//! talks to the any-rate listener of `layout_rate_tests.rs` (`Ear`). The
//! measure is the largest step
//! between neighbouring samples the device was handed (channel 0), against
//! the largest the steady signal makes on each side of the switch.

use std::collections::HashMap;
use std::sync::Arc;

use ringbuf::traits::{Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use super::capture_chain::{rms_db, CaptureChain, StereoCaptureChain, StereoTxGate, TxGate};
use super::click_tests::{max_step, talker, Rx};
use super::codec::{OpusEncoder, StereoOpusEncoder, FRAME_SIZE, MAX_OPUS_FRAME_SIZE, STEREO_FRAME_SAMPLES};
use super::packet::UdpAudioPacket;
use super::pipeline::{
    drain_peer_voice, low_water_samples, on_voice_datagram, peer_key, studio_switch, Datagram, StudioSend, VoiceDrain,
    VoiceRx, FLAG_SILENCE, FLAG_STEREO,
};
use super::voice_gate::Gate as VoiceGate;

pub(crate) const PEER: &str = "202";

/// A listener the talker below talks to: a packet arrives, and the
/// listener's half of a 20 ms step (Spatial Audio on or off).
pub(crate) trait Ear {
    fn deliver(&mut self, seq: u16, flagged: &[u8]);
    fn play(&mut self, spatial: bool);
}

impl Ear for Rx {
    fn deliver(&mut self, seq: u16, flagged: &[u8]) {
        deliver(self, seq, flagged);
    }
    fn play(&mut self, spatial: bool) {
        play_step(self, spatial);
    }
}

/// A packet from the talker arrives now.
fn deliver(rx: &mut Rx, seq: u16, flagged: &[u8]) {
    let now = rx.now();
    let mut pkt = UdpAudioPacket::new_audio(PEER, seq, flagged).unwrap().to_bytes();
    let vrx = VoiceRx { ring: None, self_key: &peer_key("9"), output_rate: 48_000, event_tx: &rx.event_tx };
    if on_voice_datagram(&mut pkt, &vrx, &mut rx.peers, &move || now) == Datagram::NewPeer {
        let snapshot = rx.peers.values().map(|p| p.output_handle()).collect();
        rx.list.store(Arc::new(snapshot));
    }
}

/// The listener's half of a 20 ms step, Spatial Audio on or off: what is due
/// decoded into the ring, and the device pulls 20 ms.
fn play_step(rx: &mut Rx, spatial: bool) {
    let now = rx.now();
    let low_water = low_water_samples(rx.pull_frames, 48_000, 1);
    // Somewhere off-centre, so the two ears differ.
    let positions: HashMap<String, [f32; 2]> = [(PEER.to_string(), [-0.7, 0.4])].into_iter().collect();
    for peer in rx.peers.values_mut() {
        drain_peer_voice(peer, &mut VoiceDrain {
            now,
            ring_paced: true,
            low_water,
            prime: low_water.div_ceil(FRAME_SIZE) + 1,
            deafened: false,
            output_volume: 1.0,
            user_volumes: &rx.user_volumes,
            spatial_enabled: spatial,
            spatial_ignore_studio: rx.ignore_studio,
            spatial_positions: Some(&positions),
            event_tx: &rx.event_tx,
            dump: None,
        });
    }
    rx.device_clock();
    rx.step += 1;
}

/// The talker's microphone: the click tests' talker, or a pause (the
/// talker's level eased to nothing over 20 ms, and back: a source that stops
/// dead would be a step of its own).
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Mic {
    Talking,
    Silent,
}

/// What becomes of the frame that closes the talkspurt at a Studio Mode
/// switch (`studio_switch`'s closing frame).
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Closing {
    /// Sent and received.
    Arrives,
    /// Sent and lost on the way (its sequence number is missing).
    Lost,
    /// Never sent: a talker from before the closing frame (C-21's fix): the
    /// format just changes from one packet to the next.
    NotSent,
}

/// The talker's pipeline: the mono path (capture chain, transmit gate, voice
/// encoder) or Studio Mode's (stereo chain, stereo gate, studio encoder), as
/// `run_audio_pipeline` sends them, and its Studio Mode switch.
pub(crate) struct Talker {
    studio: bool,
    chain: CaptureChain,
    gate: TxGate,
    stereo_chain: StereoCaptureChain,
    stereo_gate: StereoTxGate,
    mono: OpusEncoder,
    stereo: Option<StereoOpusEncoder>,
    prod: HeapProd<i16>,
    cons: std::sync::Mutex<HeapCons<i16>>,
    mic: Mic,
    /// The level the microphone eases from, and the sample it started at.
    level_from: (f32, usize),
    pub at: usize,
    seq: u16,
    /// The microphone's signal at a sample (before the level).
    signal: fn(usize) -> i16,
    /// What happens to the closing frame of the next Studio Mode switch.
    pub closing: Closing,
}

impl Talker {
    pub(crate) fn new(studio: bool) -> Talker {
        Talker::with_signal(studio, |i| talker(i as f64 / 48_000.0))
    }

    pub(crate) fn with_signal(studio: bool, signal: fn(usize) -> i16) -> Talker {
        let (prod, cons) = HeapRb::<i16>::new(FRAME_SIZE * 96).split();
        Talker {
            studio,
            chain: CaptureChain::new(48_000),
            gate: TxGate::new(),
            stereo_chain: StereoCaptureChain::new(48_000, 1.0),
            stereo_gate: StereoTxGate::new(),
            mono: OpusEncoder::new(64_000).unwrap(),
            stereo: studio.then(|| StereoOpusEncoder::new_studio(128_000).unwrap()),
            prod,
            cons: std::sync::Mutex::new(cons),
            mic: Mic::Talking,
            level_from: (1.0, 0),
            at: 0,
            seq: 0,
            signal,
            closing: Closing::Arrives,
        }
    }

    fn level(&self, i: usize) -> f32 {
        let target = if self.mic == Mic::Talking { 1.0 } else { 0.0 };
        let (from, at) = self.level_from;
        let w = ((i.saturating_sub(at)) as f32 / FRAME_SIZE as f32).min(1.0);
        from + (target - from) * w
    }

    pub(crate) fn set_mic(&mut self, mic: Mic) {
        self.level_from = (self.level(self.at), self.at);
        self.mic = mic;
    }

    fn sample(&self, i: usize) -> i16 {
        ((self.signal)(i) as f32 * self.level(i)) as i16
    }

    fn send(&mut self, rx: &mut dyn Ear, payloads: Vec<Vec<u8>>) {
        for flagged in payloads {
            rx.deliver(self.seq, &flagged);
            self.seq = self.seq.wrapping_add(1);
        }
    }

    /// 20 ms at the microphone, sent as the pipeline sends it, and the listener's step.
    pub(crate) fn step(&mut self, rx: &mut dyn Ear, spatial: bool) {
        let mut opus = [0u8; MAX_OPUS_FRAME_SIZE];
        let mut flagged = [0u8; MAX_OPUS_FRAME_SIZE + 1];
        if self.studio {
            for _ in 0..FRAME_SIZE {
                let s = self.sample(self.at);
                // The right channel a little quieter: a real stereo source.
                let _ = self.prod.try_push(s);
                let _ = self.prod.try_push((s as f32 * 0.8) as i16);
                self.at += 1;
            }
            self.stereo_chain.pull(&mut self.cons.lock().unwrap());
            while let Some(mut frame) = self.stereo_chain.next_frame() {
                self.stereo_chain.process_raw(&mut frame);
                let level = rms_db(&frame);
                let tx = self.stereo_gate.step(&mut frame, level, -50.0, false, VoiceGate::Vad);
                let se = self.stereo.as_ref().unwrap();
                let flags = FLAG_STEREO | if tx.transmit_voice { 0 } else { FLAG_SILENCE };
                let frames: [Option<&[i16; STEREO_FRAME_SAMPLES]>; 2] =
                    [tx.pre_roll.as_ref(), (tx.transmit_voice || tx.tail_index.is_some()).then_some(&frame)];
                let mut payloads = Vec::new();
                for f in frames.into_iter().flatten() {
                    let n = se.encode(f, &mut opus).unwrap();
                    flagged[0] = flags;
                    flagged[1..1 + n].copy_from_slice(&opus[..n]);
                    payloads.push(flagged[..1 + n].to_vec());
                }
                self.send(rx, payloads);
            }
        } else {
            for _ in 0..FRAME_SIZE {
                let s = self.sample(self.at);
                let _ = self.prod.try_push(s);
                self.at += 1;
            }
            self.chain.pull(&mut self.cons.lock().unwrap());
            while let Some(mut frame) = self.chain.next_frame() {
                if self.gate.wants_processing(false) {
                    self.chain.process(&mut frame);
                }
                let level = rms_db(&frame);
                let tx = self.gate.step(&mut frame, level, -50.0, false, VoiceGate::Vad);
                let flags = if tx.transmit_voice { 0 } else { FLAG_SILENCE };
                let frames: [Option<&[i16; FRAME_SIZE]>; 2] =
                    [tx.pre_roll.as_ref(), (tx.transmit_voice || tx.tail_index.is_some()).then_some(&frame)];
                let mut payloads = Vec::new();
                for f in frames.into_iter().flatten() {
                    let n = self.mono.encode(f, &mut opus).unwrap();
                    flagged[0] = flags;
                    flagged[1..1 + n].copy_from_slice(&opus[..n]);
                    payloads.push(flagged[..1 + n].to_vec());
                }
                self.send(rx, payloads);
            }
        }
        rx.play(spatial);
    }

    pub(crate) fn run(&mut self, rx: &mut dyn Ear, steps: usize, spatial: bool) {
        for _ in 0..steps {
            self.step(rx, spatial);
        }
    }

    /// The pipeline's `SetStudioMode` (`studio_switch`, the loop's own): the
    /// talkspurt under way ends on the wire in the format being sent (its
    /// closing frame as `self.closing` says), the capture is reopened in the
    /// other one (`gap` steps in which nothing is captured), then the new path.
    pub(crate) fn switch_studio(&mut self, rx: &mut dyn Ear, studio: bool, gap: usize) -> Vec<Vec<u8>> {
        self.switch_studio_spatial(rx, studio, gap, false)
    }

    pub(crate) fn switch_studio_spatial(&mut self, rx: &mut dyn Ear, studio: bool, gap: usize, spatial: bool) -> Vec<Vec<u8>> {
        let mut out: Vec<Vec<u8>> = Vec::new();
        let new_encoder = studio.then(|| StereoOpusEncoder::new_studio(128_000).unwrap());
        let switched = studio_switch(
            studio,
            new_encoder,
            StudioSend {
                studio_mode: &mut self.studio,
                tx_gate: &mut self.gate,
                stereo_tx_gate: &mut self.stereo_gate,
                encoder: &self.mono,
                stereo_encoder: &mut self.stereo,
                muted: false,
                deafened: false,
                capture_cons: &self.cons,
                chain: &mut self.chain,
                stereo_chain: &mut self.stereo_chain,
            },
            &mut |flagged| out.push(flagged.to_vec()),
            // The microphone's samples written meanwhile are dropped with the ring.
            &mut || {},
        );
        assert!(switched, "Studio Mode switched");
        for flagged in out.clone() {
            match self.closing {
                Closing::Arrives => self.send(rx, vec![flagged]),
                Closing::Lost => self.seq = self.seq.wrapping_add(1),
                Closing::NotSent => {}
            }
        }
        for _ in 0..gap {
            rx.play(spatial);
            self.at += FRAME_SIZE;
        }
        out
    }

    /// A device callback's worth of microphone samples (`frames`) lands in
    /// the capture ring and isn't framed yet.
    pub(crate) fn capture_only(&mut self, frames: usize) {
        let channels = if self.studio { 2 } else { 1 };
        for _ in 0..frames * channels {
            let _ = self.prod.try_push(self.sample(self.at));
        }
    }

    /// What a switch leaves of the talker's sending: the capture ring empty,
    /// both gates shut (cutting them again finds nothing open), and whether
    /// it has a Studio Mode encoder.
    pub(crate) fn after_switch(&mut self) -> (bool, bool, bool) {
        use ringbuf::traits::Observer;
        let empty = self.cons.lock().unwrap().occupied_len() == 0;
        let shut = !self.gate.cut() && !self.stereo_gate.cut();
        (empty, shut, self.stereo.is_some())
    }
}

/// The largest step a talker of this path makes from its very first frame (a
/// fresh encoder and decoder, the talkspurt's fade-in), with no switch at all:
/// the first frames of Studio Mode's encoder carry codec noise up to about
/// twice the tone's own slope, which isn't the switch's.
fn fresh_start_step(studio: bool, spatial: bool) -> f32 {
    let mut rx = Rx::new();
    let mut tx = Talker::new(studio);
    tx.run(&mut rx, 40, spatial);
    max_step(&rx.heard()).0
}

/// No step in `heard` beyond what the steady signal itself makes, measured on
/// `steady` stretches (one each side of the switch: the paths differ) and on
/// a fresh start of the paths (`fresh`).
fn assert_clean(heard: &[f32], steady: &[std::ops::Range<usize>], fresh: f32, what: &str) {
    let own = steady.iter().map(|r| max_step(&heard[r.clone()]).0).fold(fresh, f32::max);
    let (step, at) = max_step(heard);
    assert!(own > 0.001, "{what}: nothing was heard in the steady stretches");
    assert!(
        step <= 1.6 * own + 4.0 / 32768.0,
        "{what}: a step of {:.4} ({:.0} of 32768) at sample {at}, where the steady signal's largest is {:.4}",
        step,
        step * 32768.0,
        own
    );
}

const STEP: usize = 960;

/// Audit 2, C-21: the talker switches Studio Mode, both ways, mid-word and
/// in a pause, the capture taking 0 to 3 steps to reopen. Before: the
/// talkspurt stayed open on the wire and each listener emptied the talker's
/// ring mid-wave when the first packet of the other format came in.
#[test]
fn switching_studio_mode_is_clean_at_the_listener() {
    let fresh = fresh_start_step(true, false).max(fresh_start_step(false, false));
    println!("a fresh talker's largest step: {fresh:.4}");
    for to_studio in [true, false] {
        for mic in [Mic::Talking, Mic::Silent] {
            for at in [90usize, 91, 93] {
                for gap in [0usize, 1, 3] {
                    let what = format!(
                        "Studio Mode {} at step {at} ({}), {} ms to reopen",
                        if to_studio { "on" } else { "off" },
                        if matches!(mic, Mic::Talking) { "talking" } else { "in a pause" },
                        gap * 20
                    );
                    let mut rx = Rx::new();
                    let mut tx = Talker::new(!to_studio);
                    tx.run(&mut rx, at - 20, false);
                    tx.set_mic(mic);
                    tx.run(&mut rx, 20, false);
                    tx.switch_studio(&mut rx, to_studio, gap);
                    tx.set_mic(Mic::Talking);
                    tx.run(&mut rx, 80, false);
                    let heard = rx.heard();
                    assert!(heard[heard.len() - 20 * STEP..].iter().any(|s| s.abs() > 0.1), "{what}: the talker is heard after the switch");
                    let switched = rx.peers[&peer_key(PEER)].is_wire_stereo();
                    assert_eq!(switched, to_studio, "{what}: the packets changed format");
                    assert_clean(&heard, &[(at - 40) * STEP..(at - 22) * STEP, heard.len() - 40 * STEP..heard.len()], fresh, &what);
                }
            }
        }
    }
}

/// Audit 2, C-28: the listener switches Spatial Audio, both ways, while the
/// peer talks and in a pause. Before: every peer's ring was emptied under its
/// lock the moment it changed (mono ↔ stereo), mid-wave.
#[test]
fn switching_spatial_audio_is_clean() {
    let fresh = fresh_start_step(false, true).max(fresh_start_step(false, false));
    for to_spatial in [true, false] {
        for mic in [Mic::Talking, Mic::Silent] {
            for at in [90usize, 91, 92, 93, 94] {
                let what = format!(
                    "Spatial Audio {} at step {at} ({})",
                    if to_spatial { "on" } else { "off" },
                    if matches!(mic, Mic::Talking) { "talking" } else { "in a pause" }
                );
                let mut rx = Rx::new();
                let mut tx = Talker::new(false);
                tx.run(&mut rx, at - 20, !to_spatial);
                tx.set_mic(mic);
                tx.run(&mut rx, 20, !to_spatial);
                tx.set_mic(Mic::Talking);
                tx.run(&mut rx, 80, to_spatial);
                let heard = rx.heard();
                assert!(heard[heard.len() - 20 * STEP..].iter().any(|s| s.abs() > 0.05), "{what}: the talker is heard after the switch");
                assert_clean(&heard, &[(at - 40) * STEP..(at - 22) * STEP, heard.len() - 40 * STEP..heard.len()], fresh, &what);
            }
        }
    }
}

/// The fade costs no more than it must: the ring waits a device period for
/// the callback's 5 ms fade, then switches; the talker's next frame fades in.
#[test]
fn a_layout_switch_waits_only_for_the_fade() {
    let mut rx = Rx::new();
    let mut tx = Talker::new(false);
    tx.run(&mut rx, 90, false);
    let before = rx.heard().len();
    tx.run(&mut rx, 1, true);
    assert!(!rx.peers[&peer_key(PEER)].ring_is_stereo(), "the switch waits for the faded frame to play");
    tx.run(&mut rx, 2, true);
    assert!(rx.peers[&peer_key(PEER)].ring_is_stereo(), "switched within three steps");
    tx.run(&mut rx, 10, true);
    let heard = rx.heard();
    let gap = heard[before..before + 10 * STEP].iter().filter(|s| **s == 0.0).count();
    println!("spatial on while talking: {:.1} ms of silence between the fade-out and the fade-in", gap as f64 / 48.0);
    assert!(gap > 0 && gap < 3 * STEP, "a short gap ({gap} samples)");
}

