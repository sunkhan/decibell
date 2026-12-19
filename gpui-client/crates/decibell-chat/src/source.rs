//! What a [`MessageList`](crate::MessageList) shows and what it may ask for: a slice of the
//! model plus a few capabilities. A server text channel and a DM conversation differ only here.

use decibell_model::chat::{Message, MessageSlice, ReactionUsersList};
use decibell_model::{ChannelId, Model, ServerId, Uid, actions};
use gpui::{App, Entity, SharedString, Task};

/// How a jump to a message starts.
pub enum Jump {
    /// The row is in the slice: land now.
    Loaded,
    /// A window around it is being fetched: land on the commit that holds it. The task ends
    /// with `Some(false)` / `None` when it never came (deleted, or no answer).
    Fetching(Task<Option<bool>>),
    /// A window around it is on its way already.
    Waiting,
    /// Nothing to do (no such channel).
    Refused,
}

/// See the module doc.
pub trait ListSource: 'static {
    fn slice(&self, cx: &mut App) -> Entity<MessageSlice>;
    /// The community, for nicknames and the roster; `None` in a DM.
    fn server(&self) -> Option<ServerId>;
    /// The channel (or thread) id; `None` in a DM.
    fn channel(&self) -> Option<&ChannelId> {
        None
    }
    /// The list neared its top / its bottom while windowed. `Some(false)` from the task: the
    /// request got no answer (look at the edges again later).
    fn load_older(&self, cx: &mut App) -> Option<Task<Option<bool>>>;
    fn load_newer(&self, cx: &mut App) -> Option<Task<Option<bool>>>;
    /// Drop the window and reload the newest page.
    fn jump_to_present(&self, cx: &mut App);
    fn jump_to_message(&self, id: i64, cx: &mut App) -> Jump;
    fn jump_landed(&self, cx: &mut App);
    /// The local user may delete other people's messages here.
    fn can_delete_others(&self, cx: &App) -> bool;
    /// Save an edit: `None` when there is nothing to send (the text didn't change), else the
    /// send's outcome ([`crate::EditSent`]).
    fn edit(&self, id: i64, content: &str, cx: &mut App) -> Option<crate::EditSent>;
    fn delete(&self, id: i64, cx: &mut App);
    /// A message this source draws as a notice card instead of a bubble (the DM pane's legacy
    /// refusal rows). Asked when the row is laid out; none by default.
    fn notice(&self, _message: &Message, _cx: &App) -> Option<crate::row::RowNotice> {
        None
    }
    /// Whether messages in this source can be marked as unread from the context menu.
    fn can_mark_unread(&self) -> bool {
        false
    }
    /// Marks the stream unread starting at `message_id` (moves read cursor just before it).
    fn mark_unread(&self, _message_id: i64, _cx: &mut App) {}
    /// If set, draws the horizontal `"NEW"` unread divider above the first message with
    /// `id > divider_after`.
    fn unread_divider_after(&self, _cx: &App) -> Option<i64> {
        None
    }
    /// Whether the local user may add new emoji reactions in this view.
    fn can_add_reactions(&self, _cx: &App) -> bool {
        false
    }
    /// Whether the local user may remove other members' reactions or clear reactions.
    fn can_manage_reactions(&self, _cx: &App) -> bool {
        false
    }
    /// Whether the Reactions Inspector modal can fetch reactor lists here (community channels).
    fn can_view_reaction_users(&self) -> bool {
        false
    }
    /// Toggle the local user's emoji reaction on `message_id`.
    fn toggle_reaction(&self, _message_id: i64, _emoji: SharedString, _cx: &mut App) {}
    /// Moderator action: remove one user's reaction, all reactions of `emoji`, or all reactions (`emoji == ""`).
    fn remove_reaction(&self, _message_id: i64, _emoji: SharedString, _target_uid: Option<Uid>, _cx: &mut App) {}
    /// Fetch reactor user lists for a message (`emoji == ""` fetches all groups).
    fn fetch_reaction_users(&self, _message_id: i64, _emoji: SharedString, _cx: &mut App) -> Option<Task<Option<ReactionUsersList>>> {
        None
    }
}

/// A server text channel (`ChatPanel`).
pub struct ChannelSource {
    pub server: ServerId,
    pub channel: ChannelId,
}

impl ListSource for ChannelSource {
    fn slice(&self, cx: &mut App) -> Entity<MessageSlice> {
        let model = Model::global(cx).clone();
        let own = model.auth.read(cx).uid;
        let encrypted = model
            .community(self.server, cx)
            .and_then(|community| {
                let channels = community.channels.read(cx);
                if let Some(ch) = channels.get(&self.channel) {
                    return Some(ch.encrypted);
                }
                let parent = community.threads.read(cx).parent_channel_of(&self.channel).cloned()?;
                channels.get(&parent).map(|ch| ch.encrypted)
            })
            .unwrap_or(false);
        model.chat.channels.update(cx, |cache, cx| cache.ensure(self.server, &self.channel, own, encrypted, cx))
    }

    fn server(&self) -> Option<ServerId> {
        Some(self.server)
    }

    fn channel(&self) -> Option<&ChannelId> {
        Some(&self.channel)
    }

    fn load_older(&self, cx: &mut App) -> Option<Task<Option<bool>>> {
        actions::chat::load_older(self.server, self.channel.clone(), cx)
    }

    fn load_newer(&self, cx: &mut App) -> Option<Task<Option<bool>>> {
        actions::chat::load_newer(self.server, self.channel.clone(), cx)
    }

    fn jump_to_present(&self, cx: &mut App) {
        actions::chat::jump_to_present(self.server, self.channel.clone(), cx);
    }

    fn jump_to_message(&self, id: i64, cx: &mut App) -> Jump {
        match actions::chat::jump_to_message(self.server, self.channel.clone(), id, cx) {
            Some(actions::chat::JumpStart::Loaded) => Jump::Loaded,
            Some(actions::chat::JumpStart::Fetching(task)) => Jump::Fetching(task),
            Some(actions::chat::JumpStart::AlreadyFetching) => Jump::Waiting,
            None => Jump::Refused,
        }
    }

    fn jump_landed(&self, cx: &mut App) {
        actions::chat::jump_landed(self.server, &self.channel, cx);
    }

    fn can_delete_others(&self, cx: &App) -> bool {
        actions::chat::can_delete_others(self.server, cx)
    }

    fn edit(&self, id: i64, content: &str, cx: &mut App) -> Option<crate::EditSent> {
        actions::chat::edit_message(self.server, self.channel.clone(), id, content, cx)
    }

    fn delete(&self, id: i64, cx: &mut App) {
        actions::chat::delete_message(self.server, self.channel.clone(), id, cx);
    }

    fn can_mark_unread(&self) -> bool {
        true
    }

    fn mark_unread(&self, id: i64, cx: &mut App) {
        actions::notifications::mark_channel_unread(self.server, self.channel.clone(), id, cx);
    }

    fn unread_divider_after(&self, cx: &App) -> Option<i64> {
        cx.try_global::<Model>()
            .and_then(|model| model.read_state.read(cx).session_divider_id(self.server, &self.channel))
    }

    fn can_add_reactions(&self, cx: &App) -> bool {
        actions::chat::can_add_reactions(self.server, &self.channel, cx)
    }

    fn can_manage_reactions(&self, cx: &App) -> bool {
        actions::chat::can_manage_reactions(self.server, &self.channel, cx)
    }

    fn can_view_reaction_users(&self) -> bool {
        true
    }

    fn toggle_reaction(&self, message_id: i64, emoji: SharedString, cx: &mut App) {
        actions::chat::toggle_reaction(self.server, self.channel.clone(), message_id, emoji, cx);
    }

    fn remove_reaction(&self, message_id: i64, emoji: SharedString, target_uid: Option<Uid>, cx: &mut App) {
        actions::chat::remove_reaction(self.server, self.channel.clone(), message_id, emoji, target_uid, cx);
    }

    fn fetch_reaction_users(&self, message_id: i64, emoji: SharedString, cx: &mut App) -> Option<Task<Option<ReactionUsersList>>> {
        actions::chat::fetch_reaction_users(self.server, self.channel.clone(), message_id, emoji, cx)
    }
}
