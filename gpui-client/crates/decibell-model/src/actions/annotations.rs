//! Live stream annotation actions: policy updates, global per-user blocking,
//! E2EE outbound transmission, and host/viewer inbound validation.

use std::time::{Duration, Instant};

use decibell_core::annotations::AnnotationMsg;
use decibell_core::api;
use decibell_core::config::AppSettings;
use decibell_core::events::{StreamAnnotationPayload, StreamAnnotationPolicyPayload};
use gpui::App;

use crate::Model;
use crate::ids::Uid;
use crate::live::voice::annotations::SYNC_COOLDOWN;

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
/// Arms a single one-shot retry just past `SYNC_COOLDOWN` in case a rapid unwatch+re-watch
/// hit the host's sync cooldown (cancelled immediately once `PermissionState` or
/// `SyncSnapshot` arrives, or on unwatch/stream end).
pub fn request_sync(stream_owner: Uid, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let me = model.auth.read(cx).uid;
    if stream_owner <= 0 || stream_owner == me {
        return;
    }
    dispatch(stream_owner, 0, AnnotationMsg::RequestSync.encode(), None, cx);
    let model_retry = model.clone();
    model.live.voice.annotations.update(cx, |a, cx| {
        a.arm_sync_retry(
            stream_owner,
            SYNC_COOLDOWN + Duration::from_millis(250),
            move |cx| {
                let still_watching = model_retry.live.voice.watching.read(cx).is_watching(stream_owner)
                    || (model_retry.live.voice.session.read(cx).call_peer == Some(stream_owner)
                        && model_retry
                            .live
                            .voice
                            .streams
                            .read(cx)
                            .is_live_in_call(stream_owner));
                if still_watching {
                    dispatch(stream_owner, 0, AnnotationMsg::RequestSync.encode(), None, cx);
                }
            },
            cx,
        );
    });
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

    let call_peer = model.live.voice.session.read(cx).call_peer;
    if model.live.voice.own_stream.read(cx).is_live()
        && me > 0
        && call_peer.is_none_or(|peer| peer == target_uid)
    {
        if now_blocked {
            let clear = AnnotationMsg::ClearUser { target_uid };
            let focused = model.live.voice.watching.read(cx).focused;
            model.live.voice.annotations.update(cx, |a, cx| {
                a.cancel_trailing_deny_clear(me, target_uid);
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
        // Legacy fallback when stream_owner_uid is 0: our stream if live, else peer's stream.
        if model.live.voice.own_stream.read(cx).is_live() {
            me
        } else {
            p.from_uid
        }
    };

    // Host-side authority enforcement for our own active stream.
    if stream_owner == me && p.from_uid != me {
        // Ignore annotations/sync requests targeting our board when we are not live,
        // preventing pre-stream or post-stream board poisoning in P2P calls or late packets.
        if !model.live.voice.own_stream.read(cx).is_live() {
            return;
        }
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
        let in_call = model.live.voice.session.read(cx).call_peer.is_some();
        // In P2P DM calls, piggyback current policy flags onto unicast replies so any
        // >400 ms UDP loss of a live policy toggle self-heals with zero extra packets.
        let p2p_policy = in_call.then_some((allow, friends_only));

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
                    p2p_policy,
                    cx,
                );
            } else {
                // Self-heal any previously lost unblock packet (and P2P policy) on resync.
                dispatch(
                    me,
                    p.from_uid,
                    AnnotationMsg::PermissionState { allowed: true }.encode(),
                    p2p_policy,
                    cx,
                );
            }
            let max_chunk_bytes = if in_call {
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
            // Rate-limit enforcement replies so blocked or non-friend watchers cannot
            // amplify host outbound traffic.
            // - Explicitly blocked: send unicast `PermissionState { allowed: false }` +
            //   broadcast `ClearUser`.
            // - Friends-only violation (`allow && friends_only && !is_friend`): broadcast
            //   `ClearUser` so other community watchers (whose server lacks the Central
            //   friend graph) don't keep rendering unauthorized marks, WITHOUT setting
            //   permanent `blocked_by_host`.
            // - Globally paused (`!allow`): drop silently without erasing earlier legitimate
            //   marks on 20 ms in-flight packets; self-heal P2P policy if in a DM call.
            let now = Instant::now();
            let should_enforce = model
                .live
                .voice
                .annotations
                .update(cx, |a, _| a.allow_deny_reply(me, p.from_uid, now));
            if should_enforce {
                if blocked {
                    dispatch(
                        me,
                        p.from_uid,
                        AnnotationMsg::PermissionState { allowed: false }.encode(),
                        p2p_policy,
                        cx,
                    );
                    dispatch(
                        me,
                        0,
                        AnnotationMsg::ClearUser { target_uid: p.from_uid }.encode(),
                        None,
                        cx,
                    );
                } else if allow && friends_only && !is_friend {
                    // Piggyback `p2p_policy` on `ClearUser` in DM calls so only one reliable
                    // UDP packet is sent instead of two.
                    dispatch(
                        me,
                        0,
                        AnnotationMsg::ClearUser { target_uid: p.from_uid }.encode(),
                        p2p_policy,
                        cx,
                    );
                } else if p2p_policy.is_some() {
                    // Self-heal dropped P2P policy toggle without touching block state.
                    dispatch(me, p.from_uid, Vec::new(), p2p_policy, cx);
                }
            } else if !in_call && !blocked && allow && friends_only && !is_friend {
                // Coalesced trailing-edge `ClearUser` so non-friend pinned marks sent during
                // `SYNC_COOLDOWN` after a throwaway packet are still wiped on other community
                // watchers (skipped in DM calls where no third-party watchers exist).
                // Intentionally NOT gated on `s.allow_stream_annotations` so pausing viewer
                // annotations mid-cooldown still clears unauthorized marks already relayed.
                let offender = p.from_uid;
                let model_cb = model.clone();
                model.live.voice.annotations.update(cx, |a, cx| {
                    let delay = a
                        .deny_cooldown_remaining(me, offender, now)
                        .unwrap_or(SYNC_COOLDOWN);
                    a.arm_trailing_deny_clear(
                        me,
                        offender,
                        delay,
                        move |cx| {
                            if !model_cb.live.voice.own_stream.read(cx).is_live() {
                                return false;
                            }
                            let s = model_cb.settings.read(cx).get();
                            let still_violating = s.stream_annotations_friends_only
                                && !model_cb.live.friends.read(cx).is_friend(offender)
                                && !is_user_blocked(s, offender);
                            if still_violating {
                                dispatch(
                                    me,
                                    0,
                                    AnnotationMsg::ClearUser { target_uid: offender }.encode(),
                                    None,
                                    cx,
                                );
                                true
                            } else {
                                false
                            }
                        },
                        cx,
                    );
                });
            }
            return;
        }
    }

    if matches!(msg, AnnotationMsg::RequestSync) {
        return;
    }

    // Viewer-side liveness/watch guard: drop late packets for streams we stopped
    // watching or that ended, preventing persistent ghost marks on subsequent streams.
    if stream_owner != me {
        let (connected, in_call) = {
            let s = model.live.voice.session.read(cx);
            (s.connected(), s.call_peer.is_some())
        };
        let active_for_viewer = if in_call {
            let stream_live = model
                .live
                .voice
                .streams
                .read(cx)
                .session(None, true)
                .iter()
                .any(|s| s.owner_uid == stream_owner);
            // When unwatched on DM call tiles, accept only `PermissionState` (proactively
            // synced on `STREAM_START`) so unwatched boards don't accumulate marks or timers.
            stream_live
                && (model.live.voice.watching.read(cx).is_watching(stream_owner)
                    || matches!(msg, AnnotationMsg::PermissionState { .. }))
        } else {
            connected.is_some() && model.live.voice.watching.read(cx).is_watching(stream_owner)
        };
        if !active_for_viewer {
            return;
        }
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
