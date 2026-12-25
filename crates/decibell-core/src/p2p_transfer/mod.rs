//! Direct P2P Unlimited File Transfers — core state machine & orchestrator.
//!
//! See `docs/superpowers/specs/2026-12-24-p2p-file-transfer-design.md`.

pub mod crypto;
pub mod framing;
pub mod manifest;
pub mod receipt;
pub mod transport;

pub use receipt::{
    clear_keyring, compute_own_tag_for_snapshot, decode_accept_tags, encode_accept_tags,
    sync_keyring, verify_own_receipt, P2P_RECEIPT_PREFIX, P2pReceiptItem, P2pReceiptOutcome,
    P2pTransferReceipt, ReceiptRole,
};

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::e2ee::session::{self as e2ee, CallKeyAuth};
use crate::events;
use crate::media::call_crypto::{self, LocalKeyPair};
use crate::media::configure_bulk_udp_socket;
use crate::media::media_socket::MediaSocket;
use crate::media::punch::{self, CandidateKind, PunchError, RemoteCandidate};
use crate::media::stun;
use crate::net::connection::build_packet;
use crate::net::proto::{
    call_candidate, p2p_transfer_signal, packet, CallCandidate, P2pTransferItemMeta,
    P2pTransferSignal,
};
use crate::state::{self, AppState};

use framing::{run_receiver_stream, run_sender_stream, ReceiverSpec};
use manifest::{
    conflicts_with_reserved, dest_dir_inside_reserved, normalize_path_key,
    sanitize_remote_rel_path, scan_local_paths, unique_dest_path_avoiding, with_part,
    BatchManifest, LocalBatch, MAX_OFFER_PREVIEW_ITEMS,
};
use transport::{
    CtrlMessage, ReliableReceiver, ReliableSender, TransportError, CTRL_ABORT, CTRL_PAUSE,
};

const PUNCH_DEADLINE: Duration = Duration::from_secs(12);
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(250);
const SPEED_SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
const MAX_HOST_IPS: usize = 6;
const MAX_AUTO_RETRIES: u8 = 3;
const RETRY_BACKOFFS_SECS: [u64; 3] = [2, 5, 10];
const SENDER_RECONNECT_WAIT: Duration = Duration::from_secs(25);
const RESUME_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(25);
const OFFER_EXPIRY: Duration = Duration::from_secs(300);

fn clear_entry_payloads(entry: &mut TransferEntry) {
    entry.local_batch = None;
    entry.remote_manifest = None;
    entry.pending_offer_pub = None;
    entry.pending_offer_candidates.clear();
    entry.pending_handshake = None;
    entry.outbound_resume_epoch = None;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum P2pTransferPolicy {
    #[default]
    Anyone,
    SharedServer,
    Friends,
    Whitelist,
}

impl P2pTransferPolicy {
    pub fn from_proto(v: i32) -> Self {
        match v {
            1 => Self::SharedServer,
            2 => Self::Friends,
            3 => Self::Whitelist,
            _ => Self::Anyone,
        }
    }

    pub fn to_proto(self) -> i32 {
        match self {
            Self::Anyone => 0,
            Self::SharedServer => 1,
            Self::Friends => 2,
            Self::Whitelist => 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct P2pWhitelistEntry {
    pub uid: i64,
    pub username: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct P2pTransferSettingsPayload {
    pub enabled: bool,
    pub policy: P2pTransferPolicy,
    pub whitelist: Vec<P2pWhitelistEntry>,
    pub error: Option<String>,
}

impl Default for P2pTransferSettingsPayload {
    fn default() -> Self {
        Self {
            enabled: true,
            policy: P2pTransferPolicy::Anyone,
            whitelist: Vec::new(),
            error: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransferDirection {
    Send,
    Receive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransferState {
    Preparing,
    Offered,
    Connecting,
    Active,
    Reconnecting,
    Paused,
    Done,
    Declined,
    Cancelled,
    Failed,
}

impl TransferState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Declined | Self::Cancelled | Self::Failed)
    }

    pub fn is_in_flight(self) -> bool {
        matches!(self, Self::Preparing | Self::Connecting | Self::Active | Self::Reconnecting)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferItemSummary {
    pub item_index: u32,
    pub rel_path: String,
    pub size_bytes: u64,
    pub is_dir: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferSnapshot {
    pub transfer_id: String,
    pub direction: TransferDirection,
    pub state: TransferState,
    pub peer_uid: i64,
    pub peer_name: String,
    pub display_name: String,
    pub is_folder: bool,
    pub file_count: u32,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub speed_bps: f64,
    pub eta_s: i64,
    pub verified: bool,
    pub path_kind: Option<String>,
    pub dest_path: Option<String>,
    pub preview_items: Vec<TransferItemSummary>,
    pub error: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub paused_by_peer: bool,
    /// Current automatic reconnect attempt (1..=max_retries) while `Reconnecting`.
    pub retry_attempt: u8,
    pub max_retries: u8,
    /// True when the transfer was accepted and can smoothly resume from its saved byte offset.
    pub resumable: bool,
}

struct PendingHandshake {
    epoch: u32,
    local: LocalKeyPair,
    sock: UdpSocket,
}

struct ActiveHandle {
    stop: Arc<AtomicBool>,
    abort: Arc<AtomicBool>,
    sock: Option<Arc<MediaSocket>>,
}

struct TransferEntry {
    snapshot: TransferSnapshot,
    resume_epoch: u32,
    /// Set to `Some(epoch)` when we initiate an outbound `Resume` (before STUN gather),
    /// so simultaneous `Resume` glare is resolved deterministically even mid-STUN.
    outbound_resume_epoch: Option<u32>,
    auto_retries_used: u8,
    accepted: bool,
    current_item_index: u32,
    current_item_offset: u64,
    /// Sender-only: full scanned batch & local file paths.
    local_batch: Option<LocalBatch>,
    /// Receiver-only: validated manifest once received (used to locate `.part` on resume).
    remote_manifest: Option<BatchManifest>,
    /// Receiver-only: offer's sender key & candidates kept until user clicks Accept.
    pending_offer_pub: Option<Vec<u8>>,
    pending_offer_candidates: Vec<RemoteCandidate>,
    /// Socket + ephemeral keypair waiting for ACCEPT or RESUME_ACCEPT.
    pending_handshake: Option<PendingHandshake>,
    /// Active worker control handle (None when paused, offered, or finished).
    active: Option<ActiveHandle>,
    /// Chosen destination root on receiver (file path for single file, folder path for batch).
    dest_root: Option<PathBuf>,
    /// Deferred `.part` cleanup when cancelling an active receiver worker (deleted after
    /// `DiskWorker` closes its file handle).
    pending_delete_part: Option<PathBuf>,
    /// Held by the active worker task through `DiskWorker::flush_and_join()` and
    /// `finish_worker()`, serializing pause -> immediate resume on the same `.part` file.
    worker_lock: Arc<tokio::sync::Mutex<()>>,
    /// Cooldown for counter-resumes triggered by a peer whose `resume_epoch` lagged behind
    /// after receiver auto-retries.
    last_counter_resume: Option<Instant>,
    /// True once a persisted E2EE DM receipt has been dispatched for this transfer.
    receipt_persisted: bool,
    /// Receiver-authenticated Dual Self-HMAC tags received over Central / sealed UDP
    /// (co-signing specific terminal outcomes so neither peer can forge receipt cards).
    receiver_done_tag: Option<[u8; 32]>,
    receiver_cancel_tag: Option<[u8; 32]>,
    receiver_fail_tag: Option<[u8; 32]>,
    receiver_declined_tag: Option<[u8; 32]>,
}

/// Process-global manager stored on `AppState`. Zero threads/sockets at rest.
pub struct P2pTransferManager {
    entries: HashMap<String, TransferEntry>,
    pub upload_limit_bps: Arc<AtomicU64>,
    pub download_limit_bps: Arc<AtomicU64>,
    /// Defense-in-depth mirror of the account's `p2p_transfers_enabled` preference.
    pub privacy_enabled: bool,
}

impl Default for P2pTransferManager {
    fn default() -> Self {
        Self::new()
    }
}

impl P2pTransferManager {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            upload_limit_bps: Arc::new(AtomicU64::new(0)),
            download_limit_bps: Arc::new(AtomicU64::new(0)),
            privacy_enabled: true,
        }
    }

    pub fn list(&self) -> Vec<TransferSnapshot> {
        let mut out: Vec<TransferSnapshot> =
            self.entries.values().map(|e| e.snapshot.clone()).collect();
        out.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        out
    }

    pub fn set_speed_limits(&self, upload_bps: u64, download_bps: u64) {
        self.upload_limit_bps.store(upload_bps, Ordering::Relaxed);
        self.download_limit_bps.store(download_bps, Ordering::Relaxed);
    }

    /// Tear down all active workers, schedule `.part` cleanup for every incomplete receiver
    /// transfer (active, paused, resumable-failed, reconnecting, or pending-delete), and
    /// clear state (called on logout).
    pub fn shutdown_all(&mut self) {
        let mut to_clean: Vec<(PathBuf, Arc<tokio::sync::Mutex<()>>)> = Vec::new();
        for entry in self.entries.values_mut() {
            if let Some(active) = entry.active.take() {
                if let Some(sock) = active.sock {
                    let msg = CtrlMessage {
                        kind: CTRL_ABORT,
                        arg0: 0,
                        arg1: 0,
                        extra: b"Signed out".to_vec(),
                    };
                    let _ = sock.send(&transport::encode_ctrl(&msg));
                }
                active.abort.store(true, Ordering::Release);
                active.stop.store(true, Ordering::Release);
            }
            if entry.snapshot.direction == TransferDirection::Receive
                && entry.snapshot.state != TransferState::Done
            {
                let mut parts = Vec::new();
                if let Some(p) = entry.pending_delete_part.take() {
                    parts.push(p);
                }
                if let Some(p) = current_part_path(entry) {
                    if !parts.contains(&p) {
                        parts.push(p);
                    }
                }
                for p in parts {
                    to_clean.push((p, entry.worker_lock.clone()));
                }
            }
            entry.pending_handshake = None;
            entry.outbound_resume_epoch = None;
        }
        self.entries.clear();
        self.privacy_enabled = true;
        if !to_clean.is_empty() {
            crate::rt::spawn(async move {
                for (path, wl) in to_clean {
                    let _ = wl.lock().await;
                    let _ = crate::rt::spawn_blocking(move || {
                        let _ = std::fs::remove_file(path);
                    })
                    .await;
                }
            });
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn gen_transfer_id() -> String {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 16];
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11],
        bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

fn host_ips() -> Vec<std::net::Ipv4Addr> {
    let mut out = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for i in ifaces {
            if let IpAddr::V4(v4) = i.ip() {
                if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() {
                    continue;
                }
                if !out.contains(&v4) {
                    out.push(v4);
                }
            }
        }
    }
    if out.is_empty() {
        if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
            if s.connect("1.1.1.1:53").is_ok() {
                if let Ok(SocketAddr::V4(a)) = s.local_addr() {
                    out.push(*a.ip());
                }
            }
        }
    }
    out.truncate(MAX_HOST_IPS);
    out
}

fn random_txid() -> [u8; 12] {
    use ring::rand::SecureRandom;
    let mut t = [0u8; 12];
    let _ = ring::rand::SystemRandom::new().fill(&mut t);
    t
}

fn gather_single_socket(stun_servers: Vec<String>) -> Result<(UdpSocket, Vec<CallCandidate>), String> {
    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("UDP bind failed: {e}"))?;
    configure_bulk_udp_socket(&sock);
    let port = sock.local_addr().map_err(|e| e.to_string())?.port();
    let sock_c = sock.try_clone().map_err(|e| e.to_string())?;
    let srflx = stun::query(&sock_c, &stun_servers, &random_txid());

    let mut cands = Vec::new();
    for ip in host_ips() {
        cands.push(CallCandidate {
            socket: call_candidate::Socket::Media as i32,
            kind: call_candidate::Kind::Host as i32,
            ip: ip.to_string(),
            port: port as u32,
        });
    }
    if let Some(a) = srflx {
        cands.push(CallCandidate {
            socket: call_candidate::Socket::Media as i32,
            kind: call_candidate::Kind::Srflx as i32,
            ip: a.ip().to_string(),
            port: a.port() as u32,
        });
    } else {
        log::warn!("[p2p_xfer] no STUN answer — advertising host candidates only");
    }
    if cands.is_empty() {
        // Fallback loopback candidate only if no non-loopback interfaces exist.
        cands.push(CallCandidate {
            socket: call_candidate::Socket::Media as i32,
            kind: call_candidate::Kind::Host as i32,
            ip: "127.0.0.1".into(),
            port: port as u32,
        });
    }
    Ok((sock, cands))
}

fn parse_proto_candidates(cands: &[CallCandidate]) -> Vec<RemoteCandidate> {
    let mut out = Vec::new();
    for c in cands {
        let Ok(ip) = c.ip.parse::<IpAddr>() else { continue };
        if !ip.is_ipv4() {
            continue;
        }
        let Ok(port) = u16::try_from(c.port) else { continue };
        if port == 0 {
            continue;
        }
        let addr = SocketAddr::new(ip, port);
        if out.iter().any(|r: &RemoteCandidate| r.addr == addr) {
            continue;
        }
        let kind = if c.kind == call_candidate::Kind::Host as i32 {
            CandidateKind::Host
        } else {
            CandidateKind::Srflx
        };
        out.push(RemoteCandidate { addr, kind });
    }
    out
}

async fn send_central_signal(
    state_arc: &Arc<tokio::sync::Mutex<AppState>>,
    sig: P2pTransferSignal,
) -> Result<(), String> {
    let (write_tx, data) = {
        let s = state_arc.lock().await;
        let central = s.central.as_ref().ok_or("Not connected to central server")?;
        let tx = central.connection_write_tx().ok_or("Central connection lost")?;
        let token = s.token.clone();
        let pkt = build_packet(
            packet::Type::P2pTransferSignal,
            packet::Payload::P2pTransferSignal(sig),
            token.as_deref(),
        );
        (tx, pkt)
    };
    match tokio::time::timeout(Duration::from_secs(5), write_tx.send(data)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err("Central connection closed".into()),
        Err(_) => Err("Central send timed out".into()),
    }
}

fn stun_list_from_state(s: &AppState) -> Vec<String> {
    if s.stun_servers.is_empty() {
        stun::DEFAULT_STUN_SERVERS.iter().map(|x| x.to_string()).collect()
    } else {
        s.stun_servers.clone()
    }
}

/// Start an outbound P2P file/folder transfer offer to `peer_uid`.
pub async fn start_send(
    state_arc: Arc<tokio::sync::Mutex<AppState>>,
    peer_uid: i64,
    peer_name: String,
    paths: Vec<PathBuf>,
) -> Result<String, String> {
    let (self_uid, stun_servers) = {
        let s = state_arc.lock().await;
        if s.uid <= 0 {
            return Err("Not signed in".into());
        }
        if peer_uid <= 0 || peer_uid == s.uid {
            return Err("Cannot send files to yourself".into());
        }
        (s.uid, stun_list_from_state(&s))
    };

    let batch = crate::rt::spawn_blocking(move || scan_local_paths(&paths))
        .await
        .map_err(|e| format!("Scan task failed: {e}"))??;

    let transfer_id = gen_transfer_id();
    let preview_items: Vec<TransferItemSummary> = batch
        .manifest
        .items
        .iter()
        .filter(|i| !i.is_dir)
        .take(MAX_OFFER_PREVIEW_ITEMS)
        .map(|i| TransferItemSummary {
            item_index: i.index,
            rel_path: i.rel_path.clone(),
            size_bytes: i.size_bytes,
            is_dir: i.is_dir,
        })
        .collect();

    let snapshot = TransferSnapshot {
        transfer_id: transfer_id.clone(),
        direction: TransferDirection::Send,
        state: TransferState::Preparing,
        peer_uid,
        peer_name: peer_name.clone(),
        display_name: batch.manifest.display_name.clone(),
        is_folder: batch.manifest.is_folder,
        file_count: batch.manifest.file_count,
        total_bytes: batch.manifest.total_bytes,
        transferred_bytes: 0,
        speed_bps: 0.0,
        eta_s: -1,
        verified: false,
        path_kind: None,
        dest_path: None,
        preview_items: preview_items.clone(),
        error: None,
        started_at: now_ms(),
        finished_at: None,
        paused_by_peer: false,
        retry_attempt: 0,
        max_retries: MAX_AUTO_RETRIES,
        resumable: false,
    };

    {
        let mut s = state_arc.lock().await;
        s.p2p_transfers.entries.insert(
            transfer_id.clone(),
            TransferEntry {
                snapshot: snapshot.clone(),
                resume_epoch: 0,
                outbound_resume_epoch: None,
                auto_retries_used: 0,
                accepted: false,
                current_item_index: 0,
                current_item_offset: 0,
                local_batch: Some(batch.clone()),
                remote_manifest: None,
                pending_offer_pub: None,
                pending_offer_candidates: Vec::new(),
                pending_handshake: None,
                active: None,
                dest_root: None,
                pending_delete_part: None,
                worker_lock: Arc::new(tokio::sync::Mutex::new(())),
                last_counter_resume: None,
                receipt_persisted: false,
                receiver_done_tag: None,
                receiver_cancel_tag: None,
                receiver_fail_tag: None,
                receiver_declined_tag: None,
            },
        );
    }
    events::emit_p2p_transfer_update(snapshot);

    // Gather candidates + sign ephemeral key off the lock.
    let id_for_task = transfer_id.clone();
    let state_bg = state_arc.clone();
    crate::rt::spawn(async move {
        let gathered = crate::rt::spawn_blocking(move || gather_single_socket(stun_servers))
            .await
            .map_err(|e| format!("Candidate gather panicked: {e}"))
            .and_then(|r| r);

        let (sock, candidates) = match gathered {
            Ok(g) => g,
            Err(e) => {
                fail_transfer(&state_bg, &id_for_task, e).await;
                return;
            }
        };
        let local = match call_crypto::generate() {
            Ok(k) => k,
            Err(e) => {
                fail_transfer(&state_bg, &id_for_task, e).await;
                return;
            }
        };
        let pub_key = local.public.to_vec();
        let (pub_key_sig, key_id) = e2ee::sign_own_p2p_transfer_key(
            &state_bg,
            &id_for_task,
            0,
            peer_uid,
            &peer_name,
            &pub_key,
        )
        .await
        .unwrap_or_default();

        let proto_preview: Vec<P2pTransferItemMeta> = preview_items
            .iter()
            .map(|p| P2pTransferItemMeta {
                item_index: p.item_index,
                rel_path: p.rel_path.clone(),
                size_bytes: p.size_bytes,
                is_dir: p.is_dir,
            })
            .collect();

        // Check we weren't cancelled while gathering.
        let still_preparing = {
            let mut s = state_bg.lock().await;
            let Some(entry) = s.p2p_transfers.entries.get_mut(&id_for_task) else {
                return;
            };
            if entry.snapshot.state != TransferState::Preparing {
                false
            } else {
                entry.snapshot.state = TransferState::Offered;
                entry.pending_handshake = Some(PendingHandshake { epoch: 0, local, sock });
                events::emit_p2p_transfer_update(entry.snapshot.clone());
                true
            }
        };
        if !still_preparing {
            return;
        }

        let _ = self_uid;
        let sig = P2pTransferSignal {
            kind: p2p_transfer_signal::Kind::Offer as i32,
            transfer_id: id_for_task.clone(),
            from: String::new(),
            to: peer_name,
            from_uid: 0,
            to_uid: peer_uid,
            timestamp: 0,
            pub_key,
            pub_key_sig,
            key_id,
            candidates,
            display_name: batch.manifest.display_name,
            file_count: batch.manifest.file_count,
            total_bytes: batch.manifest.total_bytes,
            is_folder: batch.manifest.is_folder,
            preview_items: proto_preview,
            resume_epoch: 0,
            resume_item_index: 0,
            resume_byte_offset: 0,
            reason: String::new(),
        };
        if let Err(e) = send_central_signal(&state_bg, sig).await {
            fail_transfer(&state_bg, &id_for_task, e).await;
            return;
        }

        // Client-side 300 s offer expiry timer so unanswered sender UDP sockets never leak.
        let state_exp = state_bg.clone();
        let tid_exp = id_for_task.clone();
        crate::rt::spawn(async move {
            tokio::time::sleep(OFFER_EXPIRY).await;
            let expired_peer = {
                let mut s = state_exp.lock().await;
                if let Some(entry) = s.p2p_transfers.entries.get_mut(&tid_exp) {
                    if entry.snapshot.direction == TransferDirection::Send
                        && entry.snapshot.state == TransferState::Offered
                    {
                        clear_entry_payloads(entry);
                        entry.snapshot.state = TransferState::Failed;
                        entry.snapshot.resumable = false;
                        entry.snapshot.speed_bps = 0.0;
                        entry.snapshot.eta_s = -1;
                        entry.snapshot.finished_at = Some(now_ms());
                        entry.snapshot.error = Some("Offer expired (no response)".into());
                        events::emit_p2p_transfer_update(entry.snapshot.clone());
                        Some(entry.snapshot.peer_uid)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(p_uid) = expired_peer {
                let _ = send_central_signal(
                    &state_exp,
                    empty_signal(p2p_transfer_signal::Kind::Cancel, tid_exp, p_uid),
                )
                .await;
            }
        });
    });

    Ok(transfer_id)
}

/// Recipient accepts an offered P2P transfer, saving into `dest_dir` (or exact `chosen_path`).
pub async fn accept_offer(
    state_arc: Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: String,
    dest_dir: PathBuf,
    chosen_path: Option<PathBuf>,
) -> Result<(), String> {
    let (self_uid, peer_uid, peer_name, remote_pub, remote_cands, dest_root, is_folder, file_count, total_bytes, offer_snap, stun_servers) = {
        let mut s = state_arc.lock().await;
        let self_uid = s.uid;
        if self_uid <= 0 {
            return Err("Not signed in".into());
        }
        let stun_servers = stun_list_from_state(&s);
        let reserved_dests: Vec<PathBuf> = s
            .p2p_transfers
            .entries
            .values()
            .filter(|e| !e.snapshot.state.is_terminal() || e.snapshot.resumable)
            .filter_map(|e| e.dest_root.as_deref().map(normalize_path_key))
            .collect();
        let entry = s
            .p2p_transfers
            .entries
            .get_mut(&transfer_id)
            .ok_or("Transfer offer not found")?;
        if entry.snapshot.direction != TransferDirection::Receive
            || entry.snapshot.state != TransferState::Offered
        {
            return Err("Transfer is no longer waiting to be accepted".into());
        }
        if let Some(ref path) = chosen_path {
            if conflicts_with_reserved(path, &reserved_dests) {
                return Err(
                    "Another active or resumable transfer is already using that destination path"
                        .into(),
                );
            }
        } else if dest_dir_inside_reserved(&dest_dir, &reserved_dests) {
            return Err(
                "Destination folder is inside another active or resumable transfer's folder"
                    .into(),
            );
        }
        let remote_pub = entry
            .pending_offer_pub
            .take()
            .ok_or("Missing sender key")?;
        let remote_cands = std::mem::take(&mut entry.pending_offer_candidates);
        let dest_root = chosen_path.unwrap_or_else(|| {
            unique_dest_path_avoiding(
                &dest_dir,
                &entry.snapshot.display_name,
                entry.snapshot.is_folder,
                &reserved_dests,
            )
        });
        entry.dest_root = Some(dest_root.clone());
        entry.snapshot.dest_path = Some(dest_root.to_string_lossy().into_owned());
        entry.snapshot.state = TransferState::Connecting;
        let offer_snap = entry.snapshot.clone();
        events::emit_p2p_transfer_update(offer_snap.clone());
        (
            self_uid,
            entry.snapshot.peer_uid,
            entry.snapshot.peer_name.clone(),
            remote_pub,
            remote_cands,
            dest_root,
            entry.snapshot.is_folder,
            entry.snapshot.file_count,
            entry.snapshot.total_bytes,
            offer_snap,
            stun_servers,
        )
    };

    crate::rt::spawn(async move {
        let gathered = crate::rt::spawn_blocking(move || gather_single_socket(stun_servers))
            .await
            .map_err(|e| format!("Candidate gather panicked: {e}"))
            .and_then(|r| r);
        let (sock, candidates) = match gathered {
            Ok(g) => g,
            Err(e) => {
                fail_transfer_for_epoch(&state_arc, &transfer_id, 0, e).await;
                return;
            }
        };
        let local = match call_crypto::generate() {
            Ok(k) => k,
            Err(e) => {
                fail_transfer_for_epoch(&state_arc, &transfer_id, 0, e).await;
                return;
            }
        };
        let pub_key = local.public.to_vec();
        let (pub_key_sig, key_id) = e2ee::sign_own_p2p_transfer_key(
            &state_arc,
            &transfer_id,
            0,
            peer_uid,
            &peer_name,
            &pub_key,
        )
        .await
        .unwrap_or_default();

        let keys = match crypto::derive_socket_keys(local, &remote_pub, &transfer_id, 0, self_uid, peer_uid) {
            Ok(k) => k,
            Err(e) => {
                fail_transfer_for_epoch(&state_arc, &transfer_id, 0, e).await;
                return;
            }
        };

        // Re-check state after STUN gather: user may have cancelled or paused meanwhile.
        {
            let s = state_arc.lock().await;
            let still_connecting = s.p2p_transfers.entries.get(&transfer_id).is_some_and(|e| {
                e.snapshot.state == TransferState::Connecting && e.resume_epoch == 0
            });
            if !still_connecting {
                return;
            }
        }

        let accept_reason = compute_own_tag_for_snapshot(
            ReceiptRole::Receiver,
            peer_uid,
            self_uid,
            &offer_snap,
            P2pReceiptOutcome::Cancelled,
        )
        .zip(compute_own_tag_for_snapshot(
            ReceiptRole::Receiver,
            peer_uid,
            self_uid,
            &offer_snap,
            P2pReceiptOutcome::Failed,
        ))
        .map(|(ct, ft)| encode_accept_tags(&ct, &ft))
        .unwrap_or_default();
        let done_receipt_tag = receiver_done_tag_for(self_uid, &offer_snap);

        let sig = P2pTransferSignal {
            kind: p2p_transfer_signal::Kind::Accept as i32,
            transfer_id: transfer_id.clone(),
            from: String::new(),
            to: peer_name,
            from_uid: 0,
            to_uid: peer_uid,
            timestamp: 0,
            pub_key,
            pub_key_sig,
            key_id,
            candidates,
            display_name: String::new(),
            file_count: 0,
            total_bytes: 0,
            is_folder: false,
            preview_items: Vec::new(),
            resume_epoch: 0,
            resume_item_index: 0,
            resume_byte_offset: 0,
            reason: accept_reason,
        };
        if let Err(e) = send_central_signal(&state_arc, sig).await {
            fail_transfer_for_epoch(&state_arc, &transfer_id, 0, e).await;
            return;
        }

        // Only mark accepted/resumable once `Accept` was actually handed to Central.
        {
            let mut s = state_arc.lock().await;
            if let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) {
                if entry.snapshot.state != TransferState::Connecting || entry.resume_epoch != 0 {
                    return;
                }
                entry.accepted = true;
                entry.snapshot.resumable = true;
                events::emit_p2p_transfer_update(entry.snapshot.clone());
            } else {
                return;
            }
        }

        let spec = ReceiverSpec {
            dest_root,
            is_folder,
            expected_file_count: file_count,
            expected_total_bytes: total_bytes,
            resume_item_index: 0,
            resume_byte_offset: 0,
            resume_part_path: None,
            abort: None,
            done_receipt_tag,
        };
        spawn_receiver_worker(state_arc, transfer_id, self_uid, peer_uid, 0, sock, keys, remote_cands, spec).await;
    });

    Ok(())
}

pub async fn decline_offer(
    state_arc: Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: String,
) -> Result<(), String> {
    let (peer_uid, declined_tag) = {
        let mut s = state_arc.lock().await;
        let own_uid = s.uid;
        let entry = s
            .p2p_transfers
            .entries
            .get_mut(&transfer_id)
            .ok_or("Transfer not found")?;
        if entry.snapshot.state != TransferState::Offered {
            return Ok(());
        }
        let declined_tag = if entry.snapshot.direction == TransferDirection::Receive {
            compute_own_tag_for_snapshot(
                ReceiptRole::Receiver,
                entry.snapshot.peer_uid,
                own_uid,
                &entry.snapshot,
                P2pReceiptOutcome::Declined,
            )
        } else {
            None
        };
        entry.snapshot.state = TransferState::Declined;
        entry.snapshot.finished_at = Some(now_ms());
        clear_entry_payloads(entry);
        events::emit_p2p_transfer_update(entry.snapshot.clone());
        (entry.snapshot.peer_uid, declined_tag)
    };
    let mut reply = empty_signal(p2p_transfer_signal::Kind::Decline, transfer_id, peer_uid);
    if let Some(tag) = declined_tag {
        reply.pub_key_sig = tag.to_vec();
    }
    let _ = send_central_signal(&state_arc, reply).await;
    Ok(())
}

pub async fn pause_transfer(
    state_arc: Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: String,
) -> Result<(), String> {
    let peer_uid = {
        let mut s = state_arc.lock().await;
        let entry = s
            .p2p_transfers
            .entries
            .get_mut(&transfer_id)
            .ok_or("Transfer not found")?;
        if !entry.accepted
            || !entry.snapshot.resumable
            || !matches!(
                entry.snapshot.state,
                TransferState::Active | TransferState::Connecting | TransferState::Reconnecting
            )
        {
            return Ok(());
        }
        if let Some(active) = entry.active.take() {
            if let Some(sock) = active.sock {
                let msg = CtrlMessage { kind: CTRL_PAUSE, arg0: 0, arg1: 0, extra: Vec::new() };
                for _ in 0..3 {
                    let _ = sock.send(&transport::encode_ctrl(&msg));
                }
            }
            active.stop.store(true, Ordering::Relaxed);
        }
        entry.pending_handshake = None;
        entry.outbound_resume_epoch = None;
        entry.snapshot.state = TransferState::Paused;
        entry.snapshot.speed_bps = 0.0;
        entry.snapshot.eta_s = -1;
        entry.snapshot.retry_attempt = 0;
        entry.snapshot.paused_by_peer = false;
        events::emit_p2p_transfer_update(entry.snapshot.clone());
        entry.snapshot.peer_uid
    };
    let _ = send_central_signal(
        &state_arc,
        empty_signal(p2p_transfer_signal::Kind::Pause, transfer_id, peer_uid),
    )
    .await;
    Ok(())
}

pub async fn resume_transfer(
    state_arc: Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: String,
) -> Result<(), String> {
    // Wait for any prior worker (including `DiskWorker::flush_and_join`) to exit before
    // reading `current_item_index` / `current_item_offset` so Pause -> immediate Resume
    // never races on the same `.part` file or reads stale offsets.
    let worker_lock = {
        let s = state_arc.lock().await;
        s.p2p_transfers
            .entries
            .get(&transfer_id)
            .map(|e| e.worker_lock.clone())
    };
    if let Some(wl) = worker_lock {
        let _ = wl.lock().await;
    }

    let (peer_uid, peer_name, next_epoch, item_idx, item_off, stun_servers) = {
        let mut s = state_arc.lock().await;
        if s.uid <= 0 {
            return Err("Not signed in".into());
        }
        let stun_servers = stun_list_from_state(&s);
        let entry = s
            .p2p_transfers
            .entries
            .get_mut(&transfer_id)
            .ok_or("Transfer not found")?;
        if !matches!(
            entry.snapshot.state,
            TransferState::Paused | TransferState::Failed | TransferState::Reconnecting
        ) || !entry.accepted
            || !entry.snapshot.resumable
            || match entry.snapshot.direction {
                TransferDirection::Send => entry.local_batch.is_none(),
                TransferDirection::Receive => entry.dest_root.is_none(),
            }
        {
            return Ok(());
        }
        entry.resume_epoch = entry.resume_epoch.saturating_add(1);
        let next_epoch = entry.resume_epoch;
        entry.outbound_resume_epoch = Some(next_epoch);
        if entry.snapshot.state != TransferState::Reconnecting {
            entry.auto_retries_used = 0;
            entry.snapshot.retry_attempt = 0;
            entry.snapshot.state = TransferState::Connecting;
        }
        entry.snapshot.error = None;
        entry.snapshot.paused_by_peer = false;
        events::emit_p2p_transfer_update(entry.snapshot.clone());
        (
            entry.snapshot.peer_uid,
            entry.snapshot.peer_name.clone(),
            next_epoch,
            entry.current_item_index,
            entry.current_item_offset,
            stun_servers,
        )
    };

    crate::rt::spawn(async move {
        let gathered = crate::rt::spawn_blocking(move || gather_single_socket(stun_servers))
            .await
            .map_err(|e| format!("Candidate gather panicked: {e}"))
            .and_then(|r| r);
        let (sock, candidates) = match gathered {
            Ok(g) => g,
            Err(e) => {
                fail_or_retry_reconnect(&state_arc, &transfer_id, Some(next_epoch), e).await;
                return;
            }
        };
        let local = match call_crypto::generate() {
            Ok(k) => k,
            Err(e) => {
                fail_or_retry_reconnect(&state_arc, &transfer_id, Some(next_epoch), e).await;
                return;
            }
        };
        let pub_key = local.public.to_vec();
        let (pub_key_sig, key_id) = e2ee::sign_own_p2p_transfer_key(
            &state_arc,
            &transfer_id,
            next_epoch,
            peer_uid,
            &peer_name,
            &pub_key,
        )
        .await
        .unwrap_or_default();

        {
            let mut s = state_arc.lock().await;
            let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) else {
                return;
            };
            if entry.outbound_resume_epoch != Some(next_epoch)
                || !matches!(entry.snapshot.state, TransferState::Connecting | TransferState::Reconnecting)
            {
                return;
            }
            entry.pending_handshake = Some(PendingHandshake { epoch: next_epoch, local, sock });
        }

        let mut sig = empty_signal(p2p_transfer_signal::Kind::Resume, transfer_id.clone(), peer_uid);
        sig.pub_key = pub_key;
        sig.pub_key_sig = pub_key_sig;
        sig.key_id = key_id;
        sig.candidates = candidates;
        sig.resume_epoch = next_epoch;
        sig.resume_item_index = item_idx;
        sig.resume_byte_offset = item_off;
        if let Err(e) = send_central_signal(&state_arc, sig).await {
            fail_or_retry_reconnect(&state_arc, &transfer_id, Some(next_epoch), e).await;
            return;
        }

        // Guard against unanswered Resume signals (e.g. peer offline or lost central frame)
        // so the transfer never stays wedged in Connecting/Reconnecting indefinitely.
        // If this was an automatic receiver reconnect with attempts remaining, schedule the
        // next backoff retry instead of aborting at attempt 1/3.
        let state_to = state_arc.clone();
        let tid_to = transfer_id.clone();
        crate::rt::spawn(async move {
            tokio::time::sleep(RESUME_HANDSHAKE_TIMEOUT).await;
            let timed_out = {
                let s = state_to.lock().await;
                s.p2p_transfers.entries.get(&tid_to).is_some_and(|entry| {
                    entry.resume_epoch == next_epoch
                        && entry.outbound_resume_epoch == Some(next_epoch)
                        && entry.active.is_none()
                        && matches!(
                            entry.snapshot.state,
                            TransferState::Connecting | TransferState::Reconnecting
                        )
                })
            };
            if timed_out {
                fail_or_retry_reconnect(
                    &state_to,
                    &tid_to,
                    Some(next_epoch),
                    "Resume timed out — peer did not respond".into(),
                )
                .await;
            }
        });
    });

    Ok(())
}

fn resume_transfer_boxed(
    state_arc: Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: String,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>> {
    Box::pin(resume_transfer(state_arc, transfer_id))
}

pub async fn cancel_transfer(
    state_arc: Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: String,
) -> Result<(), String> {
    let (peer_uid, cancel_tag, part_to_delete_now, deferred_worker_lock) = {
        let mut s = state_arc.lock().await;
        let own_uid = s.uid;
        let entry = s
            .p2p_transfers
            .entries
            .get_mut(&transfer_id)
            .ok_or("Transfer not found")?;
        if entry.snapshot.state.is_terminal() && !entry.snapshot.resumable {
            return Ok(());
        }
        let had_active = if let Some(active) = entry.active.take() {
            if let Some(sock) = active.sock {
                let msg = CtrlMessage {
                    kind: CTRL_ABORT,
                    arg0: 0,
                    arg1: 0,
                    extra: b"Cancelled by peer".to_vec(),
                };
                for _ in 0..3 {
                    let _ = sock.send(&transport::encode_ctrl(&msg));
                }
            }
            active.abort.store(true, Ordering::Release);
            active.stop.store(true, Ordering::Release);
            true
        } else {
            false
        };
        let part = current_part_path(entry);
        clear_entry_payloads(entry);
        let worker_busy = had_active || entry.worker_lock.try_lock().is_err();
        let (delete_now, deferred_wl) = if worker_busy {
            let has_part = part.is_some();
            entry.pending_delete_part = part;
            (None, has_part.then(|| entry.worker_lock.clone()))
        } else {
            (part, None)
        };
        let cancel_tag = if entry.snapshot.direction == TransferDirection::Receive {
            compute_own_tag_for_snapshot(
                ReceiptRole::Receiver,
                entry.snapshot.peer_uid,
                own_uid,
                &entry.snapshot,
                P2pReceiptOutcome::Cancelled,
            )
        } else {
            None
        };
        entry.snapshot.state = TransferState::Cancelled;
        entry.snapshot.resumable = false;
        entry.snapshot.speed_bps = 0.0;
        entry.snapshot.eta_s = -1;
        entry.snapshot.finished_at = Some(now_ms());
        emit_and_maybe_persist_receipt(entry, own_uid, false);
        (entry.snapshot.peer_uid, cancel_tag, delete_now, deferred_wl)
    };
    if let Some(p) = part_to_delete_now {
        let _ = crate::rt::spawn_blocking(move || {
            let _ = std::fs::remove_file(p);
        })
        .await;
    } else if let Some(wl) = deferred_worker_lock {
        // Fallback sweeper in case `worker_lock` was held transiently by `resume_transfer`
        // or `Kind::Resume` (not a running worker), so `pending_delete_part` is never orphaned.
        let st_del = state_arc.clone();
        let tid_del = transfer_id.clone();
        crate::rt::spawn(async move {
            let _ = wl.lock().await;
            let leftover = {
                let mut s = st_del.lock().await;
                s.p2p_transfers
                    .entries
                    .get_mut(&tid_del)
                    .and_then(|e| e.pending_delete_part.take())
            };
            if let Some(p) = leftover {
                let _ = crate::rt::spawn_blocking(move || {
                    let _ = std::fs::remove_file(p);
                })
                .await;
            }
        });
    }
    let mut sig = empty_signal(p2p_transfer_signal::Kind::Cancel, transfer_id, peer_uid);
    if let Some(tag) = cancel_tag {
        sig.pub_key_sig = tag.to_vec();
    }
    let _ = send_central_signal(&state_arc, sig).await;
    Ok(())
}

pub async fn remove_transfer(
    state_arc: Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: String,
) {
    let (removed, cancel_peer, part_to_delete, worker_lock) = {
        let mut s = state_arc.lock().await;
        if let Some(e) = s.p2p_transfers.entries.get(&transfer_id) {
            if !e.snapshot.state.is_terminal() {
                return;
            }
        }
        let own_uid = s.uid;
        if let Some(mut entry) = s.p2p_transfers.entries.remove(&transfer_id) {
            // If the sender clears an interrupted (resumable) transfer without resuming,
            // persist a final Failed receipt so the chat log still records the attempt.
            if entry.snapshot.state == TransferState::Failed
                && entry.snapshot.resumable
                && !entry.receipt_persisted
            {
                entry.snapshot.resumable = false;
                persist_receipt_if_needed(&mut entry, own_uid, true);
            }
            let part = if entry.snapshot.resumable {
                current_part_path(&entry).or_else(|| entry.pending_delete_part.take())
            } else {
                entry.pending_delete_part.take()
            };
            let wl = part.as_ref().map(|_| entry.worker_lock.clone());
            let cancel_peer = entry.snapshot.resumable.then_some(entry.snapshot.peer_uid);
            (true, cancel_peer, part, wl)
        } else {
            (false, None, None, None)
        }
    };
    if let Some(p) = part_to_delete {
        if let Some(wl) = worker_lock {
            let _ = wl.lock().await;
        }
        let _ = crate::rt::spawn_blocking(move || {
            let _ = std::fs::remove_file(p);
        })
        .await;
    }
    if let Some(peer_uid) = cancel_peer {
        let _ = send_central_signal(
            &state_arc,
            empty_signal(p2p_transfer_signal::Kind::Cancel, transfer_id.clone(), peer_uid),
        )
        .await;
    }
    if removed {
        events::emit_p2p_transfer_removed(transfer_id);
    }
}

/// Entry point called by `net::central` whenever `Packet::P2pTransferSignal` arrives.
/// Spawns an async task so `route_packets` is never blocked (key verification may fetch
/// bundles over central!).
pub fn handle_central_signal(sig: P2pTransferSignal) {
    let state_arc = state::shared();
    crate::rt::spawn(async move {
        dispatch_signal(state_arc, sig).await;
    });
}

async fn dispatch_signal(state_arc: Arc<tokio::sync::Mutex<AppState>>, sig: P2pTransferSignal) {
    use p2p_transfer_signal::Kind;
    let Ok(kind) = Kind::try_from(sig.kind) else {
        return;
    };
    let transfer_id = sig.transfer_id.clone();

    match kind {
        Kind::Offer => {
            // Defense-in-depth: never surface an offer or touch any socket if P2P transfers are disabled.
            if !state_arc.lock().await.p2p_transfers.privacy_enabled {
                return;
            }
            let auth = e2ee::verify_peer_p2p_transfer_key(
                &state_arc,
                sig.from_uid,
                &sig.from,
                &transfer_id,
                0,
                &sig.pub_key,
                &sig.pub_key_sig,
                sig.key_id,
            )
            .await;
            let verified = match auth {
                CallKeyAuth::Verified => true,
                CallKeyAuth::Unverified => false,
                CallKeyAuth::Rejected(why) => {
                    log::warn!("[p2p_xfer] rejecting offer {transfer_id} from {}: {why}", sig.from);
                    let mut reply = empty_signal(Kind::Decline, transfer_id, sig.from_uid);
                    reply.reason = format!("Key verification failed: {why}");
                    let _ = send_central_signal(&state_arc, reply).await;
                    return;
                }
            };

            let preview_items: Vec<TransferItemSummary> = sig
                .preview_items
                .iter()
                .take(MAX_OFFER_PREVIEW_ITEMS)
                .filter_map(|p| {
                    let (clean, _) = sanitize_remote_rel_path(&p.rel_path).ok()?;
                    Some(TransferItemSummary {
                        item_index: p.item_index,
                        rel_path: clean,
                        size_bytes: p.size_bytes,
                        is_dir: p.is_dir,
                    })
                })
                .collect();

            let display_name = manifest::sanitize_segment(&sig.display_name);
            let snapshot = TransferSnapshot {
                transfer_id: transfer_id.clone(),
                direction: TransferDirection::Receive,
                state: TransferState::Offered,
                peer_uid: sig.from_uid,
                peer_name: sig.from.clone(),
                display_name,
                is_folder: sig.is_folder,
                file_count: sig.file_count,
                total_bytes: sig.total_bytes,
                transferred_bytes: 0,
                speed_bps: 0.0,
                eta_s: -1,
                verified,
                path_kind: None,
                dest_path: None,
                preview_items,
                error: None,
                started_at: now_ms(),
                finished_at: None,
                paused_by_peer: false,
                retry_attempt: 0,
                max_retries: MAX_AUTO_RETRIES,
                resumable: false,
            };
            let remote_cands = parse_proto_candidates(&sig.candidates);
            {
                let mut s = state_arc.lock().await;
                if s.p2p_transfers.entries.contains_key(&transfer_id) {
                    return;
                }
                s.p2p_transfers.entries.insert(
                    transfer_id,
                    TransferEntry {
                        snapshot: snapshot.clone(),
                        resume_epoch: 0,
                        outbound_resume_epoch: None,
                        auto_retries_used: 0,
                        accepted: false,
                        current_item_index: 0,
                        current_item_offset: 0,
                        local_batch: None,
                        remote_manifest: None,
                        pending_offer_pub: Some(sig.pub_key),
                        pending_offer_candidates: remote_cands,
                        pending_handshake: None,
                        active: None,
                        worker_lock: Arc::new(tokio::sync::Mutex::new(())),
                        last_counter_resume: None,
                        dest_root: None,
                        pending_delete_part: None,
                        receipt_persisted: false,
                        receiver_done_tag: None,
                        receiver_cancel_tag: None,
                        receiver_fail_tag: None,
                        receiver_declined_tag: None,
                    },
                );
            }
            events::emit_p2p_transfer_update(snapshot);
        }

        Kind::Accept => {
            {
                let s = state_arc.lock().await;
                let matches_peer = s.p2p_transfers.entries.get(&transfer_id).is_some_and(|e| {
                    e.snapshot.peer_uid == sig.from_uid
                        && e.snapshot.direction == TransferDirection::Send
                        && e.snapshot.state == TransferState::Offered
                });
                if !matches_peer {
                    return;
                }
            }
            let auth = e2ee::verify_peer_p2p_transfer_key(
                &state_arc,
                sig.from_uid,
                &sig.from,
                &transfer_id,
                0,
                &sig.pub_key,
                &sig.pub_key_sig,
                sig.key_id,
            )
            .await;
            let verified = match auth {
                CallKeyAuth::Verified => true,
                CallKeyAuth::Unverified => false,
                CallKeyAuth::Rejected(why) => {
                    let should_cancel = {
                        let mut s = state_arc.lock().await;
                        if let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) {
                            if entry.snapshot.peer_uid == sig.from_uid
                                && entry.snapshot.direction == TransferDirection::Send
                                && entry.snapshot.state == TransferState::Offered
                                && entry.resume_epoch == 0
                            {
                                clear_entry_payloads(entry);
                                entry.snapshot.state = TransferState::Failed;
                                entry.snapshot.resumable = false;
                                entry.snapshot.speed_bps = 0.0;
                                entry.snapshot.eta_s = -1;
                                entry.snapshot.error = Some(format!("Key verification failed: {why}"));
                                entry.snapshot.finished_at = Some(now_ms());
                                events::emit_p2p_transfer_update(entry.snapshot.clone());
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    };
                    if should_cancel {
                        let _ = send_central_signal(&state_arc, empty_signal(Kind::Cancel, transfer_id, sig.from_uid)).await;
                    }
                    return;
                }
            };

            let remote_cands = parse_proto_candidates(&sig.candidates);
            let setup = {
                let mut s = state_arc.lock().await;
                let self_uid = s.uid;
                let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) else {
                    return;
                };
                if entry.snapshot.peer_uid != sig.from_uid
                    || entry.snapshot.direction != TransferDirection::Send
                    || entry.snapshot.state != TransferState::Offered
                {
                    return;
                }
                let Some(hs) = entry.pending_handshake.take() else {
                    return;
                };
                let Some(batch) = entry.local_batch.clone() else {
                    return;
                };
                // Derive socket keys BEFORE flipping `accepted`/`resumable` so a malformed
                // peer public key fails cleanly without leaving a non-established transfer
                // stuck as `Failed && resumable`.
                let keys = match crypto::derive_socket_keys(
                    hs.local,
                    &sig.pub_key,
                    &transfer_id,
                    0,
                    self_uid,
                    entry.snapshot.peer_uid,
                ) {
                    Ok(k) => k,
                    Err(e) => {
                        clear_entry_payloads(entry);
                        entry.snapshot.state = TransferState::Failed;
                        entry.snapshot.resumable = false;
                        entry.snapshot.speed_bps = 0.0;
                        entry.snapshot.eta_s = -1;
                        entry.snapshot.error = Some(e);
                        entry.snapshot.finished_at = Some(now_ms());
                        events::emit_p2p_transfer_update(entry.snapshot.clone());
                        return;
                    }
                };
                if let Some((ct, ft)) = decode_accept_tags(&sig.reason) {
                    entry.receiver_cancel_tag = Some(ct);
                    entry.receiver_fail_tag = Some(ft);
                }
                entry.accepted = true;
                entry.snapshot.resumable = true;
                entry.snapshot.verified = verified;
                entry.snapshot.state = TransferState::Connecting;
                events::emit_p2p_transfer_update(entry.snapshot.clone());
                (self_uid, entry.snapshot.peer_uid, hs.sock, keys, batch)
            };
            let (self_uid, peer_uid, sock, keys, batch) = setup;
            spawn_sender_worker(state_arc, transfer_id, self_uid, peer_uid, 0, sock, keys, remote_cands, batch).await;
        }

        Kind::Decline => {
            let mut s = state_arc.lock().await;
            let own_uid = s.uid;
            if let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) {
                if entry.snapshot.peer_uid != sig.from_uid
                    || entry.snapshot.direction != TransferDirection::Send
                    || entry.accepted
                    || !matches!(
                        entry.snapshot.state,
                        TransferState::Preparing | TransferState::Offered
                    )
                {
                    return;
                }
                if sig.pub_key_sig.len() == 32 {
                    entry.receiver_declined_tag = sig.pub_key_sig.as_slice().try_into().ok();
                }
                clear_entry_payloads(entry);
                entry.snapshot.state = TransferState::Declined;
                entry.snapshot.resumable = false;
                entry.snapshot.finished_at = Some(now_ms());
                if !sig.reason.is_empty() {
                    entry.snapshot.error = Some(sig.reason);
                }
                emit_and_maybe_persist_receipt(entry, own_uid, false);
            }
        }

        Kind::AcceptedElsewhere | Kind::DeclinedElsewhere => {
            let removed = {
                let mut s = state_arc.lock().await;
                if let Some(entry) = s.p2p_transfers.entries.get(&transfer_id) {
                    if entry.snapshot.direction == TransferDirection::Receive
                        && entry.snapshot.state == TransferState::Offered
                    {
                        s.p2p_transfers.entries.remove(&transfer_id).is_some()
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if removed {
                events::emit_p2p_transfer_removed(transfer_id);
            }
        }

        Kind::PeerOffline => {
            fail_or_retry_reconnect(
                &state_arc,
                &transfer_id,
                None,
                "Recipient is offline".into(),
            )
            .await;
        }

        Kind::NotAllowed => {
            let msg = if !sig.reason.is_empty() {
                sig.reason
            } else {
                "Recipient's P2P transfer settings don't allow this transfer".into()
            };
            fail_transfer(&state_arc, &transfer_id, msg).await;
        }

        Kind::Cancel => {
            let (part_to_delete, deferred_worker_lock) = {
                let mut s = state_arc.lock().await;
                let own_uid = s.uid;
                let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) else {
                    return;
                };
                if entry.snapshot.peer_uid != sig.from_uid
                    || (entry.snapshot.state.is_terminal() && !entry.snapshot.resumable)
                {
                    return;
                }
                if entry.snapshot.direction == TransferDirection::Send
                    && sig.pub_key_sig.len() == 32
                {
                    entry.receiver_cancel_tag = sig.pub_key_sig.as_slice().try_into().ok();
                }
                let had_active = if let Some(active) = entry.active.take() {
                    active.abort.store(true, Ordering::Release);
                    active.stop.store(true, Ordering::Release);
                    true
                } else {
                    false
                };
                let part = current_part_path(entry);
                clear_entry_payloads(entry);
                let worker_busy = had_active || entry.worker_lock.try_lock().is_err();
                let (delete_now, deferred_wl) = if worker_busy {
                    let has_part = part.is_some();
                    entry.pending_delete_part = part;
                    (None, has_part.then(|| entry.worker_lock.clone()))
                } else {
                    (part, None)
                };
                entry.snapshot.state = TransferState::Cancelled;
                entry.snapshot.resumable = false;
                entry.snapshot.speed_bps = 0.0;
                entry.snapshot.eta_s = -1;
                entry.snapshot.finished_at = Some(now_ms());
                entry.snapshot.error = Some(if sig.reason.is_empty() {
                    "Cancelled by peer".into()
                } else {
                    sig.reason
                });
                emit_and_maybe_persist_receipt(entry, own_uid, false);
                (delete_now, deferred_wl)
            };
            if let Some(p) = part_to_delete {
                let _ = crate::rt::spawn_blocking(move || {
                    let _ = std::fs::remove_file(p);
                })
                .await;
            } else if let Some(wl) = deferred_worker_lock {
                let st_del = state_arc.clone();
                let tid_del = transfer_id.clone();
                crate::rt::spawn(async move {
                    let _ = wl.lock().await;
                    let leftover = {
                        let mut s = st_del.lock().await;
                        s.p2p_transfers
                            .entries
                            .get_mut(&tid_del)
                            .and_then(|e| e.pending_delete_part.take())
                    };
                    if let Some(p) = leftover {
                        let _ = crate::rt::spawn_blocking(move || {
                            let _ = std::fs::remove_file(p);
                        })
                        .await;
                    }
                });
            }
        }

        Kind::Pause => {
            let mut s = state_arc.lock().await;
            if let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) {
                if entry.snapshot.peer_uid != sig.from_uid
                    || !entry.accepted
                    || !entry.snapshot.resumable
                {
                    return;
                }
                if matches!(
                    entry.snapshot.state,
                    TransferState::Active | TransferState::Connecting | TransferState::Reconnecting
                ) {
                    if let Some(active) = entry.active.take() {
                        active.stop.store(true, Ordering::Relaxed);
                    }
                    entry.pending_handshake = None;
                    entry.outbound_resume_epoch = None;
                    entry.snapshot.state = TransferState::Paused;
                    entry.snapshot.speed_bps = 0.0;
                    entry.snapshot.eta_s = -1;
                    entry.snapshot.retry_attempt = 0;
                    entry.snapshot.paused_by_peer = true;
                    events::emit_p2p_transfer_update(entry.snapshot.clone());
                }
            }
        }

        Kind::Resume => {
            let epoch = sig.resume_epoch;
            let precheck = {
                let s = state_arc.lock().await;
                let self_uid = s.uid;
                s.p2p_transfers.entries.get(&transfer_id).and_then(|e| {
                    if e.snapshot.peer_uid != sig.from_uid
                        || !e.accepted
                        || !e.snapshot.resumable
                        || !matches!(
                            e.snapshot.state,
                            TransferState::Active
                                | TransferState::Paused
                                | TransferState::Failed
                                | TransferState::Connecting
                                | TransferState::Reconnecting
                        )
                        || match e.snapshot.direction {
                            TransferDirection::Send => e.local_batch.is_none(),
                            TransferDirection::Receive => e.dest_root.is_none(),
                        }
                    {
                        return None;
                    }
                    if epoch <= e.resume_epoch {
                        let is_glare_yield = epoch == e.resume_epoch
                            && e.outbound_resume_epoch == Some(epoch)
                            && self_uid > e.snapshot.peer_uid;
                        let is_counter_candidate = e.outbound_resume_epoch.is_none()
                            && matches!(
                                e.snapshot.state,
                                TransferState::Paused | TransferState::Failed
                            )
                            && e.last_counter_resume
                                .is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
                        if !is_glare_yield && !is_counter_candidate {
                            return None;
                        }
                    }
                    Some(e.snapshot.verified)
                })
            };
            let Some(was_verified) = precheck else {
                return;
            };
            let auth = e2ee::verify_peer_p2p_transfer_key(
                &state_arc,
                sig.from_uid,
                &sig.from,
                &transfer_id,
                epoch,
                &sig.pub_key,
                &sig.pub_key_sig,
                sig.key_id,
            )
            .await;
            let auth_fail_msg = match auth {
                CallKeyAuth::Rejected(why) => Some(format!("Resume verification failed: {why}")),
                CallKeyAuth::Unverified if was_verified => Some(
                    "Resume rejected: peer attempted to downgrade verified transfer".into(),
                ),
                _ => None,
            };
            if let Some(reason) = auth_fail_msg {
                let mut s = state_arc.lock().await;
                let self_uid = s.uid;
                if let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) {
                    let still_applicable = entry.snapshot.peer_uid == sig.from_uid
                        && entry.accepted
                        && entry.snapshot.resumable
                        && !entry.snapshot.state.is_terminal()
                        && (epoch > entry.resume_epoch
                            || (epoch == entry.resume_epoch
                                && entry.outbound_resume_epoch == Some(epoch)
                                && self_uid > entry.snapshot.peer_uid)
                            || (entry.outbound_resume_epoch.is_none()
                                && entry.snapshot.state == TransferState::Paused));
                    if still_applicable {
                        if let Some(active) = entry.active.take() {
                            active.stop.store(true, Ordering::Release);
                        }
                        entry.pending_handshake = None;
                        entry.outbound_resume_epoch = None;
                        entry.snapshot.state = TransferState::Failed;
                        entry.snapshot.retry_attempt = 0;
                        entry.snapshot.speed_bps = 0.0;
                        entry.snapshot.eta_s = -1;
                        entry.snapshot.error = Some(reason);
                        entry.snapshot.finished_at = Some(now_ms());
                        events::emit_p2p_transfer_update(entry.snapshot.clone());
                    }
                }
                return;
            }
            let remote_cands = parse_proto_candidates(&sig.candidates);
            let info = {
                let mut s = state_arc.lock().await;
                let self_uid = s.uid;
                let stun_servers = stun_list_from_state(&s);
                let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) else {
                    return;
                };
                if entry.snapshot.peer_uid != sig.from_uid {
                    return;
                }
                if !entry.accepted
                    || !entry.snapshot.resumable
                    || !matches!(
                        entry.snapshot.state,
                        TransferState::Active
                            | TransferState::Paused
                            | TransferState::Failed
                            | TransferState::Connecting
                            | TransferState::Reconnecting
                    )
                    || match entry.snapshot.direction {
                        TransferDirection::Send => entry.local_batch.is_none(),
                        TransferDirection::Receive => entry.dest_root.is_none(),
                    }
                {
                    return;
                }
                // Guard against epoch rollback, asymmetric epoch skew, and simultaneous glare:
                // - Equal epoch with our own outbound Resume (including mid-STUN gather):
                //   lower UID wins as initiator (keeps waiting for ResumeAccept); higher UID
                //   yields and accepts the peer's Resume.
                // - Older/equal epoch while we are Paused/Failed with no outbound Resume
                //   (e.g. our receiver auto-retries advanced our epoch while peer was offline):
                //   counter-initiate `resume_transfer()` at `resume_epoch + 1` (rate-limited)
                //   so both sides synchronize in 1 RTT instead of failing 4 × 25 s.
                if epoch <= entry.resume_epoch {
                    let is_glare = epoch == entry.resume_epoch
                        && entry.outbound_resume_epoch == Some(epoch);
                    if is_glare {
                        if self_uid < entry.snapshot.peer_uid {
                            return;
                        }
                    } else {
                        let should_counter = entry.outbound_resume_epoch.is_none()
                            && entry.accepted
                            && entry.snapshot.resumable
                            && matches!(
                                entry.snapshot.state,
                                TransferState::Paused | TransferState::Failed
                            )
                            && entry
                                .last_counter_resume
                                .is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
                        if should_counter {
                            entry.last_counter_resume = Some(Instant::now());
                            drop(s);
                            let _ = resume_transfer(state_arc.clone(), transfer_id.clone()).await;
                        }
                        return;
                    }
                }
                entry.outbound_resume_epoch = None;
                entry.pending_handshake = None;
                if let Some(active) = entry.active.take() {
                    active.stop.store(true, Ordering::Relaxed);
                }
                entry.resume_epoch = epoch;
                entry.snapshot.state = TransferState::Connecting;
                entry.snapshot.paused_by_peer = false;
                entry.snapshot.retry_attempt = 0;
                entry.snapshot.error = None;
                events::emit_p2p_transfer_update(entry.snapshot.clone());
                (
                    self_uid,
                    entry.snapshot.peer_uid,
                    entry.snapshot.peer_name.clone(),
                    entry.snapshot.direction,
                    entry.worker_lock.clone(),
                    stun_servers,
                )
            };
            let (self_uid, peer_uid, peer_name, dir, worker_lock, stun_servers) = info;

            // Ensure any previous worker's `DiskWorker::flush_and_join()` has finished so
            // we read exact flushed offsets and never race on the same `.part` file.
            {
                let _ = worker_lock.lock().await;
            }

            let gathered = crate::rt::spawn_blocking(move || gather_single_socket(stun_servers))
                .await
                .map_err(|e| format!("Candidate gather panicked: {e}"))
                .and_then(|r| r);
            let (sock, candidates) = match gathered {
                Ok(g) => g,
                Err(e) => {
                    fail_transfer_for_epoch(&state_arc, &transfer_id, epoch, e).await;
                    return;
                }
            };
            let local = match call_crypto::generate() {
                Ok(k) => k,
                Err(e) => {
                    fail_transfer_for_epoch(&state_arc, &transfer_id, epoch, e).await;
                    return;
                }
            };
            let pub_key = local.public.to_vec();
            let (pub_key_sig, key_id) = e2ee::sign_own_p2p_transfer_key(
                &state_arc,
                &transfer_id,
                epoch,
                peer_uid,
                &peer_name,
                &pub_key,
            )
            .await
            .unwrap_or_default();
            let keys = match crypto::derive_socket_keys(local, &sig.pub_key, &transfer_id, epoch, self_uid, peer_uid) {
                Ok(k) => k,
                Err(e) => {
                    fail_transfer_for_epoch(&state_arc, &transfer_id, epoch, e).await;
                    return;
                }
            };
            // Re-check state after STUN gather & snapshot flushed resume offsets after `worker_lock`.
            let resume_data = {
                let s = state_arc.lock().await;
                s.p2p_transfers
                    .entries
                    .get(&transfer_id)
                    .filter(|e| {
                        e.snapshot.state == TransferState::Connecting
                            && e.resume_epoch == epoch
                            && e.accepted
                            && e.snapshot.resumable
                            && match dir {
                                TransferDirection::Send => e.local_batch.is_some(),
                                TransferDirection::Receive => e.dest_root.is_some(),
                            }
                    })
                    .map(|e| {
                        (
                            e.local_batch.clone(),
                            e.dest_root.clone(),
                            e.snapshot.is_folder,
                            e.snapshot.file_count,
                            e.snapshot.total_bytes,
                            e.current_item_index,
                            e.current_item_offset,
                            current_part_path(e),
                            (dir == TransferDirection::Receive)
                                .then(|| receiver_done_tag_for(self_uid, &e.snapshot))
                                .flatten(),
                        )
                    })
            };
            let Some((batch, dest_root, is_folder, file_count, total_bytes, item_idx, item_off, part_path, done_receipt_tag)) =
                resume_data
            else {
                return;
            };
            let mut reply = empty_signal(Kind::ResumeAccept, transfer_id.clone(), peer_uid);
            reply.pub_key = pub_key;
            reply.pub_key_sig = pub_key_sig;
            reply.key_id = key_id;
            reply.candidates = candidates;
            reply.resume_epoch = epoch;
            if let Err(e) = send_central_signal(&state_arc, reply).await {
                fail_transfer_for_epoch(&state_arc, &transfer_id, epoch, e).await;
                return;
            }
            match dir {
                TransferDirection::Send => {
                    if let Some(batch) = batch {
                        spawn_sender_worker(state_arc, transfer_id, self_uid, peer_uid, epoch, sock, keys, remote_cands, batch).await;
                    }
                }
                TransferDirection::Receive => {
                    if let Some(dest_root) = dest_root {
                        let spec = ReceiverSpec {
                            dest_root,
                            is_folder,
                            expected_file_count: file_count,
                            expected_total_bytes: total_bytes,
                            resume_item_index: item_idx,
                            resume_byte_offset: item_off,
                            resume_part_path: part_path,
                            abort: None,
                            done_receipt_tag,
                        };
                        spawn_receiver_worker(state_arc, transfer_id, self_uid, peer_uid, epoch, sock, keys, remote_cands, spec).await;
                    }
                }
            }
        }

        Kind::ResumeAccept => {
            let epoch = sig.resume_epoch;
            let precheck = {
                let s = state_arc.lock().await;
                s.p2p_transfers.entries.get(&transfer_id).and_then(|e| {
                    if e.snapshot.peer_uid != sig.from_uid
                        || e.snapshot.state.is_terminal()
                        || !e.accepted
                        || !e.snapshot.resumable
                        || e.resume_epoch != epoch
                        || e.pending_handshake.as_ref().is_none_or(|hs| hs.epoch != epoch)
                    {
                        return None;
                    }
                    Some(e.snapshot.verified)
                })
            };
            let Some(was_verified) = precheck else {
                return;
            };
            let auth = e2ee::verify_peer_p2p_transfer_key(
                &state_arc,
                sig.from_uid,
                &sig.from,
                &transfer_id,
                epoch,
                &sig.pub_key,
                &sig.pub_key_sig,
                sig.key_id,
            )
            .await;
            match auth {
                CallKeyAuth::Rejected(why) => {
                    fail_transfer_for_epoch(
                        &state_arc,
                        &transfer_id,
                        epoch,
                        format!("Resume verification failed: {why}"),
                    )
                    .await;
                    return;
                }
                CallKeyAuth::Unverified if was_verified => {
                    fail_transfer_for_epoch(
                        &state_arc,
                        &transfer_id,
                        epoch,
                        "Resume rejected: peer attempted to downgrade verified transfer".into(),
                    )
                    .await;
                    return;
                }
                _ => {}
            }
            let remote_cands = parse_proto_candidates(&sig.candidates);
            let setup = {
                let mut s = state_arc.lock().await;
                let self_uid = s.uid;
                let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) else {
                    return;
                };
                if entry.snapshot.peer_uid != sig.from_uid
                    || entry.snapshot.state.is_terminal()
                    || !entry.accepted
                    || !entry.snapshot.resumable
                    || entry.resume_epoch != epoch
                    || entry.pending_handshake.as_ref().is_none_or(|hs| hs.epoch != epoch)
                {
                    return;
                }
                let Some(hs) = entry.pending_handshake.take() else {
                    return;
                };
                entry.outbound_resume_epoch = None;
                let part = current_part_path(entry);
                let done_receipt_tag = (entry.snapshot.direction == TransferDirection::Receive)
                    .then(|| receiver_done_tag_for(self_uid, &entry.snapshot))
                    .flatten();
                (
                    self_uid,
                    entry.snapshot.peer_uid,
                    entry.snapshot.direction,
                    hs,
                    entry.local_batch.clone(),
                    entry.dest_root.clone(),
                    entry.snapshot.is_folder,
                    entry.snapshot.file_count,
                    entry.snapshot.total_bytes,
                    entry.current_item_index,
                    entry.current_item_offset,
                    part,
                    done_receipt_tag,
                )
            };
            let (self_uid, peer_uid, dir, hs, batch, dest_root, is_folder, file_count, total_bytes, item_idx, item_off, part_path, done_receipt_tag) = setup;
            let keys = match crypto::derive_socket_keys(hs.local, &sig.pub_key, &transfer_id, epoch, self_uid, peer_uid) {
                Ok(k) => k,
                Err(e) => {
                    fail_transfer_for_epoch(&state_arc, &transfer_id, epoch, e).await;
                    return;
                }
            };
            match dir {
                TransferDirection::Send => {
                    if let Some(batch) = batch {
                        spawn_sender_worker(state_arc, transfer_id, self_uid, peer_uid, epoch, hs.sock, keys, remote_cands, batch).await;
                    }
                }
                TransferDirection::Receive => {
                    if let Some(dest_root) = dest_root {
                        let spec = ReceiverSpec {
                            dest_root,
                            is_folder,
                            expected_file_count: file_count,
                            expected_total_bytes: total_bytes,
                            resume_item_index: item_idx,
                            resume_byte_offset: item_off,
                            resume_part_path: part_path,
                            abort: None,
                            done_receipt_tag,
                        };
                        spawn_receiver_worker(state_arc, transfer_id, self_uid, peer_uid, epoch, hs.sock, keys, remote_cands, spec).await;
                    }
                }
            }
        }

        Kind::Complete => {}
    }
}

fn part_path_for(
    direction: TransferDirection,
    dest_root: Option<&std::path::Path>,
    is_folder: bool,
    manifest: Option<&BatchManifest>,
    item_index: u32,
) -> Option<PathBuf> {
    if direction != TransferDirection::Receive {
        return None;
    }
    let dest_root = dest_root?;
    if !is_folder {
        return Some(with_part(dest_root));
    }
    let manifest = manifest?;
    let item = manifest.items.get(item_index as usize)?;
    let (_, rel) = sanitize_remote_rel_path(&item.rel_path).ok()?;
    Some(with_part(&dest_root.join(rel)))
}

fn current_part_path(entry: &TransferEntry) -> Option<PathBuf> {
    part_path_for(
        entry.snapshot.direction,
        entry.dest_root.as_deref(),
        entry.snapshot.is_folder,
        entry.remote_manifest.as_ref(),
        entry.current_item_index,
    )
}

fn empty_signal(kind: p2p_transfer_signal::Kind, transfer_id: String, to_uid: i64) -> P2pTransferSignal {
    P2pTransferSignal {
        kind: kind as i32,
        transfer_id,
        from: String::new(),
        to: String::new(),
        from_uid: 0,
        to_uid,
        timestamp: 0,
        pub_key: Vec::new(),
        pub_key_sig: Vec::new(),
        key_id: 0,
        candidates: Vec::new(),
        display_name: String::new(),
        file_count: 0,
        total_bytes: 0,
        is_folder: false,
        preview_items: Vec::new(),
        resume_epoch: 0,
        resume_item_index: 0,
        resume_byte_offset: 0,
        reason: String::new(),
    }
}

async fn fail_transfer_for_epoch(
    state_arc: &Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: &str,
    expected_epoch: u32,
    reason: String,
) {
    let mut s = state_arc.lock().await;
    if let Some(entry) = s.p2p_transfers.entries.get_mut(transfer_id) {
        if entry.resume_epoch != expected_epoch
            || !matches!(
                entry.snapshot.state,
                TransferState::Preparing | TransferState::Connecting | TransferState::Reconnecting
            )
        {
            return;
        }
        if let Some(active) = entry.active.take() {
            active.stop.store(true, Ordering::Release);
        }
        entry.pending_handshake = None;
        entry.outbound_resume_epoch = None;
        if !entry.snapshot.resumable {
            clear_entry_payloads(entry);
        }
        entry.snapshot.state = TransferState::Failed;
        entry.snapshot.retry_attempt = 0;
        entry.snapshot.speed_bps = 0.0;
        entry.snapshot.eta_s = -1;
        entry.snapshot.error = Some(reason);
        entry.snapshot.finished_at = Some(now_ms());
        events::emit_p2p_transfer_update(entry.snapshot.clone());
    }
}

/// Handle a transient reconnect/resume failure (gather/send error, 25 s timeout, or
/// `PeerOffline`). When the receiver is in `Reconnecting` with auto-retry attempts left,
/// schedules the next backoff attempt instead of aborting at attempt 1/3.
async fn fail_or_retry_reconnect(
    state_arc: &Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: &str,
    expected_epoch: Option<u32>,
    reason: String,
) {
    let next_auto_retry = {
        let mut s = state_arc.lock().await;
        let Some(entry) = s.p2p_transfers.entries.get_mut(transfer_id) else {
            return;
        };
        if entry.snapshot.state.is_terminal() {
            return;
        }
        if let Some(ep) = expected_epoch {
            if entry.resume_epoch != ep {
                return;
            }
        } else if matches!(
            entry.snapshot.state,
            TransferState::Paused | TransferState::Active
        ) {
            // Do not overwrite Paused/Active with Failed on a bounced `PeerOffline`.
            return;
        }
        if entry.snapshot.state == TransferState::Reconnecting
            && entry.snapshot.direction == TransferDirection::Receive
            && entry.accepted
            && entry.snapshot.resumable
            && entry.auto_retries_used < MAX_AUTO_RETRIES
        {
            entry.outbound_resume_epoch = None;
            entry.pending_handshake = None;
            entry.auto_retries_used += 1;
            let attempt = entry.auto_retries_used;
            entry.snapshot.retry_attempt = attempt;
            events::emit_p2p_transfer_update(entry.snapshot.clone());
            Some((attempt, entry.resume_epoch))
        } else {
            if let Some(active) = entry.active.take() {
                active.stop.store(true, Ordering::Release);
            }
            entry.pending_handshake = None;
            entry.outbound_resume_epoch = None;
            entry.snapshot.resumable = entry.accepted && entry.snapshot.resumable;
            if !entry.snapshot.resumable {
                clear_entry_payloads(entry);
            }
            entry.snapshot.state = TransferState::Failed;
            entry.snapshot.retry_attempt = 0;
            entry.snapshot.speed_bps = 0.0;
            entry.snapshot.eta_s = -1;
            entry.snapshot.error = Some(reason);
            entry.snapshot.finished_at = Some(now_ms());
            events::emit_p2p_transfer_update(entry.snapshot.clone());
            None
        }
    };

    if let Some((attempt, epoch_snap)) = next_auto_retry {
        let state_retry = state_arc.clone();
        let tid_retry = transfer_id.to_string();
        crate::rt::spawn(async move {
            let delay = RETRY_BACKOFFS_SECS
                .get((attempt as usize).saturating_sub(1))
                .copied()
                .unwrap_or(10);
            tokio::time::sleep(Duration::from_secs(delay)).await;
            let still_reconnecting = {
                let s = state_retry.lock().await;
                s.p2p_transfers.entries.get(&tid_retry).is_some_and(|e| {
                    e.snapshot.state == TransferState::Reconnecting
                        && e.resume_epoch == epoch_snap
                })
            };
            if still_reconnecting {
                let _ = resume_transfer_boxed(state_retry, tid_retry).await;
            }
        });
    }
}

async fn fail_transfer(
    state_arc: &Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: &str,
    reason: String,
) {
    let mut s = state_arc.lock().await;
    let own_uid = s.uid;
    if let Some(entry) = s.p2p_transfers.entries.get_mut(transfer_id) {
        if entry.snapshot.state.is_terminal() {
            return;
        }
        if let Some(active) = entry.active.take() {
            active.stop.store(true, Ordering::Release);
        }
        entry.pending_handshake = None;
        entry.outbound_resume_epoch = None;
        if !entry.snapshot.resumable {
            clear_entry_payloads(entry);
        }
        entry.snapshot.state = TransferState::Failed;
        entry.snapshot.speed_bps = 0.0;
        entry.snapshot.eta_s = -1;
        entry.snapshot.error = Some(reason);
        entry.snapshot.finished_at = Some(now_ms());
        emit_and_maybe_persist_receipt(entry, own_uid, false);
    }
}

fn receiver_done_tag_for(self_uid: i64, snap: &TransferSnapshot) -> Option<[u8; 32]> {
    compute_own_tag_for_snapshot(
        ReceiptRole::Receiver,
        snap.peer_uid,
        self_uid,
        snap,
        P2pReceiptOutcome::Done,
    )
}

/// Emit a live transfer snapshot and, if the sender reached a final non-resumable
/// state with both sender and receiver Dual Self-HMAC tags present, persist an E2EE
/// DM receipt to central so the transfer log lives in chat history.
fn emit_and_maybe_persist_receipt(
    entry: &mut TransferEntry,
    own_uid: i64,
    force_on_fail: bool,
) {
    events::emit_p2p_transfer_update(entry.snapshot.clone());
    persist_receipt_if_needed(entry, own_uid, force_on_fail);
}

fn persist_receipt_if_needed(entry: &mut TransferEntry, own_uid: i64, force_on_fail: bool) {
    if entry.receipt_persisted || entry.snapshot.direction != TransferDirection::Send {
        return;
    }
    let snap = &entry.snapshot;
    let should_persist = match snap.state {
        TransferState::Done | TransferState::Declined | TransferState::Cancelled => true,
        TransferState::Failed => {
            !snap.resumable
                && (force_on_fail
                    || entry.accepted
                    || snap.error.as_deref().is_some_and(|e| {
                        e.contains("NAT")
                            || e.contains("Key verification")
                            || e.contains("worker crashed")
                            || e.contains("SHA-256")
                    }))
        }
        _ => false,
    };
    if !should_persist {
        return;
    }
    // Fail-closed: only persist a receipt card when BOTH parties have cryptographically
    // authenticated this exact transfer & terminal outcome with their own E2EE identity.
    let (outcome, receiver_tag) = match snap.state {
        TransferState::Done => (P2pReceiptOutcome::Done, entry.receiver_done_tag),
        TransferState::Declined => (P2pReceiptOutcome::Declined, entry.receiver_declined_tag),
        TransferState::Cancelled => (P2pReceiptOutcome::Cancelled, entry.receiver_cancel_tag),
        TransferState::Failed => (P2pReceiptOutcome::Failed, entry.receiver_fail_tag),
        _ => return,
    };
    let Some(receiver_tag) = receiver_tag else {
        return;
    };
    let Some(sender_tag) = compute_own_tag_for_snapshot(
        ReceiptRole::Sender,
        own_uid,
        snap.peer_uid,
        snap,
        outcome,
    ) else {
        return;
    };
    let Some(receipt) = P2pTransferReceipt::from_snapshot(snap, sender_tag, receiver_tag) else {
        return;
    };
    entry.receipt_persisted = true;
    let peer_uid = snap.peer_uid;
    let peer_name = snap.peer_name.clone();
    let nonce = format!("p2p-receipt:{}", snap.transfer_id);
    let encoded = receipt.encode();
    crate::rt::spawn(async move {
        let res = crate::api::messaging::send_private_message(
            crate::api::messaging::SendPrivateMessageArgs {
                recipient: peer_name,
                recipient_uid: Some(peer_uid),
                message: encoded,
                reply_to: None,
                nonce: Some(nonce),
            },
        )
        .await;
        if let Err(e) = res {
            log::warn!("[p2p_xfer] failed to persist transfer receipt DM: {e}");
        }
    });
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
async fn spawn_sender_worker(
    state_arc: Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: String,
    self_uid: i64,
    peer_uid: i64,
    epoch: u32,
    sock: UdpSocket,
    keys: crate::media::media_socket::SocketKeys,
    remote_cands: Vec<RemoteCandidate>,
    batch: LocalBatch,
) {
    let self_id = self_uid.to_string();
    let sealed = Arc::new(MediaSocket::sealed(sock, keys, &self_id));
    let stop = Arc::new(AtomicBool::new(false));
    let abort = Arc::new(AtomicBool::new(false));
    let (upload_limit, worker_lock) = {
        let mut s = state_arc.lock().await;
        let wl = if let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) {
            if entry.resume_epoch != epoch
                || !matches!(
                    entry.snapshot.state,
                    TransferState::Connecting | TransferState::Reconnecting
                )
            {
                return;
            }
            if let Some(prev) = entry.active.replace(ActiveHandle {
                stop: stop.clone(),
                abort: abort.clone(),
                sock: Some(sealed.clone()),
            }) {
                prev.stop.store(true, Ordering::Relaxed);
            }
            entry.worker_lock.clone()
        } else {
            return;
        };
        (s.p2p_transfers.upload_limit_bps.clone(), wl)
    };

    let state_bg = state_arc.clone();
    let tid = transfer_id.clone();
    let stop_finish = stop.clone();
    crate::rt::spawn(async move {
        let worker_guard = worker_lock.lock_owned().await;
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let stop_w = stop.clone();
        let sealed_w = sealed.clone();
        let state_prog = state_bg.clone();
        let tid_prog = tid.clone();
        let rt_handle = tokio::runtime::Handle::current();

        let outcome = crate::rt::spawn_blocking(move || -> (Result<Option<[u8; 32]>, TransportError>, Option<(u32, u64, u64)>) {
            let punched = match punch::punch(&sealed_w, &self_id, &remote_cands, PUNCH_DEADLINE, &stop_w) {
                Ok(p) => p,
                Err(e) => {
                    return (
                        Err(match e {
                            PunchError::Aborted => TransportError::Stopped,
                            PunchError::NoPath => TransportError::Io(
                                "Couldn't connect directly (strict/symmetric NAT)".into(),
                            ),
                            PunchError::Io(m) => TransportError::Io(m),
                        }),
                        None,
                    );
                }
            };

            let path_label = if punched.kind == CandidateKind::Host {
                "LAN".to_string()
            } else {
                "Direct".to_string()
            };
            {
                let st = state_prog.clone();
                let id = tid_prog.clone();
                let stop_chk = stop_w.clone();
                rt_handle.spawn(async move {
                    let mut s = st.lock().await;
                    if let Some(entry) = s.p2p_transfers.entries.get_mut(&id) {
                        let is_current = entry.resume_epoch == epoch
                            && entry
                                .active
                                .as_ref()
                                .is_some_and(|a| Arc::ptr_eq(&a.stop, &stop_chk));
                        if is_current
                            && matches!(
                                entry.snapshot.state,
                                TransferState::Connecting | TransferState::Reconnecting
                            )
                        {
                            entry.auto_retries_used = 0;
                            entry.snapshot.retry_attempt = 0;
                            entry.snapshot.state = TransferState::Active;
                            entry.snapshot.path_kind = Some(path_label);
                            events::emit_p2p_transfer_update(entry.snapshot.clone());
                        }
                    }
                });
            }

            let mut sender = ReliableSender::new(sealed_w, self_id, stop_w.clone(), upload_limit);
            if let Some(rtt_ms) = punched.rtt_ms {
                sender.seed_rtt(Duration::from_secs_f64((rtt_ms / 1000.0).clamp(0.001, 2.0)));
            }
            let mut last_emit = Instant::now();
            let mut last_speed_t = Instant::now();
            let mut last_speed_bytes: Option<u64> = None;
            let mut ewma_bps: f64 = 0.0;
            let mut latest_pos: Option<(u32, u64, u64)> = None;

            let res = run_sender_stream(&mut sender, &batch, |p| {
                latest_pos = Some((p.current_item_index, p.current_item_offset, p.transferred_bytes));
                let now = Instant::now();
                match last_speed_bytes {
                    None => {
                        last_speed_bytes = Some(p.transferred_bytes);
                        last_speed_t = now;
                    }
                    Some(prev_bytes) => {
                        let dt_s = now.duration_since(last_speed_t);
                        if dt_s >= SPEED_SAMPLE_INTERVAL {
                            let delta = p.transferred_bytes.saturating_sub(prev_bytes) as f64;
                            let inst = delta / dt_s.as_secs_f64().max(0.001);
                            ewma_bps = if ewma_bps <= 0.0 { inst } else { 0.35 * inst + 0.65 * ewma_bps };
                            last_speed_t = now;
                            last_speed_bytes = Some(p.transferred_bytes);
                        }
                    }
                }
                if now.duration_since(last_emit) >= PROGRESS_EMIT_INTERVAL {
                    last_emit = now;
                    let rem = p.total_bytes.saturating_sub(p.transferred_bytes) as f64;
                    let eta_s = if ewma_bps > 1.0 { (rem / ewma_bps).ceil() as i64 } else { -1 };
                    let st = state_prog.clone();
                    let id = tid_prog.clone();
                    let stop_chk = stop_w.clone();
                    let speed = ewma_bps;
                    rt_handle.spawn(async move {
                        let mut s = st.lock().await;
                        if let Some(entry) = s.p2p_transfers.entries.get_mut(&id) {
                            let is_current = entry.resume_epoch == epoch
                                && entry
                                    .active
                                    .as_ref()
                                    .is_some_and(|a| Arc::ptr_eq(&a.stop, &stop_chk));
                            if is_current && entry.snapshot.state == TransferState::Active {
                                entry.current_item_index = p.current_item_index;
                                entry.current_item_offset = p.current_item_offset;
                                entry.snapshot.transferred_bytes = p.transferred_bytes;
                                entry.snapshot.speed_bps = speed;
                                entry.snapshot.eta_s = eta_s;
                                events::emit_p2p_transfer_update(entry.snapshot.clone());
                            }
                        }
                    });
                }
            });
            (res, latest_pos)
        })
        .await;

        match outcome {
            Ok((Ok(done_tag), latest_pos)) => {
                finish_worker(state_bg, tid, peer_uid, epoch, stop_finish, Ok(Ok(())), done_tag, None, latest_pos, None, worker_guard).await
            }
            Ok((Err(e), latest_pos)) => {
                finish_worker(state_bg, tid, peer_uid, epoch, stop_finish, Ok(Err(e)), None, None, latest_pos, None, worker_guard).await
            }
            Err(j) => {
                finish_worker(state_bg, tid, peer_uid, epoch, stop_finish, Err(j), None, None, None, None, worker_guard).await
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn spawn_receiver_worker(
    state_arc: Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: String,
    self_uid: i64,
    peer_uid: i64,
    epoch: u32,
    sock: UdpSocket,
    keys: crate::media::media_socket::SocketKeys,
    remote_cands: Vec<RemoteCandidate>,
    spec: ReceiverSpec,
) {
    let self_id = self_uid.to_string();
    let sealed = Arc::new(MediaSocket::sealed(sock, keys, &self_id));
    let stop = Arc::new(AtomicBool::new(false));
    let abort = Arc::new(AtomicBool::new(false));
    let mut spec = spec;
    spec.abort = Some(abort.clone());
    let (download_limit, worker_lock) = {
        let mut s = state_arc.lock().await;
        let wl = if let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) {
            if entry.resume_epoch != epoch
                || !matches!(
                    entry.snapshot.state,
                    TransferState::Connecting | TransferState::Reconnecting
                )
            {
                return;
            }
            if let Some(prev) = entry.active.replace(ActiveHandle {
                stop: stop.clone(),
                abort: abort.clone(),
                sock: Some(sealed.clone()),
            }) {
                prev.stop.store(true, Ordering::Relaxed);
            }
            entry.worker_lock.clone()
        } else {
            return;
        };
        (s.p2p_transfers.download_limit_bps.clone(), wl)
    };

    let state_bg = state_arc.clone();
    let tid = transfer_id.clone();
    let stop_finish = stop.clone();
    let dest_info = Some((
        spec.dest_root.clone(),
        spec.is_folder,
        spec.resume_part_path.clone(),
    ));
    crate::rt::spawn(async move {
        let worker_guard = worker_lock.lock_owned().await;
        if stop.load(Ordering::Relaxed) {
            finish_worker(
                state_bg,
                tid,
                peer_uid,
                epoch,
                stop_finish,
                Ok(Err(TransportError::Stopped)),
                None,
                None,
                None,
                dest_info,
                worker_guard,
            )
            .await;
            return;
        }
        let stop_w = stop.clone();
        let sealed_w = sealed.clone();
        let state_prog = state_bg.clone();
        let tid_prog = tid.clone();
        let rt_handle = tokio::runtime::Handle::current();

        let outcome = crate::rt::spawn_blocking(move || -> (Result<BatchManifest, TransportError>, Option<BatchManifest>, Option<(u32, u64, u64)>) {
            let punched = match punch::punch(&sealed_w, &self_id, &remote_cands, PUNCH_DEADLINE, &stop_w) {
                Ok(p) => p,
                Err(e) => {
                    return (
                        Err(match e {
                            PunchError::Aborted => TransportError::Stopped,
                            PunchError::NoPath => TransportError::Io(
                                "Couldn't connect directly (strict/symmetric NAT)".into(),
                            ),
                            PunchError::Io(m) => TransportError::Io(m),
                        }),
                        None,
                        None,
                    );
                }
            };

            let path_label = if punched.kind == CandidateKind::Host {
                "LAN".to_string()
            } else {
                "Direct".to_string()
            };
            {
                let st = state_prog.clone();
                let id = tid_prog.clone();
                let stop_chk = stop_w.clone();
                rt_handle.spawn(async move {
                    let mut s = st.lock().await;
                    if let Some(entry) = s.p2p_transfers.entries.get_mut(&id) {
                        let is_current = entry.resume_epoch == epoch
                            && entry
                                .active
                                .as_ref()
                                .is_some_and(|a| Arc::ptr_eq(&a.stop, &stop_chk));
                        if is_current
                            && matches!(
                                entry.snapshot.state,
                                TransferState::Connecting | TransferState::Reconnecting
                            )
                        {
                            entry.auto_retries_used = 0;
                            entry.snapshot.retry_attempt = 0;
                            entry.snapshot.state = TransferState::Active;
                            entry.snapshot.path_kind = Some(path_label);
                            events::emit_p2p_transfer_update(entry.snapshot.clone());
                        }
                    }
                });
            }

            let mut receiver = ReliableReceiver::new(sealed_w, self_id, stop_w.clone(), download_limit);
            let mut last_emit = Instant::now();
            let mut last_speed_t = Instant::now();
            let mut last_speed_bytes: Option<u64> = None;
            let mut ewma_bps: f64 = 0.0;
            let mut latest_pos: Option<(u32, u64, u64)> = None;
            let mut captured_manifest: Option<BatchManifest> = None;

            let state_m = state_prog.clone();
            let tid_m = tid_prog.clone();
            let stop_m = stop_w.clone();
            let rt_m = rt_handle.clone();
            let res = run_receiver_stream(
                &mut receiver,
                &spec,
                |manifest| {
                    captured_manifest = Some(manifest.clone());
                    let st = state_m.clone();
                    let id = tid_m.clone();
                    let stop_chk = stop_m.clone();
                    let m = manifest.clone();
                    rt_m.spawn(async move {
                        let mut s = st.lock().await;
                        if let Some(entry) = s.p2p_transfers.entries.get_mut(&id) {
                            let is_current = entry.resume_epoch == epoch
                                && entry
                                    .active
                                    .as_ref()
                                    .is_some_and(|a| Arc::ptr_eq(&a.stop, &stop_chk));
                            if is_current {
                                entry.remote_manifest = Some(m);
                            }
                        }
                    });
                },
                |p| {
                    latest_pos = Some((p.current_item_index, p.current_item_offset, p.transferred_bytes));
                    let now = Instant::now();
                    match last_speed_bytes {
                        None => {
                            last_speed_bytes = Some(p.transferred_bytes);
                            last_speed_t = now;
                        }
                        Some(prev_bytes) => {
                            let dt_s = now.duration_since(last_speed_t);
                            if dt_s >= SPEED_SAMPLE_INTERVAL {
                                let delta = p.transferred_bytes.saturating_sub(prev_bytes) as f64;
                                let inst = delta / dt_s.as_secs_f64().max(0.001);
                                ewma_bps = if ewma_bps <= 0.0 { inst } else { 0.35 * inst + 0.65 * ewma_bps };
                                last_speed_t = now;
                                last_speed_bytes = Some(p.transferred_bytes);
                            }
                        }
                    }
                    if now.duration_since(last_emit) >= PROGRESS_EMIT_INTERVAL {
                        last_emit = now;
                        let rem = p.total_bytes.saturating_sub(p.transferred_bytes) as f64;
                        let eta_s = if ewma_bps > 1.0 { (rem / ewma_bps).ceil() as i64 } else { -1 };
                        let st = state_prog.clone();
                        let id = tid_prog.clone();
                        let stop_chk = stop_w.clone();
                        let speed = ewma_bps;
                        rt_handle.spawn(async move {
                            let mut s = st.lock().await;
                            if let Some(entry) = s.p2p_transfers.entries.get_mut(&id) {
                                let is_current = entry.resume_epoch == epoch
                                    && entry
                                        .active
                                        .as_ref()
                                        .is_some_and(|a| Arc::ptr_eq(&a.stop, &stop_chk));
                                if is_current && entry.snapshot.state == TransferState::Active {
                                    entry.current_item_index = p.current_item_index;
                                    entry.current_item_offset = p.current_item_offset;
                                    entry.snapshot.transferred_bytes = p.transferred_bytes;
                                    entry.snapshot.speed_bps = speed;
                                    entry.snapshot.eta_s = eta_s;
                                    events::emit_p2p_transfer_update(entry.snapshot.clone());
                                }
                            }
                        });
                    }
                },
            );
            (res, captured_manifest, latest_pos)
        })
        .await;

        match outcome {
            Ok((Ok(manifest), _, latest_pos)) => {
                finish_worker(state_bg, tid, peer_uid, epoch, stop_finish, Ok(Ok(())), None, Some(manifest), latest_pos, dest_info, worker_guard).await
            }
            Ok((Err(e), captured_manifest, latest_pos)) => {
                finish_worker(state_bg, tid, peer_uid, epoch, stop_finish, Ok(Err(e)), None, captured_manifest, latest_pos, dest_info, worker_guard).await
            }
            Err(j) => {
                finish_worker(state_bg, tid, peer_uid, epoch, stop_finish, Err(j), None, None, None, dest_info, worker_guard).await
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn finish_worker(
    state_arc: Arc<tokio::sync::Mutex<AppState>>,
    transfer_id: String,
    peer_uid: i64,
    epoch: u32,
    worker_stop: Arc<AtomicBool>,
    outcome: Result<Result<(), TransportError>, tokio::task::JoinError>,
    receiver_done_tag: Option<[u8; 32]>,
    received_manifest: Option<BatchManifest>,
    final_pos: Option<(u32, u64, u64)>,
    dest_info: Option<(PathBuf, bool, Option<PathBuf>)>,
    worker_guard: tokio::sync::OwnedMutexGuard<()>,
) {
    let mut send_complete = false;
    let mut part_to_delete: Option<PathBuf> = None;
    {
        let mut s = state_arc.lock().await;
        let own_uid = s.uid;
        // Bind `worker_guard` after `s` so Rust's LIFO drop order guarantees the worker lock
        // is always released BEFORE `state_arc` on every exit path, closing the micro-window
        // where a concurrent Cancel sees `worker_lock.try_lock().is_err()` after `finish_worker`
        // has already exited.
        let worker_guard = worker_guard;
        let Some(entry) = s.p2p_transfers.entries.get_mut(&transfer_id) else {
            // Entry was already removed (e.g., Cancel -> immediate Remove/Clear or logout)
            // while the receiver worker was exiting: clean up any leftover `.part` file.
            if !matches!(outcome, Ok(Ok(()))) {
                if let Some((dest_root, is_folder, resume_part)) = dest_info {
                    let idx = final_pos.map_or(0, |(i, _, _)| i);
                    let orphaned = part_path_for(
                        TransferDirection::Receive,
                        Some(&dest_root),
                        is_folder,
                        received_manifest.as_ref(),
                        idx,
                    )
                    .or(resume_part);
                    drop(worker_guard);
                    drop(s);
                    if let Some(p) = orphaned {
                        let _ = crate::rt::spawn_blocking(move || {
                            let _ = std::fs::remove_file(p);
                        })
                        .await;
                    }
                    return;
                }
            }
            return;
        };
        // 1. If the transfer was already cancelled (local Cancel or Central Kind::Cancel
        //    already transitioned state and stashed `pending_delete_part`), always drain
        //    `pending_delete_part` AND clean up any active `.part` from `final_pos` regardless
        //    of whether the worker exited with `Stopped` or `PeerAborted`.
        if entry.snapshot.state == TransferState::Cancelled {
            let mut dels = Vec::new();
            if let Some(p) = entry.pending_delete_part.take() {
                dels.push(p);
            }
            if let Some((idx, _, _)) = final_pos {
                if let Some(p) = part_path_for(
                    entry.snapshot.direction,
                    entry.dest_root.as_deref(),
                    entry.snapshot.is_folder,
                    received_manifest.as_ref().or(entry.remote_manifest.as_ref()),
                    idx,
                ) {
                    if !dels.contains(&p) {
                        dels.push(p);
                    }
                }
            }
            drop(worker_guard);
            drop(s);
            if !dels.is_empty() {
                let _ = crate::rt::spawn_blocking(move || {
                    for p in dels {
                        let _ = std::fs::remove_file(p);
                    }
                })
                .await;
            }
            return;
        }

        // 2. Because `worker_lock` strictly serializes worker execution, persist flushed
        //    resume offsets and `received_manifest` for any non-terminal or still-resumable
        //    transfer even if `Kind::Pause` / `fail_transfer*` already took `entry.active`
        //    or a fast `Kind::Resume` already bumped `entry.resume_epoch` while awaiting
        //    `worker_lock`.
        if (!entry.snapshot.state.is_terminal() || entry.snapshot.resumable)
            && epoch <= entry.resume_epoch
        {
            if let Some((idx, off, xfer)) = final_pos {
                entry.current_item_index = idx;
                entry.current_item_offset = off;
                entry.snapshot.transferred_bytes = xfer.max(entry.snapshot.transferred_bytes);
            }
            if let Some(m) = received_manifest {
                entry.remote_manifest = Some(m);
            }
        }

        if matches!(outcome, Ok(Err(TransportError::Stopped))) {
            return;
        }
        // Ignore exits from superseded workers (e.g. a slow-exiting prior epoch),
        // except allow a completed transfer (`Ok(Ok(()))`) from the current epoch to
        // finalize `Paused -> Done` if Pause raced right after the stream finished.
        let completed_current = matches!(outcome, Ok(Ok(())))
            && entry.resume_epoch == epoch
            && !entry.snapshot.state.is_terminal();
        let is_current = entry.resume_epoch == epoch
            && entry
                .active
                .as_ref()
                .is_some_and(|a| Arc::ptr_eq(&a.stop, &worker_stop));
        if !is_current && !completed_current {
            return;
        }
        entry.active = None;
        match outcome {
            Ok(Ok(())) => {
                if let Some(tag) = receiver_done_tag {
                    entry.receiver_done_tag = Some(tag);
                }
                clear_entry_payloads(entry);
                entry.snapshot.state = TransferState::Done;
                entry.snapshot.resumable = false;
                entry.snapshot.paused_by_peer = false;
                entry.snapshot.transferred_bytes = entry.snapshot.total_bytes;
                entry.snapshot.speed_bps = 0.0;
                entry.snapshot.eta_s = 0;
                entry.snapshot.finished_at = Some(now_ms());
                entry.snapshot.error = None;
                emit_and_maybe_persist_receipt(entry, own_uid, false);
                send_complete = true;
            }
            Ok(Err(TransportError::Stopped)) => {
                // Handled above.
            }
            Ok(Err(TransportError::PausedByPeer)) => {
                if !entry.snapshot.state.is_terminal() {
                    entry.snapshot.state = TransferState::Paused;
                    entry.snapshot.speed_bps = 0.0;
                    entry.snapshot.eta_s = -1;
                    entry.snapshot.paused_by_peer = true;
                    events::emit_p2p_transfer_update(entry.snapshot.clone());
                }
            }
            Ok(Err(TransportError::PeerAborted(reason))) => {
                if !entry.snapshot.state.is_terminal() {
                    part_to_delete = current_part_path(entry);
                    clear_entry_payloads(entry);
                    entry.snapshot.state = TransferState::Cancelled;
                    entry.snapshot.resumable = false;
                    entry.snapshot.speed_bps = 0.0;
                    entry.snapshot.eta_s = -1;
                    entry.snapshot.finished_at = Some(now_ms());
                    entry.snapshot.error = Some(if reason.is_empty() {
                        "Cancelled by peer".into()
                    } else {
                        reason
                    });
                    emit_and_maybe_persist_receipt(entry, own_uid, false);
                }
            }
            Ok(Err(err)) => {
                if !entry.snapshot.state.is_terminal() {
                    let msg = err.to_string();
                    let is_integrity = msg.contains("SHA-256") || msg.contains("disagrees with manifest");
                    let is_initial_nat = msg.contains("strict/symmetric NAT") && entry.snapshot.transferred_bytes == 0;
                    let can_auto_retry = entry.accepted
                        && !is_integrity
                        && !is_initial_nat
                        && entry.auto_retries_used < MAX_AUTO_RETRIES
                        && matches!(err, TransportError::Timeout | TransportError::Io(_));

                    if can_auto_retry {
                        entry.auto_retries_used += 1;
                        let attempt = entry.auto_retries_used;
                        entry.snapshot.state = TransferState::Reconnecting;
                        entry.snapshot.retry_attempt = attempt;
                        entry.snapshot.speed_bps = 0.0;
                        entry.snapshot.eta_s = -1;
                        entry.snapshot.error = None;
                        let dir = entry.snapshot.direction;
                        let epoch_snapshot = entry.resume_epoch;
                        events::emit_p2p_transfer_update(entry.snapshot.clone());
                        drop(worker_guard);
                        drop(s);

                        // Receiver drives automatic RESUME with backoff; sender waits cleanly
                        // for the receiver's RESUME signal before surfacing Failed (resumable).
                        let state_retry = state_arc.clone();
                        let tid_retry = transfer_id.clone();
                        crate::rt::spawn(async move {
                            match dir {
                                TransferDirection::Receive => {
                                    let delay = RETRY_BACKOFFS_SECS
                                        .get((attempt as usize).saturating_sub(1))
                                        .copied()
                                        .unwrap_or(10);
                                    tokio::time::sleep(Duration::from_secs(delay)).await;
                                    let still_reconnecting = {
                                        let s = state_retry.lock().await;
                                        s.p2p_transfers.entries.get(&tid_retry).is_some_and(|e| {
                                            e.snapshot.state == TransferState::Reconnecting
                                                && e.resume_epoch == epoch_snapshot
                                        })
                                    };
                                    if still_reconnecting {
                                        let _ = resume_transfer(state_retry, tid_retry).await;
                                    }
                                }
                                TransferDirection::Send => {
                                    tokio::time::sleep(SENDER_RECONNECT_WAIT).await;
                                    let mut s = state_retry.lock().await;
                                    if let Some(entry) = s.p2p_transfers.entries.get_mut(&tid_retry) {
                                        if entry.snapshot.state == TransferState::Reconnecting
                                            && entry.resume_epoch == epoch_snapshot
                                        {
                                            entry.snapshot.state = TransferState::Failed;
                                            entry.snapshot.retry_attempt = 0;
                                            entry.snapshot.finished_at = Some(now_ms());
                                            entry.snapshot.error = Some("Connection interrupted — resume when peer is back".into());
                                            events::emit_p2p_transfer_update(entry.snapshot.clone());
                                        }
                                    }
                                }
                            }
                        });
                        return;
                    }

                    entry.snapshot.state = TransferState::Failed;
                    entry.snapshot.retry_attempt = 0;
                    entry.snapshot.speed_bps = 0.0;
                    entry.snapshot.eta_s = -1;
                    entry.snapshot.finished_at = Some(now_ms());
                    entry.snapshot.resumable = entry.accepted && !is_integrity;
                    if !entry.snapshot.resumable {
                        part_to_delete = current_part_path(entry);
                        clear_entry_payloads(entry);
                    }
                    entry.snapshot.error = Some(if entry.snapshot.resumable && entry.snapshot.transferred_bytes > 0 {
                        "Connection interrupted".into()
                    } else {
                        msg
                    });
                    emit_and_maybe_persist_receipt(entry, own_uid, true);
                }
            }
            Err(join_err) => {
                if !entry.snapshot.state.is_terminal() {
                    part_to_delete = current_part_path(entry);
                    entry.snapshot.state = TransferState::Failed;
                    entry.snapshot.resumable = false;
                    clear_entry_payloads(entry);
                    entry.snapshot.speed_bps = 0.0;
                    entry.snapshot.eta_s = -1;
                    entry.snapshot.finished_at = Some(now_ms());
                    entry.snapshot.error = Some(format!("Transfer worker crashed: {join_err}"));
                    emit_and_maybe_persist_receipt(entry, own_uid, true);
                }
            }
        }
    }
    if let Some(p) = part_to_delete {
        let _ = crate::rt::spawn_blocking(move || {
            let _ = std::fs::remove_file(p);
        })
        .await;
    }
    if send_complete {
        let _ = send_central_signal(
            &state_arc,
            empty_signal(p2p_transfer_signal::Kind::Complete, transfer_id, peer_uid),
        )
        .await;
    }
}
