//! What the sample-exact voice tests share (audit 2, C-20 / C-27 / C-40):
//! references written from the features' descriptions, libopus itself as the
//! codec reference, and a listener that runs the real receive path (sealed or
//! plain datagrams → `on_voice_datagram` → `drain_peer_voice` → each peer's
//! ring → `OutputMix`) the way the pipeline drives it, without devices, and
//! records what the mix took from each peer's ring at every output frame.
//!
//! "Sample-exact" here: the tests compute, by their own route, the exact i16
//! each ring must hold and the exact f32 the mix must hand the device, and
//! compare every sample for equality (no tolerance), except where noted.

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use ringbuf::traits::{Consumer, Observer};

use super::audio_device::{OutputCtl, OutputMix, OutputPullStats, PeerList};
use super::codec::{FRAME_SIZE, STEREO_FRAME_SAMPLES};
use super::cue::CueBus;
use super::frame_crypto::SharedKeyRing;
use super::peer::{PeerAudio, PeerOutput};
use super::pipeline::{
    drain_peer_voice, low_water_samples, on_voice_datagram, peer_key, Datagram, PeerKey, VoiceDrain, VoiceEvent, VoiceRx,
};

// ── References written from the descriptions ────────────────────────────────

/// The output limiter as `audio_device::soft_clip`'s description has it:
/// exactly unity up to 0.75, then a soft knee toward ±1 that is C1 at the
/// knee: 0.75 + 0.25 · over / (over + 0.25).
pub(crate) fn soft_clip_ref(x: f32) -> f32 {
    const KNEE: f32 = 0.75;
    const ROOM: f32 = 1.0 - KNEE;
    if x.abs() <= KNEE {
        return x;
    }
    let over = x.abs() - KNEE;
    let y = KNEE + ROOM * (over / (over + ROOM));
    if x < 0.0 { -y } else { y }
}

/// The capture safety limiter (`soft_input_limit`): unity up to 0.85, the same
/// knee shape above.
pub(crate) fn soft_input_limit_ref(x: f32) -> f32 {
    const KNEE: f32 = 0.85;
    const ROOM: f32 = 1.0 - KNEE;
    if x.abs() <= KNEE {
        return x;
    }
    let over = x.abs() - KNEE;
    let y = KNEE + ROOM * (over / (over + ROOM));
    if x < 0.0 { -y } else { y }
}

/// A sample of a ring as a peer frame is pushed: the per-user gain applied to
/// the decoded i16 (scaled by 1 / 32768), the limiter, then back to i16 at
/// 32767 (`PeerAudio::push_voice_frame` / `push_stereo_voice_frame`).
pub(crate) fn ring_sample(x: f32) -> i16 {
    (soft_clip_ref(x) * 32767.0) as i16
}

/// The rms level a frame is gated on (dBFS; −96 for digital silence).
pub(crate) fn level_db(frame: &[i16]) -> f64 {
    let sum: f64 = frame.iter().map(|&s| (s as f64) * (s as f64)).sum();
    let rms = (sum / frame.len() as f64).sqrt();
    if rms > 0.0 { 20.0 * (rms / 32768.0).log10() } else { -96.0 }
}

/// libopus itself, called directly (not through `codec.rs`): the reference
/// every received frame is compared with.
pub(crate) struct LibOpus {
    dec: audiopus::coder::Decoder,
    channels: usize,
}

impl LibOpus {
    pub fn mono() -> Self {
        LibOpus {
            dec: audiopus::coder::Decoder::new(audiopus::SampleRate::Hz48000, audiopus::Channels::Mono).unwrap(),
            channels: 1,
        }
    }

    pub fn stereo() -> Self {
        LibOpus {
            dec: audiopus::coder::Decoder::new(audiopus::SampleRate::Hz48000, audiopus::Channels::Stereo).unwrap(),
            channels: 2,
        }
    }

    /// One 20 ms frame, interleaved when stereo.
    pub fn decode(&mut self, opus: &[u8]) -> Vec<i16> {
        let mut out = vec![0i16; FRAME_SIZE * self.channels];
        let packet = audiopus::packet::Packet::try_from(opus).unwrap();
        let signals = audiopus::MutSignals::try_from(&mut out[..]).unwrap();
        let n = self.dec.decode(Some(packet), signals, false).unwrap();
        assert_eq!(n, FRAME_SIZE);
        out
    }
}

/// A voice packet as the receiver sees it: its flags byte and Opus payload.
#[derive(Clone)]
pub(crate) struct Sent {
    pub flags: u8,
    pub opus: Vec<u8>,
}

/// The frames a receiver plays for one talkspurt of `packets` (in order, none
/// lost), each as the receive path shapes it before the per-user gain, from
/// the path's rules: a voice frame followed by a silence-flagged one fades
/// out across the frame (g = 1 − i / 960 per sample or per L/R pair); the
/// flagged frames after such a fade play as silence; everything else is the
/// decoder's output untouched. `decode` is libopus.
pub(crate) fn shaped_frames(packets: &[Sent], decode: &mut LibOpus) -> Vec<Vec<i16>> {
    const SILENCE: u8 = super::pipeline::FLAG_SILENCE;
    let ch = decode.channels;
    let mut faded = false;
    let mut out = Vec::with_capacity(packets.len());
    for (j, p) in packets.iter().enumerate() {
        let mut pcm = decode.decode(&p.opus);
        let is_silence = p.flags & SILENCE != 0;
        let next_silence = packets.get(j + 1).map(|n| n.flags & SILENCE != 0);
        if !is_silence && next_silence == Some(true) {
            for (i, frame) in pcm.chunks_exact_mut(ch).enumerate() {
                let g = 1.0 - i as f32 / FRAME_SIZE as f32;
                for s in frame {
                    *s = (*s as f32 * g) as i16;
                }
            }
            faded = true;
        } else if is_silence {
            if faded {
                pcm.iter_mut().for_each(|s| *s = 0);
            }
        } else {
            faded = false;
        }
        out.push(pcm);
    }
    out
}

/// A shaped frame at the per-user `gain` as f32 (× 1 / 32768), the first
/// frame of a talkspurt faded in across the whole frame (× i / 960 per
/// sample or pair), as the receive path hands it on (to the spatializer, or
/// straight to the ring).
pub(crate) fn gained(frame: &[i16], gain: f32, channels: usize, first: bool) -> Vec<f32> {
    let mut f: Vec<f32> = frame.iter().map(|&s| (s as f32 / 32768.0) * gain).collect();
    if first {
        for (i, fr) in f.chunks_exact_mut(channels).enumerate() {
            let g = i as f32 / FRAME_SIZE as f32;
            for s in fr {
                *s *= g;
            }
        }
    }
    f
}

// ── The listener ────────────────────────────────────────────────────────────

/// Our side of a channel: datagrams in, the device's two channels out.
pub(crate) struct Listener {
    pub peers: HashMap<PeerKey, PeerAudio>,
    list: PeerList,
    mix: OutputMix,
    pub pull: Arc<OutputPullStats>,
    _cues: Arc<CueBus>,
    ring: Option<SharedKeyRing>,
    self_key: PeerKey,
    event_tx: mpsc::Sender<VoiceEvent>,
    _event_rx: mpsc::Receiver<VoiceEvent>,
    pub user_volumes: HashMap<String, f32>,
    pub spatial: bool,
    pub positions: HashMap<String, [f32; 2]>,
    t0: Instant,
    step: u32,
    low_water: usize,
    prime: usize,
    /// Every frame the device got: (channel 0, channel 1).
    pub out: Vec<(f32, f32)>,
    /// Per peer: what the mix took from its ring at each output frame
    /// (L, R; a mono ring gives the same sample to both), None while it gave
    /// nothing.
    pub played: HashMap<String, Vec<Option<(i16, i16)>>>,
    /// Per peer: the spatial target each decoded frame was processed at.
    pub decoded_at: HashMap<String, Vec<[f32; 2]>>,
}

/// The device pulls 10 ms per callback (`DEVICE_BUFFER_MS` is 40, callbacks
/// of 480 frames at 48 kHz on this machine), the loop drains before each.
const PULL: usize = 480;

impl Listener {
    pub fn new(ring: Option<SharedKeyRing>, me: &str) -> Self {
        let list: PeerList = Arc::new(ArcSwap::from_pointee(Vec::new()));
        let ctl = OutputCtl::new(48_000);
        let (cues, voices) = CueBus::new(48_000, std::thread::current(), u64::MAX);
        let pull = Arc::new(OutputPullStats::new(None));
        let mix = OutputMix::new(2, Arc::clone(&list), None, Arc::clone(&pull), ctl, voices);
        let (event_tx, event_rx) = mpsc::channel();
        // What the pipeline computes from the device's observed pull.
        let low_water = low_water_samples(PULL, 48_000, 1);
        let prime = (low_water + FRAME_SIZE - 1) / FRAME_SIZE + 1;
        Listener {
            peers: HashMap::new(),
            list,
            mix,
            pull,
            _cues: cues,
            ring,
            self_key: peer_key(me),
            event_tx,
            _event_rx: event_rx,
            user_volumes: HashMap::new(),
            spatial: false,
            positions: HashMap::new(),
            t0: Instant::now(),
            step: 0,
            low_water,
            prime,
            out: Vec::new(),
            played: HashMap::new(),
            decoded_at: HashMap::new(),
        }
    }

    /// One 20 ms tick of the loop: the datagrams that arrived, then twice a
    /// drain of every peer and a 10 ms device callback.
    pub fn step(&mut self, mut dgrams: Vec<Vec<u8>>) {
        let now = self.t0 + Duration::from_millis(20) * self.step;
        self.step += 1;
        for d in dgrams.iter_mut() {
            let rx = VoiceRx { ring: self.ring.as_ref(), self_key: &self.self_key, output_rate: 48_000, event_tx: &self.event_tx };
            if on_voice_datagram(d, &rx, &mut self.peers, &move || now) == Datagram::NewPeer {
                let snapshot: Vec<PeerOutput> = self.peers.values().map(|p| p.output_handle()).collect();
                self.list.store(Arc::new(snapshot));
            }
        }
        for _ in 0..2 {
            self.drain(now);
            self.render();
        }
    }

    fn drain(&mut self, now: Instant) {
        for peer in self.peers.values_mut() {
            let before = peer.ring_len();
            drain_peer_voice(
                peer,
                &mut VoiceDrain {
                    now,
                    ring_paced: true,
                    low_water: self.low_water,
                    prime: self.prime,
                    deafened: false,
                    output_volume: 1.0,
                    user_volumes: &self.user_volumes,
                    spatial_enabled: self.spatial,
                    spatial_positions: Some(&self.positions),
                    event_tx: &self.event_tx,
                    dump: None,
                },
            );
            let stereo = peer.output_handle().stereo.load(std::sync::atomic::Ordering::Acquire);
            let per_frame = if stereo { STEREO_FRAME_SAMPLES } else { FRAME_SIZE };
            let grown = peer.ring_len().saturating_sub(before);
            assert_eq!(grown % per_frame, 0, "{}: a partial frame in the ring", peer.name);
            let target = self.positions.get(peer.name.as_str()).copied().unwrap_or([0.0, 0.52]);
            let log = self.decoded_at.entry(peer.name.clone()).or_default();
            for _ in 0..grown / per_frame {
                log.push(target);
            }
        }
    }

    /// One device callback, and what each ring gave to it.
    fn render(&mut self) {
        let outputs: Vec<PeerOutput> = self.list.load().iter().cloned().collect();
        let mut before: Vec<(String, bool, Vec<i16>, usize)> = Vec::new();
        for p in &outputs {
            let cons = p.cons.lock().unwrap();
            let stereo = p.stereo.load(std::sync::atomic::Ordering::Acquire);
            let want = PULL * if stereo { 2 } else { 1 };
            let head: Vec<i16> = cons.iter().take(want).copied().collect();
            before.push((p.username.clone(), stereo, head, cons.occupied_len()));
        }
        let mut buf = vec![0f32; 2 * PULL];
        self.mix.render(&mut buf);
        let mut sums = vec![(0i32, 0i32); PULL];
        for (p, (name, stereo, head, occupied)) in outputs.iter().zip(before) {
            let left = p.cons.lock().unwrap().occupied_len();
            let taken = occupied - left;
            let frames = if stereo { taken / 2 } else { taken };
            // A peer's log starts with the frames rendered before it existed,
            // so offsets compare across peers.
            let log = self.played.entry(name.clone()).or_insert_with(|| vec![None; self.out.len()]);
            for (f, sum) in sums.iter_mut().enumerate() {
                if f < frames {
                    let (l, r) = if stereo { (head[2 * f], head[2 * f + 1]) } else { (head[f], head[f]) };
                    sum.0 += l as i32;
                    sum.1 += r as i32;
                    log.push(Some((l, r)));
                } else {
                    log.push(None);
                }
            }
        }
        // The mix: the rings' sum through the limiter, every frame exactly.
        for (f, (frame, sum)) in buf.chunks_exact(2).zip(&sums).enumerate() {
            let want = (soft_clip_ref(sum.0 as f32 / 32768.0), soft_clip_ref(sum.1 as f32 / 32768.0));
            assert_eq!((frame[0], frame[1]), want, "output frame {} (callback frame {f})", self.out.len());
            self.out.push((frame[0], frame[1]));
        }
    }

    /// What the mix took from `name`'s ring, in order, checked to be one run:
    /// nothing spliced in, nothing skipped, from the first sample to the last.
    pub fn played_run(&self, name: &str) -> (usize, Vec<(i16, i16)>) {
        let log = &self.played[name];
        let start = log.iter().position(Option::is_some).expect("played something");
        let end = log.iter().rposition(Option::is_some).unwrap() + 1;
        assert!(log[start..end].iter().all(Option::is_some), "{name}: a gap inside the talkspurt");
        (start, log[start..end].iter().map(|s| s.unwrap()).collect())
    }
}

/// `want` (one entry per output frame) against what was played, sample for
/// sample: the first difference reported with its place.
#[track_caller]
pub(crate) fn assert_frames_eq(what: &str, got: &[(i16, i16)], want: &[(i16, i16)]) {
    if let Some(i) = got.iter().zip(want).position(|(g, w)| g != w) {
        panic!(
            "{what}: frame {i} (20 ms frame {}, sample {}): played {:?}, expected {:?}",
            i / FRAME_SIZE,
            i % FRAME_SIZE,
            got[i],
            want[i]
        );
    }
    assert_eq!(got.len(), want.len(), "{what}: {} frames played, {} expected", got.len(), want.len());
}

// ── Senders ──────────────────────────────────────────────────────────────────

/// One talkspurt as a sender puts it on the wire: `voice_frames` frames of
/// `sample(n)` (L, R; a mono sender takes L), then three silence-flagged
/// frames of silence. Stereo is Studio Mode's encoder and `FLAG_STEREO`.
pub(crate) fn encode_talkspurt(stereo: bool, voice_frames: usize, sample: impl Fn(usize) -> (i16, i16)) -> Vec<Sent> {
    use super::codec::{OpusEncoder, StereoOpusEncoder, MAX_OPUS_FRAME_SIZE};
    use super::pipeline::{FLAG_SILENCE, FLAG_STEREO};
    let mono = OpusEncoder::new(64_000).unwrap();
    let studio = StereoOpusEncoder::new_studio(256_000).unwrap();
    let mut out = Vec::new();
    for f in 0..voice_frames + 3 {
        let tail = f >= voice_frames;
        let mut opus = [0u8; MAX_OPUS_FRAME_SIZE];
        let n = if stereo {
            let mut pcm = [0i16; STEREO_FRAME_SAMPLES];
            if !tail {
                for (i, pair) in pcm.chunks_exact_mut(2).enumerate() {
                    let (l, r) = sample(f * FRAME_SIZE + i);
                    pair[0] = l;
                    pair[1] = r;
                }
            }
            studio.encode(&pcm, &mut opus).unwrap()
        } else {
            let mut pcm = [0i16; FRAME_SIZE];
            if !tail {
                for (i, s) in pcm.iter_mut().enumerate() {
                    *s = sample(f * FRAME_SIZE + i).0;
                }
            }
            mono.encode(&pcm, &mut opus).unwrap()
        };
        let flags = if stereo { FLAG_STEREO } else { 0 } | if tail { FLAG_SILENCE } else { 0 };
        out.push(Sent { flags, opus: opus[..n].to_vec() });
    }
    out
}

/// `sent` as a voice datagram from `from`: sealed under `ring` (a channel
/// session) or plain (a call), as the pipeline's `make_audio_packet` builds it.
pub(crate) fn voice_datagram(ring: Option<&super::frame_crypto::KeyRing>, from: &str, seq: u16, sent: &Sent) -> Vec<u8> {
    use super::frame_crypto::{AudioSealer, Kind, PACKET_TYPE_AUDIO_SEALED};
    use super::packet::UdpAudioPacket;
    let mut flagged = vec![sent.flags];
    flagged.extend_from_slice(&sent.opus);
    match ring {
        Some(r) => {
            let sealed = AudioSealer::new(Kind::Voice).seal(r, seq, &flagged).unwrap();
            UdpAudioPacket::new_typed(PACKET_TYPE_AUDIO_SEALED, from, seq, &sealed).unwrap().to_bytes()
        }
        None => UdpAudioPacket::new_audio(from, seq, &flagged).unwrap().to_bytes(),
    }
}

/// A broadband, speech-band test signal (several unrelated tones and a
/// pseudo-random component) at about −20 dBFS: every filter in a path shows.
pub(crate) fn rich(n: usize, seed: u32) -> i16 {
    let t = n as f64 / 48_000.0;
    let tau = 2.0 * std::f64::consts::PI;
    let mut x = 0.18 * (tau * (170.0 + seed as f64 * 13.0) * t).sin()
        + 0.10 * (tau * 730.0 * t + seed as f64).sin()
        + 0.07 * (tau * 2_310.0 * t).sin()
        + 0.05 * (tau * 6_100.0 * t + 1.0).sin();
    let mut h = (n as u32).wrapping_mul(0x9E37_79B9) ^ seed.wrapping_mul(0x85EB_CA6B);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    x += 0.04 * ((h & 0xffff) as f64 / 32768.0 - 1.0);
    (x * 32767.0) as i16
}

