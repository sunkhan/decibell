//! Event handlers for read-cursor sync, typing indicators, and notification settings.

use decibell_core::events::{
    ChannelReadSyncedPayload, DmTypingReceivedPayload, NotificationSettingPayload,
    NotificationSettingUpdatedPayload, NotificationSettingsReceivedPayload, TypingReceivedPayload,
};
use gpui::{App, SharedString};

use crate::Model;
use crate::ids::{ChannelId, ServerId};
use crate::stores::typing::TypingTarget;

pub fn channel_read_synced(model: &Model, p: &ChannelReadSyncedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    if server.is_none() {
        return;
    }
    let channel: ChannelId = p.channel_id.clone().into();
    model.read_state.update(cx, |rs, cx| {
        rs.apply_read_sync(server, &channel, p.up_to_id, p.mention_count, p.manual_unread, p.server_wide, cx);
    });
}

pub fn typing_received(model: &Model, p: &TypingReceivedPayload, cx: &mut App) {
    if p.uid <= 0 || model.auth.read(cx).is_me(p.uid) {
        return;
    }
    let server = ServerId::from_wire(&p.server_id);
    if server.is_none() || p.channel_id.is_empty() {
        return;
    }
    let now = cx.background_executor().now();
    let target = TypingTarget::Channel(server, p.channel_id.clone().into());
    let name: SharedString = p.username.clone().into();
    model.typing.update(cx, |t, cx| t.note_typing(target, p.uid, name, now, cx));
}

pub fn dm_typing_received(model: &Model, p: &DmTypingReceivedPayload, cx: &mut App) {
    if p.uid <= 0 || model.auth.read(cx).is_me(p.uid) {
        return;
    }
    let now = cx.background_executor().now();
    let target = TypingTarget::Dm(p.uid);
    let name: SharedString = p.username.clone().into();
    model.typing.update(cx, |t, cx| t.note_typing(target, p.uid, name, now, cx));
}

pub fn notification_settings_received(model: &Model, p: &NotificationSettingsReceivedPayload, cx: &mut App) {
    model.notifications.update(cx, |n, cx| n.apply_snapshot(&p.settings, cx));
}

pub fn notification_setting_updated(model: &Model, p: &NotificationSettingUpdatedPayload, cx: &mut App) {
    if !p.success {
        let msg: SharedString = if p.message.is_empty() {
            "Could not save notification setting.".into()
        } else {
            p.message.clone().into()
        };
        model.toasts.update(cx, |t, cx| t.error("Notification settings", Some(msg), cx));
        return;
    }
    if let Some(setting) = &p.setting {
        model.notifications.update(cx, |n, cx| n.apply_payload(setting, cx));
    }
}

pub fn notification_setting_synced(model: &Model, p: &NotificationSettingPayload, cx: &mut App) {
    model.notifications.update(cx, |n, cx| n.apply_payload(p, cx));
}
