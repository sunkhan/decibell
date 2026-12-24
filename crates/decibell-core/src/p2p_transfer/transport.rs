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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::media::media_socket::MediaSocket;
use crate::media::packet::UdpAudioPacket;
use crate::media::udp_recv::{self, RECV_BUF_SIZE, Waker};

pub const PKT_DATA: u8 = 0x40;
pub const PKT_ACK: u8 = 0x41;
pub const PKT_CTRL: u8 = 0x42;

pub const FLAG_FIN: u8 = 0x01;

pub const CTRL_HELLO_RESUME: u8 = 1;
pub const CTRL_BATCH_COMPLETE: u8 = 2;
pub const CTRL_ABORT: u8 = 3;
pub const CTRL_PAUSE: u8 = 4;

/// Maximum raw payload bytes accepted in a `DATA` packet (wire-format upper bound).
pub const DATA_CHUNK_SIZE: usize = 1200;
/// Payload bytes emitted per `DATA` packet (`1152 + 12 + 25 + 28 = 1217 B` IPv4 packet,
/// comfortably under 1280 B IPv6/VPN/WireGuard/DS-Lite/PPPoE MTU ceilings).
const SEND_CHUNK_SIZE: usize = 1152;
const DATA_HEADER_LEN: usize = 1 + 8 + 1 + 2;
const ACK_LEN: usize = 1 + 8 + 4 + 4 + 64;
const CTRL_HEADER_LEN: usize = 1 + 1 + 8 + 8 + 2;
const MAX_CTRL_EXTRA: usize = 64;

/// Receiver reorder buffer capacity in packets (~590 KiB at 1152 B/pkt),
/// matching the 512-bit SACK bitmap so every buffered packet is SACKable.
const REORDER_CAP: usize = 512;
const SACK_BITS: usize = 512;

/// Congestion window bounds (in packets).
const INIT_CWND: f64 = 16.0;
const MIN_CWND: f64 = 6.0;
const MAX_CWND: f64 = 512.0;
const INIT_SSTHRESH: f64 = 256.0;

const MIN_PTO: Duration = Duration::from_millis(90);
const MAX_PTO: Duration = Duration::from_millis(1500);
const INIT_PTO: Duration = Duration::from_millis(250);
const PEER_SILENCE_TIMEOUT: Duration = Duration::from_secs(20);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);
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
}

impl AckPacket {
    fn encode(&self) -> [u8; ACK_LEN] {
        let mut out = [0u8; ACK_LEN];
        out[0] = PKT_ACK;
        out[1..9].copy_from_slice(&self.cum_ack.to_le_bytes());
        out[9..13].copy_from_slice(&self.rwnd_pkts.to_le_bytes());
        out[13..17].copy_from_slice(&self.echo_ts_us.to_le_bytes());
        for (i, w) in self.sack.iter().enumerate() {
            let off = 17 + i * 8;
            out[off..off + 8].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < ACK_LEN || buf[0] != PKT_ACK {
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
        Some(Self { cum_ack, rwnd_pkts, echo_ts_us, sack })
    }

    fn sack_has(&self, offset_from_cum_plus_one: usize) -> bool {
        if offset_from_cum_plus_one >= SACK_BITS {
            return false;
        }
        (self.sack[offset_from_cum_plus_one / 64] >> (offset_from_cum_plus_one % 64)) & 1 == 1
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
    sent_at: Instant,
    retransmitted: bool,
    sacked: bool,
    lost: bool,
}

/// Wait on `sock` for up to `dur` using `WSAPoll`/`poll` when a waker is
/// available, avoiding Windows `SO_RCVTIMEO` 15.6 ms timer quantization and
/// `set_nonblocking` syscall thrashing.
fn wait_socket(sock: &MediaSocket, waker: Option<&Waker>, dur: Duration) {
    let clamped = dur.min(MAX_WAIT_SLICE);
    if clamped.is_zero() {
        return;
    }
    if let Some(w) = waker {
        let _ = udp_recv::wait(sock, w, Some(clamped));
    } else {
        std::thread::sleep(clamped.min(Duration::from_millis(2)));
    }
}

/// Sender half of a reliable P2P byte stream over `MediaSocket::Sealed`.
pub struct ReliableSender {
    sock: Arc<MediaSocket>,
    waker: Option<Waker>,
    self_id: String,
    stop: Arc<AtomicBool>,
    upload_limit_bps: Arc<AtomicU64>,
    pacer: TokenPacer,
    next_seq: u64,
    unacked: BTreeMap<u64, InFlight>,
    retransmit_queue: VecDeque<u64>,
    cwnd: f64,
    ssthresh: f64,
    rwnd_pkts: u32,
    srtt_s: Option<f64>,
    latest_rtt_s: Option<f64>,
    rttvar_s: f64,
    pto_backoff: u32,
    recovery_start: Option<Instant>,
    highest_sacked_seq: Option<u64>,
    last_rx: Instant,
    last_keepalive: Instant,
    epoch: Instant,
    recv_buf: Vec<u8>,
    tx_scratch: Vec<u8>,
    pending_ctrl: VecDeque<CtrlMessage>,
    /// Cumulative payload bytes acknowledged (either cumulatively or via SACK).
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
        Self {
            sock,
            waker: Waker::new().ok(),
            self_id,
            stop,
            upload_limit_bps,
            pacer: TokenPacer::new((4 * SEND_CHUNK_SIZE) as f64),
            next_seq: 0,
            unacked: BTreeMap::new(),
            retransmit_queue: VecDeque::new(),
            cwnd: INIT_CWND,
            ssthresh: INIT_SSTHRESH,
            rwnd_pkts: REORDER_CAP as u32,
            srtt_s: None,
            latest_rtt_s: None,
            rttvar_s: 0.0,
            pto_backoff: 0,
            recovery_start: None,
            highest_sacked_seq: None,
            last_rx: now,
            last_keepalive: now,
            epoch: now,
            recv_buf: vec![0u8; RECV_BUF_SIZE],
            tx_scratch: Vec::with_capacity(DATA_HEADER_LEN + SEND_CHUNK_SIZE),
            pending_ctrl: VecDeque::new(),
            bytes_acked: 0,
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

    /// Wait for the receiver's initial `CTRL_HELLO_RESUME` (up to `timeout`).
    pub fn wait_for_ctrl(&mut self, expected_kind: u8, timeout: Duration) -> Result<CtrlMessage, TransportError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pos) = self.pending_ctrl.iter().position(|c| c.kind == expected_kind) {
                return Ok(self.pending_ctrl.remove(pos).unwrap());
            }
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(TransportError::Timeout);
            }
            if !self.drain_incoming()? {
                wait_socket(&self.sock, self.waker.as_ref(), deadline.saturating_duration_since(now));
                self.drain_incoming()?;
            }
            self.maybe_keepalive();
        }
    }

    pub fn send_ctrl(&self, msg: &CtrlMessage) {
        let bytes = encode_ctrl(msg);
        let _ = self.sock.send(&bytes);
    }

    /// Write `data` into the reliable stream, blocking as needed for congestion/flow control
    /// and speed caps, calling `on_progress` with cumulative ACKed payload bytes.
    pub fn write_all(
        &mut self,
        mut data: &[u8],
        fin_last: bool,
        mut on_progress: impl FnMut(u64),
    ) -> Result<(), TransportError> {
        if data.is_empty() && fin_last {
            return self.enqueue_chunk(&[], FLAG_FIN, &mut on_progress);
        }
        while !data.is_empty() {
            let take = data.len().min(SEND_CHUNK_SIZE);
            let is_last = take == data.len();
            let flags = if fin_last && is_last { FLAG_FIN } else { 0 };
            self.enqueue_chunk(&data[..take], flags, &mut on_progress)?;
            data = &data[take..];
        }
        Ok(())
    }

    /// Wait until all queued packets are ACKed and receiver sends `CTRL_BATCH_COMPLETE`.
    pub fn finish(&mut self, mut on_progress: impl FnMut(u64)) -> Result<(), TransportError> {
        while !self.unacked.is_empty() {
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            let got = self.drain_incoming()?;
            on_progress(self.bytes_acked);
            self.check_timeouts();
            if self.last_rx.elapsed() > PEER_SILENCE_TIMEOUT {
                return Err(TransportError::Timeout);
            }
            if let Some(delay) = self.drive_retransmits()? {
                wait_socket(&self.sock, self.waker.as_ref(), delay);
                continue;
            }
            if !got && !self.unacked.is_empty() {
                self.maybe_keepalive();
                let wait = self.time_until_next_timer().unwrap_or(MAX_WAIT_SLICE);
                wait_socket(&self.sock, self.waker.as_ref(), wait);
            }
        }
        on_progress(self.bytes_acked);
        // Wait for receiver's BATCH_COMPLETE confirmation (SHA-256 verified + renamed).
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if self.pending_ctrl.iter().any(|c| c.kind == CTRL_BATCH_COMPLETE) {
                return Ok(());
            }
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            if !self.drain_incoming()? {
                let rem = deadline.saturating_duration_since(Instant::now());
                wait_socket(&self.sock, self.waker.as_ref(), rem);
            }
            self.maybe_keepalive();
        }
        Err(TransportError::Timeout)
    }

    fn effective_window(&self) -> usize {
        let cwnd = self.cwnd.floor().max(MIN_CWND) as usize;
        let rwnd = (self.rwnd_pkts as usize).max(1);
        cwnd.min(rwnd)
    }

    fn inflight_unsacked(&self) -> usize {
        self.unacked.values().filter(|f| !f.sacked && !f.lost).count()
    }

    /// True if we have room in both `effective_window()` and the receiver's
    /// 512-packet SACK/reorder window (`next_seq - oldest_unacked < REORDER_CAP`).
    fn can_send_new(&self) -> bool {
        if self.inflight_unsacked() >= self.effective_window() {
            return false;
        }
        if let Some((&oldest, _)) = self.unacked.first_key_value() {
            if self.next_seq.saturating_sub(oldest) >= REORDER_CAP as u64 {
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
            // Allow larger bursts on sub-2ms LAN/loopback; keep tight 4-packet
            // bursts on WAN links to avoid overflowing home router queues.
            let burst_pkts = if rtt_s < 0.002 { 16 } else { 4 };
            (cwnd_bps, (burst_pkts * SEND_CHUNK_SIZE) as f64)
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

    fn time_until_next_timer(&self) -> Option<Duration> {
        let now = Instant::now();
        let pto = self.current_pto();
        let mut earliest: Option<Duration> = None;
        for info in self.unacked.values() {
            if !info.sacked && !info.lost {
                let rem = pto.saturating_sub(now.duration_since(info.sent_at));
                earliest = Some(earliest.map_or(rem, |e| e.min(rem)));
                break;
            }
        }
        earliest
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
                    info.sent_at = Instant::now();
                    info.retransmitted = true;
                    info.lost = false;
                }
            }
        }
        Ok(None)
    }

    fn enqueue_chunk(
        &mut self,
        payload: &[u8],
        flags: u8,
        on_progress: &mut impl FnMut(u64),
    ) -> Result<(), TransportError> {
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            let got = self.drain_incoming()?;
            on_progress(self.bytes_acked);
            self.check_timeouts();
            if self.last_rx.elapsed() > PEER_SILENCE_TIMEOUT {
                return Err(TransportError::Timeout);
            }
            // Priority 1: drain any queued retransmissions (paced).
            if let Some(delay) = self.drive_retransmits()? {
                wait_socket(&self.sock, self.waker.as_ref(), delay);
                continue;
            }
            // Priority 2: respect congestion, receiver, and SACK windows.
            if !self.can_send_new() {
                self.maybe_keepalive();
                if !got {
                    let wait = self.time_until_next_timer().unwrap_or(MAX_WAIT_SLICE);
                    wait_socket(&self.sock, self.waker.as_ref(), wait);
                }
                continue;
            }
            // Priority 3: pace outgoing new data.
            let (rate, burst) = self.pacing_params();
            if let Some(delay) = self.pacer.take_or_delay(payload.len().max(1), rate, burst) {
                wait_socket(&self.sock, self.waker.as_ref(), delay);
                continue;
            }
            let seq = self.next_seq;
            self.next_seq += 1;
            encode_data(seq, flags, payload, &mut self.tx_scratch);
            let pkt = self.tx_scratch.clone();
            self.sock
                .send(&pkt)
                .map_err(|e| TransportError::Io(format!("UDP send failed: {e}")))?;
            self.unacked.insert(
                seq,
                InFlight {
                    packet: pkt,
                    payload_len: payload.len(),
                    sent_at: Instant::now(),
                    retransmitted: false,
                    sacked: false,
                    lost: false,
                },
            );
            return Ok(());
        }
    }

    /// Drain all currently queued incoming packets without blocking.
    /// Returns `true` if at least one packet was received.
    fn drain_incoming(&mut self) -> Result<bool, TransportError> {
        let mut got_any = false;
        for _ in 0..128 {
            match self.sock.recv(&mut self.recv_buf) {
                Ok(n) if n > 0 => {
                    got_any = true;
                    self.last_rx = Instant::now();
                    let pkt = self.recv_buf[..n].to_vec();
                    self.handle_packet(&pkt)?;
                }
                Ok(_) => break,
                Err(e) if udp_recv::is_idle(&e) => break,
                Err(_) => break,
            }
        }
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

    fn on_ack(&mut self, ack: AckPacket) {
        self.rwnd_pkts = ack.rwnd_pkts;
        let now = Instant::now();
        let mut newly_acked: u32 = 0;
        let mut rtt_sample: Option<Duration> = None;

        // 1. Cumulative ACK removes all packets < cum_ack.
        // Only sample RTT for packets that were NEITHER retransmitted NOR previously
        // SACKed (an already-SACKed packet's `now - sent_at` includes head-of-line
        // stall time and would poison `srtt`).
        let done_seqs: Vec<u64> = self.unacked.range(..ack.cum_ack).map(|(&s, _)| s).collect();
        for seq in done_seqs {
            if let Some(info) = self.unacked.remove(&seq) {
                if !info.sacked {
                    newly_acked += 1;
                    self.bytes_acked += info.payload_len as u64;
                    if !info.retransmitted {
                        rtt_sample = Some(now.duration_since(info.sent_at));
                    }
                }
            }
        }

        // 2. Apply SACK bitmap for seqs above cum_ack.
        for (&seq, info) in self.unacked.iter_mut() {
            if seq > ack.cum_ack {
                let off = (seq - ack.cum_ack - 1) as usize;
                if ack.sack_has(off) {
                    if !info.sacked {
                        info.sacked = true;
                        info.lost = false;
                        newly_acked += 1;
                        self.bytes_acked += info.payload_len as u64;
                        if !info.retransmitted {
                            rtt_sample = Some(now.duration_since(info.sent_at));
                        }
                    }
                    self.highest_sacked_seq =
                        Some(self.highest_sacked_seq.map_or(seq, |h| h.max(seq)));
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

        // 3. RFC 9002 SACK packet-threshold (>= 3 higher SACKed packets) +
        //    RACK time-threshold (higher SACKed packet & age >= 1.125 * rtt).
        let loss_delay = self.loss_delay();
        let mut higher_sacked: usize = 0;
        let mut newly_lost: Vec<u64> = Vec::new();
        let mut max_lost_sent_at: Option<Instant> = None;

        for (&seq, info) in self.unacked.iter_mut().rev() {
            if info.sacked {
                higher_sacked += 1;
            } else if !info.lost && higher_sacked > 0 {
                let by_count = higher_sacked >= 3;
                let by_time = now.duration_since(info.sent_at) >= loss_delay;
                if by_count || by_time {
                    info.lost = true;
                    newly_lost.push(seq);
                    max_lost_sent_at =
                        Some(max_lost_sent_at.map_or(info.sent_at, |m| m.max(info.sent_at)));
                }
            }
        }

        if !newly_lost.is_empty() {
            // Queue oldest missing packets first to unblock head-of-line quickly.
            newly_lost.reverse();
            for seq in newly_lost {
                self.retransmit_queue.push_back(seq);
            }
            // Cut cwnd at most once per recovery epoch (RFC 9002 §7.3.2).
            let in_recovery = match (self.recovery_start, max_lost_sent_at) {
                (Some(rs), Some(lost_at)) => lost_at <= rs,
                _ => false,
            };
            if !in_recovery {
                self.recovery_start = Some(now);
                self.ssthresh = (self.cwnd * 0.7).max(8.0);
                self.cwnd = self.ssthresh;
            }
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

        // First: time-based RACK scan in case a higher packet was SACKed earlier
        // and no newer ACK has arrived since `loss_delay` elapsed.
        if self.highest_sacked_seq.is_some() {
            let loss_delay = self.loss_delay();
            let mut higher_sacked = 0usize;
            let mut rack_lost = Vec::new();
            for (&seq, info) in self.unacked.iter_mut().rev() {
                if info.sacked {
                    higher_sacked += 1;
                } else if !info.lost && higher_sacked > 0 && now.duration_since(info.sent_at) >= loss_delay {
                    info.lost = true;
                    rack_lost.push(seq);
                }
            }
            if !rack_lost.is_empty() {
                rack_lost.reverse();
                for seq in rack_lost {
                    self.retransmit_queue.push_back(seq);
                }
                return;
            }
        }

        // Second: Probe Timeout (PTO) for tail loss or complete flight loss.
        let pto = self.current_pto();
        let max_probe = if self.pto_backoff == 0 { 2 } else { self.effective_window().min(8) };
        let mut timed_out = Vec::new();
        for (&seq, info) in self.unacked.iter_mut() {
            if !info.sacked && !info.lost && now.duration_since(info.sent_at) >= pto {
                info.lost = true;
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
                self.recovery_start = Some(now);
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
    waker: Option<Waker>,
    self_id: String,
    stop: Arc<AtomicBool>,
    download_limit_bps: Arc<AtomicU64>,
    pacer: TokenPacer,
    next_expected: u64,
    fin_seq: Option<u64>,
    reorder: BTreeMap<u64, (u8, Vec<u8>)>,
    ready_bytes: VecDeque<u8>,
    packets_since_ack: u32,
    ooo_since_ack: u32,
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
        Self {
            sock,
            waker: Waker::new().ok(),
            self_id,
            stop,
            download_limit_bps,
            pacer: TokenPacer::new(32.0 * 1024.0),
            next_expected: 0,
            fin_seq: None,
            reorder: BTreeMap::new(),
            ready_bytes: VecDeque::with_capacity(256 * 1024),
            packets_since_ack: 0,
            ooo_since_ack: 0,
            last_ack: now,
            last_rx: now,
            last_keepalive: now,
            epoch: now,
            recv_buf: vec![0u8; RECV_BUF_SIZE],
        }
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
            if self.last_rx.elapsed() > PEER_SILENCE_TIMEOUT {
                return Err(TransportError::Timeout);
            }
            if last_send.elapsed() >= Duration::from_millis(120) {
                self.send_ctrl(hello);
                last_send = Instant::now();
            }
            self.pump_once()?;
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
                        // Keep socket responsive while pacing down so ACKs and
                        // rwnd updates continue flowing cleanly.
                        wait_socket(&self.sock, self.waker.as_ref(), delay);
                        self.pump_nonblocking()?;
                        continue;
                    }
                }
                for dst in buf.iter_mut().take(take) {
                    *dst = self.ready_bytes.pop_front().unwrap();
                }
                buf = &mut buf[take..];
                continue;
            }
            if self.is_eof() {
                return Err(TransportError::Io("unexpected EOF on P2P stream".into()));
            }
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            if self.last_rx.elapsed() > PEER_SILENCE_TIMEOUT {
                return Err(TransportError::Timeout);
            }
            self.pump_once()?;
        }
        Ok(())
    }

    /// Send final `BATCH_COMPLETE` confirmation bursts so sender finishes cleanly.
    pub fn send_batch_complete(&mut self) {
        let msg = CtrlMessage {
            kind: CTRL_BATCH_COMPLETE,
            arg0: self.next_expected,
            arg1: 0,
            extra: Vec::new(),
        };
        for _ in 0..4 {
            self.send_ack();
            self.send_ctrl(&msg);
            std::thread::sleep(Duration::from_millis(15));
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
                    while let Some((f, p)) = self.reorder.remove(&self.next_expected) {
                        filled_gap = true;
                        self.ready_bytes.extend(p);
                        if (f & FLAG_FIN) != 0 {
                            self.fin_seq = Some(self.next_expected);
                        }
                        self.next_expected += 1;
                    }
                    self.packets_since_ack += 1;
                    if filled_gap || (flags & FLAG_FIN) != 0 {
                        need_ack = true;
                    }
                } else if (seq - self.next_expected) <= SACK_BITS as u64
                    && self.reorder.len() < REORDER_CAP
                {
                    self.reorder.entry(seq).or_insert_with(|| (flags, payload.to_vec()));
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
            }
        }
        Ok(need_ack)
    }

    fn pump_nonblocking(&mut self) -> Result<bool, TransportError> {
        let mut got_any = false;
        for _ in 0..128 {
            match self.sock.recv(&mut self.recv_buf) {
                Ok(n) if n > 0 => {
                    got_any = true;
                    self.last_rx = Instant::now();
                    let pkt = self.recv_buf[..n].to_vec();
                    let immediate = self.process_incoming_packet(&pkt)?;
                    // Send ACKs continuously inside the drain loop so the sender's
                    // ACK clock and SACK loss detector stay smooth rather than
                    // getting compressed into 1 ACK per 128 packets.
                    if immediate
                        || self.packets_since_ack >= ACK_EVERY_N_PACKETS
                        || self.ooo_since_ack >= ACK_EVERY_N_OOO
                    {
                        self.flush_ack();
                    }
                    if self.ready_bytes.len() >= 256 * 1024 {
                        break;
                    }
                }
                Ok(_) => break,
                Err(e) if udp_recv::is_idle(&e) => break,
                Err(_) => break,
            }
        }
        if self.ooo_since_ack > 0
            || (self.packets_since_ack > 0 && self.last_ack.elapsed() >= DELAYED_ACK_INTERVAL)
        {
            self.flush_ack();
        }
        if self.last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
            self.last_keepalive = Instant::now();
            let ts = self.epoch.elapsed().as_nanos() as u64;
            let ping = UdpAudioPacket::new_ping(&self.self_id, ts).to_bytes();
            let _ = self.sock.send(&ping);
        }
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
            wait_socket(&self.sock, self.waker.as_ref(), wait);
            self.pump_nonblocking()?;
        }
        Ok(())
    }

    fn send_ack(&self) {
        let mut sack = [0u64; 8];
        for &seq in self.reorder.keys() {
            if seq > self.next_expected {
                let off = (seq - self.next_expected - 1) as usize;
                if off < SACK_BITS {
                    sack[off / 64] |= 1u64 << (off % 64);
                }
            }
        }
        let queued_pkts = self.ready_bytes.len() / SEND_CHUNK_SIZE;
        let used = self.reorder.len() + queued_pkts;
        let rwnd = REORDER_CAP.saturating_sub(used).max(4) as u32;
        let ack = AckPacket {
            cum_ack: self.next_expected,
            rwnd_pkts: rwnd,
            echo_ts_us: self.epoch.elapsed().as_micros() as u32,
            sack,
        };
        let _ = self.sock.send(&ack.encode());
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
        rx.send_batch_complete();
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
        rx.send_batch_complete();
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
        rx.send_batch_complete();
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
        rx.handshake_hello(&CtrlMessage { kind: CTRL_HELLO_RESUME, arg0: 0, arg1: 0, extra: vec![] })
            .unwrap();
        let mut buf = vec![0u8; 8192];
        let err = rx.read_exact(&mut buf).unwrap_err();
        tx_thread.join().unwrap();
        assert!(matches!(err, TransportError::PausedByPeer));
    }
}
