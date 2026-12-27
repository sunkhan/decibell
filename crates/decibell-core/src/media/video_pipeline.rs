//! Video send pipeline.
//!
//! Packetises encoded frames onto the media UDP socket using
//! `video_packet::UdpVideoPacket`, protects multi-packet frames with
//! per-group XOR Forward Error Correction (`UdpFecPacket`), and paces
//! multi-burst frames across a bounded fraction of the frame interval so
//! 60/120 fps keyframes and high-bitrate frames do not overflow router
//! uplink queues or the community relay's socket receive buffer.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;

use super::media_socket::MediaSocket;
use super::video_packet::{
    fill_id, write_video_datagram, UdpFecPacket, FEC_GROUP_SIZE, PACKET_TYPE_VIDEO,
    SENDER_ID_SIZE, UDP_MAX_PAYLOAD, VIDEO_DATAGRAM_MAX,
};

/// Where a stream's frames go: the media socket and, in a community channel,
/// the MLS epoch keys that seal them (None on the P2P path, where the socket
/// itself is sealed). Both change when the stream follows the user into
/// another voice channel: the new channel has its own socket and its own
/// group, and a frame sealed under the old group's keys is unreadable there
/// (while the channel we left could still open it).
pub struct SendRoute {
    pub socket: Arc<MediaSocket>,
    pub ring: Option<super::frame_crypto::SharedKeyRing>,
}

/// Per-stream send context. One of these per active outgoing stream.
/// Cheap to construct: an atomic counter and the route. The route lives in
/// an `ArcSwap` so a stream carried into a new voice channel (a fresh
/// VoiceEngine with a new media socket, and a new MLS group) is re-pointed
/// without tearing down the capture/encoder pipeline.
pub struct VideoSender {
    route: ArcSwap<SendRoute>,
    sender_id: String,
    sender_id_wire: [u8; SENDER_ID_SIZE],
    next_frame_id: AtomicU32,
    /// Fresh per stream (`frame_crypto::next_stream_salt`) so a restarted
    /// frame counter never reuses a nonce within an epoch. Kept across a
    /// retarget: the frame counter keeps advancing, so (salt, frame id)
    /// never repeats under whichever key the stream seals with.
    stream_salt: u32,
    /// The stream's frame interval (0 = not known), for `send_frame_paced`.
    frame_interval_us: AtomicU32,
    /// Chosen total bitrate (kbps; 0 = unset). Sizes `history` (500 ms,
    /// clamped to 256..=2048 slots) and caps resends at 10 % (a11).
    total_kbps: AtomicU32,
    /// Current effective total bitrate (kbps; 0 = use `total_kbps`) after
    /// adaptive congestion control. Scales the resend token bucket down
    /// proportionally so NACK resends never exceed the reduced stream rate.
    effective_total_kbps: AtomicU32,
    /// True while the congestion controller is actively backing off; halves
    /// the NACK resend budget (5 % instead of 10 %) to avoid re-inflating
    /// an already-full uplink queue.
    congested: AtomicBool,
    /// True when media RTT shows uplink queuing delay or active congestion;
    /// widens keyframe pacing across ~2–2.5 frame intervals (up to 35 ms) so
    /// periodic IDRs don't spike concurrent game ping, while strong links keep
    /// keyframes inside a single frame interval.
    tight_pacing: AtomicBool,
    /// True when delta frames emit 1/5 XOR FEC parity packets. Starts `true`
    /// (protecting joins/bursts); cleared after sustained 0%-loss windows so
    /// clean links reclaim the 16.7% parity overhead for picture quality, and
    /// immediately re-armed on any NACK or non-join PLI. Keyframes always
    /// keep XOR FEC regardless of this flag.
    delta_fec_enabled: AtomicBool,
    /// Per-window telemetry atomically drained every 1 s by the encoder
    /// thread's congestion controller (`take_loss_window` / `take_rtt_window_ms`).
    window_sent_packets: AtomicU64,
    window_nack_packets: AtomicU64,
    window_plis: AtomicU32,
    /// Packed `(sample_count: u32 << 32) | (sum_rtt_ms: u32)` accumulated
    /// lock-free from media-socket PING echoes and drained atomically every 1 s.
    window_rtt_packed: AtomicU64,
    /// Last time a new watcher joined this stream (`STREAM_WATCHER_NOTIFY`
    /// JOINED); PLIs arriving within `WATCHER_JOIN_PLI_GRACE` are normal join
    /// keyframe requests rather than congestion signals.
    last_watcher_join: Mutex<Option<Instant>>,
    /// What each frame is sealed into in an encrypted channel, kept from one
    /// frame to the next (it grows to the stream's largest frame, a
    /// keyframe): sealing allocates nothing in a steady stream (D-9).
    seal_buf: Mutex<Vec<u8>>,
    /// Recent video datagrams kept for NACK retransmission (a11). Allocated
    /// once on the first frame, cleared on `retarget`, freed with the sender.
    history: Mutex<SendHistory>,
}

/// How long sent video datagrams stay eligible for NACK retransmission (a11).
const HISTORY_WINDOW: Duration = Duration::from_millis(500);
/// Minimum, maximum, and default (when `set_total_bitrate` was not called)
/// packet-slot counts for `SendHistory`.
const HISTORY_MIN_SLOTS: usize = 256;
const HISTORY_MAX_SLOTS: usize = 4096;
const HISTORY_DEFAULT_SLOTS: usize = 512;
/// Frame-record ring length: covers ~1 s at 120 fps so bursty/jittery
/// high-refresh streams never evict frames that are still within
/// `HISTORY_WINDOW` (500 ms).
const HISTORY_FRAMES: usize = 128;
/// Default total bitrate (kbps) for the resend token bucket when
/// `set_total_bitrate` has not been called.
const DEFAULT_TOTAL_KBPS: u32 = 10_000;
/// Each video datagram is resent at most this many times in all.
const MAX_RESENDS_PER_PACKET: u8 = 2;
/// Minimum time between two resends of the same datagram: several viewers'
/// NACKs for one loss upstream of the relay are one request (the relay sends
/// a resend to all of them). They arrive up to a maintenance pass (10 ms)
/// apart plus the difference of their paths; a viewer's own retry comes 50 ms
/// (`video_receiver::NACK_RETRY`) after its first NACK and still passes.
const RESEND_DEDUPE: Duration = Duration::from_millis(35);
/// Maximum datagrams sent in response to a single NACK. Shared with
/// `video_receiver` so the viewer never requests more indices per pass than
/// the sender will serve.
pub(crate) const MAX_RESENDS_PER_NACK: usize = 16;
/// Mini-burst size and spacing for pacing multi-packet NACK resends so a
/// burst recovery never dumps dozens of datagrams back-to-back onto the
/// uplink and community relay. Small repairs (1–4 packets) pay zero sleeps.
const RESEND_PACE_BURST: usize = 4;
const RESEND_PACE_GAP: Duration = Duration::from_micros(500);
/// Burst capacity of the 10 % resend token bucket (milliseconds of the
/// sustained resend rate), with a floor of 8 full datagrams so even a low-
/// bitrate stream (e.g. 1 Mbps) can repair a small multi-packet loss in one
/// NACK while higher-bitrate streams stay capped at 250 ms (~31 KB at 10 Mbps
/// instead of a 1-second 125 KB burst).
const RESEND_BUCKET_BURST_MS: u128 = 250;
const RESEND_BUCKET_MIN_BURST_BYTES: u128 = 8 * VIDEO_DATAGRAM_MAX as u128;
/// Grace window after a watcher joins during which incoming PLIs are treated as
/// expected join keyframe requests instead of congestion signals.
const WATCHER_JOIN_PLI_GRACE: Duration = Duration::from_millis(2_500);

fn history_capacity(total_kbps: u32) -> usize {
    if total_kbps == 0 {
        return HISTORY_DEFAULT_SLOTS;
    }
    // 500 ms of packets at total_kbps with ~33% headroom for partial tail
    // fragments (especially at 120 fps) and keyframe bursts.
    ((total_kbps as u64 * 1000 / 8 / 2 * 4 / 3 / UDP_MAX_PAYLOAD as u64) as usize)
        .clamp(HISTORY_MIN_SLOTS, HISTORY_MAX_SLOTS)
}

fn resend_budget_bytes_per_sec(total_kbps: u32, congested: bool) -> u64 {
    let kbps = if total_kbps == 0 {
        DEFAULT_TOTAL_KBPS
    } else {
        total_kbps
    } as u64;
    let divisor = if congested { 20 } else { 10 };
    (kbps * 1000 / 8 / divisor).max(1)
}

#[derive(Clone, Copy)]
struct SlotMeta {
    frame_id: u32,
    packet_index: u16,
    /// Wire length of the stored datagram; 0 = empty / cleared.
    len: u16,
    resends: u8,
    /// True once this packet has been counted in `window_nack_packets` so
    /// retries, multi-viewer NACKs, and bucket refusals never double-count the
    /// same lost packet.
    nacked: bool,
    last_resend: Option<Instant>,
}

impl SlotMeta {
    const EMPTY: Self = Self {
        frame_id: 0,
        packet_index: 0,
        len: 0,
        resends: 0,
        nacked: false,
        last_resend: None,
    };
}

#[derive(Clone, Copy)]
struct FrameRecord {
    frame_id: u32,
    first_slot: usize,
    chunks: u16,
    sent_at: Instant,
}

/// Token bucket capping resends to 10 % of the stream's chosen bitrate with a
/// bounded burst capacity (`RESEND_BUCKET_BURST_MS`). Stored in
/// byte-nanoseconds so sub-millisecond calls never drop fractional refill
/// tokens.
struct ResendBucket {
    tokens_ns: u128,
    last_refill: Option<Instant>,
}

impl ResendBucket {
    const fn new() -> Self {
        Self {
            tokens_ns: 0,
            last_refill: None,
        }
    }

    fn reset(&mut self) {
        self.tokens_ns = 0;
        self.last_refill = None;
    }

    fn take(&mut self, bytes: usize, rate_bps: u64, now: Instant) -> bool {
        let cap_ns = ((rate_bps as u128) * RESEND_BUCKET_BURST_MS * 1_000_000)
            .max(RESEND_BUCKET_MIN_BURST_BYTES * 1_000_000_000);
        match self.last_refill {
            None => {
                self.tokens_ns = cap_ns;
                self.last_refill = Some(now);
            }
            Some(last) => {
                let elapsed_ns = now.saturating_duration_since(last).as_nanos();
                self.tokens_ns = self
                    .tokens_ns
                    .saturating_add(elapsed_ns.saturating_mul(rate_bps as u128))
                    .min(cap_ns);
                self.last_refill = Some(now);
            }
        }
        let cost_ns = (bytes as u128) * 1_000_000_000;
        if self.tokens_ns >= cost_ns {
            self.tokens_ns -= cost_ns;
            true
        } else {
            false
        }
    }
}

struct SendHistory {
    slots: Box<[[u8; VIDEO_DATAGRAM_MAX]]>,
    meta: Box<[SlotMeta]>,
    next: usize,
    frames: [Option<FrameRecord>; HISTORY_FRAMES],
    next_frame: usize,
    /// Bumped on `clear()` so a frame paced across a `retarget` never writes
    /// pre-move datagrams into the cleared ring.
    epoch: u64,
    bucket: ResendBucket,
}

impl SendHistory {
    fn new() -> Self {
        Self {
            slots: Box::default(),
            meta: Box::default(),
            next: 0,
            frames: [None; HISTORY_FRAMES],
            next_frame: 0,
            epoch: 0,
            bucket: ResendBucket::new(),
        }
    }

    fn ensure(&mut self, capacity: usize) {
        if self.slots.is_empty() {
            self.slots = vec![[0u8; VIDEO_DATAGRAM_MAX]; capacity].into_boxed_slice();
            self.meta = vec![SlotMeta::EMPTY; capacity].into_boxed_slice();
        }
    }

    /// Reserve the frame's slots. `epoch` is the history's epoch read before
    /// the frame's route was (`VideoSender::send`): if a `retarget` came in
    /// between, the frame was sealed and is being sent for the route we left,
    /// and nothing of it is kept (`None`).
    fn begin_frame(&mut self, frame_id: u32, chunks: usize, now: Instant, epoch: u64) -> Option<usize> {
        if self.epoch != epoch {
            return None;
        }
        let cap = self.slots.len();
        let first_slot = self.next;
        self.next = (self.next + chunks) % cap;
        self.frames[self.next_frame] = Some(FrameRecord {
            frame_id,
            first_slot,
            chunks: chunks as u16,
            sent_at: now,
        });
        self.next_frame = (self.next_frame + 1) % HISTORY_FRAMES;
        Some(first_slot)
    }

    fn slot_for_write(
        &mut self,
        first_slot: usize,
        chunk_idx: usize,
    ) -> (&mut [u8; VIDEO_DATAGRAM_MAX], &mut SlotMeta) {
        let idx = (first_slot + chunk_idx) % self.slots.len();
        (&mut self.slots[idx], &mut self.meta[idx])
    }

    fn lookup(&self, frame_id: u32, index: u16, now: Instant) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        let rec = self
            .frames
            .iter()
            .flatten()
            .find(|r| r.frame_id == frame_id)?;
        if now.saturating_duration_since(rec.sent_at) > HISTORY_WINDOW || index >= rec.chunks {
            return None;
        }
        let slot_idx = (rec.first_slot + index as usize) % self.slots.len();
        let meta = &self.meta[slot_idx];
        if meta.len == 0 || meta.frame_id != frame_id || meta.packet_index != index {
            return None;
        }
        Some(slot_idx)
    }

    fn clear(&mut self) {
        for m in self.meta.iter_mut() {
            m.len = 0;
        }
        self.frames = [None; HISTORY_FRAMES];
        self.next = 0;
        self.next_frame = 0;
        self.epoch = self.epoch.wrapping_add(1);
        self.bucket.reset();
    }
}

/// Wire datagrams (video + FEC) `send_frame_paced` emits per mini-burst
/// before pausing (~2.4 KB at 1200 B payload). Small 2-packet bursts prevent
/// 10 KB wire-speed micro-bursts from bloating home routers and Wi-Fi queues
/// while still sending tiny 1–2 packet frames immediately.
const PACE_BURST: usize = 2;
/// The widest pause `pace_plan` is permitted to leave between two bursts of
/// one frame at the frame rates Go Live offers (`video_receiver`'s
/// `TAIL_QUIET` is set above this + 15 ms).
pub(crate) const MAX_PACE_GAP: Duration = Duration::from_millis(50);
/// Practical per-gap cap (12 ms) so small frames at low frame rates (5/15 fps)
/// finish promptly instead of sitting silent for 50 ms between tiny bursts.
const MAX_INTRA_FRAME_GAP_US: u64 = 12_000;
/// Minimum inter-burst sleep target (~0.45 ms, matching Windows
/// `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` ~0.5 ms wake granularity). When a
/// giant frame at 60/120 fps has too many packets for `PACE_BURST` at this
/// step, `pace_plan` widens the burst size rather than requesting shorter
/// sleeps.
const PACE_MIN_GAP_US: u64 = 450;
/// Hard ceiling on tight-paced keyframe spreading (35 ms, ~2 frames at 60 fps):
/// smooths 150–200 KB IDRs on constrained uplinks without stalling playback.
const TIGHT_KEYFRAME_MAX_US: u64 = 35_000;
const TIGHT_KEYFRAME_MIN_US: u64 = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PacePlan {
    burst: usize,
    gap: Duration,
    budget: Duration,
}

/// Compute the burst size, inter-burst step, and hard wall-clock budget for
/// a normal frame of `total_datagrams` wire packets, or `None` to send at once.
#[cfg_attr(not(test), allow(dead_code))]
fn pace_plan(total_datagrams: usize, interval_us: u32) -> Option<PacePlan> {
    pace_plan_for(total_datagrams, interval_us, false, false)
}

/// Compute the burst size, inter-burst step, and wall-clock budget for a frame:
/// - Normal frames spread smoothly across 80% of the frame interval (because
///   pacing runs on `decibell-video-pacer`, off the encoder thread), cutting
///   the peak send rate from 2.5x down to ~1.25x average bitrate.
/// - Keyframes on strong links (`tight_pacing == false`) stay inside 85% of a
///   single frame interval (zero periodic hitch, >2x smoother than 40%).
/// - Keyframes on delay-inflated/congested links (`tight_pacing == true`)
///   spread across ~2 frames (clamped to 20–35 ms at high fps, or 80% at low
///   fps) so periodic IDRs don't inject 80–160 ms game ping spikes.
fn pace_plan_for(
    total_datagrams: usize,
    interval_us: u32,
    is_keyframe: bool,
    tight_pacing: bool,
) -> Option<PacePlan> {
    if interval_us == 0 || total_datagrams <= PACE_BURST {
        return None;
    }
    let normal_budget_us = interval_us as u64 * 4 / 5;
    let budget_us = if is_keyframe {
        if tight_pacing {
            (interval_us as u64 * 2)
                .clamp(TIGHT_KEYFRAME_MIN_US, TIGHT_KEYFRAME_MAX_US)
                .max(normal_budget_us)
        } else {
            interval_us as u64 * 17 / 20
        }
    } else {
        normal_budget_us
    };
    let max_groups = budget_us / PACE_MIN_GAP_US;
    if max_groups < 2 {
        return None;
    }
    let mut burst = PACE_BURST;
    let mut groups = total_datagrams.div_ceil(burst) as u64;
    if groups > max_groups {
        burst = total_datagrams.div_ceil(max_groups as usize).max(1);
        groups = total_datagrams.div_ceil(burst) as u64;
    }
    if groups < 2 {
        return None;
    }
    let gap_us = (budget_us / groups).min(MAX_INTRA_FRAME_GAP_US).max(1);
    let effective_budget_us = (gap_us * groups).min(budget_us);
    Some(PacePlan {
        burst,
        gap: Duration::from_micros(gap_us),
        budget: Duration::from_micros(effective_budget_us),
    })
}

#[cfg(target_os = "windows")]
pub(crate) fn short_sleep(d: Duration) {
    use std::cell::OnceCell;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::{
        CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
    };

    struct HighResTimer(Option<HANDLE>);

    impl HighResTimer {
        fn new() -> Self {
            // Win10 1803+ / Win11: ~0.5 ms kernel wake resolution without
            // raising process-wide timer interrupts via timeBeginPeriod(1).
            let handle = unsafe {
                CreateWaitableTimerExW(
                    None,
                    windows_core::PCWSTR::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS.0,
                )
            }
            .ok();
            Self(handle)
        }

        fn sleep(&self, d: Duration) -> bool {
            let Some(h) = self.0 else {
                return false;
            };
            let ticks_100ns = (d.as_nanos() / 100).min(i64::MAX as u128) as i64;
            if ticks_100ns <= 0 {
                return true;
            }
            let due = -ticks_100ns;
            if unsafe { SetWaitableTimer(h, &due, 0, None, None, false) }.is_err() {
                return false;
            }
            unsafe {
                let _ = WaitForSingleObject(h, INFINITE);
            }
            true
        }
    }

    impl Drop for HighResTimer {
        fn drop(&mut self) {
            if let Some(h) = self.0.take() {
                unsafe {
                    let _ = CloseHandle(h);
                }
            }
        }
    }

    thread_local! {
        static TIMER: OnceCell<HighResTimer> = const { OnceCell::new() };
    }

    if !TIMER.with(|cell| cell.get_or_init(HighResTimer::new).sleep(d)) {
        std::thread::sleep(d);
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn short_sleep(d: Duration) {
    std::thread::sleep(d);
}

/// The pacing's clock: the machine's, and in this crate's tests a virtual one a test can put
/// its own thread on ([`pace_clock::Virtual`]). On the virtual clock a pause moves the time on
/// by exactly its length and the sending in between takes none, so a test of the pacing reads
/// the schedule `send_wire` keeps, not how busy the machine was (audit 2: the 120 fps test
/// failed whenever a build ran beside it). The product's build has only the machine's clock.
mod pace_clock {
    #[cfg(not(test))]
    use std::time::{Duration, Instant};

    #[cfg(not(test))]
    #[inline]
    pub(super) fn now() -> Instant {
        Instant::now()
    }

    #[cfg(not(test))]
    #[inline]
    pub(super) fn sleep(d: Duration) {
        super::short_sleep(d)
    }

    #[cfg(test)]
    pub(super) use self::virtual_clock::{now, sleep, Virtual};

    #[cfg(test)]
    mod virtual_clock {
        use std::cell::{Cell, RefCell};
        use std::time::{Duration, Instant};

        type OnPause = Box<dyn FnMut(Instant)>;

        thread_local! {
            static NOW: Cell<Option<Instant>> = const { Cell::new(None) };
            static ON_PAUSE: RefCell<Option<OnPause>> = const { RefCell::new(None) };
        }

        /// The machine's clock unless this thread is on a virtual one.
        pub(in super::super) fn now() -> Instant {
            NOW.with(|n| n.get()).unwrap_or_else(Instant::now)
        }

        /// A real sleep, or on the virtual clock: the test's `on_pause` runs at the pause's
        /// start (what the other side does while the sender waits: what was just sent has
        /// arrived), then the time moves on by `d`.
        pub(in super::super) fn sleep(d: Duration) {
            let Some(t) = NOW.with(|n| n.get()) else {
                super::super::short_sleep(d);
                return;
            };
            // Out of the cell while it runs: it may read the clock.
            let hook = ON_PAUSE.with(|h| h.borrow_mut().take());
            if let Some(mut hook) = hook {
                hook(t);
                ON_PAUSE.with(|h| *h.borrow_mut() = Some(hook));
            }
            NOW.with(|n| n.set(Some(t + d)));
        }

        /// This thread's virtual clock, while the guard lives.
        pub(in super::super) struct Virtual {
            start: Instant,
        }

        impl Virtual {
            pub fn start() -> Virtual {
                let start = Instant::now();
                NOW.with(|n| n.set(Some(start)));
                Virtual { start }
            }

            pub fn start_instant(&self) -> Instant {
                self.start
            }

            pub fn now(&self) -> Instant {
                now()
            }

            /// The time is `t` (a frame handed over on its schedule).
            pub fn set(&self, t: Instant) {
                NOW.with(|n| n.set(Some(t)));
            }

            pub fn on_pause(&self, hook: impl FnMut(Instant) + 'static) {
                ON_PAUSE.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
            }
        }

        impl Drop for Virtual {
            fn drop(&mut self) {
                NOW.with(|n| n.set(None));
                ON_PAUSE.with(|h| *h.borrow_mut() = None);
            }
        }
    }
}

impl VideoSender {
    pub fn new(
        socket: Arc<MediaSocket>,
        sender_id: String,
        ring: Option<super::frame_crypto::SharedKeyRing>,
    ) -> Self {
        let mut sender_id_wire = [0u8; SENDER_ID_SIZE];
        fill_id(&mut sender_id_wire, &sender_id);
        Self {
            route: ArcSwap::from_pointee(SendRoute { socket, ring }),
            sender_id,
            sender_id_wire,
            next_frame_id: AtomicU32::new(0),
            stream_salt: super::frame_crypto::next_stream_salt(),
            frame_interval_us: AtomicU32::new(0),
            total_kbps: AtomicU32::new(0),
            effective_total_kbps: AtomicU32::new(0),
            congested: AtomicBool::new(false),
            tight_pacing: AtomicBool::new(false),
            delta_fec_enabled: AtomicBool::new(true),
            window_sent_packets: AtomicU64::new(0),
            window_nack_packets: AtomicU64::new(0),
            window_plis: AtomicU32::new(0),
            window_rtt_packed: AtomicU64::new(0),
            last_watcher_join: Mutex::new(None),
            seal_buf: Mutex::new(Vec::new()),
            history: Mutex::new(SendHistory::new()),
        }
    }

    /// The stream's frame rate, which `send_frame_paced` paces by.
    pub fn set_frame_rate(&self, fps: u32) {
        self.frame_interval_us.store(1_000_000 / fps.max(1), Ordering::Relaxed);
    }

    /// The stream's chosen total bitrate (kbps). Sizes the NACK resend
    /// history (500 ms, clamped to 256..=2048 packets) and caps resends at
    /// 10 % of the total (a11).
    pub fn set_total_bitrate(&self, kbps: u32) {
        self.total_kbps.store(kbps, Ordering::Relaxed);
        self.effective_total_kbps.store(kbps, Ordering::Relaxed);
    }

    /// Enable or disable 1/5 XOR FEC on delta frames (keyframes always keep
    /// FEC). Called by the encoder thread's 1 s telemetry loop.
    pub fn set_delta_fec(&self, enabled: bool) {
        self.delta_fec_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn delta_fec_enabled(&self) -> bool {
        self.delta_fec_enabled.load(Ordering::Relaxed)
    }

    /// Update the effective picture bitrate and congestion state chosen by
    /// `BitrateController` so NACK resends scale down proportionally when the
    /// stream backs off on a constrained uplink.
    pub fn set_effective_picture_bitrate(&self, picture_kbps: u32, congested: bool) {
        let total = if self.delta_fec_enabled.load(Ordering::Relaxed) {
            let g = FEC_GROUP_SIZE as u64;
            ((picture_kbps as u64 * (g + 1) + g - 1) / g).min(u32::MAX as u64) as u32
        } else {
            picture_kbps
        };
        self.effective_total_kbps.store(total.max(1), Ordering::Relaxed);
        self.congested.store(congested, Ordering::Relaxed);
    }

    /// Note that a new watcher just subscribed to this stream so expected join
    /// PLIs arriving within `WATCHER_JOIN_PLI_GRACE` aren't misclassified as
    /// congestion.
    pub fn note_watcher_joined(&self) {
        *self.last_watcher_join.lock().unwrap_or_else(|e| e.into_inner()) = Some(pace_clock::now());
    }

    /// Record an incoming viewer PLI (keyframe request) for congestion control,
    /// ignoring expected join PLIs right after a new watcher subscribes.
    pub fn note_pli(&self) {
        let now = pace_clock::now();
        let in_join_grace = self
            .last_watcher_join
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|t| now.saturating_duration_since(t) < WATCHER_JOIN_PLI_GRACE);
        if !in_join_grace {
            self.window_plis.fetch_add(1, Ordering::Relaxed);
            self.delta_fec_enabled.store(true, Ordering::Relaxed);
        }
    }

    /// Atomically drain the loss/PLI counters accumulated since the last
    /// 1-second congestion-control tick.
    pub fn take_loss_window(&self) -> LossWindow {
        LossWindow {
            sent_packets: self.window_sent_packets.swap(0, Ordering::Relaxed),
            nack_packets: self.window_nack_packets.swap(0, Ordering::Relaxed),
            plis: self.window_plis.swap(0, Ordering::Relaxed),
        }
    }

    /// Enable tighter multi-frame keyframe pacing while media RTT shows uplink
    /// queuing delay or congestion; cleared automatically on clean links.
    pub fn set_tight_pacing(&self, tight: bool) {
        self.tight_pacing.store(tight, Ordering::Relaxed);
    }

    /// Record a media-socket PING RTT sample (ms) for bufferbloat detection.
    pub fn note_rtt_ms(&self, rtt_ms: u32) {
        let clamped = rtt_ms.min(60_000) as u64;
        self.window_rtt_packed
            .fetch_add((1u64 << 32) | clamped, Ordering::Relaxed);
    }

    /// Atomically drain the average media-socket RTT (ms) observed since the
    /// last 1-second congestion-control tick, or `None` if no PING echo landed.
    pub fn take_rtt_window_ms(&self) -> Option<u32> {
        let packed = self.window_rtt_packed.swap(0, Ordering::Relaxed);
        let count = packed >> 32;
        if count == 0 {
            return None;
        }
        let sum = packed & 0xFFFF_FFFF;
        Some((sum / count) as u32)
    }

    /// Re-point the sender at a new media socket and key ring in one swap,
    /// and forget pre-move packets so a NACK can never resend a frame sealed
    /// for the old channel onto the new socket.
    pub fn retarget(&self, socket: Arc<MediaSocket>, ring: Option<super::frame_crypto::SharedKeyRing>) {
        let mut h = self.history.lock().unwrap_or_else(|e| e.into_inner());
        self.route.store(Arc::new(SendRoute { socket, ring }));
        self.delta_fec_enabled.store(true, Ordering::Relaxed);
        self.tight_pacing.store(false, Ordering::Relaxed);
        self.window_rtt_packed.store(0, Ordering::Relaxed);
        h.clear();
    }

    /// Resend the requested video packet indices of `frame_id` from the send
    /// history, obeying age (500 ms), per-datagram resend cap (2), dedupe
    /// spacing (`RESEND_DEDUPE`, 35 ms), per-NACK burst cap
    /// (`MAX_RESENDS_PER_NACK`, 16), mini-burst pacing (`RESEND_PACE_BURST` /
    /// `RESEND_PACE_GAP`), and the 10 % resend token bucket. Returns
    /// `(resent, refused)`.
    pub(crate) fn resend(
        &self,
        frame_id: u32,
        indices: impl Iterator<Item = u16>,
    ) -> (u32, u32) {
        let eff_kbps = {
            let e = self.effective_total_kbps.load(Ordering::Relaxed);
            if e > 0 { e } else { self.total_kbps.load(Ordering::Relaxed) }
        };
        let rate_bps = resend_budget_bytes_per_sec(eff_kbps, self.congested.load(Ordering::Relaxed));
        let mut buf = [0u8; VIDEO_DATAGRAM_MAX];
        let mut resent = 0u32;
        let mut refused = 0u32;
        let mut unique_nacks = 0u64;
        let mut now = pace_clock::now();

        for idx in indices {
            if resent as usize >= MAX_RESENDS_PER_NACK {
                break;
            }
            let (route, len) = {
                let mut h = self.history.lock().unwrap_or_else(|e| e.into_inner());
                let Some(slot_idx) = h.lookup(frame_id, idx, now) else {
                    refused += 1;
                    continue;
                };
                let meta = h.meta[slot_idx];
                if meta.resends >= MAX_RESENDS_PER_PACKET
                    || meta
                        .last_resend
                        .is_some_and(|t| now.saturating_duration_since(t) < RESEND_DEDUPE)
                {
                    refused += 1;
                    continue;
                }
                // Count each lost packet at most once in `window_nack_packets`
                // before the resend token bucket so retries, multi-viewer NACKs
                // separated by >RESEND_DEDUPE, and bucket refusals never
                // double-count the same packet.
                if !h.meta[slot_idx].nacked {
                    h.meta[slot_idx].nacked = true;
                    unique_nacks += 1;
                }
                let len = meta.len as usize;
                if !h.bucket.take(len, rate_bps, now) {
                    refused += 1;
                    continue;
                }
                h.meta[slot_idx].resends += 1;
                h.meta[slot_idx].last_resend = Some(now);
                buf[..len].copy_from_slice(&h.slots[slot_idx][..len]);
                (self.route.load_full(), len)
            };
            if resent > 0 && (resent as usize) % RESEND_PACE_BURST == 0 {
                pace_clock::sleep(RESEND_PACE_GAP);
                now = pace_clock::now();
            }
            match route.socket.send(&buf[..len]) {
                Ok(_) => resent += 1,
                Err(_) => refused += 1,
            }
        }

        if unique_nacks > 0 {
            self.window_nack_packets
                .fetch_add(unique_nacks, Ordering::Relaxed);
            self.delta_fec_enabled.store(true, Ordering::Relaxed);
        }
        super::stream_counters::nack_served(resent as u64, refused as u64);
        (resent, refused)
    }

    /// Packetise an encoded frame and emit it onto the media socket.
    /// Returns `(packets_ok, packets_err)`.
    pub fn send_frame(
        &self,
        codec_byte: u8,
        is_keyframe: bool,
        data: &[u8],
    ) -> (u32, u32) {
        self.send(codec_byte, is_keyframe, data, None)
    }

    /// `send_frame`, spreading multi-burst frames across a bounded window of
    /// the frame interval (see `pace_plan`). Sleeps, so only for threads that
    /// own the stream's sending: the encoder threads and `decibell-video-send`.
    pub fn send_frame_paced(
        &self,
        codec_byte: u8,
        is_keyframe: bool,
        data: &[u8],
    ) -> (u32, u32) {
        self.send(codec_byte, is_keyframe, data, Some(self.frame_interval_us.load(Ordering::Relaxed)))
    }

    fn send(
        &self,
        codec_byte: u8,
        is_keyframe: bool,
        data: &[u8],
        pace_interval_us: Option<u32>,
    ) -> (u32, u32) {
        let frame_id = self.next_frame_id.fetch_add(1, Ordering::Relaxed);
        // The history's epoch, read BEFORE the route: `retarget` swaps the
        // route and bumps the epoch under the history's lock, so a retarget
        // that lands anywhere between here and `begin_frame` (while the frame
        // is sealed, say) leaves this frame with a stale epoch and out of the
        // history. Read after the route, a frame sealed for the channel we
        // left was stored under the new epoch and a NACK could put it on the
        // new channel's socket.
        let history_epoch = self.history.lock().unwrap_or_else(|e| e.into_inner()).epoch;
        // One route snapshot per frame (an atomic load), so a frame is never
        // sealed for one channel and sent on the other's socket.
        let route = self.route.load();
        // Encrypted channel: seal the whole frame first, into the sender's
        // own buffer (taken out for the frame, so no lock is held while the
        // frame is paced). No epoch keys yet (or quarantined) → the frame is
        // dropped, never sent in the clear.
        let Some(r) = &route.ring else {
            return self.send_wire(&route, frame_id, codec_byte, is_keyframe, data, PACKET_TYPE_VIDEO, pace_interval_us, history_epoch);
        };
        let mut sealed = std::mem::take(&mut *self.seal_buf.lock().unwrap_or_else(|e| e.into_inner()));
        let sent = if super::frame_crypto::seal_video_frame_into(
            &r.load(),
            self.stream_salt,
            frame_id,
            is_keyframe,
            codec_byte,
            data,
            &mut sealed,
        ) {
            self.send_wire(
                &route,
                frame_id,
                codec_byte,
                is_keyframe,
                &sealed,
                super::frame_crypto::PACKET_TYPE_VIDEO_SEALED,
                pace_interval_us,
                history_epoch,
            )
        } else {
            (0, 1)
        };
        *self.seal_buf.lock().unwrap_or_else(|e| e.into_inner()) = sealed;
        sent
    }

    /// Chunk `data` (the frame, sealed or not) into `packet_type` datagrams
    /// with their parity, paced by `pace_interval_us`.
    #[allow(clippy::too_many_arguments)]
    fn send_wire(
        &self,
        route: &SendRoute,
        frame_id: u32,
        codec_byte: u8,
        is_keyframe: bool,
        data: &[u8],
        packet_type: u8,
        pace_interval_us: Option<u32>,
        history_epoch: u64,
    ) -> (u32, u32) {
        if data.is_empty() {
            return (0, 0);
        }
        #[cfg(test)]
        before_history::run();
        let group_cap = FEC_GROUP_SIZE as usize;
        let total_chunks = data.len().div_ceil(UDP_MAX_PAYLOAD);
        let emit_fec = total_chunks >= 2 && (is_keyframe || self.delta_fec_enabled.load(Ordering::Relaxed));
        let fec_packets = if emit_fec {
            total_chunks.div_ceil(group_cap)
        } else {
            0
        };
        let total_datagrams = total_chunks + fec_packets;
        let total = total_chunks as u16;
        let tight = self.tight_pacing.load(Ordering::Relaxed);
        let plan = pace_interval_us
            .and_then(|interval| pace_plan_for(total_datagrams, interval, is_keyframe, tight));
        let started = pace_clock::now();
        let deadline = plan.map(|p| started + p.budget);
        let mut datagram_idx = 0usize;
        let mut ok = 0u32;
        let mut err = 0u32;
        let mut wire_bytes = 0u64;
        let mut parity_bytes = 0u64;

        // What the pauses between bursts cost the sending thread
        // (`stream_counters`).
        let slept = std::cell::Cell::new(Duration::ZERO);
        let pace_next = |idx: usize| {
            if let (Some(p), Some(limit)) = (plan, deadline) {
                if idx > 0 && idx % p.burst == 0 {
                    let now = pace_clock::now();
                    if now < limit {
                        let due = (started + p.gap * (idx / p.burst) as u32).min(limit);
                        if due > now {
                            pace_clock::sleep(due - now);
                            slept.set(slept.get() + pace_clock::now().saturating_duration_since(now));
                        }
                    }
                }
            }
        };

        // None: a retarget came since `send` read the epoch; the frame goes
        // out on the route it was made for and is not kept.
        let first_slot = {
            let mut h = self.history.lock().unwrap_or_else(|e| e.into_inner());
            h.ensure(history_capacity(self.total_kbps.load(Ordering::Relaxed)));
            h.begin_frame(frame_id, total_chunks, started, history_epoch)
        };

        let mut xor_payload = [0u8; UDP_MAX_PAYLOAD];
        let mut wire_buf = [0u8; VIDEO_DATAGRAM_MAX];
        let mut group_start = 0usize;
        let mut group_count = 0u16;
        let mut size_xor = 0u16;

        for (i, chunk) in data.chunks(UDP_MAX_PAYLOAD).enumerate() {
            if emit_fec {
                if group_count == 0 {
                    group_start = i;
                    xor_payload.fill(0);
                    size_xor = 0;
                }
                for (dst, &src) in xor_payload[..chunk.len()].iter_mut().zip(chunk) {
                    *dst ^= src;
                }
                size_xor ^= chunk.len() as u16;
                group_count += 1;
            }

            pace_next(datagram_idx);
            datagram_idx += 1;

            // Build the wire datagram on the stack, record it into the resend
            // history under a brief copy-only lock, and release the lock before
            // calling `socket.send` so NACK resends on `decibell-video-recv`
            // never block on the send thread's socket syscall.
            let n = write_video_datagram(
                &mut wire_buf,
                packet_type,
                &self.sender_id_wire,
                frame_id,
                i as u16,
                total,
                is_keyframe,
                codec_byte,
                chunk,
            );
            if let Some(first_slot) = first_slot {
                let mut h = self.history.lock().unwrap_or_else(|e| e.into_inner());
                if h.epoch == history_epoch {
                    let (slot, meta) = h.slot_for_write(first_slot, i);
                    slot[..n].copy_from_slice(&wire_buf[..n]);
                    *meta = SlotMeta {
                        frame_id,
                        packet_index: i as u16,
                        len: n as u16,
                        resends: 0,
                        nacked: false,
                        last_resend: None,
                    };
                }
            }
            let send_res = route.socket.send(&wire_buf[..n]).map(|_| n);
            match send_res {
                Ok(n) => {
                    ok += 1;
                    wire_bytes += n as u64;
                }
                Err(_) => err += 1,
            }

            if emit_fec && (group_count as usize == group_cap || i + 1 == total_chunks) {
                pace_next(datagram_idx);
                datagram_idx += 1;
                let fec = UdpFecPacket::new(
                    &self.sender_id,
                    frame_id,
                    group_start as u16,
                    group_count,
                    size_xor,
                    &xor_payload,
                );
                let bytes = fec.wire_bytes();
                match route.socket.send(bytes) {
                    Ok(_) => {
                        ok += 1;
                        wire_bytes += bytes.len() as u64;
                        parity_bytes += bytes.len() as u64;
                    }
                    Err(_) => err += 1,
                }
                group_count = 0;
            }
        }
        self.window_sent_packets
            .fetch_add(total_chunks as u64, Ordering::Relaxed);
        super::stream_counters::sent(
            pace_clock::now().saturating_duration_since(started),
            plan.map(|_| slept.get()),
            wire_bytes,
            parity_bytes,
        );
        (ok, err)
    }
}

/// Loss telemetry drained once per second from `VideoSender`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LossWindow {
    /// Video data datagrams sent during the window (excluding FEC).
    pub sent_packets: u64,
    /// Unique (non-deduped) lost packet indices requested by viewers.
    pub nack_packets: u64,
    /// Viewer keyframe requests (PLIs) received during the window.
    pub plis: u32,
}

/// AIMD congestion controller for outgoing screen-share picture bitrate.
///
/// Reacts quickly to sustained NACK loss or corroborated PLI keyframe storms
/// (multiplicative decrease) so a constrained uplink drains its router queue
/// instead of suffering permanent bufferbloat, ignores single-blip noise and
/// join PLIs on healthy connections, and uses two-phase fast recovery to return
/// promptly to the last known-good bitrate once the link clears.
#[derive(Debug, Clone)]
pub struct BitrateController {
    configured_kbps: u32,
    min_kbps: u32,
    current_kbps: u32,
    /// Highest bitrate that recently ran cleanly for `STABLE_TICKS_TO_LOCK`
    /// consecutive ticks (0 until established). Drives two-phase fast return.
    last_stable_kbps: u32,
    /// True once the stream has experienced multiple cuts without reaching a
    /// stable ceiling, signalling a genuinely constrained link that should
    /// probe cautiously above `last_stable_kbps`.
    link_capped: bool,
    cuts_in_episode: u32,
    clean_ticks: u32,
    moderate_streak: u32,
    prev_plis: u32,
    backoff_hold: u32,
    /// Remaining ticks to tighten the sender's NACK resend budget (5 % vs 10 %).
    /// Only set on severe or deep congestion so mild dips don't starve NACK
    /// recovery into a PLI spiral.
    severe_congested_ticks: u32,
    /// Consecutive clean 1 s windows at the ceiling with 0 NACKs/PLIs; once
    /// this reaches `FEC_OFF_CLEAN_TICKS`, delta-frame XOR FEC turns off and
    /// `effective_picture_kbps()` reclaims the freed parity headroom.
    fec_clean_ticks: u32,
    delta_fec_active: bool,
    /// Rolling windowed baseline RTT (ms): two 15 s buckets so a permanent ISP
    /// route change adapts within ~30 s while transient bloat stays visible.
    min_rtt_cur_ms: u32,
    min_rtt_prev_ms: u32,
    min_rtt_ticks: u32,
    rtt_samples: u32,
    /// EWMA excess RTT above `min_rtt` (ms) — estimates uplink queuing delay.
    smoothed_delay_ms: f32,
    /// Consecutive ticks with severe queuing delay (`>= DELAY_SEVERE_MS`).
    delay_severe_streak: u32,
}

impl BitrateController {
    /// Minimum and maximum bounds for the proportional backoff floor
    /// (`configured_kbps / 8`, clamped to `500..=1_500`, never above configured).
    const MIN_FLOOR_KBPS: u32 = 500;
    const MAX_FLOOR_KBPS: u32 = 1_500;
    /// Minimum packets in a 1 s window before adjusting on NACK ratio or RTT
    /// delay (prevents calm/static screens from falsely cutting on external
    /// traffic).
    const MIN_SENT_PACKETS: u64 = 30;
    /// Absolute lost-packet floors so 1–3 lost packets on a low-packet-rate
    /// window never trigger a congestion cut.
    const MIN_MODERATE_NACKS: u64 = 4;
    const MIN_SEVERE_NACKS: u64 = 8;
    /// Clean 1 s windows required before probing upward.
    const PROBE_DELAY_TICKS: u32 = 2;
    /// Clean 1 s windows required to treat `current_kbps` as a known-good rate.
    const STABLE_TICKS_TO_LOCK: u32 = 4;
    /// Clean 1 s windows at the ceiling with 0 loss before disabling delta FEC.
    const FEC_OFF_CLEAN_TICKS: u32 = 5;
    /// Half-window length (ticks = seconds) for rolling baseline `min_rtt`.
    const MIN_RTT_WINDOW_TICKS: u32 = 15;
    /// Smoothed queuing delay (ms above baseline) that pauses upward probing
    /// and engages tighter keyframe pacing so we sit below the bufferbloat knee.
    const DELAY_HOLD_MS: f32 = 20.0;
    /// Smoothed queuing delay (ms) that counts as moderate congestion (cuts 15%
    /// after 2 consecutive ticks).
    const DELAY_MODERATE_MS: f32 = 35.0;
    /// Smoothed queuing delay (ms) that counts as severe congestion (cuts 25%
    /// after 2 consecutive ticks).
    const DELAY_SEVERE_MS: f32 = 75.0;
    /// Immediate single-tick severe cut threshold when raw excess RTT jumps
    /// massively while smoothed delay is already high (e.g. sudden uplink bloat).
    const DELAY_SPIKE_SEVERE_MS: f32 = 120.0;

    pub fn new(configured_picture_kbps: u32) -> Self {
        let configured_kbps = configured_picture_kbps.max(1);
        let proportional_floor = (configured_kbps / 8).clamp(Self::MIN_FLOOR_KBPS, Self::MAX_FLOOR_KBPS);
        let min_kbps = configured_kbps.min(proportional_floor).max(200).min(configured_kbps);
        Self {
            configured_kbps,
            min_kbps,
            current_kbps: configured_kbps,
            last_stable_kbps: 0,
            link_capped: false,
            cuts_in_episode: 0,
            clean_ticks: 0,
            moderate_streak: 0,
            prev_plis: 0,
            backoff_hold: 0,
            severe_congested_ticks: 0,
            fec_clean_ticks: 0,
            delta_fec_active: true,
            min_rtt_cur_ms: u32::MAX,
            min_rtt_prev_ms: u32::MAX,
            min_rtt_ticks: 0,
            rtt_samples: 0,
            smoothed_delay_ms: 0.0,
            delay_severe_streak: 0,
        }
    }

    pub fn current_kbps(&self) -> u32 {
        self.current_kbps
    }

    /// Whether delta frames should emit 1/5 XOR FEC parity packets.
    /// Starts `true`; turns `false` after `FEC_OFF_CLEAN_TICKS` consecutive
    /// clean 1 s windows at full ceiling, and snaps back to `true` on any
    /// NACK or PLI.
    pub fn delta_fec_active(&self) -> bool {
        self.delta_fec_active
    }

    /// Picture bitrate target for the encoder: `current_kbps` while delta FEC
    /// is active, or 97% of the total wire budget (~+16.4% more picture bits,
    /// leaving 3% headroom for periodic keyframe FEC) when delta FEC is off on
    /// a clean 0%-loss link.
    pub fn effective_picture_kbps(&self) -> u32 {
        if !self.delta_fec_active && self.current_kbps >= self.configured_kbps {
            let g = FEC_GROUP_SIZE as u64;
            let total = (self.configured_kbps as u64 * (g + 1) + g - 1) / g;
            ((total * 97 / 100) as u32).max(self.current_kbps)
        } else {
            self.current_kbps
        }
    }

    pub fn configured_kbps(&self) -> u32 {
        self.configured_kbps
    }

    pub fn min_kbps(&self) -> u32 {
        self.min_kbps
    }

    /// True while under active severe or deep congestion (used to tighten the
    /// sender's NACK resend budget from 10 % to 5 % and surface congestion state
    /// in the stream stats overlay).
    pub fn is_congested(&self) -> bool {
        self.current_kbps < self.configured_kbps && self.severe_congested_ticks > 0
    }

    /// True while media RTT shows uplink queuing delay (`>= DELAY_HOLD_MS`) or
    /// active congestion — signals `VideoSender` to switch keyframes to tighter
    /// multi-frame pacing to protect game ping.
    pub fn is_delay_inflated(&self) -> bool {
        self.smoothed_delay_ms >= Self::DELAY_HOLD_MS || self.is_congested()
    }

    /// Current smoothed excess queuing delay above rolling baseline RTT (ms).
    pub fn queuing_delay_ms(&self) -> f32 {
        self.smoothed_delay_ms
    }

    /// Whether a non-NVENC encoder (AMF, Quick Sync, VAAPI, SVT-AV1) that
    /// requires a full reopen to change bitrate should reopen from
    /// `encoder_open_kbps` to `target_kbps`.
    ///
    /// Reopens when the target diverges by >=25 % OR when the controller has
    /// recovered all the way back to `configured_kbps` (so the encoder never
    /// gets permanently stuck 15–24 % below the ceiling).
    pub fn should_reopen_encoder(target_kbps: u32, encoder_open_kbps: u32, configured_kbps: u32) -> bool {
        if target_kbps == encoder_open_kbps {
            return false;
        }
        let diverged = target_kbps.abs_diff(encoder_open_kbps) * 4 >= encoder_open_kbps.max(1);
        let back_to_ceiling = target_kbps == configured_kbps && encoder_open_kbps < configured_kbps;
        diverged || back_to_ceiling
    }

    /// Feed one 1-second `LossWindow` (without RTT telemetry).
    pub fn on_window(&mut self, w: LossWindow) -> Option<u32> {
        self.on_window_with_rtt(w, None)
    }

    /// Feed one 1-second `LossWindow` and optional mean media-socket RTT (ms).
    /// Returns `Some(new_picture_kbps)` when the target bitrate changed.
    pub fn on_window_with_rtt(&mut self, w: LossWindow, rtt_ms: Option<u32>) -> Option<u32> {
        let enough_packets = w.sent_packets >= Self::MIN_SENT_PACKETS;

        // Update rolling baseline RTT and EWMA queuing delay (bufferbloat
        // detector). Works even with 0% packet loss and 0 watchers.
        let mut delay_hold = false;
        let mut delay_moderate = false;
        let mut delay_severe = false;
        if let Some(rtt) = rtt_ms {
            self.rtt_samples = self.rtt_samples.saturating_add(1);
            self.min_rtt_cur_ms = self.min_rtt_cur_ms.min(rtt);
            self.min_rtt_ticks = self.min_rtt_ticks.saturating_add(1);
            if self.min_rtt_ticks >= Self::MIN_RTT_WINDOW_TICKS {
                self.min_rtt_prev_ms = self.min_rtt_cur_ms;
                self.min_rtt_cur_ms = rtt;
                self.min_rtt_ticks = 0;
            }
            let baseline = self.min_rtt_cur_ms.min(self.min_rtt_prev_ms);
            if self.rtt_samples >= 2 && baseline < u32::MAX {
                let excess = rtt.saturating_sub(baseline) as f32;
                let alpha = if excess > self.smoothed_delay_ms || excess < Self::DELAY_HOLD_MS {
                    0.5
                } else {
                    0.35
                };
                self.smoothed_delay_ms += (excess - self.smoothed_delay_ms) * alpha;

                let severe_sample =
                    self.smoothed_delay_ms >= Self::DELAY_SEVERE_MS && excess >= Self::DELAY_MODERATE_MS;
                let spike_severe = excess >= Self::DELAY_SPIKE_SEVERE_MS && self.smoothed_delay_ms >= 60.0;
                if severe_sample {
                    self.delay_severe_streak = self.delay_severe_streak.saturating_add(1);
                } else {
                    self.delay_severe_streak = 0;
                }
                delay_hold = self.smoothed_delay_ms >= Self::DELAY_HOLD_MS;
                delay_severe = enough_packets && (self.delay_severe_streak >= 2 || spike_severe);
                delay_moderate = enough_packets
                    && self.smoothed_delay_ms >= Self::DELAY_MODERATE_MS
                    && excess >= Self::DELAY_MODERATE_MS;
            }
        }

        // Adaptive delta-frame XOR FEC: any loss or non-join PLI re-arms FEC
        // immediately; 5 consecutive clean active windows at full ceiling (and
        // without uplink queuing delay) turn delta FEC off so clean links
        // reclaim the 16.7% parity overhead.
        if w.nack_packets > 0 || w.plis > 0 {
            self.fec_clean_ticks = 0;
            self.delta_fec_active = true;
        } else if self.current_kbps < self.configured_kbps {
            self.fec_clean_ticks = 0;
            self.delta_fec_active = true;
        } else if enough_packets && !delay_hold {
            self.fec_clean_ticks = self.fec_clean_ticks.saturating_add(1);
            if self.fec_clean_ticks >= Self::FEC_OFF_CLEAN_TICKS {
                self.delta_fec_active = false;
            }
        } else if delay_hold {
            self.fec_clean_ticks = 0;
        }

        let pli_2s = self.prev_plis.saturating_add(w.plis);
        self.prev_plis = w.plis;

        let loss_ratio = if w.sent_packets > 0 {
            (w.nack_packets as f32) / (w.sent_packets as f32)
        } else {
            0.0
        };

        let severe_nack = enough_packets && w.nack_packets >= Self::MIN_SEVERE_NACKS && loss_ratio >= 0.12;
        let severe_pli = pli_2s >= 4 || (pli_2s >= 3 && w.nack_packets >= 2);
        let moderate_nack = enough_packets && w.nack_packets >= Self::MIN_MODERATE_NACKS && loss_ratio >= 0.04;
        let moderate_pli = pli_2s >= 2 && w.nack_packets >= 2;

        if !enough_packets && !severe_pli && !moderate_pli {
            // Too few packets to judge NACK ratio or attribute delay on an
            // idle/static screen. Still allow clean ticks to progress recovery
            // if there was zero loss, zero PLI, and no queuing delay.
            if w.nack_packets == 0
                && w.plis == 0
                && !delay_hold
                && self.current_kbps < self.configured_kbps
            {
                return self.on_clean_tick();
            }
            return None;
        }

        let next = if severe_nack || severe_pli || delay_severe {
            // Severe congestion / corroborated keyframe storm / severe
            // bufferbloat: cut 25% immediately, consuming the PLI burst so a
            // clean follow-up tick isn't double-penalized.
            let was_climbing = self.current_kbps < self.configured_kbps && self.clean_ticks > 0;
            self.clean_ticks = 0;
            self.moderate_streak = 0;
            self.delay_severe_streak = 0;
            self.backoff_hold = 0;
            self.prev_plis = 0;
            self.severe_congested_ticks = 2;
            self.cuts_in_episode = self.cuts_in_episode.saturating_add(1);
            if delay_severe || (self.cuts_in_episode >= 2 && self.last_stable_kbps == 0) {
                self.link_capped = true;
            }
            let cut = ((self.current_kbps as f32) * 0.75).round() as u32;
            if was_climbing || delay_severe {
                // Bumped into the link ceiling (or saturated the uplink queue):
                // mark capped and keep `last_stable_kbps` at or below the safe rate.
                self.link_capped = true;
                self.last_stable_kbps = self.last_stable_kbps.min(cut);
            }
            cut
        } else if moderate_nack || moderate_pli || delay_moderate {
            // Moderate congestion / sustained queuing delay: require 2
            // consecutive moderate windows before cutting 15%, then hold 1 tick
            // for in-flight packets / router queue to drain.
            if self.backoff_hold > 0 {
                self.backoff_hold -= 1;
                self.moderate_streak = 0;
                return None;
            }
            self.moderate_streak = self.moderate_streak.saturating_add(1);
            if self.moderate_streak < 2 {
                self.clean_ticks = self.clean_ticks.saturating_sub(1);
                return None;
            }
            let was_climbing = self.current_kbps < self.configured_kbps && self.clean_ticks > 0;
            self.moderate_streak = 0;
            self.clean_ticks = 0;
            self.prev_plis = 0;
            self.backoff_hold = 1;
            self.cuts_in_episode = self.cuts_in_episode.saturating_add(1);
            if delay_moderate || (self.cuts_in_episode >= 2 && self.last_stable_kbps == 0) {
                self.link_capped = true;
            }
            let cut = ((self.current_kbps as f32) * 0.85).round() as u32;
            if cut * 10 < self.configured_kbps * 7 {
                // Deep backoff (<70% of ceiling): briefly tighten resend budget.
                self.severe_congested_ticks = self.severe_congested_ticks.max(1);
            }
            if was_climbing || delay_moderate {
                self.link_capped = true;
                self.last_stable_kbps = self.last_stable_kbps.min(cut);
            }
            cut
        } else if loss_ratio < 0.015 && w.plis == 0 && !delay_hold {
            return self.on_clean_tick();
        } else {
            // Mild hold zone (1.5–4% loss, <4 NACKs, isolated PLIs, or 20–35 ms
            // queuing delay): pause recovery gently instead of wiping `clean_ticks`.
            self.moderate_streak = 0;
            self.backoff_hold = 0;
            self.clean_ticks = self.clean_ticks.saturating_sub(1);
            return None;
        };

        let clamped = next.clamp(self.min_kbps, self.configured_kbps);
        if clamped == self.current_kbps {
            return None;
        }
        self.current_kbps = clamped;
        Some(clamped)
    }

    fn on_clean_tick(&mut self) -> Option<u32> {
        self.backoff_hold = 0;
        self.moderate_streak = 0;
        self.severe_congested_ticks = self.severe_congested_ticks.saturating_sub(1);
        self.clean_ticks = self.clean_ticks.saturating_add(1);

        if self.clean_ticks >= Self::STABLE_TICKS_TO_LOCK {
            self.last_stable_kbps = self.last_stable_kbps.max(self.current_kbps);
            self.cuts_in_episode = 0;
        }

        if self.current_kbps >= self.configured_kbps || self.clean_ticks < Self::PROBE_DELAY_TICKS {
            return None;
        }

        let fast_return_target = (self.last_stable_kbps as u64 * 85 / 100) as u32;
        let next = if self.current_kbps < fast_return_target {
            // Phase 1 (fast return): well below a bitrate we recently ran cleanly.
            let grown = ((self.current_kbps as f32) * 1.15).round() as u32;
            grown.max(self.current_kbps.saturating_add(400))
        } else if self.current_kbps < self.last_stable_kbps || !self.link_capped {
            // Phase 2 (approaching known-good rate, or recovering from a lone early blip).
            let grown = ((self.current_kbps as f32) * 1.10).round() as u32;
            grown.max(self.current_kbps.saturating_add(300))
        } else {
            // Cautious probing above a previously observed congestion wall: every 2 s.
            if (self.clean_ticks - Self::PROBE_DELAY_TICKS) % 2 != 0 {
                return None;
            }
            let grown = ((self.current_kbps as f32) * 1.08).round() as u32;
            grown.max(self.current_kbps.saturating_add(250))
        };

        let clamped = next.clamp(self.min_kbps, self.configured_kbps);
        if clamped == self.current_kbps {
            return None;
        }
        self.current_kbps = clamped;
        if clamped == self.configured_kbps {
            self.link_capped = false;
            self.cuts_in_episode = 0;
        }
        Some(clamped)
    }
}

/// Tests only: something to run on the sending thread between a frame's
/// sealing and its entry into the history (a `retarget` landing there).
#[cfg(test)]
pub(crate) mod before_history {
    use std::cell::RefCell;

    thread_local! {
        static HOOK: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    /// Run `hook` once, at this thread's next frame.
    pub(crate) fn once(hook: impl FnOnce() + 'static) {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run() {
        if let Some(hook) = HOOK.with(|h| h.borrow_mut().take()) {
            hook();
        }
    }
}

/// Perceptual sweet-spot total stream bitrate ceiling (kbps, including FEC)
/// for Auto bitrate mode.
///
/// Sized for crisp low-latency (0 B-frame, no lookahead) screen sharing and
/// high-motion games without wasting uplink bandwidth: accounts for pixel
/// count, frame rate, realistic low-latency hardware codec efficiency
/// (HEVC −12 %, AV1 −20 % vs H.264), and Data saver mode (−35 %). `0×0`
/// ("Source" before capture reports its size) is estimated as 1440p; native
/// starts refine it once capture dimensions are known. AIMD congestion control
/// operates underneath this ceiling and never probes above it.
pub fn optimal_stream_bitrate_kbps(
    width: u32,
    height: u32,
    fps: u32,
    codec_wire: u8,
    saver: bool,
) -> u32 {
    optimal_stream_bitrate_kbps_with_chroma(width, height, fps, codec_wire, saver, false)
}

/// Same as [`optimal_stream_bitrate_kbps`], accounting for unsubsampled 4:4:4
/// chroma (`+35 %` headroom, capped at 30 Mbps so scrolling text and canvas
/// pans never starve luma while static frames stay well below the ceiling).
pub fn optimal_stream_bitrate_kbps_with_chroma(
    width: u32,
    height: u32,
    fps: u32,
    codec_wire: u8,
    saver: bool,
    chroma_444: bool,
) -> u32 {
    let (w, h) = if width == 0 || height == 0 {
        (2560u64, 1440u64)
    } else {
        (width as u64, height as u64)
    };
    let pixels = w.saturating_mul(h);

    // Base H.264 sweet-spot total bitrate (kbps, including 1/6 XOR FEC) by
    // pixel tier and frame rate for ultra-low-latency (0 B-frame) encoding.
    let base_h264: u64 = if pixels <= 1280 * 720 {
        match fps {
            0..=5 => 2_000,
            6..=15 => 3_000,
            16..=30 => 4_500,
            31..=60 => 6_500,
            _ => 9_000,
        }
    } else if pixels <= 1920 * 1080 {
        match fps {
            0..=5 => 3_000,
            6..=15 => 5_000,
            16..=30 => 7_500,
            31..=60 => 11_000,
            _ => 15_000,
        }
    } else if pixels <= 2560 * 1440 {
        match fps {
            0..=5 => 4_500,
            6..=15 => 7_500,
            16..=30 => 11_000,
            31..=60 => 16_000,
            _ => 22_000,
        }
    } else {
        match fps {
            0..=5 => 6_000,
            6..=15 => 10_500,
            16..=30 => 16_000,
            31..=60 => 22_000,
            _ => 28_000,
        }
    };

    // Low-latency hardware codec efficiency factor (wire bytes: 3 = H.265/HEVC,
    // 4 = AV1, others = H.264). Zero-B-frame / no-lookahead hardware encoders
    // achieve ~12 % savings for HEVC and ~20 % for AV1 rather than offline
    // multi-pass 25–35 % numbers.
    let codec_num: u64 = match codec_wire {
        4 => 80,
        3 => 88,
        _ => 100,
    };
    let mut kbps = (base_h264 * codec_num + 50) / 100;
    if saver {
        kbps = (kbps * 65 + 50) / 100;
    }
    if chroma_444 {
        kbps = ((kbps * 135 + 50) / 100).min(30_000);
    }
    // Round to nearest 100 kbps and enforce a sensible floor.
    let rounded = ((kbps + 50) / 100) * 100;
    (rounded as u32).max(800)
}

/// What the encoder gets of a stream's chosen bitrate: the total less the share one parity
/// datagram per FEC_GROUP_SIZE takes (5/6). Headers stay outside, as before (a11, D-14).
pub fn picture_bitrate_kbps(total_kbps: u32) -> u32 {
    let g = FEC_GROUP_SIZE as u64;
    ((total_kbps as u64 * g / (g + 1)) as u32).max(1)
}

/// The encoder's target bitrate in kbps: the picture's share of the total chosen
/// in Go Live. Both native starts (`VideoEngine::start_linux`, `start_windows`)
/// must give their encoder thread one of these, and outside this crate's tests
/// the only way to make one is from the chosen total, so "the encoder was handed
/// the total again" does not compile on either system (a11; the Windows side is
/// held by `tools/win-check.sh`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PictureKbps(u32);

impl PictureKbps {
    pub fn of_total(total_kbps: u32) -> Self {
        Self(picture_bitrate_kbps(total_kbps))
    }

    pub fn get(self) -> u32 {
        self.0
    }

    /// Tests of the encoder threads, which sit below the rule.
    #[cfg(test)]
    pub(crate) fn exactly(kbps: u32) -> Self {
        Self(kbps)
    }
}

/// Hot-path frame sink. The renderer's WebCodecs.VideoEncoder pumps
/// encoded chunks at 60–120 fps via the `send_video_frame` napi
/// command; that command used to grab the global AppState mutex on
/// every frame just to look up `s.video_engine`, which serialised the
/// encoder hot path against every other tokio task touching state.
///
/// Instead we cache the active sender in this static slot at
/// `start_screen_share` time; `send_video_frame` reads it via a
/// dedicated short-held `Mutex` (uncontended in practice — only the
/// start/stop commands ever write) and skips AppState entirely.
///
/// `send_video_frame` runs on the Electron MAIN thread (sync napi fn
/// behind ipcMain.handle), so it no longer seals + packetises + sendto()s
/// there: a sink lazily spawns a `decibell-video-send` thread fed by a
/// bounded queue on the first `submit_renderer_frame` call. Native Linux /
/// Windows encoder threads call `VideoSender::send_frame_paced` directly on
/// their own threads and never call `submit_renderer_frame`, so native GPUI
/// streams never spawn `decibell-video-send`.
struct FrameSink {
    sender: Arc<VideoSender>,
    /// Renderer-send queue and shed bookkeeping. Only `submit_renderer_frame`
    /// (one producer, the main thread) touches it, so the lock is uncontended.
    state: Mutex<SinkState>,
    /// Lazily-spawned non-blocking NACK resend worker (`decibell-video-nack`).
    /// Keeps `serve_nack`'s mini-burst sleeps off `decibell-video-recv` so
    /// incoming `REMOTE_INPUT`, PLI, and PING datagrams are never delayed.
    nack_queue: Mutex<NackQueue>,
}

enum NackQueue {
    Unstarted,
    Running(SyncSender<NackJob>),
    InlineFallback,
}

struct NackJob {
    frame_id: u32,
    count: u16,
    indices: [u16; MAX_RESENDS_PER_NACK],
}

const NACK_QUEUE_DEPTH: usize = 32;

enum SendQueue {
    /// Not started yet; native streams never call `submit_renderer_frame`.
    Unstarted,
    /// `decibell-video-send` is running and draining this channel.
    Running(SyncSender<QueuedFrame>),
    /// Spawning `decibell-video-send` failed; frames are sent inline.
    InlineFallback,
}

struct SinkState {
    queue: SendQueue,
    shed: ShedState,
}

/// One renderer-encoded frame on its way to the sender thread. `data` is
/// already wire-shaped (HEVC/AV1 keyframe description prefix applied).
struct QueuedFrame {
    codec: u8,
    keyframe: bool,
    data: Vec<u8>,
}

#[derive(Default)]
struct ShedState {
    /// A frame was shed: every later delta references it, so deltas are
    /// dropped (never sent broken) until a keyframe makes it into the queue.
    awaiting_keyframe: bool,
    last_keyframe_request: Option<Instant>,
}

/// ~130 ms at 60 fps. The sender thread only falls this far behind when
/// the socket stalls; shedding then keeps the stream live instead of
/// queueing latency (and memory) without bound.
const SEND_QUEUE_DEPTH: usize = 8;
/// While shedding, re-ask the renderer encoder for a keyframe at most this
/// often (the first request, or its answer, may itself be shed).
const KEYFRAME_RETRY: Duration = Duration::from_millis(500);

fn frame_sink_slot() -> &'static Mutex<Option<Arc<FrameSink>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<FrameSink>>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Spawn the sender thread for one sink. It exits on its own once the
/// sink (the only `SyncSender`) is dropped and the queue is drained —
/// never joined, so dropping the last sink Arc can't block whichever
/// thread happens to hold it (possibly the Electron main thread).
fn spawn_send_thread(sender: Arc<VideoSender>) -> Option<SyncSender<QueuedFrame>> {
    let (tx, rx) = sync_channel::<QueuedFrame>(SEND_QUEUE_DEPTH);
    let spawned = std::thread::Builder::new()
        .name("decibell-video-send".to_string())
        .spawn(move || {
            while let Ok(f) = rx.recv() {
                sender.send_frame_paced(f.codec, f.keyframe, &f.data);
            }
        });
    match spawned {
        Ok(_) => Some(tx),
        Err(e) => {
            log::warn!("[video-send] sender thread spawn failed ({e}); sending inline");
            None
        }
    }
}

fn spawn_nack_thread(sender: Arc<VideoSender>) -> Option<SyncSender<NackJob>> {
    let (tx, rx) = sync_channel::<NackJob>(NACK_QUEUE_DEPTH);
    let spawned = std::thread::Builder::new()
        .name("decibell-video-nack".to_string())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                let count = (job.count as usize).min(MAX_RESENDS_PER_NACK);
                sender.resend(job.frame_id, job.indices[..count].iter().copied());
            }
        });
    match spawned {
        Ok(_) => Some(tx),
        Err(e) => {
            log::warn!("[video-nack] worker spawn failed ({e}); serving NACKs inline");
            None
        }
    }
}

/// Lock-free flag mirroring whether `frame_sink_slot` holds an active outgoing
/// stream, read by `decibell-video-recv` on every poll wakeup to switch media
/// PING cadence from 3 s (idle/watching) to 500 ms (streaming RTT probing)
/// without taking a mutex.
static HAS_ACTIVE_SENDER: AtomicBool = AtomicBool::new(false);

/// Install the active sender into the slot. Called from
/// `start_screen_share` after constructing the engine. The
/// `decibell-video-send` thread is spawned lazily on the first
/// `submit_renderer_frame` call so native encoder streams never create it.
pub fn set_frame_sink(sender: Arc<VideoSender>) {
    let sink = Arc::new(FrameSink {
        sender,
        state: Mutex::new(SinkState {
            queue: SendQueue::Unstarted,
            shed: ShedState::default(),
        }),
        nack_queue: Mutex::new(NackQueue::Unstarted),
    });
    *frame_sink_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
    HAS_ACTIVE_SENDER.store(true, Ordering::Relaxed);
}

/// Clear the slot — but only if it still holds `sender`. Engine teardown
/// runs on a blocking thread *after* `stop_screen_share` has already
/// returned, so a new stream (next call, or stop→start in the same one)
/// can install its own sender before the old engine's Drop gets here; an
/// unconditional clear then wiped the live sink and every frame the
/// renderer pumped afterwards vanished — the watcher sat on "loading"
/// forever. Scoping the clear to the owning sender makes drop order
/// irrelevant.
pub fn clear_frame_sink_if(sender: &Arc<VideoSender>) -> bool {
    let mut slot = frame_sink_slot().lock().expect("frame sink mutex poisoned");
    match slot.as_ref() {
        Some(cur) if Arc::ptr_eq(&cur.sender, sender) => {
            *slot = None;
            HAS_ACTIVE_SENDER.store(false, Ordering::Relaxed);
            true
        }
        _ => false,
    }
}

/// Fast lock-free check for whether an outgoing screen share is active.
#[inline]
pub(crate) fn has_active_sender() -> bool {
    HAS_ACTIVE_SENDER.load(Ordering::Relaxed)
}

/// Read the active sender (Arc clone is ~atomic refcount bump).
pub(crate) fn active_sender() -> Option<Arc<VideoSender>> {
    frame_sink_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|s| s.sender.clone())
}

/// Record a media-socket PING RTT sample (ms) on the active outgoing stream.
pub(crate) fn note_media_rtt_ms(rtt_ms: u32) {
    if !has_active_sender() {
        return;
    }
    if let Some(sender) = active_sender() {
        sender.note_rtt_ms(rtt_ms);
    }
}

/// Maximum encoded frames queued ahead of `decibell-video-pacer`. Three frames
/// (~50 ms at 60 fps) absorbs a tight-paced keyframe without stalling capture
/// or encode while bounding worst-case queueing latency on a stalled socket.
const MAX_PACER_QUEUE: usize = 3;
/// Cap recycled buffer retention so a freak multi-megabyte keyframe doesn't
/// pin huge RAM forever across the rest of the stream.
const MAX_RECYCLED_FRAME_CAP: usize = 2 * 1024 * 1024;

struct PacedFrame {
    codec: u8,
    keyframe: bool,
    data: Vec<u8>,
}

struct PacerQueue {
    pending: VecDeque<PacedFrame>,
    free_bufs: Vec<Vec<u8>>,
    stopped: bool,
}

/// Outcome of [`FramePacer::submit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacerSubmit {
    /// Queued for `decibell-video-pacer` (or sent inline on spawn failure).
    Queued,
    /// Queue was full or waiting for a keyframe after an earlier shed.
    Shed { request_keyframe: bool },
}

/// Dedicated per-stream smooth packet pacer (`decibell-video-pacer`).
///
/// Decouples inter-burst pacing sleeps from the native capture/encoder thread
/// so `pace_plan_for` can spread frames smoothly across 80–85% of the frame
/// interval (and spread keyframes across ~2 frames under uplink congestion)
/// without ever stalling capture or GPU encode. Recycles frame buffers via a
/// small pool so steady-state streaming performs zero heap allocations per
/// frame, and joins cleanly on `Drop`.
pub struct FramePacer {
    state: Arc<(Mutex<PacerQueue>, Condvar)>,
    sender: Arc<VideoSender>,
    thread: Option<JoinHandle<()>>,
    awaiting_keyframe: bool,
    last_keyframe_request: Option<Instant>,
}

impl FramePacer {
    pub fn start(sender: Arc<VideoSender>) -> Self {
        let state = Arc::new((
            Mutex::new(PacerQueue {
                pending: VecDeque::with_capacity(MAX_PACER_QUEUE),
                free_bufs: Vec::with_capacity(MAX_PACER_QUEUE + 1),
                stopped: false,
            }),
            Condvar::new(),
        ));
        let state_t = state.clone();
        let sender_t = sender.clone();
        let thread = match std::thread::Builder::new()
            .name("decibell-video-pacer".to_string())
            .spawn(move || {
                let (lock, cvar) = &*state_t;
                loop {
                    let mut frame = {
                        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while q.pending.is_empty() && !q.stopped {
                            q = cvar.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                        if q.stopped {
                            break;
                        }
                        match q.pending.pop_front() {
                            Some(f) => f,
                            None => continue,
                        }
                    };
                    sender_t.send_frame_paced(frame.codec, frame.keyframe, &frame.data);
                    frame.data.clear();
                    let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if !q.stopped
                        && q.free_bufs.len() < MAX_PACER_QUEUE + 1
                        && frame.data.capacity() <= MAX_RECYCLED_FRAME_CAP
                    {
                        q.free_bufs.push(frame.data);
                    }
                }
            }) {
            Ok(h) => Some(h),
            Err(e) => {
                log::warn!("[video-pacer] thread spawn failed ({e}); pacing inline");
                None
            }
        };
        Self {
            state,
            sender,
            thread,
            awaiting_keyframe: false,
            last_keyframe_request: None,
        }
    }

    /// Hand one encoded frame to `decibell-video-pacer` without blocking the
    /// encoder thread. Keyframes always take priority (evicting stale queued
    /// deltas if the queue is full); if a delta is shed, returns
    /// `PacerSubmit::Shed { request_keyframe }` so the encoder thread can
    /// request a clean recovery IDR.
    pub fn submit(&mut self, codec: u8, keyframe: bool, data: &[u8]) -> PacerSubmit {
        if self.thread.is_none() {
            self.sender.send_frame_paced(codec, keyframe, data);
            return PacerSubmit::Queued;
        }
        if self.awaiting_keyframe && !keyframe {
            return PacerSubmit::Shed {
                request_keyframe: self.should_request_keyframe(),
            };
        }
        // Take a recycled buffer under a brief lock, copy outside the lock so
        // `decibell-video-pacer` never contends on memcpy.
        let mut buf = {
            let mut q = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
            if !keyframe && q.pending.len() >= MAX_PACER_QUEUE {
                drop(q);
                self.awaiting_keyframe = true;
                self.last_keyframe_request = None;
                return PacerSubmit::Shed {
                    request_keyframe: self.should_request_keyframe(),
                };
            }
            q.free_bufs.pop().unwrap_or_else(|| Vec::with_capacity(data.len()))
        };
        buf.clear();
        buf.extend_from_slice(data);

        let mut q = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        if q.stopped {
            return PacerSubmit::Shed { request_keyframe: false };
        }
        if q.pending.len() >= MAX_PACER_QUEUE {
            if keyframe {
                // Never drop a keyframe: evict stale queued deltas and return
                // their buffers to the pool so the fresh IDR goes out next.
                while let Some(mut old) = q.pending.pop_front() {
                    old.data.clear();
                    if q.free_bufs.len() < MAX_PACER_QUEUE + 1
                        && old.data.capacity() <= MAX_RECYCLED_FRAME_CAP
                    {
                        q.free_bufs.push(old.data);
                    }
                }
            } else {
                buf.clear();
                if q.free_bufs.len() < MAX_PACER_QUEUE + 1
                    && buf.capacity() <= MAX_RECYCLED_FRAME_CAP
                {
                    q.free_bufs.push(buf);
                }
                drop(q);
                self.awaiting_keyframe = true;
                self.last_keyframe_request = None;
                return PacerSubmit::Shed {
                    request_keyframe: self.should_request_keyframe(),
                };
            }
        }
        if keyframe {
            self.awaiting_keyframe = false;
            self.last_keyframe_request = None;
        }
        q.pending.push_back(PacedFrame { codec, keyframe, data: buf });
        self.state.1.notify_one();
        PacerSubmit::Queued
    }

    fn should_request_keyframe(&mut self) -> bool {
        let now = Instant::now();
        if self
            .last_keyframe_request
            .is_some_and(|t| now.duration_since(t) < KEYFRAME_RETRY)
        {
            return false;
        }
        self.last_keyframe_request = Some(now);
        true
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.stopped = true;
            q.pending.clear();
            q.free_bufs.clear();
            cvar.notify_all();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Serve a viewer's NACK from the active outgoing stream without blocking
/// `decibell-video-recv` (offloads `VideoSender::resend`'s mini-burst sleeps
/// to a lazily-spawned bounded worker so incoming `REMOTE_INPUT` / PLI / PING
/// datagrams are never delayed).
pub(crate) fn serve_nack(frame_id: u32, indices: &[u16]) {
    let Some(sink) = frame_sink_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    else {
        return;
    };
    let count = indices.len().min(MAX_RESENDS_PER_NACK);
    if count == 0 {
        return;
    }
    let mut job_indices = [0u16; MAX_RESENDS_PER_NACK];
    job_indices[..count].copy_from_slice(&indices[..count]);
    let job = NackJob {
        frame_id,
        count: count as u16,
        indices: job_indices,
    };
    let mut guard = sink.nack_queue.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(*guard, NackQueue::Unstarted) {
        *guard = match spawn_nack_thread(sink.sender.clone()) {
            Some(tx) => NackQueue::Running(tx),
            None => NackQueue::InlineFallback,
        };
    }
    match &*guard {
        NackQueue::Running(tx) => {
            // Drop excess NACKs when the bounded queue is full rather than
            // stalling the media receive loop.
            let _ = tx.try_send(job);
        }
        NackQueue::InlineFallback | NackQueue::Unstarted => {
            drop(guard);
            sink.sender
                .resend(frame_id, job.indices[..count].iter().copied());
        }
    }
}

/// Record a received viewer PLI on the active outgoing stream (if any) so the
/// congestion controller can detect repeated keyframe storms.
pub(crate) fn note_pli_received() {
    if let Some(sender) = active_sender() {
        sender.note_pli();
    }
}

/// Suppress congestion PLI accounting briefly when a new watcher subscribes to
/// our active stream (`STREAM_WATCHER_NOTIFY` JOINED).
pub(crate) fn note_watcher_joined() {
    if let Some(sender) = active_sender() {
        sender.note_watcher_joined();
    }
}

/// Serialises unit tests that install into the process-global frame sink slot.
#[cfg(test)]
pub(crate) static FRAME_SINK_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Outcome of `submit_renderer_frame`.
#[derive(Debug, PartialEq, Eq)]
pub enum Submit {
    /// Handed to the sender thread (or sent inline as a fallback).
    Queued,
    /// No active stream — a benign post-stop race, dropped.
    NoSink,
    /// Shed: the queue was full, or a delta arrived while waiting for a
    /// keyframe after an earlier shed.
    Shed,
}

/// Hand one renderer-encoded frame to the active sink's sender thread.
/// `build` produces the wire bytes (it copies out of the JS buffer) and
/// is only called when the frame is actually going to be queued. Never
/// blocks: a full queue sheds the frame, drops later deltas until a
/// keyframe is queued, and asks the renderer encoder for that keyframe
/// via the existing `keyframe_requested` event (StreamCapture.forceKeyframe).
pub fn submit_renderer_frame(
    codec: u8,
    keyframe: bool,
    build: impl FnOnce() -> Vec<u8>,
) -> Submit {
    let Some(sink) = frame_sink_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    else {
        return Submit::NoSink;
    };

    let mut guard = sink.state.lock().unwrap_or_else(|e| e.into_inner());
    let state = &mut *guard;
    if matches!(state.queue, SendQueue::Unstarted) {
        state.queue = match spawn_send_thread(sink.sender.clone()) {
            Some(tx) => SendQueue::Running(tx),
            None => SendQueue::InlineFallback,
        };
    }

    let SendQueue::Running(tx) = &state.queue else {
        drop(guard);
        sink.sender.send_frame(codec, keyframe, &build());
        return Submit::Queued;
    };

    if state.shed.awaiting_keyframe && !keyframe {
        maybe_request_keyframe(&mut state.shed);
        return Submit::Shed;
    }
    match tx.try_send(QueuedFrame {
        codec,
        keyframe,
        data: build(),
    }) {
        Ok(()) => {
            if keyframe {
                state.shed.awaiting_keyframe = false;
            }
            Submit::Queued
        }
        Err(TrySendError::Full(_)) => {
            if !state.shed.awaiting_keyframe {
                log::warn!("[video-send] send queue full — shedding until the next keyframe");
                state.shed.awaiting_keyframe = true;
                state.shed.last_keyframe_request = None;
            }
            maybe_request_keyframe(&mut state.shed);
            Submit::Shed
        }
        Err(TrySendError::Disconnected(f)) => {
            // Sender thread gone (it only exits on a panic while the sink
            // is live) — keep the stream going inline.
            drop(guard);
            sink.sender.send_frame(f.codec, f.keyframe, &f.data);
            Submit::Queued
        }
    }
}

fn maybe_request_keyframe(shed: &mut ShedState) {
    let now = Instant::now();
    if shed
        .last_keyframe_request
        .is_some_and(|t| now.duration_since(t) < KEYFRAME_RETRY)
    {
        return;
    }
    shed.last_keyframe_request = Some(now);
    // Same event a watcher's PLI raises; useVoiceEvents routes it to
    // StreamCapture.forceKeyframe() on this (renderer-encode) path.
    crate::events::emit_keyframe_requested();
}

#[cfg(test)]
#[path = "video_send_tests.rs"]
mod send_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::media_socket::MediaSocket;
    use super::super::video_packet::UdpVideoPacket;
    use std::net::UdpSocket;

    fn sender() -> Arc<VideoSender> {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(sock.local_addr().unwrap()).unwrap();
        Arc::new(VideoSender::new(Arc::new(MediaSocket::plain(sock, "me")), "me".into(), None))
    }

    #[test]
    fn pace_plan_covers_high_fps_keyframes_and_slow_streams() {
        // Unknown fps or tiny 1–2 packet frames: sent at once.
        assert_eq!(pace_plan(200, 0), None);
        assert_eq!(pace_plan(PACE_BURST, 16_666), None);
        assert_eq!(pace_plan(PACE_BURST, 200_000), None);

        // Previously unpaced 8-datagram (~10 KB) P-frame at 60 fps is now
        // smoothly paced in 2-packet bursts across 80% of the frame interval.
        let p60_small = pace_plan(8, 16_666).expect("60 fps 8-packet frame is paced");
        assert_eq!(p60_small.burst, PACE_BURST);
        assert_eq!(p60_small.budget, Duration::from_micros(13_332));
        assert_eq!(p60_small.gap, Duration::from_micros(13_332 / 4));

        // 60 fps (16_666 us) 60-datagram frame (~72 KB): widens burst slightly
        // to stay >= PACE_MIN_GAP_US across the 80% budget (13_332 us).
        let p60_med = pace_plan(60, 16_666).expect("60 fps medium frame is paced");
        assert!(p60_med.burst >= PACE_BURST && p60_med.burst <= 4);
        assert!(p60_med.gap >= Duration::from_micros(PACE_MIN_GAP_US));
        assert!(p60_med.budget <= Duration::from_micros(13_332));

        // 60 fps (16_666 us) 180-datagram keyframe (~220 KB):
        // - Healthy link (`tight = false`): fits inside 85% of ONE frame (zero hitch).
        let p60_kf_clean = pace_plan_for(180, 16_666, true, false).expect("60 fps clean keyframe");
        assert!(p60_kf_clean.burst > PACE_BURST && p60_kf_clean.burst <= 8);
        assert!(p60_kf_clean.gap >= Duration::from_micros(PACE_MIN_GAP_US));
        assert!(p60_kf_clean.budget <= Duration::from_micros(14_166));
        // - Tight/bloated link (`tight = true`): spreads across ~2 frames (~33 ms)
        //   with smaller bursts to protect game ping.
        let p60_kf_tight = pace_plan_for(180, 16_666, true, true).expect("60 fps tight keyframe");
        assert!(p60_kf_tight.burst < p60_kf_clean.burst);
        assert!(p60_kf_tight.budget >= Duration::from_millis(30));
        assert!(p60_kf_tight.budget <= Duration::from_micros(TIGHT_KEYFRAME_MAX_US));

        // 120 fps (8_333 us) 350-datagram giant keyframe: healthy fits inside
        // 85% of 8.33 ms; tight spreads across ~20 ms.
        let p120 = pace_plan_for(350, 8_333, true, false).expect("120 fps keyframe is paced");
        assert!(p120.burst > PACE_BURST);
        assert!(p120.gap >= Duration::from_micros(PACE_MIN_GAP_US));
        assert!(p120.budget <= Duration::from_micros(7_083));
        let p120_tight = pace_plan_for(350, 8_333, true, true).expect("120 fps tight keyframe");
        assert!(p120_tight.burst < p120.burst);
        assert!(p120_tight.budget >= Duration::from_micros(TIGHT_KEYFRAME_MIN_US - 1_000));

        // 5 fps (200_000 us), 240 datagrams: 120 bursts of 2 over 80% (160 ms).
        let p5 = pace_plan(240, 200_000).expect("5 fps large frame is paced");
        assert_eq!(p5.burst, PACE_BURST);
        assert_eq!(p5.gap, Duration::from_micros(160_000 / 120));
        // Small 5 fps frame caps inter-burst gap at MAX_INTRA_FRAME_GAP_US (12 ms).
        let p5_small = pace_plan(6, 200_000).expect("5 fps small frame");
        assert_eq!(p5_small.gap, Duration::from_micros(MAX_INTRA_FRAME_GAP_US));
    }

    /// On the pacing's virtual clock (the 120 fps test's reason: a busy machine's oversleeps
    /// broke the wall-clock bound).
    #[test]
    fn high_fps_paced_keyframe_stays_bounded_within_frame_budget() {
        let s = sender();
        s.set_frame_rate(60);
        // 150 video chunks + 30 FEC packets = 180 datagrams (~220 KB IDR).
        let frame = vec![0x5Au8; UDP_MAX_PAYLOAD * 150];
        let clock = pace_clock::Virtual::start();
        let t0 = clock.now();
        let (ok, err) = s.send_frame_paced(4, true, &frame);
        let took = clock.now() - t0;
        let plan = pace_plan_for(180, 16_666, true, false).unwrap();
        let groups = 180usize.div_ceil(plan.burst) as u32;
        assert_eq!(took, plan.gap * (groups - 1), "groups-1 pauses");
        assert_eq!((ok, err), (180, 0));
        assert!(took >= Duration::from_millis(12), "expected smooth sub-frame pacing, took {took:?}");
        assert!(took < Duration::from_millis(16), "healthy keyframe stays inside 60 fps interval, took {took:?}");

        // Under uplink queuing delay (`tight_pacing`), the same keyframe spreads
        // across ~2 frames (~33 ms) to avoid slamming the router queue.
        s.set_tight_pacing(true);
        let t1 = clock.now();
        let (ok2, err2) = s.send_frame_paced(4, true, &frame);
        let took_tight = clock.now() - t1;
        assert_eq!((ok2, err2), (180, 0));
        assert!(took_tight >= Duration::from_millis(28), "tight keyframe must spread wider, took {took_tight:?}");
        assert!(took_tight <= Duration::from_millis(36), "tight keyframe stays bounded, took {took_tight:?}");
    }

    #[test]
    fn sender_fec_recovers_single_packet_loss_per_group_end_to_end() {
        use super::super::frame_crypto::{EpochKeys, KeyRing};
        use super::super::frame_pool::FramePool;
        use super::super::video_packet::{PACKET_TYPE_FEC, WIRE_DESCRIPTION_MAGIC};
        use super::super::video_recv::{Control, VideoRecvPath};
        use crate::events;

        const KEY: &str = "7777";
        events::testing::install_recording_sink();
        crate::media::watch_stream_add(KEY);
        events::set_stream_frame_sink(KEY, true);

        let keys = EpochKeys::derive(1, &[0x42; 32], &[KEY.to_string(), "viewer".to_string()]);
        let tx_ring = Arc::new(ArcSwap::from_pointee(KeyRing::empty(KEY).rotated(keys.clone())));
        let rx_ring = Arc::new(ArcSwap::from_pointee(KeyRing::empty("viewer").rotated(keys)));

        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let s = VideoSender::new(socket_to(&rx), KEY.into(), Some(tx_ring));

        let pool: &'static FramePool = Box::leak(Box::new(FramePool::new(8, 2 << 20)));
        let mut recv_path = VideoRecvPath::new(Some(rx_ring), Instant::now(), pool);
        let mut delivered = Vec::new();

        // Frame 0: 1440p AV1 keyframe with wire description + short tail
        // (13 chunks -> groups of 5, 5, 3 + 3 FEC packets = 16 datagrams).
        // Frame 1..6: multi-group P-frames of varying tail lengths.
        let desc = vec![0xAB; 24];
        let mut idr_body = WIRE_DESCRIPTION_MAGIC.to_vec();
        idr_body.extend_from_slice(&(desc.len() as u32).to_be_bytes());
        idr_body.extend_from_slice(&desc);
        let raw_idr: Vec<u8> = (0..14_537).map(|i| (i * 13 + 7) as u8).collect();
        idr_body.extend_from_slice(&raw_idr);

        let mut expected_payloads = vec![(true, Some(desc), raw_idr)];
        for f in 1..=6usize {
            let payload: Vec<u8> = (0..(2_500 + f * 1_913)).map(|i| (i ^ (f * 29)) as u8).collect();
            expected_payloads.push((false, None, payload));
        }

        let mut wire_frames = Vec::new();
        for (idx, (is_key, maybe_desc, payload)) in expected_payloads.iter().enumerate() {
            let send_bytes = if idx == 0 {
                assert!(maybe_desc.is_some());
                &idr_body
            } else {
                payload
            };
            let (ok, err) = s.send_frame(4, *is_key, send_bytes);
            assert_eq!(err, 0);
            let mut dgrams = Vec::new();
            for _ in 0..ok {
                let mut buf = vec![0u8; 2048];
                let n = rx.recv(&mut buf).expect("datagram on socket");
                buf.truncate(n);
                dgrams.push(buf);
            }
            wire_frames.push(dgrams);
        }

        // Drop 1 video packet inside EVERY FEC group of EVERY frame (including
        // the short tail packet of the last group) and feed the rest into VideoRecvPath.
        for (f_idx, dgrams) in wire_frames.iter().enumerate() {
            let mut group_video_indices: Vec<usize> = Vec::new();
            for (d_idx, d) in dgrams.iter().enumerate() {
                if d[0] == PACKET_TYPE_FEC {
                    let drop_pos = f_idx % group_video_indices.len();
                    let dropped_dgram_idx = group_video_indices[drop_pos];
                    for &keep_idx in &group_video_indices {
                        if keep_idx != dropped_dgram_idx {
                            assert_eq!(
                                recv_path.on_datagram(dgrams[keep_idx].as_slice(), &mut |sf| delivered.push(sf)),
                                Control::None
                            );
                        }
                    }
                    assert_eq!(
                        recv_path.on_datagram(d, &mut |sf| delivered.push(sf)),
                        Control::None
                    );
                    group_video_indices.clear();
                } else {
                    group_video_indices.push(d_idx);
                }
            }
            let (nacks, plis) = recv_path.receiver().check_missing();
            assert!(nacks.is_empty() && plis.is_empty(), "FEC must recover cleanly with 0 NACK/PLI");
        }

        assert_eq!(delivered.len(), expected_payloads.len(), "every frame recovered via FEC");
        for (got, (want_key, want_desc, want_data)) in delivered.iter().zip(&expected_payloads) {
            assert_eq!(got.keyframe, *want_key);
            assert_eq!(got.description.as_ref(), want_desc.as_ref());
            assert_eq!(&got.data[..], &want_data[..]);
        }
    }

    #[test]
    fn a_paced_frame_takes_about_four_fifths_of_its_interval() {
        let s = sender();
        s.set_frame_rate(5);
        let frame = vec![0u8; UDP_MAX_PAYLOAD * 250];
        let t0 = Instant::now();
        s.send_frame_paced(1, false, &frame);
        let took = t0.elapsed();
        // 80% of 200 ms = 160 ms spread smoothly across small 2-packet bursts.
        assert!(took >= Duration::from_millis(140), "took {took:?}");
        assert!(took < Duration::from_millis(230), "took {took:?}");
        // The unpaced path doesn't wait.
        let t0 = Instant::now();
        s.send_frame(1, false, &frame);
        assert!(t0.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn late_teardown_never_clears_a_newer_sink() {
        let _g = FRAME_SINK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = sender();
        let new = sender();
        set_frame_sink(old.clone());
        // The next stream installs its sender before the old engine's Drop runs.
        set_frame_sink(new.clone());
        assert!(!clear_frame_sink_if(&old), "old engine must not clear the live sink");
        assert!(Arc::ptr_eq(&active_sender().unwrap(), &new));
        // The owning engine clears its own sink.
        assert!(clear_frame_sink_if(&new));
        assert!(active_sender().is_none());
    }

    /// One member's ring for epoch 1 of a group whose exporter is `[ex; 32]`.
    fn ring(member: &str, ex: u8) -> super::super::frame_crypto::SharedKeyRing {
        use super::super::frame_crypto::{EpochKeys, KeyRing};
        let keys = EpochKeys::derive(1, &[ex; 32], &[member.to_string()]);
        Arc::new(ArcSwap::from_pointee(KeyRing::empty(member).rotated(keys)))
    }

    fn socket_to(rx: &UdpSocket) -> Arc<MediaSocket> {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(rx.local_addr().unwrap()).unwrap();
        Arc::new(MediaSocket::plain(sock, "7"))
    }

    fn recv_packet(rx: &UdpSocket) -> Option<UdpVideoPacket> {
        let mut buf = vec![0u8; 65536];
        let n = rx.recv(&mut buf).ok()?;
        UdpVideoPacket::from_bytes(&buf[..n])
    }

    /// Review B7: a stream carried into another voice channel seals with the
    /// new channel's group and goes out on its socket. Before, the socket
    /// moved but the ring stayed: frames went to the new channel sealed
    /// under the old group's last epoch, black for the new watchers and
    /// readable by the channel left behind.
    #[test]
    fn retarget_moves_socket_and_keys_together() {
        use super::super::frame_crypto::{open_video_frame, PACKET_TYPE_VIDEO_SEALED};
        let old_rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let new_rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        for rx in [&old_rx, &new_rx] {
            rx.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        }
        let (old_ring, new_ring) = (ring("7", 1), ring("7", 2));
        let s = VideoSender::new(socket_to(&old_rx), "7".into(), Some(old_ring.clone()));

        s.send_frame(1, true, b"before");
        let p = recv_packet(&old_rx).expect("first frame on the old socket");
        assert_eq!(p.packet_type, PACKET_TYPE_VIDEO_SEALED);
        assert_eq!(
            open_video_frame(&old_ring.load(), "7", p.frame_id, true, 1, p.payload_data()).unwrap(),
            b"before"
        );

        s.retarget(socket_to(&new_rx), Some(new_ring.clone()));
        s.send_frame(1, false, b"after");
        let p = recv_packet(&new_rx).expect("frame after the move on the new socket");
        assert_eq!({ p.frame_id }, 1, "the frame counter carries on across the move");
        let sealed = p.payload_data();
        assert_eq!(open_video_frame(&new_ring.load(), "7", 1, false, 1, sealed).unwrap(), b"after");
        assert!(
            open_video_frame(&old_ring.load(), "7", 1, false, 1, sealed).is_none(),
            "the old channel's keys must not open frames sent to the new one"
        );
        old_rx.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        assert!(recv_packet(&old_rx).is_none(), "nothing more goes to the old socket");
    }

    /// A shed asks the renderer encoder for a keyframe (`keyframe_requested`),
    /// at most once per KEYFRAME_RETRY while it waits for one.
    #[test]
    fn shedding_asks_for_a_keyframe_once_per_retry() {
        use crate::events::{testing, CoreEvent};
        testing::install_recording_sink();
        let _ = testing::take_own_events();
        let asked = || {
            testing::take_own_events()
                .iter()
                .filter(|e| matches!(e, CoreEvent::KeyframeRequested))
                .count()
        };
        let mut shed = ShedState { awaiting_keyframe: true, ..Default::default() };
        maybe_request_keyframe(&mut shed);
        maybe_request_keyframe(&mut shed);
        assert_eq!(asked(), 1);
        // The retry window passed: ask again.
        shed.last_keyframe_request = Instant::now().checked_sub(KEYFRAME_RETRY);
        maybe_request_keyframe(&mut shed);
        assert_eq!(asked(), 1);
    }

    #[test]
    fn renderer_frames_go_out_on_the_sender_thread() {
        let _g = FRAME_SINK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(rx.local_addr().unwrap()).unwrap();
        let s = Arc::new(VideoSender::new(
            Arc::new(MediaSocket::plain(sock, "me")),
            "me".into(),
            None,
        ));
        set_frame_sink(s.clone());
        {
            let sink = frame_sink_slot().lock().unwrap().clone().unwrap();
            let guard = sink.state.lock().unwrap();
            assert!(
                matches!(guard.queue, SendQueue::Unstarted),
                "set_frame_sink must not spawn decibell-video-send before submit_renderer_frame"
            );
        }
        assert_eq!(submit_renderer_frame(1, true, || vec![7u8; 100]), Submit::Queued);
        {
            let sink = frame_sink_slot().lock().unwrap().clone().unwrap();
            let guard = sink.state.lock().unwrap();
            assert!(
                matches!(guard.queue, SendQueue::Running(_)),
                "first submit_renderer_frame spawns decibell-video-send lazily"
            );
        }
        let mut buf = vec![0u8; 65536];
        let n = rx.recv(&mut buf).expect("frame never left the sender thread");
        assert!(n > 0);
        assert_eq!(buf[0], PACKET_TYPE_VIDEO);
        assert!(clear_frame_sink_if(&s));
        // A post-stop frame is a benign no-op and is never even built.
        assert_eq!(
            submit_renderer_frame(1, false, || panic!("built a frame with no sink")),
            Submit::NoSink
        );
    }

    #[test]
    fn the_picture_gets_five_sixths_of_the_chosen_total() {
        for (total, want) in [
            (1_000, 833),
            (3_000, 2_500),
            (6_000, 5_000),
            (10_000, 8_333),
            (12_000, 10_000),
            (20_000, 16_666),
            (30_000, 25_000),
        ] {
            assert_eq!(picture_bitrate_kbps(total), want, "total={total}");
        }
        assert_eq!(picture_bitrate_kbps(1), 1);
        for total in 1..=200_000 {
            let picture = picture_bitrate_kbps(total);
            assert!(
                (1..=total).contains(&picture),
                "total={total} gave picture={picture}"
            );
        }
    }

    #[test]
    fn bitrate_controller_backs_off_on_sustained_loss_and_recovers_fast() {
        let mut ctrl = BitrateController::new(9_166);
        assert_eq!(ctrl.current_kbps(), 9_166);
        assert_eq!(ctrl.min_kbps(), 1_145);
        assert!(!ctrl.is_congested());

        // Establish 4 clean seconds so `last_stable_kbps` locks at 9_166.
        for _ in 0..4 {
            assert_eq!(ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 }), None);
        }

        // Viewer joins / isolated PLIs with 0 loss must NOT cut bitrate (even 3 in 2 s).
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 2 }), None);
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 1 }), None);
        assert_eq!(ctrl.current_kbps(), 9_166);

        // Calm/static screen with tiny absolute loss (2 lost packets out of 40 = 5%) must NOT cut.
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 40, nack_packets: 2, plis: 0 }), None);
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 20, nack_packets: 3, plis: 0 }), None);
        assert_eq!(ctrl.current_kbps(), 9_166);

        // Single transient 1 s moderate-loss blip (5% with 10 NACKs) holds instead of cutting.
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 10, plis: 0 }), None);
        assert_eq!(ctrl.current_kbps(), 9_166);
        // Clean next tick resets moderate streak.
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 }), None);

        // Sustained moderate loss (2 consecutive ticks of 5%): cuts 15%, then holds 1 tick.
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 10, plis: 0 }), None);
        let cut1 = ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 10, plis: 0 }).unwrap();
        assert_eq!(cut1, 7_791);
        // Mild dip above 70% of ceiling does NOT halve the NACK resend budget.
        assert!(!ctrl.is_congested());
        // Hold tick drains in-flight packets.
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 10, plis: 0 }), None);

        // Severe loss (15%, >=8 NACKs) or corroborated PLI storm cuts 25% immediately and flags congestion.
        let cut2 = ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 30, plis: 0 }).unwrap();
        assert_eq!(cut2, 5_843);
        assert!(ctrl.is_congested());
        let cut3 = ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 2, plis: 3 }).unwrap();
        assert!(cut3 < cut2);

        // Fast two-phase recovery back to known-good 9_166 kbps: waits 2 clean ticks,
        // then grows every 1 s (+15% below 85% of last_stable, +10% above) — full recovery <= 8 s.
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 }), None);
        let probe1 = ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 }).unwrap();
        assert!(probe1 > cut3);
        assert!(!ctrl.is_congested());
        let mut ticks = 2;
        while ctrl.current_kbps() < 9_166 && ticks < 10 {
            ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 });
            ticks += 1;
        }
        assert_eq!(ctrl.current_kbps(), 9_166, "must recover back to ceiling quickly (took {ticks}s)");
        assert!(ticks <= 8, "fast recovery should finish within 8 s, took {ticks}s");

        // Repeated severe loss clamps at the proportional floor (1_145 kbps), never zero.
        for _ in 0..20 {
            ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 50, plis: 0 });
        }
        assert_eq!(ctrl.current_kbps(), 1_145);
    }

    #[test]
    fn adaptive_fec_disables_on_clean_link_and_rearms_on_first_loss() {
        // 11,000 kbps total → 9,166 kbps base picture bitrate.
        let mut ctrl = BitrateController::new(9_166);
        assert!(ctrl.delta_fec_active());
        assert_eq!(ctrl.effective_picture_kbps(), 9_166);

        // 4 clean active ticks: still armed.
        for _ in 0..4 {
            ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 });
            assert!(ctrl.delta_fec_active());
        }
        // 5th clean tick: delta FEC turns off and picture bitrate boosts to ~97% of 11 Mbps.
        ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 });
        assert!(!ctrl.delta_fec_active());
        let boosted = ctrl.effective_picture_kbps();
        assert!(boosted > 10_500 && boosted <= 11_000, "unexpected boosted kbps: {boosted}");

        // A single lost packet immediately re-arms delta FEC and drops target back to 5/6.
        ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 1, plis: 0 });
        assert!(ctrl.delta_fec_active());
        assert_eq!(ctrl.effective_picture_kbps(), 9_166);
    }

    #[test]
    fn sender_adaptive_fec_skips_delta_parity_but_protects_keyframes() {
        use super::super::video_packet::PACKET_TYPE_FEC;
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_nonblocking(true).unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        let sock = Arc::new(MediaSocket::plain(tx, "s"));
        let sender = VideoSender::new(sock, "s".into(), None);
        let payload = vec![0xABu8; UDP_MAX_PAYLOAD * 6];

        sender.set_delta_fec(false);
        // Delta frame: 6 video chunks, 0 FEC packets.
        sender.send_frame(1, false, &payload);
        let mut buf = [0u8; 2048];
        let mut fec_count = 0;
        let mut pkt_count = 0;
        while let Ok(n) = rx.recv(&mut buf) {
            pkt_count += 1;
            if buf[0] == PACKET_TYPE_FEC { fec_count += 1; }
            assert!(n > 0);
        }
        assert_eq!((pkt_count, fec_count), (6, 0));

        // Keyframe: ALWAYS keeps FEC (6 video chunks + 2 FEC packets).
        sender.send_frame(1, true, &payload);
        fec_count = 0;
        pkt_count = 0;
        while let Ok(_) = rx.recv(&mut buf) {
            pkt_count += 1;
            if buf[0] == PACKET_TYPE_FEC { fec_count += 1; }
        }
        assert_eq!((pkt_count, fec_count), (8, 2));

        // A NACK immediately re-arms delta FEC on the sender.
        sender.resend(0, std::iter::once(0));
        assert!(sender.delta_fec_enabled());
    }

    #[test]
    fn bitrate_controller_hold_zone_does_not_wipe_recovery_progress() {
        let mut ctrl = BitrateController::new(8_000);
        // Severe cut down to 6_000.
        assert_eq!(
            ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 30, plis: 0 }),
            Some(6_000)
        );
        // 2 clean ticks -> starts climbing.
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 }), None);
        let p1 = ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 }).unwrap();
        assert!(p1 > 6_000);
        // One stray PLI (e.g. viewer re-sync) pauses 1 tick without wiping all progress.
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 1 }), None);
        // Very next clean tick resumes climbing immediately!
        let p2 = ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 }).unwrap();
        assert!(p2 > p1);
    }

    #[test]
    fn bitrate_controller_probes_cautiously_on_genuinely_constrained_link() {
        let mut ctrl = BitrateController::new(10_000);
        // Immediate repeated severe loss (link never stabilized at 10 Mbps): marks link_capped.
        let c1 = ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 30, plis: 0 }).unwrap();
        let c2 = ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 30, plis: 0 }).unwrap();
        assert!(c2 < c1);
        // Clean ticks: waits 2 ticks then probes cautiously every 2 s (not every 1 s).
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 }), None);
        let p1 = ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 }).unwrap();
        assert!(p1 > c2);
        assert_eq!(ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 }), None);
        let p2 = ctrl.on_window(LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 }).unwrap();
        assert!(p2 > p1);
    }

    #[test]
    fn non_nvenc_reopen_always_returns_to_full_ceiling() {
        // Small mid-range drift (<25%) does not churn the encoder.
        assert!(!BitrateController::should_reopen_encoder(7_500, 6_800, 9_000));
        // >=25% divergence reopens.
        assert!(BitrateController::should_reopen_encoder(6_000, 8_000, 9_000));
        assert!(BitrateController::should_reopen_encoder(8_500, 6_800, 9_000));
        // Returning to configured ceiling ALWAYS reopens even when <25% above open rate.
        assert!(BitrateController::should_reopen_encoder(8_333, 6_800, 8_333));
        assert!(!BitrateController::should_reopen_encoder(8_333, 8_333, 8_333));
    }

    #[test]
    fn sender_loss_window_counts_each_lost_packet_once_and_respects_join_grace() {
        let s = sender();
        s.set_total_bitrate(10_000);
        let clock = pace_clock::Virtual::start();
        let t0 = clock.start_instant();
        // Send a 5-chunk frame.
        s.send_frame(4, true, &vec![0x33u8; UDP_MAX_PAYLOAD * 5]);
        // First viewer NACKs [1, 2]; second viewer NACKs [1, 2] within RESEND_DEDUPE (deduped).
        assert_eq!(s.resend(0, [1u16, 2].into_iter()), (2, 0));
        clock.set(t0 + Duration::from_millis(10));
        assert_eq!(s.resend(0, [1u16, 2].into_iter()), (0, 2));
        // Retry #2 after RESEND_DEDUPE (50 ms later) resends the packets, but must NOT double-count
        // them into `window_nack_packets`!
        clock.set(t0 + Duration::from_millis(60));
        assert_eq!(s.resend(0, [1u16, 2].into_iter()), (2, 0));

        // Watcher join suppresses join PLIs during WATCHER_JOIN_PLI_GRACE.
        s.note_watcher_joined();
        s.note_pli();
        clock.set(t0 + Duration::from_millis(500));
        s.note_pli();
        // Once grace expires, a real PLI is counted.
        clock.set(t0 + Duration::from_millis(60) + WATCHER_JOIN_PLI_GRACE + Duration::from_millis(10));
        s.note_pli();

        let w = s.take_loss_window();
        assert_eq!(w, LossWindow { sent_packets: 5, nack_packets: 2, plis: 1 });
        // Draining resets counters to zero.
        assert_eq!(s.take_loss_window(), LossWindow::default());

        // Congested mode halves the resend budget rate.
        assert_eq!(resend_budget_bytes_per_sec(10_000, false), 125_000);
        assert_eq!(resend_budget_bytes_per_sec(10_000, true), 62_500);
    }

    #[test]
    fn optimal_stream_bitrate_scales_with_resolution_fps_codec_and_saver() {
        // 1080p60: H.264 = 11.0 Mbps, H.265 = 9.7 Mbps (-12%), AV1 = 8.8 Mbps (-20%).
        assert_eq!(optimal_stream_bitrate_kbps(1920, 1080, 60, 1, false), 11_000);
        assert_eq!(optimal_stream_bitrate_kbps(1920, 1080, 60, 3, false), 9_700);
        assert_eq!(optimal_stream_bitrate_kbps(1920, 1080, 60, 4, false), 8_800);

        // Source (0x0) estimates at 1440p: 30 fps H.264 = 11.0 Mbps, 5 fps Slides = 4.5 Mbps.
        assert_eq!(optimal_stream_bitrate_kbps(0, 0, 30, 1, false), 11_000);
        assert_eq!(optimal_stream_bitrate_kbps(0, 0, 5, 1, false), 4_500);

        // 4K 60 fps: 22.0 Mbps H.264, 17.6 Mbps AV1.
        assert_eq!(optimal_stream_bitrate_kbps(3840, 2160, 60, 1, false), 22_000);
        assert_eq!(optimal_stream_bitrate_kbps(3840, 2160, 60, 4, false), 17_600);

        // Data saver trims 720p30 down to 2.9 Mbps (H.264) / 2.3 Mbps (AV1).
        assert_eq!(optimal_stream_bitrate_kbps(1280, 720, 30, 1, true), 2_900);
        assert_eq!(optimal_stream_bitrate_kbps(1280, 720, 30, 4, true), 2_300);

        // Floor prevents degenerate tiny targets (e.g. 720p5 AV1 saver).
        assert_eq!(optimal_stream_bitrate_kbps(1280, 720, 5, 4, true), 1_000);

        // 4:4:4 HEVC gets +35% headroom (1440p30 HEVC 9.7 -> 13.1 Mbps; 4K30 14.1 -> 19.0 Mbps).
        assert_eq!(optimal_stream_bitrate_kbps_with_chroma(2560, 1440, 30, 3, false, true), 13_100);
        assert_eq!(optimal_stream_bitrate_kbps_with_chroma(3840, 2160, 30, 3, false, true), 19_000);
        // Never exceeds the 30 Mbps cap.
        assert!(optimal_stream_bitrate_kbps_with_chroma(3840, 2160, 120, 3, false, true) <= 30_000);
    }

    #[test]
    fn bitrate_controller_detects_bufferbloat_with_zero_loss_and_stays_clean_on_strong_links() {
        // 1) Strong link (baseline 18 ms, jitter 18–26 ms + single 55 ms blip):
        //    never cuts, never triggers tight pacing, and disables delta FEC for full quality.
        let mut strong = BitrateController::new(9_166);
        let active = LossWindow { sent_packets: 200, nack_packets: 0, plis: 0 };
        for rtt in [18, 20, 24, 19, 25, 55, 19, 21, 18, 22] {
            assert_eq!(strong.on_window_with_rtt(active, Some(rtt)), None, "strong link cut on rtt={rtt}");
        }
        assert_eq!(strong.current_kbps(), 9_166);
        assert!(!strong.is_delay_inflated());
        assert!(!strong.delta_fec_active(), "strong link still reclaims delta FEC overhead");

        // 2) Bloated residential uplink (0% packet loss, 0 watchers, RTT climbs
        //    20 ms -> 90 ms -> 100 ms): engages tight pacing, backs off bitrate,
        //    and holds below the delay knee instead of sawtoothing back into bloat.
        let mut bloated = BitrateController::new(9_166);
        assert_eq!(bloated.on_window_with_rtt(active, Some(20)), None); // anchor baseline
        assert_eq!(bloated.on_window_with_rtt(active, Some(90)), None); // tick 1 moderate delay
        assert!(bloated.is_delay_inflated(), "elevated delay must engage tight pacing");
        let cut1 = bloated
            .on_window_with_rtt(active, Some(95))
            .expect("sustained bufferbloat cuts bitrate even with 0% loss");
        assert!(cut1 < 9_166);
        // Sudden severe bloat spike (+140 ms) cuts 25% immediately.
        let cut2 = bloated
            .on_window_with_rtt(active, Some(165))
            .expect("severe bloat spike cuts immediately");
        assert!(cut2 < cut1);
        assert!(bloated.is_congested());

        // Once queue drains back near baseline (24 ms), controller clears delay
        // inflation and recovers cautiously without double-cutting during decay.
        for _ in 0..5 {
            bloated.on_window_with_rtt(active, Some(24));
        }
        assert!(!bloated.is_delay_inflated());
        let recovered = bloated.current_kbps();
        assert!(recovered > cut2, "recovers once RTT drains");

        // As soon as RTT rises by +25 ms into the hold zone (45 ms), probing pauses
        // instead of pushing back into 150 ms bufferbloat.
        let _ = bloated.on_window_with_rtt(active, Some(45));
        let before_hold = bloated.current_kbps();
        for _ in 0..4 {
            assert_eq!(bloated.on_window_with_rtt(active, Some(45)), None);
        }
        assert_eq!(bloated.current_kbps(), before_hold, "hold zone prevents sawtoothing into bloat");
        assert!(bloated.is_delay_inflated());

        // 3) Idle screen (< MIN_SENT_PACKETS) must NOT cut on external RTT spikes.
        let mut idle = BitrateController::new(9_166);
        let quiet = LossWindow { sent_packets: 5, nack_packets: 0, plis: 0 };
        for rtt in [20, 150, 180, 200] {
            assert_eq!(idle.on_window_with_rtt(quiet, Some(rtt)), None);
        }
        assert_eq!(idle.current_kbps(), 9_166);

        // 4) Rolling min_rtt adapts to a permanent +25 ms ISP route change without cutting.
        let mut rerouted = BitrateController::new(9_166);
        assert_eq!(rerouted.on_window_with_rtt(active, Some(20)), None);
        for _ in 0..(BitrateController::MIN_RTT_WINDOW_TICKS * 2 + 2) {
            assert_eq!(rerouted.on_window_with_rtt(active, Some(45)), None);
        }
        assert_eq!(rerouted.current_kbps(), 9_166);
        assert!(!rerouted.is_delay_inflated(), "rolling baseline adapted to new 45 ms route");
    }

    #[test]
    fn sender_rtt_window_averages_samples_and_resets_on_retarget() {
        let s = sender();
        assert_eq!(s.take_rtt_window_ms(), None);
        s.note_rtt_ms(20);
        s.note_rtt_ms(40);
        s.note_rtt_ms(30);
        assert_eq!(s.take_rtt_window_ms(), Some(30));
        assert_eq!(s.take_rtt_window_ms(), None);

        s.note_rtt_ms(120);
        s.set_tight_pacing(true);
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(sock.local_addr().unwrap()).unwrap();
        s.retarget(Arc::new(MediaSocket::plain(sock, "me")), None);
        assert_eq!(s.take_rtt_window_ms(), None);
        assert!(!s.tight_pacing.load(Ordering::Relaxed));
    }

    #[test]
    fn frame_pacer_delivers_off_thread_with_zero_steady_allocs_and_clean_drop() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        let s = Arc::new(VideoSender::new(Arc::new(MediaSocket::plain(tx, "me")), "me".into(), None));
        // Unpaced (fps unset) so the test verifies async delivery + buffer recycling fast.
        let mut pacer = FramePacer::start(s);

        let payload = vec![0x42u8; 3_000];
        // Warm up the recycled buffer pool.
        for i in 0..8 {
            assert_eq!(pacer.submit(1, i == 0, &payload), PacerSubmit::Queued);
            std::thread::sleep(Duration::from_millis(5));
        }

        // Steady-state submits on the encoder thread allocate zero heap blocks.
        let before = crate::test_alloc::allocations_on_this_thread();
        for _ in 0..10 {
            assert_eq!(pacer.submit(1, false, &payload), PacerSubmit::Queued);
            std::thread::sleep(Duration::from_millis(3));
        }
        let allocs = crate::test_alloc::allocations_on_this_thread() - before;
        assert_eq!(allocs, 0, "steady FramePacer submits allocated {allocs} times");

        // Drain socket to confirm packets actually arrived from `decibell-video-pacer`.
        let mut got = 0usize;
        let mut buf = [0u8; 2048];
        rx.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while got < 18 * 3 && Instant::now() < deadline {
            match rx.recv(&mut buf) {
                Ok(n) if n > 0 => got += 1,
                _ => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        assert!(got >= 18 * 3, "expected at least 54 video chunks, got {got}");

        // Drop joins `decibell-video-pacer` promptly.
        let t0 = Instant::now();
        drop(pacer);
        assert!(t0.elapsed() < Duration::from_millis(500));
    }
}
