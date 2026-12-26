//! DMs out of the unified `message_received` and the DM events
//! (`features/dm/useDmEvents.ts`). The "other user" of a conversation is the non-self side
//! of (sender, recipient): our own echo files under the recipient. Conversations key on
//! that side's uid.

use std::sync::Arc;

use decibell_core::api;
use decibell_core::events::{
    ConnectionEventPayload, DmConversationsReceivedPayload, DmHistoryReceivedPayload, DmMessageDeleteRespondedPayload,
    DmMessageDeletedPayload, DmMessageEditRespondedPayload, DmMessageEditedPayload, DmReactionActionRespondedPayload,
    DmReactionUpdatedPayload, DmReadSyncedPayload, MessageReceivedPayload,
};
use gpui::{App, SharedString};

use crate::Model;
use crate::call::call;
use crate::chat::history::{HistoryReply, Scope, WaitKey};
use crate::chat::message::{DecryptError, Message};
use crate::dm::PreviewInput;
use crate::live::{DesktopNotification, NotificationNavTarget};
use crate::stores::navigation::ActiveView;
use crate::stores::notifications::{
    NotificationLevel, NotifyInput, evaluate_notification, format_notification_body, is_dnd, unix_now_secs,
};
use crate::stores::typing::TypingTarget;

pub fn message_received(model: &Model, p: MessageReceivedPayload, cx: &mut App) {
    let me = model.auth.read(cx).uid;
    let from_self = me != 0 && p.sender_uid == me;
    let other = if from_self { p.recipient_uid } else { p.sender_uid };
    if other <= 0 {
        return;
    }
    let other_name: SharedString = if from_self { p.recipient.clone() } else { p.sender.clone() }.into();
    // Central's error replies (friends-only recipient, persist failure) come back as a
    // self-DM with no id and our nonce: withdraw the bubble and say why, rather than
    // showing the error text as a message of ours.
    if from_self && p.id == 0 && !p.nonce.is_empty() {
        let pending = model
            .dm
            .list
            .read(cx)
            .slice(other)
            .is_some_and(|s| s.read(cx).bubble(&p.nonce).is_some());
        if pending {
            model.dm.list.update(cx, |l, cx| l.remove_by_nonce(other, &p.nonce, cx));
            let body: SharedString = p.content.into();
            model.toasts.update(cx, |t, cx| t.error("Message not sent", Some(body), cx));
            return;
        }
    }
    #[cfg(feature = "fixtures")]
    if from_self && p.id > 0 && crate::test_seams::take_withheld_echo(&p.content) {
        log::info!("[test seam] our echo of DM {} withheld", p.id);
        return;
    }
    let message = Arc::new(Message::from_received(p).with_dm_peer(other));
    let p2p_receipt = message.p2p_receipt();
    // Clear peer's typing indicator immediately on message arrival (skip on automated P2P receipts).
    if !from_self && p2p_receipt.is_none() {
        model.typing.update(cx, |t, cx| t.clear_user(&TypingTarget::Dm(other), other, cx));
    }
    // When a persisted P2P transfer receipt arrives from central, seamlessly replace the
    // session-live synthetic card for the same transfer so there is never a duplicate card.
    if let Some(ref receipt) = p2p_receipt
        && let Some(slice) = model.dm.list.read(cx).slice(other).cloned()
    {
        slice.update(cx, |s, cx| s.remove_p2p_transfer(&receipt.id, cx));
    }
    // Being read: this conversation open in the DM view on screen, the window focused and its
    // list at the live bottom (the view keeps `DmList::reading`; owner, 2026-11-26). The
    // renderer took the first two alone.
    let viewing = {
        let list = model.dm.list.read(cx);
        model.nav.read(cx).active_view == ActiveView::Dm && list.active_peer == Some(other) && list.reading() == Some(other)
    };
    let window_focused = cx.active_window().is_some();
    let dm_muted = model.notifications.read(cx).is_dm_muted(other, unix_now_secs());
    let dnd = is_dnd(model.live.presence.own.read(cx).display());
    let app_settings = model.settings.read(cx).get();
    let desktop_enabled = app_settings.desktop_notifications_enabled;
    let overlay_notif_enabled = app_settings.overlay.enabled && app_settings.overlay.notifications.enabled;
    let hide_preview = app_settings.hide_notification_preview;

    let decision = if message.id > 0 && p2p_receipt.is_none() {
        evaluate_notification(NotifyInput {
            is_dm: true,
            from_self,
            actively_reading: viewing && window_focused,
            window_focused,
            dnd,
            muted: dm_muted,
            level: NotificationLevel::All,
            is_mention: false,
            sound_on_cooldown: false,
            desktop_notifications_enabled: desktop_enabled || overlay_notif_enabled,
        })
    } else {
        Default::default()
    };

    crate::actions::dm::unclose_dm(model, other, cx);
    model.dm.list.update(cx, |l, cx| {
        l.add_message(other, message.clone(), from_self, other_name.clone(), viewing || p2p_receipt.is_some(), cx)
    });
    if let Some(sound) = decision.play_sound {
        model.live.cues.update(cx, |c, cx| c.play(sound, cx));
    }
    if decision.flash_window {
        model.live.cues.update(cx, |c, cx| c.flash(cx));
    }
    if decision.desktop_banner {
        let sender_name = model.name_of(other, &other_name, cx);
        let body = format_notification_body(
            &message.content,
            message.encrypted,
            hide_preview,
            |uid| Some(model.name_of(uid, &SharedString::default(), cx)),
            |_| None,
        );
        let tag: SharedString = format!("dm:{other}").into();
        model.live.desktop_notifications.update(cx, |dn, cx| {
            dn.show(
                DesktopNotification {
                    tag,
                    title: sender_name.clone(),
                    body,
                    sender_uid: other,
                    sender_name,
                    context_label: "Direct Message".into(),
                    is_mention: false,
                    target: NotificationNavTarget::Dm { peer: other },
                },
                cx,
            );
        });
    }
}

/// Central's conversation previews (on every sign-in).
pub fn dm_conversations_received(model: &Model, p: DmConversationsReceivedPayload, cx: &mut App) {
    let closed = model.settings.read(cx).get().closed_dm_uids.clone();
    let mut reopened: Vec<String> = Vec::new();
    let mut previews: Vec<PreviewInput> = Vec::new();
    for c in p.conversations {
        if c.peer_uid <= 0 {
            continue;
        }
        let key = c.peer_uid.to_string();
        if let Some(&closed_at_id) = closed.get(&key) {
            if c.last_message_id > closed_at_id {
                // A newer message arrived after the user closed this DM: reopen it.
                reopened.push(key);
            } else {
                continue;
            }
        }
        previews.push(PreviewInput {
            peer: c.peer_uid,
            username: c.peer.into(),
            row: Arc::new(
                Message::dm_preview(
                    c.last_message_id,
                    c.last_message_sender.into(),
                    c.last_message_sender_uid,
                    c.last_message_content.into(),
                    c.last_timestamp,
                    c.encrypted,
                    DecryptError::from_wire(&c.decrypt_error),
                )
                .with_dm_peer(c.peer_uid),
            ),
            last_timestamp: c.last_timestamp,
            unread: c.unread_count,
        });
    }
    if !reopened.is_empty() {
        model.settings.update(cx, |s, cx| {
            s.change(
                |cfg| {
                    for key in reopened {
                        cfg.closed_dm_uids.remove(&key);
                    }
                },
                cx,
            );
        });
    }
    model.dm.list.update(cx, |l, cx| l.hydrate(previews, cx));
}

/// One page of a conversation, routed by the echoed mode.
pub fn dm_history_received(model: &Model, p: DmHistoryReceivedPayload, cx: &mut App) {
    let peer = p.peer_uid;
    if peer <= 0 {
        return;
    }
    let (around, after, before) = (p.around_id, p.after_id, p.before_id);
    let (has_more, has_more_after) = (p.has_more, p.has_more_after);
    let page: Vec<Arc<Message>> =
        p.messages.into_iter().map(|m| Arc::new(Message::from_dm_history(m).with_dm_peer(peer))).collect();
    // Dedupe any session-live P2P synthetic rows that now have a persisted receipt on this page.
    let receipt_ids: Vec<String> = page.iter().filter_map(|m| m.p2p_receipt().map(|r| r.id)).collect();
    if !receipt_ids.is_empty()
        && let Some(slice) = model.dm.list.read(cx).slice(peer).cloned()
    {
        slice.update(cx, |s, cx| {
            for id in &receipt_ids {
                s.remove_p2p_transfer(id, cx);
            }
        });
    }
    // See `events::chat::channel_history_received`: an older page whose cursor an older
    // central didn't echo is never read as the newest.
    let latest = before <= 0 && model.chat.history.read(cx).waiting_before_cursor(&WaitKey::Dm(peer)).is_none_or(|b| b <= 0);
    model.dm.list.update(cx, |l, cx| {
        if around > 0 {
            l.set_window(peer, &page, has_more, has_more_after, cx);
        } else if after > 0 {
            l.append_newer(peer, &page, has_more_after, after, cx);
        } else {
            // No cursor at all: the newest page.
            l.append_history(peer, &page, has_more, latest, cx);
        }
    });
    let newest_id = page.iter().map(|m| m.id).max().unwrap_or(0);
    model.chat.history.update(cx, |h, _| h.settle(&WaitKey::Dm(peer), around, after, HistoryReply { newest_id, has_more_after }));
}

/// Another device of ours read (or marked unread) a conversation.
pub fn dm_read_synced(model: &Model, p: &DmReadSyncedPayload, cx: &mut App) {
    if p.peer_uid > 0 {
        if p.manual_unread {
            crate::actions::dm::unclose_dm(model, p.peer_uid, cx);
            if model.dm.list.read(cx).get(p.peer_uid).is_none() {
                call(cx, api::dm::request_dm_conversations(), |r, _| {
                    if let Err(e) = r {
                        log::debug!("request_dm_conversations: {e}");
                    }
                });
            }
        }
        model.dm.list.update(cx, |l, cx| {
            l.apply_read_sync(p.peer_uid, p.up_to_id, p.manual_unread, p.unread_count, cx);
        });
    }
}

pub fn dm_message_delete_responded(model: &Model, p: &DmMessageDeleteRespondedPayload, cx: &mut App) {
    if !p.success {
        model.dm.list.update(cx, |l, cx| l.restore_pending_deletion(p.peer_uid, p.message_id, cx));
        let body: SharedString =
            if p.message.is_empty() { "Server rejected the request.".into() } else { p.message.clone().into() };
        model.toasts.update(cx, |t, cx| t.error("Couldn't delete message", Some(body), cx));
        return;
    }
    model.dm.list.update(cx, |l, cx| l.clear_pending_deletion(p.peer_uid, p.message_id, cx));
}

pub fn dm_message_deleted(model: &Model, p: &DmMessageDeletedPayload, cx: &mut App) {
    model.dm.list.update(cx, |l, cx| {
        l.remove_message(p.peer_uid, p.message_id, cx);
        l.clear_pending_deletion(p.peer_uid, p.message_id, cx);
    });
}

/// Edits are not optimistic (as sends): the broadcast applies; the answer shows failures.
pub fn dm_message_edit_responded(model: &Model, p: &DmMessageEditRespondedPayload, cx: &mut App) {
    if !p.success {
        let body: SharedString =
            if p.message.is_empty() { "Server rejected the request.".into() } else { p.message.clone().into() };
        model.toasts.update(cx, |t, cx| t.error("Couldn't edit message", Some(body), cx));
    }
}

/// Central's connection dropped (`useDmEvents`' `connection_lost` listener:
/// `abandonDmRequests()`): replies to DM history requests went down with it, so their
/// waits end now instead of at their 10 s timeout. A community's drop is
/// `events::chat::community_connection_lost`.
pub fn connection_lost(model: &Model, p: &ConnectionEventPayload, cx: &mut App) {
    if p.server_type == "central" {
        model.chat.history.update(cx, |h, _| h.abandon(Scope::Central));
    }
}

/// Our E2EE keys became usable (`useE2eeEvents.ts` `reloadDms`, on `E2eeEvent::BecameReady`):
/// every sealed DM that arrived before holds a placeholder, so all loaded DM pages go
/// (`invalidateAllHistory`), the sidebar previews are asked for again, and the open
/// conversation reloads its newest page so its panel doesn't sit empty; the others reload
/// when opened. As in the renderer this follows the open conversation whether or not the
/// DM view is on screen, and a sign-in that ends "ready" asks for the previews twice (here
/// and in `signed_in`).
pub fn reload_after_unlock(model: &Model, cx: &mut App) {
    model.dm.list.update(cx, |l, cx| l.invalidate_all_history(cx));
    call(cx, api::dm::request_dm_conversations(), |r, _| {
        if let Err(e) = r {
            log::debug!("request_dm_conversations: {e}");
        }
    });
    if let Some(peer) = model.dm.list.read(cx).active_peer {
        crate::actions::dm::open_history(peer, cx);
    }
}

pub fn dm_message_edited(model: &Model, p: DmMessageEditedPayload, cx: &mut App) {
    let edit = crate::chat::message::Edit {
        content: p.content.into(),
        edited_at: p.edited_at,
        encrypted: p.encrypted,
        decrypt_error: DecryptError::from_wire(&p.decrypt_error),
        suppress_embeds: None,
    };
    model.dm.list.update(cx, |l, cx| l.apply_edit(p.peer_uid, p.message_id, &edit, cx));
}

pub fn dm_reaction_updated(model: &Model, p: &DmReactionUpdatedPayload, cx: &mut App) {
    let own_uid = model.auth.read(cx).uid;
    let peer = if p.user_a_uid == own_uid { p.user_b_uid } else { p.user_a_uid };
    if let Some(slice) = model.dm.list.read(cx).slice(peer).cloned() {
        slice.update(cx, |s, cx| {
            s.apply_reaction_delta(p.message_id, p.op, &p.emoji, p.actor_uid, p.new_count, &p.sample_uids, cx);
        });
    }
}

pub fn dm_reaction_action_responded(model: &Model, p: &DmReactionActionRespondedPayload, cx: &mut App) {
    if let Some(slice) = model.dm.list.read(cx).slice(p.peer_uid).cloned() {
        slice.update(cx, |s, cx| s.settle_reaction(p.message_id, &p.emoji, p.success, cx));
    }
    if !p.success {
        let body: SharedString =
            if p.message.is_empty() { "Server rejected the request.".into() } else { p.message.clone().into() };
        model.toasts.update(cx, |t, cx| t.error("Couldn't update reaction", Some(body), cx));
    }
}
