//! Command API and inbound handlers for generic E2EE `StreamPluginData` sideband.

use std::sync::Arc;
use tokio::sync::Mutex;

use crate::api::CoreError;
use crate::events::{self, StreamPluginDataPayload};
use crate::net::connection::build_packet;
use crate::net::proto::{call_signal, packet, CallSignal, StreamPluginData};
use crate::plugin_sideband::{self, MAX_SEALED_PAYLOAD};
use crate::state::{self, AppState};

/// Seal and transmit an opaque plugin payload to current watchers of the local
/// user's active stream (community voice channel or P2P DM call).
///
/// When `is_snapshot` is true, the body is cached so late-joining watchers
/// receive it automatically after a short debounce.
pub async fn send_stream_plugin_data(
    plugin_id: String,
    body: Vec<u8>,
    is_snapshot: bool,
) -> Result<(), CoreError> {
    let inner = plugin_sideband::encode_inner(&plugin_id, &body).map_err(CoreError::other)?;
    let seq = plugin_sideband::next_seq();
    let state_arc = state::shared();

    crate::rt::run(async move {
        let (tx, pkt) = {
            let s = state_arc.lock().await;
            if s.uid <= 0 || s.video_engine.is_none() {
                return Err(CoreError::other(
                    "Not actively streaming with encryption ready",
                ));
            }

            if let Some(ac) = &s.active_call {
                let crypto = ac
                    .plugin_data_crypto
                    .as_ref()
                    .ok_or_else(|| CoreError::other("DM call encryption is not ready"))?;
                let tx = s
                    .central
                    .as_ref()
                    .and_then(|c| c.connection_write_tx())
                    .ok_or_else(|| CoreError::other("Not connected to central server"))?;
                let sealed_payload = crypto
                    .seal(s.uid, seq, &inner)
                    .ok_or_else(|| CoreError::other("Failed to seal DM plugin sideband payload"))?;
                if sealed_payload.len() > MAX_SEALED_PAYLOAD {
                    return Err(CoreError::other(
                        "Sealed plugin payload exceeds 16384 bytes",
                    ));
                }
                let pkt = build_packet(
                    packet::Type::CallSignal,
                    packet::Payload::CallSignal(CallSignal {
                        kind: call_signal::Kind::PluginData as i32,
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
                        plugin_data: Some(StreamPluginData {
                            from_uid: 0, // server-stamped
                            stream_id: ac.call_id.clone(),
                            seq,
                            is_snapshot,
                            sealed_payload,
                        }),
                        annotation: None,
                    }),
                    s.token.as_deref(),
                );
                (tx, pkt)
            } else if let Some(server_id) = &s.connected_voice_server {
                let mls = s
                    .voice_mls
                    .as_ref()
                    .ok_or_else(|| CoreError::other("Voice channel MLS encryption is not ready"))?;
                let tx = s
                    .communities
                    .get(server_id)
                    .and_then(|c| c.connection_write_tx())
                    .ok_or_else(|| CoreError::other("Not connected to voice community server"))?;
                let sealed_payload = mls
                    .ring
                    .load()
                    .seal_plugin_data(s.uid, seq, &inner)
                    .ok_or_else(|| {
                        CoreError::other("Failed to seal MLS plugin sideband payload")
                    })?;
                if sealed_payload.len() > MAX_SEALED_PAYLOAD {
                    return Err(CoreError::other(
                        "Sealed plugin payload exceeds 16384 bytes",
                    ));
                }
                let pkt = build_packet(
                    packet::Type::StreamPluginData,
                    packet::Payload::StreamPluginData(StreamPluginData {
                        from_uid: 0, // server-stamped
                        stream_id: format!("{}_screen", s.uid),
                        seq,
                        is_snapshot,
                        sealed_payload,
                    }),
                    None,
                );
                (tx, pkt)
            } else {
                return Err(CoreError::other(
                    "Not actively streaming with encryption ready",
                ));
            }
        };

        tokio::time::timeout(std::time::Duration::from_secs(3), tx.send(pkt))
            .await
            .map_err(|_| CoreError::other("Timed out sending plugin sideband payload"))?
            .map_err(|_| {
                CoreError::other("Connection closed while sending plugin sideband payload")
            })?;
        Ok(())
    })
    .await?;

    if is_snapshot {
        plugin_sideband::record_snapshot(plugin_id, body);
    }
    Ok(())
}

/// Open and emit an inbound community `STREAM_PLUGIN_DATA` packet.
pub(crate) async fn handle_inbound_community(state: &Arc<Mutex<AppState>>, msg: StreamPluginData) {
    if msg.from_uid <= 0
        || msg.sealed_payload.is_empty()
        || msg.sealed_payload.len() > MAX_SEALED_PAYLOAD
    {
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
    let Some(plaintext) = ring
        .load()
        .open_plugin_data(&sender_id, msg.from_uid, msg.seq, &msg.sealed_payload)
    else {
        return;
    };
    let Some((plugin_id, body)) = plugin_sideband::decode_inner(&plaintext) else {
        return;
    };
    events::emit_stream_plugin_data(StreamPluginDataPayload {
        from_uid: msg.from_uid,
        stream_id: msg.stream_id,
        plugin_id,
        seq: msg.seq,
        is_snapshot: msg.is_snapshot,
        body,
    });
}

/// Open and emit an inbound DM call `CallSignal::PLUGIN_DATA` packet.
pub(crate) async fn handle_inbound_call(
    state: &Arc<Mutex<AppState>>,
    call_id: &str,
    from_uid: i64,
    msg: StreamPluginData,
) {
    if from_uid <= 0
        || msg.sealed_payload.is_empty()
        || msg.sealed_payload.len() > MAX_SEALED_PAYLOAD
    {
        return;
    }
    let crypto = {
        let s = state.lock().await;
        s.active_call
            .as_ref()
            .filter(|ac| ac.call_id == call_id && ac.peer_uid == from_uid)
            .and_then(|ac| ac.plugin_data_crypto.clone())
    };
    let Some(crypto) = crypto else {
        return;
    };
    let Some(plaintext) = crypto.open(from_uid, msg.seq, &msg.sealed_payload) else {
        return;
    };
    let Some((plugin_id, body)) = plugin_sideband::decode_inner(&plaintext) else {
        return;
    };
    events::emit_stream_plugin_data(StreamPluginDataPayload {
        from_uid,
        stream_id: msg.stream_id,
        plugin_id,
        seq: msg.seq,
        is_snapshot: msg.is_snapshot,
        body,
    });
}
