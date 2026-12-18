//! Actions for notification levels, mutes, read/unread cursors, and outbound typing events.

use std::time::Duration;

use decibell_core::api;
use gpui::{App, SharedString};

use crate::Model;
use crate::call::call;
use crate::ids::{ChannelId, ServerId, Uid};
use crate::live::presence::DisplayStatus;
use crate::stores::notifications::{NotificationKey, NotificationLevel, NotificationSetting, unix_now_secs};
use crate::stores::typing::TypingTarget;

/// Debounce for passive auto-mark-read (matches DM mark-read debounce).
const AUTO_MARK_READ_DELAY: Duration = Duration::from_millis(250);

fn model(cx: &App) -> Option<Model> {
    cx.try_global::<Model>().cloned()
}

// ── Notification settings & mutes ───────────────────────────────────────────

pub fn request_settings(cx: &mut App) {
    call(cx, api::notifications::request_notification_settings(), |r, _| {
        if let Err(e) = r {
            log::debug!("request_notification_settings: {e}");
        }
    });
}

pub fn set_setting(key: NotificationKey, setting: NotificationSetting, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    m.notifications.update(cx, |n, cx| n.apply_update(key.clone(), setting.clone(), cx));
    let (scope, server_id, target_id) = key.to_wire_parts();
    let args = api::notifications::SetNotificationSettingArgs {
        scope,
        server_id,
        target_id,
        level: setting.level as i32,
        muted_until: setting.muted_until,
        suppress_everyone: setting.suppress_everyone,
        suppress_roles: setting.suppress_roles,
    };
    call(cx, api::notifications::set_notification_setting(args), |r, _| {
        if let Err(e) = r {
            log::error!("set_notification_setting: {e}");
        }
    });
}

fn muted_until_for(duration_secs: Option<i64>) -> i64 {
    match duration_secs {
        None => -1,
        Some(secs) if secs <= 0 => 0,
        Some(secs) => unix_now_secs().saturating_add(secs),
    }
}

pub fn mute_key(key: NotificationKey, duration_secs: Option<i64>, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    let mut s = m.notifications.read(cx).raw(&key);
    s.muted_until = muted_until_for(duration_secs);
    set_setting(key, s, cx);
}

pub fn unmute_key(key: NotificationKey, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    let mut s = m.notifications.read(cx).raw(&key);
    s.muted_until = 0;
    set_setting(key, s, cx);
}

pub fn mute_server(server: ServerId, duration_secs: Option<i64>, cx: &mut App) {
    mute_key(NotificationKey::Server(server), duration_secs, cx);
}

pub fn unmute_server(server: ServerId, cx: &mut App) {
    unmute_key(NotificationKey::Server(server), cx);
}

pub fn mute_channel(server: ServerId, channel: ChannelId, duration_secs: Option<i64>, cx: &mut App) {
    mute_key(NotificationKey::Channel(server, channel), duration_secs, cx);
}

pub fn unmute_channel(server: ServerId, channel: ChannelId, cx: &mut App) {
    unmute_key(NotificationKey::Channel(server, channel), cx);
}

/// Muting a user = DM conversation mute only (zero DM notifications + dimmed DM row).
pub fn mute_dm(peer: Uid, duration_secs: Option<i64>, cx: &mut App) {
    mute_key(NotificationKey::Dm(peer), duration_secs, cx);
}

pub fn unmute_dm(peer: Uid, cx: &mut App) {
    unmute_key(NotificationKey::Dm(peer), cx);
}

pub fn set_level(key: NotificationKey, level: NotificationLevel, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    let mut s = m.notifications.read(cx).raw(&key);
    s.level = level;
    set_setting(key, s, cx);
}

pub fn set_suppress_everyone(key: NotificationKey, suppress: bool, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    let mut s = m.notifications.read(cx).raw(&key);
    s.suppress_everyone = suppress;
    set_setting(key, s, cx);
}

pub fn set_suppress_roles(key: NotificationKey, suppress: bool, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    let mut s = m.notifications.read(cx).raw(&key);
    s.suppress_roles = suppress;
    set_setting(key, s, cx);
}

// ── Read / unread cursors ───────────────────────────────────────────────────

/// Marks a channel or thread read up to `up_to_id` (`0` = latest known message id).
/// When `debounced` is true (passive auto-mark-read), waits 250 ms before sending the packet;
/// explicit user actions (menu / Escape) send immediately and clear the `"NEW"` divider.
pub fn mark_channel_read(
    server: ServerId,
    channel: ChannelId,
    up_to_id: i64,
    debounced: bool,
    cx: &mut App,
) {
    let Some(m) = model(cx) else { return };
    let Some(sent_id) = m.read_state.update(cx, |rs, cx| {
        rs.mark_channel_read(server, &channel, up_to_id, !debounced, cx)
    }) else {
        return;
    };
    let send = move |cx: &mut App| {
        let args = api::channels::MarkChannelReadArgs {
            server_id: server.wire(),
            channel_id: channel.to_string(),
            up_to_id: sent_id,
            mark_unread: Some(false),
        };
        call(cx, api::channels::mark_channel_read(args), |r, _| {
            if let Err(e) = r {
                log::debug!("mark_channel_read: {e}");
            }
        });
    };
    if debounced {
        cx.spawn(async move |cx| {
            cx.background_executor().timer(AUTO_MARK_READ_DELAY).await;
            cx.update(send);
        })
        .detach();
    } else {
        send(cx);
    }
}

/// Marks a channel or thread unread starting at `message_id` (moves read cursor to `message_id - 1`).
pub fn mark_channel_unread(server: ServerId, channel: ChannelId, message_id: i64, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    let before = (message_id - 1).max(0);
    m.read_state.update(cx, |rs, cx| rs.mark_channel_unread(server, &channel, before, cx));
    let args = api::channels::MarkChannelReadArgs {
        server_id: server.wire(),
        channel_id: channel.to_string(),
        up_to_id: before,
        mark_unread: Some(true),
    };
    call(cx, api::channels::mark_channel_read(args), |r, _| {
        if let Err(e) = r {
            log::error!("mark_channel_unread: {e}");
        }
    });
}

/// Marks every channel and thread in `server` read.
pub fn mark_server_read(server: ServerId, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    m.read_state.update(cx, |rs, cx| rs.mark_server_read(server, cx));
    let args = api::channels::MarkServerReadArgs { server_id: server.wire() };
    call(cx, api::channels::mark_server_read(args), |r, _| {
        if let Err(e) = r {
            log::error!("mark_server_read: {e}");
        }
    });
}

/// Marks a DM conversation unread starting at `message_id` (moves cursor to `message_id - 1`).
pub fn mark_dm_unread(peer: Uid, message_id: i64, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    let before = (message_id - 1).max(0);
    let name: String = m.name_of(peer, &SharedString::default(), cx).to_string();
    m.dm.list.update(cx, |l, cx| l.mark_unread_optimistic(peer, before, cx));
    let args = api::dm::MarkDmReadArgs {
        peer: name,
        peer_uid: peer,
        up_to_id: before,
        mark_unread: Some(true),
    };
    call(cx, api::dm::mark_dm_read(args), |r, _| {
        if let Err(e) = r {
            log::error!("mark_dm_unread: {e}");
        }
    });
}

/// Explicitly marks a DM conversation read up to its newest known message (e.g. from context menu).
pub fn mark_dm_read_now(peer: Uid, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    let latest = {
        let list = m.dm.list.read(cx);
        let from_slice = list.newest_loaded_id(peer, cx);
        let from_last = list.get(peer).and_then(|c| c.last_message.as_ref()).map_or(0, |msg| msg.id);
        from_slice.max(from_last)
    };
    if latest <= 0 {
        return;
    }
    m.dm.list.update(cx, |l, cx| {
        l.mark_read(peer, latest, cx);
    });
    let name: String = m.name_of(peer, &SharedString::default(), cx).to_string();
    let args = api::dm::MarkDmReadArgs {
        peer: name,
        peer_uid: peer,
        up_to_id: latest,
        mark_unread: Some(false),
    };
    call(cx, api::dm::mark_dm_read(args), |r, _| {
        if let Err(e) = r {
            log::debug!("mark_dm_read_now: {e}");
        }
    });
}

// ── Outbound typing indicators ──────────────────────────────────────────────

pub fn send_channel_typing(server: ServerId, channel: ChannelId, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    // Never leak typing while Invisible.
    if m.live.presence.own.read(cx).display() == DisplayStatus::Invisible {
        return;
    }
    let now = cx.background_executor().now();
    let target = TypingTarget::Channel(server, channel.clone());
    let should = m.typing.update(cx, |t, _| t.should_send(target, now));
    if !should {
        return;
    }
    let args = api::channels::SendTypingStartArgs {
        server_id: server.wire(),
        channel_id: channel.to_string(),
    };
    call(cx, api::channels::send_typing_start(args), |_, _| {});
}

pub fn send_dm_typing(peer: Uid, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    if m.live.presence.own.read(cx).display() == DisplayStatus::Invisible {
        return;
    }
    let now = cx.background_executor().now();
    let target = TypingTarget::Dm(peer);
    let should = m.typing.update(cx, |t, _| t.should_send(target, now));
    if !should {
        return;
    }
    let args = api::dm::SendDmTypingStartArgs { peer_uid: peer };
    call(cx, api::dm::send_dm_typing_start(args), |_, _| {});
}
