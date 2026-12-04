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

    // The keyframe: 300 chunks + 60 parity = 360 datagrams, in the plan's bursts at
    // the plan's step: its last burst leaves (groups − 1) steps after its first, inside
    // 40 % of the interval and at least half of it.
    assert_eq!(sizes[0].1, 360);
    let key = pace_plan(360, 8_333).expect("a 120 fps keyframe is paced");
    let groups = 360usize.div_ceil(key.burst) as u32;
    assert_eq!(spent[0], key.gap * (groups - 1), "the keyframe's pauses");
    let budget = interval * 2 / 5;
    assert_eq!(key.budget, Duration::from_micros(3_333));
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

    // Deltas: 25 chunks + 5 parity = 30 datagrams, over one burst: paced too, in two
    // bursts half the budget apart, well inside the interval.
    assert_eq!(sizes[1].1, 30);
    let delta = pace_plan(30, 8_333).expect("a 30-datagram delta at 120 fps is paced");
    assert_eq!((delta.burst, delta.gap), (PACE_BURST, Duration::from_micros(3_333 / 2)));
    for (i, d) in spent.iter().enumerate().filter(|(i, _)| i % 60 != 0) {
        assert_eq!(*d, delta.gap, "delta {i}'s one pause");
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
