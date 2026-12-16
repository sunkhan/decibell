//! The stream mix (`drain_streams`, section 4b), sample by sample: audit 2, D-15.
//!
//! - One stream: what reaches the stream ring is exactly what the per-peer
//!   drain pushed before the mix (a frozen copy of it below), through
//!   concealment, catch-up drops, a stall, a device restart, ducking, 48 kHz and
//!   resampled, stereo and mono, with a device that pulls irregularly.
//! - One, two and three streams with sound: every sample of the ring is the sum
//!   of the streams' decoded frames times a ducking gain computed here on its
//!   own from FEATURES.md 8.10's numbers (one step per 20 ms whatever the number
//!   of streams, ramped across each 20 ms), through attack, hold and release;
//!   the gain never steps by more than one attack step spread over 20 ms from
//!   one sample to the next; a steady mix allocates nothing.
//! - A stream that stalls while another plays comes back faded in, not with a
//!   step.
//!
//! The device is simulated: each 20 ms tick the test pushes the packets that
//! arrived, runs the drain as the pipeline's loop does, and pulls what the
//! device would.

// A tick's index is its time and its packet's place in several arrays at once.
#![allow(clippy::needless_range_loop)]

use super::*;
use crate::media::audio_device::PeakLimiter;
use crate::media::codec::{StereoOpusDecoder, StereoOpusEncoder};
use crate::test_alloc::allocations_on_this_thread;
use ringbuf::traits::Consumer;

const SLOT: usize = STEREO_FRAME_SAMPLES; // one 20 ms frame, interleaved stereo
const TICK: Duration = Duration::from_millis(20);

/// xorshift64*: the scenarios' only randomness, seeded.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// `n` Opus packets of a stereo signal: a sine of `hz` on the left and 1.5 ×
/// `hz` on the right at `amp`, dropped to a near-silent `quiet_amp` for the
/// frames `quiet(frame)` names (so the catch-up has quiet frames to drop).
fn opus_packets(n: usize, hz: f32, amp: f32, quiet: impl Fn(usize) -> bool) -> Vec<Vec<u8>> {
    let enc = StereoOpusEncoder::new(128_000).unwrap();
    let mut out = Vec::with_capacity(n);
    let mut buf = [0u8; MAX_OPUS_FRAME_SIZE];
    for f in 0..n {
        let a = if quiet(f) { 40.0 } else { amp };
        let mut pcm = [0i16; SLOT];
        for i in 0..STEREO_FRAME_SIZE {
            let t = (f * STEREO_FRAME_SIZE + i) as f32 / SAMPLE_RATE as f32;
            pcm[i * 2] = (a * (2.0 * std::f32::consts::PI * hz * t).sin()) as i16;
            pcm[i * 2 + 1] = (a * (2.0 * std::f32::consts::PI * hz * 1.5 * t).sin()) as i16;
        }
        let len = enc.encode(&pcm, &mut buf).unwrap();
        out.push(buf[..len].to_vec());
    }
    out
}

/// A peer whose stream audio is set up as `on_voice_datagram` sets it up.
fn stream_peer(name: &str, now: Instant) -> PeerAudio {
    let mut peer = PeerAudio::new(name.to_string(), SAMPLE_RATE, now);
    peer.stream_audio_decoder = Some(StereoOpusDecoder::new().unwrap());
    peer.stream_jitter.set_hard_excess(3);
    peer
}

/// The stream ring and what plays it.
struct Rig {
    prod: std::sync::Mutex<ringbuf::HeapProd<f32>>,
    cons: ringbuf::HeapCons<f32>,
    out: StreamOut,
    ducker: StreamDucker,
    /// Everything the device pulled, in order.
    played: Vec<f32>,
    pulled: usize,
    /// The stream volume the engine was handed (`SetStreamVolume`; a new engine: 1.0).
    volume: f32,
}

impl Rig {
    fn new(rate: u32) -> Rig {
        let (prod, cons) = HeapRb::<f32>::new(SLOT * 48).split();
        Rig {
            prod: std::sync::Mutex::new(prod),
            cons,
            out: StreamOut::new(rate),
            ducker: StreamDucker::new(),
            played: Vec::new(),
            pulled: 0,
            volume: 1.0,
        }
    }

    fn occupied(&self) -> usize {
        self.prod.lock().unwrap().occupied_len()
    }

    /// The device pulls up to `n` samples (what the ring holds of them).
    fn pull(&mut self, n: usize) {
        for _ in 0..n {
            match self.cons.try_pop() {
                Some(s) => self.played.push(s),
                None => break,
            }
        }
        self.pulled += n;
    }

    /// A device switch: the ring is emptied unplayed and playback starts over.
    fn restart(&mut self) {
        while self.cons.try_pop().is_some() {}
        self.out.clear_accum();
    }

    /// Everything still in the ring, as if the device played it out.
    fn finish(&mut self) -> Vec<f32> {
        while let Some(s) = self.cons.try_pop() {
            self.played.push(s);
        }
        std::mem::take(&mut self.played)
    }

    fn drain<'a>(&'a mut self, now: Instant, speaking: bool, stereo: bool, low_water: usize, prime: usize) -> StreamDrain<'a> {
        StreamDrain {
            now,
            ring_paced: true,
            low_water,
            prime,
            stereo,
            volume: self.volume,
            any_remote_speaking: speaking,
            ducker: &mut self.ducker,
            prod: &self.prod,
            out: &mut self.out,
        }
    }
}

/// The pipeline's ring-pacing numbers for a device pulling `pull` frames.
fn pacing(pull: usize, rate: u32, channels: usize) -> (usize, usize) {
    let low_water = low_water_samples(pull, rate, channels);
    let frame = (FRAME_SIZE as u64 * rate as u64 / SAMPLE_RATE as u64) as usize * channels;
    (low_water, low_water.div_ceil(frame) + 1)
}

/// The per-peer stream drain as it was before the mix (pipeline.rs at
/// `a012709a`), frozen as the reference for one stream; the only change is its
/// clock, which lived in `PeerAudio::stream_drain_time` and is a parameter here.
#[allow(clippy::chunks_exact_to_as_chunks)] // frozen as it was
fn old_drain_peer_stream(peer: &mut PeerAudio, drain_time: &mut Instant, cx: &mut StreamDrain<'_>) {
    let drain_now = cx.now;
    let frame_dur = Duration::from_millis(20);
    let stream_ring_paced = cx.ring_paced;
    let stream_is_stereo = cx.stereo;
    let stream_volume = cx.volume;
    let stream_prod = cx.prod;
    if let Some(ref mut decoder) = peer.stream_audio_decoder {
        peer.stream_jitter.set_prime_frames(if stream_ring_paced { cx.prime } else { 0 });
        let mut produced = 0usize;
        loop {
            let due = if stream_ring_paced {
                let len = stream_prod.lock().map(|p| p.occupied_len()).unwrap_or(usize::MAX);
                len < cx.low_water
            } else {
                drain_now.duration_since(*drain_time) >= frame_dur
            };
            if !due || produced >= MAX_FRAMES_PER_TICK { break; }
            if !stream_ring_paced { *drain_time += frame_dur; }

            let frame = peer.stream_jitter.drain();
            if frame == Frame::Idle {
                // Nothing to play: what comes next starts from silence.
                peer.stream_onset_pending = true;
                peer.stream_concealed_level = 1.0;
                if !stream_ring_paced { *drain_time = drain_now; }
                break;
            }
            produced += 1;
            let mut pcm = [0i16; STEREO_FRAME_SAMPLES];
            let decode_ok = match &frame {
                Frame::Packet(data) => decoder.decode(data, &mut pcm).is_ok(),
                Frame::Lost => {
                    if let Some(next_data) = peer.stream_jitter.peek_next() {
                        decoder.decode_fec(next_data, &mut pcm).is_ok()
                    } else {
                        decoder.decode(&[], &mut pcm).is_ok()
                    }
                }
                Frame::Expand => decoder.decode(&[], &mut pcm).is_ok(), // PLC
                Frame::Idle => unreachable!(),
            };
            let was_expand = frame == Frame::Expand;
            if let Frame::Packet(data) = frame {
                peer.stream_jitter.recycle(data);
            }
            if !decode_ok { continue; }
            // The stream's packets stopped (a stall, or the stream ended
            // without a word): the concealment fades to silence across the
            // episode, as voice's does, instead of repeating at level until
            // it is cut off.
            if was_expand {
                let level = |k: f32| (1.0 - k / (crate::media::jitter::MAX_EXPAND_FRAMES as f32 + 1.0)).powi(2);
                let k = peer.stream_jitter.expand_index() as f32;
                let (from, to) = (level(k - 1.0), level(k));
                let n = STEREO_FRAME_SIZE as f32;
                for (i, lr) in pcm.chunks_exact_mut(2).enumerate() {
                    let g = from + (to - from) * ((i + 1) as f32 / n);
                    lr[0] = (lr[0] as f32 * g) as i16;
                    lr[1] = (lr[1] as f32 * g) as i16;
                }
                peer.stream_concealed_level = to;
            } else if peer.stream_concealed_level < 1.0 {
                // Resumed: back up from the concealment's level (see voice).
                let from = peer.stream_concealed_level;
                peer.stream_concealed_level = 1.0;
                let n = STEREO_FRAME_SIZE as f32;
                for (i, lr) in pcm.chunks_exact_mut(2).enumerate() {
                    let g = from + (1.0 - from) * ((i + 1) as f32 / n);
                    lr[0] = (lr[0] as f32 * g) as i16;
                    lr[1] = (lr[1] as f32 * g) as i16;
                }
            }
            let quiet = {
                let sum_sq: f64 = pcm.iter().map(|&s| (s as f64) * (s as f64)).sum();
                let rms = (sum_sq / pcm.len() as f64).sqrt() as f32;
                rms < 32768.0 * 0.0056 // ≈ -45 dBFS
            };
            if peer.stream_jitter.should_drop_excess(quiet) {
                // Cut to catch up. Kept (the first of a run: it is what the
                // last played frame runs into) so the next played frame can
                // start as a crossfade out of it; butting that frame against
                // the last played one is a step in the wave.
                if !peer.stream_cut_held {
                    peer.stream_cut = pcm;
                    peer.stream_cut_held = true;
                }
                if !stream_ring_paced { *drain_time -= frame_dur; }
                continue;
            }
            let ring_empty = stream_prod.lock().map(|p| p.occupied_len() == 0).unwrap_or(false);
            if (peer.stream_onset_pending && ring_empty) || cx.out.restart {
                // Playback starts (the stream's first audio, after a pause,
                // on a new device): the whole first frame fades in, as a
                // talkspurt's does. A stream's audio starts wherever its
                // wave happens to be.
                let n = STEREO_FRAME_SIZE as f32;
                for (i, lr) in pcm.chunks_exact_mut(2).enumerate() {
                    let g = i as f32 / n;
                    lr[0] = (lr[0] as f32 * g) as i16;
                    lr[1] = (lr[1] as f32 * g) as i16;
                }
            } else if peer.stream_cut_held {
                crossfade_in(&peer.stream_cut, &mut pcm, 2);
            }
            peer.stream_cut_held = false;
            peer.stream_onset_pending = false;
            cx.out.restart = false;
            let (duck_from, duck_to) = cx.ducker.step(cx.any_remote_speaking);
            let vol_from = cx.out.played_volume.unwrap_or(stream_volume);
            cx.out.played_volume = Some(stream_volume);
            let gain_from = vol_from * duck_from;
            let gain_to = stream_volume * duck_to;
            let frame_n = STEREO_FRAME_SIZE as f32;
            let sample_gain = |i: usize| -> f32 {
                if (gain_from - gain_to).abs() <= 1e-6 {
                    gain_to
                } else {
                    gain_from + (gain_to - gain_from) * ((i + 1) as f32 / frame_n)
                }
            };
            if cx.out.resampler.is_none() {
                // Output device is 48kHz — peak-limit and push f32 directly
                if let Ok(mut prod) = stream_prod.lock() {
                    for i in 0..STEREO_FRAME_SIZE {
                        let g = sample_gain(i);
                        let l = pcm[i * 2] as f32 / 32768.0 * g;
                        let r = pcm[i * 2 + 1] as f32 / 32768.0 * g;
                        if stream_is_stereo {
                            let (ll, lr) = cx.out.limiter.process_stereo(l, r);
                            let _ = prod.try_push(ll);
                            let _ = prod.try_push(lr);
                        } else {
                            let mono = cx.out.limiter.process_mono((l + r) * 0.5);
                            let _ = prod.try_push(mono);
                        }
                    }
                }
            } else if let Some(ref mut resampler) = cx.out.resampler {
                // Peak-limit stereo at 48kHz, resample → output device rate, then push f32
                for i in 0..STEREO_FRAME_SIZE {
                    let g = sample_gain(i);
                    let l = pcm[i * 2] as f32 / 32768.0 * g;
                    let r = pcm[i * 2 + 1] as f32 / 32768.0 * g;
                    let (ll, lr) = cx.out.limiter.process_stereo(l, r);
                    cx.out.accum_l.push(ll as f64);
                    cx.out.accum_r.push(lr as f64);
                }
                let mut needed = resampler.input_frames_next();
                while cx.out.accum_l.len() >= needed && cx.out.accum_r.len() >= needed {
                    cx.out.scratch_l.clear();
                    cx.out.scratch_l.extend(cx.out.accum_l.drain(..needed));
                    cx.out.scratch_r.clear();
                    cx.out.scratch_r.extend(cx.out.accum_r.drain(..needed));
                    if let Ok((_, frames)) = resampler.process_into_buffer(&[&cx.out.scratch_l, &cx.out.scratch_r], &mut cx.out.resamp_out, None) {
                        if let Ok(mut prod) = stream_prod.lock() {
                            push_resampled(&mut prod, &cx.out.resamp_out, frames, stream_is_stereo);
                        }
                    }
                    needed = resampler.input_frames_next();
                }
            }
        }
    }
}

/// One tick of a scenario: the packets that arrive (sequence numbers, with
/// their arrival offset within the tick), whether someone speaks, how many
/// samples the device pulls after the drain, and whether the device was
/// switched (the ring emptied) before it.
struct Tick {
    packets: Vec<(u16, Duration)>,
    speaking: bool,
    pull: usize,
    restart: bool,
}

/// `ticks` ticks of one stream on a link that jitters (0–6 ms), reorders a
/// pair now and then, stalls twice (10 ticks, then sent in one burst: the
/// catch-up drops; 40 ticks, never sent: concealment, idle, a fresh start),
/// with speech coming and going, a device that pulls 0–2× a frame per tick
/// (`frame` samples on average) and a device switch at tick 420.
fn scenario(seed: u64, ticks: usize, frame: usize) -> Vec<Tick> {
    let mut rng = Rng(seed);
    let mut out: Vec<Tick> = Vec::with_capacity(ticks);
    let mut speaking = false;
    let mut held: Vec<u16> = Vec::new();
    for t in 0..ticks {
        let seq = t as u16;
        let mut packets = Vec::new();
        if (150..160).contains(&t) {
            held.push(seq);
        } else if (300..340).contains(&t) {
            // Never sent.
        } else {
            for s in held.drain(..) {
                packets.push((s, Duration::from_micros(rng.below(2000))));
            }
            packets.push((seq, Duration::from_micros(rng.below(6000))));
            // Now and then the next tick's packet comes first.
            if t % 37 == 5 {
                let next = (seq.wrapping_add(1), Duration::from_micros(500));
                packets.insert(0, next);
            }
        }
        if t % 37 == 6 {
            // Its own packet came early (the tick before): a late duplicate now.
            packets.retain(|&(s, _)| s != seq);
            packets.push((seq, Duration::from_micros(800)));
        }
        if rng.below(15) == 0 {
            speaking = !speaking;
        }
        out.push(Tick { packets, speaking, pull: frame / 2 * rng.below(5) as usize, restart: t == 420 });
    }
    out
}

/// Run `ticks` through one stream with the per-peer drain as it was, or with
/// the mix; what the device played.
fn run_one(old: bool, ticks: &[Tick], packets: &[Vec<u8>], stereo: bool, rate: u32, t0: Instant) -> (Vec<f32>, [u64; 4]) {
    run_one_at(1.0, old, ticks, packets, stereo, rate, t0)
}

/// [`run_one`] with the stream volume at `volume`.
fn run_one_at(volume: f32, old: bool, ticks: &[Tick], packets: &[Vec<u8>], stereo: bool, rate: u32, t0: Instant) -> (Vec<f32>, [u64; 4]) {
    let channels = if stereo { 2 } else { 1 };
    let (low_water, prime) = pacing(rate as usize / 50, rate, channels);
    let mut rig = Rig::new(rate);
    rig.volume = volume;
    rig.ducker.set(true, 60);
    let key = peer_key("4711");
    let mut peers: HashMap<PeerKey, PeerAudio> = HashMap::new();
    peers.insert(key, stream_peer("4711", t0));
    let mut clock = t0;
    for (t, tick) in ticks.iter().enumerate() {
        let now = t0 + TICK * t as u32;
        if tick.restart {
            rig.restart();
        }
        let peer = peers.get_mut(&key).unwrap();
        for &(seq, at) in &tick.packets {
            peer.stream_jitter.push_slice_at(seq, &packets[seq as usize], now - TICK + at, false);
        }
        let mut cx = rig.drain(now, tick.speaking, stereo, low_water, prime);
        if old {
            old_drain_peer_stream(peers.get_mut(&key).unwrap(), &mut clock, &mut cx);
        } else {
            drain_streams(&mut peers, &mut cx);
        }
        rig.pull(tick.pull);
    }
    let j = &peers[&key].stream_jitter;
    (rig.finish(), [j.dropped_frames, j.plc_frames, j.expand_frames, j.decoded_frames])
}

/// With one stream the mix is the per-peer drain, sample for sample: the same
/// frames decoded, concealed, dropped, faded and ducked at the same moments,
/// into a 48 kHz or a resampled device, stereo or mono.
#[test]
fn one_stream_plays_exactly_what_the_per_peer_drain_played() {
    let t0 = Instant::now();
    const TICKS: usize = 600;
    // Quiet for 300 ms of every second: the catch-up drops quiet frames first.
    let packets = opus_packets(TICKS + 2, 330.0, 9000.0, |f| f % 50 >= 35);
    for (stereo, rate) in [(true, 48_000), (false, 48_000), (true, 44_100), (false, 44_100)] {
        for seed in [7u64, 0x5eed] {
            let frame = rate as usize / 50 * if stereo { 2 } else { 1 };
            let ticks = scenario(seed, TICKS, frame);
            let (want, want_counts) = run_one(true, &ticks, &packets, stereo, rate, t0);
            let (got, got_counts) = run_one(false, &ticks, &packets, stereo, rate, t0);
            let label = format!("stereo={stereo} rate={rate} seed={seed:#x}");
            assert!(want.len() > TICKS * frame / 2, "{label}: the device played {} samples", want.len());
            assert_eq!(got_counts, want_counts, "{label}: the jitter buffer's dropped / PLC / expand / decoded counts");
            let [dropped, plc, expand, _] = want_counts;
            assert!(dropped > 0 && plc > 0 && expand > 0, "{label}: the scenario must drop, conceal and expand: {want_counts:?}");
            if let Some(i) = got.iter().zip(&want).position(|(a, b)| a != b) {
                panic!("{label}: sample {i} of {} differs: mix {} against per-peer {}", want.len(), got[i], want[i]);
            }
            assert_eq!(got.len(), want.len(), "{label}: as many samples");
            println!("{label}: {} samples identical; {want_counts:?} (dropped, PLC, expand, decoded)", got.len());
        }
    }
}

/// Audit 2, L-4: a new voice engine is now handed the stream volume the voice view shows (a
/// rejoin, a channel switch, a DM call; before, every new engine played streams at full until
/// the slider moved). What that gain does to the sound is the mix's existing path, checked here
/// sample for sample at the gains a person leaves the slider at: the stream mute (0: silence from
/// the first sample), a third, and full, each against the per-peer drain at the same gain, ducking
/// on, into a 48 kHz and a 44.1 kHz device, stereo and mono.
#[test]
fn a_stream_plays_at_the_volume_the_engine_was_handed() {
    let t0 = Instant::now();
    const TICKS: usize = 300;
    let packets = opus_packets(TICKS + 2, 330.0, 9000.0, |f| f % 50 >= 35);
    for (stereo, rate) in [(true, 48_000), (false, 44_100)] {
        let frame = rate as usize / 50 * if stereo { 2 } else { 1 };
        let ticks = scenario(7, TICKS, frame);
        let (full, _) = run_one_at(1.0, false, &ticks, &packets, stereo, rate, t0);
        for volume in [0.0f32, 0.33, 1.0] {
            let label = format!("stereo={stereo} rate={rate} volume={volume}");
            let (want, _) = run_one_at(volume, true, &ticks, &packets, stereo, rate, t0);
            let (got, _) = run_one_at(volume, false, &ticks, &packets, stereo, rate, t0);
            assert_eq!(got.len(), want.len(), "{label}: as many samples");
            if let Some(i) = got.iter().zip(&want).position(|(a, b)| a != b) {
                panic!("{label}: sample {i} of {} differs: mix {} against per-peer {}", want.len(), got[i], want[i]);
            }
            let peak = got.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            let full_peak = full.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            if volume == 0.0 {
                assert_eq!(peak, 0.0, "{label}: the stream mute plays silence from the first sample");
            } else if volume < 1.0 {
                assert!(full_peak > 1000.0 / 32768.0 && peak < full_peak / 2.0, "{label}: peak {peak} against {full_peak} at full");
            } else {
                assert_eq!(got, full, "{label}: full is the unscaled stream");
            }
            println!("{label}: {} samples identical to the per-peer drain at that volume, peak {peak} (full {full_peak})", got.len());
        }
    }
}

/// Perceptual ducking envelope written out on its own, per 20 ms slot: while
/// someone speaks the gain falls toward `StreamDucker::perceptual_floor(amount)`
/// by a third of full scale a slot (60 ms for the full range); it holds for 25
/// slots (0.5 s) after the last slot with speech, then rises by a sixteenth a
/// slot (320 ms). Each slot's (gain at its start, gain at its end).
fn reference_envelope(amount: u8, speaking: &[bool]) -> Vec<(f32, f32)> {
    let floor = StreamDucker::perceptual_floor(amount);
    let (down, up) = (1.0f32 / 3.0, 1.0f32 / 16.0);
    let mut gain = 1.0f32;
    let mut quiet_slots = u32::MAX; // slots since the last one with speech
    speaking
        .iter()
        .map(|&s| {
            quiet_slots = if s { 0 } else { quiet_slots.saturating_add(1) };
            let target = if amount > 0 && quiet_slots <= 25 { floor } else { 1.0 };
            let from = gain;
            if target < gain {
                gain = (gain - down).max(target);
            } else if target > gain {
                gain = (gain + up).min(target);
            }
            (from, gain)
        })
        .collect()
}

/// The gain on sample `i` (a stereo pair's index) of a slot ramping from
/// `from` to `to`: linear, reaching `to` on the slot's last sample.
fn ramp(from: f32, to: f32, i: usize) -> f32 {
    if (from - to).abs() <= 1e-6 {
        to
    } else {
        from + (to - from) * ((i + 1) as f32 / STEREO_FRAME_SIZE as f32)
    }
}

fn name(k: usize) -> String {
    format!("{}", 500 + k)
}

/// One, two and three watched streams with sound: every sample is the sum of
/// the streams' frames (each decoded here by a decoder of its own) times the
/// reference envelope's gain, and that gain moves once per 20 ms of the mix,
/// whatever the number of streams. Before the mix the second stream was
/// never heard and the envelope ran once per frame of each stream.
#[test]
fn streams_mix_and_duck_sample_exact_against_an_independent_reference() {
    const TICKS: usize = 150;
    const AMOUNT: u8 = 60;
    // Speech, by slot of the mix: an attack to the floor and its hold and
    // release; then a word that comes back during a release.
    let speaks = |slot: usize| (12..20).contains(&slot) || (66..68).contains(&slot) || (98..99).contains(&slot);
    for streams in 1..=3usize {
        let t0 = Instant::now();
        let packets: Vec<Vec<Vec<u8>>> =
            (0..streams).map(|k| opus_packets(TICKS, 220.0 + 110.0 * k as f32, 6000.0, |_| false)).collect();
        let decoded: Vec<Vec<[i16; SLOT]>> = packets
            .iter()
            .map(|ps| {
                let mut d = StereoOpusDecoder::new().unwrap();
                ps.iter()
                    .map(|p| {
                        let mut pcm = [0i16; SLOT];
                        d.decode(p, &mut pcm).unwrap();
                        pcm
                    })
                    .collect()
            })
            .collect();
        let keys: Vec<PeerKey> = (0..streams).map(|k| peer_key(&name(k))).collect();
        let mut peers: HashMap<PeerKey, PeerAudio> = HashMap::new();
        for (k, key) in keys.iter().enumerate() {
            peers.insert(*key, stream_peer(&name(k), t0));
        }
        let mut rig = Rig::new(SAMPLE_RATE);
        rig.ducker.set(true, AMOUNT);
        rig.played.reserve(TICKS * SLOT);
        let (low_water, prime) = pacing(STEREO_FRAME_SIZE, SAMPLE_RATE, 2);
        let mut used: Vec<bool> = Vec::with_capacity(TICKS + 2);
        let mut steady_allocations = 0u64;
        for t in 0..TICKS {
            let now = t0 + TICK * t as u32;
            let before = (rig.played.len() + rig.occupied()) / SLOT;
            let speaking = speaks(before);
            let a = allocations_on_this_thread();
            for (k, key) in keys.iter().enumerate() {
                let peer = peers.get_mut(key).unwrap();
                peer.stream_jitter.push_slice_at(t as u16, &packets[k][t], now, false);
            }
            drain_streams(&mut peers, &mut rig.drain(now, speaking, true, low_water, prime));
            if t >= 40 {
                steady_allocations += allocations_on_this_thread() - a;
            }
            let after = (rig.played.len() + rig.occupied()) / SLOT;
            assert!(after - before <= 2, "{streams} stream(s): tick {t} made {} slots", after - before);
            used.extend(std::iter::repeat_n(speaking, after - before));
            rig.pull(SLOT);
        }
        let played = rig.finish();
        assert_eq!(played.len() % SLOT, 0);
        let slots = played.len() / SLOT;
        assert_eq!(slots, used.len());
        assert!(slots >= TICKS - 8, "{streams} stream(s): {slots} slots of the mix in {TICKS} ticks");
        for (k, key) in keys.iter().enumerate() {
            let j = &peers[key].stream_jitter;
            assert_eq!((j.dropped_frames, j.plc_frames, j.expand_frames), (0, 0, 0), "stream {k} played every packet");
            assert_eq!(j.decoded_frames as usize, slots, "stream {k} gave one frame to every slot");
        }

        let envelope = reference_envelope(AMOUNT, &used);
        let floor = StreamDucker::perceptual_floor(AMOUNT);
        assert!(envelope.iter().any(|&(_, g)| (g - floor).abs() < 1e-6), "the attack reaches the floor");
        let held = envelope.iter().filter(|&&(f, g)| (f - floor).abs() < 1e-6 && (g - floor).abs() < 1e-6).count();
        assert!(held >= 25, "the hold: {held} slots at the floor");
        assert!(envelope.iter().any(|&(f, g)| f < g && g < 1.0), "a release in progress");
        assert_eq!(envelope.last().unwrap().1, 1.0, "released");

        let mut prev_gain = 1.0f32;
        let mut largest_step = 0f32;
        let mut lim = PeakLimiter::new(SAMPLE_RATE);
        for s in 0..slots {
            let (from, to) = envelope[s];
            for i in 0..STEREO_FRAME_SIZE {
                let g = ramp(from, to, i);
                largest_step = largest_step.max((g - prev_gain).abs());
                prev_gain = g;
                let mut sum = [0i32; 2];
                for c in 0..2 {
                    for frames in &decoded {
                        let mut x = frames[s][i * 2 + c];
                        if s == 0 {
                            // The first frame fades in (playback starts).
                            x = (x as f32 * (i as f32 / STEREO_FRAME_SIZE as f32)) as i16;
                        }
                        sum[c] += x as i32;
                    }
                }
                let (wl, wr) = lim.process_stereo(sum[0] as f32 / 32768.0 * g, sum[1] as f32 / 32768.0 * g);
                let got_l = played[s * SLOT + i * 2];
                let got_r = played[s * SLOT + i * 2 + 1];
                assert_eq!((got_l, got_r), (wl, wr), "{streams} stream(s): slot {s}, sample {i} (gain {g})");
            }
        }
        // One attack step is a third of full scale over 960 samples.
        let bound = (1.0f32 / 3.0) / STEREO_FRAME_SIZE as f32 + 1e-6;
        assert!(largest_step <= bound, "{streams} stream(s): the gain stepped by {largest_step} between two samples (bound {bound})");
        assert_eq!(steady_allocations, 0, "{streams} stream(s): a steady mix allocates nothing");
        println!(
            "{streams} stream(s): {slots} slots ({} samples) exact; largest gain step between samples {largest_step:.3e} (bound {bound:.3e})",
            played.len()
        );
    }
}

/// Two streams; the second stalls long enough to go idle while the first
/// plays on, then sends again. Its sound comes back faded in from silence
/// (its first sample 0, then no faster than a linear ramp to its level), not
/// at whatever level its wave happens to be: the ring isn't empty (the first
/// stream fills it), which is all the per-peer drain looked at.
#[test]
fn a_stream_that_stalls_while_another_plays_comes_back_faded_in() {
    const TICKS: usize = 140;
    let t0 = Instant::now();
    let a = opus_packets(TICKS, 220.0, 6000.0, |_| false);
    let b = opus_packets(TICKS, 37.0, 12_000.0, |_| false);
    let stall = 50..80; // b's ticks never sent
    let run = |with_b: bool| -> Vec<f32> {
        let mut peers: HashMap<PeerKey, PeerAudio> = HashMap::new();
        peers.insert(peer_key("1"), stream_peer("1", t0));
        if with_b {
            peers.insert(peer_key("2"), stream_peer("2", t0));
        }
        let mut rig = Rig::new(SAMPLE_RATE);
        let (low_water, prime) = pacing(STEREO_FRAME_SIZE, SAMPLE_RATE, 2);
        for t in 0..TICKS {
            let now = t0 + TICK * t as u32;
            peers.get_mut(&peer_key("1")).unwrap().stream_jitter.push_slice_at(t as u16, &a[t], now, false);
            if with_b && !stall.contains(&t) {
                // b's sender paused: its numbering goes on where it stopped.
                let seq = if t < stall.start { t } else { t - stall.len() };
                peers.get_mut(&peer_key("2")).unwrap().stream_jitter.push_slice_at(seq as u16, &b[seq], now, false);
            }
            drain_streams(&mut peers, &mut rig.drain(now, false, true, low_water, prime));
            rig.pull(SLOT);
        }
        rig.finish()
    };
    let (both, alone) = (run(true), run(false));
    assert_eq!(both.len(), alone.len(), "the first stream sets the pace either way");
    // No ducking, below limiter threshold: the difference is the second stream's sound.
    let b_sound: Vec<f32> = both.iter().zip(&alone).map(|(&x, &y)| x - y).collect();
    let silent = |s: usize| b_sound[s * SLOT..(s + 1) * SLOT].iter().all(|&x| x.abs() < 1e-6);
    let slots = b_sound.len() / SLOT;
    let first_silent = (1..slots).find(|&s| silent(s)).expect("the second stream went silent");
    let back = (first_silent..slots).find(|&s| !silent(s)).expect("the second stream came back");
    assert!(back > first_silent + 5, "silent for {} slots", back - first_silent);
    let frame = &b_sound[back * SLOT..(back + 1) * SLOT];
    assert_eq!((frame[0], frame[1]), (0.0, 0.0), "its first sample back is silence");
    for i in 0..STEREO_FRAME_SIZE {
        let limit = (15_500.0 * i as f32 / STEREO_FRAME_SIZE as f32 + 1.0) / 32768.0;
        for c in 0..2 {
            assert!(
                frame[i * 2 + c].abs() <= limit,
                "sample {i} of its first frame back is {} (a fade-in allows {limit})",
                frame[i * 2 + c]
            );
        }
    }
    println!("the second stream: silent from slot {first_silent}, back at slot {back}, faded in");
}

/// With no device for stream audio the mix runs on its own 20 ms clock: one
/// slot per 20 ms, one frame of each stream per slot.
#[test]
fn without_a_device_the_mix_runs_on_one_clock_for_every_stream() {
    const TICKS: usize = 60;
    let t0 = Instant::now();
    let packets: Vec<Vec<Vec<u8>>> = (0..2).map(|k| opus_packets(TICKS, 300.0 + 200.0 * k as f32, 5000.0, |_| false)).collect();
    let mut peers: HashMap<PeerKey, PeerAudio> = HashMap::new();
    for k in 0..2 {
        peers.insert(peer_key(&name(k)), stream_peer(&name(k), t0));
    }
    let mut rig = Rig::new(SAMPLE_RATE);
    // The mix's clock starts with the simulated time, not when the rig was made.
    rig.out.drain_time = t0;
    for t in 0..TICKS {
        let now = t0 + TICK * t as u32;
        for (k, p) in packets.iter().enumerate() {
            peers.get_mut(&peer_key(&name(k))).unwrap().stream_jitter.push_slice_at(t as u16, &p[t], now, false);
        }
        let mut cx = rig.drain(now, false, true, 0, 0);
        cx.ring_paced = false;
        drain_streams(&mut peers, &mut cx);
        // Nothing plays it; keep the ring from filling.
        rig.pull(rig.occupied());
    }
    let pushed = rig.finish().len() / SLOT;
    let decoded: Vec<u64> = (0..2).map(|k| peers[&peer_key(&name(k))].stream_jitter.decoded_frames).collect();
    assert_eq!(decoded[0], decoded[1], "one frame of each stream per slot");
    assert_eq!(pushed as u64, decoded[0], "one slot per frame");
    assert!((TICKS - 4..=TICKS).contains(&pushed), "{pushed} slots in {TICKS} × 20 ms");
}

/// Decode `packets` in order with a decoder of their own.
fn decode_all(packets: &[Vec<u8>]) -> Vec<[i16; SLOT]> {
    let mut d = StereoOpusDecoder::new().unwrap();
    packets
        .iter()
        .map(|p| {
            let mut pcm = [0i16; SLOT];
            d.decode(p, &mut pcm).unwrap();
            pcm
        })
        .collect()
}

/// Two loud streams: their sum passes full scale, and goes through the
/// stereo-linked PeakLimiter instead of clipping or waveshaping. Sample-exact
/// against a reference PeakLimiter; no sample reaches CEILING (0.96).
#[test]
fn two_loud_streams_are_peak_limited_not_clipped() {
    const TICKS: usize = 80;
    let t0 = Instant::now();
    let packets: Vec<Vec<Vec<u8>>> =
        (0..2).map(|k| opus_packets(TICKS, 200.0 + 50.0 * k as f32, 22_000.0, |_| false)).collect();
    let decoded: Vec<Vec<[i16; SLOT]>> = packets.iter().map(|p| decode_all(p)).collect();
    let keys: Vec<PeerKey> = (0..2).map(|k| peer_key(&name(k))).collect();
    let mut peers: HashMap<PeerKey, PeerAudio> = HashMap::new();
    for (k, key) in keys.iter().enumerate() {
        peers.insert(*key, stream_peer(&name(k), t0));
    }
    let mut rig = Rig::new(SAMPLE_RATE);
    let (low_water, prime) = pacing(STEREO_FRAME_SIZE, SAMPLE_RATE, 2);
    for t in 0..TICKS {
        let now = t0 + TICK * t as u32;
        for (k, key) in keys.iter().enumerate() {
            peers.get_mut(key).unwrap().stream_jitter.push_slice_at(t as u16, &packets[k][t], now, false);
        }
        drain_streams(&mut peers, &mut rig.drain(now, false, true, low_water, prime));
        rig.pull(SLOT);
    }
    let played = rig.finish();
    let slots = played.len() / SLOT;
    let mut lim = PeakLimiter::new(SAMPLE_RATE);
    let (mut over_full_scale, mut loudest) = (0usize, 0.0f32);
    for s in 0..slots {
        for i in 0..STEREO_FRAME_SIZE {
            let mut sum = [0i32; 2];
            for c in 0..2 {
                for frames in &decoded {
                    let mut x = frames[s][i * 2 + c];
                    if s == 0 {
                        x = (x as f32 * (i as f32 / STEREO_FRAME_SIZE as f32)) as i16;
                    }
                    sum[c] += x as i32;
                }
                if sum[c].abs() > 32767 {
                    over_full_scale += 1;
                }
            }
            let (wl, wr) = lim.process_stereo(sum[0] as f32 / 32768.0, sum[1] as f32 / 32768.0);
            let gl = played[s * SLOT + i * 2];
            let gr = played[s * SLOT + i * 2 + 1];
            assert_eq!((gl, gr), (wl, wr), "slot {s}, sample {i}");
            loudest = loudest.max(gl.abs()).max(gr.abs());
        }
    }
    assert!(over_full_scale > 1000, "the test's streams must pass full scale together ({over_full_scale} samples did)");
    assert!(loudest <= PeakLimiter::CEILING, "limited below ceiling: {loudest}");
    println!("two loud streams: {slots} slots exact; {over_full_scale} summed samples past full scale, loudest played {loudest:.4}");
}

/// A second stream joins a first one (peaks below threshold alone) and later stops.
/// Until it joins, PeakLimiter is bit-exact unity; while both sum past threshold,
/// PeakLimiter bounds peaks cleanly; after the second stops and PeakLimiter releases,
/// the ring returns to exact unity with the first stream alone.
#[test]
fn the_limiter_comes_in_with_a_second_stream_and_releases_after() {
    const TICKS: usize = 160;
    let t0 = Instant::now();
    let a = opus_packets(TICKS, 220.0, 22_000.0, |_| false); // ~0.67 < 0.85 threshold alone
    let b = opus_packets(TICKS, 300.0, 20_000.0, |_| false);
    let (b_from, b_until) = (30usize, 80usize);
    let run = |with_b: bool| -> (Vec<f32>, Vec<bool>) {
        let mut peers: HashMap<PeerKey, PeerAudio> = HashMap::new();
        peers.insert(peer_key("1"), stream_peer("1", t0));
        let mut rig = Rig::new(SAMPLE_RATE);
        let (low_water, prime) = pacing(STEREO_FRAME_SIZE, SAMPLE_RATE, 2);
        let mut b_in_slot = Vec::new();
        for t in 0..TICKS {
            let now = t0 + TICK * t as u32;
            peers.get_mut(&peer_key("1")).unwrap().stream_jitter.push_slice_at(t as u16, &a[t], now, false);
            if with_b && (b_from..b_until).contains(&t) {
                let peer = peers.entry(peer_key("2")).or_insert_with(|| stream_peer("2", now));
                let seq = t - b_from;
                peer.stream_jitter.push_slice_at(seq as u16, &b[seq], now, false);
            }
            let before = (rig.played.len() + rig.occupied()) / SLOT;
            drain_streams(&mut peers, &mut rig.drain(now, false, true, low_water, prime));
            let after = (rig.played.len() + rig.occupied()) / SLOT;
            let b_now = peers.get(&peer_key("2")).is_some_and(|p| p.stream_in_slot);
            for s in before..after {
                b_in_slot.push(b_now && s + 1 == after);
            }
            rig.pull(SLOT);
        }
        (rig.finish(), b_in_slot)
    };
    let (both, b_in_slot) = run(true);
    let (alone, _) = run(false);
    assert_eq!(both.len(), alone.len());
    let first = b_in_slot.iter().position(|&x| x).expect("the second stream joins");
    let last = b_in_slot.iter().rposition(|&x| x).unwrap();
    assert!(b_in_slot[first..=last].iter().all(|&x| x), "it plays from {first} to {last} without a hole");
    // Before: the first stream alone (bit-exact unity below 0.85 threshold).
    assert_eq!(&both[..first * SLOT], &alone[..first * SLOT], "before the second stream joins");
    // While together: bounded strictly below CEILING.
    let peak_both = both[first * SLOT..(last + 1) * SLOT].iter().map(|s| s.abs()).fold(0.0f32, f32::max);
    assert!(peak_both <= PeakLimiter::CEILING, "peak {peak_both}");
    // After the second stops + limiter release (~500 ms = 25 slots): back to exact unity.
    let back = (last + 30) * SLOT;
    assert_eq!(&both[back..], &alone[back..], "after limiter release, identical to first stream alone");
}

#[test]
fn stream_ducker_floor_matches_perceptual_loudness_curve() {
    assert_eq!(StreamDucker::perceptual_floor(0), 1.0);
    // 50% ducking = -10 dB ≈ 0.3162 (half perceived loudness)
    let half = StreamDucker::perceptual_floor(50);
    assert!((20.0 * half.log10() - -10.0).abs() < 0.05, "50% ducking should be -10 dB, got {:.2} dB", 20.0 * half.log10());
    // 75% ducking = -20 dB = 0.100 (quarter perceived loudness)
    let quarter = StreamDucker::perceptual_floor(75);
    assert!((20.0 * quarter.log10() - -20.0).abs() < 0.05, "75% ducking should be -20 dB, got {:.2} dB", 20.0 * quarter.log10());
    assert_eq!(StreamDucker::perceptual_floor(100), 0.0);
}

#[test]
fn stream_volume_changes_ramp_smoothly_and_boost_limits_cleanly() {
    const TICKS: usize = 60;
    let t0 = Instant::now();
    let packets = opus_packets(TICKS, 220.0, 8_000.0, |_| false);
    let mut peers: HashMap<PeerKey, PeerAudio> = HashMap::new();
    peers.insert(peer_key("1"), stream_peer("1", t0));
    let mut rig = Rig::new(SAMPLE_RATE);
    let (low_water, prime) = pacing(STEREO_FRAME_SIZE, SAMPLE_RATE, 2);
    for t in 0..TICKS {
        let now = t0 + TICK * t as u32;
        peers.get_mut(&peer_key("1")).unwrap().stream_jitter.push_slice_at(t as u16, &packets[t], now, false);
        if t == 20 {
            rig.volume = 0.0; // sudden mute: must ramp smoothly over 20 ms
        } else if t == 30 {
            rig.volume = 6.201; // sudden 300% (+15.85 dB) boost: must ramp and stay <= CEILING
        }
        drain_streams(&mut peers, &mut rig.drain(now, false, true, low_water, prime));
        rig.pull(SLOT);
    }
    let played = rig.finish();
    let left: Vec<f32> = played.iter().step_by(2).copied().collect();
    let peak = left.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
    assert!(peak > 0.85 && peak <= PeakLimiter::CEILING, "300% boost peak {peak}");
    // Check no sample-to-sample step exceeds the natural slope of a 220 Hz sine at CEILING + ramp margin.
    let max_step = left.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
    let max_natural = PeakLimiter::CEILING * (2.0 * std::f32::consts::PI * 220.0 / 48_000.0);
    assert!(max_step < max_natural * 2.5, "volume change must ramp without a click step: max_step={max_step:.4} (natural={max_natural:.4})");
}
