//! A talker's voice across an MLS epoch change, sample-exact (audit 2,
//! C-40): sealed packets through the real receive path while the talker's
//! key ring moves to a new epoch (its own periodic self-update) and the
//! listener's moves N packets later, N = 0 … 10.
//!
//! With the talker sealing with the epoch before its commit for the grace
//! (`KeyRing::rotated_sealing_previous`, what the group driver now does
//! after its own self-update) the listener plays exactly libopus's decode of
//! every packet, as if no epoch had changed. Sealing with the new epoch at
//! once (`KeyRing::rotated`, before the fix) loses the N packets sent before
//! the listener merged: concealment where the voice was.

use super::codec::{OpusEncoder, FRAME_SIZE, MAX_OPUS_FRAME_SIZE};
use super::frame_crypto::{AudioSealer, EpochKeys, KeyRing, Kind, SharedKeyRing, SEALING_GRACE, PACKET_TYPE_AUDIO_SEALED};
use super::packet::UdpAudioPacket;
use super::voice_test_support::*;
use std::sync::Arc;
use std::time::{Duration, Instant};

const TALKER: &str = "301";
const ME: &str = "9";
const FRAMES: usize = 50;
const COMMIT_AT: usize = 12;

fn epoch(n: u64) -> EpochKeys {
    EpochKeys::derive(n, &[n as u8; 32], &[TALKER.to_string(), ME.to_string()])
}

/// What the listener played (None where its ring gave nothing).
type Played = Vec<Option<(f32, f32)>>;

/// The talker's packets, sealed as its ring says at each send; the listener
/// merging `merge_after` packets after the talker's commit. What the listener
/// played (None where its ring gave nothing), what was sent, and how many
/// packets went out under the new epoch.
fn run(grace: bool, merge_after: usize) -> (Played, Vec<Sent>, usize) {
    let enc = OpusEncoder::new(64_000).unwrap();
    let sealer = AudioSealer::new(Kind::Voice);
    let mut talker = KeyRing::empty(TALKER).rotated(epoch(1));
    let ring: SharedKeyRing = Arc::new(arc_swap::ArcSwap::from_pointee(KeyRing::empty(ME).rotated(epoch(1))));
    let mut listener = Listener::new(Some(Arc::clone(&ring)), ME);
    let t0 = Instant::now();
    let mut sent = Vec::new();
    let mut new_epoch_packets = 0;
    for k in 0..FRAMES + 3 + 20 {
        let t = t0 + Duration::from_millis(20) * k as u32;
        if k == COMMIT_AT {
            talker = if grace { talker.rotated_sealing_previous(epoch(2), t + SEALING_GRACE) } else { talker.rotated(epoch(2)) };
        }
        if k == COMMIT_AT + merge_after {
            ring.store(Arc::new(ring.load().rotated(epoch(2))));
        }
        let mut dgrams = Vec::new();
        if k < FRAMES + 3 {
            let mut pcm = [0i16; FRAME_SIZE];
            if k < FRAMES {
                for (i, s) in pcm.iter_mut().enumerate() {
                    *s = rich(k * FRAME_SIZE + i, 11) / 2;
                }
            }
            let flags = if k < FRAMES { 0 } else { super::pipeline::FLAG_SILENCE };
            let mut opus = [0u8; MAX_OPUS_FRAME_SIZE];
            let n = enc.encode(&pcm, &mut opus).unwrap();
            let mut flagged = vec![flags];
            flagged.extend_from_slice(&opus[..n]);
            let sealed = sealer.seal_at(&talker, k as u16, &flagged, t).unwrap();
            if u32::from_le_bytes(sealed[..4].try_into().unwrap()) == 2 {
                new_epoch_packets += 1;
            }
            dgrams.push(UdpAudioPacket::new_typed(PACKET_TYPE_AUDIO_SEALED, TALKER, k as u16, &sealed).unwrap().to_bytes());
            sent.push(Sent { flags, opus: opus[..n].to_vec() });
        }
        listener.step(dgrams);
    }
    if grace {
        listener.played_run(TALKER); // one run: nothing spliced in, nothing skipped
    }
    (listener.played[TALKER].clone(), sent, new_epoch_packets)
}

fn reference(sent: &[Sent]) -> Vec<(f32, f32)> {
    let mut dec = LibOpus::mono();
    let mut lim = super::audio_device::PeakLimiter::new(48_000);
    let mut out = Vec::new();
    for (j, frame) in shaped_frames(sent, &mut dec).iter().enumerate() {
        for &s in &gained(frame, 1.0, 1, j == 0) {
            let v = lim.process_mono(s);
            out.push((v, v));
        }
    }
    out
}

#[test]
fn the_voice_is_whole_across_the_talkers_own_epoch_change() {
    for n in 0..=10 {
        let (played, sent, new_epoch) = run(true, n);
        let played: Vec<(f32, f32)> = played.into_iter().flatten().collect();
        assert_frames_eq(&format!("grace, listener merges {n} packets later"), &played, &reference(&sent));
        // The grace ended inside the talkspurt: the rest went out under the new epoch.
        let grace_frames = (SEALING_GRACE.as_millis() / 20) as usize;
        assert_eq!(new_epoch, FRAMES + 3 - COMMIT_AT - grace_frames, "listener merges {n} later");
    }
}

/// Before the fix: the talker sealed with the new epoch at once.
#[test]
fn sealing_with_the_new_epoch_at_once_left_a_gap() {
    for n in 0..=10 {
        let (played, sent, _) = run(false, n);
        let played: Vec<(f32, f32)> = played.into_iter().flatten().collect();
        let same = played == reference(&sent);
        assert_eq!(same, n == 0, "listener merges {n} packets later: identical = {same}");
    }
}
