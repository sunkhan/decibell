use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::frame_pool::{self, FrameBuf, FramePool};
use super::video_packet::{
    FecFragment, UdpFecPacket, UdpVideoPacket, VideoFragment, FEC_GROUP_SIZE, NACK_MAX_ENTRIES,
    SENDER_ID_SIZE, UDP_MAX_PAYLOAD,
};

/// The receiver's clock: the machine's, and in this crate's tests one a test can
/// set on its own thread, so a test of the NACK and hold timing reads the rules
/// and not how busy the machine was. The product's build has only the machine's.
mod clock {
    use std::time::Instant;

    #[cfg(not(test))]
    #[inline]
    pub(super) fn now() -> Instant {
        Instant::now()
    }

    #[cfg(test)]
    thread_local! {
        static NOW: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    }

    #[cfg(test)]
    pub(super) fn now() -> Instant {
        NOW.with(|n| n.get()).unwrap_or_else(Instant::now)
    }

    /// This thread's time is `t` from here on (None: the machine's again).
    #[cfg(test)]
    pub(super) fn set(t: Option<Instant>) {
        NOW.with(|n| n.set(t));
    }
}

/// Wire-safety caps. `total_packets` comes straight off an untrusted
/// datagram and sizes the reassembly buffer (`total_packets *
/// UDP_MAX_PAYLOAD`); unbounded, a single crafted packet allocates ~75 MB.
/// A 4K IDR is well under 2048 fragments, so anything larger is malformed.
/// `MAX_FRAMES_IN_PROGRESS` bounds concurrent partial frames per sender so
/// a peer spraying distinct frame_ids can't grow memory without bound.
const MAX_PACKETS_PER_FRAME: u16 = 2048;
const MAX_FRAMES_IN_PROGRESS: usize = 64;

/// Concurrent streamer bound. Real sessions have a handful of streams at
/// most; anything past this evicts the least-recently-active sender.
const MAX_SENDERS: usize = 8;

/// One lifetime for incomplete assemblies, shared by every cleanup path.
/// (There used to be two — 150ms inside check_missing and 500ms in
/// cleanup_stale — which made the effective NACK window depend on which
/// ran first.) It runs from the frame's latest fragment, not its first: a
/// big frame of a slow stream is paced over ~100 ms by the sender and can
/// take longer than this on a slow link while its fragments keep coming.
/// MAX_FRAME_AGE bounds an assembly however it trickles in.
const STALE_FRAME_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_FRAME_AGE: Duration = Duration::from_secs(2);

/// How long a completed-but-out-of-order frame may wait for its
/// predecessor before the gap is declared lost:
/// - `DELIVERY_HOLD` (25 ms) when resends can't close the gap: a frame of it
///   was lost whole (nothing to NACK), a delta lost too many fragments to
///   repair cleanly, or its NACK retries ran out (covers slight UDP
///   reordering and in-group XOR parity).
/// - `NACK_HOLD` (100 ms floor, scaled up to `NACK_HOLD_MAX` = 360 ms from
///   measured per-sender NACK RTT) while every frame between the delivery cursor
///   and the held frame is in reassembly with a live NACK.
const DELIVERY_HOLD: Duration = Duration::from_millis(25);
const NACK_HOLD: Duration = Duration::from_millis(100);
const NACK_HOLD_MAX: Duration = Duration::from_millis(360);
/// Base spacing between NACK retries for the same missing fragment (scaled up
/// to `nack_rtt + NACK_RETRY_MARGIN` for high-RTT streamers so retry #2 never
/// fires before retry #1 has crossed the network).
const NACK_RETRY: Duration = Duration::from_millis(50);
const NACK_RETRY_MARGIN: Duration = Duration::from_millis(25);
const NACK_HOLD_MARGIN: Duration = Duration::from_millis(40);
/// Valid bounds for a single NACK-to-resend RTT sample (below 10 ms is likely
/// an in-flight reordered original; above 500 ms exceeds sender `HISTORY_WINDOW`).
const MIN_RTT_SAMPLE: Duration = Duration::from_millis(10);
const MAX_RTT_SAMPLE: Duration = Duration::from_millis(500);
const MAX_NACK_PROBES: usize = 64;
/// Short reorder grace before NACKing a hole once a later frame proves the
/// frame was sent (8 ms: stays inside one 120 fps frame interval so 120 fps
/// tail repair still fires on the first maintenance pass).
const REORDER_GRACE: Duration = Duration::from_millis(8);
/// Slightly wider reorder grace for intra-frame holes while no later frame has
/// arrived yet: prevents 6–12 ms Wi-Fi/broadband jitter from firing spurious
/// NACKs and gives delayed FEC parity packets room to repair the hole first.
const INTRA_FRAME_REORDER_GRACE: Duration = Duration::from_millis(12);
/// Maximum missing indices requested for one frame in a single maintenance
/// pass: matched to `VideoSender`'s per-NACK resend cap so the sender never
/// silently drops requested indices whose retry counters were already spent.
const MAX_NACK_PER_PASS: usize = super::video_pipeline::MAX_RESENDS_PER_NACK;
const _: () = assert!(MAX_NACK_PER_PASS <= NACK_MAX_ENTRIES);
/// Maximum unrecoverable missing fragments in a delta frame worth repairing
/// via NACK; above this a burst drop is cheaper and faster to recover via
/// `DELIVERY_HOLD` + PLI than by flooding the relay with resends.
const MAX_DELTA_NACK_MISSING: usize = MAX_NACK_PER_PASS;
/// How long a frame must have been quiet before the fragments above the
/// newest one received count as lost when no later frame has arrived to
/// prove they were sent. Longer than the widest pause the sender's pacing
/// leaves inside one frame (`video_pipeline::MAX_PACE_GAP`, 50 ms at 5 fps):
/// at 40 ms a viewer NACKed the second burst of a 5 fps frame before it was
/// sent.
const TAIL_QUIET: Duration = Duration::from_millis(65);
const _: () = assert!(TAIL_QUIET.as_millis() >= super::video_pipeline::MAX_PACE_GAP.as_millis() + 15);
/// How far ahead a frame id may be and still prove that an earlier frame was
/// sent in full (`SenderState::later_frame_seen`): about half a second at
/// 120 fps, far below a restarted stream's distance from its old ids.
const LATER_FRAME_SPAN: u32 = 64;
const MAX_PENDING_DELIVERY: usize = 64;

/// A keyframe behind the delivery cursor by less than this is a late
/// retransmit (drop); by this much or more it's a stream restart with
/// frame ids re-zeroed (accept). ~8s of frames at 60fps. A restart is also
/// any keyframe 0 (every stream starts there) and any keyframe that ends a
/// silence of RESTART_SILENCE: a stream stopped and started again quickly
/// is otherwise "behind" by however long it ran, which at 5 fps is 100 s of
/// frames before the threshold catches it.
const RESTART_THRESHOLD: u32 = 512;
const RESTART_SILENCE: Duration = Duration::from_secs(1);

/// FEC bookkeeping cap: one group per FEC_GROUP_SIZE fragments, plus one.
/// Without this a peer could push unlimited FEC packets into one frame's
/// `fec_groups` Vec.
const MAX_FEC_GROUPS: usize = (MAX_PACKETS_PER_FRAME as usize / FEC_GROUP_SIZE as usize) + 1;

/// Senders with no packets for this long are forgotten entirely.
const SENDER_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// A fragment of the keyframe a sender's chain last started from, arriving
/// again within this long and this many frames of it, is that keyframe's
/// (its late original after FEC rebuilt it, or a network duplicate), not a
/// restarted stream's keyframe 0: no stream restarts that fast.
const RECENT_KEYFRAME_WINDOW: Duration = Duration::from_millis(250);
const RECENT_KEYFRAME_FRAMES: u32 = 32;

/// Parity packets kept per sender for frames none of whose fragments has
/// arrived yet (a reordering put the parity first). Each holds a payload
/// (1.2 KB); the oldest goes when a new one needs the room, so garbage can't
/// grow it.
const MAX_EARLY_FEC: usize = 4;

/// Finished assemblies' bookkeeping (slot sizes, FEC groups) kept for the
/// next frames, so a steady stream doesn't allocate it per frame. A FEC
/// store that grew past `MAX_SPARE_FEC_GROUPS` (1.2 KB a group) is freed
/// instead of kept.
const MAX_SPARE_SCRATCH: usize = 8;
const MAX_SPARE_FEC_GROUPS: usize = 32;

/// A reassembled video frame ready for decoding.
#[derive(Debug, Clone)]
pub struct ReassembledFrame {
    pub frame_id: u32,
    /// The frame's bytes, in the buffer it was reassembled in (from the
    /// frame pool when that is on, `frame_pool.rs`).
    pub data: FrameBuf,
    pub is_keyframe: bool,
    /// The streamer's media key, shared by all their frames (no per-frame
    /// allocation).
    pub streamer_id: Arc<str>,
    /// Codec byte from the per-packet UdpVideoPacket.codec field
    /// (taken from the first packet of the frame). Drives WebCodecs
    /// decoder configuration on the viewer side.
    pub codec: u8,
    /// Decoder configuration record (avcC / hvcC / av1C). Set on the
    /// receive thread for HEVC/AV1 keyframes — those carry the
    /// description in-band as a length-prefixed prefix on the wire and
    /// are stripped before this struct reaches consumers. None on
    /// non-keyframes and on H.264, where the receiver builds the
    /// description by parsing inline SPS/PPS NALs.
    pub description: Option<Vec<u8>>,
    /// The streamer's chain broke since the last frame delivered (a gap
    /// declared lost, a frame that did not open): this frame starts again
    /// after a loss. It is a keyframe (nothing else is delivered after a
    /// loss); the flag tells the decoder side that what it had is gone.
    pub discontinuity: bool,
}

/// A batch of retransmit requests for one frame of one streamer.
#[derive(Debug)]
pub struct NackRequest {
    pub target: String,
    pub frame_id: u32,
    pub missing: Vec<u16>,
}

/// Stored FEC group data for recovery.
struct FecGroup {
    group_start: u16,
    group_count: u16,
    payload_size_xor: u16,
    payload: [u8; UDP_MAX_PAYLOAD],
    /// Set once this group has reconstructed its missing packet, so a
    /// duplicate FEC packet can't recover twice.
    used: bool,
}

/// A parity packet that came before any fragment of its frame.
struct EarlyFec {
    frame_id: u32,
    at: Instant,
    group: FecGroup,
}

/// An assembly's bookkeeping vectors, recycled between frames.
#[derive(Default)]
struct AssemblyScratch {
    sizes: Vec<Option<u16>>,
    fec_groups: Vec<FecGroup>,
}

/// Tracks in-progress frame assembly.
///
/// Hot-path layout: one contiguous buffer with a fixed slot per packet
/// index, plus a per-slot size table. One buffer per *frame*, taken from
/// the frame pool (a fresh one when the pool is off); every fragment is
/// copied once, into its slot. Senders fill every fragment but the last,
/// so the slots already sit where the frame's bytes go and compaction
/// moves nothing.
struct FrameAssembly {
    total_packets: u16,
    /// Slot i occupies buf[i*UDP_MAX_PAYLOAD ..][..sizes[i]].
    buf: FrameBuf,
    /// Per-slot payload size; None = not received yet.
    sizes: Vec<Option<u16>>,
    received_count: u16,
    is_keyframe: bool,
    created_at: Instant,
    /// When the latest fragment arrived, and the highest index received:
    /// fragments go out in index order, so anything above it may still be
    /// on its way.
    last_packet_at: Instant,
    highest_index: u16,
    /// The sender had been silent for RESTART_SILENCE when this frame began.
    after_silence: bool,
    /// Codec byte from the first packet of the frame. Plan B: drives
    /// WebCodecs decoder configuration on the viewer side.
    codec: u8,
    fec_groups: Vec<FecGroup>,
}

impl FrameAssembly {
    fn new(
        total_packets: u16,
        is_keyframe: bool,
        codec: u8,
        after_silence: bool,
        buf: FrameBuf,
        scratch: AssemblyScratch,
    ) -> Self {
        let AssemblyScratch { mut sizes, mut fec_groups } = scratch;
        sizes.clear();
        sizes.resize(total_packets as usize, None);
        fec_groups.clear();
        let now = clock::now();
        FrameAssembly {
            total_packets,
            buf,
            sizes,
            received_count: 0,
            is_keyframe,
            created_at: now,
            last_packet_at: now,
            highest_index: 0,
            after_silence,
            codec,
            fec_groups,
        }
    }

    /// Store a fragment. Out-of-range indices and oversized payloads
    /// are dropped (wire safety); duplicates (NACK retransmits)
    /// overwrite their slot without double-counting. Returns true when
    /// this fragment filled a previously missing slot.
    fn insert(&mut self, index: u16, payload: &[u8]) -> bool {
        if index >= self.total_packets || payload.len() > UDP_MAX_PAYLOAD {
            return false;
        }
        let start = index as usize * UDP_MAX_PAYLOAD;
        self.buf[start..start + payload.len()].copy_from_slice(payload);
        self.last_packet_at = clock::now();
        self.highest_index = self.highest_index.max(index);
        if self.sizes[index as usize]
            .replace(payload.len() as u16)
            .is_none()
        {
            self.received_count += 1;
            true
        } else {
            false
        }
    }

    fn is_complete(&self) -> bool {
        self.received_count == self.total_packets
    }

    /// Add a FEC group, bounded and deduplicated by group_start (NACK-era
    /// retransmit duplicates would otherwise pile up). A group whose
    /// fragments have all arrived can never recover anything, so its
    /// payload isn't stored (a lossless stream copies no FEC payloads).
    fn add_fec_group(&mut self, fec: &FecFragment<'_>) {
        self.add_fec_parts(fec.group_start, fec.group_count, fec.payload_size_xor, fec.payload);
    }

    fn add_fec_parts(
        &mut self,
        group_start: u16,
        group_count: u16,
        payload_size_xor: u16,
        payload: &[u8; UDP_MAX_PAYLOAD],
    ) {
        let group_end = group_start
            .saturating_add(group_count)
            .min(self.total_packets);
        if (group_start..group_end).all(|i| self.sizes[i as usize].is_some()) {
            return;
        }
        if self.fec_groups.len() >= MAX_FEC_GROUPS {
            return;
        }
        if self
            .fec_groups
            .iter()
            .any(|g| g.group_start == group_start)
        {
            return;
        }
        self.fec_groups.push(FecGroup {
            group_start,
            group_count,
            payload_size_xor,
            payload: *payload,
            used: false,
        });
    }

    /// Try FEC recovery. Each group can independently recover one missing
    /// packet, so a frame missing one packet in each of two groups is
    /// still recoverable (the old per-frame `fec_recovered` flag allowed
    /// only one recovery total). Loops until a full pass makes no
    /// progress. Returns true if the frame is now complete.
    fn try_fec_recovery(&mut self) -> bool {
        if self.fec_groups.is_empty() || self.is_complete() {
            return self.is_complete();
        }

        loop {
            let mut progressed = false;
            for gi in 0..self.fec_groups.len() {
                if self.fec_groups[gi].used {
                    continue;
                }
                // saturating_add: group_start/group_count are untrusted u16s;
                // a crafted FEC packet could overflow the sum (release wraps,
                // debug panics) and corrupt the recovery window.
                let group_start = self.fec_groups[gi].group_start;
                let group_end = group_start
                    .saturating_add(self.fec_groups[gi].group_count)
                    .min(self.total_packets);

                // Count missing packets in this FEC group
                let mut missing_count = 0u16;
                let mut missing_idx = 0u16;
                for i in group_start..group_end {
                    if self.sizes[i as usize].is_none() {
                        missing_count += 1;
                        missing_idx = i;
                    }
                }

                // Can only recover if exactly 1 packet is missing in the group
                if missing_count != 1 {
                    continue;
                }

                // Reconstruct in the missing fragment's own slot: the FEC
                // payload XOR every received packet in the group (received
                // packets are variable-length, but FEC was computed with
                // zero-padding to UDP_MAX_PAYLOAD). The slot is unused until
                // its size is set, so a size that fails validation below
                // leaves nothing behind.
                let dst = missing_idx as usize * UDP_MAX_PAYLOAD;
                self.buf[dst..dst + UDP_MAX_PAYLOAD].copy_from_slice(&self.fec_groups[gi].payload);
                let mut recovered_size = self.fec_groups[gi].payload_size_xor;

                for i in group_start..group_end {
                    if i == missing_idx {
                        continue;
                    }
                    if let Some(size) = self.sizes[i as usize] {
                        xor_slot(&mut self.buf, dst, i as usize * UDP_MAX_PAYLOAD, size as usize);
                        recovered_size ^= size;
                    }
                }

                // Validate recovered size
                if recovered_size as usize <= UDP_MAX_PAYLOAD {
                    self.sizes[missing_idx as usize] = Some(recovered_size);
                    self.received_count += 1;
                    self.fec_groups[gi].used = true;
                    progressed = true;
                    log::debug!(
                        "[video-recv] FEC recovered packet {} (frame has {}/{} now)",
                        missing_idx,
                        self.received_count,
                        self.total_packets
                    );
                    if self.is_complete() {
                        return true;
                    }
                }
            }
            if !progressed {
                return false;
            }
        }
    }

    /// Compact the slot buffer into contiguous frame data, in packet
    /// order, reusing the buffer itself (copy_within is a memmove and
    /// every destination offset is <= its source offset), and hand back
    /// the bookkeeping for the next frame.
    fn into_parts(self) -> (FrameBuf, AssemblyScratch) {
        let FrameAssembly { total_packets, mut buf, sizes, fec_groups, .. } = self;
        let mut write = 0usize;
        for (i, size) in sizes.iter().enumerate().take(total_packets as usize) {
            let size = match size {
                Some(s) => *s as usize,
                None => continue,
            };
            let start = i * UDP_MAX_PAYLOAD;
            if start != write {
                buf.copy_within(start..start + size, write);
            }
            write += size;
        }
        buf.truncate(write);
        (buf, AssemblyScratch { sizes, fec_groups })
    }

    /// The bookkeeping of an assembly that is being dropped (its buffer
    /// goes back to the pool with it).
    fn take_scratch(&mut self) -> AssemblyScratch {
        AssemblyScratch {
            sizes: std::mem::take(&mut self.sizes),
            fec_groups: std::mem::take(&mut self.fec_groups),
        }
    }
}

/// `buf[dst..][..len] ^= buf[src..][..len]` for two distinct slots.
fn xor_slot(buf: &mut [u8], dst: usize, src: usize, len: usize) {
    let (to, from) = if src < dst {
        let (lo, hi) = buf.split_at_mut(dst);
        (&mut hi[..len], &lo[src..src + len])
    } else {
        let (lo, hi) = buf.split_at_mut(src);
        (&mut lo[dst..dst + len], &hi[..len])
    };
    for (d, s) in to.iter_mut().zip(from) {
        *d ^= s;
    }
}

/// Keep a finished assembly's bookkeeping for the next frame (bounded).
fn spare_put(spare: &mut Vec<AssemblyScratch>, mut scratch: AssemblyScratch) {
    if spare.len() >= MAX_SPARE_SCRATCH {
        return;
    }
    if scratch.fec_groups.capacity() > MAX_SPARE_FEC_GROUPS {
        scratch.fec_groups = Vec::new();
    }
    spare.push(scratch);
}

/// Wrap-aware "a strictly before b" for u32 frame ids.
fn seq_before(a: u32, b: u32) -> bool {
    a != b && b.wrapping_sub(a) < 0x8000_0000
}

/// Last fragment index in the FEC group containing `index`, clamped to the
/// frame's last fragment (`min(i / 5 * 5 + 4, total - 1)`).
#[inline]
fn group_end_for(index: u16, total_packets: u16) -> u16 {
    let g = FEC_GROUP_SIZE;
    let end = (index / g).saturating_mul(g).saturating_add(g - 1);
    end.min(total_packets.saturating_sub(1))
}

/// Whether a missing fragment at `index` in `assembly` is past the reorder
/// window and eligible to be NACKed right now.
#[inline]
fn is_hole_nackable(
    assembly: &FrameAssembly,
    index: u16,
    now: Instant,
    reorder_grace: Duration,
    nack_timeout: Duration,
    later_frame_seen: bool,
) -> bool {
    let quiet_for = now.saturating_duration_since(assembly.last_packet_at);
    if (later_frame_seen && quiet_for >= reorder_grace) || quiet_for > nack_timeout {
        return true;
    }
    let group_end = group_end_for(index, assembly.total_packets);
    if assembly.highest_index <= group_end {
        return false;
    }
    let intra_grace = if reorder_grace.is_zero() {
        Duration::ZERO
    } else {
        reorder_grace.max(INTRA_FRAME_REORDER_GRACE)
    };
    // Past this group's end: wait `intra_grace` after the frame's last
    // packet, or (for large paced frames still actively arriving) once at
    // least one full FEC group has landed past `group_end` and the frame is
    // older than `intra_grace`.
    quiet_for >= intra_grace
        || (assembly.highest_index > group_end.saturating_add(FEC_GROUP_SIZE)
            && now.saturating_duration_since(assembly.created_at) >= intra_grace)
}

/// Whether `assembly` currently has at least one missing fragment eligible
/// to be NACKed right now: a hole in a group whose parity was already sent,
/// or any hole once the whole frame is known to have been sent (`tail_sent`:
/// a later frame has arrived) or has gone quiet.
fn assembly_has_nackable_missing(
    assembly: &FrameAssembly,
    now: Instant,
    nack_timeout: Duration,
    tail_sent: bool,
) -> bool {
    let total = assembly.total_packets;
    if total == 0 {
        return false;
    }
    let stalled =
        tail_sent || now.saturating_duration_since(assembly.last_packet_at) > nack_timeout;
    for i in 0..total {
        if !stalled && assembly.highest_index <= group_end_for(i, total) {
            break;
        }
        if assembly.sizes[i as usize].is_none() {
            return true;
        }
    }
    false
}

/// The sender id as a string (up to the first NUL).
fn sender_id_str(id: &[u8; SENDER_ID_SIZE]) -> Arc<str> {
    let end = id.iter().position(|&b| b == 0).unwrap_or(SENDER_ID_SIZE);
    Arc::from(String::from_utf8_lossy(&id[..end]).as_ref())
}

/// Per-streamer receive state. Everything is keyed per sender because
/// each streamer numbers its frames independently from 0 — a shared
/// frame_id keyspace made two concurrent streams reassemble into each
/// other's buffers and pointed NACK/PLI at whichever streamer's packet
/// happened to arrive last.
struct SenderState {
    /// The streamer's media id (their uid in decimal, stamped by the relay).
    id: Arc<str>,
    frames_in_progress: HashMap<u32, FrameAssembly>,
    /// Completed frames waiting for their predecessor (in flight via
    /// NACK/FEC) so delivery stays in frame_id order. Only ever holds
    /// deltas — keyframes deliver immediately and reset the chain.
    pending_delivery: BTreeMap<u32, (Instant, ReassembledFrame)>,
    /// The frame_id the next in-order delta must have. None = waiting
    /// for a keyframe (initial state, and after a gap was declared
    /// lost); deltas are undecodable in that state and are dropped.
    next_delivery: Option<u32>,
    nack_tracking: HashMap<(u32, u16), (Instant, u32)>, // (frame_id, pkt_idx) -> (last_nack_time, retry_count)
    /// First-NACK send timestamps kept briefly (up to `MAX_RTT_SAMPLE`, even if
    /// the frame expires before a cold-start high-RTT resend returns) so the
    /// receiver learns each streamer's actual viewer↔streamer RTT.
    nack_probes: HashMap<(u32, u16), Instant>,
    /// Smoothed NACK-to-resend RTT observed for this streamer.
    nack_rtt: Option<Duration>,
    /// True once any keyframe has been delivered — drives the PLI
    /// cadence (aggressive until first picture, relaxed after).
    has_keyframe: bool,
    last_pli: Option<Instant>,
    /// Number of consecutive PLIs emitted without a complete keyframe restoring
    /// the chain; backs off warm PLI cadence (1x -> 2x -> 4x) under sustained
    /// congestion so giant IDRs don't amplify an uplink overload.
    consecutive_plis: u32,
    last_activity: Instant,
    /// Sticky PLI request raised by delivery-order give-ups; consumed
    /// by check_missing.
    want_pli: bool,
    /// The chain was abandoned since the last frame delivered: the next
    /// one delivered carries `discontinuity`.
    lost_since_delivery: bool,
    /// The keyframe the chain last started from, and when.
    last_keyframe: Option<(u32, Instant)>,
    /// Parity that arrived before any fragment of its frame (D-11), for
    /// that frame's assembly; at most MAX_EARLY_FEC, allocated on first use.
    early_fec: Vec<EarlyFec>,
}

impl SenderState {
    fn new(id: Arc<str>, now: Instant) -> Self {
        SenderState {
            id,
            frames_in_progress: HashMap::new(),
            pending_delivery: BTreeMap::new(),
            next_delivery: None,
            nack_tracking: HashMap::new(),
            nack_probes: HashMap::new(),
            nack_rtt: None,
            has_keyframe: false,
            last_pli: None,
            consecutive_plis: 0,
            last_activity: now,
            want_pli: false,
            lost_since_delivery: false,
            last_keyframe: None,
            early_fec: Vec::new(),
        }
    }

    fn record_nack_probe(
        nack_probes: &mut HashMap<(u32, u16), Instant>,
        frame_id: u32,
        idx: u16,
        now: Instant,
    ) {
        if nack_probes.len() >= MAX_NACK_PROBES {
            nack_probes
                .retain(|_, sent_at| now.saturating_duration_since(*sent_at) <= MAX_RTT_SAMPLE);
            if nack_probes.len() >= MAX_NACK_PROBES {
                if let Some(&oldest) = nack_probes
                    .iter()
                    .min_by_key(|(_, &t)| t)
                    .map(|(k, _)| k)
                {
                    nack_probes.remove(&oldest);
                }
            }
        }
        nack_probes.entry((frame_id, idx)).or_insert(now);
    }

    fn record_nack_probe_arrival(&mut self, frame_id: u32, idx: u16, now: Instant) {
        if self.nack_probes.is_empty() {
            return;
        }
        let Some(sent_at) = self.nack_probes.remove(&(frame_id, idx)) else {
            return;
        };
        let sample = now.saturating_duration_since(sent_at);
        if sample < MIN_RTT_SAMPLE || sample > MAX_RTT_SAMPLE {
            return;
        }
        self.nack_rtt = Some(match self.nack_rtt {
            None => sample,
            Some(prev) => {
                // Fast-rise (1/2) on higher RTT so high-ping streamers adapt
                // immediately; gentler decay (1/4) so occasional reordered
                // packets don't pull the hold below real RTT.
                let prev_us = prev.as_micros() as u64;
                let s_us = sample.as_micros() as u64;
                let next_us = if s_us >= prev_us {
                    (prev_us + s_us) / 2
                } else {
                    (prev_us * 3 + s_us) / 4
                };
                Duration::from_micros(next_us)
            }
        });
    }

    /// Effective per-streamer NACK retry spacing: `base` (50 ms) for low-ping
    /// streamers, scaled up to `nack_rtt + 25 ms` (capped at `NACK_HOLD_MAX / 2`)
    /// so retry #2 waits for retry #1's round trip on high-RTT links.
    fn effective_nack_retry(&self, base: Duration) -> Duration {
        match self.nack_rtt {
            Some(rtt) => base.max(rtt + NACK_RETRY_MARGIN).min(NACK_HOLD_MAX / 2),
            None => base,
        }
    }

    /// Effective per-streamer NACK hold: `NACK_HOLD` (100 ms) for low-ping
    /// streamers, scaled up to `2 * nack_rtt + 40 ms` (clamped to `360 ms`,
    /// comfortably within `VideoSender`'s 500 ms history window) so high-RTT
    /// streamers complete NACK repair instead of breaking the chain for a PLI.
    fn effective_nack_hold(&self) -> Duration {
        match self.nack_rtt {
            Some(rtt) => (rtt * 2 + NACK_HOLD_MARGIN).clamp(NACK_HOLD, NACK_HOLD_MAX),
            None => NACK_HOLD,
        }
    }

    /// A fragment of keyframe `fid` that can never be delivered: behind the
    /// cursor and not a restarted stream (what `accept_completed` would drop
    /// once it completed), or the keyframe the chain just started from
    /// arriving again. Assembling it would only hold a buffer, NACK the rest
    /// of a frame already delivered and, once stale, ask for keyframes
    /// nobody needs (audit 2, D-10).
    fn keyframe_is_obsolete(&self, fid: u32, next: u32, after_silence: bool, now: Instant) -> bool {
        Self::is_keyframe_obsolete_at(self.last_keyframe, fid, next, after_silence, now)
    }

    fn is_keyframe_obsolete_at(
        last_keyframe: Option<(u32, Instant)>,
        fid: u32,
        next: u32,
        after_silence: bool,
        now: Instant,
    ) -> bool {
        if !seq_before(fid, next) {
            return false;
        }
        let behind = next.wrapping_sub(fid);
        let restarted = fid == 0 || after_silence || behind >= RESTART_THRESHOLD;
        if !restarted {
            return true;
        }
        !after_silence
            && behind <= RECENT_KEYFRAME_FRAMES
            && last_keyframe
                .is_some_and(|(k, at)| k == fid && now.duration_since(at) < RECENT_KEYFRAME_WINDOW)
    }

    /// Whether a recovery keyframe is currently in reassembly and still making
    /// progress (either still arriving or waiting on live NACK retries). While
    /// true, incoming deltas should not pile duplicate PLIs on top of it.
    fn has_active_recovery_keyframe(
        &self,
        now: Instant,
        nack_retry: Duration,
        max_nack_retries: u32,
    ) -> bool {
        self.frames_in_progress.iter().any(|(&fid, asm)| {
            if !asm.is_keyframe {
                return false;
            }
            let exhausted = self
                .nack_tracking
                .iter()
                .any(|(&(nfid, idx), &(last_at, count))| {
                    nfid == fid
                        && asm.sizes.get(idx as usize).copied().flatten().is_none()
                        && count >= max_nack_retries
                        && now.saturating_duration_since(last_at) >= nack_retry
                });
            !exhausted
        })
    }

    /// Keep a parity packet that came before any fragment of its frame
    /// (D-11). Parity for a frame the cursor has passed is late, not early.
    fn keep_early_fec(&mut self, fec: &FecFragment<'_>, now: Instant) {
        if self.next_delivery.is_some_and(|next| seq_before(fec.frame_id, next)) {
            return;
        }
        if self
            .early_fec
            .iter()
            .any(|e| e.frame_id == fec.frame_id && e.group.group_start == fec.group_start)
        {
            return;
        }
        let group = FecGroup {
            group_start: fec.group_start,
            group_count: fec.group_count,
            payload_size_xor: fec.payload_size_xor,
            payload: *fec.payload,
            used: false,
        };
        let entry = EarlyFec { frame_id: fec.frame_id, at: now, group };
        if self.early_fec.len() < MAX_EARLY_FEC {
            if self.early_fec.capacity() == 0 {
                self.early_fec.reserve_exact(MAX_EARLY_FEC);
            }
            self.early_fec.push(entry);
        } else if let Some(oldest) = self.early_fec.iter_mut().min_by_key(|e| e.at) {
            *oldest = entry;
        }
    }

    /// Route a completed frame through the ordered-delivery gate, pushing
    /// every frame that is now deliverable onto `out`, in order. Out-of-
    /// order completions (NACK/FEC finishing an older frame after a
    /// newer one) used to be handed to the decoder as-is, which fed it
    /// deltas with missing references — corruption until the next PLI.
    fn accept_completed(
        &mut self,
        frame: ReassembledFrame,
        now: Instant,
        after_silence: bool,
        out: &mut Vec<ReassembledFrame>,
    ) {
        let fid = frame.frame_id;
        if frame.is_keyframe {
            // A keyframe *slightly* behind the cursor is a late NACK
            // retransmit of one we already moved past — delivering it
            // would rewind the chain. A keyframe *far* behind, keyframe 0,
            // or one after a silence is a stream restart (ids reset to 0)
            // and must be accepted (see RESTART_THRESHOLD).
            if let Some(next) = self.next_delivery {
                let behind = next.wrapping_sub(fid);
                let restarted = fid == 0 || after_silence;
                if behind > 0 && behind < RESTART_THRESHOLD && !restarted {
                    return;
                }
            }
            // A keyframe is always decodable and resets the chain.
            // Anything pending from before it is superseded.
            self.pending_delivery.retain(|&k, _| seq_before(fid, k));
            self.next_delivery = Some(fid.wrapping_add(1));
            self.has_keyframe = true;
            self.want_pli = false;
            self.consecutive_plis = 0;
            self.last_keyframe = Some((fid, now));
            let mut frame = frame;
            frame.discontinuity = std::mem::take(&mut self.lost_since_delivery);
            out.push(frame);
            self.flush_pending(out);
            return;
        }
        match self.next_delivery {
            // No keyframe yet (or the chain was abandoned after a lost
            // gap, and the first PLI or its recovery IDR may itself have
            // been dropped): a delta has nothing to predict from, so keep
            // requesting a keyframe (throttled in check_missing) unless a
            // recovery keyframe is already assembling in `frames_in_progress`.
            None => {
                if !self.frames_in_progress.values().any(|a| a.is_keyframe) {
                    self.want_pli = true;
                }
            }
            Some(next) => {
                if fid == next {
                    self.next_delivery = Some(fid.wrapping_add(1));
                    out.push(frame);
                    self.flush_pending(out);
                } else if seq_before(fid, next) {
                    // Late duplicate / already-superseded frame.
                } else {
                    // Gap before this frame — hold briefly; the missing
                    // frame is usually a NACK round-trip away.
                    if self.pending_delivery.len() < MAX_PENDING_DELIVERY {
                        self.pending_delivery.insert(fid, (now, frame));
                    }
                }
            }
        }
    }

    fn flush_pending(&mut self, out: &mut Vec<ReassembledFrame>) {
        while let Some(next) = self.next_delivery {
            match self.pending_delivery.remove(&next) {
                Some((_, f)) => {
                    self.next_delivery = Some(next.wrapping_add(1));
                    out.push(f);
                }
                None => break,
            }
        }
    }

    /// Prune incomplete assemblies strictly older than `before` that can
    /// never be delivered: all deltas behind `before`, and any obsolete
    /// keyframe behind `before` (including an older incomplete keyframe 0
    /// superseded by a newer completed keyframe). Leaving them around holds
    /// pooled buffers and fires dead NACKs / late spurious PLIs after recovery.
    fn prune_obsolete_assemblies(
        &mut self,
        before: u32,
        now: Instant,
        completed_keyframe: Option<(u32, Instant)>,
        spare: &mut Vec<AssemblyScratch>,
    ) {
        let last_keyframe = self.last_keyframe;
        self.frames_in_progress.retain(|&fid, asm| {
            if !seq_before(fid, before) {
                return true;
            }
            let obsolete = if !asm.is_keyframe {
                true
            } else {
                let superseded_by_kf = completed_keyframe.is_some_and(|(kf_id, kf_created)| {
                    seq_before(fid, kf_id)
                        && kf_id.wrapping_sub(fid) < RESTART_THRESHOLD
                        && asm.created_at <= kf_created
                });
                superseded_by_kf
                    || Self::is_keyframe_obsolete_at(
                        last_keyframe,
                        fid,
                        before,
                        asm.after_silence,
                        now,
                    )
            };
            if obsolete {
                spare_put(spare, asm.take_scratch());
                false
            } else {
                true
            }
        });
        let frames = &self.frames_in_progress;
        self.nack_tracking
            .retain(|&(fid, _), _| frames.contains_key(&fid));
    }

    /// Whether a fragment of a frame after `fid` has arrived. One sender
    /// sends its frames whole and in order, so that proves every fragment of
    /// `fid` (and its parity) was sent: what is still missing is lost or
    /// reordered, never "not sent yet". Looks only at what is in reassembly
    /// or held, so it costs nothing per packet.
    fn later_frame_seen(&self, fid: u32) -> bool {
        let later = |k: &u32| {
            let ahead = k.wrapping_sub(fid);
            ahead != 0 && ahead <= LATER_FRAME_SPAN
        };
        self.pending_delivery.keys().any(later) || self.frames_in_progress.keys().any(later)
    }

    /// Whether the gap before the held frame `first_held` can still be closed
    /// by resends: **every** frame in `[next_delivery, first_held)` is in
    /// reassembly with a live NACK (an attempt whose retries have not all
    /// expired, or a hole that this maintenance pass is about to NACK). A
    /// frame of the gap with no fragment at all has nothing to NACK, and one
    /// whose NACKs ran out won't come: either way the chain can't resume
    /// without a keyframe, so waiting for the others' resends would only
    /// delay the request for it.
    fn predecessor_has_live_nack(
        &self,
        first_held: u32,
        now: Instant,
        nack_timeout: Duration,
        nack_retry: Duration,
        max_nack_retries: u32,
    ) -> bool {
        let Some(next) = self.next_delivery else {
            return false;
        };
        let gap = first_held.wrapping_sub(next);
        if gap == 0 || gap > MAX_PENDING_DELIVERY as u32 {
            return false;
        }
        (0..gap).all(|d| {
            let fid = next.wrapping_add(d);
            let Some(asm) = self.frames_in_progress.get(&fid) else {
                return false;
            };
            // A delta frame missing more than `MAX_DELTA_NACK_MISSING`
            // fragments won't be NACKed: don't hold the successor for
            // `NACK_HOLD` waiting on resends that will never be asked for.
            if !asm.is_keyframe
                && (asm.total_packets.saturating_sub(asm.received_count) as usize)
                    > MAX_DELTA_NACK_MISSING
            {
                return false;
            }
            let mut any_tracked = false;
            for (&(nfid, idx), &(last_at, count)) in &self.nack_tracking {
                if nfid != fid {
                    continue;
                }
                if asm.sizes.get(idx as usize).copied().flatten().is_some() {
                    continue;
                }
                any_tracked = true;
                if count >= max_nack_retries
                    && now.saturating_duration_since(last_at) >= nack_retry
                {
                    return false;
                }
            }
            // The held frame is a later frame: all of `fid` was sent.
            any_tracked || assembly_has_nackable_missing(asm, now, nack_timeout, true)
        })
    }

    /// Give up on delivery gaps older than their hold (`NACK_HOLD` while a
    /// predecessor in reassembly has a live NACK, else `DELIVERY_HOLD`). Once
    /// the gap frame is declared lost every held delta after it is
    /// undecodable, so the whole pending set is dropped and the chain re-arms
    /// on the next keyframe (via want_pli → PLI → IDR).
    fn expire_pending(
        &mut self,
        now: Instant,
        nack_timeout: Duration,
        nack_retry: Duration,
        nack_hold: Duration,
        max_nack_retries: u32,
        spare: &mut Vec<AssemblyScratch>,
    ) {
        let first_expired = self
            .pending_delivery
            .iter()
            .next()
            .and_then(|(&fid, (held_at, _))| {
                let held_for = now.saturating_duration_since(*held_at);
                let hold = if held_for <= nack_hold
                    && self.predecessor_has_live_nack(
                        fid,
                        now,
                        nack_timeout,
                        nack_retry,
                        max_nack_retries,
                    ) {
                    nack_hold
                } else {
                    DELIVERY_HOLD
                };
                (held_for > hold).then_some((fid, hold))
            });
        if let Some((first_held_fid, hold)) = first_expired {
            log::debug!(
                "[video-recv] '{}': gap before frame {} not recovered in {:?} — dropping {} held frames, requesting keyframe",
                self.id,
                first_held_fid,
                hold,
                self.pending_delivery.len(),
            );
            self.prune_obsolete_assemblies(first_held_fid, now, None, spare);
            self.pending_delivery.clear();
            self.next_delivery = None;
            self.want_pli = true;
            self.lost_since_delivery = true;
        }
    }

    /// A delivered frame turned out to be unusable (its sealed bytes did not
    /// open: an epoch this viewer doesn't hold yet, or one whose grace ran
    /// out): it is lost like a frame that never arrived. Every delta after
    /// it predicts from it, so the chain waits for a keyframe (nothing but a
    /// keyframe is delivered until one) and one is asked for now, through
    /// check_missing and its throttle.
    fn frame_lost(&mut self, spare: &mut Vec<AssemblyScratch>) {
        // Deltas held or in reassembly can no longer be delivered: let their
        // buffers go now.
        self.pending_delivery.clear();
        self.frames_in_progress.retain(|_, asm| {
            if asm.is_keyframe {
                true
            } else {
                spare_put(spare, asm.take_scratch());
                false
            }
        });
        let frames = &self.frames_in_progress;
        self.nack_tracking.retain(|&(fid, _), _| frames.contains_key(&fid));
        self.next_delivery = None;
        self.want_pli = true;
        self.lost_since_delivery = true;
    }
}

/// Jitter buffer and frame reassembly for incoming video packets,
/// keyed per streamer.
pub struct VideoReceiver {
    senders: HashMap<[u8; SENDER_ID_SIZE], SenderState>,
    /// Where reassembly buffers come from (the process-wide frame pool,
    /// which is off unless the host enabled it).
    pool: &'static FramePool,
    /// Bookkeeping of finished assemblies, reused by the next ones.
    spare: Vec<AssemblyScratch>,
    nack_timeout: Duration,
    nack_retry: Duration,
    reorder_grace: Duration,
    /// STALE_FRAME_TIMEOUT and MAX_FRAME_AGE (fields so tests can shorten them).
    stale_timeout: Duration,
    max_frame_age: Duration,
    max_nack_retries: u32,
    /// Minimum spacing between PLIs to one sender, by keyframe state.
    pli_interval_cold: Duration,
    pli_interval_warm: Duration,
}

impl Default for VideoReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoReceiver {
    pub fn new() -> Self {
        Self::with_pool(frame_pool::global())
    }

    /// A receiver taking its reassembly buffers from `pool`.
    pub fn with_pool(pool: &'static FramePool) -> Self {
        VideoReceiver {
            senders: HashMap::new(),
            pool,
            spare: Vec::with_capacity(MAX_SPARE_SCRATCH),
            nack_timeout: TAIL_QUIET,
            nack_retry: NACK_RETRY,
            reorder_grace: REORDER_GRACE,
            stale_timeout: STALE_FRAME_TIMEOUT,
            max_frame_age: MAX_FRAME_AGE,
            max_nack_retries: 2,
            // Cold: slightly above the community relay's 250 ms per-streamer
            // PLI rate limit for fast join. Warm: 600 ms so a large recovery
            // IDR over real internet RTT has room to arrive and NACK-repair
            // without triggering a back-to-back IDR congestion spiral.
            pli_interval_cold: Duration::from_millis(280),
            pli_interval_warm: Duration::from_millis(600),
        }
    }

    fn sender_entry<'a>(
        senders: &'a mut HashMap<[u8; SENDER_ID_SIZE], SenderState>,
        id: &[u8; SENDER_ID_SIZE],
        now: Instant,
    ) -> &'a mut SenderState {
        if !senders.contains_key(id) && senders.len() >= MAX_SENDERS {
            // Evict the least-recently-active sender.
            if let Some(&stale) = senders
                .iter()
                .min_by_key(|(_, s)| s.last_activity)
                .map(|(k, _)| k)
            {
                senders.remove(&stale);
            }
        }
        senders
            .entry(*id)
            .or_insert_with(|| SenderState::new(sender_id_str(id), now))
    }

    /// Process an incoming video packet. Returns every frame that became
    /// deliverable, in decode order (usually empty or one).
    pub fn process_packet(&mut self, pkt: &UdpVideoPacket) -> Vec<ReassembledFrame> {
        let mut out = Vec::new();
        self.process_fragment(&pkt.fragment(), &mut out);
        out
    }

    /// Process one video fragment read in place off the socket, pushing
    /// every frame that became deliverable onto `out`, in decode order
    /// (usually none or one). The receive loop's path: with a reused `out`
    /// and the frame pool on, a steady stream allocates nothing here.
    pub fn process_fragment(&mut self, frag: &VideoFragment<'_>, out: &mut Vec<ReassembledFrame>) {
        let frame_id = frag.frame_id;
        let packet_index = frag.packet_index;
        let total_packets = frag.total_packets;
        let is_keyframe = frag.is_keyframe;
        let pkt_codec = frag.codec;

        // Wire safety: a frame with zero packets or an index outside
        // its own declared range is malformed.
        if total_packets == 0 || packet_index >= total_packets {
            return;
        }

        // Wire safety: cap the declared fragment count so a single crafted
        // packet can't force a huge (~75 MB) reassembly-buffer allocation.
        if total_packets > MAX_PACKETS_PER_FRAME {
            return;
        }

        let now = clock::now();
        let pool = self.pool;
        let spare = &mut self.spare;
        let sender = Self::sender_entry(&mut self.senders, frag.sender_id, now);
        let after_silence = now.duration_since(sender.last_activity) >= RESTART_SILENCE;
        sender.last_activity = now;
        // Measure NACK-to-resend RTT before discarding late/obsolete fragments so
        // a cold-start high-RTT streamer still teaches its RTT on the first drop.
        sender.record_nack_probe_arrival(frame_id, packet_index, now);

        // Skip fragments for frames the delivery cursor has already
        // passed — late NACK retransmits for delivered frames would
        // otherwise rebuild a whole assembly that can never deliver.
        if let Some(next) = sender.next_delivery {
            if !is_keyframe && seq_before(frame_id, next) {
                return;
            }
            // The same for a keyframe that completed already (D-10).
            if is_keyframe && sender.keyframe_is_obsolete(frame_id, next, after_silence, now) {
                return;
            }
        }
        // Skip late duplicates / resends of a frame that is already complete
        // and held waiting for its predecessor (a11: no ghost assemblies).
        if sender.pending_delivery.contains_key(&frame_id) {
            return;
        }

        // Bound concurrent partial frames: evict the oldest so a peer
        // spraying distinct frame_ids can't grow memory without bound.
        if !sender.frames_in_progress.contains_key(&frame_id)
            && sender.frames_in_progress.len() >= MAX_FRAMES_IN_PROGRESS
        {
            let oldest = sender
                .frames_in_progress
                .iter()
                .min_by_key(|(_, a)| a.created_at)
                .map(|(&id, _)| id);
            if let Some(oldest) = oldest {
                if let Some(mut evicted) = sender.frames_in_progress.remove(&oldest) {
                    spare_put(spare, evicted.take_scratch());
                }
                sender.nack_tracking.retain(|&(fid, _), _| fid != oldest);
            }
        }

        // The frame's size is known from its fragment count: its buffer is
        // taken once, here, and every fragment is copied straight into it.
        let created = !sender.frames_in_progress.contains_key(&frame_id);
        let frame = sender.frames_in_progress.entry(frame_id).or_insert_with(|| {
            FrameAssembly::new(
                total_packets,
                is_keyframe,
                pkt_codec,
                after_silence,
                pool.take(total_packets as usize * UDP_MAX_PAYLOAD),
                spare.pop().unwrap_or_default(),
            )
        });
        if created && !sender.early_fec.is_empty() {
            // Parity that came ahead of every fragment of this frame (D-11).
            sender.early_fec.retain(|e| {
                if e.frame_id != frame_id {
                    return true;
                }
                let g = &e.group;
                frame.add_fec_parts(g.group_start, g.group_count, g.payload_size_xor, &g.payload);
                false
            });
        }

        if frame.insert(packet_index, frag.payload) {
            let was_nacked = sender
                .nack_tracking
                .remove(&(frame_id, packet_index))
                .is_some();
            #[cfg(feature = "media-impair")]
            if was_nacked {
                super::impair::note_nack_filled();
            }
            #[cfg(not(feature = "media-impair"))]
            let _ = was_nacked;
        }

        // Check if frame is complete (directly or after FEC recovery)
        let complete = frame.is_complete() || frame.try_fec_recovery();

        if complete {
            Self::complete(sender, spare, frame_id, now, out);
        }
    }

    /// Process an incoming FEC packet. Returns frames that became
    /// deliverable through recovery.
    pub fn process_fec_packet(&mut self, pkt: &UdpFecPacket) -> Vec<ReassembledFrame> {
        let mut out = Vec::new();
        self.process_fec(&pkt.fragment(), &mut out);
        out
    }

    /// Process one FEC packet read in place, pushing frames that became
    /// deliverable through recovery onto `out`.
    pub fn process_fec(&mut self, fec: &FecFragment<'_>, out: &mut Vec<ReassembledFrame>) {
        let now = clock::now();
        let spare = &mut self.spare;
        let Some(sender) = self.senders.get_mut(fec.sender_id) else {
            return;
        };
        sender.last_activity = now;
        // Skip late parity of a frame already complete and held in
        // `pending_delivery` (a11).
        if sender.pending_delivery.contains_key(&fec.frame_id) {
            return;
        }
        let Some(frame) = sender.frames_in_progress.get_mut(&fec.frame_id) else {
            // Ahead of every fragment of its frame: kept for it (D-11).
            sender.keep_early_fec(fec, now);
            return;
        };

        frame.add_fec_group(fec);

        if frame.try_fec_recovery() {
            Self::complete(sender, spare, fec.frame_id, now, out);
        }
    }

    /// `frame_id` of `sender` is complete: take it out of the assemblies and
    /// through the delivery gate.
    fn complete(
        sender: &mut SenderState,
        spare: &mut Vec<AssemblyScratch>,
        frame_id: u32,
        now: Instant,
        out: &mut Vec<ReassembledFrame>,
    ) {
        let Some(assembly) = sender.frames_in_progress.remove(&frame_id) else {
            return;
        };
        sender.nack_tracking.retain(|&(fid, _), _| fid != frame_id);
        let after_silence = assembly.after_silence;
        let created_at = assembly.created_at;
        let (is_keyframe, codec) = (assembly.is_keyframe, assembly.codec);
        let (data, scratch) = assembly.into_parts();
        spare_put(spare, scratch);
        let reassembled = ReassembledFrame {
            frame_id,
            is_keyframe,
            streamer_id: sender.id.clone(),
            codec,
            description: None,
            data,
            discontinuity: false,
        };
        sender.accept_completed(reassembled, now, after_silence, out);
        if let Some(next) = sender.next_delivery {
            let completed_kf =
                (is_keyframe && next == frame_id.wrapping_add(1)).then_some((frame_id, created_at));
            sender.prune_obsolete_assemblies(next, now, completed_kf, spare);
        }
    }

    /// Periodic maintenance: expire delivery holds, compute NACK
    /// retransmit requests, and decide which streamers need a PLI.
    /// Returns (nacks, pli_targets). PLI targets are already throttled
    /// per sender — send one UdpKeyframeRequest to each name returned.
    pub fn check_missing(&mut self) -> (Vec<NackRequest>, Vec<String>) {
        let now = clock::now();
        let mut nacks: Vec<NackRequest> = Vec::new();
        let mut plis: Vec<String> = Vec::new();
        let spare = &mut self.spare;

        for sender in self.senders.values_mut() {
            let sender_nack_retry = sender.effective_nack_retry(self.nack_retry);
            let sender_nack_hold = sender.effective_nack_hold();
            sender.expire_pending(
                now,
                self.nack_timeout,
                sender_nack_retry,
                sender_nack_hold,
                self.max_nack_retries,
                spare,
            );

            for (&frame_id, assembly) in &sender.frames_in_progress {
                // Only NACK what can still be delivered: a non-obsolete
                // keyframe, or a delta while the chain is live and not behind
                // the cursor.
                match sender.next_delivery {
                    Some(next) if !assembly.is_keyframe => {
                        if seq_before(frame_id, next) {
                            continue;
                        }
                    }
                    Some(next) => {
                        if sender.keyframe_is_obsolete(frame_id, next, assembly.after_silence, now)
                        {
                            continue;
                        }
                    }
                    None if !assembly.is_keyframe => continue,
                    None => {}
                }
                let later_frame_seen = sender.later_frame_seen(frame_id);
                let quiet_for = now.saturating_duration_since(assembly.last_packet_at);
                let tail_ready = (later_frame_seen && quiet_for >= self.reorder_grace)
                    || quiet_for > self.nack_timeout;
                let total = assembly.total_packets;

                let mut nackable_missing = 0usize;
                for i in 0..total {
                    if !is_hole_nackable(
                        assembly,
                        i,
                        now,
                        self.reorder_grace,
                        self.nack_timeout,
                        later_frame_seen,
                    ) {
                        if !tail_ready && assembly.highest_index <= group_end_for(i, total) {
                            break;
                        }
                        continue;
                    }
                    if assembly.sizes[i as usize].is_none() {
                        nackable_missing += 1;
                    }
                }
                if nackable_missing == 0 {
                    continue;
                }
                if !assembly.is_keyframe && nackable_missing > MAX_DELTA_NACK_MISSING {
                    // Shattered delta: don't flood the relay with resends; let
                    // DELIVERY_HOLD (or PLI if no successor arrived) recover.
                    if sender.pending_delivery.is_empty() {
                        sender.want_pli = true;
                    }
                    continue;
                }

                // Cap each NACK batch to `MAX_NACK_PER_PASS` (matching the
                // sender's per-NACK resend limit) and only advance retry
                // counters on indices actually emitted in this pass so
                // remaining holes are requested cleanly on the next pass.
                let mut missing = Vec::new();
                for i in 0..total {
                    if !is_hole_nackable(
                        assembly,
                        i,
                        now,
                        self.reorder_grace,
                        self.nack_timeout,
                        later_frame_seen,
                    ) {
                        if !tail_ready && assembly.highest_index <= group_end_for(i, total) {
                            break;
                        }
                        continue;
                    }
                    if assembly.sizes[i as usize].is_none() {
                        let key = (frame_id, i);
                        if let Some(entry) = sender.nack_tracking.get_mut(&key) {
                            if entry.1 >= self.max_nack_retries {
                                if now.saturating_duration_since(entry.0) >= sender_nack_retry {
                                    sender.want_pli = true;
                                }
                            } else if missing.len() < MAX_NACK_PER_PASS
                                && now.saturating_duration_since(entry.0) >= sender_nack_retry
                            {
                                missing.push(i);
                                entry.0 = now;
                                entry.1 += 1;
                            }
                        } else if missing.len() < MAX_NACK_PER_PASS {
                            sender.nack_tracking.insert(key, (now, 1));
                            missing.push(i);
                        }
                    }
                }
                if !missing.is_empty() {
                    for &idx in &missing {
                        if sender
                            .nack_tracking
                            .get(&(frame_id, idx))
                            .is_some_and(|&(_, count)| count == 1)
                        {
                            SenderState::record_nack_probe(&mut sender.nack_probes, frame_id, idx, now);
                        }
                    }
                    nacks.push(NackRequest {
                        target: sender.id.to_string(),
                        frame_id,
                        missing,
                    });
                }
            }

            if sender.want_pli {
                if sender.next_delivery.is_none()
                    && sender.has_active_recovery_keyframe(
                        now,
                        sender_nack_retry,
                        self.max_nack_retries,
                    )
                {
                    sender.want_pli = false;
                } else {
                    let base = if sender.has_keyframe {
                        self.pli_interval_warm
                    } else {
                        self.pli_interval_cold
                    };
                    let mult = if sender.has_keyframe {
                        match sender.consecutive_plis {
                            0..=2 => 1,
                            3 => 2,
                            _ => 4,
                        }
                    } else {
                        1
                    };
                    let interval = base.saturating_mul(mult);
                    let due = sender
                        .last_pli
                        .map(|t| now.duration_since(t) >= interval)
                        .unwrap_or(true);
                    if due {
                        sender.last_pli = Some(now);
                        sender.want_pli = false;
                        sender.consecutive_plis = sender.consecutive_plis.saturating_add(1);
                        plis.push(sender.id.to_string());
                    }
                }
            }
        }

        (nacks, plis)
    }

    /// Tests elsewhere in the crate: the keyframe-request spacing.
    #[cfg(test)]
    pub(crate) fn set_pli_interval(&mut self, interval: Duration) {
        self.pli_interval_cold = interval;
        self.pli_interval_warm = interval;
    }

    /// A frame of `streamer` this receiver delivered could not be used (it
    /// did not open): drop the chain until a keyframe and ask for one (see
    /// `SenderState::frame_lost`). Frames of the same delivery batch after it
    /// are the caller's to drop.
    pub fn frame_lost(&mut self, streamer: &str) {
        let spare = &mut self.spare;
        if let Some(sender) = self.senders.values_mut().find(|s| &*s.id == streamer) {
            sender.frame_lost(spare);
        }
    }

    /// Drop all reassembly, delivery-hold, and NACK/PLI state for `id`,
    /// returning any held scratch buffers to the spare pool (zero allocations).
    pub fn remove_sender(&mut self, id: &[u8; SENDER_ID_SIZE]) {
        if let Some(mut sender) = self.senders.remove(id) {
            for (_, mut assembly) in sender.frames_in_progress.drain() {
                spare_put(&mut self.spare, assembly.take_scratch());
            }
        }
    }

    /// Keep only senders for which `keep(sender_id)` returns true, returning
    /// held scratch buffers of dropped senders to the spare pool.
    pub fn retain_senders(&mut self, mut keep: impl FnMut(&str) -> bool) {
        let spare = &mut self.spare;
        self.senders.retain(|_, sender| {
            if keep(&sender.id) {
                true
            } else {
                for (_, mut assembly) in sender.frames_in_progress.drain() {
                    spare_put(spare, assembly.take_scratch());
                }
                false
            }
        });
    }

    /// Whether the periodic maintenance (`check_missing`, `cleanup_stale`)
    /// has anything to act on: a frame still being reassembled (NACKs, stale
    /// drop), a completed frame held for its predecessor (delivery hold), or
    /// a keyframe request waiting for its throttle. With none of these, a
    /// maintenance pass changes nothing until the next fragment arrives, so
    /// the receive loop needn't wake for it.
    pub fn has_pending(&self) -> bool {
        self.senders.values().any(|s| {
            !s.frames_in_progress.is_empty() || !s.pending_delivery.is_empty() || s.want_pli
        })
    }

    /// When `cleanup_stale` next forgets a quiet sender (its last activity +
    /// SENDER_IDLE_TIMEOUT), if any sender is known: the one maintenance pass
    /// an idle receiver still owes.
    pub fn idle_cleanup_at(&self) -> Option<Instant> {
        self.senders.values().map(|s| s.last_activity + SENDER_IDLE_TIMEOUT).min()
    }

    /// Drop incomplete assemblies that got no fragment for
    /// STALE_FRAME_TIMEOUT (or are MAX_FRAME_AGE old) and forget senders
    /// that have gone quiet.
    pub fn cleanup_stale(&mut self) {
        let now = clock::now();
        let mut dropped = 0u32;
        let (stale_timeout, max_frame_age) = (self.stale_timeout, self.max_frame_age);
        let spare = &mut self.spare;
        for sender in self.senders.values_mut() {
            let unchained = sender.next_delivery.is_none();
            let next_delivery = sender.next_delivery;
            let last_keyframe = sender.last_keyframe;
            let mut need_pli = false;
            sender.frames_in_progress.retain(|&frame_id, assembly| {
                if now.saturating_duration_since(assembly.last_packet_at) >= stale_timeout
                    || now.saturating_duration_since(assembly.created_at) >= max_frame_age
                {
                    dropped += 1;
                    let keyframe_obsolete = next_delivery.is_some_and(|next| {
                        SenderState::is_keyframe_obsolete_at(
                            last_keyframe,
                            frame_id,
                            next,
                            assembly.after_silence,
                            now,
                        )
                    });
                    if unchained || (assembly.is_keyframe && !keyframe_obsolete) {
                        need_pli = true;
                    }
                    spare_put(spare, assembly.take_scratch());
                    false
                } else {
                    true
                }
            });
            if need_pli {
                sender.want_pli = true;
            }
            sender.early_fec.retain(|e| now.saturating_duration_since(e.at) < stale_timeout);
            sender
                .nack_probes
                .retain(|_, sent_at| now.saturating_duration_since(*sent_at) <= MAX_RTT_SAMPLE);
            let frames = &sender.frames_in_progress;
            sender
                .nack_tracking
                .retain(|&(fid, _), _| frames.contains_key(&fid));
        }
        if dropped > 0 {
            log::info!("[video-recv] Dropped {} incomplete frames", dropped);
        }
        self.senders
            .retain(|_, s| now.saturating_duration_since(s.last_activity) < SENDER_IDLE_TIMEOUT);
    }
}

#[cfg(test)]
#[path = "video_receiver_loss_tests.rs"]
mod loss_tests;

#[cfg(test)]
#[path = "video_receiver_nack_timing_tests.rs"]
mod nack_timing_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn make_packet(frame_id: u32, index: u16, total: u16, keyframe: bool, data: &[u8]) -> UdpVideoPacket {
        UdpVideoPacket::new("streamer1", frame_id, index, total, keyframe, data)
    }

    fn make_packet_from(
        sender: &str,
        frame_id: u32,
        index: u16,
        total: u16,
        keyframe: bool,
        data: &[u8],
    ) -> UdpVideoPacket {
        UdpVideoPacket::new(sender, frame_id, index, total, keyframe, data)
    }

    /// Seed the delivery chain: frame 0 keyframe, single packet.
    fn seed_keyframe(receiver: &mut VideoReceiver, sender: &str) {
        let pkt = make_packet_from(sender, 0, 0, 1, true, b"idr");
        let out = receiver.process_packet(&pkt);
        assert_eq!(out.len(), 1);
        assert!(out[0].is_keyframe);
    }

    #[test]
    fn single_packet_keyframe_completes_immediately() {
        let mut receiver = VideoReceiver::new();
        let pkt = make_packet(0, 0, 1, true, b"keyframe data");
        let result = receiver.process_packet(&pkt);
        assert_eq!(result.len(), 1);
        let frame = &result[0];
        assert_eq!(frame.frame_id, 0);
        assert_eq!(frame.data, b"keyframe data");
        assert!(frame.is_keyframe);
        assert_eq!(&*frame.streamer_id, "streamer1");
    }

    #[test]
    fn delta_without_keyframe_is_dropped() {
        let mut receiver = VideoReceiver::new();
        let pkt = make_packet(5, 0, 1, false, b"delta");
        assert!(receiver.process_packet(&pkt).is_empty());
    }

    #[test]
    fn multi_packet_frame_completes_on_last() {
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");

        let pkt0 = make_packet(1, 0, 3, false, b"part0");
        let pkt1 = make_packet(1, 1, 3, false, b"part1");
        let pkt2 = make_packet(1, 2, 3, false, b"part2");

        assert!(receiver.process_packet(&pkt0).is_empty());
        assert!(receiver.process_packet(&pkt1).is_empty());
        let result = receiver.process_packet(&pkt2);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].data, b"part0part1part2");
    }

    #[test]
    fn out_of_order_packets_still_complete() {
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");

        let pkt2 = make_packet(1, 2, 3, false, b"c");
        let pkt0 = make_packet(1, 0, 3, false, b"a");
        let pkt1 = make_packet(1, 1, 3, false, b"b");

        assert!(receiver.process_packet(&pkt2).is_empty());
        assert!(receiver.process_packet(&pkt0).is_empty());
        let result = receiver.process_packet(&pkt1);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].data, b"abc"); // reassembled in order
    }

    #[test]
    fn two_senders_reassemble_independently() {
        // Both senders use frame_id 0/1 — the shared-keyspace bug merged
        // their fragments into one assembly.
        let mut receiver = VideoReceiver::new();
        let a0 = make_packet_from("alice", 0, 0, 2, true, b"aaaa");
        let b0 = make_packet_from("bob", 0, 0, 2, true, b"bbbb");
        let a1 = make_packet_from("alice", 0, 1, 2, true, b"AAAA");
        let b1 = make_packet_from("bob", 0, 1, 2, true, b"BBBB");

        assert!(receiver.process_packet(&a0).is_empty());
        assert!(receiver.process_packet(&b0).is_empty());
        let a = receiver.process_packet(&a1);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].data, b"aaaaAAAA");
        assert_eq!(&*a[0].streamer_id, "alice");
        let b = receiver.process_packet(&b1);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].data, b"bbbbBBBB");
        assert_eq!(&*b[0].streamer_id, "bob");
    }

    #[test]
    fn late_completion_delivers_in_order() {
        // Frame 2 completes before frame 1; delivery must hold 2 until 1
        // lands, then release both in order.
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");

        // Frame 1: fragment 0 of 2 arrives, fragment 1 delayed.
        assert!(receiver.process_packet(&make_packet(1, 0, 2, false, b"f1a")).is_empty());
        // Frame 2 completes fully.
        assert!(receiver.process_packet(&make_packet(2, 0, 1, false, b"f2")).is_empty());
        // Frame 1's missing fragment arrives (NACK retransmit) — both deliver, in order.
        let out = receiver.process_packet(&make_packet(1, 1, 2, false, b"f1b"));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].frame_id, 1);
        assert_eq!(out[0].data, b"f1af1b");
        assert_eq!(out[1].frame_id, 2);
        assert_eq!(out[1].data, b"f2");
    }

    #[test]
    fn stale_delta_is_not_delivered() {
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");
        assert_eq!(receiver.process_packet(&make_packet(1, 0, 1, false, b"f1")).len(), 1);
        assert_eq!(receiver.process_packet(&make_packet(2, 0, 1, false, b"f2")).len(), 1);
        // A late duplicate of frame 1 must not reach the decoder again.
        assert!(receiver.process_packet(&make_packet(1, 0, 1, false, b"f1")).is_empty());
    }

    #[test]
    fn keyframe_resets_chain_and_supersedes_pending() {
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");
        // Gap: frame 1 never completes; frame 2 completes and is held.
        assert!(receiver.process_packet(&make_packet(2, 0, 1, false, b"f2")).is_empty());
        // Keyframe 3 arrives → delivered; held frame 2 is superseded.
        let out = receiver.process_packet(&make_packet(3, 0, 1, true, b"idr3"));
        assert_eq!(out.len(), 1);
        assert!(out[0].is_keyframe);
        assert_eq!(out[0].frame_id, 3);
        // Chain continues from 4.
        let out = receiver.process_packet(&make_packet(4, 0, 1, false, b"f4"));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].frame_id, 4);
    }

    #[test]
    fn missing_packet_detected() {
        let mut receiver = VideoReceiver::new();
        receiver.nack_timeout = Duration::from_millis(1);
        seed_keyframe(&mut receiver, "streamer1");

        let pkt0 = make_packet(1, 0, 3, false, b"a");
        let pkt2 = make_packet(1, 2, 3, false, b"c");
        // pkt1 is missing

        receiver.process_packet(&pkt0);
        receiver.process_packet(&pkt2);

        // Wait for nack timeout to expire
        std::thread::sleep(Duration::from_millis(2));

        let (nacks, _plis) = receiver.check_missing();
        assert_eq!(nacks.len(), 1);
        assert_eq!(nacks[0].target, "streamer1");
        assert_eq!(nacks[0].frame_id, 1);
        assert_eq!(nacks[0].missing, vec![1]); // missing index 1
    }

    #[test]
    fn tail_of_a_frame_still_arriving_is_not_nacked() {
        let mut receiver = VideoReceiver::new();
        receiver.nack_timeout = Duration::from_millis(5);
        seed_keyframe(&mut receiver, "streamer1");
        for i in 0..3 {
            receiver.process_packet(&make_packet(1, i, 10, false, b"x"));
        }
        std::thread::sleep(Duration::from_millis(7));
        // The frame is past nack_timeout, but fragment 3 has just come in.
        receiver.process_packet(&make_packet(1, 3, 10, false, b"x"));
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty(), "{:?}", nacks.iter().map(|n| &n.missing).collect::<Vec<_>>());
        assert!(plis.is_empty());
    }

    #[test]
    fn gap_behind_the_newest_fragment_is_nacked_but_not_the_tail() {
        let mut receiver = VideoReceiver::new();
        receiver.nack_timeout = Duration::from_millis(40);
        seed_keyframe(&mut receiver, "streamer1");
        // Group 0 is indices 0..=4; index 2 is missing. While highest_index is
        // still 4, group 0's parity has not been passed yet so nothing is NACKed.
        for i in [0, 1, 3, 4] {
            receiver.process_packet(&make_packet(1, i, 10, false, b"x"));
        }
        let (nacks, _) = receiver.check_missing();
        assert!(nacks.is_empty(), "group 0 parity may still arrive right after index 4");
        // Fragment 5 (start of group 1) arrives: inside INTRA_FRAME_REORDER_GRACE, nothing
        // is NACKed yet (avoids spurious NACKs on 6–12 ms UDP reordering); once
        // INTRA_FRAME_REORDER_GRACE elapses, index 2 is NACKed without waiting for
        // nack_timeout, while the tail (6..10) is not NACKed.
        receiver.process_packet(&make_packet(1, 5, 10, false, b"x"));
        let (nacks, _) = receiver.check_missing();
        assert!(nacks.is_empty(), "inside reorder grace: no premature NACK");
        std::thread::sleep(INTRA_FRAME_REORDER_GRACE + Duration::from_millis(2));
        let (nacks, _) = receiver.check_missing();
        assert_eq!(nacks.len(), 1);
        assert_eq!(nacks[0].missing, vec![2]);
    }

    #[test]
    fn a_stalled_frame_nacks_its_tail() {
        let mut receiver = VideoReceiver::new();
        receiver.nack_timeout = Duration::from_millis(5);
        seed_keyframe(&mut receiver, "streamer1");
        receiver.process_packet(&make_packet(1, 0, 4, false, b"x"));
        receiver.process_packet(&make_packet(1, 1, 4, false, b"x"));
        std::thread::sleep(Duration::from_millis(7));
        let (nacks, _) = receiver.check_missing();
        assert_eq!(nacks.len(), 1);
        assert_eq!(nacks[0].missing, vec![2, 3]);
    }

    #[test]
    fn a_slow_frame_is_kept_while_its_fragments_keep_coming() {
        let mut receiver = VideoReceiver::new();
        receiver.stale_timeout = Duration::from_millis(15);
        seed_keyframe(&mut receiver, "streamer1");
        // Five fragments 8 ms apart: 32 ms in all, twice the stale timeout.
        for i in 0..4 {
            assert!(receiver.process_packet(&make_packet(1, i, 5, false, b"x")).is_empty());
            std::thread::sleep(Duration::from_millis(8));
            receiver.cleanup_stale();
        }
        let out = receiver.process_packet(&make_packet(1, 4, 5, false, b"x"));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].frame_id, 1);
    }

    #[test]
    fn a_frame_that_goes_quiet_is_dropped() {
        let mut receiver = VideoReceiver::new();
        receiver.stale_timeout = Duration::from_millis(5);
        seed_keyframe(&mut receiver, "streamer1");
        receiver.process_packet(&make_packet(1, 0, 2, false, b"x"));
        std::thread::sleep(Duration::from_millis(7));
        receiver.cleanup_stale();
        // Its last fragment now starts a fresh assembly that can't complete.
        assert!(receiver.process_packet(&make_packet(1, 1, 2, false, b"x")).is_empty());
    }

    /// Deliver frames 1..=n after the seed keyframe; the cursor ends at n + 1.
    fn run_frames(receiver: &mut VideoReceiver, n: u32) {
        for fid in 1..=n {
            assert_eq!(receiver.process_packet(&make_packet(fid, 0, 1, false, b"d")).len(), 1);
        }
    }

    #[test]
    fn a_restarted_stream_is_accepted_at_once() {
        // Stopped after 50 frames and started again within the idle timeout:
        // the new stream's keyframe 0 is "behind" the cursor.
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");
        run_frames(&mut receiver, 50);
        let out = receiver.process_packet(&make_packet(0, 0, 1, true, b"idr"));
        assert_eq!(out.len(), 1);
        assert_eq!(receiver.process_packet(&make_packet(1, 0, 1, false, b"d")).len(), 1);
    }

    #[test]
    fn a_keyframe_behind_the_cursor_after_a_silence_is_a_restart() {
        // The new stream's keyframe 0 was lost; its first keyframe is 3.
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");
        run_frames(&mut receiver, 50);
        // Without a silence it's a late duplicate.
        assert!(receiver.process_packet(&make_packet(3, 0, 1, true, b"old")).is_empty());
        for s in receiver.senders.values_mut() {
            s.last_activity -= RESTART_SILENCE;
        }
        let out = receiver.process_packet(&make_packet(3, 0, 1, true, b"idr"));
        assert_eq!(out.len(), 1);
        assert_eq!(receiver.process_packet(&make_packet(4, 0, 1, false, b"d")).len(), 1);
    }

    #[test]
    fn fec_recovers_single_missing_packet() {
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");

        // 3-packet frame, packet 1 is lost
        let data0 = b"aaaa";
        let data1 = b"bbbb";
        let data2 = b"cccc";

        // Compute FEC for the group of 3 packets (XOR payloads + sizes)
        let mut xor_payload = [0u8; UDP_MAX_PAYLOAD];
        for (j, &b) in data0.iter().enumerate() { xor_payload[j] ^= b; }
        for (j, &b) in data1.iter().enumerate() { xor_payload[j] ^= b; }
        for (j, &b) in data2.iter().enumerate() { xor_payload[j] ^= b; }
        let size_xor = (data0.len() as u16) ^ (data1.len() as u16) ^ (data2.len() as u16);

        // Send packets 0 and 2 (packet 1 is lost)
        let pkt0 = make_packet(1, 0, 3, false, data0);
        let pkt2 = make_packet(1, 2, 3, false, data2);
        assert!(receiver.process_packet(&pkt0).is_empty());
        assert!(receiver.process_packet(&pkt2).is_empty());

        // Send FEC packet — should recover packet 1 and complete the frame
        let fec_pkt = UdpFecPacket::new("streamer1", 1, 0, 3, size_xor, &xor_payload);
        let result = receiver.process_fec_packet(&fec_pkt);
        assert_eq!(result.len(), 1);
        let frame = &result[0];
        assert_eq!(frame.frame_id, 1);
        // Reassembled: data0 + recovered_data1 + data2
        assert_eq!(&frame.data[..4], data0.as_slice());
        assert_eq!(&frame.data[4..8], data1.as_slice());
        assert_eq!(&frame.data[8..12], data2.as_slice());
    }

    #[test]
    fn fec_recovers_one_packet_in_each_of_two_groups() {
        // The old per-frame `fec_recovered` flag allowed only one FEC
        // recovery per frame; two independent groups must both recover.
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");

        // 4-packet frame; groups [0,1] and [2,3]; packets 1 and 3 lost.
        let d0 = b"aaaa"; let d1 = b"bbbb"; let d2 = b"cccc"; let d3 = b"dddd";
        let fec_for = |a: &[u8], b: &[u8]| {
            let mut xor = [0u8; UDP_MAX_PAYLOAD];
            for (j, &x) in a.iter().enumerate() { xor[j] ^= x; }
            for (j, &x) in b.iter().enumerate() { xor[j] ^= x; }
            (xor, (a.len() as u16) ^ (b.len() as u16))
        };
        let (xor_a, size_a) = fec_for(d0, d1);
        let (xor_b, size_b) = fec_for(d2, d3);

        assert!(receiver.process_packet(&make_packet(1, 0, 4, false, d0)).is_empty());
        assert!(receiver.process_packet(&make_packet(1, 2, 4, false, d2)).is_empty());

        let fec_a = UdpFecPacket::new("streamer1", 1, 0, 2, size_a, &xor_a);
        assert!(receiver.process_fec_packet(&fec_a).is_empty()); // recovers pkt 1, frame incomplete
        let fec_b = UdpFecPacket::new("streamer1", 1, 2, 2, size_b, &xor_b);
        let out = receiver.process_fec_packet(&fec_b); // recovers pkt 3 → complete
        assert_eq!(out.len(), 1);
        assert_eq!(&out[0].data[..4], d0.as_slice());
        assert_eq!(&out[0].data[4..8], d1.as_slice());
        assert_eq!(&out[0].data[8..12], d2.as_slice());
        assert_eq!(&out[0].data[12..16], d3.as_slice());
    }

    #[test]
    fn fec_cannot_recover_two_missing_packets_in_one_group() {
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");

        // 3-packet frame, packets 1 and 2 are both lost — FEC can't help
        let data0 = b"aaaa";
        let data1 = b"bbbb";
        let data2 = b"cccc";

        let mut xor_payload = [0u8; UDP_MAX_PAYLOAD];
        for (j, &b) in data0.iter().enumerate() { xor_payload[j] ^= b; }
        for (j, &b) in data1.iter().enumerate() { xor_payload[j] ^= b; }
        for (j, &b) in data2.iter().enumerate() { xor_payload[j] ^= b; }
        let size_xor = (data0.len() as u16) ^ (data1.len() as u16) ^ (data2.len() as u16);

        let pkt0 = make_packet(1, 0, 3, false, data0);
        assert!(receiver.process_packet(&pkt0).is_empty());

        let fec_pkt = UdpFecPacket::new("streamer1", 1, 0, 3, size_xor, &xor_payload);
        assert!(receiver.process_fec_packet(&fec_pkt).is_empty()); // can't recover 2 missing packets
    }

    #[test]
    fn video_packet_triggers_fec_recovery_if_fec_arrived_first() {
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");

        // 3-packet frame: send pkt0, then FEC, then pkt2 (pkt1 lost)
        let data0 = b"xxxx";
        let data1 = b"yyyy";
        let data2 = b"zzzz";

        let mut xor_payload = [0u8; UDP_MAX_PAYLOAD];
        for (j, &b) in data0.iter().enumerate() { xor_payload[j] ^= b; }
        for (j, &b) in data1.iter().enumerate() { xor_payload[j] ^= b; }
        for (j, &b) in data2.iter().enumerate() { xor_payload[j] ^= b; }
        let size_xor = (data0.len() as u16) ^ (data1.len() as u16) ^ (data2.len() as u16);

        let pkt0 = make_packet(1, 0, 3, false, data0);
        assert!(receiver.process_packet(&pkt0).is_empty());

        // FEC arrives before pkt2 — can't recover yet (2 missing)
        let fec_pkt = UdpFecPacket::new("streamer1", 1, 0, 3, size_xor, &xor_payload);
        assert!(receiver.process_fec_packet(&fec_pkt).is_empty());

        // pkt2 arrives — now only 1 missing, FEC should kick in
        let pkt2 = make_packet(1, 2, 3, false, data2);
        let result = receiver.process_packet(&pkt2);
        assert_eq!(result.len(), 1);
        let frame = &result[0];
        assert_eq!(&frame.data[0..4], data0.as_slice());
        assert_eq!(&frame.data[4..8], data1.as_slice());
        assert_eq!(&frame.data[8..12], data2.as_slice());
    }

    // ── Wire-condition tests for the contiguous-slot reassembly ──
    // Self-preview never exercises this path (frames go encoder→TSFN
    // directly), so these simulate what a real watcher session sees:
    // big shuffled keyframes, NACK-retransmit duplicates, malformed
    // headers, and FEC recovery of the short tail fragment.

    /// Deterministic Fisher–Yates with an inline LCG (no rand dep).
    fn shuffle<T>(items: &mut [T], mut seed: u64) {
        for i in (1..items.len()).rev() {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let j = (seed >> 33) as usize % (i + 1);
            items.swap(i, j);
        }
    }

    #[test]
    fn large_shuffled_keyframe_reassembles_byte_exact() {
        // ~170KB keyframe: 143 full fragments + one short tail, the
        // realistic worst case for a 1080p60 IDR frame.
        let total: u16 = 144;
        let tail_len = 137usize;
        let mut expected = Vec::new();
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        for i in 0..total {
            let len = if i == total - 1 { tail_len } else { UDP_MAX_PAYLOAD };
            let chunk: Vec<u8> =
                (0..len).map(|j| (i as usize * 31 + j) as u8).collect();
            expected.extend_from_slice(&chunk);
            payloads.push(chunk);
        }

        let mut order: Vec<u16> = (0..total).collect();
        shuffle(&mut order, 0xDEC1BE11);

        let mut receiver = VideoReceiver::new();
        let mut completed = Vec::new();
        for (n, &i) in order.iter().enumerate() {
            let pkt = make_packet(7, i, total, true, &payloads[i as usize]);
            let res = receiver.process_packet(&pkt);
            if n + 1 < order.len() {
                assert!(res.is_empty(), "completed early at packet {}", n);
            } else {
                completed = res;
            }
        }
        assert_eq!(completed.len(), 1, "frame must complete on last fragment");
        let frame = &completed[0];
        assert_eq!(frame.data.len(), expected.len());
        assert_eq!(frame.data, expected);
        assert!(frame.is_keyframe);
    }

    #[test]
    fn duplicate_fragments_do_not_double_count_or_corrupt() {
        // NACK retransmits deliver the same fragment twice; the frame
        // must complete exactly when all *distinct* fragments arrived.
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");
        let pkt0 = make_packet(1, 0, 3, false, b"aaaa");
        let pkt1 = make_packet(1, 1, 3, false, b"bbbb");
        let pkt2 = make_packet(1, 2, 3, false, b"cccc");

        assert!(receiver.process_packet(&pkt0).is_empty());
        assert!(receiver.process_packet(&pkt0).is_empty()); // retransmit
        assert!(receiver.process_packet(&pkt1).is_empty());
        assert!(receiver.process_packet(&pkt1).is_empty()); // retransmit
        let out = receiver.process_packet(&pkt2);
        assert_eq!(out.len(), 1, "complete on 3rd distinct");
        assert_eq!(out[0].data, b"aaaabbbbcccc");
    }

    #[test]
    fn out_of_range_index_is_ignored() {
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");
        // index 5 in a 3-packet frame: malformed, must not panic and
        // must not pollute the assembly.
        let bogus = make_packet(1, 5, 3, false, b"evil");
        assert!(receiver.process_packet(&bogus).is_empty());

        let pkt0 = make_packet(1, 0, 3, false, b"aaaa");
        let pkt1 = make_packet(1, 1, 3, false, b"bbbb");
        let pkt2 = make_packet(1, 2, 3, false, b"cccc");
        assert!(receiver.process_packet(&pkt0).is_empty());
        assert!(receiver.process_packet(&pkt1).is_empty());
        let out = receiver.process_packet(&pkt2);
        assert_eq!(out.len(), 1, "valid fragments complete");
        assert_eq!(out[0].data, b"aaaabbbbcccc");
    }

    #[test]
    fn zero_total_packets_is_rejected() {
        let mut receiver = VideoReceiver::new();
        let bogus = make_packet(1, 0, 0, false, b"evil");
        assert!(receiver.process_packet(&bogus).is_empty());
    }

    #[test]
    fn oversized_total_packets_is_rejected() {
        // A crafted packet claiming an enormous fragment count must be
        // dropped before it allocates total_packets * UDP_MAX_PAYLOAD
        // (~75 MB at u16::MAX) and must not create an assembly entry.
        let mut receiver = VideoReceiver::new();
        let evil = make_packet(1, 0, u16::MAX, true, b"boom");
        assert!(receiver.process_packet(&evil).is_empty());
        let over = make_packet(2, 0, MAX_PACKETS_PER_FRAME + 1, true, b"boom");
        assert!(receiver.process_packet(&over).is_empty());
        assert!(receiver
            .senders
            .values()
            .all(|s| s.frames_in_progress.is_empty()));

        // A frame right at the cap is still accepted (creates an assembly).
        let ok = make_packet(3, 0, MAX_PACKETS_PER_FRAME, false, b"ok");
        assert!(receiver.process_packet(&ok).is_empty());
        assert_eq!(
            receiver
                .senders
                .values()
                .map(|s| s.frames_in_progress.len())
                .sum::<usize>(),
            1
        );
    }

    #[test]
    fn concurrent_partial_frames_are_bounded() {
        // Spraying distinct frame_ids that never complete must not grow
        // frames_in_progress without bound.
        let mut receiver = VideoReceiver::new();
        for fid in 0..(MAX_FRAMES_IN_PROGRESS as u32 + 50) {
            // total=2 so the frame never completes on a single fragment
            let pkt = make_packet(fid, 0, 2, false, b"x");
            assert!(receiver.process_packet(&pkt).is_empty());
        }
        assert!(receiver
            .senders
            .values()
            .all(|s| s.frames_in_progress.len() <= MAX_FRAMES_IN_PROGRESS));
    }

    #[test]
    fn sender_count_is_bounded() {
        let mut receiver = VideoReceiver::new();
        for i in 0..(MAX_SENDERS + 4) {
            let name = format!("streamer{}", i);
            let pkt = make_packet_from(&name, 0, 0, 2, false, b"x");
            receiver.process_packet(&pkt);
        }
        assert!(receiver.senders.len() <= MAX_SENDERS);
    }

    #[test]
    fn fec_groups_are_bounded_and_deduped() {
        let mut receiver = VideoReceiver::new();
        // Incomplete 4-packet frame to attach FEC groups to.
        assert!(receiver.process_packet(&make_packet(1, 0, 4, true, b"x")).is_empty());
        let xor = [0u8; UDP_MAX_PAYLOAD];
        for _ in 0..(MAX_FEC_GROUPS + 100) {
            let fec = UdpFecPacket::new("streamer1", 1, 0, 2, 0, &xor);
            let _ = receiver.process_fec_packet(&fec);
        }
        let groups = receiver
            .senders
            .values()
            .flat_map(|s| s.frames_in_progress.values())
            .map(|a| a.fec_groups.len())
            .max()
            .unwrap_or(0);
        assert_eq!(groups, 1, "duplicate group_start must dedupe to one entry");
    }

    /// A FEC packet for a group whose fragments all arrived can't recover
    /// anything: its payload isn't stored (a lossless stream copies none).
    #[test]
    fn fec_for_a_complete_group_is_not_stored() {
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");
        for i in 0..5 {
            assert!(receiver.process_packet(&make_packet(1, i, 7, false, b"x")).is_empty());
        }
        let xor = [0u8; UDP_MAX_PAYLOAD];
        assert!(receiver
            .process_fec_packet(&UdpFecPacket::new("streamer1", 1, 0, 5, 0, &xor))
            .is_empty());
        let groups = |r: &VideoReceiver| {
            r.senders.values().flat_map(|s| s.frames_in_progress.values()).map(|a| a.fec_groups.len()).sum::<usize>()
        };
        assert_eq!(groups(&receiver), 0, "complete group: nothing stored");
        // The tail group is missing a fragment: its FEC is kept.
        assert!(receiver
            .process_fec_packet(&UdpFecPacket::new("streamer1", 1, 5, 2, 0, &xor))
            .is_empty());
        assert_eq!(groups(&receiver), 1);
    }

    /// With a pool, reassembly buffers and the bookkeeping vectors are
    /// reused frame after frame.
    #[test]
    fn a_pooled_receiver_reuses_its_buffers() {
        use super::super::frame_pool::FramePool;
        let pool: &'static FramePool = Box::leak(Box::new(FramePool::new(4, 1 << 20)));
        let mut receiver = VideoReceiver::with_pool(pool);
        let mut out = Vec::new();
        for fid in 0..20u32 {
            for i in 0..3u16 {
                let pkt = make_packet(fid, i, 3, fid == 0, &[fid as u8; UDP_MAX_PAYLOAD]);
                receiver.process_fragment(&pkt.fragment(), &mut out);
            }
            assert_eq!(out.len(), 1);
            let frame = out.pop().unwrap();
            assert!(frame.data.is_pooled());
            assert_eq!(frame.data, vec![fid as u8; 3 * UDP_MAX_PAYLOAD]);
        }
        let s = pool.stats();
        assert_eq!((s.takes, s.misses), (20, 1), "{s:?}");
        assert_eq!(receiver.spare.len(), 1, "one assembly's bookkeeping, reused");
    }

    #[test]
    fn fec_recovers_short_tail_fragment() {
        // The lost fragment is the short tail — recovery must restore
        // its exact (non-padded) length, and compaction must place it
        // flush after the full-size fragments.
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");
        let data0: Vec<u8> = vec![0xAA; UDP_MAX_PAYLOAD];
        let data1: Vec<u8> = vec![0xBB; UDP_MAX_PAYLOAD];
        let data2: Vec<u8> = (0..200u16).map(|j| j as u8).collect();

        let mut xor_payload = [0u8; UDP_MAX_PAYLOAD];
        for (j, &b) in data0.iter().enumerate() { xor_payload[j] ^= b; }
        for (j, &b) in data1.iter().enumerate() { xor_payload[j] ^= b; }
        for (j, &b) in data2.iter().enumerate() { xor_payload[j] ^= b; }
        let size_xor =
            (data0.len() as u16) ^ (data1.len() as u16) ^ (data2.len() as u16);

        assert!(receiver.process_packet(&make_packet(9, 0, 3, true, &data0)).is_empty());
        assert!(receiver.process_packet(&make_packet(9, 1, 3, true, &data1)).is_empty());
        // tail (index 2) lost — FEC packet completes the frame
        let fec = UdpFecPacket::new("streamer1", 9, 0, 3, size_xor, &xor_payload);
        let out = receiver.process_fec_packet(&fec);
        assert_eq!(out.len(), 1, "FEC recovery");
        let frame = &out[0];
        assert_eq!(frame.data.len(), UDP_MAX_PAYLOAD * 2 + 200);
        assert_eq!(&frame.data[..UDP_MAX_PAYLOAD], data0.as_slice());
        assert_eq!(&frame.data[UDP_MAX_PAYLOAD..UDP_MAX_PAYLOAD * 2], data1.as_slice());
        assert_eq!(&frame.data[UDP_MAX_PAYLOAD * 2..], data2.as_slice());
    }

    #[test]
    fn lost_pli_or_broken_recovery_idr_keeps_re_requesting_keyframe() {
        // Reproduces the 3 s freeze lockup: frame 1 is lost, frame 2's
        // delivery hold expires and emits PLI #1, then PLI #1 (or its
        // recovery IDR) is dropped while deltas keep arriving. The receiver
        // must re-arm want_pli and emit PLI #2 on cooldown instead of
        // silently dropping all frames forever.
        let mut receiver = VideoReceiver::new();
        receiver.pli_interval_warm = Duration::from_millis(10);
        seed_keyframe(&mut receiver, "streamer1");

        // Frame 1 is lost whole (nothing to NACK); frame 2 completes and is
        // held. (Until review F2 this fed half of frame 1: that hole is now
        // NACKed and waited for, `nack_timing_tests`; the freeze this test is
        // about starts from a gap no resend can close.)
        assert!(receiver.process_packet(&make_packet(2, 0, 1, false, b"f2")).is_empty());

        std::thread::sleep(DELIVERY_HOLD + Duration::from_millis(3));
        let (_nacks, plis) = receiver.check_missing();
        assert_eq!(plis, vec!["streamer1".to_string()], "PLI #1 on hold expiry");

        // PLI #1 was dropped in transit; streamer keeps sending deltas 3, 4.
        assert!(receiver.process_packet(&make_packet(3, 0, 1, false, b"f3")).is_empty());
        assert!(receiver.has_pending(), "unchained receiver with incoming deltas stays pending");

        // Before pli_interval_warm elapses, PLI #2 stays throttled but armed.
        let (_nacks, plis_early) = receiver.check_missing();
        assert!(plis_early.is_empty());
        assert!(receiver.has_pending(), "throttled PLI must remain armed");

        // Once pli_interval_warm elapses, PLI #2 fires automatically.
        std::thread::sleep(Duration::from_millis(12));
        let (_nacks, plis2) = receiver.check_missing();
        assert_eq!(plis2, vec!["streamer1".to_string()], "PLI #2 re-requested");

        // Suppose recovery IDR 5 arrives incomplete and goes stale: cleanup
        // must also re-arm want_pli even if no delta followed it yet.
        receiver.stale_timeout = Duration::from_millis(5);
        assert!(receiver.process_packet(&make_packet(5, 0, 2, true, b"idr5a")).is_empty());
        std::thread::sleep(Duration::from_millis(12));
        receiver.cleanup_stale();
        assert!(receiver.has_pending(), "dropped incomplete IDR re-arms PLI");
        let (_nacks, plis3) = receiver.check_missing();
        assert_eq!(plis3, vec!["streamer1".to_string()], "PLI #3 after stale IDR");

        // Complete IDR 6 restores the chain and cancels any pending PLI.
        assert!(receiver.process_packet(&make_packet(4, 0, 1, false, b"late")).is_empty());
        let out = receiver.process_packet(&make_packet(6, 0, 1, true, b"idr6"));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].frame_id, 6);
        std::thread::sleep(Duration::from_millis(12));
        let (_nacks, plis_after) = receiver.check_missing();
        assert!(plis_after.is_empty(), "healthy recovered chain emits no further PLI");
        assert!(!receiver.has_pending());
    }

    #[test]
    fn repeated_unanswered_plis_back_off_and_reset_on_keyframe() {
        let mut receiver = VideoReceiver::new();
        receiver.pli_interval_warm = Duration::from_millis(20);
        let t0 = Instant::now();
        clock::set(Some(t0));
        seed_keyframe(&mut receiver, "streamer1");

        // Break the chain (frame 1 lost, frame 2 held past DELIVERY_HOLD).
        assert!(receiver.process_packet(&make_packet(2, 0, 1, false, b"f2")).is_empty());
        let mut t = t0 + DELIVERY_HOLD + Duration::from_millis(1);
        clock::set(Some(t));
        assert_eq!(receiver.check_missing().1.len(), 1, "PLI #1 fires immediately");

        // PLI #2 and #3 still fire at 1x (20 ms) for fast transient recovery.
        for n in 2..=3 {
            assert!(receiver.process_packet(&make_packet(n + 1, 0, 1, false, b"d")).is_empty());
            t += Duration::from_millis(20);
            clock::set(Some(t));
            assert_eq!(receiver.check_missing().1.len(), 1, "PLI #{n} at 1x");
        }

        // PLI #4 backs off to 2x (40 ms): suppressed at +20 ms, fires at +40 ms.
        assert!(receiver.process_packet(&make_packet(5, 0, 1, false, b"d")).is_empty());
        clock::set(Some(t + Duration::from_millis(20)));
        assert!(receiver.check_missing().1.is_empty(), "PLI #4 throttled at 1x");
        t += Duration::from_millis(40);
        clock::set(Some(t));
        assert_eq!(receiver.check_missing().1.len(), 1, "PLI #4 fires at 2x");

        // PLI #5 backs off to 4x (80 ms): suppressed at +40 ms, fires at +80 ms.
        assert!(receiver.process_packet(&make_packet(6, 0, 1, false, b"d")).is_empty());
        clock::set(Some(t + Duration::from_millis(40)));
        assert!(receiver.check_missing().1.is_empty(), "PLI #5 throttled at 2x");
        t += Duration::from_millis(80);
        clock::set(Some(t));
        assert_eq!(receiver.check_missing().1.len(), 1, "PLI #5 fires at 4x");

        // Complete keyframe resets backoff back to 1x immediately.
        assert_eq!(receiver.process_packet(&make_packet(7, 0, 1, true, b"idr")).len(), 1);
        assert!(receiver.process_packet(&make_packet(9, 0, 1, false, b"d")).is_empty());
        t += DELIVERY_HOLD + Duration::from_millis(1);
        clock::set(Some(t));
        assert_eq!(receiver.check_missing().1.len(), 1, "post-recovery PLI fires immediately at 1x");

        clock::set(None);
    }

    #[test]
    fn high_rtt_streamer_learns_rtt_and_repairs_via_nack_without_pli() {
        let mut receiver = VideoReceiver::new();
        let t0 = Instant::now();
        clock::set(Some(t0));
        seed_keyframe(&mut receiver, "toronto");

        // Drop #1 (cold start, 140 ms transatlantic RTT): frame 1 misses packets 7..9,
        // frame 2 completes at +16 ms and is held.
        for i in 0..7 {
            assert!(receiver.process_packet(&make_packet_from("toronto", 1, i, 9, false, b"d")).is_empty());
        }
        clock::set(Some(t0 + Duration::from_millis(16)));
        assert!(receiver.process_packet(&make_packet_from("toronto", 2, 0, 1, false, b"d2")).is_empty());
        // Pass at +23 ms emits NACK #1 for (1, [7, 8]).
        let nack1_at = t0 + Duration::from_millis(23);
        clock::set(Some(nack1_at));
        let (nacks, plis) = receiver.check_missing();
        assert_eq!(nacks.len(), 1);
        assert!(plis.is_empty());

        // Cold-start 100 ms hold expires at +125 ms before Toronto's 140 ms resend returns.
        clock::set(Some(t0 + Duration::from_millis(125)));
        let (_, plis_cold) = receiver.check_missing();
        assert_eq!(plis_cold.len(), 1, "cold start expires at 100 ms hold");

        // Resend arrives 140 ms after NACK #1 (obsolete frame, yet probe teaches RTT = 140 ms!).
        clock::set(Some(nack1_at + Duration::from_millis(140)));
        assert!(receiver.process_packet(&make_packet_from("toronto", 1, 7, 9, false, b"r7")).is_empty());
        let toronto = receiver.senders.values().next().unwrap();
        assert_eq!(toronto.nack_rtt, Some(Duration::from_millis(140)));
        assert_eq!(toronto.effective_nack_retry(NACK_RETRY), Duration::from_millis(165));
        assert_eq!(toronto.effective_nack_hold(), Duration::from_millis(320));

        // Recovery keyframe 10 restores the chain.
        let t_rec = nack1_at + Duration::from_millis(200);
        clock::set(Some(t_rec));
        assert_eq!(
            receiver.process_packet(&make_packet_from("toronto", 10, 0, 1, true, b"idr10")).len(),
            1
        );

        // Drop #2 (warm RTT = 140 ms): frame 11 misses [7, 8], frame 12 arrives at +16 ms.
        for i in 0..7 {
            assert!(receiver.process_packet(&make_packet_from("toronto", 11, i, 9, false, b"d")).is_empty());
        }
        clock::set(Some(t_rec + Duration::from_millis(16)));
        assert!(receiver.process_packet(&make_packet_from("toronto", 12, 0, 1, false, b"d12")).is_empty());
        let nack2_at = t_rec + Duration::from_millis(23);
        clock::set(Some(nack2_at));
        let (nacks2, plis2) = receiver.check_missing();
        assert_eq!(nacks2.len(), 1);
        assert!(plis2.is_empty());

        // At +73 ms (50 ms after NACK) and +133 ms (110 ms after NACK): NO premature retry and NO PLI!
        for dt_ms in [50u64, 110] {
            clock::set(Some(nack2_at + Duration::from_millis(dt_ms)));
            let (n, p) = receiver.check_missing();
            assert!(n.is_empty(), "no premature retry at +{dt_ms} ms");
            assert!(p.is_empty(), "no premature PLI at +{dt_ms} ms");
        }

        // At +140 ms after NACK: Toronto's resends arrive and deliver BOTH frame 11 and frame 12 cleanly!
        clock::set(Some(nack2_at + Duration::from_millis(140)));
        assert!(receiver.process_packet(&make_packet_from("toronto", 11, 7, 9, false, b"r7")).is_empty());
        let delivered = receiver.process_packet(&make_packet_from("toronto", 11, 8, 9, false, b"r8"));
        let ids: Vec<(u32, bool)> = delivered.iter().map(|f| (f.frame_id, f.discontinuity)).collect();
        assert_eq!(ids, vec![(11, false), (12, false)]);

        clock::set(None);
    }

    #[test]
    fn recovery_keyframe_prunes_older_incomplete_deltas_without_spurious_pli() {
        let mut receiver = VideoReceiver::new();
        receiver.nack_timeout = Duration::from_millis(2);
        receiver.pli_interval_warm = Duration::from_millis(5);
        seed_keyframe(&mut receiver, "streamer1");

        // Frame 1 loses packet 1; recovery keyframe 2 immediately supersedes it.
        assert!(receiver.process_packet(&make_packet(1, 0, 2, false, b"f1a")).is_empty());
        let out = receiver.process_packet(&make_packet(2, 0, 1, true, b"idr2"));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].frame_id, 2);

        // Superseded frame 1 must be gone: no NACKs and no delayed PLI.
        assert!(!receiver.has_pending());
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(4));
            let (nacks, plis) = receiver.check_missing();
            assert!(nacks.is_empty(), "zombie frame NACKed: {:?}", nacks.len());
            assert!(plis.is_empty(), "zombie frame fired spurious PLI: {plis:?}");
        }
    }

    #[test]
    fn cold_deltas_without_keyframe_request_pli_until_idr_arrives() {
        let mut receiver = VideoReceiver::new();
        receiver.pli_interval_cold = Duration::from_millis(10);

        // Watcher joins mid-GOP and receives intact deltas 40, 41.
        assert!(receiver.process_packet(&make_packet(40, 0, 1, false, b"d40")).is_empty());
        assert!(receiver.has_pending());
        let (_nacks, plis) = receiver.check_missing();
        assert_eq!(plis, vec!["streamer1".to_string()]);

        // Delta 41 arrives while IDR is in flight, then IDR 42 lands before cooldown:
        // IDR 42 must disarm want_pli so no duplicate PLI goes out.
        assert!(receiver.process_packet(&make_packet(41, 0, 1, false, b"d41")).is_empty());
        let out = receiver.process_packet(&make_packet(42, 0, 1, true, b"idr42"));
        assert_eq!(out.len(), 1);
        std::thread::sleep(Duration::from_millis(12));
        let (_nacks, plis_after) = receiver.check_missing();
        assert!(plis_after.is_empty());
    }

    #[test]
    fn a_hole_parity_cannot_fill_is_nacked_at_the_next_pass() {
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");
        // 10-packet frame: group 0 (0..5) loses packets 1 and 2; parity arrives
        // after packet 4 and cannot rebuild two losses.
        for i in [0u16, 3, 4] {
            assert!(receiver.process_packet(&make_packet(1, i, 10, false, b"xxxx")).is_empty());
        }
        let fec = UdpFecPacket::new("streamer1", 1, 0, 5, 0, &[0u8; UDP_MAX_PAYLOAD]);
        assert!(receiver.process_fec_packet(&fec).is_empty());
        // Still inside group 0: nothing NACKed yet.
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty() && plis.is_empty());
        // Packet 5 lands (past group 0's end 4): after INTRA_FRAME_REORDER_GRACE (12 ms),
        // [1, 2] are NACKed without waiting for TAIL_QUIET (65 ms).
        assert!(receiver.process_packet(&make_packet(1, 5, 10, false, b"xxxx")).is_empty());
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty() && plis.is_empty(), "inside reorder grace");
        std::thread::sleep(INTRA_FRAME_REORDER_GRACE + Duration::from_millis(2));
        let (nacks, plis) = receiver.check_missing();
        assert!(plis.is_empty());
        assert_eq!(nacks.len(), 1);
        assert_eq!(nacks[0].frame_id, 1);
        assert_eq!(nacks[0].missing, vec![1, 2]);
    }

    #[test]
    fn a_single_loss_per_group_is_never_nacked() {
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");
        let chunks: Vec<Vec<u8>> = (0..10u16)
            .map(|i| vec![(i + 1) as u8; 16])
            .collect();
        let make_fec = |start: usize| {
            let mut xor = [0u8; UDP_MAX_PAYLOAD];
            let mut size_xor = 0u16;
            for c in &chunks[start..start + 5] {
                for (dst, &b) in xor.iter_mut().zip(c) {
                    *dst ^= b;
                }
                size_xor ^= c.len() as u16;
            }
            UdpFecPacket::new("streamer1", 1, start as u16, 5, size_xor, &xor)
        };
        // Group 0 loses packet 2; even a maintenance pass right after packet 4
        // waits for group 0's parity instead of NACKing.
        for i in [0u16, 1, 3, 4] {
            assert!(receiver.process_packet(&make_packet(1, i, 10, false, &chunks[i as usize])).is_empty());
        }
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty() && plis.is_empty());
        // Group 0 parity rebuilds packet 2.
        assert!(receiver.process_fec_packet(&make_fec(0)).is_empty());
        // Group 1 loses packet 7; pass after packet 9 still emits no NACK.
        for i in [5u16, 6, 8, 9] {
            assert!(receiver.process_packet(&make_packet(1, i, 10, false, &chunks[i as usize])).is_empty());
        }
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty() && plis.is_empty());
        // Group 1 parity rebuilds packet 7 and completes the frame.
        let out = receiver.process_fec_packet(&make_fec(5));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].frame_id, 1);
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty() && plis.is_empty());
    }

    #[test]
    fn a_frame_waits_up_to_nack_hold_for_its_nacked_predecessor() {
        let mut receiver = VideoReceiver::new();
        receiver.pli_interval_warm = Duration::ZERO;
        receiver.reorder_grace = Duration::ZERO;
        seed_keyframe(&mut receiver, "streamer1");

        // Frame 1 (10 packets) loses 1 and 2; frame 2 completes and is held.
        for i in [0u16, 3, 4, 5, 6, 7, 8, 9] {
            assert!(receiver.process_packet(&make_packet(1, i, 10, false, b"a")).is_empty());
        }
        assert!(receiver.process_packet(&make_packet(2, 0, 1, false, b"f2")).is_empty());

        // NACK #1 goes out for frame 1 [1, 2].
        let (nacks, plis) = receiver.check_missing();
        assert_eq!(nacks.len(), 1);
        assert_eq!(nacks[0].missing, vec![1, 2]);
        assert!(plis.is_empty());

        // 40 ms elapsed (past DELIVERY_HOLD 25 ms, inside NACK_HOLD 100 ms):
        // frame 2 stays held while frame 1's NACK is live.
        for s in receiver.senders.values_mut() {
            s.pending_delivery.get_mut(&2).unwrap().0 -= Duration::from_millis(40);
        }
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty() && plis.is_empty());
        assert!(receiver.senders.values().next().unwrap().pending_delivery.contains_key(&2));

        // 90 ms elapsed and 55 ms since NACK #1 (>= NACK_RETRY 50 ms): NACK #2 fires, frame 2 still held.
        for s in receiver.senders.values_mut() {
            s.pending_delivery.get_mut(&2).unwrap().0 -= Duration::from_millis(50);
            for v in s.nack_tracking.values_mut() {
                v.0 -= Duration::from_millis(55);
            }
        }
        let (nacks, plis) = receiver.check_missing();
        assert_eq!(nacks.len(), 1);
        assert_eq!(nacks[0].missing, vec![1, 2]);
        assert!(plis.is_empty());
        assert!(receiver.senders.values().next().unwrap().pending_delivery.contains_key(&2));

        // Resends for 1 and 2 arrive: frame 1 and held frame 2 deliver in order, no discontinuity.
        assert!(receiver.process_packet(&make_packet(1, 1, 10, false, b"b")).is_empty());
        let out = receiver.process_packet(&make_packet(1, 2, 10, false, b"c"));
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].frame_id, out[0].discontinuity), (1, false));
        assert_eq!((out[1].frame_id, out[1].discontinuity), (2, false));

        // Past NACK_HOLD (100 ms): held frame is given up and a PLI is raised.
        for i in [0u16, 3, 4, 5, 6, 7, 8, 9] {
            assert!(receiver.process_packet(&make_packet(3, i, 10, false, b"a")).is_empty());
        }
        assert!(receiver.process_packet(&make_packet(4, 0, 1, false, b"f4")).is_empty());
        let (nacks, plis) = receiver.check_missing();
        assert_eq!(nacks.len(), 1);
        assert!(plis.is_empty());
        for s in receiver.senders.values_mut() {
            s.pending_delivery.get_mut(&4).unwrap().0 -= NACK_HOLD + Duration::from_millis(5);
        }
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty(), "pruned predecessor must not be NACKed");
        assert_eq!(plis, vec!["streamer1".to_string()]);
        let out = receiver.process_packet(&make_packet(5, 0, 1, true, b"idr5"));
        assert_eq!(out.len(), 1);
        assert!(out[0].discontinuity);

        // Whole predecessor lost (nothing in reassembly): still expires at DELIVERY_HOLD (25 ms).
        assert!(receiver.process_packet(&make_packet(7, 0, 1, false, b"f7")).is_empty());
        for s in receiver.senders.values_mut() {
            s.pending_delivery.get_mut(&7).unwrap().0 -= DELIVERY_HOLD + Duration::from_millis(5);
        }
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty());
        assert_eq!(plis, vec!["streamer1".to_string()]);
    }

    #[test]
    fn an_unanswered_nack_ends_in_one_keyframe_request() {
        let mut receiver = VideoReceiver::new();
        receiver.reorder_grace = Duration::ZERO;
        seed_keyframe(&mut receiver, "streamer1");
        for i in [0u16, 3, 4, 5, 6, 7, 8, 9] {
            assert!(receiver.process_packet(&make_packet(1, i, 10, false, b"x")).is_empty());
        }

        // NACK #1 fires immediately; no PLI.
        let (nacks, plis) = receiver.check_missing();
        assert_eq!(nacks.len(), 1);
        assert_eq!(nacks[0].missing, vec![1, 2]);
        assert!(plis.is_empty());

        // Before NACK_RETRY (50 ms): neither retry nor PLI.
        for s in receiver.senders.values_mut() {
            for v in s.nack_tracking.values_mut() {
                v.0 -= Duration::from_millis(25);
            }
        }
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty() && plis.is_empty());

        // At NACK_RETRY (50 ms): NACK #2 fires; still no PLI while waiting for its answer.
        for s in receiver.senders.values_mut() {
            for v in s.nack_tracking.values_mut() {
                v.0 -= Duration::from_millis(30);
            }
        }
        let (nacks, plis) = receiver.check_missing();
        assert_eq!(nacks.len(), 1);
        assert_eq!(nacks[0].missing, vec![1, 2]);
        assert!(plis.is_empty());

        // Before NACK_RETRY after NACK #2: still waiting, no PLI.
        for s in receiver.senders.values_mut() {
            for v in s.nack_tracking.values_mut() {
                v.0 -= Duration::from_millis(25);
            }
        }
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty() && plis.is_empty());

        // After NACK_RETRY past NACK #2: retries used up -> one keyframe request, no 3rd NACK.
        for s in receiver.senders.values_mut() {
            for v in s.nack_tracking.values_mut() {
                v.0 -= Duration::from_millis(30);
            }
        }
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty());
        assert_eq!(plis, vec!["streamer1".to_string()]);

        // Next maintenance pass within PLI cooldown emits no second PLI.
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty() && plis.is_empty());
    }

    #[test]
    fn a_resend_for_a_held_or_delivered_frame_starts_nothing() {
        let mut receiver = VideoReceiver::new();
        receiver.nack_timeout = Duration::from_millis(1);
        seed_keyframe(&mut receiver, "streamer1");

        // Frame 1 is incomplete; frame 2 completes and is held in pending_delivery.
        assert!(receiver.process_packet(&make_packet(1, 0, 2, false, b"1a")).is_empty());
        for i in 0..3u16 {
            assert!(receiver.process_packet(&make_packet(2, i, 3, false, b"2x")).is_empty());
        }
        assert!(receiver.senders.values().next().unwrap().pending_delivery.contains_key(&2));

        // Late resends (fragments and parity) of held frame 2 must not start a ghost assembly.
        assert!(receiver.process_packet(&make_packet(2, 1, 3, false, b"2x")).is_empty());
        let fec2 = UdpFecPacket::new("streamer1", 2, 0, 3, 0, &[0u8; UDP_MAX_PAYLOAD]);
        assert!(receiver.process_fec_packet(&fec2).is_empty());
        {
            let s = receiver.senders.values().next().unwrap();
            assert!(!s.frames_in_progress.contains_key(&2), "ghost assembly for held frame 2");
            assert!(s.early_fec.is_empty(), "early parity kept for held frame 2");
        }

        // Complete frame 1 -> both 1 and 2 deliver.
        let out = receiver.process_packet(&make_packet(1, 1, 2, false, b"1b"));
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].frame_id, out[1].frame_id), (1, 2));

        // Late resends (fragments and parity) of delivered frames 0, 1, 2 start nothing.
        assert!(receiver.process_packet(&make_packet(0, 0, 1, true, b"idr")).is_empty());
        assert!(receiver.process_packet(&make_packet(1, 0, 2, false, b"1a")).is_empty());
        assert!(receiver.process_packet(&make_packet(2, 2, 3, false, b"2x")).is_empty());
        assert!(receiver.process_fec_packet(&fec2).is_empty());
        assert!(!receiver.has_pending());
        std::thread::sleep(Duration::from_millis(3));
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty() && plis.is_empty());
    }

    #[test]
    fn deltas_are_not_nacked_while_waiting_for_a_keyframe() {
        let mut receiver = VideoReceiver::new();
        receiver.nack_timeout = Duration::from_millis(1);
        receiver.reorder_grace = Duration::ZERO;

        // Cold receiver (next_delivery == None): incomplete delta 10 has a hole
        // behind highest_index, and later stalls — still never NACKed.
        for i in [0u16, 3, 4, 5, 6] {
            assert!(receiver.process_packet(&make_packet(10, i, 10, false, b"d")).is_empty());
        }
        let (nacks, _) = receiver.check_missing();
        assert!(nacks.is_empty(), "delta must not be NACKed before any keyframe");
        std::thread::sleep(Duration::from_millis(3));
        let (nacks, _) = receiver.check_missing();
        assert!(nacks.is_empty(), "stalled delta must not be NACKed before any keyframe");

        // An incomplete keyframe while waiting for a keyframe IS NACKed.
        for i in [0u16, 3, 4, 5] {
            assert!(receiver.process_packet(&make_packet(11, i, 10, true, b"k")).is_empty());
        }
        let (nacks, _) = receiver.check_missing();
        assert_eq!(nacks.len(), 1);
        assert_eq!(nacks[0].frame_id, 11);
        assert_eq!(nacks[0].missing, vec![1, 2]);

        // After a chain break (frame_lost -> next_delivery == None), deltas are not NACKed either.
        seed_keyframe(&mut receiver, "streamer1");
        receiver.frame_lost("streamer1");
        for i in [0u16, 3, 4, 5] {
            assert!(receiver.process_packet(&make_packet(1, i, 10, false, b"d")).is_empty());
        }
        let (nacks, _) = receiver.check_missing();
        assert!(nacks.is_empty(), "delta must not be NACKed while chain waits for keyframe");
    }

    #[test]
    fn large_keyframe_hole_is_nacked_in_capped_batches_without_burning_unrequested_retries() {
        use super::super::video_packet::{NackFragment, UdpNackPacket};

        let mut receiver = VideoReceiver::new();
        receiver.reorder_grace = Duration::ZERO;
        seed_keyframe(&mut receiver, "streamer1");

        // 100-packet keyframe: only 0 and 99 arrive. Indices 1..=94 all lie in
        // FEC groups ending at <= 94 < 99. Each maintenance pass requests at
        // most MAX_NACK_PER_PASS (matching VideoSender::MAX_RESENDS_PER_NACK)
        // and only tracks retries for indices actually emitted.
        assert!(receiver.process_packet(&make_packet(1, 0, 100, true, b"a")).is_empty());
        assert!(receiver.process_packet(&make_packet(1, 99, 100, true, b"z")).is_empty());

        let mut wire_indices = Vec::new();
        let expected_passes = 94usize.div_ceil(MAX_NACK_PER_PASS);
        for pass in 0..expected_passes {
            let (nacks, plis) = receiver.check_missing();
            assert!(plis.is_empty(), "pass {pass}: no premature PLI");
            assert_eq!(nacks.len(), 1, "pass {pass}: one capped NACK batch");
            let n = &nacks[0];
            assert_eq!(n.frame_id, 1);
            assert!(n.missing.len() <= MAX_NACK_PER_PASS);
            assert!(n.missing.len() <= NACK_MAX_ENTRIES);
            let pkt = UdpNackPacket::new("viewer", &n.target, n.frame_id, &n.missing);
            let parsed = NackFragment::parse(pkt.wire_bytes()).unwrap();
            wire_indices.extend(parsed.iter());
        }
        assert_eq!(wire_indices, (1..=94u16).collect::<Vec<_>>());
        // Every index was only tracked with retry count = 1 (never burned before being asked).
        let sender = receiver.senders.values().next().unwrap();
        assert!(
            sender.nack_tracking.values().all(|&(_, count)| count == 1),
            "each index should have retry count 1 after its single emitted batch"
        );
    }

    #[test]
    fn obsolete_incomplete_keyframe_is_pruned_on_newer_keyframe_without_spurious_nack_or_pli() {
        for old_kf_id in [0u32, 10u32] {
            let start = Instant::now();
            clock::set(Some(start));
            let mut receiver = VideoReceiver::new();
            receiver.pli_interval_warm = Duration::ZERO;

            // Old keyframe loses packets and never completes.
            for i in [0u16, 3, 4, 5] {
                assert!(receiver.process_packet(&make_packet(old_kf_id, i, 10, true, b"old")).is_empty());
            }
            // Newer recovery keyframe completes and restores the chain.
            clock::set(Some(start + Duration::from_millis(20)));
            let out = receiver.process_packet(&make_packet(30, 0, 1, true, b"idr30"));
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].frame_id, 30);

            // The older incomplete keyframe must have been pruned immediately.
            assert!(
                !receiver.has_pending(),
                "old_kf_id={old_kf_id}: superseded incomplete keyframe must be pruned"
            );

            // Advancing past NACK_RETRY and STALE_FRAME_TIMEOUT must emit 0 NACKs and 0 PLIs.
            for ms in [30u64, 100, 200, 600] {
                clock::set(Some(start + Duration::from_millis(ms)));
                let (nacks, plis) = receiver.check_missing();
                assert!(nacks.is_empty(), "old_kf_id={old_kf_id} at {ms}ms: zombie NACK {nacks:?}");
                assert!(plis.is_empty(), "old_kf_id={old_kf_id} at {ms}ms: zombie PLI {plis:?}");
                receiver.cleanup_stale();
            }
            clock::set(None);
        }
    }

    #[test]
    fn incoming_deltas_do_not_spam_pli_while_recovery_keyframe_is_assembling() {
        let start = Instant::now();
        clock::set(Some(start));
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");

        // Break the chain and consume PLI #1.
        receiver.frame_lost("streamer1");
        let (_nacks, plis1) = receiver.check_missing();
        assert_eq!(plis1, vec!["streamer1".to_string()]);

        // Recovery keyframe 10 starts arriving with a 2-packet hole in group 0.
        clock::set(Some(start + Duration::from_millis(50)));
        for i in [0u16, 3, 4, 5, 6, 7, 8, 9] {
            assert!(receiver.process_packet(&make_packet(10, i, 10, true, b"k")).is_empty());
        }

        // Incoming deltas while keyframe 10 is being NACK-repaired must NOT fire PLI #2,
        // even if pli_interval_warm were shorter than the repair window.
        receiver.pli_interval_warm = Duration::from_millis(20);
        for d in 11..=14u32 {
            clock::set(Some(start + Duration::from_millis(50 + (d as u64 - 10) * 16)));
            assert!(receiver.process_packet(&make_packet(d, 0, 1, false, b"d")).is_empty());
            let (_nacks, plis) = receiver.check_missing();
            assert!(
                plis.is_empty(),
                "delta {d} must not trigger duplicate PLI while recovery keyframe 10 is repairing"
            );
        }

        // At +120 ms (>= 50 ms after NACK #1 at 66 ms): NACK #2 fires, still no PLI.
        clock::set(Some(start + Duration::from_millis(120)));
        let (nacks2, plis_mid) = receiver.check_missing();
        assert_eq!(nacks2.len(), 1, "NACK #2 should fire for recovery keyframe 10");
        assert!(plis_mid.is_empty(), "still waiting for NACK #2 answer");

        // At +175 ms (>= 50 ms after NACK #2): retries exhausted -> PLI #2 fires.
        clock::set(Some(start + Duration::from_millis(175)));
        let (nacks_after, plis2) = receiver.check_missing();
        assert!(nacks_after.is_empty(), "no 3rd NACK after exhaustion");
        assert_eq!(
            plis2,
            vec!["streamer1".to_string()],
            "exhausted recovery keyframe must trigger follow-up PLI"
        );
        clock::set(None);
    }

    #[test]
    fn minor_reordering_within_reorder_grace_emits_no_spurious_nack() {
        let start = Instant::now();
        clock::set(Some(start));
        let mut receiver = VideoReceiver::new();
        seed_keyframe(&mut receiver, "streamer1");

        // Packet 5 arrives 2 ms ahead of packet 4 (minor UDP reordering).
        for i in [0u16, 1, 2, 3, 5] {
            assert!(receiver.process_packet(&make_packet(1, i, 6, false, b"x")).is_empty());
        }
        clock::set(Some(start + Duration::from_millis(2)));
        let (nacks, plis) = receiver.check_missing();
        assert!(
            nacks.is_empty() && plis.is_empty(),
            "2 ms reordering must not trigger a spurious NACK"
        );

        // Reordered packet 4 lands at +3 ms -> frame completes with zero NACKs.
        clock::set(Some(start + Duration::from_millis(3)));
        let out = receiver.process_packet(&make_packet(1, 4, 6, false, b"x"));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].frame_id, 1);
        clock::set(None);
    }

    #[test]
    fn shattered_delta_skips_nack_flood_and_recovers_at_delivery_hold() {
        let start = Instant::now();
        clock::set(Some(start));
        let mut receiver = VideoReceiver::new();
        receiver.pli_interval_warm = Duration::ZERO;
        seed_keyframe(&mut receiver, "streamer1");

        // Delta 1 (40 packets) loses 25 packets (> MAX_DELTA_NACK_MISSING = 16);
        // delta 2 completes and is held.
        for i in 0..15u16 {
            assert!(receiver.process_packet(&make_packet(1, i, 40, false, b"a")).is_empty());
        }
        clock::set(Some(start + Duration::from_millis(16)));
        assert!(receiver.process_packet(&make_packet(2, 0, 1, false, b"f2")).is_empty());

        // Past REORDER_GRACE but inside DELIVERY_HOLD: 0 NACKs emitted (no relay flood).
        clock::set(Some(start + Duration::from_millis(30)));
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty(), "shattered delta must not flood NACKs: {nacks:?}");
        assert!(plis.is_empty());

        // Past DELIVERY_HOLD (25 ms after delta 2 at 16 ms -> 42 ms, well before NACK_HOLD 100 ms):
        // held frame is dropped and PLI fires immediately.
        clock::set(Some(start + Duration::from_millis(42)));
        let (nacks, plis) = receiver.check_missing();
        assert!(nacks.is_empty());
        assert_eq!(plis, vec!["streamer1".to_string()]);
        clock::set(None);
    }
}
