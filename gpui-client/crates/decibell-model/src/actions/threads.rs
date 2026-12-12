//! Threads & Forum channel actions: opening/closing threads, CRUD, membership, and forum tags.

use decibell_core::api::channels::{
    self, CreateThreadArgs, DeleteForumTagArgs, DeleteThreadArgs, ListThreadsArgs, ThreadMembershipArgs,
    UpdateThreadArgs, UpsertForumTagArgs,
};
use gpui::App;

use crate::Model;
use crate::call::call;
use crate::events::chat::channel_encrypted;
use crate::ids::{ChannelId, ServerId};
use crate::stores::navigation::ActiveView;

/// Open a thread (in a text channel or a forum channel) and fetch its joined members.
pub fn open_thread(server: ServerId, parent_channel: ChannelId, thread_id: ChannelId, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    model.nav.update(cx, |nav, cx| {
        if nav.active_server != Some(server) {
            nav.set_active_server(Some(server), cx);
        }
        nav.set_active_view(ActiveView::Server, cx);
        nav.open_thread(parent_channel, thread_id.clone(), cx);
    });
    fetch_thread_members(server, thread_id, cx);
}

/// Close the currently open thread / forum post, returning to the parent channel
/// (at its preserved scroll position).
pub fn close_thread(cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    model.nav.update(cx, |nav, cx| nav.close_thread(cx));
}

pub struct NewThreadRequest {
    pub server: ServerId,
    pub parent_channel: ChannelId,
    pub parent_message_id: Option<i64>,
    pub name: String,
    pub content: Option<String>,
    pub attachment_ids: Vec<i64>,
    pub tag_ids: Vec<i64>,
    pub auto_archive_minutes: Option<i32>,
}

/// Create a new thread in a text channel or a new post in a forum channel.
/// The answer arrives via `CoreEvent::ThreadCreateResponded` and `CoreEvent::ThreadCreated`.
pub fn create_thread(req: NewThreadRequest, cx: &mut App) {
    let encrypted = cx
        .try_global::<Model>()
        .is_some_and(|m| channel_encrypted(m, req.server, &req.parent_channel, cx));
    let args = CreateThreadArgs {
        server_id: req.server.wire(),
        parent_channel_id: req.parent_channel.to_string(),
        parent_message_id: req.parent_message_id,
        name: req.name,
        content: req.content,
        attachment_ids: (!req.attachment_ids.is_empty()).then_some(req.attachment_ids),
        tag_ids: (!req.tag_ids.is_empty()).then_some(req.tag_ids),
        auto_archive_minutes: req.auto_archive_minutes,
        encrypted: Some(encrypted),
        encrypted_attachments: None,
        nonce: None,
    };
    call(cx, channels::create_thread(args), |result, cx| {
        if let Err(e) = result {
            if let Some(model) = cx.try_global::<Model>().cloned() {
                model
                    .toasts
                    .update(cx, |t, cx| t.error("Couldn't create thread", Some(e.plain()), cx));
            }
        }
    });
}

/// Fetch a page of active or archived threads / forum posts for `parent_channel`.
pub fn list_threads(
    server: ServerId,
    parent_channel: ChannelId,
    archived: bool,
    sort: i32,
    tag_ids: Vec<i64>,
    query: Option<String>,
    cx: &mut App,
) {
    let args = ListThreadsArgs {
        server_id: server.wire(),
        parent_channel_id: parent_channel.to_string(),
        archived,
        before_timestamp: None,
        limit: Some(50),
        sort: Some(sort),
        tag_ids: (!tag_ids.is_empty()).then_some(tag_ids),
        query,
    };
    call(cx, channels::list_threads(args), |result, _| {
        if let Err(e) = result {
            log::debug!("list_threads: {e}");
        }
    });
}

pub struct EditThreadRequest {
    pub server: ServerId,
    pub thread_id: ChannelId,
    pub name: Option<String>,
    pub archived: Option<bool>,
    pub locked: Option<bool>,
    pub pinned: Option<bool>,
    pub auto_archive_minutes: Option<i32>,
    pub replace_tags: bool,
    pub tag_ids: Vec<i64>,
}

/// Update thread metadata (rename, archive/unarchive, lock/unlock, pin/unpin, tags).
pub fn update_thread(req: EditThreadRequest, cx: &mut App) {
    let args = UpdateThreadArgs {
        server_id: req.server.wire(),
        thread_id: req.thread_id.to_string(),
        name: req.name,
        archived: req.archived,
        locked: req.locked,
        pinned: req.pinned,
        auto_archive_minutes: req.auto_archive_minutes,
        replace_tags: Some(req.replace_tags),
        tag_ids: req.replace_tags.then_some(req.tag_ids),
    };
    call(cx, channels::update_thread(args), |result, cx| {
        if let Err(e) = result {
            if let Some(model) = cx.try_global::<Model>().cloned() {
                model
                    .toasts
                    .update(cx, |t, cx| t.error("Couldn't update thread", Some(e.plain()), cx));
            }
        }
    });
}

/// Permanently delete a thread or forum post.
pub fn delete_thread(server: ServerId, thread_id: ChannelId, cx: &mut App) {
    let args = DeleteThreadArgs {
        server_id: server.wire(),
        thread_id: thread_id.to_string(),
    };
    call(cx, channels::delete_thread(args), |result, cx| {
        if let Err(e) = result {
            if let Some(model) = cx.try_global::<Model>().cloned() {
                model
                    .toasts
                    .update(cx, |t, cx| t.error("Couldn't delete thread", Some(e.plain()), cx));
            }
        }
    });
}

/// Subscribe to / join a thread (keeps it pinned under its parent text channel in the sidebar).
pub fn join_thread(server: ServerId, thread_id: ChannelId, cx: &mut App) {
    let args = ThreadMembershipArgs {
        server_id: server.wire(),
        thread_id: thread_id.to_string(),
    };
    call(cx, channels::join_thread(args), |result, _| {
        if let Err(e) = result {
            log::debug!("join_thread: {e}");
        }
    });
}

/// Leave / unsubscribe from a thread.
pub fn leave_thread(server: ServerId, thread_id: ChannelId, cx: &mut App) {
    let args = ThreadMembershipArgs {
        server_id: server.wire(),
        thread_id: thread_id.to_string(),
    };
    call(cx, channels::leave_thread(args), |result, _| {
        if let Err(e) = result {
            log::debug!("leave_thread: {e}");
        }
    });
}

/// Fetch the uids of all members joined to `thread_id`.
pub fn fetch_thread_members(server: ServerId, thread_id: ChannelId, cx: &mut App) {
    let args = ThreadMembershipArgs {
        server_id: server.wire(),
        thread_id: thread_id.to_string(),
    };
    call(cx, channels::list_thread_members(args), |result, _| {
        if let Err(e) = result {
            log::debug!("list_thread_members: {e}");
        }
    });
}

/// Create (`id == 0`) or update (`id > 0`) a custom tag on a forum channel.
pub fn upsert_forum_tag(
    server: ServerId,
    channel_id: ChannelId,
    id: i64,
    name: String,
    color: u32,
    emoji: String,
    moderated: bool,
    cx: &mut App,
) {
    let args = UpsertForumTagArgs {
        server_id: server.wire(),
        channel_id: channel_id.to_string(),
        id,
        name,
        color,
        emoji: (!emoji.is_empty()).then_some(emoji),
        moderated,
    };
    call(cx, channels::upsert_forum_tag(args), |result, cx| {
        if let Err(e) = result {
            if let Some(model) = cx.try_global::<Model>().cloned() {
                model
                    .toasts
                    .update(cx, |t, cx| t.error("Couldn't save forum tag", Some(e.plain()), cx));
            }
        }
    });
}

/// Delete a custom tag from a forum channel.
pub fn delete_forum_tag(server: ServerId, channel_id: ChannelId, tag_id: i64, cx: &mut App) {
    let args = DeleteForumTagArgs {
        server_id: server.wire(),
        channel_id: channel_id.to_string(),
        tag_id,
    };
    call(cx, channels::delete_forum_tag(args), |result, cx| {
        if let Err(e) = result {
            if let Some(model) = cx.try_global::<Model>().cloned() {
                model
                    .toasts
                    .update(cx, |t, cx| t.error("Couldn't delete forum tag", Some(e.plain()), cx));
            }
        }
    });
}
