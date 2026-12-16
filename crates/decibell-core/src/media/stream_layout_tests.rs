//! "Stereo stream audio" switched while a stream plays (audit 2, C-44): the
//! stream ring changes between mono and interleaved stereo. A stream of
//! 440 Hz on the left and 660 Hz on the right, through the stream mix
//! (`drain_streams`) and the main output's mix (`OutputMix`) at 48 kHz and at
//! 44.1 kHz, the switch made at every phase of the ring (a callback of every
//! third size from 1 frame to a device period just before it): after a switch on each
//! ear holds its own tone and never the other's (no pair swapped or split);
//! after a switch off both ears hold the same samples; and nothing at the
//! switch steps beyond what the steady sound does.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use ringbuf::traits::Split;
use ringbuf::{HeapCons, HeapProd, HeapRb};

use super::audio_device::{OutputCtl, OutputMix, OutputPullStats, PeerList};
use super::click_tests::max_step;
use super::codec::{StereoOpusDecoder, StereoOpusEncoder, FRAME_SIZE, MAX_OPUS_FRAME_SIZE, STEREO_FRAME_SAMPLES};
use super::cue::CueBus;
use super::peer::PeerAudio;
use super::pipeline::{peer_key, PeerKey, StreamDucker, StreamOut, StreamRing, StreamTick};

const LEFT_HZ: f64 = 440.0;
const RIGHT_HZ: f64 = 660.0;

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

/// A watched stream's sound into the stream ring, the main output playing it.
struct Rig {
    rate: u32,
    peers: HashMap<PeerKey, PeerAudio>,
    out: StreamOut,
    ducker: StreamDucker,
    prod: Mutex<HeapProd<f32>>,
    cons: Arc<Mutex<HeapCons<f32>>>,
    flag: Arc<AtomicBool>,
    mix: OutputMix,
    _cues: Arc<CueBus>,
    enc: StereoOpusEncoder,
    t0: Instant,
    step: u32,
    pull: usize,
    /// Frames the device is owed (it pulls `pull` at a time).
    due: usize,
    heard: Vec<(f32, f32)>,
}

impl Rig {
    fn new(rate: u32) -> Rig {
        let (prod, cons) = HeapRb::<f32>::new(FRAME_SIZE * 48).split();
        let cons = Arc::new(Mutex::new(cons));
        let flag = Arc::new(AtomicBool::new(true));
        let list: PeerList = Arc::new(ArcSwap::from_pointee(Vec::new()));
        let ctl = OutputCtl::new(rate);
        let (cues, voices) = CueBus::new(rate, std::thread::current(), u64::MAX);
        let mix = OutputMix::new(2, list, Some((Arc::clone(&cons), Arc::clone(&flag))), Arc::new(OutputPullStats::new(None)), ctl, voices);
        let t0 = Instant::now();
        let mut peer = PeerAudio::new("303".into(), rate, t0);
        peer.stream_audio_decoder = Some(StereoOpusDecoder::new().unwrap());
        peer.stream_jitter.set_hard_excess(3);
        let peers = [(peer_key("303"), peer)].into_iter().collect();
        let mut out = StreamOut::new(rate);
        // Start this test in mono so it exercises mono → stereo → mono transitions.
        out.set_stereo_wanted(false);
        Rig {
            rate,
            peers,
            out,
            ducker: StreamDucker::new(),
            prod: Mutex::new(prod),
            cons,
            flag,
            mix,
            _cues: cues,
            enc: StereoOpusEncoder::new(128_000).unwrap(),
            t0,
            step: 0,
            pull: (rate / 100) as usize,
            due: 0,
            heard: Vec::new(),
        }
    }

    /// The device pulls `frames` now.
    fn callback(&mut self, frames: usize) {
        let mut buf = vec![0f32; 2 * frames];
        self.mix.render(&mut buf);
        self.heard.extend(buf.as_chunks::<2>().0.iter().map(|f| (f[0], f[1])));
    }

    /// 20 ms: the stream's packet arrives, and twice a drain and 10 ms of the
    /// device's clock.
    fn step(&mut self) {
        let mut pcm = [0i16; STEREO_FRAME_SAMPLES];
        for (i, lr) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let t = (self.step as usize * FRAME_SIZE + i) as f64 / 48_000.0;
            lr[0] = ((2.0 * std::f64::consts::PI * LEFT_HZ * t).sin() * 8_000.0) as i16;
            lr[1] = ((2.0 * std::f64::consts::PI * RIGHT_HZ * t).sin() * 8_000.0) as i16;
        }
        let mut opus = [0u8; MAX_OPUS_FRAME_SIZE];
        let n = self.enc.encode(&pcm, &mut opus).unwrap();
        let at = self.t0 + Duration::from_millis(20) * self.step;
        let peer = self.peers.get_mut(&peer_key("303")).unwrap();
        peer.stream_jitter.push_slice_at(self.step as u16, &opus[..n], at, false);
        for half in 0..2u32 {
            let now = at + Duration::from_millis(10) * half;
            self.tick(now);
            self.due += self.rate as usize / 100;
            while self.due >= self.pull {
                self.callback(self.pull);
                self.due -= self.pull;
            }
        }
        self.step += 1;
    }

    /// The loop's stream half (`stream_tick`, `run_audio_pipeline`'s own).
    fn tick(&mut self, now: Instant) {
        super::pipeline::stream_tick(
            &mut self.peers,
            &mut self.out,
            &StreamRing { prod: &self.prod, cons: &self.cons, stereo: &self.flag },
            &StreamTick { now, ring_paced: true, pull_frames: self.pull, rate: self.rate, volume: 1.0, any_remote_speaking: false },
            &mut self.ducker,
        );
    }

    /// "Stereo stream audio" switched, as the loop's `SetStreamStereo` does it.
    fn switch(&mut self, stereo: bool) {
        self.out.set_stereo_wanted(stereo);
    }
}

/// Each ear's level of the two tones over `frames`: [[L 440, L 660], [R 440, R 660]].
fn ears(heard: &[(f32, f32)], rate: u32) -> [[f64; 2]; 2] {
    let (l, r): (Vec<f32>, Vec<f32>) = heard.iter().copied().unzip();
    [&l, &r].map(|ch| [tone_db(ch, LEFT_HZ, rate), tone_db(ch, RIGHT_HZ, rate)])
}

#[test]
fn switching_stereo_stream_audio_never_swaps_or_splits_a_pair() {
    let mut all = Vec::new();
    for rate in [48_000u32, 44_100] {
        let per_step = rate as usize / 50;
        let mut failures = Vec::new();
        // Every third offset over a device period (both parities): every
        // phase of the ring against the pulls. (A callback longer than what
        // the ring holds would underrun it, a step of its own.)
        let offsets: Vec<usize> = (1..=rate as usize / 100).step_by(3).collect();
        for &offset in &offsets {
            let what = format!("{rate} Hz, the switch {offset} frames into the device's clock");
            let mut rig = Rig::new(rate);
            for _ in 0..30 {
                rig.step();
            }
            // A callback of `offset` frames just before the switch: every
            // phase of what the ring holds against the device's pulls.
            rig.callback(offset);
            let on_at = rig.heard.len();
            rig.switch(true);
            for _ in 0..30 {
                rig.step();
            }
            let off_at = rig.heard.len();
            rig.switch(false);
            for _ in 0..20 {
                rig.step();
            }
            // Stereo, from 200 ms after the switch on: each ear its own tone,
            // in every 100 ms.
            for w in (on_at + 10 * per_step..off_at - 5 * per_step).step_by(5 * per_step) {
                let e = ears(&rig.heard[w..w + 5 * per_step], rate);
                if !(e[0][0] - e[0][1] >= 30.0 && e[1][1] - e[1][0] >= 30.0) {
                    failures.push(format!("{what}: stereo, at {} ms after the switch: left {:.1} / {:.1} dB, right {:.1} / {:.1} dB (440 / 660 Hz)", (w - on_at) * 1000 / rate as usize, e[0][0], e[0][1], e[1][0], e[1][1]));
                    break;
                }
            }
            // Mono again, from 200 ms after the switch off: both ears the same
            // samples, holding both tones.
            let mono = &rig.heard[off_at + 10 * per_step..];
            if let Some(i) = mono.iter().position(|f| f.0 != f.1) {
                failures.push(format!("{what}: mono again, but the ears differ {} ms after the switch", (i + 10 * per_step) * 1000 / rate as usize));
            }
            // Nothing at either switch beyond the steady sound's steps.
            let steady = max_step(&rig.heard[20 * per_step..on_at].iter().map(|f| f.0).collect::<Vec<_>>()).0;
            for (at, name) in [(on_at, "on"), (off_at, "off")] {
                for ear in 0..2 {
                    let ch: Vec<f32> = rig.heard[at - 2 * per_step..at + 10 * per_step].iter().map(|f| if ear == 0 { f.0 } else { f.1 }).collect();
                    let (step, k) = max_step(&ch);
                    if step > 1.6 * steady + 4.0 / 32768.0 {
                        failures.push(format!("{what}: switched {name}: a step of {step:.4} in the {} ear {} ms from the switch (steady {steady:.4})", if ear == 0 { "left" } else { "right" }, (k as i64 - 2 * per_step as i64) * 1000 / rate as i64));
                    }
                }
            }
        }
        let count = |k: &str| failures.iter().filter(|f| f.contains(k)).count();
        println!(
            "{rate} Hz, {} offsets: {} with a tone in the wrong ear after the switch on, {} with the ears apart after the switch off, {} steps at a switch",
            offsets.len(),
            count("stereo, at"),
            count("ears differ"),
            count("a step of")
        );
        all.extend(failures);
    }
    assert!(all.is_empty(), "{} problems, the first: {}", all.len(), all.iter().take(6).cloned().collect::<Vec<_>>().join("; "));
}

/// The devices' half (audit 2, C-44): a stereo ring holding an odd number of
/// samples gives whole pairs only; the half pair waits for its other half
/// (taken alone it paired every later sample with the wrong one). The main
/// output's mix for the stream ring and a peer's voice ring, and the
/// separate stream output's.
#[test]
fn a_device_takes_a_stereo_ring_a_pair_at_a_time() {
    use ringbuf::traits::Producer;
    use super::audio_device::StreamMix;
    use super::peer::PeerOutput;
    let render = |mix: &mut OutputMix| {
        let mut buf = [0f32; 4];
        mix.render(&mut buf);
        [(buf[0], buf[1]), (buf[2], buf[3])]
    };
    let v = |x: i16| x as f32 / 32768.0;
    // The stream ring on the main output.
    let (prod, cons) = HeapRb::<f32>::new(64).split();
    let (prod, cons) = (Mutex::new(prod), Arc::new(Mutex::new(cons)));
    let flag = Arc::new(AtomicBool::new(true));
    let list: PeerList = Arc::new(ArcSwap::from_pointee(Vec::new()));
    let (_cues, voices) = CueBus::new(48_000, std::thread::current(), u64::MAX);
    let mut mix = OutputMix::new(2, Arc::clone(&list), Some((Arc::clone(&cons), Arc::clone(&flag))), Arc::new(OutputPullStats::new(None)), OutputCtl::new(48_000), voices);
    prod.lock().unwrap().push_slice(&[v(100), v(200), v(300)]);
    assert_eq!(render(&mut mix), [(v(100), v(200)), (0.0, 0.0)], "the stream ring: one pair, the half pair left");
    prod.lock().unwrap().push_slice(&[v(400), v(500), v(600)]);
    assert_eq!(render(&mut mix), [(v(300), v(400)), (v(500), v(600))], "the stream ring: the half pair whole");
    // A peer's voice ring, stereo (Spatial Audio, Studio Mode).
    let (mut vprod, vcons) = HeapRb::<f32>::new(64).split();
    let voice = PeerOutput { username: "7".into(), cons: Arc::new(Mutex::new(vcons)), stereo: Arc::new(AtomicBool::new(true)) };
    list.store(Arc::new(vec![voice]));
    flag.store(false, std::sync::atomic::Ordering::Release);
    vprod.push_slice(&[v(1000), v(2000), v(3000)]);
    assert_eq!(render(&mut mix), [(v(1000), v(2000)), (0.0, 0.0)], "a voice ring: one pair, the half pair left");
    vprod.push_slice(&[v(4000)]);
    assert_eq!(render(&mut mix)[0], (v(3000), v(4000)), "a voice ring: the half pair whole");
    // The separate stream output.
    let (prod, cons) = HeapRb::<f32>::new(64).split();
    let (prod, cons) = (Mutex::new(prod), Arc::new(Mutex::new(cons)));
    let mut sep = StreamMix::new(2, Arc::clone(&cons), Arc::new(AtomicBool::new(true)), Arc::new(OutputPullStats::new(None)), OutputCtl::new(48_000));
    prod.lock().unwrap().push_slice(&[v(7), v(8), v(9)]);
    let mut buf = [0f32; 4];
    sep.render(&mut buf);
    assert_eq!(buf, [v(7), v(8), 0.0, 0.0], "the separate stream output: one pair, the half pair left");
    prod.lock().unwrap().push_slice(&[v(10)]);
    sep.render(&mut buf);
    assert_eq!((buf[0], buf[1]), (v(9), v(10)), "the separate stream output: the half pair whole");
}
