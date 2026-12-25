//! Command API and inbound handlers for E2EE live stream annotations:
//! - **Community voice channels**: MLS-sealed `STREAM_ANNOTATION` over TCP via a
//!   single FIFO outbound channel (strict ordering, 0 per-packet task spawns).
//! - **P2P DM calls**: Direct P2P UDP over the call's `MediaSocket::Sealed`
//!   (`PACKET_TYPE_ANNOTATION = 14`, `PACKET_TYPE_ANNOTATION_ACK = 15`), with
//!   zero Central server involvement — ephemeral ops sent once unreliably,
//!   discrete state ops delivered with lightweight ACK + bounded retry.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use arc_swap::ArcSwapOption;
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::annotations::{self, body_is_reliable, MAX_SEALED_PAYLOAD};
use crate::api::CoreError;
use crate::events::{self, StreamAnnotationPayload, StreamAnnotationPolicyPayload};
use crate::media::frame_crypto::SharedKeyRing;
use crate::media::media_socket::MediaSocket;
use crate::media::packet::{
    encode_annotation_packet, ANN_FLAG_POLICY_ENABLED, ANN_FLAG_POLICY_FRIENDS_ONLY,
    ANN_FLAG_POLICY_UPDATE, ANN_FLAG_RELIABLE, ANNOTATION_MAX_BODY, ANNOTATION_MAX_PACKET,
};
use crate::net::connection::build_packet;
use crate::net::proto::{packet, StreamAnnotation};
use crate::state::{self, AppState};

const OUTBOUND_QUEUE_CAP: usize = 256;
const EPHEMERAL_SHED_THRESHOLD: usize = OUTBOUND_QUEUE_CAP * 3 / 4;
const P2P_RETRY_COUNT: usize = 4;
const P2P_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// O(1) 256-bit sliding deduplication window for P2P reliable annotation `msg_id`s.
#[derive(Default)]
struct SeenIdWindow {
    seen_any: bool,
    highest: u32,
    bits: [u64; 4],
}

impl SeenIdWindow {
    fn clear(&mut self) {
        self.seen_any = false;
        self.highest = 0;
        self.bits = [0; 4];
    }

    fn shift_up(&mut self, n: usize) {
        if n >= 256 {
            self.bits = [0; 4];
            return;
        }
        let ws = n / 64;
        let bs = n % 64;
        if ws == 0 && bs == 0 {
            return;
        }
        for w in (ws..4).rev() {
            let src = w - ws;
            let mut v = self.bits[src] << bs;
            if bs > 0 && src >= 1 {
                v |= self.bits[src - 1] >> (64 - bs);
            }
            self.bits[w] = v;
        }
        self.bits[..ws].fill(0);
    }

    /// Returns `true` if `id` is newly seen and recorded; `false` if duplicate/stale.
    fn accept(&mut self, id: u32) -> bool {
        if !self.seen_any {
            self.seen_any = true;
            self.highest = id;
            self.bits = [1, 0, 0, 0];
            return true;
        }
        let diff = id.wrapping_sub(self.highest) as i32;
        if diff > 0 {
            self.shift_up(diff as usize);
            self.highest = id;
            self.bits[0] |= 1;
            return true;
        }
        let behind = self.highest.wrapping_sub(id) as usize;
        if behind >= 256 {
            return false;
        }
        let word = behind / 64;
        let mask = 1u64 << (behind % 64);
        if (self.bits[word] & mask) != 0 {
            return false;
        }
        self.bits[word] |= mask;
        true
    }
}

struct P2pTransport {
    socket: Arc<MediaSocket>,
    self_uid: i64,
    peer_uid: i64,
}

struct PendingAck {
    tx: oneshot::Sender<()>,
    has_policy: bool,
    has_perm: bool,
    /// True when the packet carries a reliable body other than `PermissionState`
    /// (e.g., `ClearUser` piggybacked with `p2p_policy`) so subsequent policy toggles
    /// never supersede and cancel its retries.
    has_other_body: bool,
}

#[derive(Default)]
struct P2pAnnotationState {
    transport: Option<P2pTransport>,
    /// Recently received reliable `msg_id`s from the active call peer for O(1) deduplication.
    seen_ids: SeenIdWindow,
    /// Highest inbound `msg_id` applied for policy updates (suppresses out-of-order flips).
    highest_policy_msg_id: Option<u32>,
    /// Highest inbound `msg_id` applied for `PermissionState` (suppresses out-of-order toggles).
    highest_perm_msg_id: Option<u32>,
    /// Latest outbound `msg_id` for a policy update so newer toggles cancel older retries.
    latest_outbound_policy_msg_id: Option<u32>,
    /// Latest outbound `msg_id` for a `PermissionState` so newer toggles cancel older retries.
    latest_outbound_perm_msg_id: Option<u32>,
    /// Outbound reliable `msg_id`s awaiting `PACKET_TYPE_ANNOTATION_ACK`.
    pending_acks: HashMap<u32, PendingAck>,
}

struct CommunityAnnotationTransport {
    server_id: String,
    self_uid: i64,
    ring: SharedKeyRing,
    write_tx: mpsc::Sender<Vec<u8>>,
}

static P2P_STATE: OnceLock<StdMutex<P2pAnnotationState>> = OnceLock::new();
static COMMUNITY_TRANSPORT: OnceLock<ArcSwapOption<CommunityAnnotationTransport>> = OnceLock::new();
static NEXT_P2P_MSG_ID: AtomicU32 = AtomicU32::new(1);

fn p2p_state() -> &'static StdMutex<P2pAnnotationState> {
    P2P_STATE.get_or_init(|| StdMutex::new(P2pAnnotationState::default()))
}

fn community_transport() -> &'static ArcSwapOption<CommunityAnnotationTransport> {
    COMMUNITY_TRANSPORT.get_or_init(ArcSwapOption::empty)
}

#[inline]
fn next_p2p_msg_id() -> u32 {
    loop {
        let id = NEXT_P2P_MSG_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

/// Bind or clear the cached community voice annotation transport so 30 Hz outbound
/// and inbound drawing traffic never locks global `AppState`.
pub(crate) fn set_community_transport(
    transport: Option<(String, i64, SharedKeyRing, mpsc::Sender<Vec<u8>>)>,
) {
    community_transport().store(transport.map(|(server_id, self_uid, ring, write_tx)| {
        Arc::new(CommunityAnnotationTransport {
            server_id,
            self_uid,
            ring,
            write_tx,
        })
    }));
}

/// Bind or clear the active P2P DM call's `MediaSocket::Sealed` for direct
/// peer-to-peer annotation delivery.
pub(crate) fn set_p2p_udp_transport(transport: Option<(Arc<MediaSocket>, i64, i64)>) {
    let mut st = p2p_state().lock().unwrap_or_else(|e| e.into_inner());
    st.seen_ids.clear();
    st.highest_policy_msg_id = None;
    st.highest_perm_msg_id = None;
    st.latest_outbound_policy_msg_id = None;
    st.latest_outbound_perm_msg_id = None;
    st.pending_acks.clear();
    st.transport = transport.map(|(socket, self_uid, peer_uid)| P2pTransport {
        socket,
        self_uid,
        peer_uid,
    });
}

/// Clear the active P2P UDP transport only if it still points at `socket`.
pub(crate) fn clear_p2p_udp_transport_if(socket: &Arc<MediaSocket>) {
    let mut st = p2p_state().lock().unwrap_or_else(|e| e.into_inner());
    if st
        .transport
        .as_ref()
        .is_some_and(|tr| Arc::ptr_eq(&tr.socket, socket))
    {
        st.seen_ids.clear();
        st.highest_policy_msg_id = None;
        st.highest_perm_msg_id = None;
        st.latest_outbound_policy_msg_id = None;
        st.latest_outbound_perm_msg_id = None;
        st.pending_acks.clear();
        st.transport = None;
    }
}

/// Called from the media UDP receive loop when a `PACKET_TYPE_ANNOTATION_ACK` arrives.
pub(crate) fn on_p2p_udp_ack(socket: &Arc<MediaSocket>, msg_id: u32) {
    let mut st = p2p_state().lock().unwrap_or_else(|e| e.into_inner());
    if !st
        .transport
        .as_ref()
        .is_some_and(|tr| Arc::ptr_eq(&tr.socket, socket))
    {
        return;
    }
    if let Some(pending) = st.pending_acks.remove(&msg_id) {
        let _ = pending.tx.send(());
    }
}

/// Called from the media UDP receive loop when a `PACKET_TYPE_ANNOTATION` arrives on
/// a P2P DM call's `MediaSocket::Sealed`. Returns `true` when the packet was accepted
/// (or deduplicated as a retry) for the active call socket so the caller may echo an ACK.
pub(crate) fn on_p2p_udp_annotation(
    socket: &Arc<MediaSocket>,
    from_uid: i64,
    stream_owner_uid: i64,
    msg_id: u32,
    flags: u8,
    body: Vec<u8>,
) -> bool {
    if from_uid <= 0 || body.len() > ANNOTATION_MAX_BODY {
        return false;
    }
    let reliable = (flags & ANN_FLAG_RELIABLE) != 0;
    let has_policy = (flags & ANN_FLAG_POLICY_UPDATE) != 0;
    let has_perm = !body.is_empty() && annotations::body_permission_state(&body).is_some();
    let (emit_policy, emit_body) = {
        let mut st = p2p_state().lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref tr) = st.transport else {
            return false;
        };
        if !Arc::ptr_eq(&tr.socket, socket) || tr.peer_uid != from_uid {
            return false;
        }
        // Only accept annotations targeting our own stream, the peer's stream, or 0 (DM fallback).
        if stream_owner_uid != 0
            && stream_owner_uid != tr.self_uid
            && stream_owner_uid != tr.peer_uid
        {
            return false;
        }
        if reliable && msg_id != 0 && !st.seen_ids.accept(msg_id) {
            // Duplicate retry (our prior ACK may have been lost): let caller re-ACK
            // without re-emitting duplicate events.
            return true;
        }
        let emit_policy = if has_policy {
            if msg_id == 0
                || st
                    .highest_policy_msg_id
                    .is_none_or(|prev| (msg_id.wrapping_sub(prev) as i32) > 0)
            {
                if msg_id != 0 {
                    st.highest_policy_msg_id = Some(msg_id);
                }
                true
            } else {
                false
            }
        } else {
            false
        };
        let emit_body = if body.is_empty() {
            false
        } else if has_perm && msg_id != 0 {
            if st
                .highest_perm_msg_id
                .is_none_or(|prev| (msg_id.wrapping_sub(prev) as i32) > 0)
            {
                st.highest_perm_msg_id = Some(msg_id);
                true
            } else {
                false
            }
        } else {
            true
        };
        (emit_policy, emit_body)
    };

    if emit_policy {
        events::emit_stream_annotation_policy(StreamAnnotationPolicyPayload {
            owner_uid: from_uid,
            enabled: (flags & ANN_FLAG_POLICY_ENABLED) != 0,
            friends_only: (flags & ANN_FLAG_POLICY_FRIENDS_ONLY) != 0,
        });
    }
    if emit_body {
        crate::media::clip::recorder().record_annotation(stream_owner_uid, from_uid, &body);
        events::emit_stream_annotation(StreamAnnotationPayload {
            from_uid,
            stream_owner_uid,
            body,
        });
    }
    true
}

/// Send an annotation directly over the active P2P DM call's `MediaSocket::Sealed`.
/// Returns `Some(Ok(()))` if handled on the P2P path, `Some(Err(..))` on payload error,
/// or `None` if no P2P DM call transport is currently active.
fn try_send_p2p_udp(
    stream_owner_uid: i64,
    target_uid: i64,
    body: &[u8],
    policy: Option<(bool, bool)>,
) -> Option<Result<(), CoreError>> {
    let (socket, self_uid, peer_uid) = {
        let st = p2p_state().lock().unwrap_or_else(|e| e.into_inner());
        let tr = st.transport.as_ref()?;
        (tr.socket.clone(), tr.self_uid, tr.peer_uid)
    };
    if target_uid > 0 && target_uid != peer_uid {
        return Some(Ok(()));
    }
    if self_uid <= 0 {
        return Some(Err(CoreError::other("Not signed in")));
    }
    if body.len() > ANNOTATION_MAX_BODY {
        return Some(Err(CoreError::other(
            "P2P annotation payload exceeds 1200 bytes",
        )));
    }
    let reliable = policy.is_some() || (!body.is_empty() && body_is_reliable(body));
    let mut flags = if reliable { ANN_FLAG_RELIABLE } else { 0 };
    if let Some((enabled, friends_only)) = policy {
        flags |= ANN_FLAG_POLICY_UPDATE;
        if enabled {
            flags |= ANN_FLAG_POLICY_ENABLED;
        }
        if friends_only {
            flags |= ANN_FLAG_POLICY_FRIENDS_ONLY;
        }
    }
    let stream_owner_uid = if stream_owner_uid > 0 {
        stream_owner_uid
    } else {
        self_uid
    };
    if target_uid == 0 && !body.is_empty() {
        crate::media::clip::recorder().record_annotation(stream_owner_uid, self_uid, body);
    }
    let msg_id = if reliable { next_p2p_msg_id() } else { 0 };
    let mut buf = [0u8; ANNOTATION_MAX_PACKET];
    let Some(len) =
        encode_annotation_packet(flags, msg_id, self_uid, stream_owner_uid, body, &mut buf)
    else {
        return Some(Err(CoreError::other("Failed to encode P2P annotation packet")));
    };

    if !reliable {
        let _ = socket.send(&buf[..len]);
        return Some(Ok(()));
    }

    let is_policy = policy.is_some();
    let is_perm = !body.is_empty() && annotations::body_permission_state(body).is_some();
    let has_other_body = !body.is_empty() && !is_perm;
    let (ack_tx, mut ack_rx) = oneshot::channel();
    {
        let mut st = p2p_state().lock().unwrap_or_else(|e| e.into_inner());
        if !st
            .transport
            .as_ref()
            .is_some_and(|t| Arc::ptr_eq(&t.socket, &socket))
        {
            return Some(Ok(()));
        }
        // Supersede any in-flight retry ONLY when every half (policy / permission) it
        // carried has been replaced by a newer packet AND it carries no other reliable
        // body (such as `ClearUser` piggybacked with `p2p_policy`).
        let mut candidates = [None, None];
        if is_policy {
            candidates[0] = st.latest_outbound_policy_msg_id.replace(msg_id);
        }
        if is_perm {
            candidates[1] = st.latest_outbound_perm_msg_id.replace(msg_id);
        }
        let latest_policy = st.latest_outbound_policy_msg_id;
        let latest_perm = st.latest_outbound_perm_msg_id;
        for old_id in candidates.into_iter().flatten() {
            let fully_superseded = st.pending_acks.get(&old_id).is_some_and(|p| {
                !p.has_other_body
                    && (!p.has_policy || latest_policy != Some(old_id))
                    && (!p.has_perm || latest_perm != Some(old_id))
            });
            if fully_superseded {
                if let Some(old) = st.pending_acks.remove(&old_id) {
                    let _ = old.tx.send(());
                }
            }
        }
        st.pending_acks.insert(
            msg_id,
            PendingAck {
                tx: ack_tx,
                has_policy: is_policy,
                has_perm: is_perm,
                has_other_body,
            },
        );
    }
    // Send initial attempt immediately inline to preserve strict ordering.
    let _ = socket.send(&buf[..len]);

    let retry_bytes = buf[..len].to_vec();
    crate::rt::spawn(async move {
        for _ in 0..P2P_RETRY_COUNT {
            tokio::select! {
                _ = &mut ack_rx => {
                    return;
                }
                _ = tokio::time::sleep(P2P_RETRY_INTERVAL) => {
                    let still_active = {
                        let st = p2p_state().lock().unwrap_or_else(|e| e.into_inner());
                        let keep_for_state = has_other_body
                            || (!is_policy && !is_perm)
                            || (is_policy && st.latest_outbound_policy_msg_id == Some(msg_id))
                            || (is_perm && st.latest_outbound_perm_msg_id == Some(msg_id));
                        st.transport
                            .as_ref()
                            .is_some_and(|t| Arc::ptr_eq(&t.socket, &socket))
                            && keep_for_state
                    };
                    if !still_active {
                        break;
                    }
                    let _ = socket.send(&retry_bytes);
                }
            }
        }
        let mut st = p2p_state().lock().unwrap_or_else(|e| e.into_inner());
        st.pending_acks.remove(&msg_id);
    });
    Some(Ok(()))
}

struct OutboundCommunityAnnotation {
    stream_owner_uid: i64,
    target_uid: i64,
    body: Vec<u8>,
    policy: Option<(bool, bool)>,
    reply: Option<oneshot::Sender<Result<(), CoreError>>>,
}

static COMMUNITY_OUTBOUND_TX: OnceLock<mpsc::Sender<OutboundCommunityAnnotation>> = OnceLock::new();

fn community_outbound_tx() -> &'static mpsc::Sender<OutboundCommunityAnnotation> {
    COMMUNITY_OUTBOUND_TX.get_or_init(|| {
        let (tx, mut rx) = mpsc::channel::<OutboundCommunityAnnotation>(OUTBOUND_QUEUE_CAP);
        crate::rt::spawn(async move {
            let state_arc = state::shared();
            while let Some(mut item) = rx.recv().await {
                let reply = item.reply.take();
                let res = send_community_ordered(&state_arc, item).await;
                if let Some(reply) = reply {
                    let _ = reply.send(res);
                } else if let Err(e) = res {
                    log::debug!("[annotations] community send: {e}");
                }
            }
        });
        tx
    })
}

async fn send_community_ordered(
    state_arc: &Arc<Mutex<AppState>>,
    item: OutboundCommunityAnnotation,
) -> Result<(), CoreError> {
    let seq = annotations::next_seq();
    let (policy_update, enabled, friends_only) = match item.policy {
        Some((e, f)) => (true, e, f),
        None => (false, false, false),
    };

    // Fast path: use cached lock-free community voice transport (zero global AppState lock
    // on 30 Hz drawing traffic). Falls back to AppState if unset or after a TCP reconnect.
    let cached = community_transport().load_full().filter(|tr| !tr.write_tx.is_closed());
    let (self_uid, ring, tx) = match cached {
        Some(tr) => (tr.self_uid, tr.ring.clone(), tr.write_tx.clone()),
        None => {
            let s = state_arc.lock().await;
            if s.uid <= 0 {
                return Err(CoreError::other("Not signed in"));
            }
            let Some(server_id) = &s.connected_voice_server else {
                return Err(CoreError::other("Not in a community voice channel"));
            };
            let tx = s
                .communities
                .get(server_id)
                .and_then(|c| c.connection_write_tx())
                .ok_or_else(|| CoreError::other("Not connected to voice community server"))?;
            let mls = s
                .voice_mls
                .as_ref()
                .ok_or_else(|| CoreError::other("Voice channel MLS encryption is not ready"))?;
            let ring = mls.ring.clone();
            set_community_transport(Some((server_id.clone(), s.uid, ring.clone(), tx.clone())));
            (s.uid, ring, tx)
        }
    };

    let stream_owner_uid = if item.stream_owner_uid > 0 {
        item.stream_owner_uid
    } else {
        self_uid
    };
    if item.target_uid == 0 && !item.body.is_empty() {
        crate::media::clip::recorder().record_annotation(stream_owner_uid, self_uid, &item.body);
    }
    let sealed_payload = if item.body.is_empty() {
        Vec::new()
    } else {
        let sealed = ring
            .load()
            .seal_annotation(self_uid, stream_owner_uid, item.target_uid, seq, &item.body)
            .ok_or_else(|| CoreError::other("Failed to seal MLS annotation payload"))?;
        if sealed.len() > MAX_SEALED_PAYLOAD {
            return Err(CoreError::other("Annotation payload exceeds 16384 bytes"));
        }
        sealed
    };
    let sync_request =
        stream_owner_uid != self_uid && annotations::body_is_sync_request(&item.body);
    let (block_uid, block_state) = if stream_owner_uid == self_uid && item.target_uid > 0 {
        match annotations::body_permission_state(&item.body) {
            Some(allowed) => (item.target_uid, !allowed),
            None => (0, false),
        }
    } else {
        (0, false)
    };
    let pkt = build_packet(
        packet::Type::StreamAnnotation,
        packet::Payload::StreamAnnotation(StreamAnnotation {
            from_uid: 0,
            stream_owner_uid,
            target_uid: item.target_uid,
            seq,
            sealed_payload,
            policy_update,
            enabled,
            friends_only,
            sync_request,
            block_uid,
            block_state,
        }),
        None,
    );

    tokio::time::timeout(Duration::from_secs(3), tx.send(pkt))
        .await
        .map_err(|_| CoreError::other("Timed out sending stream annotation"))?
        .map_err(|_| CoreError::other("Connection closed while sending stream annotation"))?;
    Ok(())
}

/// Non-blocking, strictly FIFO-ordered outbound dispatch for live stream annotations.
///
/// - In a P2P DM call, sends directly over `MediaSocket::Sealed` (zero Central TCP,
///   lightweight ACK + bounded retry for discrete ops).
/// - In a community voice channel, enqueues into a single bounded FIFO Tokio worker
///   (zero per-packet task spawns; preserves exact `mouse_move` -> `mouse_up` /
///   `LaserMove` -> `LaserEnd` ordering, shedding only ephemeral moves under backpressure).
pub fn enqueue_stream_annotation(
    stream_owner_uid: i64,
    target_uid: i64,
    body: Vec<u8>,
    policy: Option<(bool, bool)>,
) {
    if body.is_empty() && policy.is_none() {
        return;
    }
    if let Some((e, f)) = policy {
        annotations::set_host_policy(e, f);
    }
    // Direct P2P UDP path for DM calls.
    if let Some(res) = try_send_p2p_udp(stream_owner_uid, target_uid, &body, policy) {
        if let Err(e) = res {
            log::debug!("[annotations] p2p udp send: {e}");
        }
        return;
    }

    // Community voice channel ordered FIFO TCP path.
    let reliable = policy.is_some() || (!body.is_empty() && body_is_reliable(&body));
    let tx = community_outbound_tx();
    // Under backpressure, drop only ephemeral laser/in-progress moves so discrete
    // state ops (`finished: true`, `LaserEnd`, `TextNote`, `ClearAll`) never drop.
    if !reliable && (OUTBOUND_QUEUE_CAP - tx.capacity()) >= EPHEMERAL_SHED_THRESHOLD {
        return;
    }
    let _ = tx.try_send(OutboundCommunityAnnotation {
        stream_owner_uid,
        target_uid,
        body,
        policy,
        reply: None,
    });
}

/// Async compatibility wrapper around [`enqueue_stream_annotation`] that awaits
/// the ordered FIFO worker's send result.
pub async fn send_stream_annotation(
    stream_owner_uid: i64,
    target_uid: i64,
    body: Vec<u8>,
    policy: Option<(bool, bool)>,
) -> Result<(), CoreError> {
    if body.is_empty() && policy.is_none() {
        return Ok(());
    }
    if let Some((e, f)) = policy {
        annotations::set_host_policy(e, f);
    }
    if let Some(res) = try_send_p2p_udp(stream_owner_uid, target_uid, &body, policy) {
        return res;
    }
    let reliable = policy.is_some() || (!body.is_empty() && body_is_reliable(&body));
    let tx = community_outbound_tx();
    if !reliable && (OUTBOUND_QUEUE_CAP - tx.capacity()) >= EPHEMERAL_SHED_THRESHOLD {
        return Ok(());
    }
    let (reply_tx, reply_rx) = oneshot::channel();
    tx.try_send(OutboundCommunityAnnotation {
        stream_owner_uid,
        target_uid,
        body,
        policy,
        reply: Some(reply_tx),
    })
    .map_err(|_| CoreError::other("Stream annotation outbound queue full"))?;
    reply_rx
        .await
        .map_err(|_| CoreError::other("Stream annotation worker stopped"))?
}

/// Open and emit an inbound community `STREAM_ANNOTATION` packet.
pub(crate) async fn handle_inbound_community(
    state: &Arc<Mutex<AppState>>,
    server_id: &str,
    msg: StreamAnnotation,
) {
    if msg.from_uid <= 0 || msg.sealed_payload.is_empty() || msg.sealed_payload.len() > MAX_SEALED_PAYLOAD {
        return;
    }
    // Lock-free fast path via cached community voice transport (zero global AppState lock
    // on 30 Hz inbound drawing traffic); also rejects self-reflected packets.
    let ring = if let Some(tr) = community_transport().load_full() {
        if tr.self_uid <= 0
            || tr.server_id != server_id
            || msg.from_uid == tr.self_uid
            || (msg.target_uid != 0 && msg.target_uid != tr.self_uid)
        {
            return;
        }
        tr.ring.clone()
    } else {
        let s = state.lock().await;
        if s.uid <= 0
            || msg.from_uid == s.uid
            || s.connected_voice_server.as_deref() != Some(server_id)
        {
            return;
        }
        if msg.target_uid != 0 && msg.target_uid != s.uid {
            return;
        }
        let Some(ring) = s.voice_mls.as_ref().map(|g| g.ring.clone()) else {
            return;
        };
        ring
    };
    let sender_id = msg.from_uid.to_string();
    let Some(body) = ring.load().open_annotation(
        &sender_id,
        msg.from_uid,
        msg.stream_owner_uid,
        msg.target_uid,
        msg.seq,
        &msg.sealed_payload,
    ) else {
        return;
    };
    if msg.target_uid == 0 {
        crate::media::clip::recorder().record_annotation(msg.stream_owner_uid, msg.from_uid, &body);
    }
    events::emit_stream_annotation(StreamAnnotationPayload {
        from_uid: msg.from_uid,
        stream_owner_uid: msg.stream_owner_uid,
        body,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotations::{AnnotationMsg, StrokeKind};
    use crate::media::media_socket::SocketKeys;
    use crate::media::packet::{encode_annotation_ack, parse_annotation_ack, AnnotationPacketView};
    use std::net::UdpSocket;

    #[test]
    fn p2p_udp_annotation_packet_roundtrip_and_ack() {
        let msg = AnnotationMsg::TextNote {
            id: 7,
            pinned: true,
            color: 2,
            u: 0.4,
            v: 0.6,
            text: "look here".into(),
        };
        let body = msg.encode();
        assert!(body_is_reliable(&body));
        assert!(!body_is_reliable(&AnnotationMsg::LaserMove { u: 0.1, v: 0.2, color: 0 }.encode()));
        assert!(!body_is_reliable(
            &AnnotationMsg::StrokeUpdate {
                id: 1,
                kind: StrokeKind::Pen,
                pinned: false,
                finished: false,
                color: 1,
                points: vec![(0.1, 0.1), (0.2, 0.2)],
            }
            .encode()
        ));
        assert!(body_is_reliable(
            &AnnotationMsg::StrokeUpdate {
                id: 1,
                kind: StrokeKind::Pen,
                pinned: false,
                finished: true,
                color: 1,
                points: vec![(0.1, 0.1), (0.2, 0.2)],
            }
            .encode()
        ));

        let mut wire = [0u8; ANNOTATION_MAX_PACKET];
        let flags = ANN_FLAG_RELIABLE | ANN_FLAG_POLICY_UPDATE | ANN_FLAG_POLICY_ENABLED;
        let n = encode_annotation_packet(flags, 99, 10, 20, &body, &mut wire).unwrap();
        let view = AnnotationPacketView::parse(&wire[..n]).unwrap();
        assert_eq!(view.flags, flags);
        assert_eq!(view.msg_id, 99);
        assert_eq!(view.from_uid, 10);
        assert_eq!(view.stream_owner_uid, 20);
        assert_eq!(view.body, body.as_slice());

        let ack = encode_annotation_ack(99);
        assert_eq!(parse_annotation_ack(&ack), Some(99));
    }

    #[test]
    fn p2p_udp_sealed_socket_carries_annotation_without_central() {
        let ka = SocketKeys { tx_key: [0x51; 32], rx_key: [0x62; 32], tx_salt: [5; 4], rx_salt: [6; 4] };
        let kb = SocketKeys { tx_key: [0x62; 32], rx_key: [0x51; 32], tx_salt: [6; 4], rx_salt: [5; 4] };
        let a = Arc::new(MediaSocket::sealed(UdpSocket::bind("127.0.0.1:0").unwrap(), ka, "10"));
        let b = Arc::new(MediaSocket::sealed(UdpSocket::bind("127.0.0.1:0").unwrap(), kb, "20"));
        let a_addr = a.local_addr().unwrap();
        let b_addr = b.local_addr().unwrap();
        a.set_peer(b_addr);
        b.set_peer(a_addr);

        let body = AnnotationMsg::LaserMove { u: 0.5, v: 0.5, color: 3 }.encode();
        let mut wire = [0u8; ANNOTATION_MAX_PACKET];
        let n = encode_annotation_packet(0, 0, 10, 20, &body, &mut wire).unwrap();
        a.send(&wire[..n]).unwrap();

        let mut rx_buf = [0u8; 2048];
        let got = b.recv(&mut rx_buf).unwrap();
        let view = AnnotationPacketView::parse(&rx_buf[..got]).unwrap();
        assert_eq!(view.from_uid, 10);
        assert_eq!(view.stream_owner_uid, 20);
        match AnnotationMsg::decode(view.body).unwrap() {
            AnnotationMsg::LaserMove { u, v, color } => {
                assert!((u - 0.5).abs() < 1e-4 && (v - 0.5).abs() < 1e-4 && color == 3);
            }
            other => panic!("unexpected decoded msg: {other:?}"),
        }
    }
}
