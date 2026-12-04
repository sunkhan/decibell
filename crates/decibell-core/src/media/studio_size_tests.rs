//! Studio Mode's frame sizes against what a sealed voice packet holds (audit
//! 2, C-24). In a voice channel every voice packet is sealed: 28 bytes of
//! seal and the flags byte must fit the 1,200-byte payload, so an Opus frame
//! may be at most 1,171 bytes; the encoders' buffer allows 1,199, and a frame
//! of 1,172 to 1,199 bytes was dropped without a word. Studio Mode (stereo,
//! `Application::Audio`, complexity 10, unconstrained VBR) at the top bitrate
//! on hard material is where frames get that large, if anywhere.
//!
//! Measured here (3,000 frames, 60 s, each case): the largest frame is about
//! 1,000 bytes (dense multitones at 320 kbps), so no frame of this material
//! is dropped and the encoders are not bounded: bounding their buffer to
//! 1,171 bytes changes libopus's rate control for every frame (the largest
//! frames came out smaller even where none reached the bound), i.e. what is
//! heard, for no frame saved. A frame that still doesn't fit is counted and
//! logged (`pipeline::OversizeDrops`).

use std::time::{Duration, Instant};

use super::codec::{OpusEncoder, StereoOpusEncoder, FRAME_SIZE, MAX_BITRATE_BPS, MAX_OPUS_FRAME_SIZE, STEREO_FRAME_SAMPLES};
use super::pipeline::{frame_oversize, OversizeDrops, MAX_SEALED_OPUS_FRAME_SIZE};

/// A small deterministic generator (xorshift): white noise without a crate.
struct Noise(u64);

impl Noise {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
    }
}

#[derive(Clone, Copy, Debug)]
enum Material {
    /// White noise near full scale, the channels decorrelated.
    WhiteNoise,
    /// 61 sines per channel spread over the band, the channels' sets different.
    DenseMultitone,
    /// The two: tones under noise.
    Both,
}

fn material(m: Material, frames: usize) -> Vec<[i16; STEREO_FRAME_SAMPLES]> {
    let (mut l, mut r) = (Noise(0x9E37_79B9_7F4A_7C15), Noise(0xD1B5_4A32_D192_ED03));
    let tones = |seed: u64| -> Vec<(f64, f64)> {
        let mut n = Noise(seed);
        (0..61).map(|_| (40.0 + (n.next() * 0.5 + 0.5) * 19_000.0, n.next() * std::f64::consts::PI)).collect()
    };
    let (tl, tr) = (tones(7), tones(11));
    let mut out = Vec::with_capacity(frames);
    let mut i = 0usize;
    for _ in 0..frames {
        let mut f = [0i16; STEREO_FRAME_SAMPLES];
        for pair in f.as_chunks_mut::<2>().0.iter_mut() {
            let t = i as f64 / 48_000.0;
            let multitone = |set: &[(f64, f64)]| set.iter().map(|(hz, ph)| (2.0 * std::f64::consts::PI * hz * t + ph).sin()).sum::<f64>() / set.len() as f64 * 2.4;
            let (a, b) = match m {
                Material::WhiteNoise => (l.next() * 0.7, r.next() * 0.7),
                Material::DenseMultitone => (multitone(&tl), multitone(&tr)),
                Material::Both => (multitone(&tl) * 0.6 + l.next() * 0.35, multitone(&tr) * 0.6 + r.next() * 0.35),
            };
            pair[0] = (a.clamp(-1.0, 1.0) * 32_000.0) as i16;
            pair[1] = (b.clamp(-1.0, 1.0) * 32_000.0) as i16;
            i += 1;
        }
        out.push(f);
    }
    out
}

fn summary(mut s: Vec<usize>) -> (String, usize, usize) {
    s.sort_unstable();
    let n = s.len();
    let over = s.iter().filter(|&&b| b > MAX_SEALED_OPUS_FRAME_SIZE).count();
    (format!("min {} / median {} / p99 {} / max {} B", s[0], s[n / 2], s[n * 99 / 100], s[n - 1]), s[n - 1], over)
}

/// Studio Mode at its top bitrates (and with in-band FEC at the adaptive
/// controller's 20 %), and the mono voice encoder at the top bitrate, on hard
/// material: no frame is larger than a sealed packet holds, so none of it is
/// dropped in a channel.
#[test]
fn no_frame_of_hard_material_is_too_large_for_a_sealed_packet() {
    const FRAMES: usize = 3_000; // 60 s
    let mut largest = 0usize;
    for m in [Material::WhiteNoise, Material::DenseMultitone, Material::Both] {
        let pcm = material(m, FRAMES);
        for bitrate in [MAX_BITRATE_BPS, 256_000, 128_000] {
            for loss in [2u8, 20] {
                let mut enc = StereoOpusEncoder::new_studio(bitrate).unwrap();
                enc.set_packet_loss_perc(loss);
                let mut out = [0u8; MAX_OPUS_FRAME_SIZE];
                let sizes: Vec<usize> = pcm.iter().map(|f| enc.encode(f, &mut out).unwrap()).collect();
                let (text, max, over) = summary(sizes);
                println!("Studio Mode, {m:?}, {} kbps, FEC {loss} %: {text}; {over} of {FRAMES} over {MAX_SEALED_OPUS_FRAME_SIZE} B", bitrate / 1000);
                assert_eq!(over, 0, "Studio Mode, {m:?} at {bitrate}, FEC {loss} %: frames a sealed packet can't hold");
                largest = largest.max(max);
            }
        }
        // The voice encoder (mono, VoIP) on the left channel, at the top bitrate.
        let mut enc = OpusEncoder::new(MAX_BITRATE_BPS).unwrap();
        enc.set_packet_loss_perc(20);
        let mut out = [0u8; MAX_OPUS_FRAME_SIZE];
        let sizes: Vec<usize> = pcm
            .iter()
            .map(|f| {
                let mut mono = [0i16; FRAME_SIZE];
                for (m, pair) in mono.iter_mut().zip(f.as_chunks::<2>().0) {
                    *m = pair[0];
                }
                enc.encode(&mono, &mut out).unwrap()
            })
            .collect();
        let (text, max, over) = summary(sizes);
        println!("Voice (mono), {m:?}, 320 kbps, FEC 20 %: {text}; {over} over {MAX_SEALED_OPUS_FRAME_SIZE} B");
        assert_eq!(over, 0, "voice, {m:?}: frames a sealed packet can't hold");
        largest = largest.max(max);
    }
    println!("the largest frame: {largest} B of the {MAX_SEALED_OPUS_FRAME_SIZE} a sealed packet holds");
}

/// The limit is what the seal leaves: a sealed packet of the largest frame
/// that fits is built, one of the encoders' largest (1,199 bytes) is not.
#[test]
fn the_limit_is_what_a_sealed_packet_holds() {
    use super::frame_crypto::{AUDIO_SEAL_OVERHEAD, PACKET_TYPE_AUDIO_SEALED};
    use super::packet::{UdpAudioPacket, MAX_PAYLOAD_SIZE};
    assert_eq!(MAX_SEALED_OPUS_FRAME_SIZE + 1 + AUDIO_SEAL_OVERHEAD, MAX_PAYLOAD_SIZE);
    let fits = vec![0u8; 1 + MAX_SEALED_OPUS_FRAME_SIZE + AUDIO_SEAL_OVERHEAD];
    assert!(UdpAudioPacket::new_typed(PACKET_TYPE_AUDIO_SEALED, "7", 1, &fits).is_some());
    let too_big = vec![0u8; 1 + MAX_OPUS_FRAME_SIZE + AUDIO_SEAL_OVERHEAD];
    assert!(UdpAudioPacket::new_typed(PACKET_TYPE_AUDIO_SEALED, "7", 1, &too_big).is_none());
    assert!(!frame_oversize(1 + MAX_SEALED_OPUS_FRAME_SIZE, true));
    assert!(frame_oversize(2 + MAX_SEALED_OPUS_FRAME_SIZE, true));
    assert!(!frame_oversize(1 + MAX_OPUS_FRAME_SIZE, false));
}

/// A dropped oversize frame is counted every time and logged at most once
/// every 10 s, with no allocation per frame.
#[test]
fn oversize_drops_are_counted_and_logged_rarely() {
    let mut drops = OversizeDrops::new();
    let t0 = Instant::now();
    assert!(drops.note(1180, true, t0), "the first is logged");
    let before = crate::test_alloc::allocations_on_this_thread();
    let mut logged = 0;
    for i in 1..500u64 {
        if drops.note(1180 + (i % 19) as usize, true, t0 + Duration::from_millis(20 * i)) {
            logged += 1;
        }
    }
    assert_eq!(drops.dropped(), 500);
    assert_eq!(logged, 0, "nothing logged within 10 s of the last");
    assert_eq!(crate::test_alloc::allocations_on_this_thread() - before, 0, "no allocation per frame");
    assert!(drops.note(1190, true, t0 + Duration::from_secs(11)), "logged again after 10 s");
}
