//! Channel-scoped commands: text-message send, history paging, message
//! search, retention edit, and owner-only history wipe.
//!
//! Each command builds and queues a single TCP packet for the matching
//! community connection. Responses arrive asynchronously as bus events
//! (`message_received`, `channel_history_received`,
//! `channel_pruned`, `channel_updated`, `channel_wipe_responded`,
//! `channel_wiped`) — see net/community.rs::route_packets.

use crate::api::CoreError;
use crate::net::connection::build_packet;
use crate::net::proto::*;
use crate::state;

async fn send_for_server(
    server_id: &str,
    pkt_type: packet::Type,
    payload: packet::Payload,
) -> Result<(), CoreError> {
    let state_arc = state::shared();
    let (write_tx, data) = {
        let s = state_arc.lock().await;
        let client = s.communities.get(server_id).ok_or_else(|| {
            CoreError::other(format!("Not connected to community {}", server_id))
        })?;
        let tx = client
            .connection_write_tx()
            .ok_or_else(|| CoreError::other("Community connection lost"))?;
        let pkt = build_packet(pkt_type, payload, None);
        (tx, pkt)
    };

    match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(CoreError::other("Connection closed")),
        Err(_) => Err(CoreError::other("Send timed out")),
    }
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct RequestChannelHistoryArgs {
    pub server_id: String,
    pub channel_id: String,
    /// 0 means most-recent; non-zero gets older messages for pagination.
    pub before_id: i64,
    pub limit: i32,
    /// Jump-to-message: fetch a window centered on this id (replaces the view).
    pub around_id: Option<i64>,
    /// Downward pagination: fetch messages newer than this id.
    pub after_id: Option<i64>,
}

pub async fn request_channel_history(args: RequestChannelHistoryArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let RequestChannelHistoryArgs {
            server_id,
            channel_id,
            before_id,
            limit,
            around_id,
            after_id,
        } = args;
        send_for_server(
            &server_id,
            packet::Type::ChannelHistoryReq,
            packet::Payload::ChannelHistoryReq(ChannelHistoryRequest {
                channel_id,
                before_id,
                limit,
                around_id: around_id.unwrap_or(0),
                after_id: after_id.unwrap_or(0),
            }),
        )
        .await
    })
    .await
}

/// Message search (spec 2026-10-14). Everything but `server_id` is
/// optional; the answer arrives as `message_search_received` with `seq`.
#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SearchMessagesArgs {
    pub server_id: String,
    /// Echoed back so the renderer can drop answers to superseded searches.
    pub seq: Option<u32>,
    /// Free text: words, "phrases", -excluded words.
    pub query: Option<String>,
    /// Empty / absent = every text channel the user can read.
    pub channel_ids: Option<Vec<String>>,
    /// Senders by account uid (every name they posted under).
    pub author_uids: Option<Vec<i64>>,
    /// Unix seconds; after inclusive, before exclusive.
    pub after: Option<i64>,
    pub before: Option<i64>,
    /// MessageSearchRequest.Has bits (file 1, image 2, video 4, audio 8,
    /// document 16, link 32).
    pub has: Option<u32>,
    /// "newest" (default) | "oldest" | "relevance"
    pub sort: Option<String>,
    /// Newest / oldest paging: the previous page's nextCursor.
    pub cursor: Option<i64>,
    /// Relevance paging: the previous page's nextOffset.
    pub offset: Option<i32>,
    pub limit: Option<i32>,
    /// Match words anywhere inside words ("abc" finds "xabcy"): a scan on
    /// the server, sorted newest first.
    pub match_within_words: Option<bool>,
    /// Filter to messages mentioning any of these user uids.
    pub mention_uids: Option<Vec<i64>>,
    /// Filter to messages mentioning any of these role ids.
    pub mention_role_ids: Option<Vec<i64>>,
    /// Filter to messages mentioning `@everyone` or `@here`.
    pub mentions_everyone: Option<bool>,
}

pub async fn search_messages(args: SearchMessagesArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let sort = match args.sort.as_deref() {
            Some("oldest") => message_search_request::Sort::Oldest,
            Some("relevance") => message_search_request::Sort::Relevance,
            _ => message_search_request::Sort::Newest,
        };
        send_for_server(
            &args.server_id,
            packet::Type::MessageSearchReq,
            packet::Payload::MessageSearchReq(MessageSearchRequest {
                seq: args.seq.unwrap_or(0),
                query: args.query.unwrap_or_default(),
                channel_ids: args.channel_ids.unwrap_or_default(),
                after: args.after.unwrap_or(0),
                before: args.before.unwrap_or(0),
                has: args.has.unwrap_or(0),
                sort: sort as i32,
                cursor: args.cursor.unwrap_or(0),
                offset: args.offset.unwrap_or(0),
                limit: args.limit.unwrap_or(0),
                match_within_words: args.match_within_words.unwrap_or(false),
                author_uids: args.author_uids.unwrap_or_default(),
                mention_uids: args.mention_uids.unwrap_or_default(),
                mention_role_ids: args.mention_role_ids.unwrap_or_default(),
                mentions_everyone: args.mentions_everyone.unwrap_or(false),
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct WipeChannelHistoryArgs {
    pub server_id: String,
    pub channel_id: String,
}

/// Owner-only: nuke every message and attachment in `channel_id`.
/// Server validates ownership, applies the wipe, replies with a
/// CHANNEL_WIPE_RES (deleted counts) and broadcasts a CHANNEL_WIPED to
/// every member so their local state drops the channel's history
/// without re-fetching. The IPC returns immediately after the packet
/// is queued — the result lands later as the `channel_wipe_responded`
/// bus event.
pub async fn wipe_channel_history(args: WipeChannelHistoryArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let WipeChannelHistoryArgs {
            server_id,
            channel_id,
        } = args;
        send_for_server(
            &server_id,
            packet::Type::ChannelWipeReq,
            packet::Payload::ChannelWipeReq(ChannelWipeRequest { channel_id }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct UpdateChannelRetentionArgs {
    pub server_id: String,
    pub channel_id: String,
    pub retention_days_text: i32,
    pub retention_days_image: i32,
    pub retention_days_video: i32,
    pub retention_days_document: i32,
    pub retention_days_audio: i32,
    /// Voice channels only: Opus bitrate in kbps, 0 = client default.
    /// None/undefined = leave unchanged (the wire field has explicit
    /// presence, so retention-only updates can't reset it).
    pub voice_bitrate_kbps: Option<i32>,
    /// Voice channels only: maximum user limit (0 = unlimited, 1..=100).
    /// None = leave unchanged.
    pub voice_user_limit: Option<i32>,
    /// Text channels: slowmode seconds (0 = off). None = leave unchanged.
    pub slowmode_seconds: Option<i32>,
    /// Text / Forum channels: the topic or forum guidelines ("" clears it). None = leave unchanged.
    pub topic: Option<String>,
    /// Text / Forum channels: default auto-archive duration in minutes. None = leave unchanged.
    pub default_auto_archive_minutes: Option<i32>,
    /// Forum channels: default post sort (0 = recent activity, 1 = creation date). None = leave unchanged.
    pub default_forum_sort: Option<i32>,
    /// Forum channels: require at least one tag per post. None = leave unchanged.
    pub require_forum_tag: Option<bool>,
}

/// MANAGE_CHANNELS edit. All five retention values are sent as a
/// snapshot; 0 means "keep forever". Voice bitrate rides along when
/// provided.
pub async fn update_channel_retention(args: UpdateChannelRetentionArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let UpdateChannelRetentionArgs {
            server_id,
            channel_id,
            retention_days_text,
            retention_days_image,
            retention_days_video,
            retention_days_document,
            retention_days_audio,
            voice_bitrate_kbps,
            voice_user_limit,
            slowmode_seconds,
            topic,
            default_auto_archive_minutes,
            default_forum_sort,
            require_forum_tag,
        } = args;
        send_for_server(
            &server_id,
            packet::Type::ChannelUpdateReq,
            packet::Payload::ChannelUpdateReq(ChannelUpdateRequest {
                channel_id,
                retention_days_text,
                retention_days_image,
                retention_days_video,
                retention_days_document,
                retention_days_audio,
                voice_bitrate_kbps,
                voice_user_limit,
                slowmode_seconds,
                topic,
                default_auto_archive_minutes,
                default_forum_sort,
                require_forum_tag,
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SendChannelMessageArgs {
    pub server_id: String,
    pub channel_id: String,
    pub message: String,
    /// Previously-uploaded attachment ids to bind to this message.
    /// Server verifies ownership, channel scope, and 'ready' status —
    /// anything that doesn't pass is silently dropped from the broadcast.
    /// PR4 only sends text; this stays in the contract so PR-attachments
    /// can light it up without an API change.
    pub attachment_ids: Option<Vec<i64>>,
    /// Client-generated UUID for optimistic-bubble dedup. Server echoes
    /// it in the broadcast so the sending client can match the real
    /// message back to its own optimistic placeholder.
    pub nonce: Option<String>,
    /// Id of the message being replied to (0/absent = not a reply). Server
    /// validates it points at a message in this channel, else stores 0.
    pub reply_to: Option<i64>,
    /// The channel's `encrypted` flag (from ChannelInfo): seal the body
    /// under the channel's epoch key and send only the placeholder in
    /// `content`. The server enforces the format either way.
    pub encrypted: Option<bool>,
    /// Encrypted channel: the real metadata + per-file key of each
    /// attachment in `attachment_ids` — sealed inside the envelope.
    pub encrypted_attachments: Option<Vec<EncryptedAttachmentArg>>,
}

/// Mirror of proto `EncryptedAttachmentMeta` with a base64 key.
#[cfg_attr(feature = "napi", napi_derive::napi(object))]
#[derive(Clone)]
pub struct EncryptedAttachmentArg {
    pub id: i64,
    pub key_b64: String,
    pub filename: String,
    pub mime: String,
    pub size_bytes: i64,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u32,
    pub placeholder: String,
    pub chunk_bytes: u32,
    pub thumbnail_sizes_mask: u32,
}

fn attachment_metas(args: Option<Vec<EncryptedAttachmentArg>>) -> Vec<crate::e2ee::channel_keys::AttachmentMeta> {
    args.unwrap_or_default()
        .into_iter()
        .map(|a| crate::e2ee::channel_keys::AttachmentMeta {
            id: a.id,
            key_b64: a.key_b64,
            filename: a.filename,
            mime: a.mime,
            size_bytes: a.size_bytes,
            width: a.width,
            height: a.height,
            duration_ms: a.duration_ms,
            placeholder: a.placeholder,
            chunk_bytes: a.chunk_bytes,
            thumbnail_sizes_mask: a.thumbnail_sizes_mask,
        })
        .collect()
}

pub async fn send_channel_message(args: SendChannelMessageArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();

        let SendChannelMessageArgs {
            server_id,
            channel_id,
            message,
            attachment_ids,
            nonce,
            reply_to,
            encrypted,
            encrypted_attachments,
        } = args;

        // Encrypted channel: seal before taking the lock (fetching the epoch
        // key can be a round-trip through the community server).
        let (message, envelope) = if encrypted.unwrap_or(false) {
            let metas = attachment_metas(encrypted_attachments);
            let wire = crate::e2ee::channel_keys::seal_message(&state_arc, &server_id, &channel_id, &message, &metas)
                .await
                .map_err(CoreError::other)?;
            (crate::e2ee::channel_keys::PLACEHOLDER.to_string(), wire)
        } else {
            (message, Vec::new())
        };

        let (write_tx, data) = {
            let s = state_arc.lock().await;
            let sender = s
                .username
                .clone()
                .ok_or_else(|| CoreError::other("Not authenticated"))?;
            let client = s.communities.get(&server_id).ok_or_else(|| {
                CoreError::other(format!("Not connected to community {}", server_id))
            })?;
            let tx = client
                .connection_write_tx()
                .ok_or_else(|| CoreError::other("Community connection lost"))?;
            use std::time::{SystemTime, UNIX_EPOCH};
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;

            // Stub attachment rows by id only; server replaces them with
            // authoritative entries before broadcast, so every other field
            // is irrelevant here.
            let attachments: Vec<Attachment> = attachment_ids
                .unwrap_or_default()
                .into_iter()
                .map(|id| Attachment {
                    id,
                    message_id: 0,
                    kind: 0,
                    filename: String::new(),
                    mime: String::new(),
                    size_bytes: 0,
                    url: String::new(),
                    position: 0,
                    created_at: 0,
                    purged_at: 0,
                    width: 0,
                    height: 0,
                    thumbnail_size_bytes: 0,
                    thumbnail_sizes_mask: 0,
                    duration_ms: 0,
                    encrypted: false,
                    placeholder: String::new(),
                })
                .collect();

            let pkt = build_packet(
                packet::Type::ChannelMsg,
                packet::Payload::ChannelMsg(ChannelMessage {
                    sender,
                    channel_id,
                    content: message,
                    timestamp,
                    id: 0, // server assigns on persist
                    attachments,
                    nonce: nonce.unwrap_or_default(),
                    edited_at: 0,
                    reply_to: reply_to.unwrap_or(0),
                    // Server-resolved on broadcast; never set by the client.
                    reply_to_sender: String::new(),
                    reply_to_content: String::new(),
                    reply_to_attachment_kinds: Vec::new(),
                    envelope,
                    reply_to_envelope: Vec::new(),
                    // Server-set from the sender's EMBED_LINKS; ignored if sent.
                    suppress_embeds: false,
                    sender_uid: 0,
                    reply_to_sender_uid: 0,
                    sealed_sender: String::new(),
                    reply_to_sealed_sender: String::new(),
                    thread_id: String::new(),
                    thread_name: String::new(),
                    thread_message_count: 0,
                    thread_last_activity_at: 0,
                    thread_archived: false,
                    thread_locked: false,
                    mentions_everyone: false,
                    mentioned_uids: Vec::new(),
                    mentioned_role_ids: Vec::new(),
                    reactions: Vec::new(),
                }),
                None,
            );
            (tx, pkt)
        };

        match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(CoreError::other("Connection closed")),
            Err(_) => Err(CoreError::other("Send timed out")),
        }
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct DeleteChannelMessageArgs {
    pub server_id: String,
    pub channel_id: String,
    pub message_id: i64,
}

/// Sends MESSAGE_DELETE_REQ over the community session for server_id.
/// The ack arrives as the `channel_message_delete_responded` event;
/// the broadcast (if successful) arrives as `channel_message_deleted`.
/// Server-side handler enforces self-or-can_delete_others.
pub async fn delete_channel_message(args: DeleteChannelMessageArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let DeleteChannelMessageArgs {
            server_id,
            channel_id,
            message_id,
        } = args;
        send_for_server(
            &server_id,
            packet::Type::MessageDeleteReq,
            packet::Payload::MessageDeleteReq(MessageDeleteReq {
                channel_id,
                message_id,
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct EditChannelMessageArgs {
    pub server_id: String,
    pub channel_id: String,
    pub message_id: i64,
    pub content: String,
    /// See SendChannelMessageArgs.encrypted.
    pub encrypted: Option<bool>,
    /// The message's existing encrypted attachments (an edit re-seals
    /// the whole body, so their metadata rides along again).
    pub encrypted_attachments: Option<Vec<EncryptedAttachmentArg>>,
}

/// Sends MESSAGE_EDIT_REQ over the community session. The ack arrives as
/// `channel_message_edit_responded`; on success the broadcast arrives as
/// `channel_message_edited`. Server enforces own-message-only.
pub async fn edit_channel_message(args: EditChannelMessageArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let EditChannelMessageArgs {
            server_id,
            channel_id,
            message_id,
            content,
            encrypted,
            encrypted_attachments,
        } = args;
        let (content, envelope) = if encrypted.unwrap_or(false) {
            let state_arc = state::shared();
            let metas = attachment_metas(encrypted_attachments);
            let wire = crate::e2ee::channel_keys::seal_message(&state_arc, &server_id, &channel_id, &content, &metas)
                .await
                .map_err(CoreError::other)?;
            (crate::e2ee::channel_keys::PLACEHOLDER.to_string(), wire)
        } else {
            (content, Vec::new())
        };
        send_for_server(
            &server_id,
            packet::Type::MessageEditReq,
            packet::Payload::MessageEditReq(MessageEditReq {
                channel_id,
                message_id,
                content,
                envelope,
            }),
        )
        .await
    })
    .await
}

// ── Channel management (MANAGE_CHANNELS) ─────────────────────────
//
// Results land as `channel_action_responded`; the authoritative list
// follows as a pushed `channel_list_updated` broadcast.

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct CreateChannelArgs {
    pub server_id: String,
    pub name: String,
    /// "text" | "voice" | "category"
    pub channel_type: String,
    /// Voice channels only. 0 = client default.
    pub voice_bitrate_kbps: i32,
    /// Voice channels only. 0 = unlimited, 1..=100.
    pub voice_user_limit: Option<i32>,
    /// Category to create the channel inside (end of its block).
    /// None/empty = end of the uncategorized area. Ignored for
    /// categories, which always append at the very end.
    pub category_id: Option<String>,
    /// Text channels: end-to-end encrypted, for good — it can't be
    /// changed after creation.
    pub encrypted: Option<bool>,
}

pub async fn create_channel(args: CreateChannelArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let CreateChannelArgs {
            server_id,
            name,
            channel_type,
            voice_bitrate_kbps,
            voice_user_limit,
            category_id,
            encrypted,
        } = args;
        let r#type = match channel_type.as_str() {
            "voice" => channel_info::Type::Voice,
            "category" => channel_info::Type::Category,
            "forum" => channel_info::Type::Forum,
            _ => channel_info::Type::Text,
        };
        send_for_server(
            &server_id,
            packet::Type::ChannelCreateReq,
            packet::Payload::ChannelCreateReq(ChannelCreateRequest {
                name,
                r#type: r#type as i32,
                voice_bitrate_kbps,
                voice_user_limit: voice_user_limit.unwrap_or(0),
                category_id: category_id.unwrap_or_default(),
                encrypted: encrypted.unwrap_or(false),
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct ReorderChannelsArgs {
    pub server_id: String,
    /// The complete new sidebar order (channels + categories). Must
    /// exactly match the server's current channel set or the reorder
    /// is rejected wholesale.
    pub channel_ids: Vec<String>,
}

pub async fn reorder_channels(args: ReorderChannelsArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let ReorderChannelsArgs {
            server_id,
            channel_ids,
        } = args;
        send_for_server(
            &server_id,
            packet::Type::ChannelReorderReq,
            packet::Payload::ChannelReorderReq(ChannelReorderRequest { channel_ids }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct RenameChannelArgs {
    pub server_id: String,
    pub channel_id: String,
    pub name: String,
}

pub async fn rename_channel(args: RenameChannelArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let RenameChannelArgs {
            server_id,
            channel_id,
            name,
        } = args;
        send_for_server(
            &server_id,
            packet::Type::ChannelRenameReq,
            packet::Payload::ChannelRenameReq(ChannelRenameRequest { channel_id, name }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetChannelOverwriteArgs {
    pub server_id: String,
    pub channel_id: String,
    /// "role" | "member"
    pub target_type: String,
    /// Role id (decimal string); empty for a member (see `target_uid`).
    pub target_id: String,
    /// Member targets: the member's uid (users by uid).
    pub target_uid: Option<i64>,
    pub allow: i64,
    pub deny: i64,
}

/// Permissions v2: set (or, with allow == deny == 0, clear) one
/// per-channel overwrite. Result arrives as channel_action_responded with
/// action "overwrite"; the server then re-pushes channel_list_updated
/// (with refreshed myPermissions) and channel_overwrites_received.
pub async fn set_channel_overwrite(args: SetChannelOverwriteArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let target_type = if args.target_type == "member" {
            channel_overwrite::TargetType::Member
        } else {
            channel_overwrite::TargetType::Role
        };
        send_for_server(
            &args.server_id,
            packet::Type::ChannelOverwriteSetReq,
            packet::Payload::ChannelOverwriteSetReq(ChannelOverwriteSetRequest {
                overwrite: Some(ChannelOverwrite {
                    channel_id: args.channel_id,
                    target_type: target_type as i32,
                    target_id: args.target_id,
                    allow: args.allow.max(0) as u64,
                    deny: args.deny.max(0) as u64,
                    target_uid: args.target_uid.unwrap_or(0),
                }),
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SyncChannelPermissionsArgs {
    pub server_id: String,
    /// A channel, or a category (= sync every channel under it).
    pub channel_id: String,
    /// The category the user agreed to sync with; the server refuses if
    /// the channel sits elsewhere by then (a failed / raced reorder).
    pub category_id: Option<String>,
}

/// Permissions v3: drop the channel's own overwrites so it follows its
/// category again. Result arrives as channel_action_responded with action
/// "sync"; the server re-pushes the channel list and the overwrites.
pub async fn sync_channel_permissions(args: SyncChannelPermissionsArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ChannelPermissionsSyncReq,
            packet::Payload::ChannelPermissionsSyncReq(ChannelPermissionsSyncRequest {
                channel_id: args.channel_id,
                category_id: args.category_id.unwrap_or_default(),
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetCategorySyncArgs {
    pub server_id: String,
    pub channel_id: String,
    pub enabled: bool,
}

/// Permissions v3: whether channels can follow this category's overwrites
/// (off = it only groups channels). Neither direction changes what any
/// channel allows. Result: channel_action_responded, action "category_sync".
pub async fn set_category_sync(args: SetCategorySyncArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::CategorySyncSetReq,
            packet::Payload::CategorySyncSetReq(CategorySyncSetRequest {
                channel_id: args.channel_id,
                enabled: args.enabled,
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct ListChannelOverwritesArgs {
    pub server_id: String,
    pub channel_id: String,
}

pub async fn list_channel_overwrites(args: ListChannelOverwritesArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ChannelOverwritesReq,
            packet::Payload::ChannelOverwritesReq(ChannelOverwritesRequest {
                channel_id: args.channel_id,
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct DeleteChannelArgs {
    pub server_id: String,
    pub channel_id: String,
}

pub async fn delete_channel(args: DeleteChannelArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let DeleteChannelArgs {
            server_id,
            channel_id,
        } = args;
        send_for_server(
            &server_id,
            packet::Type::ChannelDeleteReq,
            packet::Payload::ChannelDeleteReq(ChannelDeleteRequest { channel_id }),
        )
        .await
    })
    .await
}

// ── Threads & Forum Channels ─────────────────────────────────────

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct CreateThreadArgs {
    pub server_id: String,
    pub parent_channel_id: String,
    pub parent_message_id: Option<i64>,
    pub name: String,
    pub content: Option<String>,
    pub attachment_ids: Option<Vec<i64>>,
    pub tag_ids: Option<Vec<i64>>,
    pub auto_archive_minutes: Option<i32>,
    pub encrypted: Option<bool>,
    pub encrypted_attachments: Option<Vec<EncryptedAttachmentArg>>,
    pub nonce: Option<String>,
}

pub async fn create_thread(args: CreateThreadArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let CreateThreadArgs {
            server_id,
            parent_channel_id,
            parent_message_id,
            name,
            content,
            attachment_ids,
            tag_ids,
            auto_archive_minutes,
            encrypted,
            encrypted_attachments,
            nonce,
        } = args;
        let raw_content = content.unwrap_or_default();
        let has_initial = !raw_content.is_empty()
            || attachment_ids.as_ref().is_some_and(|v| !v.is_empty());
        let (final_content, envelope) = if has_initial && encrypted.unwrap_or(false) {
            // Note: starter message in an encrypted parent text channel uses parent_channel_id
            // keyring; wait — since the thread_id doesn't exist yet on client before create,
            // only plaintext starter messages or post-creation messages use thread_id AAD.
            // For E2EE text channels, the UI creates the thread (metadata only) and then sends
            // the first message with send_channel_message once the thread_id is returned!
            let state_arc = state::shared();
            let metas = attachment_metas(encrypted_attachments);
            let wire = crate::e2ee::channel_keys::seal_message(
                &state_arc,
                &server_id,
                &parent_channel_id,
                &raw_content,
                &metas,
            )
            .await
            .map_err(CoreError::other)?;
            (crate::e2ee::channel_keys::PLACEHOLDER.to_string(), wire)
        } else {
            (raw_content, Vec::new())
        };
        send_for_server(
            &server_id,
            packet::Type::ThreadCreateReq,
            packet::Payload::ThreadCreateReq(ThreadCreateRequest {
                parent_channel_id,
                parent_message_id: parent_message_id.unwrap_or(0),
                name,
                content: final_content,
                attachment_ids: attachment_ids.unwrap_or_default(),
                tag_ids: tag_ids.unwrap_or_default(),
                auto_archive_minutes: auto_archive_minutes.unwrap_or(0),
                envelope,
                nonce: nonce.unwrap_or_default(),
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct ListThreadsArgs {
    pub server_id: String,
    pub parent_channel_id: String,
    pub archived: bool,
    pub before_timestamp: Option<i64>,
    pub limit: Option<i32>,
    pub sort: Option<i32>,
    pub tag_ids: Option<Vec<i64>>,
    pub query: Option<String>,
}

pub async fn list_threads(args: ListThreadsArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ThreadListReq,
            packet::Payload::ThreadListReq(ThreadListRequest {
                parent_channel_id: args.parent_channel_id,
                archived: args.archived,
                before_timestamp: args.before_timestamp.unwrap_or(0),
                limit: args.limit.unwrap_or(50),
                sort: args.sort.unwrap_or(0),
                tag_ids: args.tag_ids.unwrap_or_default(),
                query: args.query.unwrap_or_default(),
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct UpdateThreadArgs {
    pub server_id: String,
    pub thread_id: String,
    pub name: Option<String>,
    pub archived: Option<bool>,
    pub locked: Option<bool>,
    pub pinned: Option<bool>,
    pub auto_archive_minutes: Option<i32>,
    pub replace_tags: Option<bool>,
    pub tag_ids: Option<Vec<i64>>,
}

pub async fn update_thread(args: UpdateThreadArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ThreadUpdateReq,
            packet::Payload::ThreadUpdateReq(ThreadUpdateRequest {
                thread_id: args.thread_id,
                name: args.name,
                archived: args.archived,
                locked: args.locked,
                pinned: args.pinned,
                auto_archive_minutes: args.auto_archive_minutes,
                replace_tags: args.replace_tags.unwrap_or(false),
                tag_ids: args.tag_ids.unwrap_or_default(),
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct DeleteThreadArgs {
    pub server_id: String,
    pub thread_id: String,
}

pub async fn delete_thread(args: DeleteThreadArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ThreadDeleteReq,
            packet::Payload::ThreadDeleteReq(ThreadDeleteRequest {
                thread_id: args.thread_id,
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct ThreadMembershipArgs {
    pub server_id: String,
    pub thread_id: String,
}

pub async fn join_thread(args: ThreadMembershipArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ThreadJoinReq,
            packet::Payload::ThreadJoinReq(ThreadMembershipRequest {
                thread_id: args.thread_id,
            }),
        )
        .await
    })
    .await
}

pub async fn leave_thread(args: ThreadMembershipArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ThreadLeaveReq,
            packet::Payload::ThreadLeaveReq(ThreadMembershipRequest {
                thread_id: args.thread_id,
            }),
        )
        .await
    })
    .await
}

pub async fn list_thread_members(args: ThreadMembershipArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ThreadMembersReq,
            packet::Payload::ThreadMembersReq(ThreadMembersRequest {
                thread_id: args.thread_id,
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct UpsertForumTagArgs {
    pub server_id: String,
    pub channel_id: String,
    pub id: i64,
    pub name: String,
    pub color: u32,
    pub emoji: Option<String>,
    pub moderated: bool,
}

pub async fn upsert_forum_tag(args: UpsertForumTagArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ForumTagUpsertReq,
            packet::Payload::ForumTagUpsertReq(ForumTagUpsertRequest {
                channel_id: args.channel_id,
                id: args.id,
                name: args.name,
                color: args.color,
                emoji: args.emoji.unwrap_or_default(),
                moderated: args.moderated,
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct DeleteForumTagArgs {
    pub server_id: String,
    pub channel_id: String,
    pub tag_id: i64,
}

pub async fn delete_forum_tag(args: DeleteForumTagArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ForumTagDeleteReq,
            packet::Payload::ForumTagDeleteReq(ForumTagDeleteRequest {
                channel_id: args.channel_id,
                tag_id: args.tag_id,
            }),
        )
        .await
    })
    .await
}

// ── Read cursors & typing indicators ─────────────────────────────

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct MarkChannelReadArgs {
    pub server_id: String,
    pub channel_id: String,
    pub up_to_id: i64,
    pub mark_unread: Option<bool>,
}

pub async fn mark_channel_read(args: MarkChannelReadArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ChannelMarkReadReq,
            packet::Payload::ChannelMarkReadReq(ChannelMarkReadRequest {
                channel_id: args.channel_id,
                up_to_id: args.up_to_id,
                mark_unread: args.mark_unread.unwrap_or(false),
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct MarkServerReadArgs {
    pub server_id: String,
}

pub async fn mark_server_read(args: MarkServerReadArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ServerMarkReadReq,
            packet::Payload::ServerMarkReadReq(ServerMarkReadRequest {}),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SendTypingStartArgs {
    pub server_id: String,
    pub channel_id: String,
}

pub async fn send_typing_start(args: SendTypingStartArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::TypingStart,
            packet::Payload::TypingStart(TypingStart {
                channel_id: args.channel_id,
            }),
        )
        .await
    })
    .await
}

// ── Message reactions ────────────────────────────────────────────

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct ToggleReactionArgs {
    pub server_id: String,
    pub channel_id: String,
    pub message_id: i64,
    pub emoji: String,
}

pub async fn toggle_reaction(args: ToggleReactionArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ReactionToggleReq,
            packet::Payload::ReactionToggleReq(ReactionToggleRequest {
                channel_id: args.channel_id,
                message_id: args.message_id,
                emoji: args.emoji,
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct RemoveReactionArgs {
    pub server_id: String,
    pub channel_id: String,
    pub message_id: i64,
    /// Empty with `target_uid == 0` clears all reactions on the message.
    pub emoji: String,
    /// 0 removes all reactions of `emoji`; >0 removes only that user's reaction.
    pub target_uid: i64,
}

pub async fn remove_reaction(args: RemoveReactionArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ReactionRemoveReq,
            packet::Payload::ReactionRemoveReq(ReactionRemoveRequest {
                channel_id: args.channel_id,
                message_id: args.message_id,
                emoji: args.emoji,
                target_uid: args.target_uid,
            }),
        )
        .await
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct FetchReactionUsersArgs {
    pub server_id: String,
    pub channel_id: String,
    pub message_id: i64,
    pub emoji: String,
}

pub async fn fetch_reaction_users(args: FetchReactionUsersArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::ReactionUsersReq,
            packet::Payload::ReactionUsersReq(ReactionUsersRequest {
                channel_id: args.channel_id,
                message_id: args.message_id,
                emoji: args.emoji,
            }),
        )
        .await
    })
    .await
}
