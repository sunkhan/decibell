//! Counters of this process's outgoing screen share, from the capture to the
//! wire, and of the requests its watching side sends back to streamers:
//! plain relaxed atomics, a few adds per frame, nothing allocated. The
//! GPUI client's Go Live self-tests read them (frames captured against frames
//! sent, encode errors, the size the capture last delivered), and so does
//! the measurement of what the encoder thread spends pacing (audit 2, D-3,
//! D-13). Totals since the process started: a reader takes differences.

use std::sync::atomic::{AtomicU64, Ordering};

static CAPTURED: AtomicU64 = AtomicU64::new(0);
static CAPTURE_SKIPPED: AtomicU64 = AtomicU64::new(0);
static ENCODED: AtomicU64 = AtomicU64::new(0);
static REPEATED: AtomicU64 = AtomicU64::new(0);
static SENT: AtomicU64 = AtomicU64::new(0);
static ENCODE_ERRORS: AtomicU64 = AtomicU64::new(0);
static ENCODE_NS: AtomicU64 = AtomicU64::new(0);
static PACED_FRAMES: AtomicU64 = AtomicU64::new(0);
static PACED_SLEEP_NS: AtomicU64 = AtomicU64::new(0);
static SEND_NS: AtomicU64 = AtomicU64::new(0);
static WIRE_BYTES: AtomicU64 = AtomicU64::new(0);
static PARITY_BYTES: AtomicU64 = AtomicU64::new(0);
static LAST_SIZE: AtomicU64 = AtomicU64::new(0);
static NACKS_SENT: AtomicU64 = AtomicU64::new(0);
static KEYFRAME_REQUESTS_SENT: AtomicU64 = AtomicU64::new(0);
static NACKS_RECEIVED: AtomicU64 = AtomicU64::new(0);
static RESENT: AtomicU64 = AtomicU64::new(0);
static RESEND_REFUSED: AtomicU64 = AtomicU64::new(0);

/// A snapshot of the counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamCounters {
    /// Frames the capture handed to the encoder thread, and frames it
    /// dropped because the encoder hadn't taken the previous one yet.
    pub captured: u64,
    pub capture_skipped: u64,
    /// Encode calls on a captured frame, and on the last frame again while
    /// the source showed nothing new (a still screen).
    pub encoded: u64,
    pub repeated: u64,
    /// Encoded frames put on the wire.
    pub sent: u64,
    pub encode_errors: u64,
    /// Time in encode calls, nanoseconds.
    pub encode_ns: u64,
    /// Frames sent paced, the time the sending thread slept between their
    /// bursts, and the time every send took in all (sleeps included).
    pub paced_frames: u64,
    pub paced_sleep_ns: u64,
    pub send_ns: u64,
    /// Wire bytes sent by `VideoSender::send_wire` (headers included), and the
    /// share of those bytes that went to loss-recovery parity datagrams (a11).
    pub wire_bytes: u64,
    pub parity_bytes: u64,
    /// The size of the last frame the capture delivered.
    pub last_width: u32,
    pub last_height: u32,
    /// Watching: NACK datagrams and keyframe requests sent to streamers.
    pub nacks_sent: u64,
    pub keyframe_requests_sent: u64,
    /// Streaming: NACK datagrams received, video datagrams resent, and
    /// requested indices refused (old / overwritten / over budget / too often).
    pub nacks_received: u64,
    pub resent: u64,
    pub resend_refused: u64,
}

pub fn snapshot() -> StreamCounters {
    let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let size = get(&LAST_SIZE);
    StreamCounters {
        captured: get(&CAPTURED),
        capture_skipped: get(&CAPTURE_SKIPPED),
        encoded: get(&ENCODED),
        repeated: get(&REPEATED),
        sent: get(&SENT),
        encode_errors: get(&ENCODE_ERRORS),
        encode_ns: get(&ENCODE_NS),
        paced_frames: get(&PACED_FRAMES),
        paced_sleep_ns: get(&PACED_SLEEP_NS),
        send_ns: get(&SEND_NS),
        wire_bytes: get(&WIRE_BYTES),
        parity_bytes: get(&PARITY_BYTES),
        last_width: (size >> 32) as u32,
        last_height: size as u32,
        nacks_sent: get(&NACKS_SENT),
        keyframe_requests_sent: get(&KEYFRAME_REQUESTS_SENT),
        nacks_received: get(&NACKS_RECEIVED),
        resent: get(&RESENT),
        resend_refused: get(&RESEND_REFUSED),
    }
}

#[inline]
pub(crate) fn nack_sent() {
    NACKS_SENT.fetch_add(1, Ordering::Relaxed);
}
#[inline]
pub(crate) fn keyframe_request_sent() {
    KEYFRAME_REQUESTS_SENT.fetch_add(1, Ordering::Relaxed);
}
#[inline]
pub(crate) fn nack_served(resent: u64, refused: u64) {
    NACKS_RECEIVED.fetch_add(1, Ordering::Relaxed);
    if resent > 0 {
        RESENT.fetch_add(resent, Ordering::Relaxed);
    }
    if refused > 0 {
        RESEND_REFUSED.fetch_add(refused, Ordering::Relaxed);
    }
}

#[inline]
pub(crate) fn captured(width: u32, height: u32) {
    CAPTURED.fetch_add(1, Ordering::Relaxed);
    LAST_SIZE.store((width as u64) << 32 | height as u64, Ordering::Relaxed);
}
#[inline]
pub(crate) fn capture_skipped() {
    CAPTURE_SKIPPED.fetch_add(1, Ordering::Relaxed);
}
#[inline]
pub(crate) fn encoded(repeat: bool, took: std::time::Duration, ok: bool) {
    ENCODED.fetch_add(1, Ordering::Relaxed);
    if repeat {
        REPEATED.fetch_add(1, Ordering::Relaxed);
    }
    if !ok {
        ENCODE_ERRORS.fetch_add(1, Ordering::Relaxed);
    }
    ENCODE_NS.fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
}
#[inline]
pub(crate) fn sent(
    took: std::time::Duration,
    paced_sleep: Option<std::time::Duration>,
    wire_bytes: u64,
    parity_bytes: u64,
) {
    SENT.fetch_add(1, Ordering::Relaxed);
    SEND_NS.fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
    WIRE_BYTES.fetch_add(wire_bytes, Ordering::Relaxed);
    if parity_bytes > 0 {
        PARITY_BYTES.fetch_add(parity_bytes, Ordering::Relaxed);
    }
    if let Some(slept) = paced_sleep {
        PACED_FRAMES.fetch_add(1, Ordering::Relaxed);
        PACED_SLEEP_NS.fetch_add(slept.as_nanos() as u64, Ordering::Relaxed);
    }
}
