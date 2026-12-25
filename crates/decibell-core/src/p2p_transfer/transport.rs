//! Reliable, congestion-controlled, paced, flow-controlled bulk UDP stream over
//! `MediaSocket::Sealed`.
//!
//! Inner datagram types live in `0x40..=0x42`, disjoint from `PACKET_TYPE_PING`
//! (5) and all voice/video types (`0..=11`), so `MediaSocket::Sealed`'s
//! built-in PING reflection and AES-256-GCM + replay protection work untouched.
//!
//! Packet formats (all integers little-endian):
//! - `0x40 DATA` (12 B header + 0..=1200 B payload = max 1212 B <= 1245 B):
//!     `[0x40][seq: u64][flags: u8][len: u16][payload]`
//!     flags: `FLAG_FIN = 0x01`
//! - `0x41 ACK` (81 B):
//!     `[0x41][cum_ack: u64][rwnd_pkts: u32][echo_ts_us: u32][sack: 8 * u64]`
//!     Bit `i` (`0..512`) of `sack` means `cum_ack + 1 + i` has been received.
//! - `0x42 CTRL` (20 B header + 0..=64 B extra):
//!     `[0x42][ctrl_kind: u8][arg0: u64][arg1: u64][extra_len: u16][extra]`
//!
//! Congestion & loss recovery (RFC 9002 / RACK-inspired):
//! - **Congestion-window pacing**: outgoing packets (new data + retransmits)
//!   are paced smoothly at `gain * cwnd * pkt_size / srtt`, capped by the user's
//!   optional upload speed limit, avoiding unpaced micro-bursts that overflow
//!   residential router / ISP upload queues.
//! - **Un-poisoned RTT estimation**: RTT is sampled at most once per ACK, only
//!   from packets acknowledged for the *first* time (first cumulative ACK or
//!   first SACK) that were never retransmitted. Already-SACKed packets swept by
//!   a later cumulative ACK never poison `srtt`.
//! - **SACK + RACK loss detection**: an unsacked packet is declared lost as
//!   soon as >= 3 higher-seq packets are SACKed (counting packets, not ACK
//!   frames) OR a higher-seq packet is SACKed and `loss_delay` (`1.125 * rtt`)
//!   has elapsed since it was sent.
//! - **Tail Loss Probe (PTO)**: the first probe timeout retransmits 2 oldest
//!   unsacked packets without collapsing `cwnd`; only persistent timeouts cut
//!   `cwnd` to `MIN_CWND`.

use std::collections::{BTreeMap, VecDeque};
use std::io::Read as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::media::media_socket::MediaSocket;
use crate::media::packet::UdpAudioPacket;
use crate::media::udp_recv::{self, RecvErrors, RECV_BUF_SIZE};
#[cfg(not(target_os = "windows"))]
use crate::media::udp_recv::Waker;

pub const PKT_DATA: u8 = 0x40;
pub const PKT_ACK: u8 = 0x41;
pub const PKT_CTRL: u8 = 0x42;

pub const FLAG_FIN: u8 = 0x01;

pub const CTRL_HELLO_RESUME: u8 = 1;
pub const CTRL_BATCH_COMPLETE: u8 = 2;
pub const CTRL_ABORT: u8 = 3;
pub const CTRL_PAUSE: u8 = 4;
pub const CTRL_WINDOW_PROBE: u8 = 5;

/// Maximum raw payload bytes accepted in a `DATA` packet (wire-format upper bound).
pub const DATA_CHUNK_SIZE: usize = 1200;
/// Payload bytes emitted per `DATA` packet (`1152 + 12 + 25 + 28 = 1217 B` IPv4 packet,
/// comfortably under 1280 B IPv6/VPN/WireGuard/DS-Lite/PPPoE MTU ceilings).
const SEND_CHUNK_SIZE: usize = 1152;
const DATA_HEADER_LEN: usize = 1 + 8 + 1 + 2;
const ACK_BASE_LEN: usize = 1 + 8 + 4 + 4 + 64;
const ACK_EXT_MAGIC: u8 = 0x53;
const MAX_SACK_RANGES: usize = 32;
const ACK_MAX_LEN: usize = ACK_BASE_LEN + 2 + MAX_SACK_RANGES * 4;
const CTRL_HEADER_LEN: usize = 1 + 1 + 8 + 8 + 2;
const MAX_CTRL_EXTRA: usize = 64;

/// Legacy 512-bit SACK bitmap span (kept in the first 81 B of `PKT_ACK` for wire compatibility).
const LEGACY_SACK_BITS: usize = 512;
/// Receiver reorder buffer capacity in packets (~2.35 MiB at 1152 B/pkt), supporting
/// ~310+ Mbps over 60 ms WAN links when paired with compact SACK range blocks.
const REORDER_CAP: usize = 2048;
/// Soft cap on contiguous decoded bytes buffered in `ReliableReceiver::ready_bytes`.
const READY_BYTES_CAP: usize = 256 * 1024;

/// Congestion window bounds (in packets).
const INIT_CWND: f64 = 16.0;
const MIN_CWND: f64 = 6.0;
const MAX_CWND: f64 = 2048.0;
const INIT_SSTHRESH: f64 = 1024.0;

const MIN_PTO: Duration = Duration::from_millis(90);
const MAX_PTO: Duration = Duration::from_millis(1500);
const INIT_PTO: Duration = Duration::from_millis(250);
const PEER_SILENCE_TIMEOUT: Duration = Duration::from_secs(20);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);
const ZERO_WINDOW_PROBE_INTERVAL: Duration = Duration::from_millis(150);
const DELAYED_ACK_INTERVAL: Duration = Duration::from_millis(10);
const ACK_EVERY_N_PACKETS: u32 = 4;
const ACK_EVERY_N_OOO: u32 = 2;
const MAX_WAIT_SLICE: Duration = Duration::from_millis(15);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CtrlMessage {
    pub kind: u8,
    pub arg0: u64,
    pub arg1: u64,
    pub extra: Vec<u8>,
}

#[derive(Clone, Debug)]
struct AckPacket {
    cum_ack: u64,
    rwnd_pkts: u32,
    echo_ts_us: u32,
    sack: [u64; 8],
    /// True when the peer supports extended SACK range blocks (`REORDER_CAP = 2048`).
    has_ext: bool,
    sack_range_count: usize,
    /// `(start_offset_from_cum_plus_one, run_len)` contiguous received ranges.
    sack_ranges: [(u16, u16); MAX_SACK_RANGES],
}

impl AckPacket {
    fn encode(&self, out: &mut [u8; ACK_MAX_LEN]) -> usize {
        out[0] = PKT_ACK;
        out[1..9].copy_from_slice(&self.cum_ack.to_le_bytes());
        out[9..13].copy_from_slice(&self.rwnd_pkts.to_le_bytes());
        out[13..17].copy_from_slice(&self.echo_ts_us.to_le_bytes());
        for (i, w) in self.sack.iter().enumerate() {
            let off = 17 + i * 8;
            out[off..off + 8].copy_from_slice(&w.to_le_bytes());
        }
        let mut pos = ACK_BASE_LEN;
        if self.has_ext {
            let count = self.sack_range_count.min(MAX_SACK_RANGES);
            out[pos] = ACK_EXT_MAGIC;
            out[pos + 1] = count as u8;
            pos += 2;
            for &(start, len) in &self.sack_ranges[..count] {
                out[pos..pos + 2].copy_from_slice(&start.to_le_bytes());
                out[pos + 2..pos + 4].copy_from_slice(&len.to_le_bytes());
                pos += 4;
            }
        }
        pos
    }

    fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < ACK_BASE_LEN || buf[0] != PKT_ACK {
            return None;
        }
        let cum_ack = u64::from_le_bytes(buf[1..9].try_into().ok()?);
        let rwnd_pkts = u32::from_le_bytes(buf[9..13].try_into().ok()?);
        let echo_ts_us = u32::from_le_bytes(buf[13..17].try_into().ok()?);
        let mut sack = [0u64; 8];
        for (i, w) in sack.iter_mut().enumerate() {
            let off = 17 + i * 8;
            *w = u64::from_le_bytes(buf[off..off + 8].try_into().ok()?);
        }
        let mut has_ext = false;
        let mut sack_range_count = 0usize;
        let mut sack_ranges = [(0u16, 0u16); MAX_SACK_RANGES];
        if buf.len() >= ACK_BASE_LEN + 2 && buf[ACK_BASE_LEN] == ACK_EXT_MAGIC {
            has_ext = true;
            let count = (buf[ACK_BASE_LEN + 1] as usize).min(MAX_SACK_RANGES);
            let mut pos = ACK_BASE_LEN + 2;
            for slot in sack_ranges.iter_mut().take(count) {
                if pos + 4 > buf.len() {
                    break;
                }
                let start = u16::from_le_bytes(buf[pos..pos + 2].try_into().ok()?);
                let len = u16::from_le_bytes(buf[pos + 2..pos + 4].try_into().ok()?);
                *slot = (start, len);
                sack_range_count += 1;
                pos += 4;
            }
        }
        Some(Self {
            cum_ack,
            rwnd_pkts,
            echo_ts_us,
            sack,
            has_ext,
            sack_range_count,
            sack_ranges,
        })
    }

    #[inline]
    fn has_any_sack(&self) -> bool {
        if self.has_ext && self.sack_range_count > 0 {
            return true;
        }
        self.sack.iter().any(|&w| w != 0)
    }
}

pub fn encode_ctrl(msg: &CtrlMessage) -> Vec<u8> {
    let extra_len = msg.extra.len().min(MAX_CTRL_EXTRA);
    let mut out = Vec::with_capacity(CTRL_HEADER_LEN + extra_len);
    out.push(PKT_CTRL);
    out.push(msg.kind);
    out.extend_from_slice(&msg.arg0.to_le_bytes());
    out.extend_from_slice(&msg.arg1.to_le_bytes());
    out.extend_from_slice(&(extra_len as u16).to_le_bytes());
    out.extend_from_slice(&msg.extra[..extra_len]);
    out
}

pub fn decode_ctrl(buf: &[u8]) -> Option<CtrlMessage> {
    if buf.len() < CTRL_HEADER_LEN || buf[0] != PKT_CTRL {
        return None;
    }
    let kind = buf[1];
    let arg0 = u64::from_le_bytes(buf[2..10].try_into().ok()?);
    let arg1 = u64::from_le_bytes(buf[10..18].try_into().ok()?);
    let extra_len = u16::from_le_bytes(buf[18..20].try_into().ok()?) as usize;
    if extra_len > MAX_CTRL_EXTRA || buf.len() < CTRL_HEADER_LEN + extra_len {
        return None;
    }
    Some(CtrlMessage {
        kind,
        arg0,
        arg1,
        extra: buf[CTRL_HEADER_LEN..CTRL_HEADER_LEN + extra_len].to_vec(),
    })
}

fn encode_data(seq: u64, flags: u8, payload: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(DATA_HEADER_LEN + payload.len());
    out.push(PKT_DATA);
    out.extend_from_slice(&seq.to_le_bytes());
    out.push(flags);
    out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    out.extend_from_slice(payload);
}

fn decode_data(buf: &[u8]) -> Option<(u64, u8, &[u8])> {
    if buf.len() < DATA_HEADER_LEN || buf[0] != PKT_DATA {
        return None;
    }
    let seq = u64::from_le_bytes(buf[1..9].try_into().ok()?);
    let flags = buf[9];
    let len = u16::from_le_bytes(buf[10..12].try_into().ok()?) as usize;
    if len > DATA_CHUNK_SIZE || buf.len() < DATA_HEADER_LEN + len {
        return None;
    }
    Some((seq, flags, &buf[DATA_HEADER_LEN..DATA_HEADER_LEN + len]))
}

#[derive(Debug)]
pub enum TransportError {
    Stopped,
    PausedByPeer,
    PeerAborted(String),
    Timeout,
    Io(String),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => write!(f, "Transfer stopped"),
            Self::PausedByPeer => write!(f, "Paused by peer"),
            Self::PeerAborted(r) if !r.is_empty() => write!(f, "{r}"),
            Self::PeerAborted(_) => write!(f, "Cancelled by peer"),
            Self::Timeout => write!(f, "Connection timed out"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Token-bucket pacer used for both dynamic congestion-window pacing and
/// optional user-configured byte-rate caps.
struct TokenPacer {
    tokens: f64,
    last: Instant,
}

impl TokenPacer {
    fn new(initial_burst: f64) -> Self {
        Self { tokens: initial_burst, last: Instant::now() }
    }

    fn take_or_delay(&mut self, bytes: usize, rate_bps: f64, max_burst: f64) -> Option<Duration> {
        if rate_bps <= 0.0 || !rate_bps.is_finite() {
            return None;
        }
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        let cap = max_burst.max(bytes as f64);
        self.tokens = (self.tokens + dt * rate_bps).min(cap);
        let need = bytes as f64;
        if self.tokens >= need {
            self.tokens -= need;
            None
        } else {
            let deficit = need - self.tokens;
            let wait_s = (deficit / rate_bps).clamp(0.0005, 0.05);
            Some(Duration::from_secs_f64(wait_s))
        }
    }
}

struct InFlight {
    packet: Vec<u8>,
    payload_len: usize,
    /// True for file payload bytes; false for manifest / framing headers so
    /// `bytes_acked` reports accurate file payload progress.
    is_payload: bool,
    sent_at: Instant,
    /// Monotonic transmission order assigned on every initial send AND every retransmit.
    tx_num: u64,
    retransmitted: bool,
    sacked: bool,
    lost: bool,
}

/// High-resolution socket + timer waiter.
///
/// On Windows, `WSAPoll` quantizes timeouts to the legacy 15.6 ms system timer tick,
/// capping paced UDP throughput. Using `WSAEventSelect` + `CreateWaitableTimerExW`
/// (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) + `WaitForMultipleObjects` gives ~0.5 ms
/// pacing precision without raising process-wide timer interrupts (`timeBeginPeriod`).
#[cfg(target_os = "windows")]
struct HighResWait {
    /// Holds the `MediaSocket` alive so `sock_raw` cannot be closed before `Drop` runs `WSAEventSelect`.
    _sock: Arc<MediaSocket>,
    sock_raw: windows::Win32::Networking::WinSock::SOCKET,
    sock_event: windows::Win32::Networking::WinSock::WSAEVENT,
    timer: windows::Win32::Foundation::HANDLE,
}

#[cfg(target_os = "windows")]
impl HighResWait {
    fn new(sock: &Arc<MediaSocket>) -> Option<Self> {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock::{
            WSACloseEvent, WSACreateEvent, WSAEventSelect, FD_READ, SOCKET,
        };
        use windows::Win32::System::Threading::{
            CreateWaitableTimerExW, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
        };

        let sock_raw = SOCKET(sock.raw_socket().as_raw_socket() as usize);
        let sock_event = unsafe { WSACreateEvent() }.ok()?;
        let rc = unsafe { WSAEventSelect(sock_raw, Some(sock_event), FD_READ as i32) };
        if rc != 0 {
            unsafe {
                let _ = WSACloseEvent(sock_event);
            }
            return None;
        }
        let timer = match unsafe {
            CreateWaitableTimerExW(
                None,
                windows_core::PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        } {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    let _ = WSAEventSelect(sock_raw, None, 0);
                    let _ = WSACloseEvent(sock_event);
                }
                return None;
            }
        };
        Some(Self { _sock: Arc::clone(sock), sock_raw, sock_event, timer })
    }

    fn wait_socket(&self, dur: Duration) {
        use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows::Win32::Networking::WinSock::WSAResetEvent;
        use windows::Win32::System::Threading::{SetWaitableTimer, WaitForMultipleObjects, INFINITE};

        let clamped = dur.min(MAX_WAIT_SLICE);
        if clamped.is_zero() {
            return;
        }
        let ticks_100ns = (clamped.as_nanos() / 100).clamp(1, i64::MAX as u128) as i64;
        let due = -ticks_100ns;
        if unsafe { SetWaitableTimer(self.timer, &due, 0, None, None, false) }.is_err() {
            std::thread::sleep(clamped.min(Duration::from_millis(2)));
            return;
        }
        let handles = [HANDLE(self.sock_event.0 as *mut std::ffi::c_void), self.timer];
        let res = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        if res == WAIT_OBJECT_0 {
            unsafe {
                let _ = WSAResetEvent(self.sock_event);
            }
        }
    }

    fn sleep(&self, dur: Duration) {
        use windows::Win32::System::Threading::{SetWaitableTimer, WaitForSingleObject, INFINITE};

        let clamped = dur.min(MAX_WAIT_SLICE);
        if clamped.is_zero() {
            return;
        }
        let ticks_100ns = (clamped.as_nanos() / 100).clamp(1, i64::MAX as u128) as i64;
        let due = -ticks_100ns;
        if unsafe { SetWaitableTimer(self.timer, &due, 0, None, None, false) }.is_ok() {
            unsafe {
                let _ = WaitForSingleObject(self.timer, INFINITE);
            }
        } else {
            std::thread::sleep(clamped);
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for HighResWait {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Networking::WinSock::{WSACloseEvent, WSAEventSelect};
        unsafe {
            let _ = WSAEventSelect(self.sock_raw, None, 0);
            let _ = WSACloseEvent(self.sock_event);
            let _ = CloseHandle(self.timer);
        }
    }
}

#[cfg(not(target_os = "windows"))]
struct HighResWait {
    waker: Waker,
}

#[cfg(not(target_os = "windows"))]
impl HighResWait {
    fn new(_sock: &Arc<MediaSocket>) -> Option<Self> {
        Some(Self { waker: Waker::new().ok()? })
    }

    fn wait_socket(&self, sock: &MediaSocket, dur: Duration) {
        let clamped = dur.min(MAX_WAIT_SLICE);
        if clamped.is_zero() {
            return;
        }
        let _ = udp_recv::wait(sock, &self.waker, Some(clamped));
    }

    fn sleep(&self, dur: Duration) {
        let clamped = dur.min(MAX_WAIT_SLICE);
        if !clamped.is_zero() {
            std::thread::sleep(clamped);
        }
    }
}

fn wait_socket(sock: &MediaSocket, waiter: Option<&HighResWait>, dur: Duration) {
    let clamped = dur.min(MAX_WAIT_SLICE);
    if clamped.is_zero() {
        return;
    }
    if let Some(w) = waiter {
        #[cfg(target_os = "windows")]
        {
            let _ = sock;
            w.wait_socket(clamped);
        }
        #[cfg(not(target_os = "windows"))]
        {
            w.wait_socket(sock, clamped);
        }
    } else {
        std::thread::sleep(clamped.min(Duration::from_millis(2)));
    }
}

fn sleep_paced(waiter: Option<&HighResWait>, dur: Duration) {
    let clamped = dur.min(MAX_WAIT_SLICE);
    if clamped.is_zero() {
        return;
    }
    if let Some(w) = waiter {
        w.sleep(clamped);
    } else {
        std::thread::sleep(clamped);
    }
}

#[inline]
fn record_acked_tx_in(top3: &mut [u64; 3], tx_num: u64) {
    if tx_num > top3[0] {
        top3[2] = top3[1];
        top3[1] = top3[0];
        top3[0] = tx_num;
    } else if tx_num > top3[1] && tx_num != top3[0] {
        top3[2] = top3[1];
        top3[1] = tx_num;
    } else if tx_num > top3[2] && tx_num != top3[0] && tx_num != top3[1] {
        top3[2] = tx_num;
    }
}

/// Sender half of a reliable P2P byte stream over `MediaSocket::Sealed`.
pub struct ReliableSender {
    sock: Arc<MediaSocket>,
    waiter: Option<HighResWait>,
    recv_errors: RecvErrors,
    self_id: String,
    stop: Arc<AtomicBool>,
    upload_limit_bps: Arc<AtomicU64>,
    pacer: TokenPacer,
    next_seq: u64,
    tx_counter: u64,
    /// Top 3 largest `tx_num` values acknowledged so far (descending).
    /// A packet `info` has `>= 3` packets transmitted after it acknowledged iff
    /// `top3_acked_tx[2] > info.tx_num`, and `>= 1` iff `top3_acked_tx[0] > info.tx_num`.
    top3_acked_tx: [u64; 3],
    unacked: BTreeMap<u64, InFlight>,
    inflight_unsacked: usize,
    retransmit_queue: VecDeque<u64>,
    free_pkts: Vec<Vec<u8>>,
    cwnd: f64,
    ssthresh: f64,
    rwnd_pkts: u32,
    peer_reorder_cap: u64,
    srtt_s: Option<f64>,
    latest_rtt_s: Option<f64>,
    rttvar_s: f64,
    pto_backoff: u32,
    /// `tx_counter` snapshot when entering congestion recovery; cuts `cwnd` at most once per RTT.
    recovery_end_tx: u64,
    highest_sacked_seq: Option<u64>,
    last_rx: Instant,
    last_keepalive: Instant,
    last_zwp: Instant,
    epoch: Instant,
    recv_buf: Vec<u8>,
    pending_ctrl: VecDeque<CtrlMessage>,
    /// Cumulative file payload bytes acknowledged (excluding framing/manifest headers).
    pub bytes_acked: u64,
}

impl ReliableSender {
    pub fn new(
        sock: Arc<MediaSocket>,
        self_id: String,
        stop: Arc<AtomicBool>,
        upload_limit_bps: Arc<AtomicU64>,
    ) -> Self {
        let now = Instant::now();
        let _ = sock.set_nonblocking(true);
        let waiter = HighResWait::new(&sock);
        Self {
            sock,
            waiter,
            recv_errors: RecvErrors::new("p2p-tx"),
            self_id,
            stop,
            upload_limit_bps,
            pacer: TokenPacer::new((4 * SEND_CHUNK_SIZE) as f64),
            next_seq: 0,
            tx_counter: 0,
            top3_acked_tx: [0; 3],
            unacked: BTreeMap::new(),
            inflight_unsacked: 0,
            retransmit_queue: VecDeque::new(),
            free_pkts: Vec::with_capacity(64),
            cwnd: INIT_CWND,
            ssthresh: INIT_SSTHRESH,
            rwnd_pkts: REORDER_CAP as u32,
            peer_reorder_cap: LEGACY_SACK_BITS as u64,
            srtt_s: None,
            latest_rtt_s: None,
            rttvar_s: 0.0,
            pto_backoff: 0,
            recovery_end_tx: 0,
            highest_sacked_seq: None,
            last_rx: now,
            last_keepalive: now,
            last_zwp: now,
            epoch: now,
            recv_buf: vec![0u8; RECV_BUF_SIZE],
            pending_ctrl: VecDeque::new(),
            bytes_acked: 0,
        }
    }

    #[inline]
    fn record_acked_tx(&mut self, tx_num: u64) {
        record_acked_tx_in(&mut self.top3_acked_tx, tx_num);
    }

    /// Time since the peer last sent any authenticated packet, including PING
    /// keepalives reflected internally by `MediaSocket::recv`.
    #[inline]
    fn peer_silence(&self) -> Duration {
        self.last_rx.elapsed().min(self.sock.last_rx_age())
    }

    #[inline]
    fn recycle_pkt(&mut self, pkt: Vec<u8>) {
        if self.free_pkts.len() < 256 {
            self.free_pkts.push(pkt);
        }
    }

    /// Seed initial RTT from the hole-punch probe so pacing starts calibrated
    /// on the very first flight.
    pub fn seed_rtt(&mut self, rtt: Duration) {
        if self.srtt_s.is_none() {
            let r = rtt.as_secs_f64().clamp(0.0005, 2.0);
            self.srtt_s = Some(r);
            self.latest_rtt_s = Some(r);
            self.rttvar_s = r * 0.5;
        }
    }

    /// Wait for the receiver's initial `CTRL_HELLO_RESUME`.
    /// `timeout` acts as a peer-silence timeout (refreshed by PING keepalives while
    /// the receiver hashes a multi-GB `.part` prefix), bounded by an overall ceiling.
    pub fn wait_for_ctrl(&mut self, expected_kind: u8, timeout: Duration) -> Result<CtrlMessage, TransportError> {
        const CTRL_WALL_CEILING: Duration = Duration::from_secs(600);
        let wall_deadline = Instant::now() + CTRL_WALL_CEILING;
        loop {
            if let Some(pos) = self.pending_ctrl.iter().position(|c| c.kind == expected_kind) {
                return Ok(self.pending_ctrl.remove(pos).unwrap());
            }
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            if !self.drain_incoming()? {
                let silence = self.peer_silence();
                let now = Instant::now();
                if silence > timeout || now >= wall_deadline {
                    return Err(TransportError::Timeout);
                }
                let rem = timeout
                    .saturating_sub(silence)
                    .min(wall_deadline.saturating_duration_since(now));
                wait_socket(&self.sock, self.waiter.as_ref(), rem);
                self.drain_incoming()?;
            }
            self.maybe_keepalive();
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn send_keepalive_if_due(&mut self) {
        self.maybe_keepalive();
    }

    pub fn send_ctrl(&self, msg: &CtrlMessage) {
        let bytes = encode_ctrl(msg);
        let _ = self.sock.send(&bytes);
    }

    /// Write framing / manifest control bytes (not counted toward file payload `bytes_acked`).
    pub fn write_control(
        &mut self,
        data: &[u8],
        fin_last: bool,
    ) -> Result<(), TransportError> {
        self.write_stream(data, fin_last, false, |_| {})
    }

    /// Write file payload `data` into the reliable stream, blocking as needed for congestion/flow
    /// control and speed caps, calling `on_progress` with cumulative ACKed payload bytes.
    pub fn write_all(
        &mut self,
        data: &[u8],
        fin_last: bool,
        on_progress: impl FnMut(u64),
    ) -> Result<(), TransportError> {
        self.write_stream(data, fin_last, true, on_progress)
    }

    fn write_stream(
        &mut self,
        mut data: &[u8],
        fin_last: bool,
        is_payload: bool,
        mut on_progress: impl FnMut(u64),
    ) -> Result<(), TransportError> {
        if data.is_empty() && fin_last {
            return self.enqueue_chunk(&[], FLAG_FIN, is_payload, &mut on_progress);
        }
        while !data.is_empty() {
            let take = data.len().min(SEND_CHUNK_SIZE);
            let is_last = take == data.len();
            let flags = if fin_last && is_last { FLAG_FIN } else { 0 };
            self.enqueue_chunk(&data[..take], flags, is_payload, &mut on_progress)?;
            data = &data[take..];
        }
        Ok(())
    }

    /// Wait until all queued packets are ACKed and receiver sends `CTRL_BATCH_COMPLETE`.
    /// Returns the optional 32-byte Dual Self-HMAC `done_tag` attached by the receiver
    /// after SHA-256 verification and atomic rename on disk.
    pub fn finish(&mut self, mut on_progress: impl FnMut(u64)) -> Result<Option<[u8; 32]>, TransportError> {
        while !self.unacked.is_empty() {
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            let got = self.drain_incoming()?;
            on_progress(self.bytes_acked);
            self.check_timeouts();
            if self.peer_silence() > PEER_SILENCE_TIMEOUT {
                return Err(TransportError::Timeout);
            }
            if let Some(delay) = self.drive_retransmits()? {
                wait_socket(&self.sock, self.waiter.as_ref(), delay);
                continue;
            }
            if !got && !self.unacked.is_empty() {
                self.maybe_keepalive();
                self.maybe_zero_window_probe();
                let wait = self.time_until_next_timer().unwrap_or(MAX_WAIT_SLICE);
                wait_socket(&self.sock, self.waiter.as_ref(), wait);
            }
        }
        on_progress(self.bytes_acked);
        // Wait for receiver's BATCH_COMPLETE confirmation (SHA-256 verified + renamed).
        let wall_deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(ctrl) = self.pending_ctrl.iter().find(|c| c.kind == CTRL_BATCH_COMPLETE) {
                let tag: Option<[u8; 32]> = ctrl.extra.as_slice().try_into().ok();
                return Ok(tag);
            }
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            if !self.drain_incoming()? {
                let silence = self.peer_silence();
                let now = Instant::now();
                if silence > PEER_SILENCE_TIMEOUT || now >= wall_deadline {
                    return Err(TransportError::Timeout);
                }
                let rem = PEER_SILENCE_TIMEOUT
                    .saturating_sub(silence)
                    .min(wall_deadline.saturating_duration_since(now));
                wait_socket(&self.sock, self.waiter.as_ref(), rem);
            }
            self.maybe_keepalive();
        }
    }

    fn effective_window(&self) -> usize {
        if self.rwnd_pkts == 0 {
            return 0;
        }
        let cwnd = self.cwnd.floor().max(MIN_CWND) as usize;
        cwnd.min(self.rwnd_pkts as usize)
    }

    /// True if we have room in both `effective_window()` and the receiver's
    /// SACK/reorder window (`next_seq - oldest_unacked < peer_reorder_cap`).
    fn can_send_new(&self) -> bool {
        let win = self.effective_window();
        if win == 0 || self.inflight_unsacked >= win {
            return false;
        }
        if let Some((&oldest, _)) = self.unacked.first_key_value() {
            if self.next_seq.saturating_sub(oldest) >= self.peer_reorder_cap {
                return false;
            }
        }
        true
    }

    /// Current pacing rate (bytes/sec) and max burst (bytes), combining
    /// dynamic congestion-window pacing with any user upload cap.
    fn pacing_params(&self) -> (f64, f64) {
        let rtt_s = self.srtt_s.unwrap_or(0.050).clamp(0.0002, 1.0);
        let gain = if self.cwnd < self.ssthresh { 2.0 } else { 1.25 };
        let cwnd_bps = (gain * self.cwnd * (SEND_CHUNK_SIZE as f64) / rtt_s).max(256.0 * 1024.0);
        let user_cap = self.upload_limit_bps.load(Ordering::Relaxed);
        if user_cap > 0 && (user_cap as f64) < cwnd_bps {
            let cap = user_cap as f64;
            let burst = (cap * 0.05).clamp((4 * SEND_CHUNK_SIZE) as f64, 32.0 * 1024.0);
            (cap, burst)
        } else {
            // Scale burst to ~2 ms of the pacing rate (clamped 4..64 packets) so
            // 0.5-1 ms OS timer wakes never discard earned pacing tokens on fast WAN/LAN.
            let burst = (cwnd_bps * 0.002)
                .clamp((4 * SEND_CHUNK_SIZE) as f64, (64 * SEND_CHUNK_SIZE) as f64);
            (cwnd_bps, burst)
        }
    }

    fn current_pto(&self) -> Duration {
        let base = match self.srtt_s {
            Some(srtt) => srtt + (4.0 * self.rttvar_s).max(0.025) + 0.020,
            None => INIT_PTO.as_secs_f64(),
        };
        let scaled = base * (1u64 << self.pto_backoff.min(4)) as f64;
        Duration::from_secs_f64(scaled).clamp(MIN_PTO, MAX_PTO)
    }

    fn loss_delay(&self) -> Duration {
        let srtt = self.srtt_s.unwrap_or(0.050);
        let latest = self.latest_rtt_s.unwrap_or(srtt);
        Duration::from_secs_f64((1.125 * srtt.max(latest)).max(0.012))
    }

    /// Compute the earliest pending PTO or RACK loss timer across all unsacked packets.
    fn time_until_next_timer(&self) -> Option<Duration> {
        let now = Instant::now();
        let pto = self.current_pto();
        let loss_delay = self.loss_delay();
        let highest_acked_tx = self.top3_acked_tx[0];
        let rack_armed = self.highest_sacked_seq.is_some();
        let zero_win = self.rwnd_pkts == 0;
        let mut earliest: Option<Duration> = None;

        for info in self.unacked.values() {
            if !info.sacked && !info.lost {
                let elapsed = now.duration_since(info.sent_at);
                // Match `check_timeouts()`'s exact predicates: RACK only runs when
                // `highest_sacked_seq.is_some()`, and PTO is skipped while zero-windowed.
                let rack_rem = (rack_armed && highest_acked_tx > info.tx_num)
                    .then(|| loss_delay.saturating_sub(elapsed));
                let rem = if zero_win {
                    rack_rem
                } else {
                    let pto_rem = pto.saturating_sub(elapsed);
                    Some(match rack_rem {
                        Some(r) => pto_rem.min(r),
                        None => pto_rem,
                    })
                };
                if let Some(r) = rem {
                    earliest = Some(earliest.map_or(r, |e| e.min(r)));
                    if r.is_zero() {
                        break;
                    }
                }
            }
        }
        if zero_win {
            let zwp_rem = ZERO_WINDOW_PROBE_INTERVAL.saturating_sub(self.last_zwp.elapsed());
            earliest = Some(earliest.map_or(zwp_rem, |e| e.min(zwp_rem)));
        }
        earliest
    }

    fn maybe_zero_window_probe(&mut self) {
        if self.rwnd_pkts == 0 && self.last_zwp.elapsed() >= ZERO_WINDOW_PROBE_INTERVAL {
            self.last_zwp = Instant::now();
            self.send_ctrl(&CtrlMessage {
                kind: CTRL_WINDOW_PROBE,
                arg0: self.next_seq,
                arg1: 0,
                extra: Vec::new(),
            });
        }
    }

    /// Send queued retransmissions through the pacer before any new data.
    /// Returns `Some(delay)` if the pacer needs to wait before the next send.
    fn drive_retransmits(&mut self) -> Result<Option<Duration>, TransportError> {
        while let Some(&seq) = self.retransmit_queue.front() {
            let Some(pkt_len) = self
                .unacked
                .get(&seq)
                .filter(|info| !info.sacked)
                .map(|info| info.payload_len.max(1))
            else {
                self.retransmit_queue.pop_front();
                continue;
            };
            let (rate, burst) = self.pacing_params();
            if let Some(delay) = self.pacer.take_or_delay(pkt_len, rate, burst) {
                return Ok(Some(delay));
            }
            self.retransmit_queue.pop_front();
            if let Some(info) = self.unacked.get_mut(&seq) {
                if !info.sacked {
                    self.sock
                        .send(&info.packet)
                        .map_err(|e| TransportError::Io(format!("UDP resend failed: {e}")))?;
                    self.tx_counter += 1;
                    info.tx_num = self.tx_counter;
                    info.sent_at = Instant::now();
                    info.retransmitted = true;
                    if info.lost {
                        info.lost = false;
                        self.inflight_unsacked += 1;
                    }
                }
            }
        }
        Ok(None)
    }

    fn enqueue_chunk(
        &mut self,
        payload: &[u8],
        flags: u8,
        is_payload: bool,
        on_progress: &mut impl FnMut(u64),
    ) -> Result<(), TransportError> {
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            let got = self.drain_incoming()?;
            on_progress(self.bytes_acked);
            self.check_timeouts();
            if self.peer_silence() > PEER_SILENCE_TIMEOUT {
                return Err(TransportError::Timeout);
            }
            // Priority 1: drain any queued retransmissions (paced).
            if let Some(delay) = self.drive_retransmits()? {
                wait_socket(&self.sock, self.waiter.as_ref(), delay);
                continue;
            }
            // Priority 2: respect congestion, receiver, and SACK windows.
            if !self.can_send_new() {
                self.maybe_keepalive();
                self.maybe_zero_window_probe();
                if !got {
                    let wait = self.time_until_next_timer().unwrap_or(MAX_WAIT_SLICE);
                    wait_socket(&self.sock, self.waiter.as_ref(), wait);
                }
                continue;
            }
            // Priority 3: pace outgoing new data.
            let (rate, burst) = self.pacing_params();
            if let Some(delay) = self.pacer.take_or_delay(payload.len().max(1), rate, burst) {
                wait_socket(&self.sock, self.waiter.as_ref(), delay);
                continue;
            }
            let seq = self.next_seq;
            self.next_seq += 1;
            self.tx_counter += 1;
            let mut pkt = self
                .free_pkts
                .pop()
                .unwrap_or_else(|| Vec::with_capacity(DATA_HEADER_LEN + SEND_CHUNK_SIZE));
            encode_data(seq, flags, payload, &mut pkt);
            self.sock
                .send(&pkt)
                .map_err(|e| TransportError::Io(format!("UDP send failed: {e}")))?;
            self.unacked.insert(
                seq,
                InFlight {
                    packet: pkt,
                    payload_len: payload.len(),
                    is_payload,
                    sent_at: Instant::now(),
                    tx_num: self.tx_counter,
                    retransmitted: false,
                    sacked: false,
                    lost: false,
                },
            );
            self.inflight_unsacked += 1;
            return Ok(());
        }
    }

    /// Drain all currently queued incoming packets without blocking.
    /// Returns `true` if at least one packet was received.
    fn drain_incoming(&mut self) -> Result<bool, TransportError> {
        let mut got_any = false;
        let mut rx_buf = std::mem::take(&mut self.recv_buf);
        let res = (|| -> Result<(), TransportError> {
            for _ in 0..128 {
                match self.sock.recv_in_place(&mut rx_buf) {
                    Ok(range) if !range.is_empty() => {
                        got_any = true;
                        self.recv_errors.ok();
                        self.last_rx = Instant::now();
                        self.handle_packet(&rx_buf[range])?;
                    }
                    Ok(_) => break,
                    Err(e) if udp_recv::is_idle(&e) => {
                        self.recv_errors.ok();
                        break;
                    }
                    Err(e) => {
                        self.recv_errors.handle(&e);
                        break;
                    }
                }
            }
            Ok(())
        })();
        self.recv_buf = rx_buf;
        res?;
        Ok(got_any)
    }

    fn handle_packet(&mut self, pkt: &[u8]) -> Result<(), TransportError> {
        if pkt.is_empty() {
            return Ok(());
        }
        match pkt[0] {
            PKT_ACK => {
                if let Some(ack) = AckPacket::decode(pkt) {
                    self.on_ack(ack);
                }
            }
            PKT_CTRL => {
                if let Some(ctrl) = decode_ctrl(pkt) {
                    if ctrl.kind == CTRL_PAUSE {
                        return Err(TransportError::PausedByPeer);
                    }
                    if ctrl.kind == CTRL_ABORT {
                        let reason = String::from_utf8_lossy(&ctrl.extra).into_owned();
                        return Err(TransportError::PeerAborted(reason));
                    }
                    self.pending_ctrl.push_back(ctrl);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Shared congestion-recovery window cut (RFC 9002 §7.3.2): cuts `cwnd` at most once per
    /// recovery epoch (`max_lost_tx > recovery_end_tx`).
    fn on_congestion_event(&mut self, max_lost_tx: u64) {
        if max_lost_tx > self.recovery_end_tx {
            self.recovery_end_tx = self.tx_counter;
            self.ssthresh = (self.cwnd * 0.7).max(8.0);
            self.cwnd = self.ssthresh;
        }
    }

    fn on_ack(&mut self, ack: AckPacket) {
        self.rwnd_pkts = ack.rwnd_pkts;
        if ack.has_ext {
            self.peer_reorder_cap = REORDER_CAP as u64;
        }
        let now = Instant::now();
        let mut newly_acked: u32 = 0;
        let mut rtt_sample: Option<Duration> = None;

        // 1. Cumulative ACK removes all packets < cum_ack in O(k) with 0 allocations.
        // Only sample RTT for packets that were NEITHER retransmitted NOR previously SACKed.
        while self
            .unacked
            .first_key_value()
            .is_some_and(|(&seq, _)| seq < ack.cum_ack)
        {
            let (_, info) = self.unacked.pop_first().unwrap();
            if !info.sacked {
                if !info.lost {
                    self.inflight_unsacked = self.inflight_unsacked.saturating_sub(1);
                }
                newly_acked += 1;
                if info.is_payload {
                    self.bytes_acked += info.payload_len as u64;
                }
                self.record_acked_tx(info.tx_num);
                if !info.retransmitted {
                    rtt_sample = Some(now.duration_since(info.sent_at));
                }
            }
            self.recycle_pkt(info.packet);
        }

        // 2. Apply SACKs only when the ACK actually carries SACK info (skips O(W) scan on
        //    the lossless fast path!).
        let has_sacks = ack.has_any_sack();
        if has_sacks {
            if ack.has_ext && ack.sack_range_count > 0 {
                for &(start_off, run_len) in &ack.sack_ranges[..ack.sack_range_count] {
                    let lo = ack.cum_ack.saturating_add(1).saturating_add(start_off as u64);
                    let hi = lo.saturating_add(run_len as u64);
                    for (&seq, info) in self.unacked.range_mut(lo..hi) {
                        if !info.sacked {
                            if !info.lost {
                                self.inflight_unsacked = self.inflight_unsacked.saturating_sub(1);
                            }
                            info.sacked = true;
                            info.lost = false;
                            newly_acked += 1;
                            if info.is_payload {
                                self.bytes_acked += info.payload_len as u64;
                            }
                            if !info.retransmitted {
                                rtt_sample = Some(now.duration_since(info.sent_at));
                            }
                            record_acked_tx_in(&mut self.top3_acked_tx, info.tx_num);
                        }
                        self.highest_sacked_seq =
                            Some(self.highest_sacked_seq.map_or(seq, |h| h.max(seq)));
                    }
                }
            }
            // Also scan the legacy 512-bit bitmap when extended ranges were absent or full
            // (extreme fragmentation can saturate 32 ranges while still fitting in the bitmap).
            if !ack.has_ext || ack.sack_range_count == 0 || ack.sack_range_count == MAX_SACK_RANGES {
                let lo = ack.cum_ack.saturating_add(1);
                let hi = lo.saturating_add(LEGACY_SACK_BITS as u64);
                for (&seq, info) in self.unacked.range_mut(lo..hi) {
                    let off = (seq - lo) as usize;
                    if (ack.sack[off / 64] >> (off % 64)) & 1 == 1 {
                        if !info.sacked {
                            if !info.lost {
                                self.inflight_unsacked = self.inflight_unsacked.saturating_sub(1);
                            }
                            info.sacked = true;
                            info.lost = false;
                            newly_acked += 1;
                            if info.is_payload {
                                self.bytes_acked += info.payload_len as u64;
                            }
                            if !info.retransmitted {
                                rtt_sample = Some(now.duration_since(info.sent_at));
                            }
                            record_acked_tx_in(&mut self.top3_acked_tx, info.tx_num);
                        }
                        self.highest_sacked_seq =
                            Some(self.highest_sacked_seq.map_or(seq, |h| h.max(seq)));
                    }
                }
            }
        }

        // Update RTT at most once per ACK using the freshest un-retransmitted sample.
        if let Some(sample) = rtt_sample {
            self.update_rtt(sample);
        }

        // Prune `highest_sacked_seq` once cumulative ACK passes it.
        if let Some(h) = self.highest_sacked_seq {
            if ack.cum_ack > h {
                self.highest_sacked_seq = None;
            }
        }

        if newly_acked > 0 {
            self.pto_backoff = 0;
        }

        // 3. Fast path: if no packets are SACKed above cum_ack, skip loss detection scan completely.
        if self.highest_sacked_seq.is_none() {
            if newly_acked > 0 {
                if self.cwnd < self.ssthresh {
                    self.cwnd = (self.cwnd + newly_acked as f64).min(MAX_CWND);
                } else {
                    self.cwnd = (self.cwnd + (newly_acked as f64) / self.cwnd).min(MAX_CWND);
                }
            }
            return;
        }

        // 4. RFC 9002 transmission-ordered SACK packet-threshold + RACK time-threshold.
        //    Using `tx_num` instead of raw `seq` ensures a retransmitted packet is NEVER
        //    falsely re-declared lost by older SACKed packets that preceded its retransmission.
        let loss_delay = self.loss_delay();
        let top1_tx = self.top3_acked_tx[0];
        let top3_tx = self.top3_acked_tx[2];
        let mut newly_lost: Vec<u64> = Vec::new();
        let mut max_lost_tx: u64 = 0;

        for (&seq, info) in self.unacked.iter_mut() {
            if info.sacked || info.lost {
                continue;
            }
            let by_count = top3_tx > info.tx_num;
            let by_time = top1_tx > info.tx_num && now.duration_since(info.sent_at) >= loss_delay;
            if by_count || by_time {
                info.lost = true;
                self.inflight_unsacked = self.inflight_unsacked.saturating_sub(1);
                newly_lost.push(seq);
                max_lost_tx = max_lost_tx.max(info.tx_num);
            }
        }

        if !newly_lost.is_empty() {
            // Already ordered oldest-seq first to unblock head-of-line quickly.
            for seq in newly_lost {
                self.retransmit_queue.push_back(seq);
            }
            self.on_congestion_event(max_lost_tx);
        } else if newly_acked > 0 {
            // Normal slow-start / congestion-avoidance growth.
            if self.cwnd < self.ssthresh {
                self.cwnd = (self.cwnd + newly_acked as f64).min(MAX_CWND);
            } else {
                self.cwnd = (self.cwnd + (newly_acked as f64) / self.cwnd).min(MAX_CWND);
            }
        }
    }

    fn update_rtt(&mut self, sample: Duration) {
        let r = sample.as_secs_f64().clamp(0.0005, 3.0);
        self.latest_rtt_s = Some(r);
        match self.srtt_s {
            None => {
                self.srtt_s = Some(r);
                self.rttvar_s = r * 0.5;
            }
            Some(srtt) => {
                self.rttvar_s = 0.75 * self.rttvar_s + 0.25 * (srtt - r).abs();
                self.srtt_s = Some(0.875 * srtt + 0.125 * r);
            }
        }
    }

    fn check_timeouts(&mut self) {
        let now = Instant::now();

        // First: time-based RACK scan in case a packet transmitted after an unsacked packet
        // was SACKed earlier and no newer ACK has arrived since `loss_delay` elapsed.
        if self.highest_sacked_seq.is_some() {
            let loss_delay = self.loss_delay();
            let top1_tx = self.top3_acked_tx[0];
            let mut rack_lost = Vec::new();
            let mut max_lost_tx: u64 = 0;
            for (&seq, info) in self.unacked.iter_mut() {
                if !info.sacked
                    && !info.lost
                    && top1_tx > info.tx_num
                    && now.duration_since(info.sent_at) >= loss_delay
                {
                    info.lost = true;
                    self.inflight_unsacked = self.inflight_unsacked.saturating_sub(1);
                    rack_lost.push(seq);
                    max_lost_tx = max_lost_tx.max(info.tx_num);
                }
            }
            if !rack_lost.is_empty() {
                for seq in rack_lost {
                    self.retransmit_queue.push_back(seq);
                }
                self.on_congestion_event(max_lost_tx);
                return;
            }
        }

        // Second: Probe Timeout (PTO) for tail loss or complete flight loss.
        // Skip PTO retransmits / cwnd collapse while receiver advertises a zero window
        // (e.g. download rate cap); `maybe_zero_window_probe` handles window reopening.
        if self.rwnd_pkts == 0 {
            return;
        }
        let pto = self.current_pto();
        let max_probe = if self.pto_backoff == 0 {
            2
        } else {
            self.effective_window().clamp(2, 8)
        };
        let mut timed_out = Vec::new();
        for (&seq, info) in self.unacked.iter_mut() {
            if !info.sacked && !info.lost && now.duration_since(info.sent_at) >= pto {
                info.lost = true;
                self.inflight_unsacked = self.inflight_unsacked.saturating_sub(1);
                timed_out.push(seq);
                if timed_out.len() >= max_probe {
                    break;
                }
            }
        }
        if !timed_out.is_empty() {
            if self.pto_backoff >= 1 {
                self.ssthresh = (self.cwnd * 0.5).max(8.0);
                self.cwnd = MIN_CWND;
                self.recovery_end_tx = self.tx_counter;
            }
            self.pto_backoff = (self.pto_backoff + 1).min(4);
            for seq in timed_out {
                self.retransmit_queue.push_back(seq);
            }
        }
    }

    fn maybe_keepalive(&mut self) {
        if self.last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
            self.last_keepalive = Instant::now();
            let ts = self.epoch.elapsed().as_nanos() as u64;
            let ping = UdpAudioPacket::new_ping(&self.self_id, ts).to_bytes();
            let _ = self.sock.send(&ping);
        }
    }
}

/// Receiver half of a reliable P2P byte stream over `MediaSocket::Sealed`.
pub struct ReliableReceiver {
    sock: Arc<MediaSocket>,
    waiter: Option<HighResWait>,
    recv_errors: RecvErrors,
    self_id: String,
    stop: Arc<AtomicBool>,
    download_limit_bps: Arc<AtomicU64>,
    pacer: TokenPacer,
    next_expected: u64,
    fin_seq: Option<u64>,
    reorder: BTreeMap<u64, (u8, Vec<u8>)>,
    /// Recycled buffers for out-of-order packets (avoids per-packet alloc/free churn on lossy WANs).
    free_ooo: Vec<Vec<u8>>,
    ready_bytes: VecDeque<u8>,
    packets_since_ack: u32,
    ooo_since_ack: u32,
    last_rwnd_zero: bool,
    last_ack: Instant,
    last_rx: Instant,
    last_keepalive: Instant,
    epoch: Instant,
    recv_buf: Vec<u8>,
}

impl ReliableReceiver {
    pub fn new(
        sock: Arc<MediaSocket>,
        self_id: String,
        stop: Arc<AtomicBool>,
        download_limit_bps: Arc<AtomicU64>,
    ) -> Self {
        let now = Instant::now();
        let _ = sock.set_nonblocking(true);
        let waiter = HighResWait::new(&sock);
        Self {
            sock,
            waiter,
            recv_errors: RecvErrors::new("p2p-rx"),
            self_id,
            stop,
            download_limit_bps,
            pacer: TokenPacer::new(32.0 * 1024.0),
            next_expected: 0,
            fin_seq: None,
            reorder: BTreeMap::new(),
            free_ooo: Vec::with_capacity(64),
            ready_bytes: VecDeque::with_capacity(READY_BYTES_CAP),
            packets_since_ack: 0,
            ooo_since_ack: 0,
            last_rwnd_zero: false,
            last_ack: now,
            last_rx: now,
            last_keepalive: now,
            epoch: now,
            recv_buf: vec![0u8; RECV_BUF_SIZE],
        }
    }

    #[inline]
    fn peer_silence(&self) -> Duration {
        self.last_rx.elapsed().min(self.sock.last_rx_age())
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn send_keepalive_if_due(&mut self) {
        self.maybe_keepalive();
    }

    /// Pump a few non-blocking socket reads (so `MediaSocket` reflects the sender's PINGs)
    /// and emit our own keepalive if due while the receiver is waiting on slow disk flush/rename.
    pub fn pump_keepalives_nonblocking(&mut self) {
        let mut rx_buf = std::mem::take(&mut self.recv_buf);
        for _ in 0..8 {
            match self.sock.recv_in_place(&mut rx_buf) {
                Ok(range) if !range.is_empty() => {
                    self.last_rx = Instant::now();
                }
                _ => break,
            }
        }
        self.recv_buf = rx_buf;
        self.maybe_keepalive();
    }

    pub fn send_ctrl(&self, msg: &CtrlMessage) {
        let bytes = encode_ctrl(msg);
        let _ = self.sock.send(&bytes);
    }

    /// Send `CTRL_HELLO_RESUME` repeatedly until the first `DATA` packet arrives.
    pub fn handshake_hello(&mut self, hello: &CtrlMessage) -> Result<(), TransportError> {
        let mut last_send = Instant::now() - Duration::from_secs(1);
        while self.next_expected == 0 && self.reorder.is_empty() {
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            if last_send.elapsed() >= Duration::from_millis(120) {
                self.send_ctrl(hello);
                last_send = Instant::now();
            }
            self.pump_once()?;
            if self.next_expected == 0
                && self.reorder.is_empty()
                && self.peer_silence() > PEER_SILENCE_TIMEOUT
            {
                return Err(TransportError::Timeout);
            }
        }
        Ok(())
    }

    /// Drain control packets and reflect PINGs while `ready_bytes` is at cap (e.g. under a
    /// download rate cap), dropping excess out-of-window `DATA` so `CTRL_PAUSE`/`CTRL_ABORT`
    /// and window probes are honored immediately without unbounded memory growth.
    fn drain_ctrl_while_full(&mut self) -> Result<(), TransportError> {
        let mut rx_buf = std::mem::take(&mut self.recv_buf);
        let mut need_ack = false;
        let res = (|| -> Result<(), TransportError> {
            for _ in 0..32 {
                match self.sock.recv_in_place(&mut rx_buf) {
                    Ok(range) if !range.is_empty() => {
                        self.recv_errors.ok();
                        self.last_rx = Instant::now();
                        let pkt = &rx_buf[range];
                        if pkt[0] == PKT_CTRL {
                            if let Some(ctrl) = decode_ctrl(pkt) {
                                if ctrl.kind == CTRL_PAUSE {
                                    return Err(TransportError::PausedByPeer);
                                }
                                if ctrl.kind == CTRL_ABORT {
                                    let reason = String::from_utf8_lossy(&ctrl.extra).into_owned();
                                    return Err(TransportError::PeerAborted(reason));
                                }
                                if ctrl.kind == CTRL_WINDOW_PROBE {
                                    need_ack = true;
                                }
                            }
                        }
                    }
                    Ok(_) => break,
                    Err(e) if udp_recv::is_idle(&e) => {
                        self.recv_errors.ok();
                        break;
                    }
                    Err(e) => {
                        self.recv_errors.handle(&e);
                        break;
                    }
                }
            }
            Ok(())
        })();
        self.recv_buf = rx_buf;
        res?;
        if need_ack || self.last_ack.elapsed() >= Duration::from_millis(50) {
            self.flush_ack();
        }
        Ok(())
    }

    /// Read exactly `buf.len()` bytes from the ordered reliable stream.
    pub fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<(), TransportError> {
        while !buf.is_empty() {
            let cap = self.download_limit_bps.load(Ordering::Relaxed);
            if !self.ready_bytes.is_empty() {
                let n = buf.len().min(self.ready_bytes.len());
                let take = if cap > 0 { n.min(SEND_CHUNK_SIZE * 4) } else { n };
                if cap > 0 {
                    let max_burst = (cap as f64 * 0.1).max(32.0 * 1024.0);
                    if let Some(delay) = self.pacer.take_or_delay(take, cap as f64, max_burst) {
                        if self.stop.load(Ordering::Relaxed) {
                            return Err(TransportError::Stopped);
                        }
                        if self.ready_bytes.len() >= READY_BYTES_CAP {
                            // Buffer is full: drain CTRL/PINGs (dropping excess DATA) so
                            // pause/abort and window probes stay responsive, then sleep directly.
                            self.drain_ctrl_while_full()?;
                            self.maybe_keepalive();
                            sleep_paced(self.waiter.as_ref(), delay);
                        } else {
                            wait_socket(&self.sock, self.waiter.as_ref(), delay);
                            self.pump_nonblocking()?;
                        }
                        continue;
                    }
                }
                // Bulk slice copy out of VecDeque (1-2 memcpys instead of per-byte pop_front).
                let mut copied = 0;
                while copied < take {
                    let r = self
                        .ready_bytes
                        .read(&mut buf[copied..take])
                        .unwrap_or(0);
                    if r == 0 {
                        break;
                    }
                    copied += r;
                }
                buf = &mut buf[copied..];
                if self.last_rwnd_zero && self.ready_bytes.len() < READY_BYTES_CAP / 2 {
                    self.flush_ack();
                }
                continue;
            }
            if self.is_eof() {
                return Err(TransportError::Io("unexpected EOF on P2P stream".into()));
            }
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            self.pump_once()?;
            if self.ready_bytes.is_empty() && self.peer_silence() > PEER_SILENCE_TIMEOUT {
                return Err(TransportError::Timeout);
            }
        }
        Ok(())
    }

    /// Send final `BATCH_COMPLETE` confirmation bursts spread across ~300 ms so
    /// burst packet loss on WAN links doesn't drop every copy.
    /// Carries the receiver's optional 32-byte Dual Self-HMAC `done_tag` in `extra`.
    pub fn send_batch_complete(&mut self, receipt_tag: Option<[u8; 32]>) {
        let msg = CtrlMessage {
            kind: CTRL_BATCH_COMPLETE,
            arg0: self.next_expected,
            arg1: 0,
            extra: receipt_tag.map(|t| t.to_vec()).unwrap_or_default(),
        };
        for &wait_ms in &[0u64, 20, 60, 100, 120] {
            if wait_ms > 0 {
                if self.stop.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(wait_ms));
            }
            self.send_ack();
            self.send_ctrl(&msg);
        }
    }

    pub fn is_eof(&self) -> bool {
        self.fin_seq.is_some_and(|fin| self.next_expected > fin) && self.ready_bytes.is_empty()
    }

    fn flush_ack(&mut self) {
        self.send_ack();
        self.packets_since_ack = 0;
        self.ooo_since_ack = 0;
        self.last_ack = Instant::now();
    }

    fn maybe_keepalive(&mut self) {
        if self.last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
            self.last_keepalive = Instant::now();
            let ts = self.epoch.elapsed().as_nanos() as u64;
            let ping = UdpAudioPacket::new_ping(&self.self_id, ts).to_bytes();
            let _ = self.sock.send(&ping);
        }
    }

    fn process_incoming_packet(&mut self, pkt: &[u8]) -> Result<bool, TransportError> {
        let mut need_ack = false;
        if pkt[0] == PKT_DATA {
            if let Some((seq, flags, payload)) = decode_data(pkt) {
                if seq < self.next_expected {
                    need_ack = true;
                } else if seq == self.next_expected {
                    self.ready_bytes.extend(payload);
                    if (flags & FLAG_FIN) != 0 {
                        self.fin_seq = Some(seq);
                    }
                    self.next_expected += 1;
                    let mut filled_gap = false;
                    while let Some((f, mut p)) = self.reorder.remove(&self.next_expected) {
                        filled_gap = true;
                        self.ready_bytes.extend(&p);
                        if self.free_ooo.len() < 256 {
                            p.clear();
                            self.free_ooo.push(p);
                        }
                        if (f & FLAG_FIN) != 0 {
                            self.fin_seq = Some(self.next_expected);
                        }
                        self.next_expected += 1;
                    }
                    self.packets_since_ack += 1;
                    if filled_gap || (flags & FLAG_FIN) != 0 {
                        need_ack = true;
                    }
                } else if (seq - self.next_expected) <= REORDER_CAP as u64
                    && self.reorder.len() < REORDER_CAP
                {
                    if let std::collections::btree_map::Entry::Vacant(v) = self.reorder.entry(seq) {
                        let mut buf = self
                            .free_ooo
                            .pop()
                            .unwrap_or_else(|| Vec::with_capacity(SEND_CHUNK_SIZE));
                        buf.clear();
                        buf.extend_from_slice(payload);
                        v.insert((flags, buf));
                    }
                    self.ooo_since_ack += 1;
                }
            }
        } else if pkt[0] == PKT_CTRL {
            if let Some(ctrl) = decode_ctrl(pkt) {
                if ctrl.kind == CTRL_PAUSE {
                    return Err(TransportError::PausedByPeer);
                }
                if ctrl.kind == CTRL_ABORT {
                    let reason = String::from_utf8_lossy(&ctrl.extra).into_owned();
                    return Err(TransportError::PeerAborted(reason));
                }
                if ctrl.kind == CTRL_WINDOW_PROBE {
                    need_ack = true;
                }
            }
        }
        Ok(need_ack)
    }

    fn pump_nonblocking(&mut self) -> Result<bool, TransportError> {
        let mut got_any = false;
        let mut rx_buf = std::mem::take(&mut self.recv_buf);
        let res = (|| -> Result<(), TransportError> {
            for _ in 0..128 {
                if self.ready_bytes.len() >= READY_BYTES_CAP {
                    break;
                }
                match self.sock.recv_in_place(&mut rx_buf) {
                    Ok(range) if !range.is_empty() => {
                        got_any = true;
                        self.recv_errors.ok();
                        self.last_rx = Instant::now();
                        let immediate = self.process_incoming_packet(&rx_buf[range])?;
                        // Send ACKs continuously inside the drain loop so the sender's
                        // ACK clock and SACK loss detector stay smooth rather than
                        // getting compressed into 1 ACK per 128 packets.
                        if immediate
                            || self.packets_since_ack >= ACK_EVERY_N_PACKETS
                            || self.ooo_since_ack >= ACK_EVERY_N_OOO
                            || self.ready_bytes.len() >= READY_BYTES_CAP
                        {
                            self.flush_ack();
                        }
                    }
                    Ok(_) => break,
                    Err(e) if udp_recv::is_idle(&e) => {
                        self.recv_errors.ok();
                        break;
                    }
                    Err(e) => {
                        self.recv_errors.handle(&e);
                        break;
                    }
                }
            }
            Ok(())
        })();
        self.recv_buf = rx_buf;
        res?;
        if self.ooo_since_ack > 0
            || (self.packets_since_ack > 0 && self.last_ack.elapsed() >= DELAYED_ACK_INTERVAL)
        {
            self.flush_ack();
        }
        self.maybe_keepalive();
        Ok(got_any)
    }

    fn pump_once(&mut self) -> Result<(), TransportError> {
        let got_any = self.pump_nonblocking()?;
        if !got_any && self.ready_bytes.is_empty() {
            let wait = if self.packets_since_ack > 0 {
                DELAYED_ACK_INTERVAL.saturating_sub(self.last_ack.elapsed())
            } else {
                MAX_WAIT_SLICE
            };
            wait_socket(&self.sock, self.waiter.as_ref(), wait);
            self.pump_nonblocking()?;
        }
        Ok(())
    }

    fn send_ack(&mut self) {
        let mut sack = [0u64; 8];
        let mut sack_ranges = [(0u16, 0u16); MAX_SACK_RANGES];
        let mut sack_range_count = 0usize;

        let mut cur_start: Option<u16> = None;
        let mut cur_len: u16 = 0;

        for &seq in self.reorder.keys() {
            if seq > self.next_expected {
                let off = (seq - self.next_expected - 1) as usize;
                if off < LEGACY_SACK_BITS {
                    sack[off / 64] |= 1u64 << (off % 64);
                }
                if off < REORDER_CAP {
                    let off16 = off as u16;
                    match cur_start {
                        Some(s) if (s as u32 + cur_len as u32) == off as u32 && cur_len < u16::MAX => {
                            cur_len += 1;
                        }
                        Some(s) => {
                            if sack_range_count < MAX_SACK_RANGES {
                                sack_ranges[sack_range_count] = (s, cur_len);
                                sack_range_count += 1;
                            }
                            cur_start = Some(off16);
                            cur_len = 1;
                        }
                        None => {
                            cur_start = Some(off16);
                            cur_len = 1;
                        }
                    }
                }
            }
        }
        if let Some(s) = cur_start {
            if sack_range_count < MAX_SACK_RANGES {
                sack_ranges[sack_range_count] = (s, cur_len);
                sack_range_count += 1;
            }
        }

        let rwnd = if self.ready_bytes.len() >= READY_BYTES_CAP {
            0
        } else {
            let queued_pkts = self.ready_bytes.len() / SEND_CHUNK_SIZE;
            let used = self.reorder.len() + queued_pkts;
            REORDER_CAP.saturating_sub(used) as u32
        };
        self.last_rwnd_zero = rwnd == 0;
        let ack = AckPacket {
            cum_ack: self.next_expected,
            rwnd_pkts: rwnd,
            echo_ts_us: self.epoch.elapsed().as_micros() as u32,
            sack,
            has_ext: true,
            sack_range_count,
            sack_ranges,
        };
        let mut out = [0u8; ACK_MAX_LEN];
        let n = ack.encode(&mut out);
        let _ = self.sock.send(&out[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::media_socket::SocketKeys;
    use std::net::UdpSocket;

    fn mirrored_sockets() -> (Arc<MediaSocket>, Arc<MediaSocket>) {
        let ka = SocketKeys { tx_key: [0x11; 32], rx_key: [0x22; 32], tx_salt: [1; 4], rx_salt: [2; 4] };
        let kb = SocketKeys { tx_key: [0x22; 32], rx_key: [0x11; 32], tx_salt: [2; 4], rx_salt: [1; 4] };
        let a = Arc::new(MediaSocket::sealed(UdpSocket::bind("127.0.0.1:0").unwrap(), ka, "10"));
        let b = Arc::new(MediaSocket::sealed(UdpSocket::bind("127.0.0.1:0").unwrap(), kb, "20"));
        let a_addr = a.local_addr().unwrap();
        let b_addr = b.local_addr().unwrap();
        a.set_peer(b_addr);
        b.set_peer(a_addr);
        (a, b)
    }

    /// In-process WAN impairment proxy simulating international links
    /// (e.g. Germany <-> Turkey: 60 ms RTT, packet loss, and jitter/reordering).
    struct WanProxy {
        a_sock: Arc<MediaSocket>,
        b_sock: Arc<MediaSocket>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl WanProxy {
        fn start(one_way_ms: u64, drop_every_n: u64) -> Self {
            let ka = SocketKeys { tx_key: [0x11; 32], rx_key: [0x22; 32], tx_salt: [1; 4], rx_salt: [2; 4] };
            let kb = SocketKeys { tx_key: [0x22; 32], rx_key: [0x11; 32], tx_salt: [2; 4], rx_salt: [1; 4] };
            let a_raw = UdpSocket::bind("127.0.0.1:0").unwrap();
            let b_raw = UdpSocket::bind("127.0.0.1:0").unwrap();
            let p_a = UdpSocket::bind("127.0.0.1:0").unwrap();
            let p_b = UdpSocket::bind("127.0.0.1:0").unwrap();
            let a_addr = a_raw.local_addr().unwrap();
            let b_addr = b_raw.local_addr().unwrap();
            let pa_addr = p_a.local_addr().unwrap();
            let pb_addr = p_b.local_addr().unwrap();
            p_a.set_nonblocking(true).unwrap();
            p_b.set_nonblocking(true).unwrap();

            let a_sock = Arc::new(MediaSocket::sealed(a_raw, ka, "10"));
            let b_sock = Arc::new(MediaSocket::sealed(b_raw, kb, "20"));
            a_sock.set_peer(pa_addr);
            b_sock.set_peer(pb_addr);

            let stop = Arc::new(AtomicBool::new(false));
            let stop_c = stop.clone();
            let handle = std::thread::spawn(move || {
                let mut q_ab: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
                let mut q_ba: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
                let mut buf = [0u8; RECV_BUF_SIZE];
                let mut pkt_count: u64 = 0;
                let delay = Duration::from_millis(one_way_ms);
                while !stop_c.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    let mut activity = false;
                    while let Ok((n, _)) = p_a.recv_from(&mut buf) {
                        activity = true;
                        pkt_count += 1;
                        if drop_every_n > 0 && pkt_count % drop_every_n == 0 {
                            continue;
                        }
                        q_ab.push_back((now + delay, buf[..n].to_vec()));
                    }
                    while let Ok((n, _)) = p_b.recv_from(&mut buf) {
                        activity = true;
                        q_ba.push_back((now + delay, buf[..n].to_vec()));
                    }
                    while q_ab.front().is_some_and(|(t, _)| *t <= now) {
                        let (_, pkt) = q_ab.pop_front().unwrap();
                        let _ = p_b.send_to(&pkt, b_addr);
                        activity = true;
                    }
                    while q_ba.front().is_some_and(|(t, _)| *t <= now) {
                        let (_, pkt) = q_ba.pop_front().unwrap();
                        let _ = p_a.send_to(&pkt, a_addr);
                        activity = true;
                    }
                    if !activity {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            });
            Self { a_sock, b_sock, stop, handle: Some(handle) }
        }
    }

    impl Drop for WanProxy {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn reliable_loopback_multi_megabyte_stream() {
        let (sa, sb) = mirrored_sockets();
        let stop = Arc::new(AtomicBool::new(false));
        let limit = Arc::new(AtomicU64::new(0));
        // 2 MiB deterministic pattern
        let payload: Vec<u8> = (0usize..(2 * 1024 * 1024)).map(|i| (i.wrapping_mul(31) & 0xFF) as u8).collect();
        let expected = payload.clone();

        let stop_tx = stop.clone();
        let limit_tx = limit.clone();
        let tx_thread = std::thread::spawn(move || {
            let mut tx = ReliableSender::new(sa, "10".into(), stop_tx, limit_tx);
            let hello = tx.wait_for_ctrl(CTRL_HELLO_RESUME, Duration::from_secs(5)).unwrap();
            assert_eq!(hello.arg0, 0);
            tx.write_all(&payload, true, |_| {}).unwrap();
            tx.finish(|_| {}).unwrap();
        });

        let mut rx = ReliableReceiver::new(sb, "20".into(), stop, limit);
        rx.handshake_hello(&CtrlMessage { kind: CTRL_HELLO_RESUME, arg0: 0, arg1: 0, extra: vec![] })
            .unwrap();
        let mut received = vec![0u8; expected.len()];
        rx.read_exact(&mut received).unwrap();
        rx.send_batch_complete(None);
        tx_thread.join().unwrap();

        assert_eq!(received, expected);
    }

    #[test]
    fn wan_60ms_rtt_with_3pct_loss_stays_fast_and_does_not_poison_rtt() {
        // Simulates Germany <-> Turkey (~60 ms RTT) with ~3.3% packet loss (1 in 30).
        // Previously this collapsed to ~562 B/s (minutes for 188 KiB) due to RTT
        // poisoning + broken SACK dup_sacks. With RACK + pacing + clean RTT, 512 KiB
        // must complete in well under 4 seconds with srtt staying realistic (< 300 ms).
        let proxy = WanProxy::start(30, 30);
        let stop = Arc::new(AtomicBool::new(false));
        let limit = Arc::new(AtomicU64::new(0));
        let payload: Vec<u8> = (0usize..(512 * 1024)).map(|i| (i.wrapping_mul(19) & 0xFF) as u8).collect();
        let expected = payload.clone();

        let sa = proxy.a_sock.clone();
        let sb = proxy.b_sock.clone();
        let stop_tx = stop.clone();
        let limit_tx = limit.clone();

        let started = Instant::now();
        let tx_thread = std::thread::spawn(move || {
            let mut tx = ReliableSender::new(sa, "10".into(), stop_tx, limit_tx);
            tx.seed_rtt(Duration::from_millis(60));
            let _ = tx.wait_for_ctrl(CTRL_HELLO_RESUME, Duration::from_secs(5)).unwrap();
            tx.write_all(&payload, true, |_| {}).unwrap();
            tx.finish(|_| {}).unwrap();
            tx.srtt_s.unwrap_or(0.0)
        });

        let mut rx = ReliableReceiver::new(sb, "20".into(), stop, limit);
        rx.handshake_hello(&CtrlMessage { kind: CTRL_HELLO_RESUME, arg0: 0, arg1: 0, extra: vec![] })
            .unwrap();
        let mut received = vec![0u8; expected.len()];
        rx.read_exact(&mut received).unwrap();
        rx.send_batch_complete(None);
        let final_srtt = tx_thread.join().unwrap();
        let elapsed = started.elapsed();

        assert_eq!(received, expected);
        assert!(
            elapsed < Duration::from_secs(4),
            "512 KiB over 60ms RTT + 3.3% loss took {:?} (expected < 4s)",
            elapsed
        );
        assert!(
            final_srtt < 0.30,
            "srtt was poisoned to {:.3}s (expected < 0.30s)",
            final_srtt
        );
    }

    #[test]
    fn wan_60ms_rtt_burst_loss_and_upload_cap_respected() {
        // Simulates 60 ms RTT with periodic 3-packet burst drops AND a 256 KiB/s
        // upload cap to verify both burst recovery and live speed limiting.
        let proxy = WanProxy::start(30, 25);
        let stop = Arc::new(AtomicBool::new(false));
        let upload_limit = Arc::new(AtomicU64::new(256 * 1024));
        let download_limit = Arc::new(AtomicU64::new(0));
        let payload: Vec<u8> = (0usize..(256 * 1024)).map(|i| (i.wrapping_mul(23) & 0xFF) as u8).collect();
        let expected = payload.clone();

        let sa = proxy.a_sock.clone();
        let sb = proxy.b_sock.clone();
        let stop_tx = stop.clone();
        let started = Instant::now();
        let tx_thread = std::thread::spawn(move || {
            let mut tx = ReliableSender::new(sa, "10".into(), stop_tx, upload_limit);
            let _ = tx.wait_for_ctrl(CTRL_HELLO_RESUME, Duration::from_secs(5)).unwrap();
            tx.write_all(&payload, true, |_| {}).unwrap();
            tx.finish(|_| {}).unwrap();
            tx.srtt_s.unwrap_or(0.0)
        });

        let mut rx = ReliableReceiver::new(sb, "20".into(), stop, download_limit);
        rx.handshake_hello(&CtrlMessage { kind: CTRL_HELLO_RESUME, arg0: 0, arg1: 0, extra: vec![] })
            .unwrap();
        let mut received = vec![0u8; expected.len()];
        rx.read_exact(&mut received).unwrap();
        rx.send_batch_complete(None);
        let final_srtt = tx_thread.join().unwrap();
        let elapsed = started.elapsed();

        assert_eq!(received, expected);
        // 256 KiB at 256 KiB/s should take >= ~0.85s (with initial burst) and < 4s.
        assert!(
            elapsed >= Duration::from_millis(700) && elapsed < Duration::from_secs(4),
            "256 KiB capped at 256 KiB/s took {:?}",
            elapsed
        );
        assert!(final_srtt < 0.30, "srtt was poisoned to {:.3}s", final_srtt);
    }

    #[test]
    fn pause_ctrl_stops_receiver_cleanly() {
        let (sa, sb) = mirrored_sockets();
        let stop = Arc::new(AtomicBool::new(false));
        let limit = Arc::new(AtomicU64::new(0));

        let stop_tx = stop.clone();
        let limit_tx = limit.clone();
        let tx_thread = std::thread::spawn(move || {
            let mut tx = ReliableSender::new(sa, "10".into(), stop_tx, limit_tx);
            let _ = tx.wait_for_ctrl(CTRL_HELLO_RESUME, Duration::from_secs(5)).unwrap();
            tx.write_all(&vec![0xAAu8; 4096], false, |_| {}).unwrap();
            tx.send_ctrl(&CtrlMessage { kind: CTRL_PAUSE, arg0: 0, arg1: 0, extra: vec![] });
        });

        let mut rx = ReliableReceiver::new(sb, "20".into(), stop, limit);
        let err = match rx.handshake_hello(&CtrlMessage { kind: CTRL_HELLO_RESUME, arg0: 0, arg1: 0, extra: vec![] }) {
            Ok(()) => {
                let mut buf = vec![0u8; 8192];
                rx.read_exact(&mut buf).unwrap_err()
            }
            Err(e) => e,
        };
        tx_thread.join().unwrap();
        assert!(matches!(err, TransportError::PausedByPeer));
    }

    #[test]
    fn retransmit_does_not_trigger_sack_storm_or_cwnd_collapse() {
        let (sa, _sb) = mirrored_sockets();
        let stop = Arc::new(AtomicBool::new(false));
        let limit = Arc::new(AtomicU64::new(0));
        let mut tx = ReliableSender::new(sa, "10".into(), stop, limit);
        tx.cwnd = 40.0;
        tx.ssthresh = 100.0;

        let now = Instant::now();
        // Simulate 6 sent packets (seqs 0..6, tx_nums 1..=6).
        for seq in 0..6u64 {
            tx.tx_counter += 1;
            tx.unacked.insert(
                seq,
                InFlight {
                    packet: vec![PKT_DATA; 32],
                    payload_len: 1000,
                    is_payload: true,
                    sent_at: now,
                    tx_num: tx.tx_counter,
                    retransmitted: false,
                    sacked: false,
                    lost: false,
                },
            );
            tx.inflight_unsacked += 1;
        }
        tx.next_seq = 6;

        // ACK 1: seq 0 missing, seqs 1, 2, 3 SACKed -> seq 0 declared lost ONCE, cwnd cut once (40 -> 28).
        let mut ack1 = AckPacket {
            cum_ack: 0,
            rwnd_pkts: 512,
            echo_ts_us: 0,
            sack: [0; 8],
            has_ext: true,
            sack_range_count: 1,
            sack_ranges: [(0, 0); MAX_SACK_RANGES],
        };
        ack1.sack_ranges[0] = (0, 3); // seqs 1, 2, 3
        tx.on_ack(ack1);
        assert_eq!(tx.retransmit_queue.len(), 1);
        assert_eq!(tx.retransmit_queue[0], 0);
        let cwnd_after_first = tx.cwnd;
        assert!((cwnd_after_first - 28.0).abs() < 0.01);

        // Retransmit seq 0 (assigns tx_num = 7, clears lost).
        tx.drive_retransmits().unwrap();
        assert!(tx.retransmit_queue.is_empty());
        assert_eq!(tx.unacked.get(&0).unwrap().tx_num, 7);

        // ACK 2 arrives 1 ms later with seq 4 also SACKed (tx_num = 5 < 7).
        // Must NOT re-declare seq 0 lost or cut cwnd again!
        let mut ack2 = AckPacket {
            cum_ack: 0,
            rwnd_pkts: 512,
            echo_ts_us: 0,
            sack: [0; 8],
            has_ext: true,
            sack_range_count: 1,
            sack_ranges: [(0, 0); MAX_SACK_RANGES],
        };
        ack2.sack_ranges[0] = (0, 4); // seqs 1..=4
        tx.on_ack(ack2);
        assert!(tx.retransmit_queue.is_empty(), "retransmit must not re-queue on older SACKs");
        assert!(tx.cwnd >= cwnd_after_first, "cwnd must not collapse on same-epoch ACKs");
    }

    #[test]
    fn download_cap_enforces_backpressure_without_unbounded_buffer() {
        let (sa, sb) = mirrored_sockets();
        let stop = Arc::new(AtomicBool::new(false));
        let tx_limit = Arc::new(AtomicU64::new(0));
        let rx_limit = Arc::new(AtomicU64::new(256 * 1024));
        let payload: Vec<u8> = (0usize..(256 * 1024)).map(|i| (i & 0xFF) as u8).collect();
        let expected = payload.clone();

        let stop_tx = stop.clone();
        let tx_thread = std::thread::spawn(move || {
            let mut tx = ReliableSender::new(sa, "10".into(), stop_tx, tx_limit);
            let _ = tx.wait_for_ctrl(CTRL_HELLO_RESUME, Duration::from_secs(5)).unwrap();
            tx.write_all(&payload, true, |_| {}).unwrap();
            tx.finish(|_| {}).unwrap();
        });

        let started = Instant::now();
        let mut rx = ReliableReceiver::new(sb, "20".into(), stop, rx_limit);
        rx.handshake_hello(&CtrlMessage { kind: CTRL_HELLO_RESUME, arg0: 0, arg1: 0, extra: vec![] })
            .unwrap();
        let mut received = vec![0u8; expected.len()];
        rx.read_exact(&mut received).unwrap();
        let max_ready = rx.ready_bytes.len();
        rx.send_batch_complete(None);
        tx_thread.join().unwrap();

        assert_eq!(received, expected);
        assert!(max_ready <= READY_BYTES_CAP + SEND_CHUNK_SIZE * 4);
        assert!(
            started.elapsed() >= Duration::from_millis(650),
            "download cap 256 KiB/s finished too quickly: {:?}",
            started.elapsed()
        );
    }
}
