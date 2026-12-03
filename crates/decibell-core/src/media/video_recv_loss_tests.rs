//! A watched frame that doesn't open is a lost frame (audit 2, D-8), with
//! real sealing: the streamer's `VideoSender` seals each frame under its
//! current MLS epoch and puts it on a loopback socket (FEC included); the
//! viewer's receive path takes every datagram.

use super::*;
use crate::media::frame_crypto::{EpochKeys, KeyRing};
use crate::media::media_socket::MediaSocket;
use crate::media::video_packet::PACKET_TYPE_FEC;
use crate::media::video_pipeline::VideoSender;
use arc_swap::ArcSwap;
use std::net::UdpSocket;
use std::sync::Arc;
use std::time::Duration;

const KEY: &str = "4251";

/// What the viewer's decoder was handed, frame by frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Handed {
    frame_id: u32,
    keyframe: bool,
    discontinuity: bool,
}

/// A frame's bytes: its id first (so the viewer can tell which frame it got),
/// then filler of `len` bytes in all.
fn frame_bytes(frame_id: u32, len: usize) -> Vec<u8> {
    let mut v: Vec<u8> = (0..len).map(|i| (i as u32 ^ frame_id.wrapping_mul(2_654_435_761)) as u8).collect();
    v[..4].copy_from_slice(&frame_id.to_le_bytes());
    v
}

/// The streamer merges a commit at frame 10 and seals from then on under
/// epoch 2; the viewer holds only epoch 1 until frame 20, when it merges too
/// (a committer seals under the new epoch on its own COMMIT_RES, the others
/// wait for the broadcast). The viewer is told nothing about it: frames 10 to
/// 19 simply don't open. Its keyframe request reaches the streamer, whose
/// keyframe answers it a few frames later (frame 22: after the viewer
/// merged); the next periodic keyframe would be frame 60.
///
/// The decoder must never be handed a delta whose reference it lacks: before
/// the fix frame 10 was dropped after the cursor moved past it, frames 11 to
/// 19 didn't open either, and frames 20 and 21 were handed over against a
/// picture the decoder never got (a smear until frame 60), with no keyframe
/// request. Now: frames 0–9, then keyframe 22 (flagged as following a loss),
/// then 23 on; exactly one keyframe request, sent when frame 10 failed.
#[test]
fn a_frame_under_an_epoch_the_viewer_lacks_is_a_lost_frame() {
    crate::events::testing::install_recording_sink();
    crate::media::watch_stream_add(KEY);
    crate::events::set_stream_frame_sink(KEY, true);

    let e1 = EpochKeys::derive(1, &[1u8; 32], &[KEY.to_string(), "me".to_string()]);
    let e2 = EpochKeys::derive(2, &[2u8; 32], &[KEY.to_string(), "me".to_string()]);
    let sender_ring = Arc::new(ArcSwap::from_pointee(KeyRing::empty(KEY).rotated(e1.clone())));
    let viewer_ring = Arc::new(ArcSwap::from_pointee(KeyRing::empty("me").rotated(e1)));

    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    tx.connect(rx.local_addr().unwrap()).unwrap();
    let sender = VideoSender::new(Arc::new(MediaSocket::plain(tx, "7")), KEY.into(), Some(sender_ring.clone()));

    let pool: &'static FramePool = Box::leak(Box::new(FramePool::new(16, 4 << 20)));
    let mut path = VideoRecvPath::new(Some(viewer_ring.clone()), Instant::now(), pool);
    // Spaced wider than this test runs, so what counts is how many requests
    // the receiver raised, not how fast this machine is.
    path.receiver().set_pli_interval(Duration::from_secs(60));

    let mut handed: Vec<Handed> = Vec::new();
    let mut requests: Vec<u32> = Vec::new(); // the frame after which each went out
    let mut answer_at: Option<u32> = None;
    let mut buf = vec![0u8; 2048];
    for fid in 0..80u32 {
        if fid == 10 {
            sender_ring.store(Arc::new(sender_ring.load().rotated(e2.clone())));
        }
        if fid == 20 {
            viewer_ring.store(Arc::new(viewer_ring.load().rotated(e2.clone())));
        }
        let keyframe = fid == 0 || fid == 60 || answer_at == Some(fid);
        let bytes = frame_bytes(fid, if keyframe { 9_000 } else { 3_000 });
        let (ok, err) = sender.send_frame(1, keyframe, &bytes);
        assert_eq!(err, 0);
        for _ in 0..ok {
            let n = rx.recv(&mut buf).expect("the frame's datagrams");
            let control = path.on_datagram(&buf[..n], &mut |f: StreamFrame| {
                handed.push(Handed {
                    frame_id: u32::from_le_bytes(f.data[..4].try_into().unwrap()),
                    keyframe: f.keyframe,
                    discontinuity: f.discontinuity,
                });
            });
            assert_eq!(control, Control::None);
            assert!(buf[0] == crate::media::frame_crypto::PACKET_TYPE_VIDEO_SEALED || buf[0] == PACKET_TYPE_FEC);
        }
        let (nacks, plis) = path.receiver().check_missing();
        assert!(nacks.is_empty(), "frame {fid}: nothing is missing on loopback");
        if !plis.is_empty() {
            assert_eq!(plis, vec![KEY.to_string()]);
            requests.push(fid);
            // The streamer's encoder answers with a keyframe a few frames on.
            answer_at.get_or_insert(fid + 12);
        }
        path.receiver().cleanup_stale();
    }

    println!("handed to the decoder: {:?}", handed.iter().map(|h| h.frame_id).collect::<Vec<_>>());
    println!("keyframe requests after frames {requests:?}; frames that did not open: {}", path.frames_not_opened());
    assert_eq!(requests, vec![10], "one keyframe request, at once");
    assert_eq!(path.frames_not_opened(), 1, "only frame 10 was opened in vain: the deltas after it never reached the decrypt");
    let want: Vec<u32> = (0..10).chain(22..80).collect();
    assert_eq!(handed.iter().map(|h| h.frame_id).collect::<Vec<_>>(), want);
    for pair in handed.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        assert!(b.keyframe || b.frame_id == a.frame_id + 1, "delta {} handed after {} (its reference missing)", b.frame_id, a.frame_id);
    }
    let resumed = handed.iter().find(|h| h.frame_id == 22).unwrap();
    assert!(resumed.keyframe && resumed.discontinuity, "the picture resumes at the first keyframe that opens, flagged as after a loss");
    assert_eq!(handed.iter().filter(|h| h.discontinuity).count(), 1, "no other frame is flagged");

    drop(path);
    let stats = pool.stats();
    assert_eq!(stats.returned + stats.dropped, stats.takes, "every pooled buffer came back: {stats:?}");
    crate::media::watch_stream_remove(KEY);
}

/// The same loss when the keyframe that answers arrives before the viewer
/// merged (it doesn't open either): the chain keeps waiting and asks again
/// once the request spacing allows, and the first keyframe that opens is the
/// one the picture resumes at. Nothing between reaches the decoder.
#[test]
fn a_keyframe_that_does_not_open_keeps_the_chain_waiting() {
    const KEY2: &str = "4252";
    crate::events::testing::install_recording_sink();
    crate::media::watch_stream_add(KEY2);
    crate::events::set_stream_frame_sink(KEY2, true);
    let e1 = EpochKeys::derive(1, &[3u8; 32], &[KEY2.to_string(), "me".to_string()]);
    let e2 = EpochKeys::derive(2, &[4u8; 32], &[KEY2.to_string(), "me".to_string()]);
    let sender_ring = Arc::new(ArcSwap::from_pointee(KeyRing::empty(KEY2).rotated(e1.clone())));
    let viewer_ring = Arc::new(ArcSwap::from_pointee(KeyRing::empty("me").rotated(e1)));
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    tx.connect(rx.local_addr().unwrap()).unwrap();
    let sender = VideoSender::new(Arc::new(MediaSocket::plain(tx, "7")), KEY2.into(), Some(sender_ring.clone()));
    let pool: &'static FramePool = Box::leak(Box::new(FramePool::new(16, 4 << 20)));
    let mut path = VideoRecvPath::new(Some(viewer_ring.clone()), Instant::now(), pool);
    // Every maintenance pass may ask: the streamer answers each request at
    // its next frame.
    path.receiver().set_pli_interval(Duration::ZERO);
    let mut handed: Vec<Handed> = Vec::new();
    let mut asked = false;
    let mut requests = 0;
    let mut buf = vec![0u8; 2048];
    for fid in 0..40u32 {
        if fid == 5 {
            sender_ring.store(Arc::new(sender_ring.load().rotated(e2.clone())));
        }
        if fid == 15 {
            viewer_ring.store(Arc::new(viewer_ring.load().rotated(e2.clone())));
        }
        let keyframe = fid == 0 || std::mem::take(&mut asked);
        let (ok, _) = sender.send_frame(1, keyframe, &frame_bytes(fid, if keyframe { 6_000 } else { 2_000 }));
        for _ in 0..ok {
            let n = rx.recv(&mut buf).unwrap();
            path.on_datagram(&buf[..n], &mut |f: StreamFrame| {
                handed.push(Handed {
                    frame_id: u32::from_le_bytes(f.data[..4].try_into().unwrap()),
                    keyframe: f.keyframe,
                    discontinuity: f.discontinuity,
                })
            });
        }
        let (_, plis) = path.receiver().check_missing();
        if !plis.is_empty() {
            requests += 1;
            asked = true;
        }
    }
    println!("handed: {:?}; {requests} keyframe requests", handed.iter().map(|h| h.frame_id).collect::<Vec<_>>());
    // Frames 0–4 open; 5 fails (a request); the keyframes 6–14 that answer
    // fail too (a request each); keyframe 15, sent once the viewer merged,
    // opens, and the stream goes on from it.
    let ids: Vec<u32> = handed.iter().map(|h| h.frame_id).collect();
    assert_eq!(ids, (0..5).chain(15..40).collect::<Vec<_>>());
    assert!(handed.iter().find(|h| h.frame_id == 15).is_some_and(|h| h.keyframe && h.discontinuity));
    assert_eq!(requests, 10, "a request after frame 5 and after each keyframe that didn't open (6 to 14)");
    assert_eq!(path.frames_not_opened(), 10);
    crate::media::watch_stream_remove(KEY2);
}
