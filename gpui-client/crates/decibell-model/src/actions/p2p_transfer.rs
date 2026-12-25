//! Actions for Direct P2P unlimited file transfers.

use std::path::PathBuf;

use decibell_core::api::p2p_transfer::{self as core_p2p, P2pAcceptArgs, P2pSendArgs};
use gpui::{App, SharedString};

use crate::call::{call, call_or_toast};
use crate::live::transfers::{P2pTransferDirection, TransfersTab};
use crate::{Model, Uid};

fn model(cx: &App) -> Option<Model> {
    cx.try_global::<Model>().cloned()
}

/// Configured download folder (Settings → Network → Downloads), falling back to OS Downloads.
pub fn download_dir(cx: &App) -> PathBuf {
    if let Some(m) = model(cx) {
        let dir = m.settings.read(cx).get().download_dir.clone();
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    crate::actions::transfers::os_downloads_dir()
}

/// Initiate a direct P2P file/folder transfer to `peer_uid`.
pub fn send_files(peer_uid: Uid, peer_name: SharedString, paths: Vec<PathBuf>, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    if paths.is_empty() {
        return;
    }
    let name = m.name_of(peer_uid, &peer_name, cx).to_string();
    call(
        cx,
        core_p2p::send(P2pSendArgs { peer_uid, peer_name: name, paths }),
        move |result, cx| match result {
            Ok(_) => {
                // When already viewing the peer's DM, the live transfer card appears inline in
                // the conversation — only pop open the Transfers panel when sending from outside.
                if m.dm.list.read(cx).displayed() != Some(peer_uid) {
                    m.live.transfers.update(cx, |t, cx| t.open_panel(Some(TransfersTab::Uploads), cx));
                }
            }
            Err(e) => {
                m.toasts.update(cx, |t, cx| {
                    t.error("Couldn't start P2P transfer", Some(e.text), cx);
                });
            }
        },
    );
}

/// Accept an incoming P2P offer. `chosen_path` is `Some` for single-file "Save as…", else auto-saves into `download_dir`.
pub fn accept(transfer_id: String, chosen_path: Option<PathBuf>, cx: &mut App) {
    let dest_dir = download_dir(cx);
    call_or_toast(
        cx,
        "Couldn't accept transfer",
        core_p2p::accept(P2pAcceptArgs { transfer_id, dest_dir, chosen_path }),
    );
}

/// Accept an incoming P2P folder offer into a user-chosen parent directory, letting core
/// deduplicate against existing disk folders and active/resumable `reserved_dests`.
pub fn accept_in_dir(transfer_id: String, dest_dir: PathBuf, cx: &mut App) {
    call_or_toast(
        cx,
        "Couldn't accept transfer",
        core_p2p::accept(P2pAcceptArgs { transfer_id, dest_dir, chosen_path: None }),
    );
}

pub fn decline(transfer_id: String, cx: &mut App) {
    call(cx, core_p2p::decline(transfer_id), |_, _| {});
}

pub fn pause(transfer_id: String, cx: &mut App) {
    call(cx, core_p2p::pause(transfer_id), |_, _| {});
}

pub fn resume(transfer_id: String, cx: &mut App) {
    call_or_toast(cx, "Couldn't resume transfer", core_p2p::resume(transfer_id));
}

pub fn cancel(transfer_id: String, cx: &mut App) {
    call(cx, core_p2p::cancel(transfer_id), |_, _| {});
}

pub fn remove(transfer_id: String, cx: &mut App) {
    if let Some(m) = model(cx) {
        let peer_uid = m
            .live
            .transfers
            .read(cx)
            .p2p()
            .iter()
            .find(|x| x.transfer_id == transfer_id)
            .map(|x| x.peer_uid);
        m.live.transfers.update(cx, |t, cx| t.remove_p2p(&transfer_id, cx));
        if let Some(peer) = peer_uid
            && let Some(slice) = m.dm.list.read(cx).slice(peer).cloned()
        {
            slice.update(cx, |s, cx| s.remove_p2p_transfer(&transfer_id, cx));
        }
    }
    call(cx, core_p2p::remove(transfer_id), |_, _| {});
}

pub fn clear_finished(direction: P2pTransferDirection, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    let ids: Vec<String> = m
        .live
        .transfers
        .read(cx)
        .p2p()
        .iter()
        .filter(|p| p.direction == direction && p.state.is_terminal() && !p.resumable)
        .map(|p| p.transfer_id.clone())
        .collect();
    for id in ids {
        remove(id, cx);
    }
}

pub fn set_speed_limits(upload_bps: u64, download_bps: u64, cx: &mut App) {
    call(cx, core_p2p::set_speed_limits(upload_bps, download_bps), |_, _| {});
}

pub fn request_privacy_settings(cx: &mut App) {
    call(cx, core_p2p::request_settings(), |_, _| {});
}

pub fn set_privacy_enabled(enabled: bool, cx: &mut App) {
    if let Some(m) = model(cx) {
        m.live.transfers.update(cx, |t, cx| {
            let mut next = t.p2p_privacy().clone();
            next.enabled = enabled;
            next.last_error = None;
            t.set_p2p_privacy(
                decibell_core::p2p_transfer::P2pTransferSettingsPayload {
                    enabled: next.enabled,
                    policy: next.policy,
                    whitelist: next.whitelist,
                    error: None,
                },
                cx,
            );
        });
    }
    call_or_toast(cx, "Couldn't update P2P transfer setting", core_p2p::set_enabled(enabled));
}

pub fn set_privacy_policy(policy: crate::live::transfers::P2pTransferPolicy, cx: &mut App) {
    if let Some(m) = model(cx) {
        m.live.transfers.update(cx, |t, cx| {
            let mut next = t.p2p_privacy().clone();
            next.policy = policy;
            next.last_error = None;
            t.set_p2p_privacy(
                decibell_core::p2p_transfer::P2pTransferSettingsPayload {
                    enabled: next.enabled,
                    policy: next.policy,
                    whitelist: next.whitelist,
                    error: None,
                },
                cx,
            );
        });
    }
    call_or_toast(cx, "Couldn't update P2P transfer policy", core_p2p::set_policy(policy));
}

pub fn add_whitelist_user(username: String, cx: &mut App) {
    let trimmed = username.trim().to_string();
    if trimmed.is_empty() {
        return;
    }
    if let Some(m) = model(cx) {
        m.live.transfers.update(cx, |t, cx| t.clear_p2p_privacy_error(cx));
    }
    call_or_toast(cx, "Couldn't add user to whitelist", core_p2p::add_whitelist(0, trimmed));
}

pub fn remove_whitelist_user(uid: Uid, cx: &mut App) {
    call_or_toast(cx, "Couldn't remove user from whitelist", core_p2p::remove_whitelist(uid));
}
