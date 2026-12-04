//! The steady state allocates nothing on our side: frames go from the producer through the hub,
//! the queue and FFmpeg's software decoder to a published picture with zero Rust allocations
//! per frame, anywhere in the process.
//!
//! A counting global allocator sees every Rust allocation of every thread: the producer (the
//! test's thread, a stand-in for the core's receive thread, recycling its buffers as the core's
//! pool does), the hub, the decoder thread. FFmpeg and dav1d allocate through libc's malloc
//! directly and are not counted: per packet FFmpeg makes an `AVBufferRef` for our buffer and one
//! for its own reference to it (docs/video-design.md §5.5). The GPU paths (Vulkan Video, NVDEC,
//! VA-API, the software upload) add nothing per frame on our side either: each reuses one command
//! buffer, one fence and five slots, NVDEC its CUDA imports of those slots and one semaphore,
//! VA-API its imports of the decoder's surfaces. A headless test cannot show that: all of
//! them write into images of the renderer's own Vulkan device, which exists only with a
//! window. `tools/streamgen/malloc-count.c` counts them in the real binary
//! (docs/video-design.md §11.4 has each path's allocations per frame).
//!
//! What can be shown here beyond the steady state: that a decoder failure and the reopen that
//! follows (the path a fallback from one hardware decoder to the next takes through the hub)
//! leave it allocation-free again.
//!
//! **The same on any machine** (2026-12-04): the producer pushes the file's frames in bursts of
//! [`BURST`] (what a stream's queue always holds, however long the frames waited) and pushes the
//! next burst once every buffer of the last one is back in its pool and as many packet carriers
//! wait to be reused, so exactly that many frames are ever on their way: the pools (the
//! producer's buffers, the hub's packet carriers) are at their size before the first counted
//! window, nothing is shed, and every window must be clean. Before, a feeder paced in real time
//! let a busy machine get more frames in flight than ever before inside a counted window: a pool
//! growing, 8 allocations in one window at load average 30 (all of them the feeder's buffers and
//! packet carriers), which failed the test.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use decibell_video::dbv::StreamFile;
use decibell_video::{
    DecodeBackend, EncodedFrame, Fault, PADDING, Packet, PacketBytes, Stream, VideoHub,
    idle_packet_carriers,
};

struct Counting;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// The counter is the process's: one test at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Frames on their way at once: the queue's floor (`queue::MIN_DEPTH`), which it holds whatever
/// their age, so a burst is never shed.
const BURST: usize = 3;

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The producer's buffers, each made once for the file's largest frame (so a recycled one never
/// grows) and returned when FFmpeg lets go of its packet.
struct Pool {
    free: Mutex<Vec<Vec<u8>>>,
    made: AtomicUsize,
}

struct Pooled {
    bytes: Vec<u8>,
    home: Arc<Pool>,
}

// Safety: the Vec's heap block does not move with the struct, and the producer zeroes PADDING
// bytes of spare capacity after the contents.
unsafe impl PacketBytes for Pooled {
    fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    fn zero_padding(&self) -> usize {
        PADDING
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        // The list was reserved for every buffer there is: the push never grows it.
        let bytes = std::mem::take(&mut self.bytes);
        self.home.free.lock().unwrap().push(bytes);
    }
}

/// A file's frames pushed into a hub [`BURST`] at a time (see the module docs).
struct Producer {
    file: StreamFile,
    pool: Arc<Pool>,
    index: u64,
}

impl Producer {
    fn open(path: &Path) -> Producer {
        let mut largest = 0;
        let mut scan = StreamFile::open(path).unwrap();
        let mut scratch = Vec::new();
        loop {
            let header = scan.next_frame().unwrap();
            if header.wrapped {
                break;
            }
            largest = largest.max(header.size as usize);
            scratch.resize(header.size as usize, 0);
            scan.read(&mut scratch).unwrap();
        }
        let pool = Arc::new(Pool {
            free: Mutex::new(Vec::with_capacity(BURST)),
            made: AtomicUsize::new(0),
        });
        // Every buffer, and as many packet carriers waiting in the hub's pool, before anything
        // is counted.
        let packets: Vec<Packet> = (0..BURST)
            .map(|_| {
                pool.made.fetch_add(1, Ordering::Relaxed);
                let mut bytes = vec![0; largest + PADDING];
                bytes.clear();
                Packet::new(Pooled {
                    bytes,
                    home: pool.clone(),
                })
            })
            .collect();
        drop(packets);
        Producer {
            file: StreamFile::open(path).unwrap(),
            pool,
            index: 0,
        }
    }

    /// Every buffer is back: nothing of ours is queued or decoding.
    fn all_home(&self) -> bool {
        self.pool.free.lock().unwrap().len() == self.pool.made.load(Ordering::Relaxed)
    }

    /// The next `count` frames, a burst at a time.
    fn feed(&mut self, hub: &VideoHub, key: &str, count: u64) {
        let mut left = count;
        while left > 0 {
            wait_for("the last burst's buffers and carriers", || {
                self.all_home() && idle_packet_carriers() >= BURST
            });
            for _ in 0..(BURST as u64).min(left) {
                self.push(hub, key);
                left -= 1;
            }
        }
        wait_for("the last burst's buffers", || self.all_home());
    }

    fn push(&mut self, hub: &VideoHub, key: &str) {
        let header = self.file.next_frame().unwrap();
        let mut bytes = self
            .pool
            .free
            .lock()
            .unwrap()
            .pop()
            .expect("a buffer is home for every frame of a burst");
        let len = header.size as usize;
        bytes.clear();
        // The padding stays allocated and zero, past the length.
        bytes.resize(len + PADDING, 0);
        self.file.read(&mut bytes[..len]).unwrap();
        bytes.truncate(len);
        hub.push(
            key,
            EncodedFrame {
                codec: self.file.codec,
                keyframe: header.keyframe,
                timestamp: (self.index * 1_000_000 / 60) as i64,
                data: Packet::new(Pooled {
                    bytes,
                    home: self.pool.clone(),
                }),
                description: header.description,
                discontinuity: false,
            },
        );
        self.index += 1;
    }
}

/// Frames per counted window, and how many windows a stream is counted over.
const WINDOW: u64 = 100;
const WINDOWS: u64 = 3;

/// Counts the process's Rust allocations over [`WINDOWS`] windows of [`WINDOW`] frames, each
/// pushed and published: none in any of them.
fn assert_clean_windows(what: &str, hub: &VideoHub, stream: &Stream, producer: &mut Producer) {
    let mut counts = [0u64; WINDOWS as usize];
    for count in counts.iter_mut() {
        let (frames_before, allocations_before) = (
            stream.stats().published,
            ALLOCATIONS.load(Ordering::Relaxed),
        );
        producer.feed(hub, stream.key(), WINDOW);
        wait_for("the window's pictures", || {
            stream.stats().published == frames_before + WINDOW
        });
        *count = ALLOCATIONS.load(Ordering::Relaxed) - allocations_before;
    }
    println!("{what}: {counts:?} Rust allocations in windows of {WINDOW} frames");
    assert_eq!(
        counts,
        [0; WINDOWS as usize],
        "{what}: Rust allocations in windows of {WINDOW} frames"
    );
}

fn streams_dir() -> PathBuf {
    std::env::var_os("DECIBELL_VIDEO_STREAMS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../vendor/streams"))
}

#[test]
fn no_rust_allocation_per_frame_in_the_steady_state() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = streams_dir();
    for name in ["1080p60_h264.dbv", "1080p60_hevc.dbv", "1080p60_av1.dbv"] {
        let path = dir.join(name);
        if !path.is_file() {
            eprintln!(
                "skipped: {} is missing (tools/streamgen/make-streams.sh)",
                path.display()
            );
            return;
        }
        let hub = VideoHub::headless();
        let stream = hub.stream(name);
        let _viewer = stream.viewer();
        let mut producer = Producer::open(&path);
        // The first 80 frames warm everything up (the decoder, its threads, the stream's state).
        producer.feed(&hub, name, 80);
        wait_for("the warm-up's pictures", || stream.stats().published == 80);
        assert_clean_windows(name, &hub, &stream, &mut producer);
        let stats = stream.stats();
        assert_eq!(
            stats.dropped, 0,
            "{name}: frames were shed, the window is not steady"
        );
        assert_eq!(decibell_video::packet_copies(), 0);
        assert_eq!(decibell_video::packet_regrows(), 0);
        // The decoder thread is gone before the next stream (or the next test) is counted.
        drop(_viewer);
        wait_for("the decoder thread to exit", || hub.decoder_threads() == 0);
    }
}

/// After a decoder failed and the next one was opened (what a fallback is to the hub: gate,
/// keyframe request, a new decoder, the reason kept in the stats), the steady state costs no
/// allocation again, and reading the stats (the reason is shared, not copied) costs none.
#[test]
fn no_rust_allocation_per_frame_after_a_decoder_was_replaced() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = streams_dir().join("1080p60_h264.dbv");
    if !path.is_file() {
        eprintln!("skipped: {} is missing", path.display());
        return;
    }
    let hub = VideoHub::headless();
    // The order as a forced one, as `DECIBELL_VIDEO_DECODER=software` sets it.
    hub.set_decoder_order(Some(&[DecodeBackend::Software]));
    let stream = hub.stream("replaced");
    let _viewer = stream.viewer();
    let mut producer = Producer::open(&path);
    // The file has a keyframe every 240 frames: the decoder that fails at frame 100 is
    // replaced at frame 240.
    producer.feed(&hub, "replaced", 100);
    wait_for("the first decoder's pictures", || stream.stats().published == 100);
    stream.inject(Fault::DecodeError);
    producer.feed(&hub, "replaced", 140);
    let reopened_at = stream.stats().published;
    producer.feed(&hub, "replaced", 60);
    wait_for("the second decoder's pictures", || {
        stream.stats().published == reopened_at + 60
    });
    assert_eq!(stream.stats().decoder_opens, 2);
    assert_clean_windows("after a replaced decoder", &hub, &stream, &mut producer);
    let stats = stream.stats();
    assert_eq!((stats.errors, stats.decoder_opens), (1, 2));
    assert_eq!(stats.backend, Some(DecodeBackend::Software));
    drop(_viewer);
    wait_for("the decoder thread to exit", || hub.decoder_threads() == 0);
}
