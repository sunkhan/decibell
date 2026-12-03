//! The receiver at the edges FEC opens (audit 2, D-10, D-11, D-12's unit
//! level): a keyframe fragment that arrives after its frame completed, and
//! parity that arrives before any fragment of its frame. Each checks too that
//! every pooled reassembly buffer comes back.

use super::*;
use crate::media::frame_pool::{FramePool, PoolStats};

const S: &str = "streamer1";

fn pool() -> &'static FramePool {
    Box::leak(Box::new(FramePool::new(16, 4 << 20)))
}

/// Every buffer taken was given back (to the list, or freed past its bound).
fn all_returned(stats: PoolStats) {
    assert_eq!(stats.returned + stats.dropped, stats.takes, "every pooled buffer came back: {stats:?}");
}

/// The data packets and one parity packet of `frame_id`: `chunks` payloads of
/// distinct bytes, the last one short; the parity covers all of them (one
/// group, as the sender makes for up to five).
fn frame_with_parity(frame_id: u32, chunks: u16, keyframe: bool) -> (Vec<UdpVideoPacket>, UdpFecPacket, Vec<u8>) {
    assert!(chunks as usize <= FEC_GROUP_SIZE as usize);
    let mut packets = Vec::new();
    let mut whole = Vec::new();
    let mut xor = [0u8; UDP_MAX_PAYLOAD];
    let mut size_xor = 0u16;
    for i in 0..chunks {
        let len = if i + 1 == chunks { 333 } else { UDP_MAX_PAYLOAD };
        let chunk: Vec<u8> = (0..len).map(|j| (frame_id as usize * 7 + i as usize * 31 + j) as u8).collect();
        for (x, b) in xor.iter_mut().zip(&chunk) {
            *x ^= b;
        }
        size_xor ^= len as u16;
        whole.extend_from_slice(&chunk);
        packets.push(UdpVideoPacket::new(S, frame_id, i, chunks, keyframe, &chunk));
    }
    let fec = UdpFecPacket::new(S, frame_id, 0, chunks, size_xor, &xor);
    (packets, fec, whole)
}

/// A receiver whose NACK and stale timers run in milliseconds.
fn quick_receiver(pool: &'static FramePool) -> VideoReceiver {
    let mut r = VideoReceiver::with_pool(pool);
    r.nack_timeout = Duration::from_millis(1);
    r.stale_timeout = Duration::from_millis(5);
    r
}

/// Nothing pending, and maintenance well past every timer asks for nothing:
/// no NACK, no keyframe request.
fn quiet(r: &mut VideoReceiver, what: &str) {
    assert!(!r.has_pending(), "{what}: nothing should be in reassembly or held");
    std::thread::sleep(Duration::from_millis(8));
    let (nacks, plis) = r.check_missing();
    assert!(nacks.is_empty(), "{what}: NACKs for {:?}", nacks.iter().map(|n| (n.frame_id, n.missing.clone())).collect::<Vec<_>>());
    assert!(plis.is_empty(), "{what}: a keyframe request");
    r.cleanup_stale();
    let (nacks, plis) = r.check_missing();
    assert!(nacks.is_empty() && plis.is_empty(), "{what}: after the stale cleanup");
}

/// D-10: FEC rebuilds a keyframe's lost packet, then the original arrives
/// late. It used to start a second assembly of the delivered keyframe, which
/// could never complete: NACKs for the rest of it, a keyframe request after
/// two NACK rounds and another when it went stale, and a keyframe-sized
/// buffer held for half a second. Keyframe 0 (how every stream starts, so a
/// "restart" by id) and a later keyframe alike.
#[test]
fn a_late_original_of_a_keyframe_fec_rebuilt_is_skipped() {
    for later in [false, true] {
        let pool = pool();
        let mut r = quick_receiver(pool);
        let key_id = if later {
            // Keyframe 0 and 30 deltas first; the late original is of keyframe 31.
            assert_eq!(r.process_packet(&UdpVideoPacket::new(S, 0, 0, 1, true, b"idr")).len(), 1);
            for fid in 1..=30 {
                assert_eq!(r.process_packet(&UdpVideoPacket::new(S, fid, 0, 1, false, b"d")).len(), 1);
            }
            31
        } else {
            0
        };
        let (packets, fec, whole) = frame_with_parity(key_id, 4, true);
        let mut got = Vec::new();
        for (i, p) in packets.iter().enumerate() {
            if i != 1 {
                got.extend(r.process_packet(p));
            }
        }
        got.extend(r.process_fec_packet(&fec));
        assert_eq!(got.len(), 1, "keyframe {key_id} rebuilt by FEC");
        assert_eq!(got[0].data, whole[..]);
        drop(got);
        // The next delta, then the lost original after all.
        assert_eq!(r.process_packet(&UdpVideoPacket::new(S, key_id + 1, 0, 1, false, b"d")).len(), 1);
        assert!(r.process_packet(&packets[1]).is_empty(), "keyframe {key_id} is not delivered twice");
        quiet(&mut r, &format!("late original of keyframe {key_id}"));
        // The stream goes on.
        assert_eq!(r.process_packet(&UdpVideoPacket::new(S, key_id + 2, 0, 1, false, b"d")).len(), 1);
        all_returned(pool.stats());
    }
}

/// D-10: a network duplicate of a keyframe's fragment after the keyframe was
/// delivered (no FEC involved) is skipped the same way.
#[test]
fn a_duplicate_keyframe_fragment_after_delivery_is_skipped() {
    let pool = pool();
    let mut r = quick_receiver(pool);
    let (packets, _, _) = frame_with_parity(0, 3, true);
    let mut got = Vec::new();
    for p in &packets {
        got.extend(r.process_packet(p));
    }
    assert_eq!(got.len(), 1);
    drop(got);
    for fid in 1..=3 {
        assert_eq!(r.process_packet(&UdpVideoPacket::new(S, fid, 0, 1, false, b"d")).len(), 1);
    }
    for p in &packets {
        assert!(r.process_packet(p).is_empty(), "a duplicate of a delivered keyframe's fragment");
    }
    quiet(&mut r, "duplicate keyframe fragments");
    all_returned(pool.stats());
}

/// What D-10's skip must not catch: a stream that restarts (frame ids from 0
/// again) a moment after its keyframe 0, once that keyframe is older than a
/// duplicate could be, or after a silence; and a keyframe far behind.
#[test]
fn a_restarted_stream_keyframe_is_still_accepted() {
    let mut r = VideoReceiver::with_pool(pool());
    assert_eq!(r.process_packet(&UdpVideoPacket::new(S, 0, 0, 1, true, b"idr")).len(), 1);
    for fid in 1..=10 {
        assert_eq!(r.process_packet(&UdpVideoPacket::new(S, fid, 0, 1, false, b"d")).len(), 1);
    }
    for s in r.senders.values_mut() {
        let (k, at) = s.last_keyframe.unwrap();
        s.last_keyframe = Some((k, at - RECENT_KEYFRAME_WINDOW));
    }
    assert_eq!(r.process_packet(&UdpVideoPacket::new(S, 0, 0, 1, true, b"new")).len(), 1, "a restart 10 frames after keyframe 0");
    assert_eq!(r.process_packet(&UdpVideoPacket::new(S, 1, 0, 1, false, b"d")).len(), 1);
}

/// D-11: the parity of a frame arrives before any of its data packets (a
/// reordering), then a data packet is lost. The parity used to be dropped
/// (no assembly to keep it in), so the frame could not be rebuilt; now it is
/// kept for the frame and rebuilds the lost packet.
#[test]
fn parity_ahead_of_its_frame_still_rebuilds_a_lost_packet() {
    let pool = pool();
    let mut r = quick_receiver(pool);
    assert_eq!(r.process_packet(&UdpVideoPacket::new(S, 0, 0, 1, true, b"idr")).len(), 1);
    for (fid, chunks) in [(1u32, 2u16), (2, 3), (3, 5)] {
        let (packets, fec, whole) = frame_with_parity(fid, chunks, false);
        assert!(r.process_fec_packet(&fec).is_empty());
        let mut got = Vec::new();
        for (i, p) in packets.iter().enumerate() {
            if i != chunks as usize / 2 {
                got.extend(r.process_packet(p));
            }
        }
        assert_eq!(got.len(), 1, "{chunks}-packet frame rebuilt from parity that came first");
        assert_eq!(got[0].data, whole[..]);
        assert_eq!(got[0].frame_id, fid);
    }
    quiet(&mut r, "parity first");
    all_returned(pool.stats());
}

/// D-11's store is bounded: parity for frames that never come (or garbage)
/// keeps at most MAX_EARLY_FEC per sender, allocated once, and ages out;
/// parity for a frame the cursor passed is late, not early, and isn't kept;
/// a sender nobody heard from keeps nothing. None of it takes a pooled buffer.
#[test]
fn early_parity_is_bounded_and_ages_out() {
    let pool = pool();
    let mut r = quick_receiver(pool);
    let unknown = UdpFecPacket::new("nobody", 9, 0, 3, 0, &[1; UDP_MAX_PAYLOAD]);
    assert!(r.process_fec_packet(&unknown).is_empty());
    assert!(r.senders.is_empty(), "parity alone never creates a sender");
    assert_eq!(r.process_packet(&UdpVideoPacket::new(S, 0, 0, 1, true, b"idr")).len(), 1);
    for fid in 1..=40 {
        assert_eq!(r.process_packet(&UdpVideoPacket::new(S, fid, 0, 1, false, b"d")).len(), 1);
    }
    let sender = |r: &VideoReceiver| r.senders.values().next().unwrap().early_fec.len();
    let late = UdpFecPacket::new(S, 39, 0, 3, 0, &[2; UDP_MAX_PAYLOAD]);
    assert!(r.process_fec_packet(&late).is_empty());
    assert_eq!(sender(&r), 0, "parity behind the cursor is late, not kept");
    let before = crate::test_alloc::allocations_on_this_thread();
    let mut seed = 0x9e37_79b9_u32;
    for i in 0..500u32 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let fid = 41 + (seed >> 8) % 100_000;
        let fec = UdpFecPacket::new(S, fid, (i % 7) as u16 * 5, 5, i as u16, &[i as u8; UDP_MAX_PAYLOAD]);
        assert!(r.process_fec_packet(&fec).is_empty());
        assert!(sender(&r) <= MAX_EARLY_FEC);
    }
    let allocated = crate::test_alloc::allocations_on_this_thread() - before;
    assert_eq!(sender(&r), MAX_EARLY_FEC);
    let cap = r.senders.values().next().unwrap().early_fec.capacity();
    assert_eq!(cap, MAX_EARLY_FEC, "allocated once, at its bound");
    assert!(allocated <= 1, "{allocated} allocations for 500 parity packets");
    std::thread::sleep(Duration::from_millis(7));
    r.cleanup_stale();
    assert_eq!(sender(&r), 0, "aged out with the stale timeout");
    assert_eq!(pool.stats().takes, 41, "parity takes no pooled buffer");
    all_returned(pool.stats());
}
