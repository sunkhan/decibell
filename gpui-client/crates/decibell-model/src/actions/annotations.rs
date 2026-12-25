//! Live stream annotation actions: policy updates, global per-user blocking,
//! E2EE outbound transmission, and host/viewer inbound validation.

use std::time::Instant;

use decibell_core::annotations::AnnotationMsg;
use decibell_core::api;
use decibell_core::config::AppSettings;
use decibell_core::events::{StreamAnnotationPayload, StreamAnnotationPolicyPayload};
use gpui::App;

use crate::Model;
use crate::ids::Uid;

fn model(cx: &App) -> Option<Model> {
    cx.try_global::<Model>().cloned()
}

fn change(model: &Model, f: impl FnOnce(&mut AppSettings), cx: &mut App) {
    model.settings.update(cx, |s, cx| s.change(f, cx));
}

/// True when `uid` is in the local user's global "Block annotations" list.
pub fn is_user_blocked(settings: &AppSettings, uid: Uid) -> bool {
    uid > 0 && settings.annotation_blocked_uids.contains(&uid)
}

/// Send an E2EE annotation payload (and/or policy update) in strict FIFO order.
/// Uses direct P2P UDP in DM calls and a single persistent ordered Tokio worker in
/// community voice channels (zero per-packet task spawns).
fn dispatch(
    stream_owner_uid: Uid,
    target_uid: Uid,
    body: Vec<u8>,
    policy: Option<(bool, bool)>,
    _cx: &mut App,
) {
    api::annotations::enqueue_stream_annotation(stream_owner_uid, target_uid, body, policy);
}

/// Broadcast an annotation message to `stream_owner`'s stream participants.
pub fn send_annotation(stream_owner: Uid, msg: &AnnotationMsg, cx: &mut App) {
    dispatch(stream_owner, 0, msg.encode(), None, cx);
}

/// True when the local user is currently streaming and their stream board has at
/// least one visible annotation or laser trail.
pub fn has_own_stream_annotations(cx: &App) -> bool {
    let Some(model) = model(cx) else { return false };
    let me = model.auth.read(cx).uid;
    me > 0
        && model.live.voice.own_stream.read(cx).is_live()
        && model
            .live
            .voice
            .annotations
            .read(cx)
            .has_marks(me, Instant::now())
}

/// Clear every annotation (items and active laser trails) on the local user's
/// active stream locally and broadcast `ClearAll` to all current watchers.
pub fn clear_own_stream_annotations(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let me = model.auth.read(cx).uid;
    if me <= 0 || !model.live.voice.own_stream.read(cx).is_live() {
        return;
    }
    let focused = model.live.voice.watching.read(cx).focused;
    let msg = AnnotationMsg::ClearAll;
    model.live.voice.annotations.update(cx, |a, cx| {
        a.apply(me, me, &msg, Instant::now(), focused, cx);
    });
    dispatch(me, 0, msg.encode(), None, cx);
}

/// Request pinned snapshot + permission sync when starting to watch `stream_owner`.
pub fn request_sync(stream_owner: Uid, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let me = model.auth.read(cx).uid;
    if stream_owner <= 0 || stream_owner == me {
        return;
    }
    dispatch(stream_owner, 0, AnnotationMsg::RequestSync.encode(), None, cx);
}

/// Toggle Go Live's "Allow annotations" setting; applies immediately if currently streaming.
pub fn set_allow_annotations(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let friends_only = model.settings.read(cx).get().stream_annotations_friends_only;
    change(&model, |s| s.allow_stream_annotations = enabled, cx);
    push_host_policy_if_live(&model, enabled, friends_only, cx);
}

/// Update Privacy's "Allow annotations from: Everyone / Friends"; applies immediately if live.
pub fn set_annotations_friends_only(friends_only: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let enabled = model.settings.read(cx).get().allow_stream_annotations;
    change(&model, |s| s.stream_annotations_friends_only = friends_only, cx);
    push_host_policy_if_live(&model, enabled, friends_only, cx);
}

fn push_host_policy_if_live(model: &Model, enabled: bool, friends_only: bool, cx: &mut App) {
    if !model.live.voice.own_stream.read(cx).is_live() {
        return;
    }
    let me = model.auth.read(cx).uid;
    if me <= 0 {
        return;
    }
    // Update DM call stream info locally too so own stream metadata stays in sync.
    model.live.voice.streams.update(cx, |s, cx| {
        s.update_call_annotation_policy(me, enabled, friends_only, cx);
    });
    dispatch(me, 0, Vec::new(), Some((enabled, friends_only)), cx);
}

/// Toggle global "Block annotations" for `target_uid` (saved across all communities
/// and DM calls). When live:
/// - Blocking immediately clears `target_uid`'s existing annotations everywhere and
///   sends a private unicast `PermissionState { allowed: false }` so their Annotate
///   button smoothly animates away.
/// - Unblocking sends a private unicast `PermissionState { allowed: true }` so
///   their Annotate button smoothly animates back in.
pub fn toggle_block_annotations(target_uid: Uid, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let me = model.auth.read(cx).uid;
    if target_uid <= 0 || target_uid == me {
        return;
    }
    let now_blocked = !is_user_blocked(model.settings.read(cx).get(), target_uid);
    change(
        &model,
        |s| {
            if now_blocked {
                if !s.annotation_blocked_uids.contains(&target_uid) {
                    s.annotation_blocked_uids.push(target_uid);
                }
            } else {
                s.annotation_blocked_uids.retain(|&u| u != target_uid);
            }
        },
        cx,
    );

    if model.live.voice.own_stream.read(cx).is_live() && me > 0 {
        if now_blocked {
            let clear = AnnotationMsg::ClearUser { target_uid };
            let focused = model.live.voice.watching.read(cx).focused;
            model.live.voice.annotations.update(cx, |a, cx| {
                a.apply(me, me, &clear, Instant::now(), focused, cx);
            });
            // Broadcast clear so every watcher removes the blocked user's existing marks.
            dispatch(me, 0, clear.encode(), None, cx);
            // Private unicast revocation so only `target_uid` learns they were blocked
            // and their Annotate button smoothly disappears.
            dispatch(
                me,
                target_uid,
                AnnotationMsg::PermissionState { allowed: false }.encode(),
                None,
                cx,
            );
        } else {
            dispatch(
                me,
                target_uid,
                AnnotationMsg::PermissionState { allowed: true }.encode(),
                None,
                cx,
            );
        }
    }
}

/// Handle an inbound decrypted `CoreEvent::StreamAnnotation`.
pub fn on_inbound_annotation(model: &Model, p: &StreamAnnotationPayload, cx: &mut App) {
    let Some(msg) = AnnotationMsg::decode(&p.body) else {
        return;
    };
    let me = model.auth.read(cx).uid;
    if me <= 0 || p.from_uid <= 0 {
        return;
    }
    let stream_owner = if p.stream_owner_uid > 0 {
        p.stream_owner_uid
    } else {
        // DM call fallback if stream_owner_uid was 0: peer's stream if they are live, else ours.
        if model.live.voice.own_stream.read(cx).is_live() {
            me
        } else {
            p.from_uid
        }
    };

    // Host-side authority enforcement for our own active stream.
    if stream_owner == me && p.from_uid != me {
        let (allow, friends_only, blocked) = {
            let s = model.settings.read(cx).get();
            (
                s.allow_stream_annotations,
                s.stream_annotations_friends_only,
                is_user_blocked(s, p.from_uid),
            )
        };
        let is_friend = model.live.friends.read(cx).is_friend(p.from_uid);
        let permitted = allow && (!friends_only || is_friend) && !blocked;

        if matches!(msg, AnnotationMsg::RequestSync) {
            let now = Instant::now();
            let allowed_now = model
                .live
                .voice
                .annotations
                .update(cx, |a, _| a.allow_sync_reply(me, p.from_uid, now));
            if !allowed_now {
                return;
            }
            if blocked {
                dispatch(
                    me,
                    p.from_uid,
                    AnnotationMsg::PermissionState { allowed: false }.encode(),
                    None,
                    cx,
                );
            }
            let max_chunk_bytes = if model.live.voice.session.read(cx).call_peer.is_some() {
                decibell_core::annotations::SYNC_CHUNK_P2P_BYTES
            } else {
                decibell_core::annotations::SYNC_CHUNK_COMMUNITY_BYTES
            };
            let chunks = model
                .live
                .voice
                .annotations
                .update(cx, |a, _| a.sync_messages(me, now, max_chunk_bytes));
            for chunk_msg in chunks {
                dispatch(me, p.from_uid, chunk_msg.encode(), None, cx);
            }
            return;
        }

        if !permitted {
            // Rate-limit revocation replies so blocked or non-friend watchers cannot
            // amplify host outbound traffic; send both a unicast revocation (which also
            // populates the server's `blocked_annotators`) and a broadcast `ClearUser`
            // to purge any marks that leaked to other watchers before the server blocked them.
            let should_enforce = model
                .live
                .voice
                .annotations
                .update(cx, |a, _| a.allow_deny_reply(me, p.from_uid, Instant::now()));
            if should_enforce {
                dispatch(
                    me,
                    p.from_uid,
                    AnnotationMsg::PermissionState { allowed: false }.encode(),
                    None,
                    cx,
                );
                dispatch(
                    me,
                    0,
                    AnnotationMsg::ClearUser { target_uid: p.from_uid }.encode(),
                    None,
                    cx,
                );
            }
            return;
        }
    }

    if matches!(msg, AnnotationMsg::RequestSync) {
        return;
    }

    let focused = model.live.voice.watching.read(cx).focused;
    model.live.voice.annotations.update(cx, |a, cx| {
        a.apply(stream_owner, p.from_uid, &msg, Instant::now(), focused, cx);
    });
}

/// Handle an inbound DM call live policy update (`CoreEvent::StreamAnnotationPolicy`).
pub fn on_inbound_call_policy(model: &Model, p: &StreamAnnotationPolicyPayload, cx: &mut App) {
    model.live.voice.streams.update(cx, |s, cx| {
        s.update_call_annotation_policy(p.owner_uid, p.enabled, p.friends_only, cx);
    });
    enforce_focused_permission(model, cx);
}

/// Re-check focused stream annotation permission (called on stream presence or
/// friends list updates so active annotation mode exits cleanly if revoked).
pub fn enforce_focused_permission(model: &Model, cx: &mut App) {
    let me = model.auth.read(cx).uid;
    let focused = model.live.voice.watching.read(cx).focused;
    let (connected, in_call) = {
        let s = model.live.voice.session.read(cx);
        (s.connected(), s.call_peer.is_some())
    };
    let info = focused.and_then(|uid| {
        model
            .live
            .voice
            .streams
            .read(cx)
            .session(connected.as_ref(), in_call)
            .into_iter()
            .find(|s| s.owner_uid == uid)
    });
    let is_friend = info
        .as_ref()
        .is_some_and(|i| model.live.friends.read(cx).is_friend(i.owner_uid));
    model.live.voice.annotations.update(cx, |a, cx| {
        a.enforce_permission(info.as_ref(), me, is_friend, cx);
    });
}
