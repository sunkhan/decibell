//! Central's link: the "Connection lost. Reconnecting…" banner
//! (`hooks/useCentralConnectionStatus.ts`). The community half of the same two events
//! is in `servers.rs`.

use decibell_core::events::{ConnectFailedPayload, ConnectionEventPayload};
use gpui::App;

use crate::Model;
use crate::actions;
use crate::stores::connections::{CentralStatus, ConnectTrouble};

pub fn lost(model: &Model, p: &ConnectionEventPayload, cx: &mut App) {
    if p.server_type == "central" {
        model.connections.update(cx, |c, cx| c.set_central(CentralStatus::Reconnecting, cx));
    }
}

pub fn restored(model: &Model, p: &ConnectionEventPayload, cx: &mut App) {
    if p.server_type == "central" {
        model.connections.update(cx, |c, cx| {
            c.set_central(CentralStatus::Connected, cx);
            c.set_central_trouble(None, cx);
        });
    }
}

/// Central's reconnect failed. A certificate that no longer matches its pin stopped it
/// (A-5: it used to retry behind the banner for ever): the banner says so and the
/// re-trust prompt opens, as at the sign-in page; trusting reconnects, declining leaves
/// the banner with a way back to the prompt. Any other failure keeps the banner as it is
/// (the core tries again).
pub fn connect_failed(model: &Model, p: &ConnectFailedPayload, cx: &mut App) {
    if p.server_type != "central" {
        return;
    }
    let trouble = ConnectTrouble::new(&p.message);
    let Some(cert) = trouble.cert.clone() else { return };
    log::warn!("[connections] central's certificate changed: {}", p.message);
    model.connections.update(cx, |c, cx| c.set_central_trouble(Some(trouble), cx));
    actions::auth::offer_central_retrust(cert, cx);
}
