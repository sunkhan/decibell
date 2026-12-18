//! Per-channel and per-thread read cursors, unread dots, mention counts, and `"NEW"` divider anchors.
//!
//! Emits keyed [`ReadStateEvent`]s so background traffic in one server only wakes views
//! observing that server (or the server bar), never the active chat pane in another server.

use std::collections::HashMap;

use decibell_core::events::ChannelReadStatePayload;
use gpui::{Context, EventEmitter};

use crate::ids::{ChannelId, ServerId};
use crate::stores::notifications::{NotificationLevel, NotificationSettingsStore};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChannelReadState {
    pub last_read_id: i64,
    pub last_message_id: i64,
    pub mention_count: i32,
    pub manual_unread: bool,
    /// Anchor for the `"NEW"` unread divider shown in chat while viewing a channel that
    /// was unread when opened (kept until the user leaves or explicitly marks read).
    pub session_divider_id: Option<i64>,
}

impl ChannelReadState {
    pub fn is_unread(&self) -> bool {
        (self.last_message_id > 0 && self.last_message_id > self.last_read_id) || self.manual_unread
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadStateEvent {
    ChannelChanged(ServerId, ChannelId),
    ServerChanged(ServerId),
    Reset,
}

impl EventEmitter<ReadStateEvent> for ReadStateStore {}

#[derive(Default)]
pub struct ReadStateStore {
    states: HashMap<(ServerId, ChannelId), ChannelReadState>,
    /// The channel/thread currently being actively read (open + window focused + at live bottom).
    /// Mirrors `DmList::reading`.
    reading: Option<(ServerId, ChannelId)>,
}

impl ReadStateStore {
    pub fn get(&self, server: ServerId, channel: &ChannelId) -> Option<&ChannelReadState> {
        self.states.get(&(server, channel.clone()))
    }

    pub fn is_channel_unread(&self, server: ServerId, channel: &ChannelId) -> bool {
        self.states.get(&(server, channel.clone())).is_some_and(ChannelReadState::is_unread)
    }

    pub fn channel_mention_count(&self, server: ServerId, channel: &ChannelId) -> i32 {
        self.states.get(&(server, channel.clone())).map_or(0, |s| s.mention_count.max(0))
    }

    pub fn session_divider_id(&self, server: ServerId, channel: &ChannelId) -> Option<i64> {
        self.states.get(&(server, channel.clone())).and_then(|s| s.session_divider_id)
    }

    pub fn reading(&self) -> Option<&(ServerId, ChannelId)> {
        self.reading.as_ref()
    }

    pub fn is_reading(&self, server: ServerId, channel: &ChannelId) -> bool {
        self.reading.as_ref().is_some_and(|(s, c)| *s == server && c == channel)
    }

    /// Called by the chat pane as open / focus / scrolled-to-bottom changes. No notify.
    pub fn set_reading(&mut self, server: ServerId, channel: ChannelId, reading: bool) {
        if reading {
            self.reading = Some((server, channel));
        } else if self.reading.as_ref().is_some_and(|(s, c)| *s == server && c == &channel) {
            self.reading = None;
        }
    }

    /// Aggregates `(has_unread, total_mentions)` for `server` across all tracked channels/threads,
    /// respecting mutes and `NotificationLevel::Nothing`.
    pub fn server_summary(
        &self,
        server: ServerId,
        settings: &NotificationSettingsStore,
        now_secs: i64,
    ) -> (bool, i32) {
        let server_muted = settings.is_server_muted(server, now_secs);
        let mut has_unread = false;
        let mut mentions: i32 = 0;
        for ((s, cid), st) in &self.states {
            if *s != server {
                continue;
            }
            let level = settings.effective_channel_level(server, cid);
            if level == NotificationLevel::Nothing {
                continue;
            }
            let ch_muted = server_muted || settings.is_channel_directly_muted(server, cid, now_secs);
            if !ch_muted && st.is_unread() {
                has_unread = true;
            }
            if !ch_muted {
                mentions = mentions.saturating_add(st.mention_count.max(0));
            }
        }
        (has_unread, mentions)
    }

    /// Populates read state for a community on `COMMUNITY_AUTH_RES`.
    pub fn hydrate_server(
        &mut self,
        server: ServerId,
        last_ids: impl IntoIterator<Item = (ChannelId, i64)>,
        read_states: &[ChannelReadStatePayload],
        cx: &mut Context<Self>,
    ) {
        for (cid, last_id) in last_ids {
            let entry = self.states.entry((server, cid)).or_default();
            entry.last_message_id = entry.last_message_id.max(last_id);
        }
        for rs in read_states {
            let cid: ChannelId = rs.channel_id.clone().into();
            let entry = self.states.entry((server, cid)).or_default();
            entry.last_read_id = rs.last_read_id;
            entry.manual_unread = rs.manual_unread;
            entry.mention_count = rs.mention_count.max(0);
        }
        cx.emit(ReadStateEvent::ServerChanged(server));
        cx.notify();
    }

    /// Updates `last_message_id` from a `CHANNEL_LIST_UPDATE` without clobbering read cursors.
    pub fn update_channel_last_ids(
        &mut self,
        server: ServerId,
        last_ids: impl IntoIterator<Item = (ChannelId, i64)>,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        for (cid, last_id) in last_ids {
            let entry = self.states.entry((server, cid)).or_default();
            if last_id > entry.last_message_id {
                entry.last_message_id = last_id;
                changed = true;
            }
        }
        if changed {
            cx.emit(ReadStateEvent::ServerChanged(server));
            cx.notify();
        }
    }

    /// Called when the user switches into a channel: captures the `"NEW"` divider anchor
    /// if the channel currently has unread messages.
    pub fn on_channel_opened(&mut self, server: ServerId, channel: &ChannelId, cx: &mut Context<Self>) {
        if let Some(st) = self.states.get_mut(&(server, channel.clone())) {
            if st.is_unread() && st.session_divider_id.is_none() {
                st.session_divider_id = Some(st.last_read_id);
                cx.emit(ReadStateEvent::ChannelChanged(server, channel.clone()));
                cx.notify();
            }
        }
    }

    /// Clears the `"NEW"` divider when the user leaves a channel they already read.
    pub fn clear_divider_if_read(&mut self, server: ServerId, channel: &ChannelId, cx: &mut Context<Self>) {
        if let Some(st) = self.states.get_mut(&(server, channel.clone())) {
            if !st.is_unread() && st.session_divider_id.is_some() {
                st.session_divider_id = None;
                cx.emit(ReadStateEvent::ChannelChanged(server, channel.clone()));
                cx.notify();
            }
        }
    }

    /// Updates state when a live channel/thread message arrives.
    pub fn note_message(
        &mut self,
        server: ServerId,
        channel: &ChannelId,
        msg_id: i64,
        from_self: bool,
        mentions_me: bool,
        viewing_at_bottom: bool,
        cx: &mut Context<Self>,
    ) {
        if msg_id <= 0 {
            return;
        }
        let entry = self.states.entry((server, channel.clone())).or_default();
        let was_unread = entry.is_unread();
        if msg_id > entry.last_message_id {
            entry.last_message_id = msg_id;
        }
        if from_self || viewing_at_bottom {
            if msg_id > entry.last_read_id {
                entry.last_read_id = msg_id;
            }
            entry.manual_unread = false;
            entry.mention_count = 0;
        } else {
            if !was_unread && entry.session_divider_id.is_none() {
                entry.session_divider_id = Some(entry.last_read_id);
            }
            if mentions_me {
                entry.mention_count = entry.mention_count.saturating_add(1);
            }
        }
        cx.emit(ReadStateEvent::ChannelChanged(server, channel.clone()));
        cx.notify();
    }

    /// Optimistic mark-read for a single channel or thread. Returns the effective `up_to_id`
    /// to send to the server (or `None` if already read up to that point).
    pub fn mark_channel_read(
        &mut self,
        server: ServerId,
        channel: &ChannelId,
        up_to_id: i64,
        clear_divider: bool,
        cx: &mut Context<Self>,
    ) -> Option<i64> {
        let entry = self.states.entry((server, channel.clone())).or_default();
        let target = if up_to_id > 0 { up_to_id.max(entry.last_message_id) } else { entry.last_message_id };
        if !entry.is_unread() && entry.mention_count == 0 && entry.last_read_id >= target {
            if clear_divider && entry.session_divider_id.is_some() {
                entry.session_divider_id = None;
                cx.emit(ReadStateEvent::ChannelChanged(server, channel.clone()));
                cx.notify();
            }
            return None;
        }
        entry.last_read_id = entry.last_read_id.max(target);
        entry.manual_unread = false;
        entry.mention_count = 0;
        if clear_divider {
            entry.session_divider_id = None;
        }
        let sent = entry.last_read_id;
        cx.emit(ReadStateEvent::ChannelChanged(server, channel.clone()));
        cx.notify();
        Some(sent)
    }

    /// Optimistic mark-unread: moves cursor backward to `before_msg_id` (`msg_id - 1`).
    pub fn mark_channel_unread(
        &mut self,
        server: ServerId,
        channel: &ChannelId,
        before_msg_id: i64,
        cx: &mut Context<Self>,
    ) {
        let target = before_msg_id.max(0);
        let entry = self.states.entry((server, channel.clone())).or_default();
        entry.last_read_id = target;
        entry.manual_unread = true;
        entry.session_divider_id = Some(target);
        cx.emit(ReadStateEvent::ChannelChanged(server, channel.clone()));
        cx.notify();
    }

    /// Optimistic mark-server-read across every tracked channel/thread of `server`.
    pub fn mark_server_read(&mut self, server: ServerId, cx: &mut Context<Self>) {
        let mut changed = false;
        for ((s, _), st) in &mut self.states {
            if *s != server {
                continue;
            }
            if st.is_unread() || st.mention_count > 0 || st.session_divider_id.is_some() {
                st.last_read_id = st.last_read_id.max(st.last_message_id);
                st.manual_unread = false;
                st.mention_count = 0;
                st.session_divider_id = None;
                changed = true;
            }
        }
        if changed {
            cx.emit(ReadStateEvent::ServerChanged(server));
            cx.notify();
        }
    }

    /// Applies `CHANNEL_READ_SYNC` from another device/session.
    pub fn apply_read_sync(
        &mut self,
        server: ServerId,
        channel: &ChannelId,
        up_to_id: i64,
        mention_count: i32,
        manual_unread: bool,
        server_wide: bool,
        cx: &mut Context<Self>,
    ) {
        if server_wide {
            self.mark_server_read(server, cx);
            return;
        }
        let entry = self.states.entry((server, channel.clone())).or_default();
        if manual_unread {
            entry.last_read_id = up_to_id.max(0);
            entry.manual_unread = true;
            entry.mention_count = mention_count.max(0);
            entry.session_divider_id = Some(entry.last_read_id);
        } else {
            entry.last_read_id = entry.last_read_id.max(up_to_id);
            entry.manual_unread = false;
            entry.mention_count = mention_count.max(0);
            if !entry.is_unread() {
                entry.session_divider_id = None;
            }
        }
        cx.emit(ReadStateEvent::ChannelChanged(server, channel.clone()));
        cx.notify();
    }

    pub fn remove_server(&mut self, server: ServerId, cx: &mut Context<Self>) {
        let before = self.states.len();
        self.states.retain(|(s, _), _| *s != server);
        if self.reading.as_ref().is_some_and(|(s, _)| *s == server) {
            self.reading = None;
        }
        if self.states.len() != before {
            cx.emit(ReadStateEvent::ServerChanged(server));
            cx.notify();
        }
    }

    pub fn reset_for_logout(&mut self, cx: &mut Context<Self>) {
        self.states.clear();
        self.reading = None;
        cx.emit(ReadStateEvent::Reset);
        cx.notify();
    }
}
