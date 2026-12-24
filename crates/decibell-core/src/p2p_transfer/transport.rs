//! Reliable, congestion-controlled, flow-controlled bulk UDP stream over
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

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::media::media_socket::MediaSocket;
use crate::media::packet::UdpAudioPacket;
use crate::media::udp_recv::RECV_BUF_SIZE;

pub const PKT_DATA: u8 = 0x40;
pub const PKT_ACK: u8 = 0x41;
pub const PKT_CTRL: u8 = 0x42;

pub const FLAG_FIN: u8 = 0x01;

pub const CTRL_HELLO_RESUME: u8 = 1;
pub const CTRL_BATCH_COMPLETE: u8 = 2;
pub const CTRL_ABORT: u8 = 3;
pub const CTRL_PAUSE: u8 = 4;

/// Maximum raw payload bytes per `DATA` packet (12 B header + 1200 B = 1212 B <= MAX_INNER).
pub const DATA_CHUNK_SIZE: usize = 1200;
const DATA_HEADER_LEN: usize = 1 + 8 + 1 + 2;
const ACK_LEN: usize = 1 + 8 + 4 + 4 + 64;
const CTRL_HEADER_LEN: usize = 1 + 1 + 8 + 8 + 2;
const MAX_CTRL_EXTRA: usize = 64;

/// Receiver reorder buffer capacity in packets (~614 KiB at 1200 B/pkt).
const REORDER_CAP: usize = 512;
const SACK_BITS: usize = 512;

/// Congestion window bounds (in packets).
const INIT_CWND: f64 = 16.0;
const MIN_CWND: f64 = 4.0;
const MAX_CWND: f64 = 1024.0;
const INIT_SSTHRESH: f64 = 512.0;

const MIN_RTO: Duration = Duration::from_millis(80);
const MAX_RTO: Duration = Duration::from_millis(3000);
const INIT_RTO: Duration = Duration::from_millis(250);
const PEER_SILENCE_TIMEOUT: Duration = Duration::from_secs(20);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);
const DELAYED_ACK_INTERVAL: Duration = Duration::from_millis(20);
const ACK_EVERY_N_PACKETS: u32 = 4;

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

/// Token-bucket pacer for optional upload/download byte-rate limits (0 = unlimited).
struct BytePacer {
    limit_bps: Arc<AtomicU64>,
    tokens: f64,
    last: Instant,
}

impl BytePacer {
    fn new(limit_bps: Arc<AtomicU64>) -> Self {
        Self { limit_bps, tokens: 0.0, last: Instant::now() }
    }

    fn take_or_delay(&mut self, bytes: usize) -> Option<Duration> {
        let cap = self.limit_bps.load(Ordering::Relaxed);
        if cap == 0 {
            return None;
        }
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        let max_burst = (cap as f64 * 0.1).max(32.0 * 1024.0);
        self.tokens = (self.tokens + dt * cap as f64).min(max_burst);
        let need = bytes as f64;
        if self.tokens >= need {
            self.tokens -= need;
            None
        } else {
            let deficit = need - self.tokens;
            let wait_s = (deficit / cap as f64).min(0.05);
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
    dup_sacks: u8,
}

/// Sender half of a reliable P2P byte stream over `MediaSocket::Sealed`.
pub struct ReliableSender {
    sock: Arc<MediaSocket>,
    self_id: String,
    stop: Arc<AtomicBool>,
    pacer: BytePacer,
    next_seq: u64,
    unacked: BTreeMap<u64, InFlight>,
    cwnd: f64,
    ssthresh: f64,
    rwnd_pkts: u32,
    srtt_s: Option<f64>,
    rttvar_s: f64,
    rto: Duration,
    last_congestion_cut: Instant,
    last_rx: Instant,
    last_keepalive: Instant,
    epoch: Instant,
    recv_buf: Vec<u8>,
    tx_scratch: Vec<u8>,
    pending_ctrl: VecDeque<CtrlMessage>,
    /// Optional byte counter incremented as data is ACKed (or sent).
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
        let _ = sock.set_read_timeout(Some(Duration::from_millis(2)));
        Self {
            sock,
            self_id,
            stop,
            pacer: BytePacer::new(upload_limit_bps),
            next_seq: 0,
            unacked: BTreeMap::new(),
            cwnd: INIT_CWND,
            ssthresh: INIT_SSTHRESH,
            rwnd_pkts: REORDER_CAP as u32,
            srtt_s: None,
            rttvar_s: 0.0,
            rto: INIT_RTO,
            last_congestion_cut: now - Duration::from_secs(10),
            last_rx: now,
            last_keepalive: now,
            epoch: now,
            recv_buf: vec![0u8; RECV_BUF_SIZE],
            tx_scratch: Vec::with_capacity(DATA_HEADER_LEN + DATA_CHUNK_SIZE),
            pending_ctrl: VecDeque::new(),
            bytes_acked: 0,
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
            if Instant::now() >= deadline {
                return Err(TransportError::Timeout);
            }
            self.poll_incoming(true)?;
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
            let take = data.len().min(DATA_CHUNK_SIZE);
            let is_last = take == data.len();
            let flags = if fin_last && is_last { FLAG_FIN } else { 0 };
            self.enqueue_chunk(&data[..take], flags, &mut on_progress)?;
            data = &data[take..];
        }
        Ok(())
    }

    /// Wait until all queued packets are ACKed (and optionally wait for `CTRL_BATCH_COMPLETE`).
    pub fn finish(&mut self, mut on_progress: impl FnMut(u64)) -> Result<(), TransportError> {
        while !self.unacked.is_empty() {
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            self.poll_incoming(true)?;
            on_progress(self.bytes_acked);
            self.check_timeouts()?;
            self.maybe_keepalive();
            if self.last_rx.elapsed() > PEER_SILENCE_TIMEOUT {
                return Err(TransportError::Timeout);
            }
        }
        // Wait briefly for receiver's BATCH_COMPLETE confirmation (SHA-256 verified + renamed).
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if self.pending_ctrl.iter().any(|c| c.kind == CTRL_BATCH_COMPLETE) {
                return Ok(());
            }
            if self.stop.load(Ordering::Relaxed) {
                return Err(TransportError::Stopped);
            }
            self.poll_incoming(true)?;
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
        self.unacked.values().filter(|f| !f.sacked).count()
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
            let window_full = self.inflight_unsacked() >= self.effective_window()
                || self.unacked.len() >= REORDER_CAP * 2;
            self.poll_incoming(window_full)?;
            on_progress(self.bytes_acked);
            self.check_timeouts()?;
            if self.last_rx.elapsed() > PEER_SILENCE_TIMEOUT {
                return Err(TransportError::Timeout);
            }
            if self.inflight_unsacked() >= self.effective_window()
                || self.unacked.len() >= REORDER_CAP * 2
            {
                self.maybe_keepalive();
                continue;
            }
            if let Some(delay) = self.pacer.take_or_delay(payload.len().max(1)) {
                std::thread::sleep(delay);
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
                    dup_sacks: 0,
                },
            );
            return Ok(());
        }
    }

    fn poll_incoming(&mut self, may_wait: bool) -> Result<(), TransportError> {
        let _ = self.sock.set_nonblocking(true);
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
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(_) => break,
            }
        }
        if !got_any && may_wait {
            let _ = self.sock.set_nonblocking(false);
            let _ = self.sock.set_read_timeout(Some(Duration::from_millis(2)));
            if let Ok(n) = self.sock.recv(&mut self.recv_buf) {
                if n > 0 {
                    self.last_rx = Instant::now();
                    let pkt = self.recv_buf[..n].to_vec();
                    self.handle_packet(&pkt)?;
                }
            }
            let _ = self.sock.set_nonblocking(true);
        }
        Ok(())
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

        // 1. Cumulative ACK removes all packets < cum_ack.
        let mut done_seqs = Vec::new();
        for (&seq, _) in self.unacked.range(..ack.cum_ack) {
            done_seqs.push(seq);
        }
        for seq in done_seqs {
            if let Some(info) = self.unacked.remove(&seq) {
                if !info.sacked {
                    newly_acked += 1;
                    self.bytes_acked += info.payload_len as u64;
                }
                if !info.retransmitted {
                    self.update_rtt(now.duration_since(info.sent_at));
                }
            }
        }

        // 2. Apply SACK bitmap for seqs above cum_ack.
        let mut highest_sacked: Option<u64> = None;
        let mut fast_retransmit_seqs = Vec::new();
        for (&seq, info) in self.unacked.iter_mut() {
            if seq > ack.cum_ack {
                let off = (seq - ack.cum_ack - 1) as usize;
                if ack.sack_has(off) {
                    if !info.sacked {
                        info.sacked = true;
                        newly_acked += 1;
                        self.bytes_acked += info.payload_len as u64;
                        if !info.retransmitted {
                            // Defer RTT update? Estimate directly using sent_at.
                            let sample = now.duration_since(info.sent_at).as_secs_f64();
                            if sample > 0.0 && sample < 10.0 {
                                // Tracked in loop below if needed; keep simple.
                                let _ = sample;
                            }
                        }
                    }
                    highest_sacked = Some(highest_sacked.map_or(seq, |h| h.max(seq)));
                }
            }
        }

        // 3. Fast retransmit: any unsacked packet with >= 3 higher SACKed packets.
        if let Some(high) = highest_sacked {
            for (&seq, info) in self.unacked.iter_mut() {
                if seq >= high {
                    break;
                }
                if !info.sacked {
                    info.dup_sacks = info.dup_sacks.saturating_add(1);
                    if info.dup_sacks == 3 {
                        fast_retransmit_seqs.push(seq);
                    }
                }
            }
        }

        if !fast_retransmit_seqs.is_empty() {
            let srtt = Duration::from_secs_f64(self.srtt_s.unwrap_or(0.05));
            if now.duration_since(self.last_congestion_cut) >= srtt {
                self.ssthresh = (self.cwnd * 0.5).max(8.0);
                self.cwnd = self.ssthresh;
                self.last_congestion_cut = now;
            }
            for seq in fast_retransmit_seqs {
                if let Some(info) = self.unacked.get_mut(&seq) {
                    let _ = self.sock.send(&info.packet);
                    info.sent_at = now;
                    info.retransmitted = true;
                    info.dup_sacks = 0;
                }
            }
        } else if newly_acked > 0 {
            if self.cwnd < self.ssthresh {
                self.cwnd = (self.cwnd + newly_acked as f64).min(MAX_CWND);
            } else {
                self.cwnd = (self.cwnd + (newly_acked as f64) / self.cwnd).min(MAX_CWND);
            }
        }
    }

    fn update_rtt(&mut self, sample: Duration) {
        let r = sample.as_secs_f64().clamp(0.001, 5.0);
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
        let rto_s = self.srtt_s.unwrap() + (4.0 * self.rttvar_s).max(0.02);
        self.rto = Duration::from_secs_f64(rto_s).clamp(MIN_RTO, MAX_RTO);
    }

    fn check_timeouts(&mut self) -> Result<(), TransportError> {
        let now = Instant::now();
        let mut timed_out = Vec::new();
        for (&seq, info) in &self.unacked {
            if !info.sacked && now.duration_since(info.sent_at) >= self.rto {
                timed_out.push(seq);
                if timed_out.len() >= 16 {
                    break;
                }
            }
        }
        if !timed_out.is_empty() {
            if now.duration_since(self.last_congestion_cut) >= self.rto {
                self.ssthresh = (self.cwnd * 0.5).max(8.0);
                self.cwnd = MIN_CWND;
                self.rto = (self.rto * 2).min(MAX_RTO);
                self.last_congestion_cut = now;
            }
            for seq in timed_out {
                if let Some(info) = self.unacked.get_mut(&seq) {
                    let _ = self.sock.send(&info.packet);
                    info.sent_at = now;
                    info.retransmitted = true;
                    info.dup_sacks = 0;
                }
            }
        }
        Ok(())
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
    self_id: String,
    stop: Arc<AtomicBool>,
    pacer: BytePacer,
    next_expected: u64,
    fin_seq: Option<u64>,
    reorder: BTreeMap<u64, (u8, Vec<u8>)>,
    ready_bytes: VecDeque<u8>,
    packets_since_ack: u32,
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
        let _ = sock.set_read_timeout(Some(Duration::from_millis(5)));
        Self {
            sock,
            self_id,
            stop,
            pacer: BytePacer::new(download_limit_bps),
            next_expected: 0,
            fin_seq: None,
            reorder: BTreeMap::new(),
            ready_bytes: VecDeque::with_capacity(128 * 1024),
            packets_since_ack: 0,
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
            if !self.ready_bytes.is_empty() {
                let n = buf.len().min(self.ready_bytes.len());
                for dst in buf.iter_mut().take(n) {
                    *dst = self.ready_bytes.pop_front().unwrap();
                }
                buf = &mut buf[n..];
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
            if let Some(delay) = self.pacer.take_or_delay(DATA_CHUNK_SIZE) {
                std::thread::sleep(delay);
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

    fn pump_once(&mut self) -> Result<(), TransportError> {
        let mut need_immediate_ack = false;
        let _ = self.sock.set_nonblocking(true);
        let mut got_any = false;
        for _ in 0..128 {
            match self.sock.recv(&mut self.recv_buf) {
                Ok(n) if n > 0 => {
                    got_any = true;
                    self.last_rx = Instant::now();
                    let pkt = self.recv_buf[..n].to_vec();
                    if pkt[0] == PKT_DATA {
                        if let Some((seq, flags, payload)) = decode_data(&pkt) {
                            if seq < self.next_expected {
                                need_immediate_ack = true;
                            } else if seq == self.next_expected {
                                self.ready_bytes.extend(payload);
                                if (flags & FLAG_FIN) != 0 {
                                    self.fin_seq = Some(seq);
                                }
                                self.next_expected += 1;
                                while let Some((f, p)) = self.reorder.remove(&self.next_expected) {
                                    self.ready_bytes.extend(p);
                                    if (f & FLAG_FIN) != 0 {
                                        self.fin_seq = Some(self.next_expected);
                                    }
                                    self.next_expected += 1;
                                }
                                self.packets_since_ack += 1;
                                if (flags & FLAG_FIN) != 0 {
                                    need_immediate_ack = true;
                                }
                            } else if (seq - self.next_expected) <= SACK_BITS as u64
                                && self.reorder.len() < REORDER_CAP
                            {
                                self.reorder.entry(seq).or_insert_with(|| (flags, payload.to_vec()));
                                need_immediate_ack = true;
                            }
                        }
                    } else if pkt[0] == PKT_CTRL {
                        if let Some(ctrl) = decode_ctrl(&pkt) {
                            if ctrl.kind == CTRL_PAUSE {
                                return Err(TransportError::PausedByPeer);
                            }
                            if ctrl.kind == CTRL_ABORT {
                                let reason = String::from_utf8_lossy(&ctrl.extra).into_owned();
                                return Err(TransportError::PeerAborted(reason));
                            }
                        }
                    }
                    if self.ready_bytes.len() >= 256 * 1024 {
                        break;
                    }
                }
                Ok(_) => break,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(_) => break,
            }
        }
        if !got_any && self.ready_bytes.is_empty() {
            let _ = self.sock.set_nonblocking(false);
            let _ = self.sock.set_read_timeout(Some(Duration::from_millis(2)));
            if let Ok(n) = self.sock.recv(&mut self.recv_buf) {
                if n > 0 {
                    self.last_rx = Instant::now();
                    let pkt = self.recv_buf[..n].to_vec();
                    if pkt[0] == PKT_DATA {
                        if let Some((seq, flags, payload)) = decode_data(&pkt) {
                            if seq < self.next_expected {
                                need_immediate_ack = true;
                            } else if seq == self.next_expected {
                                self.ready_bytes.extend(payload);
                                if (flags & FLAG_FIN) != 0 {
                                    self.fin_seq = Some(seq);
                                }
                                self.next_expected += 1;
                                while let Some((f, p)) = self.reorder.remove(&self.next_expected) {
                                    self.ready_bytes.extend(p);
                                    if (f & FLAG_FIN) != 0 {
                                        self.fin_seq = Some(self.next_expected);
                                    }
                                    self.next_expected += 1;
                                }
                                self.packets_since_ack += 1;
                                if (flags & FLAG_FIN) != 0 {
                                    need_immediate_ack = true;
                                }
                            } else if (seq - self.next_expected) <= SACK_BITS as u64
                                && self.reorder.len() < REORDER_CAP
                            {
                                self.reorder.entry(seq).or_insert_with(|| (flags, payload.to_vec()));
                                need_immediate_ack = true;
                            }
                        }
                    } else if pkt[0] == PKT_CTRL {
                        if let Some(ctrl) = decode_ctrl(&pkt) {
                            if ctrl.kind == CTRL_PAUSE {
                                return Err(TransportError::PausedByPeer);
                            }
                            if ctrl.kind == CTRL_ABORT {
                                let reason = String::from_utf8_lossy(&ctrl.extra).into_owned();
                                return Err(TransportError::PeerAborted(reason));
                            }
                        }
                    }
                }
            }
            let _ = self.sock.set_nonblocking(true);
        }

        if need_immediate_ack
            || self.packets_since_ack >= ACK_EVERY_N_PACKETS
            || (self.packets_since_ack > 0 && self.last_ack.elapsed() >= DELAYED_ACK_INTERVAL)
        {
            self.send_ack();
            self.packets_since_ack = 0;
            self.last_ack = Instant::now();
        }
        if self.last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
            self.last_keepalive = Instant::now();
            let ts = self.epoch.elapsed().as_nanos() as u64;
            let ping = UdpAudioPacket::new_ping(&self.self_id, ts).to_bytes();
            let _ = self.sock.send(&ping);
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
        let queued_pkts = self.ready_bytes.len() / DATA_CHUNK_SIZE;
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
