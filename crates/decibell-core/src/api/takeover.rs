//! Command API for remote game takeover (host + viewer).
//!
//! All state transitions happen synchronously in `crate::remote_input` and
//! push a fresh `TakeoverSnapshot` through `CoreEvent::TakeoverStateChanged`.
//! Outbound TCP signals (`TAKEOVER_SIGNAL` in community voice channels,
//! `CallSignal::TAKEOVER` in P2P DM calls) are dispatched asynchronously over
//! the core tokio runtime via the outbox installed in `api::lifecycle::init`.

use std::sync::Arc;

use crate::api::CoreError;
use crate::net::connection::build_packet;
use crate::net::proto::{call_signal, packet, takeover_signal, CallSignal, TakeoverSignal};
use crate::remote_input::{
    self, HostSupport, InboundSignal, OutboundSignal, SignalKind, TakeoverSnapshot,
};
use crate::state;

pub fn signal_kind_to_proto(kind: SignalKind) -> i32 {
    match kind {
        SignalKind::Request => takeover_signal::Kind::Request as i32,
        SignalKind::CancelRequest => takeover_signal::Kind::CancelRequest as i32,
        SignalKind::Grant => takeover_signal::Kind::Grant as i32,
        SignalKind::Deny => takeover_signal::Kind::Deny as i32,
        SignalKind::Revoke => takeover_signal::Kind::Revoke as i32,
        SignalKind::Release => takeover_signal::Kind::Release as i32,
        SignalKind::StateSync => takeover_signal::Kind::StateSync as i32,
        SignalKind::EnabledChanged => takeover_signal::Kind::EnabledChanged as i32,
    }
}

pub fn signal_kind_from_proto(raw: i32) -> Option<SignalKind> {
    match takeover_signal::Kind::try_from(raw).ok()? {
        takeover_signal::Kind::Request => Some(SignalKind::Request),
        takeover_signal::Kind::CancelRequest => Some(SignalKind::CancelRequest),
        takeover_signal::Kind::Grant => Some(SignalKind::Grant),
        takeover_signal::Kind::Deny => Some(SignalKind::Deny),
        takeover_signal::Kind::Revoke => Some(SignalKind::Revoke),
        takeover_signal::Kind::Release => Some(SignalKind::Release),
        takeover_signal::Kind::StateSync => Some(SignalKind::StateSync),
        takeover_signal::Kind::EnabledChanged => Some(SignalKind::EnabledChanged),
    }
}

pub(crate) fn from_proto(sig: &TakeoverSignal) -> Option<InboundSignal> {
    Some(InboundSignal {
        kind: signal_kind_from_proto(sig.kind)?,
        from_uid: sig.from_uid,
        session_id: sig.session_id,
        caps: sig.caps,
        gamepad_slot: sig.gamepad_slot.min(u8::MAX as u32) as u8,
        paused: sig.paused,
        reason: sig.reason.clone(),
        enabled: sig.enabled,
        friends_only: sig.friends_only,
    })
}

/// Install the TCP signaling outbox (called once from `api::lifecycle::init`).
pub(crate) fn install_signal_outbox() {
    remote_input::install_outbox(Arc::new(|sig: OutboundSignal| {
        crate::rt::spawn(async move {
            send_signal_async(sig).await;
        });
    }));
}

async fn send_signal_async(sig: OutboundSignal) {
    let proto_sig = TakeoverSignal {
        kind: signal_kind_to_proto(sig.kind),
        from_uid: 0, // server-stamped
        target_uid: sig.target_uid,
        session_id: sig.session_id,
        caps: sig.caps,
        gamepad_slot: sig.gamepad_slot as u32,
        paused: sig.paused,
        reason: sig.reason,
        enabled: sig.enabled,
        friends_only: sig.friends_only,
    };

    let state_arc = state::shared();
    let send = {
        let s = state_arc.lock().await;
        if let Some(ac) = &s.active_call {
            // P2P DM call: route through central CALL_SIGNAL(TAKEOVER).
            s.central
                .as_ref()
                .and_then(|c| c.connection_write_tx())
                .map(|tx| {
                    let pkt = build_packet(
                        packet::Type::CallSignal,
                        packet::Payload::CallSignal(CallSignal {
                            kind: call_signal::Kind::Takeover as i32,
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
                            takeover: Some(proto_sig),
                            plugin_data: None,
                            annotation: None,
                        }),
                        s.token.as_deref(),
                    );
                    (tx, pkt)
                })
        } else if let Some(server_id) = &s.connected_voice_server {
            // Community voice channel: route through community TAKEOVER_SIGNAL.
            s.communities
                .get(server_id)
                .and_then(|c| c.connection_write_tx())
                .map(|tx| {
                    let pkt = build_packet(
                        packet::Type::TakeoverSignal,
                        packet::Payload::TakeoverSignal(proto_sig),
                        None,
                    );
                    (tx, pkt)
                })
        } else {
            None
        }
    };

    if let Some((tx, pkt)) = send {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), tx.send(pkt)).await;
    }
}

// ── Public client API ────────────────────────────────────────────────

pub fn host_support() -> HostSupport {
    remote_input::host_support()
}

pub fn snapshot() -> TakeoverSnapshot {
    remote_input::snapshot()
}

pub fn reprobe_gamepad_backend() -> TakeoverSnapshot {
    remote_input::reprobe_gamepad_backend()
}

pub fn set_host_enabled(enabled: bool) -> Result<TakeoverSnapshot, CoreError> {
    remote_input::set_host_enabled(enabled).map_err(CoreError::other)
}

pub fn set_host_friends_only(friends_only: bool) -> TakeoverSnapshot {
    remote_input::set_host_friends_only(friends_only)
}

pub fn host_grant(viewer_uid: i64, caps: u32) -> Result<TakeoverSnapshot, CoreError> {
    remote_input::host_grant(viewer_uid, caps).map_err(CoreError::other)
}

pub fn host_deny(viewer_uid: i64) -> TakeoverSnapshot {
    remote_input::host_deny(viewer_uid)
}

pub fn host_revoke(viewer_uid: i64) -> TakeoverSnapshot {
    remote_input::host_revoke(viewer_uid)
}

pub fn host_revoke_all() -> TakeoverSnapshot {
    remote_input::host_revoke_all("user_revoked")
}

pub fn viewer_request(host_uid: i64, caps: u32) -> TakeoverSnapshot {
    remote_input::viewer_request(host_uid, caps)
}

pub fn viewer_release() -> TakeoverSnapshot {
    remote_input::viewer_release()
}

pub fn viewer_set_engaged(engaged: bool) -> TakeoverSnapshot {
    remote_input::viewer_set_engaged(engaged)
}

pub fn viewer_set_relative_mouse(relative: bool) -> TakeoverSnapshot {
    remote_input::viewer_set_relative_mouse(relative)
}

pub fn viewer_set_confine_cursor(confine: bool) -> TakeoverSnapshot {
    remote_input::viewer_set_confine_cursor(confine)
}

pub fn viewer_push_mouse_rel(dx: i16, dy: i16) {
    remote_input::viewer_push_mouse_rel(dx, dy);
}

pub fn viewer_push_key(dom_code: &str, pressed: bool) {
    remote_input::viewer_push_key(dom_code, pressed);
}

pub fn viewer_push_mouse_abs(nx: f32, ny: f32) {
    remote_input::viewer_push_mouse_abs(nx, ny);
}

pub fn viewer_push_mouse_button(button_mask: u8, pressed: bool) {
    remote_input::viewer_push_mouse_button(button_mask, pressed);
}

pub fn viewer_clear_mouse_buttons() {
    remote_input::viewer_clear_mouse_buttons();
}

pub fn viewer_push_wheel(dx: i16, dy: i16) {
    remote_input::viewer_push_wheel(dx, dy);
}
