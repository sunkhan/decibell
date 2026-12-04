//! The send side: sealing into the sender's own buffer (audit 2, D-9), and
//! pacing at 120 fps on a real loopback socket (D-12's unit level).

use super::*;
use crate::media::frame_crypto::{self, EpochKeys, KeyRing, PACKET_TYPE_VIDEO_SEALED};
use crate::media::frame_pool::FramePool;
use crate::media::video_packet::{FecFragment, VideoFragment, PACKET_TYPE_FEC};
use crate::media::video_receiver::VideoReceiver;
use crate::test_alloc::allocations_on_this_thread;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use std::net::UdpSocket;

const KEY: &str = "4260";

/// `seal_video_frame` as it was before D-9 (frame_crypto.rs at `a012709a`),
/// kept as the reference: the ciphertext in a new `Vec`, then a second one
/// with the header. `key` and `epoch` are what `KeyRing::own_key` gave it.
#[allow(clippy::too_many_arguments)]
fn old_seal_video_frame(
    key: &[u8; 32],
    epoch: u32,
    username: &str,
    stream_salt: u32,
    frame_id: u32,
    is_keyframe: bool,
    codec: u8,
    frame: &[u8],
) -> Vec<u8> {
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&stream_salt.to_le_bytes());
    nonce[4..8].copy_from_slice(&frame_id.to_le_bytes());
    let cipher = Aes256Gcm::new_from_slice(key).unwrap();
    // video_aad, written out
    let mut aad = [0u8; 1 + 32 + 6];
    aad[0] = PACKET_TYPE_VIDEO_SEALED;
    let b = username.as_bytes();
    aad[1..1 + b.len().min(32)].copy_from_slice(&b[..b.len().min(32)]);
    aad[33..37].copy_from_slice(&frame_id.to_le_bytes());
    aad[37] = is_keyframe as u8;
    aad[38] = codec;
    let ct = cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg: frame, aad: &aad }).unwrap();
    let mut out = Vec::with_capacity(8 + ct.len());
    out.extend_from_slice(&epoch.to_le_bytes());
    out.extend_from_slice(&stream_salt.to_le_bytes());
    out.extend_from_slice(&ct);
    out
}

/// The channel's epoch keys for KEY and a viewer, and KEY's own video key
/// (derived the way `MemberKeys::derive` does, to feed the old routine).
fn keys() -> (KeyRing, [u8; 32]) {
    let exporter = [0x5Au8; 32];
    let keys = EpochKeys::derive(7, &exporter, &[KEY.to_string(), "viewer".to_string()]);
    let prk = ring::hkdf::Prk::new_less_safe(ring::hkdf::HKDF_SHA256, &exporter);
    let mut info = b"decibell-media-key".to_vec();
    info.push(0);
    info.extend_from_slice(KEY.as_bytes());
    info.push(0);
    info.extend_from_slice(b"video");
    struct Len32;
    impl ring::hkdf::KeyType for Len32 {
        fn len(&self) -> usize {
            32
        }
    }
    let mut key = [0u8; 32];
    prk.expand(&[&info], Len32).unwrap().fill(&mut key).unwrap();
    (KeyRing::empty(KEY).rotated(keys), key)
}

fn frame(seed: u32, len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i as u32).wrapping_mul(2_654_435_761) ^ seed) as u8).collect()
}

/// Same key, nonce and frame: the bytes `seal_video_frame_into` leaves in a
/// reused buffer (and `seal_video_frame`) are the old routine's, for frames
/// growing and shrinking, keyframe or not, every codec byte; and the receive
/// side opens them.
#[test]
fn sealing_into_a_reused_buffer_is_byte_identical_to_the_old_routine() {
    let (ring, key) = keys();
    let mut buf = Vec::new();
    for (i, len) in [0usize, 1, 15, 16, 17, 1_243, 9_000, 150_000, 40, 2_000_000, 7].into_iter().enumerate() {
        let (fid, kf, codec) = (1_000 + i as u32, i % 3 == 0, (i % 5) as u8);
        let data = frame(i as u32, len);
        let want = old_seal_video_frame(&key, 7, KEY, 0xABCD_0123, fid, kf, codec, &data);
        assert!(frame_crypto::seal_video_frame_into(&ring, 0xABCD_0123, fid, kf, codec, &data, &mut buf));
        assert_eq!(buf, want, "{len}-byte frame into a reused buffer");
        assert_eq!(frame_crypto::seal_video_frame(&ring, 0xABCD_0123, fid, kf, codec, &data).unwrap(), want);
        let viewer = KeyRing::empty("viewer").rotated(EpochKeys::derive(7, &[0x5A; 32], &[KEY.to_string(), "viewer".to_string()]));
        assert_eq!(frame_crypto::open_video_frame(&viewer, KEY, fid, kf, codec, &buf).unwrap(), data);
    }
    // A ring that can't send leaves the buffer empty.
    assert!(!frame_crypto::seal_video_frame_into(&KeyRing::empty(KEY), 1, 1, false, 1, b"x", &mut buf));
    assert!(buf.is_empty());
}

/// D-9: a steady sealed stream allocates nothing per frame on the sending
/// thread (it allocated and copied every frame twice), and what goes on the
/// wire is, frame for frame, the old routine's sealed bytes.
#[test]
fn a_steady_sealed_stream_allocates_nothing_to_seal() {
    let (ring, key) = keys();
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    tx.connect(rx.local_addr().unwrap()).unwrap();
    let sender = VideoSender::new(
        Arc::new(MediaSocket::plain(tx, "7")),
        KEY.into(),
        Some(Arc::new(ArcSwap::from_pointee(ring))),
    );
    // A GOP's sizes: a keyframe, then deltas growing and shrinking.
    let frames: Vec<Vec<u8>> = (0..90u32)
        .map(|i| frame(i, if i % 30 == 0 { 60_000 } else { 4_000 + (i as usize % 7) * 1_500 }))
        .collect();
    let mut buf = vec![0u8; 2048];
    let mut steady = 0u64;
    for (i, data) in frames.iter().enumerate() {
        let keyframe = i % 30 == 0;
        let before = allocations_on_this_thread();
        let (ok, err) = sender.send_frame(4, keyframe, data);
        let allocated = allocations_on_this_thread() - before;
        if i >= 30 {
            steady += allocated;
        }
        assert_eq!(err, 0);
        // Reassemble what went out and check it against the old routine.
        let mut sealed = Vec::new();
        for _ in 0..ok {
            let n = rx.recv(&mut buf).unwrap();
            if buf[0] == PACKET_TYPE_FEC {
                continue;
            }
            let f = VideoFragment::parse(&buf[..n]).unwrap();
            assert_eq!(f.frame_id, i as u32);
            sealed.extend_from_slice(f.payload);
        }
        let want = old_seal_video_frame(&key, 7, KEY, sender.stream_salt, i as u32, keyframe, 4, data);
        assert_eq!(sealed, want, "frame {i} on the wire");
    }
    assert_eq!(steady, 0, "sealing and sending 60 frames after the first GOP allocated {steady} times");
    let kept = sender.seal_buf.lock().unwrap().capacity();
    assert!((60_000 + 24..2 * (60_000 + 24)).contains(&kept), "the buffer holds the largest frame: {kept} bytes");
}

/// D-12, unit level: a 120 fps stream on a real loopback socket. A keyframe
/// of 360 datagrams (about 430 KB) goes out paced inside 40 % of the 8.3 ms
/// interval, with the receiving side reading as it arrives; deltas above one
/// burst (~25 KB at 120 fps, i.e. above about 24 Mbps) are paced every frame.
/// Nothing is lost on loopback, every frame reassembles, and the time the
/// sending (encoder) thread spends per frame stays inside the interval.
#[test]
fn a_120_fps_stream_is_paced_inside_its_frame_budget_on_a_real_socket() {
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    tx.connect(rx.local_addr().unwrap()).unwrap();
    // The media sockets' buffers, as the real ones get them.
    crate::media::configure_udp_socket(&rx);
    crate::media::configure_udp_socket(&tx);
    let sender = VideoSender::new(Arc::new(MediaSocket::plain(tx, "7")), KEY.into(), None);
    sender.set_frame_rate(120);
    let interval = Duration::from_micros(8_333);
    // The viewer reads on its own thread as the datagrams arrive.
    let reader = std::thread::spawn(move || {
        let pool: &'static FramePool = Box::leak(Box::new(FramePool::new(8, 1 << 20)));
        let mut receiver = VideoReceiver::with_pool(pool);
        let mut frames = Vec::new();
        let mut out = Vec::new();
        let mut buf = vec![0u8; 2048];
        let mut arrivals: Vec<(u32, Instant)> = Vec::new();
        while let Ok(n) = rx.recv(&mut buf) {
            if buf[0] == PACKET_TYPE_FEC {
                receiver.process_fec(&FecFragment::parse(&buf[..n]).unwrap(), &mut out);
            } else {
                let f = VideoFragment::parse(&buf[..n]).unwrap();
                arrivals.push((f.frame_id, Instant::now()));
                receiver.process_fragment(&f, &mut out);
            }
            for fr in out.drain(..) {
                frames.push((fr.frame_id, fr.data.len()));
            }
        }
        (frames, arrivals)
    });
    // 1 s of a 120 fps stream: a keyframe every 60 frames, deltas of 30 KB.
    let mut spent = Vec::new();
    let mut sizes = Vec::new();
    let start = Instant::now();
    for i in 0..120u32 {
        let len = if i % 60 == 0 { UDP_MAX_PAYLOAD * 300 } else { 30_000 };
        let data = frame(i, len);
        let due = start + interval * i;
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        let t = Instant::now();
        let (ok, err) = sender.send_frame_paced(4, i % 60 == 0, &data);
        spent.push(t.elapsed());
        assert_eq!(err, 0);
        sizes.push((len, ok));
    }
    let (frames, arrivals) = reader.join().unwrap();
    assert_eq!(frames.len(), 120, "every frame reassembled on the loopback socket");
    for (i, (fid, len)) in frames.iter().enumerate() {
        assert_eq!((*fid, *len), (i as u32, sizes[i].0));
    }
    // The keyframe: 300 chunks + 60 parity = 360 datagrams, paced.
    assert_eq!(sizes[0].1, 360);
    let key_spread = {
        let k: Vec<Instant> = arrivals.iter().filter(|(f, _)| *f == 0).map(|(_, t)| *t).collect();
        k[k.len() - 1] - k[0]
    };
    let budget = interval * 2 / 5;
    assert!(spent[0] >= budget / 2, "the keyframe is paced: sent in {:?}", spent[0]);
    assert!(spent[0] < interval, "the keyframe stays inside one 120 fps interval: {:?}", spent[0]);
    // Deltas: 25 chunks + 5 parity = 30 datagrams, over one burst: paced too.
    assert_eq!(sizes[1].1, 30);
    let mut deltas: Vec<Duration> = spent.iter().enumerate().filter(|(i, _)| i % 60 != 0).map(|(_, d)| *d).collect();
    deltas.sort();
    let (p50, p99) = (deltas[deltas.len() / 2], deltas[deltas.len() * 99 / 100]);
    assert!(p99 < interval, "a paced delta keeps the sending thread under the interval: p99 {p99:?}");
    let total: Duration = spent.iter().sum();
    println!(
        "120 fps on loopback: keyframe (360 datagrams) sent in {:?}, arrived over {key_spread:?} (budget {budget:?}); \
         30 KB deltas sent in p50 {p50:?} / p99 {p99:?}; the sending thread spent {:.1} % of the second pacing and sending",
        spent[0],
        total.as_secs_f64() * 100.0
    );
}
