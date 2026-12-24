//! Command API and inbound handlers for E2EE live stream annotations
//! (`STREAM_ANNOTATION` in community voice channels, `CallSignal::ANNOTATION`
//! in P2P DM calls).

use std::sync::Arc;
use tokio::sync::Mutex;

use crate::annotations::{self, MAX_SEALED_PAYLOAD};
use crate::api::CoreError;
use crate::events::{self, StreamAnnotationPayload, StreamAnnotationPolicyPayload};
use crate::net::connection::build_packet;
use crate::net::proto::{call_signal, packet, CallSignal, StreamAnnotation};
use crate::state::{self, AppState};

/// Seal and transmit an E2EE stream annotation payload (and/or live policy
/// update) to the active stream's participants (community voice channel or
/// P2P DM call).
///
/// - `stream_owner_uid`: whose stream this annotation targets.
/// - `target_uid`: `0` to broadcast to all stream participants, or `> 0` for
///   a streamer→watcher unicast (e.g. private block/unblock notice).
/// - `body`: plaintext bytes from `crate::annotations::AnnotationMsg::encode`
///   (may be empty ONLY when `policy` is `Some`).
/// - `policy`: `Some((enabled, friends_only))` when the streamer updates their
///   live annotation policy mid-stream.
pub async fn send_stream_annotation(
    stream_owner_uid: i64,
    target_uid: i64,
    body: Vec<u8>,
    policy: Option<(bool, bool)>,
) -> Result<(), CoreError> {
    if body.is_empty() && policy.is_none() {
        return Ok(());
    }
    let seq = annotations::next_seq();
    let (policy_update, enabled, friends_only) = match policy {
        Some((e, f)) => {
            annotations::set_host_policy(e, f);
            (true, e, f)
        }
        None => (false, false, false),
    };
    let state_arc = state::shared();

    crate::rt::run(async move {
        let (tx, pkt) = {
            let s = state_arc.lock().await;
            if s.uid <= 0 {
                return Err(CoreError::other("Not signed in"));
            }

            if let Some(ac) = &s.active_call {
                let tx = s
                    .central
                    .as_ref()
                    .and_then(|c| c.connection_write_tx())
                    .ok_or_else(|| CoreError::other("Not connected to central server"))?;
                let sealed_payload = if body.is_empty() {
                    Vec::new()
                } else {
                    let crypto = ac
                        .plugin_data_crypto
                        .as_ref()
                        .ok_or_else(|| CoreError::other("DM call encryption is not ready"))?;
                    let sealed = crypto
                        .seal_annotation(s.uid, stream_owner_uid, ac.peer_uid, seq, &body)
                        .ok_or_else(|| CoreError::other("Failed to seal DM annotation payload"))?;
                    if sealed.len() > MAX_SEALED_PAYLOAD {
                        return Err(CoreError::other("Annotation payload exceeds 16384 bytes"));
                    }
                    sealed
                };
                let pkt = build_packet(
                    packet::Type::CallSignal,
                    packet::Payload::CallSignal(CallSignal {
                        kind: call_signal::Kind::Annotation as i32,
                        call_id: ac.call_id.clone(),
                        from: String::new(),
                        to: ac.peer.clone(),
                        pub_key: Vec::new(),
                        candidates: Vec::new(),
                        stream: None,
                        timestamp: 0,
                        pub_key_sig: Vec::new(),
                        key_id: 0,
                        from_uid: 0,
                        to_uid: ac.peer_uid,
                        takeover: None,
                        plugin_data: None,
                        annotation: Some(StreamAnnotation {
                            from_uid: 0,
                            stream_owner_uid,
                            target_uid: ac.peer_uid,
                            seq,
                            sealed_payload,
                            policy_update,
                            enabled,
                            friends_only,
                        }),
                    }),
                    s.token.as_deref(),
                );
                (tx, pkt)
            } else if let Some(server_id) = &s.connected_voice_server {
                let tx = s
                    .communities
                    .get(server_id)
                    .and_then(|c| c.connection_write_tx())
                    .ok_or_else(|| CoreError::other("Not connected to voice community server"))?;
                let sealed_payload = if body.is_empty() {
                    Vec::new()
                } else {
                    let mls = s
                        .voice_mls
                        .as_ref()
                        .ok_or_else(|| {
                            CoreError::other("Voice channel MLS encryption is not ready")
                        })?;
                    let sealed = mls
                        .ring
                        .load()
                        .seal_annotation(s.uid, stream_owner_uid, target_uid, seq, &body)
                        .ok_or_else(|| CoreError::other("Failed to seal MLS annotation payload"))?;
                    if sealed.len() > MAX_SEALED_PAYLOAD {
                        return Err(CoreError::other("Annotation payload exceeds 16384 bytes"));
                    }
                    sealed
                };
                let pkt = build_packet(
                    packet::Type::StreamAnnotation,
                    packet::Payload::StreamAnnotation(StreamAnnotation {
                        from_uid: 0,
                        stream_owner_uid,
                        target_uid,
                        seq,
                        sealed_payload,
                        policy_update,
                        enabled,
                        friends_only,
                    }),
                    None,
                );
                (tx, pkt)
            } else {
                return Err(CoreError::other(
                    "Not in a voice channel or active DM call",
                ));
            }
        };

        tokio::time::timeout(std::time::Duration::from_secs(3), tx.send(pkt))
            .await
            .map_err(|_| CoreError::other("Timed out sending stream annotation"))?
            .map_err(|_| CoreError::other("Connection closed while sending stream annotation"))?;
        Ok(())
    })
    .await
}

/// Open and emit an inbound community `STREAM_ANNOTATION` packet.
pub(crate) async fn handle_inbound_community(state: &Arc<Mutex<AppState>>, msg: StreamAnnotation) {
    if msg.from_uid <= 0 || msg.sealed_payload.len() > MAX_SEALED_PAYLOAD {
        return;
    }
    if msg.sealed_payload.is_empty() {
        return;
    }
    let ring = {
        let s = state.lock().await;
        s.voice_mls.as_ref().map(|g| g.ring.clone())
    };
    let Some(ring) = ring else {
        return;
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
    events::emit_stream_annotation(StreamAnnotationPayload {
        from_uid: msg.from_uid,
        stream_owner_uid: msg.stream_owner_uid,
        body,
    });
}

/// Open and emit an inbound DM call `CallSignal::ANNOTATION` packet.
pub(crate) async fn handle_inbound_call(
    state: &Arc<Mutex<AppState>>,
    call_id: &str,
    from_uid: i64,
    msg: StreamAnnotation,
) {
    if from_uid <= 0 || msg.sealed_payload.len() > MAX_SEALED_PAYLOAD {
        return;
    }
    let (crypto, my_uid) = {
        let s = state.lock().await;
        let matches = s
            .active_call
            .as_ref()
            .filter(|ac| ac.call_id == call_id && ac.peer_uid == from_uid);
        let crypto = matches.and_then(|ac| ac.plugin_data_crypto.clone());
        (crypto, s.uid)
    };
    if msg.policy_update {
        events::emit_stream_annotation_policy(StreamAnnotationPolicyPayload {
            owner_uid: from_uid,
            enabled: msg.enabled,
            friends_only: msg.friends_only,
        });
    }
    if msg.sealed_payload.is_empty() {
        return;
    }
    let Some(crypto) = crypto else {
        return;
    };
    let Some(body) = crypto.open_annotation(
        from_uid,
        msg.stream_owner_uid,
        my_uid,
        msg.seq,
        &msg.sealed_payload,
    ) else {
        return;
    };
    events::emit_stream_annotation(StreamAnnotationPayload {
        from_uid,
        stream_owner_uid: msg.stream_owner_uid,
        body,
    });
}
