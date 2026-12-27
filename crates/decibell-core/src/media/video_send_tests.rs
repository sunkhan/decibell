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
use std::cell::RefCell;
use std::net::UdpSocket;
use std::rc::Rc;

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
    crate::media::configure_udp_socket(&rx);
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
    assert_eq!(
        sender.history.lock().unwrap().slots.len(),
        HISTORY_DEFAULT_SLOTS,
        "send history allocated once on the first frame"
    );
    // Serving a NACK from the warm history allocates nothing on this thread.
    let before = allocations_on_this_thread();
    let (resent, refused) = sender.resend(89, [0u16, 1].into_iter());
    let resend_allocs = allocations_on_this_thread() - before;
    assert_eq!((resent, refused), (2, 0));
    assert_eq!(resend_allocs, 0, "serving a NACK allocated {resend_allocs} times");
    for _ in 0..2 {
        assert!(rx.recv(&mut buf).unwrap() > 0);
    }
}

/// What the viewer of [`a_120_fps_stream_is_paced_inside_its_frame_budget_on_a_real_socket`]
/// has read: the frames reassembled, and each read's datagrams with the (virtual) time it read
/// them at.
struct Viewer {
    rx: UdpSocket,
    receiver: VideoReceiver,
    out: Vec<crate::media::video_receiver::ReassembledFrame>,
    buf: Vec<u8>,
    frames: Vec<(u32, usize)>,
    /// One entry per read that found something: (when, (frame id, datagrams) per frame).
    reads: Vec<(Instant, Vec<(u32, usize)>)>,
}

impl Viewer {
    /// Everything that arrived, read at `at` (on loopback a datagram is in the receiving
    /// socket's queue when `send` returns).
    fn drain(&mut self, at: Instant) {
        let mut read: Vec<(u32, usize)> = Vec::new();
        loop {
            let n = match self.rx.recv(&mut self.buf) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("recv: {e}"),
            };
            let fid = if self.buf[0] == PACKET_TYPE_FEC {
                let f = FecFragment::parse(&self.buf[..n]).unwrap();
                self.receiver.process_fec(&f, &mut self.out);
                f.frame_id
            } else {
                let f = VideoFragment::parse(&self.buf[..n]).unwrap();
                self.receiver.process_fragment(&f, &mut self.out);
                f.frame_id
            };
            match read.last_mut() {
                Some((id, count)) if *id == fid => *count += 1,
                _ => read.push((fid, 1)),
            }
            for fr in self.out.drain(..) {
                self.frames.push((fr.frame_id, fr.data.len()));
            }
        }
        if !read.is_empty() {
            self.reads.push((at, read));
        }
    }
}

/// D-12, unit level: a 120 fps stream on a real loopback socket. A keyframe
/// of 360 datagrams (about 430 KB) goes out paced inside 40 % of the 8.3 ms
/// interval, the viewer reading each burst as it arrives; deltas above one
/// burst (~25 KB at 120 fps, i.e. above about 24 Mbps) are paced every frame.
/// Nothing is lost on loopback, every frame reassembles, and the time the
/// sending (encoder) thread spends per frame stays inside the interval.
///
/// On the pacing's virtual clock (`pace_clock::Virtual`, audit 2): a pause
/// takes exactly its length and the sending none, so the times below are the
/// schedule `send_wire` keeps, whatever else the machine is doing. (On the
/// machine's clock this test failed when a build ran beside it: a sleep that
/// overslept pushed a frame past its interval.) The viewer reads at each pause
/// and after each frame, on the sending thread, which is what a reader that
/// keeps up does; the sockets are the real ones, with the media sockets' buffers.
#[test]
fn a_120_fps_stream_is_paced_inside_its_frame_budget_on_a_real_socket() {
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_nonblocking(true).unwrap();
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    tx.connect(rx.local_addr().unwrap()).unwrap();
    // The media sockets' buffers, as the real ones get them.
    crate::media::configure_udp_socket(&rx);
    crate::media::configure_udp_socket(&tx);
    let sender = VideoSender::new(Arc::new(MediaSocket::plain(tx, "7")), KEY.into(), None);
    sender.set_frame_rate(120);
    let interval = Duration::from_micros(8_333);
    let pool: &'static FramePool = Box::leak(Box::new(FramePool::new(8, 1 << 20)));
    let viewer = Rc::new(RefCell::new(Viewer {
        rx,
        receiver: VideoReceiver::with_pool(pool),
        out: Vec::new(),
        buf: vec![0u8; 2048],
        frames: Vec::new(),
        reads: Vec::new(),
    }));
    let clock = super::pace_clock::Virtual::start();
    {
        let viewer = viewer.clone();
        clock.on_pause(move |at| viewer.borrow_mut().drain(at));
    }
    // 1 s of a 120 fps stream: a keyframe every 60 frames, deltas of 30 KB, each
    // frame handed over on its 120 fps schedule.
    let mut spent = Vec::new();
    let mut sizes = Vec::new();
    let start = clock.start_instant();
    for i in 0..120u32 {
        let len = if i % 60 == 0 { UDP_MAX_PAYLOAD * 300 } else { 30_000 };
        let data = frame(i, len);
        clock.set(start + interval * i);
        let t = clock.now();
        let (ok, err) = sender.send_frame_paced(4, i % 60 == 0, &data);
        spent.push(clock.now() - t);
        viewer.borrow_mut().drain(clock.now());
        assert_eq!(err, 0);
        sizes.push((len, ok));
    }
    drop(clock);
    let viewer = Rc::try_unwrap(viewer).ok().unwrap().into_inner();
    assert_eq!(viewer.frames.len(), 120, "every frame reassembled on the loopback socket");
    for (i, (fid, len)) in viewer.frames.iter().enumerate() {
        assert_eq!((*fid, *len), (i as u32, sizes[i].0));
    }

    // The keyframe: 300 chunks + 60 parity = 360 datagrams, in the healthy
    // keyframe plan's bursts at its step: its last burst leaves (groups − 1)
    // steps after its first, inside 85 % of the 8.33 ms interval.
    assert_eq!(sizes[0].1, 360);
    let key = pace_plan_for(360, 8_333, true, false).expect("a 120 fps keyframe is paced");
    let groups = 360usize.div_ceil(key.burst) as u32;
    assert_eq!(spent[0], key.gap * (groups - 1), "the keyframe's pauses");
    let budget = Duration::from_micros(8_333u64 * 17 / 20);
    assert!(key.budget <= budget);
    assert!(spent[0] >= budget / 2, "the keyframe is paced: sent over {:?}", spent[0]);
    assert!(spent[0] <= budget, "the keyframe stays inside its budget: {:?}", spent[0]);
    // Read as it arrived: one read per burst, a step apart, none above the burst size.
    for frame_id in [0u32, 60] {
        let bursts: Vec<(Instant, usize)> = viewer
            .reads
            .iter()
            .filter_map(|(at, read)| read.iter().find(|(f, _)| *f == frame_id).map(|(_, n)| (*at, *n)))
            .collect();
        assert_eq!(bursts.len(), groups as usize, "keyframe {frame_id} arrived in {} reads", bursts.len());
        assert_eq!(bursts.iter().map(|(_, n)| n).sum::<usize>(), 360);
        assert!(bursts.iter().all(|(_, n)| *n <= key.burst), "a burst above {} datagrams: {bursts:?}", key.burst);
        for pair in bursts.windows(2) {
            assert_eq!(pair[1].0 - pair[0].0, key.gap, "keyframe {frame_id}'s bursts a step apart");
        }
    }

    // Deltas: 25 chunks + 5 parity = 30 datagrams, paced across 80 % of the
    // 8.33 ms interval in small bursts, well inside the interval.
    assert_eq!(sizes[1].1, 30);
    let delta = pace_plan_for(30, 8_333, false, false).expect("a 30-datagram delta at 120 fps is paced");
    let delta_groups = 30usize.div_ceil(delta.burst) as u32;
    assert!(delta.burst <= 3 && delta.gap >= Duration::from_micros(PACE_MIN_GAP_US));
    for (i, d) in spent.iter().enumerate().filter(|(i, _)| i % 60 != 0) {
        assert_eq!(*d, delta.gap * (delta_groups - 1), "delta {i}'s pauses");
        assert!(*d < interval);
    }
    let total: Duration = spent.iter().sum();
    println!(
        "120 fps on loopback (the pacing's schedule): keyframe (360 datagrams) in {groups} bursts of up to {} over {:?} \
         (budget {budget:?}); 30 KB deltas in 2 bursts over {:?}; the sending thread pauses {:.1} % of the second",
        key.burst,
        spent[0],
        delta.gap,
        total.as_secs_f64() * 100.0
    );
}

fn plain_pair() -> (UdpSocket, Arc<MediaSocket>) {
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    crate::media::configure_udp_socket(&rx);
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    tx.connect(rx.local_addr().unwrap()).unwrap();
    crate::media::configure_udp_socket(&tx);
    (rx, Arc::new(MediaSocket::plain(tx, KEY)))
}

fn drain_nonblocking(rx: &UdpSocket) -> Vec<Vec<u8>> {
    rx.set_nonblocking(true).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        match rx.recv(&mut buf) {
            Ok(n) => out.push(buf[..n].to_vec()),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("recv: {e}"),
        }
    }
    rx.set_nonblocking(false).unwrap();
    out
}

#[test]
fn a_nacked_packet_is_resent_byte_for_byte() {
    for sealed in [false, true] {
        let (rx, sock) = plain_pair();
        let ring = sealed.then(|| Arc::new(ArcSwap::from_pointee(keys().0)));
        let sender = VideoSender::new(sock, KEY.into(), ring);
        sender.set_total_bitrate(10_000);

        let payload = frame(99, UDP_MAX_PAYLOAD * 7 + 313);
        let (ok, err) = sender.send_frame(4, true, &payload);
        assert_eq!(err, 0);

        let mut originals: std::collections::HashMap<u16, Vec<u8>> = std::collections::HashMap::new();
        let mut buf = [0u8; 2048];
        for _ in 0..ok {
            let n = rx.recv(&mut buf).unwrap();
            if buf[0] == PACKET_TYPE_FEC {
                continue;
            }
            let frag = VideoFragment::parse(&buf[..n]).unwrap();
            originals.insert(frag.packet_index, buf[..n].to_vec());
        }
        assert_eq!(originals.len(), 8);

        let want = [1u16, 4, 7];
        let before = crate::media::stream_counters::snapshot();
        let (resent, refused) = sender.resend(0, want.into_iter());
        let after = crate::media::stream_counters::snapshot();
        assert_eq!((resent, refused), (3, 0), "sealed={sealed}");
        assert!(after.nacks_received >= before.nacks_received + 1);
        assert!(after.resent >= before.resent + 3);

        for idx in want {
            let n = rx.recv(&mut buf).unwrap();
            assert_eq!(
                &buf[..n],
                originals[&idx].as_slice(),
                "sealed={sealed} packet {idx} resent byte for byte"
            );
        }
    }
}

#[test]
fn a_call_resend_is_sealed_afresh_and_opens() {
    use crate::media::media_socket::SocketKeys;

    let k_ab = [0x11u8; 32];
    let k_ba = [0x22u8; 32];
    let s_ab = [0xA1, 0xA2, 0xA3, 0xA4];
    let s_ba = [0xB1, 0xB2, 0xB3, 0xB4];

    let tx_raw = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mid_raw = UdpSocket::bind("127.0.0.1:0").unwrap();
    let rx_raw = UdpSocket::bind("127.0.0.1:0").unwrap();
    mid_raw.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    rx_raw.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let rx_addr = rx_raw.local_addr().unwrap();

    let tx_sock = Arc::new(MediaSocket::sealed(
        tx_raw,
        SocketKeys { tx_key: k_ab, rx_key: k_ba, tx_salt: s_ab, rx_salt: s_ba },
        "caller",
    ));
    tx_sock.set_peer(mid_raw.local_addr().unwrap());
    let rx_sock = MediaSocket::sealed(
        rx_raw,
        SocketKeys { tx_key: k_ba, rx_key: k_ab, tx_salt: s_ba, rx_salt: s_ab },
        "callee",
    );

    let sender = VideoSender::new(tx_sock, "caller".into(), None);
    let (ok, err) = sender.send_frame(1, true, &frame(1, 500));
    assert_eq!((ok, err), (1, 0));

    let mut outer1 = [0u8; 2048];
    let n1 = mid_raw.recv(&mut outer1).unwrap();
    mid_raw.send_to(&outer1[..n1], rx_addr).unwrap();
    let mut inner1 = [0u8; 2048];
    let in1 = rx_sock.recv(&mut inner1).unwrap();
    assert_eq!(inner1[0], PACKET_TYPE_VIDEO);

    let (resent, refused) = sender.resend(0, [0u16].into_iter());
    assert_eq!((resent, refused), (1, 0));

    let mut outer2 = [0u8; 2048];
    let n2 = mid_raw.recv(&mut outer2).unwrap();
    assert_ne!(&outer1[..n1], &outer2[..n2], "outer sealed datagram must use a fresh counter");
    assert_ne!(&outer1[1..9], &outer2[1..9], "outer counter advances");
    mid_raw.send_to(&outer2[..n2], rx_addr).unwrap();

    let mut inner2 = [0u8; 2048];
    let in2 = rx_sock.recv(&mut inner2).unwrap();
    assert_eq!(&inner1[..in1], &inner2[..in2], "inner VIDEO datagram is byte-identical");
}

#[test]
fn a_packet_is_resent_at_most_twice_and_not_twice_in_the_dedupe_window() {
    let (rx, sock) = plain_pair();
    let sender = VideoSender::new(sock, KEY.into(), None);
    sender.set_total_bitrate(10_000);

    let clock = super::pace_clock::Virtual::start();
    let t0 = clock.start_instant();

    let (ok, err) = sender.send_frame(1, true, &frame(1, UDP_MAX_PAYLOAD * 3));
    assert_eq!(err, 0);
    assert!(ok >= 3);
    let _ = drain_nonblocking(&rx);

    // Resend #1 succeeds.
    assert_eq!(sender.resend(0, [1u16].into_iter()), (1, 0));
    // Immediate duplicate NACK (0 ms) is refused.
    assert_eq!(sender.resend(0, [1u16].into_iter()), (0, 1));
    // Still inside the dedupe window: refused.
    clock.set(t0 + RESEND_DEDUPE - Duration::from_millis(1));
    assert_eq!(sender.resend(0, [1u16].into_iter()), (0, 1));
    // At the window's end: resend #2 succeeds.
    clock.set(t0 + RESEND_DEDUPE);
    assert_eq!(sender.resend(0, [1u16].into_iter()), (1, 0));
    // Past the window again: already sent twice, never a 3rd time.
    clock.set(t0 + Duration::from_millis(100));
    assert_eq!(sender.resend(0, [1u16].into_iter()), (0, 1));
    assert_eq!(drain_nonblocking(&rx).len(), 2);

    // Duplicate index in the same NACK is only sent once.
    assert_eq!(sender.resend(0, [0u16, 0, 0].into_iter()), (1, 2));
    assert_eq!(drain_nonblocking(&rx).len(), 1);

    // A single NACK sends at most MAX_RESENDS_PER_NACK (24) datagrams.
    sender.send_frame(1, false, &frame(2, UDP_MAX_PAYLOAD * 30));
    let _ = drain_nonblocking(&rx);
    let (resent, refused) = sender.resend(1, 0..30u16);
    assert_eq!((resent as usize, refused), (MAX_RESENDS_PER_NACK, 0));
    assert_eq!(drain_nonblocking(&rx).len(), MAX_RESENDS_PER_NACK);
}

#[test]
fn resends_stay_inside_a_tenth_of_the_bitrate() {
    let (rx, sock) = plain_pair();
    let sender = VideoSender::new(sock, KEY.into(), None);
    let total_kbps = 10_000u32;
    let budget_bps = (total_kbps as usize) * 1000 / 8 / 10; // 125_000 B/s
    sender.set_total_bitrate(total_kbps);

    let clock = super::pace_clock::Virtual::start();
    let t0 = clock.start_instant();

    // 5 frames x 40 full chunks = 200 packets (~249 KB), all inside the 520-slot ring.
    for f in 0..5u32 {
        let (_, err) = sender.send_frame(1, f == 0, &frame(f, UDP_MAX_PAYLOAD * 40));
        assert_eq!(err, 0);
        let _ = drain_nonblocking(&rx);
    }

    // Flood NACKs starting at t0: bytes resent must stay inside the bounded
    // 250 ms burst bucket (+ tiny refill during resend mini-burst pacing).
    let burst_cap = ((budget_bps as u128) * RESEND_BUCKET_BURST_MS / 1_000) as usize;
    let mut total_resent = 0u32;
    let mut total_refused = 0u32;
    let mut burst_count = 0usize;
    let mut burst_bytes = 0usize;
    for f in 0..5u32 {
        for chunk_start in [0u16, 20] {
            let (r, refd) = sender.resend(f, chunk_start..chunk_start + 20);
            total_resent += r;
            total_refused += refd;
            for d in drain_nonblocking(&rx) {
                burst_count += 1;
                burst_bytes += d.len();
            }
        }
    }
    let pace_elapsed = clock.now().saturating_duration_since(t0);
    let pace_refill = ((budget_bps as u128) * pace_elapsed.as_nanos() / 1_000_000_000) as usize;
    assert_eq!(burst_count, total_resent as usize);
    assert!(total_refused > 0, "flood must hit the 10 % resend cap");
    assert!(
        burst_bytes <= burst_cap + pace_refill,
        "resent {burst_bytes} B > burst cap {burst_cap} B (+ {pace_refill} B pacing refill)"
    );
    assert!(
        burst_bytes + VIDEO_DATAGRAM_MAX > burst_cap,
        "bucket should allow up to one datagram short of {burst_cap} B, got {burst_bytes} B"
    );

    // Advance 250 ms from t0 (still inside the 500 ms history): bucket refills up to 250 ms of budget_bps.
    clock.set(t0 + Duration::from_millis(250));
    let mut refill_resent = 0u32;
    let mut after_count = 0usize;
    let mut after_bytes = 0usize;
    for f in 0..5u32 {
        let (r, _) = sender.resend(f, 0..24u16);
        refill_resent += r;
        for d in drain_nonblocking(&rx) {
            after_count += 1;
            after_bytes += d.len();
        }
    }
    let total_elapsed = clock.now().saturating_duration_since(t0);
    let total_refill = ((budget_bps as u128) * total_elapsed.as_nanos() / 1_000_000_000) as usize;
    assert_eq!(after_count, refill_resent as usize);
    assert!(after_bytes > 0, "bucket refills as time advances");
    assert!(
        burst_bytes + after_bytes <= burst_cap + total_refill + VIDEO_DATAGRAM_MAX,
        "cumulative resends {} B exceeded burst+refill {} B",
        burst_bytes + after_bytes,
        burst_cap + total_refill
    );
}

#[test]
fn nothing_older_than_half_a_second_is_resent() {
    let (rx, sock) = plain_pair();
    let sender = VideoSender::new(sock, KEY.into(), None);
    sender.set_total_bitrate(10_000);

    let clock = super::pace_clock::Virtual::start();
    let t0 = clock.start_instant();

    sender.send_frame(1, true, &frame(1, UDP_MAX_PAYLOAD * 3));
    let _ = drain_nonblocking(&rx);

    // At 499 ms: still within the 500 ms window.
    clock.set(t0 + Duration::from_millis(499));
    assert_eq!(sender.resend(0, [0u16].into_iter()), (1, 0));

    // Past 500 ms: refused, nothing goes on the wire.
    clock.set(t0 + HISTORY_WINDOW + Duration::from_millis(1));
    assert_eq!(sender.resend(0, [1u16, 2].into_iter()), (0, 2));

    let got = drain_nonblocking(&rx);
    assert_eq!(got.len(), 1);
    let frag = VideoFragment::parse(&got[0]).unwrap();
    assert_eq!((frag.frame_id, frag.packet_index), (0, 0));
}

#[test]
fn retarget_forgets_what_was_sent_before() {
    let (old_rx, old_sock) = plain_pair();
    let (new_rx, new_sock) = plain_pair();
    let old_ring = Arc::new(ArcSwap::from_pointee(
        KeyRing::empty(KEY).rotated(EpochKeys::derive(1, &[1u8; 32], &[KEY.to_string()])),
    ));
    let new_ring = Arc::new(ArcSwap::from_pointee(
        KeyRing::empty(KEY).rotated(EpochKeys::derive(1, &[2u8; 32], &[KEY.to_string()])),
    ));

    let sender = VideoSender::new(old_sock, KEY.into(), Some(old_ring));
    sender.send_frame(1, true, &frame(1, UDP_MAX_PAYLOAD * 2));
    assert!(!drain_nonblocking(&old_rx).is_empty());

    sender.retarget(new_sock, Some(new_ring));
    // NACK for pre-move frame 0 must send nothing on either socket.
    assert_eq!(sender.resend(0, [0u16, 1].into_iter()), (0, 2));
    assert!(drain_nonblocking(&old_rx).is_empty());
    assert!(drain_nonblocking(&new_rx).is_empty());

    // Post-move frame 1 is stored and resent on the new socket only.
    sender.send_frame(1, false, &frame(2, UDP_MAX_PAYLOAD * 2));
    assert!(!drain_nonblocking(&new_rx).is_empty());
    assert_eq!(sender.resend(1, [0u16].into_iter()), (1, 0));
    assert!(drain_nonblocking(&old_rx).is_empty());
    let resent = drain_nonblocking(&new_rx);
    assert_eq!(resent.len(), 1);
    assert_eq!(VideoFragment::parse(&resent[0]).unwrap().frame_id, 1);
}

#[test]
fn the_history_is_bounded_by_the_bitrate() {
    assert_eq!(history_capacity(0), 512);
    assert_eq!(history_capacity(1_000), 256);
    assert_eq!(history_capacity(10_000), 694);
    assert_eq!(history_capacity(30_000), 2083);
    assert_eq!(history_capacity(100_000), 4096);

    // Lazily allocated on the first frame to the bitrate's capacity.
    let (_rx, sock) = plain_pair();
    let sender = VideoSender::new(sock, KEY.into(), None);
    sender.set_total_bitrate(10_000);
    assert!(sender.history.lock().unwrap().slots.is_empty());
    sender.send_frame(1, true, b"first");
    assert_eq!(sender.history.lock().unwrap().slots.len(), 694);
}

/// F7: the encoder's target can only be made from the chosen total. `LinuxEncoderThreadConfig`
/// and `EncoderThreadConfig` take a `PictureKbps`, whose one constructor outside tests is
/// `of_total`: a start that hands its encoder the chosen total (a `u32`) does not compile,
/// on Linux here and on Windows in `tools/win-check.sh`. What is left to test is the value.
#[test]
fn the_encoder_target_is_made_from_the_chosen_total() {
    for (total, picture) in [(1, 1), (1_000, 833), (3_000, 2_500), (6_000, 5_000), (10_000, 8_333), (20_000, 16_666), (30_000, 25_000)] {
        assert_eq!(PictureKbps::of_total(total).get(), picture, "total={total}");
        assert!(PictureKbps::of_total(total).get() <= total);
    }
}

/// F3: `retarget` lands after a frame was sealed for the channel being left and before the
/// frame enters the history. The frame goes out whole on the old socket, nothing of it is
/// kept, and a NACK naming its id is refused: a datagram sealed under the old group's keys
/// never goes out on the new socket.
#[test]
fn a_frame_sealed_before_a_retarget_is_not_kept() {
    for sealed in [true, false] {
        let (old_rx, old_sock) = plain_pair();
        let (new_rx, new_sock) = plain_pair();
        let ring = |seed: u8| {
            sealed.then(|| {
                Arc::new(ArcSwap::from_pointee(
                    KeyRing::empty(KEY).rotated(EpochKeys::derive(1, &[seed; 32], &[KEY.to_string()])),
                ))
            })
        };
        let sender = Arc::new(VideoSender::new(old_sock, KEY.into(), ring(1)));
        sender.set_total_bitrate(10_000);
        sender.send_frame(1, true, &frame(1, UDP_MAX_PAYLOAD * 2));
        assert!(!drain_nonblocking(&old_rx).is_empty());

        // Frame 1 is sealed for the old route; the move comes before `begin_frame`.
        let (mover, new_ring) = (sender.clone(), ring(2));
        super::before_history::once(move || mover.retarget(new_sock, new_ring));
        let (ok, err) = sender.send_frame(1, false, &frame(2, UDP_MAX_PAYLOAD * 3));
        assert!(ok >= 4 && err == 0, "sealed={sealed}: at least 3 chunks and their parity");
        let on_old = drain_nonblocking(&old_rx);
        assert_eq!(on_old.len(), ok as usize, "sealed={sealed}: the frame went where it was sealed for");
        assert!(drain_nonblocking(&new_rx).is_empty(), "sealed={sealed}");

        // Nothing of frame 1 (or of frame 0) is in the history: both NACKs are refused.
        assert_eq!(sender.resend(1, 0..3u16), (0, 3), "sealed={sealed}: the pre-move frame was kept");
        assert_eq!(sender.resend(0, 0..2u16), (0, 2), "sealed={sealed}");
        assert!(drain_nonblocking(&old_rx).is_empty(), "sealed={sealed}");
        assert!(drain_nonblocking(&new_rx).is_empty(), "sealed={sealed}");
        {
            let h = sender.history.lock().unwrap();
            assert!(h.frames.iter().all(Option::is_none), "sealed={sealed}: a frame record survived the move");
            assert!(h.meta.iter().all(|m| m.len == 0), "sealed={sealed}: a datagram survived the move");
        }

        // The next frame is the new route's: kept, and served on the new socket.
        sender.send_frame(1, false, &frame(3, UDP_MAX_PAYLOAD * 2));
        assert!(!drain_nonblocking(&new_rx).is_empty(), "sealed={sealed}");
        assert_eq!(sender.resend(2, [0u16].into_iter()), (1, 0), "sealed={sealed}");
        assert!(drain_nonblocking(&old_rx).is_empty(), "sealed={sealed}");
        assert_eq!(drain_nonblocking(&new_rx).len(), 1, "sealed={sealed}");
    }
}

/// The widest pause inside one frame, at every frame rate Go Live offers and every frame size:
/// what the viewer's quiet time for a frame's tail is set above (`video_receiver::TAIL_QUIET`).
#[test]
fn no_offered_frame_rate_pauses_longer_than_max_pace_gap() {
    let mut widest = Duration::ZERO;
    for fps in [5u32, 15, 30, 60, 120] {
        for is_key in [false, true] {
            for tight in [false, true] {
                for datagrams in 1..=6_000usize {
                    if let Some(plan) = pace_plan_for(datagrams, 1_000_000 / fps, is_key, tight) {
                        assert!(
                            plan.gap <= MAX_PACE_GAP,
                            "{fps} fps key={is_key} tight={tight}, {datagrams} datagrams: {:?}",
                            plan.gap
                        );
                        widest = widest.max(plan.gap);
                    }
                }
            }
        }
    }
    assert!(widest <= MAX_PACE_GAP, "widest pause {widest:?} exceeded MAX_PACE_GAP");
    assert_eq!(widest, Duration::from_micros(MAX_INTRA_FRAME_GAP_US));
}

/// M2-4: several viewers' NACKs for one loss upstream of the relay arrive up to a
/// maintenance pass (10 ms) apart plus path difference; they are one request (the relay sends the
/// resend to all of them), and a viewer's own retry (50 ms after its first NACK) must still be
/// served.
#[test]
fn several_viewers_nacks_for_one_loss_take_one_resend() {
    let (rx, sock) = plain_pair();
    let sender = VideoSender::new(sock, KEY.into(), None);
    sender.set_total_bitrate(10_000);
    let clock = super::pace_clock::Virtual::start();
    let t0 = clock.start_instant();
    sender.send_frame(1, true, &frame(1, UDP_MAX_PAYLOAD * 3));
    let _ = drain_nonblocking(&rx);

    // Viewer A's NACK, then B's and C's arriving within RESEND_DEDUPE (35 ms).
    assert_eq!(sender.resend(0, [1u16].into_iter()), (1, 0));
    for later_ms in [10, 20, 34] {
        clock.set(t0 + Duration::from_millis(later_ms));
        assert_eq!(sender.resend(0, [1u16].into_iter()), (0, 1), "{later_ms} ms later");
    }
    // A's retry, 50 ms after its first NACK (the viewer's NACK_RETRY), gets the second resend.
    clock.set(t0 + Duration::from_millis(50));
    assert_eq!(sender.resend(0, [1u16].into_iter()), (1, 0));
    assert_eq!(drain_nonblocking(&rx).len(), 2);
}

#[test]
fn resends_are_paced_in_mini_bursts() {
    let (rx, sock) = plain_pair();
    let sender = VideoSender::new(sock, KEY.into(), None);
    sender.set_total_bitrate(10_000);
    let clock = super::pace_clock::Virtual::start();
    let t0 = clock.start_instant();

    sender.send_frame(1, true, &frame(1, UDP_MAX_PAYLOAD * 20));
    let _ = drain_nonblocking(&rx);

    // Small repair (<= RESEND_PACE_BURST): zero sleeps, zero latency added.
    let (resent, refused) = sender.resend(0, 0..RESEND_PACE_BURST as u16);
    assert_eq!((resent as usize, refused), (RESEND_PACE_BURST, 0));
    assert_eq!(clock.now(), t0, "small NACK resend must not sleep");
    let _ = drain_nonblocking(&rx);

    // Full per-NACK burst (MAX_RESENDS_PER_NACK = 16): 4 mini-bursts of 4,
    // spaced by 3 * RESEND_PACE_GAP so resends don't slam the relay socket.
    let t1 = t0 + Duration::from_millis(100);
    clock.set(t1);
    let (resent, refused) = sender.resend(0, 0..MAX_RESENDS_PER_NACK as u16);
    assert_eq!((resent as usize, refused), (MAX_RESENDS_PER_NACK, 0));
    let expected_pauses = (MAX_RESENDS_PER_NACK - 1) / RESEND_PACE_BURST;
    assert_eq!(
        clock.now().duration_since(t1),
        RESEND_PACE_GAP * expected_pauses as u32,
        "full resend burst must be paced into mini-bursts"
    );
    assert_eq!(drain_nonblocking(&rx).len(), MAX_RESENDS_PER_NACK);
}

/// M2-6: a frame with more chunks than the history has slots wraps onto itself. The indices
/// its own tail overwrote are refused; the rest are served with their own bytes.
#[test]
fn a_frame_larger_than_the_history_serves_what_survives() {
    let (rx, sock) = plain_pair();
    let sender = VideoSender::new(sock, KEY.into(), None);
    sender.set_total_bitrate(1_000);
    assert_eq!(history_capacity(1_000), 256);
    let data = frame(7, UDP_MAX_PAYLOAD * 300);
    sender.send_frame(1, true, &data);
    let _ = drain_nonblocking(&rx);

    // Chunks 256..=299 took the slots of chunks 0..=43.
    let asked = [0u16, 43, 44, 255, 256, 299];
    assert_eq!(sender.resend(0, asked.into_iter()), (4, 2));
    let got = drain_nonblocking(&rx);
    assert_eq!(got.len(), 4);
    for (d, want) in got.iter().zip([44usize, 255, 256, 299]) {
        let f = VideoFragment::parse(d).unwrap();
        assert_eq!((f.frame_id, f.packet_index as usize, f.total_packets), (0, want, 300));
        assert_eq!(f.payload, &data[want * UDP_MAX_PAYLOAD..(want + 1) * UDP_MAX_PAYLOAD]);
    }
}

/// A packet refused solely because the resend token bucket is momentarily
/// empty must NOT be stamped with `last_resend` (which would lock it out for
/// `RESEND_DEDUPE` even after tokens refill).
#[test]
fn a_bucket_refused_packet_is_not_dedupe_locked() {
    let clock = pace_clock::Virtual::start();
    let (rx, sock) = plain_pair();
    let sender = VideoSender::new(sock, KEY.into(), None);
    // 10 Mbps → 125 KB/s resend budget (~31 KB burst, ~25 full datagrams).
    sender.set_total_bitrate(10_000);
    let data = frame(9, UDP_MAX_PAYLOAD * 40);
    sender.send_frame(1, true, &data);
    let _ = drain_nonblocking(&rx);

    let t0 = clock.now();
    // Exhaust the burst bucket across two NACK calls (16 + 16).
    let (r1, _) = sender.resend(0, 0..16);
    assert_eq!(r1, 16);
    let (r2, refused) = sender.resend(0, 16..32);
    assert!(refused > 0, "second burst should hit the token bucket");
    let refused_idx = 16 + r2 as u16;
    let _ = drain_nonblocking(&rx);

    // Advance just 15 ms (< RESEND_DEDUPE = 35 ms): enough for ~1.8 KB of
    // tokens to refill, so the refused packet must be resent immediately.
    clock.set(t0 + Duration::from_millis(15));
    assert_eq!(sender.resend(0, std::iter::once(refused_idx)), (1, 0));
    let got = drain_nonblocking(&rx);
    assert_eq!(got.len(), 1);
    assert_eq!(VideoFragment::parse(&got[0]).unwrap().packet_index, refused_idx);
}
