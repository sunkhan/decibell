//! Events: the one seam between the core and a client's UI.
//!
//! The host installs an [`EventSink`] once ([`install_sink`]) and every core
//! thread reaches the UI through it, on three channels:
//!   - [`EventSink::event`]: a named event, typed as a [`CoreEvent`] (one
//!     variant per name constant below, carrying the payload struct). The
//!     `emit_*` helpers build them; nothing emits an untyped event. The napi
//!     sink turns one into Tauri's `app.emit(name, payload)` shape with
//!     [`CoreEvent::to_json`] and wraps it in the `{name, payload}` envelope
//!     the renderer-side `listen(name, handler)` shim reads; a native client
//!     matches on the variant.
//!   - [`send_stream_frame`]: encoded video frames, binary, filtered here by
//!     who is on screen (`STREAM_FRAME_SINKS`); the sink owns the queueing and
//!     shedding.
//!   - [`emit_stream_thumbnail_updated`]: per-stream JPEG thumbnails, binary.
//!
//! Until a sink is installed (very early startup) every emit is a no-op.
//! Unit tests install a recording sink (`events::testing`) to see them.
//!
//! Event name constants live alongside the helpers so call sites get
//! one canonical string per event (compile-time typo check);
//! `events/core_event.rs` maps each to its variant and payload, and
//! `tests/golden/events.json` pins the JSON of every one.

use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

mod core_event;
pub use core_event::CoreEvent;

#[cfg(test)]
mod golden_tests;
#[cfg(test)]
pub mod testing;

/// Where events go. Implemented by the host: the Electron addon's napi sink
/// (three ThreadsafeFunctions). Every method is called from core threads —
/// tokio workers, network receivers, the voice / video receive threads,
/// capture and encoder threads — and must not block.
pub trait EventSink: Send + Sync + 'static {
    /// A named UI event. [`CoreEvent::to_json`] gives its wire name and
    /// JSON payload (`Value::Null` for the payload-less ones).
    fn event(&self, event: CoreEvent);
    /// A whole, decrypted, encoded frame of a watched stream (or our own
    /// preview) whose key a UI subscriber wants (`is_stream_frame_sink`,
    /// already checked). Called on the video receive / encoder threads. The
    /// sink owns its queueing and shedding, and sets
    /// [`StreamFrame::discontinuity`] on the next frame for a key it shed one
    /// of.
    fn stream_frame(&self, frame: StreamFrame);
    /// A stream's JPEG thumbnail.
    fn stream_thumbnail(&self, thumb: StreamThumbnail);
    /// `key` stopped being a frame sink (`set_stream_frame_sink(key, false)`):
    /// forget its shedding state — a pending discontinuity is moot once
    /// nobody displays the stream, the next subscriber starts on a keyframe
    /// gate anyway. Not called by `clear_stream_frame_sinks`.
    fn stream_frame_sink_removed(&self, _key: &str) {}
}

static SINK: OnceLock<Arc<dyn EventSink>> = OnceLock::new();

/// Install the event sink. Once per process (the addon's `init`); a later
/// call is ignored and returns false, as a second install of the old
/// ThreadsafeFunctions was.
pub fn install_sink(sink: Arc<dyn EventSink>) -> bool {
    SINK.set(sink).is_ok()
}

fn sink() -> Option<&'static Arc<dyn EventSink>> {
    SINK.get()
}

// ── Stream frames ─────────────────────────────────────────────────
// Encoded video frames don't go through the JSON events — at 60 fps with
// 30 KB frames per watcher that's 1.8 MB/s of base64 + JSON.parse work
// per stream. They reach the sink as raw bytes plus a small metadata bag,
// so the renderer's WebCodecs decoder gets the bitstream directly.

/// Owned binary payload handed to [`EventSink::stream_frame`]. The bytes are
/// owned so a sink can pass the allocation on without a copy: `data` is the
/// buffer the frame was reassembled (or encoded) in, from the frame pool when
/// the host enabled it (`media::frame_pool`; dropping it returns it there),
/// else a plain `Vec` that `FrameBuf::into_vec` hands back as is (the napi
/// sink gives it to V8 as a real Uint8Array view).
pub struct StreamFrame {
    /// The streamer's media key: their uid in decimal (ours for the
    /// self-preview). Shared by all of a stream's frames.
    pub key: Arc<str>,
    pub codec: u8,
    pub keyframe: bool,
    pub timestamp: i64,
    pub data: crate::media::frame_pool::FrameBuf,
    pub description: Option<Vec<u8>>,
    /// Set by the sink (callers pass `false`): an earlier frame for this
    /// streamer was shed by the sink's bounded queue, so this one's
    /// reference chain is broken. The renderer gates deltas on the next
    /// keyframe and asks the streamer for one.
    pub discontinuity: bool,
}

// ── Stream frame sinks ──
// Usernames the renderer currently has at least one stream-frame
// subscriber for (preload `streamFrames.subscribe` ref-counts per username
// and toggles this through `set_stream_frame_sink`). Frames for anyone else
// would cross native → main → IPC → renderer only to be discarded in the
// preload, so `send_stream_frame` drops them here, and the encoder threads
// skip even copying their self-preview bytes when nobody displays them.
// Not a security filter — that's media::WATCHED_STREAMS (the server-side
// watch); this one only tracks who is on screen. Lock-free reads on the
// per-frame hot path.
static STREAM_FRAME_SINKS: OnceLock<arc_swap::ArcSwap<std::collections::HashSet<String>>> =
    OnceLock::new();

fn stream_frame_sinks() -> &'static arc_swap::ArcSwap<std::collections::HashSet<String>> {
    STREAM_FRAME_SINKS
        .get_or_init(|| arc_swap::ArcSwap::from_pointee(std::collections::HashSet::new()))
}

/// Whether a renderer subscriber currently wants `username`'s frames.
pub fn is_stream_frame_sink(username: &str) -> bool {
    stream_frame_sinks().load().contains(username)
}

/// Writers of STREAM_FRAME_SINKS hold this: each is a load-clone-store, so two
/// at once (subscribe / unsubscribe from different threads) could lose one's
/// change. Readers stay lock-free.
static STREAM_FRAME_SINKS_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Add / remove `username` as a frame sink. Writers are rare (subscribe /
/// unsubscribe), so the copy-on-write clone is fine.
pub fn set_stream_frame_sink(username: &str, enabled: bool) {
    let _w = STREAM_FRAME_SINKS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let sinks = stream_frame_sinks();
    let cur = sinks.load();
    if cur.contains(username) == enabled {
        return;
    }
    let mut next = (**cur).clone();
    if enabled {
        next.insert(username.to_string());
    } else {
        next.remove(username);
        // A pending discontinuity mark is moot once nobody displays the
        // stream — the next subscriber starts on a keyframe gate anyway.
        if let Some(sink) = sink() {
            sink.stream_frame_sink_removed(username);
        }
    }
    sinks.store(std::sync::Arc::new(next));
}

/// Drop every sink (renderer (re)load: its subscribers are gone).
pub fn clear_stream_frame_sinks() {
    let _w = STREAM_FRAME_SINKS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    stream_frame_sinks().store(std::sync::Arc::new(std::collections::HashSet::new()));
}

/// Push an encoded video frame to the UI. Safe from any thread.
/// Drops silently if no event sink is installed yet (the renderer's video
/// receive thread starts before `init` installs it in rare ordering — fine,
/// no frames are flowing yet), or if no renderer subscriber wants this
/// username's frames (see STREAM_FRAME_SINKS).
pub fn send_stream_frame(frame: StreamFrame) {
    let Some(sink) = sink() else {
        return;
    };
    if !is_stream_frame_sink(&frame.key) {
        return;
    }
    // The `stream-dump` feature: DECIBELL_STREAM_DUMP records the stream as it arrived (before the sink's shedding).
    #[cfg(feature = "stream-dump")]
    crate::media::stream_dump::record(
        &frame.key,
        frame.codec,
        frame.keyframe,
        &frame.data,
        frame.description.as_deref(),
    );
    sink.stream_frame(frame);
}

// ── Mic input level gate ──
// `voice_input_level` is only consumed by Settings → Audio's meter, which
// turns this on while mounted. Off by default so a voice session doesn't
// push ~16 events/s through the JSON bus and IPC for nobody.
static INPUT_LEVEL_REPORTING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn input_level_reporting_enabled() -> bool {
    INPUT_LEVEL_REPORTING.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_input_level_reporting(enabled: bool) {
    INPUT_LEVEL_REPORTING.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

// ── Stream thumbnails ─────────────────────────────────────────────
// Per-stream JPEG thumbnails (one every few seconds per active stream
// the user isn't watching) used to ride the JSON bus base64-encoded as
// a `data:image/jpeg;base64,…` URL. That cost ~33% inflation on every
// payload and forced two encode/decode passes per thumbnail (Rust
// base64 encode + Chromium image decode). They reach the sink as raw
// bytes now (the napi sink: a Node Buffer on a dedicated TSFN) so the
// renderer can wrap them in a blob: URL with no transcoding.

/// Owned binary payload handed to [`EventSink::stream_thumbnail`].
pub struct StreamThumbnail {
    pub owner_username: String,
    pub owner_uid: i64,
    pub data: Vec<u8>,
}

/// Send an event. Safe to call from any thread (including std::thread
/// workers — capture, encode, network receivers). Never blocks: the sink
/// drops what it can't queue (the napi sink: NonBlocking). For the named
/// events this is fine; encoded-video frames bypass it entirely. Callers
/// normally go through the `emit_*` helpers below.
pub fn emit(event: CoreEvent) {
    let Some(sink) = sink() else {
        // No sink yet (very early startup, before init). Drop the event
        // silently.
        return;
    };
    sink.event(event);
}

// ── Event name constants ──────────────────────────────────────────
// Ported as needed from tauri-client/src-tauri/src/events/mod.rs.
// New names land here when their emitting commands port over.

pub const CONNECTION_LOST: &str = "connection_lost";
pub const CONNECTION_RESTORED: &str = "connection_restored";
/// A connect attempt the core made on its own failed (central's reconnect, a
/// community's first connect or reconnect): why, and when it tries again.
pub const CONNECT_FAILED: &str = "connect_failed";
pub const LOGIN_SUCCEEDED: &str = "login_succeeded";
/// A user changed their username (uid design, stage 5): ours (`self`)
/// after `rename_account`, anyone else's from central's USER_RENAMED.
pub const USER_RENAMED: &str = "user_renamed";
/// A user's picture changed: central's AVATAR_CHANGED, or our own upload.
pub const AVATAR_CHANGED: &str = "avatar_changed";
pub const LOGIN_FAILED: &str = "login_failed";
pub const REGISTER_RESPONDED: &str = "register_responded";
pub const LOGGED_OUT: &str = "logged_out";
pub const DEVICES_CHANGED: &str = "devices_changed";
pub const SESSION_TOKEN_UPDATED: &str = "session_token_updated";
pub const SERVER_LIST_RECEIVED: &str = "server_list_received";
pub const MEMBERSHIPS_RECEIVED: &str = "memberships_received";
/// Another device of the account joined a community (MEMBERSHIP_ADDED).
pub const MEMBERSHIP_ADDED: &str = "membership_added";
/// One of the account's memberships ended while this device wasn't in a session
/// with it (MEMBERSHIP_REMOVED, a19).
pub const MEMBERSHIP_REMOVED: &str = "membership_removed";
pub const COMMUNITY_AUTH_RESPONDED: &str = "community_auth_responded";
pub const MESSAGE_RECEIVED: &str = "message_received";
pub const CHANNEL_HISTORY_RECEIVED: &str = "channel_history_received";
pub const CHANNEL_PRUNED: &str = "channel_pruned";
pub const CHANNEL_UPDATED: &str = "channel_updated";
pub const CHANNEL_WIPE_RESPONDED: &str = "channel_wipe_responded";
pub const CHANNEL_WIPED: &str = "channel_wiped";
pub const USER_LIST_UPDATED: &str = "user_list_updated";
pub const PRESENCE_DELTA: &str = "presence_delta";
pub const OWN_PRESENCE: &str = "own_presence";
/// This device's locally detected activity changed (optimistic update before central's OWN_PRESENCE echo).
pub const LOCAL_ACTIVITY_CHANGED: &str = "local_activity_changed";
/// The system went idle past the subscribed threshold, or input resumed
/// (`system_idle::subscribe`; Wayland's ext-idle-notify).
pub const SYSTEM_IDLE_CHANGED: &str = "system_idle_changed";
/// An audio device was added or removed, or a default device changed; only
/// while a client subscribed (`media::device_watch`). No payload: the client
/// lists the devices again.
pub const AUDIO_DEVICES_CHANGED: &str = "audio_devices_changed";
pub const FRIEND_LIST_RECEIVED: &str = "friend_list_received";
pub const FRIEND_ACTION_RESPONDED: &str = "friend_action_responded";
pub const MEMBER_LIST_RECEIVED: &str = "member_list_received";
pub const MOD_ACTION_RESPONDED: &str = "mod_action_responded";
pub const CHANNEL_MESSAGE_REJECTED: &str = "channel_message_rejected";
pub const MEMBERSHIP_REVOKED: &str = "membership_revoked";
pub const ROLE_LIST_RECEIVED: &str = "role_list_received";
pub const MEMBER_UPSERT: &str = "member_upsert";
pub const MEMBER_REMOVE: &str = "member_remove";
pub const BAN_LIST_RECEIVED: &str = "ban_list_received";
pub const SERVER_META_UPDATED: &str = "server_meta_updated";
pub const SERVER_UPDATE_RESPONDED: &str = "server_update_responded";
pub const AUDIT_LOG_RECEIVED: &str = "audit_log_received";
pub const MEMBER_SEARCH_RECEIVED: &str = "member_search_received";
pub const MESSAGE_SEARCH_RECEIVED: &str = "message_search_received";
pub const STORAGE_INFO_RECEIVED: &str = "storage_info_received";
pub const VOICE_FORCE_NOTIFY: &str = "voice_force_notify";
pub const CHANNEL_OVERWRITES_RECEIVED: &str = "channel_overwrites_received";
pub const ROLE_ACTION_RESPONDED: &str = "role_action_responded";
pub const CHANNEL_LIST_UPDATED: &str = "channel_list_updated";
pub const CHANNEL_ACTION_RESPONDED: &str = "channel_action_responded";
pub const INVITE_LIST_RECEIVED: &str = "invite_list_received";
pub const INVITE_CREATE_RESPONDED: &str = "invite_create_responded";
pub const INVITE_REVOKE_RESPONDED: &str = "invite_revoke_responded";
pub const VOICE_PRESENCE_UPDATED: &str = "voice_presence_updated";
pub const VOICE_STATE_CHANGED: &str = "voice_state_changed";
pub const HOTKEY_ACTION: &str = "hotkey_action";
pub const HOTKEYS_STATUS: &str = "hotkeys_status";
pub const VOICE_USER_SPEAKING: &str = "voice_user_speaking";
pub const VOICE_USER_WHISPERING: &str = "voice_user_whispering";
pub const VOICE_MUTED_SPEAKING: &str = "voice_muted_speaking";
pub const VOICE_STUDIO_MODE: &str = "voice_studio_mode";
pub const VOICE_USER_STUDIO_MODE: &str = "voice_user_studio_mode";
pub const VOICE_ENGINE_STATE: &str = "voice_engine_state";
pub const VOICE_USER_STATE_CHANGED: &str = "voice_user_state_changed";
pub const VOICE_INPUT_LEVEL: &str = "voice_input_level";
pub const VOICE_PING_UPDATED: &str = "voice_ping_updated";
pub const VOICE_CONNECTION_STATS: &str = "voice_connection_stats";
pub const VOICE_ERROR: &str = "voice_error";
pub const STREAM_PRESENCE_UPDATED: &str = "stream_presence_updated";
// stream_thumbnail_updated removed — thumbnails ride the sink's
// binary channel now (see EventSink::stream_thumbnail).
pub const STREAM_CODEC_CHANGED: &str = "stream_codec_changed";
pub const STREAM_GPU_FALLBACK: &str = "stream_gpu_fallback";
pub const STREAM_CAPTURE_ENDED: &str = "stream_capture_ended";
/// Our stream needs a keyframe (a watcher's PLI, or the renderer-encode
/// send queue shed frames); the renderer encoder forces one.
pub const KEYFRAME_REQUESTED: &str = "keyframe_requested";
/// Our native encode loop died while streaming.
pub const NATIVE_STREAM_FAILED: &str = "native_stream_failed";
// stream_frame removed — encoded frames ride the sink's binary
// channel now (see EventSink::stream_frame / send_stream_frame).
pub const CAPS_REFRESHED: &str = "caps_refreshed";
pub const TAKEOVER_STATE_CHANGED: &str = "takeover_state_changed";
pub const STREAM_PLUGIN_DATA: &str = "stream_plugin_data";
pub const STREAM_ANNOTATION: &str = "stream_annotation";
pub const STREAM_ANNOTATION_POLICY: &str = "stream_annotation_policy";
pub const DM_CONVERSATIONS_RECEIVED: &str = "dm_conversations_received";
pub const DM_HISTORY_RECEIVED: &str = "dm_history_received";
/// Another device of ours read a DM conversation (DM_READ_SYNC).
pub const DM_READ_SYNCED: &str = "dm_read_synced";

// --- Message deletion ---
pub const DM_MESSAGE_DELETE_RESPONDED: &str = "dm_message_delete_responded";
pub const DM_MESSAGE_DELETED: &str = "dm_message_deleted";
pub const CHANNEL_MESSAGE_DELETE_RESPONDED: &str = "channel_message_delete_responded";
pub const CHANNEL_MESSAGE_DELETED: &str = "channel_message_deleted";
pub const DM_MESSAGE_EDIT_RESPONDED: &str = "dm_message_edit_responded";
pub const DM_MESSAGE_EDITED: &str = "dm_message_edited";
pub const E2EE_STATUS_CHANGED: &str = "e2ee_status_changed";
pub const E2EE_PEER_CHANGED: &str = "e2ee_peer_changed";
pub const VOICE_E2EE_STATE: &str = "voice_e2ee_state";
pub const CHANNEL_MESSAGE_EDIT_RESPONDED: &str = "channel_message_edit_responded";
pub const CHANNEL_MESSAGE_EDITED: &str = "channel_message_edited";

// --- Message reactions ---
pub const MESSAGE_REACTIONS_UPDATED: &str = "message_reactions_updated";
pub const REACTION_ACTION_RESPONDED: &str = "reaction_action_responded";
pub const REACTION_USERS_RECEIVED: &str = "reaction_users_received";
pub const DM_REACTION_UPDATED: &str = "dm_reaction_updated";
pub const DM_REACTION_ACTION_RESPONDED: &str = "dm_reaction_action_responded";

// --- Community soundboards ---
pub const SOUNDBOARD_LIST_RECEIVED: &str = "soundboard_list_received";
pub const SOUNDBOARD_UPSERT: &str = "soundboard_upsert";
pub const SOUNDBOARD_DELETED: &str = "soundboard_deleted";
pub const SOUNDBOARD_ACTION_RESPONDED: &str = "soundboard_action_responded";
pub const SOUNDBOARD_CONFIG_UPDATED: &str = "soundboard_config_updated";
pub const SOUNDBOARD_CONFIG_UPDATE_RESPONDED: &str = "soundboard_config_update_responded";
pub const SOUNDBOARD_PLAY_EVENT: &str = "soundboard_play_event";
pub const SOUNDBOARD_PLAY_REJECTED: &str = "soundboard_play_rejected";
pub const SOUNDBOARD_USER_PLAYING: &str = "soundboard_user_playing";

// --- Custom server pictures ---
pub const SERVER_PICTURE_UPDATE_RESPONDED: &str = "server_picture_update_responded";
pub const SERVER_PICTURE_RECEIVED: &str = "server_picture_received";
pub const SERVER_PICTURE_CHANGED: &str = "server_picture_changed";

// --- P2P DM calls ---
/// A CallSignal relayed by central (or generated by it: PEER_OFFLINE /
/// NOT_ALLOWED). `from` is always the peer, `to` is always us.
pub const CALL_SIGNAL: &str = "call_signal";
/// Hole punch succeeded on both sockets and the P2P VoiceEngine is up.
pub const CALL_CONNECTED: &str = "call_connected";
/// STUN / bind / punch failed — no media session was started.
pub const CALL_FAILED: &str = "call_failed";
/// An active call lost its peer (no authenticated datagram for 15 s).
pub const CALL_DROPPED: &str = "call_dropped";

// --- Direct P2P file transfers ---
pub const P2P_TRANSFER_UPDATE: &str = "p2p_transfer_update";
pub const P2P_TRANSFER_REMOVED: &str = "p2p_transfer_removed";
pub const P2P_TRANSFER_SETTINGS_UPDATED: &str = "p2p_transfer_settings_updated";

// ── Payload structs ───────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionEventPayload {
    pub server_type: String,
    pub server_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectFailedPayload {
    /// "central" or "community".
    pub server_type: String,
    /// The community's id (as `AppState.communities` keys it); none for central.
    pub server_id: Option<String>,
    /// The error. A certificate that no longer matches its pin starts
    /// `CERT_MISMATCH:host:port:fingerprint` (the re-trust prompt's input).
    pub message: String,
    /// When the next attempt goes, in ms. None: the loop stopped (a changed
    /// certificate) until the user retries (`api::servers::retry_community`,
    /// `api::auth::retry_central`).
    pub retry_in_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LoginSucceededPayload {
    pub username: String,
    pub uid: i64,
    /// Central accepts username changes.
    pub renames: bool,
    /// Central serves the device list and password changes.
    pub devices: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserRenamedPayload {
    pub uid: i64,
    pub username: String,
    #[serde(rename = "self")]
    pub is_self: bool,
}

pub fn emit_user_renamed(payload: UserRenamedPayload) {
    emit(CoreEvent::UserRenamed(payload));
}

/// `avatar_changed`: the renderer's avatar cache invalidates the user's
/// picture and refetches it lazily.
#[derive(Debug, Clone, Serialize)]
pub struct AvatarChangedPayload {
    pub uid: i64,
    pub username: String,
    /// sha256-hex of the new picture; '' when it was removed.
    pub version: String,
}

/// A user's picture changed: central's AVATAR_CHANGED push to watchers, or
/// our own upload succeeding (central doesn't tell us: we don't watch
/// ourselves).
pub fn emit_avatar_changed(uid: i64, username: String, version: String) {
    emit(CoreEvent::AvatarChanged(AvatarChangedPayload { uid, username, version }));
}

#[derive(Debug, Clone, Serialize)]
pub struct LoginFailedPayload {
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RegisterRespondedPayload {
    pub success: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub id: i32,
    pub name: String,
    pub description: String,
    pub host_ip: String,
    pub port: i32,
    pub member_count: i32,
    /// sha256-hex of the server's picture; '' when no picture is
    /// set. Drives whether the ServerBar tile renders the image
    /// branch or the gradient-letter fallback.
    pub picture_version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerListReceivedPayload {
    pub servers: Vec<ServerInfo>,
}

/// Auto-rejoin: list of community servers the user is a member of,
/// derived from LoginResponse.memberships. Drives the placeholder
/// tile UI before each community_auth_responded lands.
#[derive(Debug, Clone, Serialize)]
pub struct MembershipsReceivedPayload {
    pub memberships: Vec<ServerInfo>,
}

fn is_false(b: &bool) -> bool { !*b }
fn is_zero_i32(v: &i32) -> bool { *v == 0 }
fn is_zero_i64(v: &i64) -> bool { *v == 0 }

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForumTagPayload {
    pub id: i64,
    pub name: String,
    pub color: u32,
    pub emoji: String,
    pub moderated: bool,
    pub position: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadInfoPayload {
    pub id: String,
    pub parent_channel_id: String,
    pub parent_message_id: i64,
    pub name: String,
    pub creator_uid: i64,
    pub creator_name: String,
    pub created_at: i64,
    pub archived: bool,
    pub archived_at: i64,
    pub locked: bool,
    pub pinned: bool,
    pub auto_archive_minutes: i32,
    pub message_count: i32,
    pub last_message_id: i64,
    pub last_activity_at: i64,
    pub member_count: i32,
    pub joined: bool,
    pub tag_ids: Vec<i64>,
    pub starter_message_id: i64,
    pub starter_preview: String,
    pub starter_attachment_count: i32,
    pub starter_thumbnail: Option<AttachmentPayload>,
    pub encrypted: bool,
    pub parent_message_sender: String,
    pub parent_message_preview: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelInfoPayload {
    pub id: String,
    pub name: String,
    pub r#type: String,
    pub voice_bitrate_kbps: i32,
    pub retention_days_text: i32,
    pub retention_days_image: i32,
    pub retention_days_video: i32,
    pub retention_days_document: i32,
    pub retention_days_audio: i32,
    /// The local user's resolved permissions in this channel (permissions
    /// v2: server-wide role bits with the channel's overwrites applied;
    /// owner/ADMINISTRATOR = everything). Bits sit far below 2^53.
    pub my_permissions: u64,
    /// Text channels: seconds between messages per member (0 = off).
    pub slowmode_seconds: i32,
    /// Text channels: end-to-end encrypted (member-held epoch keys).
    pub encrypted: bool,
    /// Follows its category's overwrites (permissions v3). Only ever true
    /// under a category with `category_sync` on.
    pub permissions_synced: bool,
    /// Category rows: channels may follow its overwrites. Off = the
    /// category only groups channels.
    pub category_sync: bool,
    /// Text / Forum channels: what the channel is for / forum guidelines ("" = none).
    pub topic: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forum_tags: Vec<ForumTagPayload>,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub default_auto_archive_minutes: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub default_forum_sort: i32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_forum_tag: bool,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub last_message_id: i64,
    /// Voice channels only: maximum user limit (0 = unlimited, 1..=100).
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub voice_user_limit: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelOverwritePayload {
    pub channel_id: String,
    /// "role" | "member"
    pub target_type: String,
    /// Role id (decimal string) or username.
    pub target_id: String,
    pub target_uid: i64,
    pub allow: u64,
    pub deny: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelOverwritesReceivedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub channel_id: String,
    pub overwrites: Vec<ChannelOverwritePayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentPayload {
    pub id: i64,
    pub message_id: i64,
    /// "image" | "video" | "document" | "audio"
    pub kind: String,
    pub filename: String,
    pub mime: String,
    pub size_bytes: i64,
    pub url: String,
    pub position: i32,
    pub created_at: i64,
    /// 0 = present, nonzero = tombstone timestamp
    pub purged_at: i64,
    pub width: u32,
    pub height: u32,
    /// Total bytes across all server-stored thumbnail sizes (0 = none).
    pub thumbnail_size_bytes: u32,
    /// Bitmask of pre-generated thumbnail sizes (bit 0 = 320 px, 1 = 640, 2 = 1280).
    pub thumbnail_sizes_mask: u32,
    /// Audio + video duration in ms; 0 unknown.
    pub duration_ms: u32,
    /// base64 ThumbHash placeholder (~25 bytes decoded). Empty when the
    /// attachment predates the field or isn't an image/video. Opaque
    /// here — only the renderer decodes it.
    pub placeholder: String,
    /// Encrypted-channel upload: the row is a stand-in and the real
    /// metadata + key come from the message envelope (the renderer merges
    /// `encrypted_attachments` into it only when this is set).
    pub encrypted: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentTombstonePayload {
    pub attachment_id: i64,
    pub purged_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelMessagePayload {
    pub id: i64,
    pub sender: String,
    pub sender_uid: i64,
    pub channel_id: String,
    pub content: String,
    pub timestamp: i64,
    pub attachments: Vec<AttachmentPayload>,
    pub nonce: String,
    pub edited_at: i64,
    pub reply_to: i64,
    /// Embedded parent preview (server-resolved). Empty sender with
    /// reply_to>0 = parent was deleted.
    pub reply_to_sender: String,
    pub reply_to_sender_uid: i64,
    pub reply_to_content: String,
    /// Attachment.Kind values of the parent's attachments (position order).
    pub reply_to_attachment_kinds: Vec<i32>,
    /// Encrypted channels — see MessageReceivedPayload.encrypted / decrypt_error.
    pub encrypted: bool,
    pub decrypt_error: String,
    /// Encrypted channels: the real metadata + key of each attachment
    /// bound to this message (the server rows carry stand-ins).
    pub encrypted_attachments: Vec<EncryptedAttachmentMetaPayload>,
    /// The sender lacked EMBED_LINKS: render no link previews / GIF media.
    pub suppress_embeds: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thread_name: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub thread_message_count: i32,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub thread_last_activity_at: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub thread_archived: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub thread_locked: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mentions_everyone: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentioned_uids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentioned_role_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<ReactionSummaryPayload>,
}

/// One entry of `EncryptedMessageBody.attachments`, opened for the
/// renderer (which registers the key with main for decrypting fetches).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptedAttachmentMetaPayload {
    pub id: i64,
    /// base64 32-byte key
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageReceivedPayload {
    /// Channel id for channel messages, "dm" for direct messages.
    pub context: String,
    /// Community server id for channel messages; empty for DMs. The
    /// renderer namespaces its per-channel cache with it — channel ids
    /// alone collide across servers (every server has a "general").
    pub server_id: String,
    pub sender: String,
    pub sender_uid: i64,
    /// Populated for DMs, empty for channel messages.
    pub recipient: String,
    pub recipient_uid: i64,
    pub content: String,
    pub timestamp: String,
    pub id: i64,
    pub attachments: Vec<AttachmentPayload>,
    pub nonce: String,
    pub edited_at: i64,
    pub reply_to: i64,
    /// Embedded parent preview (server-resolved). Empty sender with
    /// reply_to>0 = parent was deleted.
    pub reply_to_sender: String,
    pub reply_to_sender_uid: i64,
    pub reply_to_content: String,
    /// Attachment.Kind values of the parent's attachments (position order).
    /// Always empty for DMs (no attachments there).
    pub reply_to_attachment_kinds: Vec<i32>,
    /// E2EE (DMs only): the body arrived sealed and `content` is the
    /// opened text — or the placeholder when `decrypt_error` is set
    /// ("locked" | "no_key" | "peer_key" | "bad"). Channel messages: false / "".
    pub encrypted: bool,
    pub decrypt_error: String,
    /// Encrypted channels: the real metadata + key of each attachment
    /// bound to this message (the server rows carry stand-ins).
    pub encrypted_attachments: Vec<EncryptedAttachmentMetaPayload>,
    /// Channel messages: the sender lacked EMBED_LINKS (no link previews /
    /// GIF media). Always false for DMs.
    pub suppress_embeds: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thread_name: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub thread_message_count: i32,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub thread_last_activity_at: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub thread_archived: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub thread_locked: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mentions_everyone: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentioned_uids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentioned_role_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<ReactionSummaryPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelHistoryReceivedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub messages: Vec<ChannelMessagePayload>,
    pub has_more: bool,
    pub has_more_after: bool,
    pub around_id: i64,
    pub after_id: i64,
    /// Echoed too: all three 0 marks the channel's newest page (review B4).
    pub before_id: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelPrunedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub deleted_message_ids: Vec<i64>,
    pub purged_attachments: Vec<AttachmentTombstonePayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelUpdatedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub channel: Option<ChannelInfoPayload>,
}

/// Full ordered channel list, pushed by the server after any channel
/// create / rename / delete. Clients replace their local list.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelListUpdatedPayload {
    pub server_id: String,
    pub channels: Vec<ChannelInfoPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelActionRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    /// "create" | "rename" | "delete"
    pub action: String,
    pub channel: Option<ChannelInfoPayload>,
}

pub fn emit_channel_list_updated(payload: ChannelListUpdatedPayload) {
    emit(CoreEvent::ChannelListUpdated(payload));
}

pub fn emit_channel_action_responded(payload: ChannelActionRespondedPayload) {
    emit(CoreEvent::ChannelActionResponded(payload));
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelWipeRespondedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub success: bool,
    pub message: String,
    pub deleted_message_count: i64,
    pub deleted_attachment_count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelWipedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub wiped_at: i64,
    pub wiped_by: String,
    pub wiped_by_uid: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommunityAuthRespondedPayload {
    pub server_id: String,
    /// The id the connection was opened under. Differs from `server_id`
    /// only when the native layer re-keyed an invite-joined connection
    /// (opened under a synthetic "host:port" id) onto the central-assigned
    /// id the server reported in CommunityAuthResponse.server_id.
    pub requested_server_id: String,
    pub host: String,
    pub port: u16,
    pub success: bool,
    pub message: String,
    pub channels: Vec<ChannelInfoPayload>,
    pub error_code: String,
    pub server_name: String,
    pub server_description: String,
    pub owner_username: String,
    pub owner_uid: i64,
    pub attachment_port: i32,
    pub max_attachment_bytes: i64,
    pub public_listing: bool,
    /// The connection was the core's own (the sign-in's auto-rejoin, another
    /// device's join, a reconnect), not a join the user asked for: a refusal
    /// means the membership is gone (kicked or banned, or left elsewhere,
    /// while this device was away).
    pub rejoin: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub threads: Vec<ThreadInfoPayload>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_states: Vec<ChannelReadStatePayload>,
}

// ── Emit helpers ──────────────────────────────────────────────────

pub fn emit_connection_lost(server_type: &str, server_id: Option<String>) {
    emit(CoreEvent::ConnectionLost(
        ConnectionEventPayload {
            server_type: server_type.to_string(),
            server_id,
        },
    ));
}

pub fn emit_connect_failed(
    server_type: &str,
    server_id: Option<String>,
    message: String,
    retry_in: Option<std::time::Duration>,
) {
    emit(CoreEvent::ConnectFailed(ConnectFailedPayload {
        server_type: server_type.to_string(),
        server_id,
        message,
        retry_in_ms: retry_in.map(|d| d.as_millis() as f64),
    }));
}

pub fn emit_connection_restored(server_type: &str, server_id: Option<String>) {
    emit(CoreEvent::ConnectionRestored(
        ConnectionEventPayload {
            server_type: server_type.to_string(),
            server_id,
        },
    ));
}

pub fn emit_login_succeeded(username: String, uid: i64, renames: bool, devices: bool) {
    emit(CoreEvent::LoginSucceeded(LoginSucceededPayload { username, uid, renames, devices }));
}

pub fn emit_login_failed(message: String) {
    emit(CoreEvent::LoginFailed(LoginFailedPayload { message }));
}

pub fn emit_register_responded(success: bool, message: String) {
    emit(CoreEvent::RegisterResponded(
        RegisterRespondedPayload { success, message },
    ));
}

#[derive(Debug, Clone, Serialize)]
pub struct LoggedOutPayload {
    /// Why, when it wasn't this device's own Log out: "signed_out" (another
    /// device signed this one out) or "password_changed". "device_kept": our
    /// own Log out, but central couldn't be told to forget this device (it
    /// was unreachable), so the account's device list keeps it.
    pub reason: Option<String>,
}

pub fn emit_logged_out(reason: Option<&str>) {
    emit(CoreEvent::LoggedOut(LoggedOutPayload { reason: reason.map(str::to_string) }));
}

/// One of the account's devices (docs/superpowers/specs/2026-10-19-devices-
/// and-password-design.md).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevicePayload {
    pub id: i64,
    pub name: String,
    pub platform: String,
    pub app_version: String,
    pub address: String,
    pub signed_in_at: i64,
    pub last_active_at: i64,
    pub online: bool,
    pub current: bool,
}

impl From<crate::net::proto::DeviceInfo> for DevicePayload {
    fn from(d: crate::net::proto::DeviceInfo) -> Self {
        DevicePayload {
            id: d.id,
            name: d.name,
            platform: d.platform,
            app_version: d.app_version,
            address: d.address,
            signed_in_at: d.signed_in_at,
            last_active_at: d.last_active_at,
            online: d.online,
            current: d.current,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevicesChangedPayload {
    /// A typed sign-in on a device the account didn't have.
    pub new_device: Option<DevicePayload>,
}

/// The account's device list changed on central (a sign-in by password,
/// devices signed out): open lists reload; `new_device` is the notice.
pub fn emit_devices_changed(new_device: Option<DevicePayload>) {
    emit(CoreEvent::DevicesChanged(DevicesChangedPayload { new_device }));
}

/// Central renewed our token (`net::token::adopt`). No payload: Electron
/// main re-reads each community's attachment target through
/// `get_attachment_target`, so the token never rides an event.
pub fn emit_session_token_updated() {
    emit(CoreEvent::SessionTokenUpdated);
}

pub fn emit_server_list_received(servers: Vec<ServerInfo>) {
    emit(CoreEvent::ServerListReceived(ServerListReceivedPayload { servers }));
}

pub fn emit_memberships_received(memberships: Vec<ServerInfo>) {
    emit(CoreEvent::MembershipsReceived(MembershipsReceivedPayload { memberships }));
}

/// Another device of this account joined a community we aren't connected to
/// (MEMBERSHIP_ADDED): the renderer shows its tile. The payload is the
/// community's `ServerInfo` itself.
pub fn emit_membership_added(server: ServerInfo) {
    emit(CoreEvent::MembershipAdded(server));
}

/// One of the account's memberships ended while this device wasn't in a session
/// with it (MEMBERSHIP_REMOVED): drop its tile.
pub fn emit_membership_removed(server_id: String) {
    emit(CoreEvent::MembershipRemoved(MembershipRemovedPayload { server_id }));
}

pub fn emit_community_auth_responded(payload: CommunityAuthRespondedPayload) {
    emit(CoreEvent::CommunityAuthResponded(payload));
}

pub fn emit_message_received(payload: MessageReceivedPayload) {
    emit(CoreEvent::MessageReceived(payload));
}

pub fn emit_channel_history_received(payload: ChannelHistoryReceivedPayload) {
    emit(CoreEvent::ChannelHistoryReceived(payload));
}

pub fn emit_channel_pruned(payload: ChannelPrunedPayload) {
    emit(CoreEvent::ChannelPruned(payload));
}

pub fn emit_channel_updated(payload: ChannelUpdatedPayload) {
    emit(CoreEvent::ChannelUpdated(payload));
}

pub fn emit_channel_wipe_responded(payload: ChannelWipeRespondedPayload) {
    emit(CoreEvent::ChannelWipeResponded(payload));
}

pub fn emit_channel_wiped(payload: ChannelWipedPayload) {
    emit(CoreEvent::ChannelWiped(payload));
}

// ── Friends + presence ────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserListUpdatedPayload {
    pub users: Vec<UserPresencePayload>,
    /// The accounts this answer covers (newly watched): one without an
    /// entry in `users` is offline.
    pub covered: Vec<i64>,
    /// The pictures of covered accounts not in `users` that have one; a
    /// covered account in neither has no picture.
    pub avatars: Vec<AvatarVersionPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AvatarVersionPayload {
    pub uid: i64,
    pub version: String,
}

/// One user's current activity ("Playing Elden Ring", "Listening to Spotify", etc.).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserActivityPayload {
    /// "playing" | "listening" | "watching" | "competing"
    pub activity_type: String,
    pub name: String,
    #[serde(default)]
    pub details: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub started_at: i64,
    #[serde(default)]
    pub ends_at: i64,
    #[serde(default)]
    pub large_text: String,
    #[serde(default)]
    pub app_id: String,
    /// Optional small PNG/JPEG game/app icon (<= 24 KiB).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub icon: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPresencePayload {
    pub username: String,
    pub uid: i64,
    /// sha256-hex of the user's current avatar bytes; '' when no
    /// avatar set. avatarStore consumes this for cache invalidation
    /// (see docs/superpowers/specs/2026-05-12-custom-profile-pictures-design.md §7).
    pub avatar_version: String,
    /// "online" | "away" | "dnd" (others are never "invisible" — absent).
    pub status: String,
    /// Custom status message; '' when none.
    pub status_text: String,
    pub status_emoji: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<UserActivityPayload>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activities: Vec<UserActivityPayload>,
}

/// One user's presence changed (central PresenceDelta): the full current
/// state, so applying it is idempotent.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PresenceDeltaPayload {
    pub username: String,
    pub uid: i64,
    pub online: bool,
    pub status: String,
    pub avatar_version: String,
    pub status_text: String,
    pub status_emoji: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<UserActivityPayload>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activities: Vec<UserActivityPayload>,
}

/// The local user's saved status from LoginResponse, and whether this
/// central understands statuses at all (false → the renderer hides the
/// status menu).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnPresencePayload {
    pub supported: bool,
    /// "online" | "away" | "dnd" | "invisible"
    pub status: String,
    /// The saved custom status message ('' / '' = none) and the seconds
    /// left until central clears it (0 = never).
    pub status_text: String,
    pub status_emoji: String,
    pub status_clear_in: f64,
    /// The account's "only friends may DM me" (central keeps it).
    pub dm_friends_only: bool,
    /// Every device of the account is idle: others see Online as Away.
    pub account_idle: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<UserActivityPayload>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activities: Vec<UserActivityPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FriendInfoPayload {
    pub username: String,
    pub uid: i64,
    /// "online" | "offline" | "pending_incoming" | "pending_outgoing" | "blocked"
    pub status: String,
    /// sha256-hex of the friend's current avatar bytes; '' when none.
    pub avatar_version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FriendListReceivedPayload {
    pub friends: Vec<FriendInfoPayload>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FriendActionRespondedPayload {
    pub success: bool,
    pub message: String,
}

pub fn emit_user_list_updated(
    users: Vec<UserPresencePayload>,
    covered: Vec<i64>,
    avatars: Vec<AvatarVersionPayload>,
) {
    emit(CoreEvent::UserListUpdated(UserListUpdatedPayload { users, covered, avatars }));
}

pub fn emit_presence_delta(payload: PresenceDeltaPayload) {
    emit(CoreEvent::PresenceDelta(payload));
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalActivityChangedPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<UserActivityPayload>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activities: Vec<UserActivityPayload>,
}

pub fn emit_own_presence(payload: OwnPresencePayload) {
    emit(CoreEvent::OwnPresence(payload));
}

pub fn emit_local_activity_changed(activities: Vec<UserActivityPayload>) {
    let activity = activities.first().cloned();
    emit(CoreEvent::LocalActivityChanged(LocalActivityChangedPayload { activity, activities }));
}

pub fn emit_friend_list_received(friends: Vec<FriendInfoPayload>) {
    emit(CoreEvent::FriendListReceived(FriendListReceivedPayload { friends }));
}

pub fn emit_friend_action_responded(success: bool, message: String) {
    emit(CoreEvent::FriendActionResponded(
        FriendActionRespondedPayload { success, message },
    ));
}

// ── Members + moderation ──────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberInfoPayload {
    pub username: String,
    pub uid: i64,
    pub joined_at: i64,
    pub nickname: String,
    pub is_owner: bool,
    pub is_online: bool,
    /// Ids of the member's assigned roles (default `everyone` implicit).
    /// Resolve against `role_list_received` for names/colors/permissions.
    pub role_ids: Vec<i64>,
    /// Unix seconds until which the member is timed out; 0 = none.
    pub timed_out_until: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberListReceivedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    /// One page (see "Roster protocol" in messages.proto): the roster
    /// sequence runs through every online member, then every offline
    /// member, in roster order; a page may cross from one part into the
    /// other. Empty on a lookup's reply.
    pub members: Vec<MemberInfoPayload>,
    pub revision: u64,
    /// Whole server, loaded or not (as is `online_count`).
    pub total_members: i64,
    pub has_more: bool,
    pub next_after: String,
    pub first_page: bool,
    pub online_count: i64,
    /// The pages so far hold every online member (this one may begin the
    /// offline part).
    pub online_complete: bool,
    /// Rows outside the sequence: the requester's own on a first page, the
    /// members found on a lookup.
    pub extra: Vec<MemberInfoPayload>,
    /// A lookup's reply only: the uids it asked for.
    pub lookup_uids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberUpsertPayload {
    pub server_id: String,
    pub member: MemberInfoPayload,
    pub revision: u64,
    /// The whole server's counts after the change.
    pub online_count: i64,
    pub total_members: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberRemovePayload {
    pub server_id: String,
    pub username: String,
    pub uid: i64,
    pub revision: u64,
    /// The whole server's counts after the change.
    pub online_count: i64,
    pub total_members: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BanListReceivedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    /// Newest first.
    pub entries: Vec<BanInfoPayload>,
    pub revision: u64,
    /// Only the newest bans fit the server's reply; older ones exist.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModActionRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub username: String,
    pub uid: i64,
    /// "kick" | "ban" | "leave"
    pub action: String,
}

/// CHANNEL_MSG_REJECTED: the community refused one of our channel
/// messages. `nonce` is the one the renderer sent, so it withdraws
/// exactly that optimistic bubble.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelMessageRejectedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub nonce: String,
    pub reason: String,
    /// Slowmode: whole seconds until the user may post here again (0 for
    /// any other refusal).
    pub retry_after_seconds: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MembershipRemovedPayload {
    pub server_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MembershipRevokedPayload {
    pub server_id: String,
    pub action: String,
    pub reason: String,
    pub actor: String,
    pub actor_uid: i64,
    /// Bans only: unix seconds when the ban lifts (0 = permanent).
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerMetaUpdatedPayload {
    pub server_id: String,
    pub server_name: String,
    pub server_description: String,
    pub owner_username: String,
    pub owner_uid: i64,
    pub public_listing: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerUpdateRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntryPayload {
    pub id: i64,
    pub timestamp: i64,
    pub actor: String,
    pub actor_uid: i64,
    pub action: String,
    pub target: String,
    pub target_uid: i64,
    pub channel_id: String,
    pub details: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditLogReceivedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub entries: Vec<AuditEntryPayload>,
    pub has_more: bool,
    /// The request's seq, so the renderer can drop superseded searches.
    pub seq: u32,
}

/// One page of message-search results (spec 2026-10-14), opened like
/// history: encrypted channels' rows arrive decrypted.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageSearchReceivedPayload {
    pub server_id: String,
    pub seq: u32,
    pub success: bool,
    pub message: String,
    /// In sort order; each carries its own channel_id.
    pub messages: Vec<ChannelMessagePayload>,
    pub has_more: bool,
    pub next_cursor: i64,
    pub next_offset: i32,
    /// First page only; -1 = not counted.
    pub total: i64,
    pub total_capped: bool,
    /// Encrypted channels in scope whose text wasn't searched.
    pub text_skipped_channel_ids: Vec<String>,
    pub partial: bool,
    pub retry_after_ms: i32,
    pub first_page: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberSearchReceivedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    /// One page of matches, ordered by username, online or not.
    pub members: Vec<MemberInfoPayload>,
    pub total_matches: i64,
    pub has_more: bool,
    pub next_after: String,
    pub seq: u32,
    pub first_page: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageKindUsagePayload {
    pub kind: i32,
    pub bytes: i64,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageChannelUsagePayload {
    pub channel_id: String,
    pub bytes: i64,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageLargestItemPayload {
    pub attachment_id: i64,
    pub filename: String,
    pub size_bytes: i64,
    pub channel_id: String,
    pub kind: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageInfoReceivedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub volume_total_bytes: i64,
    pub volume_available_bytes: i64,
    pub attachments_bytes: i64,
    pub thumbnails_bytes: i64,
    pub database_bytes: i64,
    pub attachment_count: i64,
    pub min_free_bytes: i64,
    pub by_kind: Vec<StorageKindUsagePayload>,
    pub by_channel: Vec<StorageChannelUsagePayload>,
    pub largest: Vec<StorageLargestItemPayload>,
    pub soundboard_bytes: i64,
    pub soundboard_count: i64,
    #[serde(default)]
    pub clips_bytes: i64,
    #[serde(default)]
    pub clips_count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceForceNotifyPayload {
    pub server_id: String,
    /// "moved" | "disconnected"
    pub action: String,
    pub channel_id: String,
    pub actor: String,
    pub actor_uid: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BanInfoPayload {
    pub username: String,
    pub uid: i64,
    pub banned_by: String,
    pub banned_by_uid: i64,
    pub reason: String,
    pub banned_at: i64,
    pub expires_at: i64,
}

// ── Roles + permissions ──────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleInfoPayload {
    pub id: i64,
    pub name: String,
    /// 0xRRGGBB; 0 = default color.
    pub color: u32,
    /// Dense hierarchy position; higher = more senior; 0 = `everyone`.
    pub position: i32,
    /// chatproj::Permission bitfield. All defined bits sit far below
    /// 2^53, so a plain JS number round-trips losslessly.
    pub permissions: u64,
    pub is_default: bool,
    /// Members whose highest role is this one may manage each other
    /// (nicknames, voice moderation) — permissions v3.
    pub manage_each_other: bool,
    /// Members holding the role (every member for `everyone`).
    pub member_count: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mentionable: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleListReceivedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    /// Most-senior first (position DESC); `everyone` last.
    pub roles: Vec<RoleInfoPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleActionRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    /// "create" | "update" | "delete" | "assign"
    pub action: String,
    pub role: Option<RoleInfoPayload>,
}

pub fn emit_role_list_received(payload: RoleListReceivedPayload) {
    emit(CoreEvent::RoleListReceived(payload));
}

pub fn emit_member_upsert(payload: MemberUpsertPayload) {
    emit(CoreEvent::MemberUpsert(payload));
}

pub fn emit_member_remove(payload: MemberRemovePayload) {
    emit(CoreEvent::MemberRemove(payload));
}

pub fn emit_ban_list_received(payload: BanListReceivedPayload) {
    emit(CoreEvent::BanListReceived(payload));
}

pub fn emit_server_meta_updated(payload: ServerMetaUpdatedPayload) {
    emit(CoreEvent::ServerMetaUpdated(payload));
}

pub fn emit_server_update_responded(payload: ServerUpdateRespondedPayload) {
    emit(CoreEvent::ServerUpdateResponded(payload));
}

pub fn emit_audit_log_received(payload: AuditLogReceivedPayload) {
    emit(CoreEvent::AuditLogReceived(payload));
}

pub fn emit_member_search_received(payload: MemberSearchReceivedPayload) {
    emit(CoreEvent::MemberSearchReceived(payload));
}

pub fn emit_message_search_received(payload: MessageSearchReceivedPayload) {
    emit(CoreEvent::MessageSearchReceived(payload));
}

pub fn emit_storage_info_received(payload: StorageInfoReceivedPayload) {
    emit(CoreEvent::StorageInfoReceived(payload));
}

pub fn emit_voice_force_notify(payload: VoiceForceNotifyPayload) {
    emit(CoreEvent::VoiceForceNotify(payload));
}

pub fn emit_channel_overwrites_received(payload: ChannelOverwritesReceivedPayload) {
    emit(CoreEvent::ChannelOverwritesReceived(payload));
}

pub fn emit_role_action_responded(payload: RoleActionRespondedPayload) {
    emit(CoreEvent::RoleActionResponded(payload));
}

pub fn emit_member_list_received(payload: MemberListReceivedPayload) {
    emit(CoreEvent::MemberListReceived(payload));
}

pub fn emit_mod_action_responded(payload: ModActionRespondedPayload) {
    emit(CoreEvent::ModActionResponded(payload));
}

pub fn emit_channel_message_rejected(payload: ChannelMessageRejectedPayload) {
    emit(CoreEvent::ChannelMessageRejected(payload));
}

pub fn emit_membership_revoked(payload: MembershipRevokedPayload) {
    emit(CoreEvent::MembershipRevoked(payload));
}

// ── Invites ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteInfoPayload {
    pub code: String,
    pub created_by: String,
    pub created_by_uid: i64,
    pub created_at: i64,
    /// Unix epoch seconds. 0 = never expires.
    pub expires_at: i64,
    /// 0 = unlimited uses.
    pub max_uses: i32,
    pub uses: i32,
    /// Personal invite: the only user who can redeem it ("" = anyone).
    pub for_user: String,
    pub for_uid: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteListReceivedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    /// Newest first.
    pub invites: Vec<InviteInfoPayload>,
    /// Only the newest invites fit the server's reply; older ones exist.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteCreateRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub invite: Option<InviteInfoPayload>,
    /// Echo of the request's id (0 when it had none).
    pub request_id: u32,
    /// A personal invite was refused because the invitee is a member.
    pub already_member: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteRevokeRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub code: String,
}

pub fn emit_invite_list_received(payload: InviteListReceivedPayload) {
    emit(CoreEvent::InviteListReceived(payload));
}

pub fn emit_invite_create_responded(payload: InviteCreateRespondedPayload) {
    emit(CoreEvent::InviteCreateResponded(payload));
}

pub fn emit_invite_revoke_responded(payload: InviteRevokeRespondedPayload) {
    emit(CoreEvent::InviteRevokeResponded(payload));
}

// ── Voice ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceUserStatePayload {
    pub username: String,
    pub uid: i64,
    pub is_muted: bool,
    pub is_deafened: bool,
    /// Moderator-applied (persisted on the member).
    pub is_server_muted: bool,
    pub is_server_deafened: bool,
    /// No SPEAK in this channel: the relay drops their voice audio.
    pub is_suppressed: bool,
    /// Active voice channel frequency (0..=9).
    #[serde(default)]
    pub voice_frequency: u8,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodecCapabilityPayload {
    pub codec: i32,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientCapabilitiesPayload {
    pub encode: Vec<CodecCapabilityPayload>,
    pub decode: Vec<CodecCapabilityPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoicePresenceUpdatedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub participants: Vec<String>,
    /// Parallel to `participants` (users by uid).
    pub participant_uids: Vec<i64>,
    pub user_states: Vec<VoiceUserStatePayload>,
    /// Parallel to `participants` — user_capabilities[i] belongs to
    /// participants[i]. Drives JS-side LCD evaluation, watch-button
    /// gating, and codec badge rendering.
    pub user_capabilities: Vec<ClientCapabilitiesPayload>,
    /// Consecutive milliseconds this voice channel has had at least one user in it.
    /// `None` when empty or omitted by an older server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_duration_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceStateChangedPayload {
    pub is_muted: bool,
    pub is_deafened: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceUserSpeakingPayload {
    /// The speaker's uid (the media identity); 0 = ourselves.
    pub uid: i64,
    pub speaking: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceUserWhisperingPayload {
    /// The whisperer's uid (the media identity); 0 = ourselves.
    pub uid: i64,
    pub whispering: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceUserStateChangedPayload {
    pub uid: i64,
    pub is_muted: bool,
    pub is_deafened: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceMutedSpeakingPayload {
    pub speaking: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceStudioModePayload {
    pub active: bool,
}

/// A remote sender's Music / Studio Mode as voice engine `engine` hears it (a6). `engine` is the
/// engine's [`VoiceEngineStatePayload::engine`]: a report from an engine that has since been
/// replaced or has ended is stale (audit of a6, F1).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceUserStudioModePayload {
    pub engine: u64,
    pub uid: i64,
    pub active: bool,
}

/// A voice engine (a channel session or a DM call) started (`running`) or ended. `engine` is
/// unique in the process and increases with every engine started. The engine's own events
/// ([`VoiceUserStudioModePayload`]) come after its start and before its end, in order; the
/// events of two engines (one stopping, the next starting) can interleave. A moderator's move
/// keeps the engine (only its encryption group changes), so it starts nothing.
#[derive(Debug, Clone, Serialize)]
pub struct VoiceEngineStatePayload {
    pub engine: u64,
    pub running: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceInputLevelPayload {
    pub db: f32,
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub clipping: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoicePingUpdatedPayload {
    pub latency_ms: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceConnectionStatsPayload {
    pub latency_ms: Option<u32>,
    pub packet_loss_pct: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceErrorPayload {
    pub message: String,
}

pub fn emit_voice_presence_updated(payload: VoicePresenceUpdatedPayload) {
    emit(CoreEvent::VoicePresenceUpdated(payload));
}

pub fn emit_voice_state_changed(is_muted: bool, is_deafened: bool) {
    emit(CoreEvent::VoiceStateChanged(
        VoiceStateChangedPayload {
            is_muted,
            is_deafened,
        },
    ));
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyActionPayload {
    pub action: crate::hotkeys::Action,
    pub pressed: bool,
}

/// A global hotkey fired (hold actions also report their release).
pub fn emit_hotkey_action(action: crate::hotkeys::Action, pressed: bool) {
    emit(CoreEvent::HotkeyAction(HotkeyActionPayload { action, pressed }));
}

pub fn emit_hotkeys_status(status: &crate::hotkeys::Status) {
    emit(CoreEvent::HotkeysStatus(status.clone()));
}

pub fn emit_voice_user_speaking(uid: i64, speaking: bool) {
    emit(CoreEvent::VoiceUserSpeaking(
        VoiceUserSpeakingPayload { uid, speaking },
    ));
}

pub fn emit_voice_user_whispering(uid: i64, whispering: bool) {
    emit(CoreEvent::VoiceUserWhispering(
        VoiceUserWhisperingPayload { uid, whispering },
    ));
}

pub fn emit_voice_muted_speaking(speaking: bool) {
    emit(CoreEvent::VoiceMutedSpeaking(
        VoiceMutedSpeakingPayload { speaking },
    ));
}

pub fn emit_voice_studio_mode(active: bool) {
    emit(CoreEvent::VoiceStudioMode(VoiceStudioModePayload { active }));
}

pub fn emit_voice_user_studio_mode(engine: u64, uid: i64, active: bool) {
    emit(CoreEvent::VoiceUserStudioMode(VoiceUserStudioModePayload { engine, uid, active }));
}

pub fn emit_voice_engine_state(engine: u64, running: bool) {
    emit(CoreEvent::VoiceEngineState(VoiceEngineStatePayload { engine, running }));
}

pub fn emit_voice_user_state_changed(uid: i64, is_muted: bool, is_deafened: bool) {
    emit(CoreEvent::VoiceUserStateChanged(
        VoiceUserStateChangedPayload {
            uid,
            is_muted,
            is_deafened,
        },
    ));
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemIdleChangedPayload {
    /// True: no input for `threshold_seconds`; false: input resumed.
    pub idle: bool,
    pub threshold_seconds: u32,
}

pub fn emit_system_idle_changed(idle: bool, threshold_seconds: u32) {
    emit(CoreEvent::SystemIdleChanged(SystemIdleChangedPayload { idle, threshold_seconds }));
}

pub fn emit_audio_devices_changed() {
    emit(CoreEvent::AudioDevicesChanged);
}

pub fn emit_voice_input_level(db: f32, clipping: bool) {
    emit(CoreEvent::VoiceInputLevel(VoiceInputLevelPayload { db, clipping }));
}

pub fn emit_voice_ping_updated(latency_ms: u32) {
    emit(CoreEvent::VoicePingUpdated(VoicePingUpdatedPayload { latency_ms }));
}

pub fn emit_voice_connection_stats(latency_ms: Option<u32>, packet_loss_pct: f32) {
    emit(CoreEvent::VoiceConnectionStats(
        VoiceConnectionStatsPayload {
            latency_ms,
            packet_loss_pct,
        },
    ));
}

pub fn emit_voice_error(message: String) {
    emit(CoreEvent::VoiceError(VoiceErrorPayload { message }));
}

// ── Streaming ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamInfoPayload {
    pub stream_id: String,
    pub owner_username: String,
    pub owner_uid: i64,
    pub has_audio: bool,
    pub resolution_width: u32,
    pub resolution_height: u32,
    pub fps: u32,
    /// VideoCodec enum value — drives codec badge + per-packet decoder
    /// reconfiguration awareness on the viewer side.
    pub current_codec: i32,
    /// VideoCodec.UNKNOWN (0) when not enforced. Drives lock icon on the
    /// badge and grayed-out watch button when local client lacks the
    /// codec in its decode caps.
    pub enforced_codec: i32,
    /// Number of watchers currently subscribed to this stream (server-derived).
    pub watcher_count: u32,
    /// True when the streamer accepts remote game takeover requests.
    pub takeover_enabled: bool,
    /// True when the streamer only accepts takeover requests from accepted friends.
    #[serde(default)]
    pub takeover_friends_only: bool,
    /// True when the streamer allows viewers to draw live annotations.
    #[serde(default)]
    pub annotations_enabled: bool,
    /// True when only accepted friends may annotate this stream.
    #[serde(default)]
    pub annotations_friends_only: bool,
    /// True when the community server is DVR-buffering this stream for server-side clips.
    #[serde(default)]
    pub clippable: bool,
    /// Non-empty when streaming a specific window/game directly; empty for screenshares.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_app: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamPresenceUpdatedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub streams: Vec<StreamInfoPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamCodecChangedPayload {
    pub channel_id: String,
    pub streamer_username: String,
    pub streamer_uid: i64,
    pub new_codec: i32,
    pub new_width: u32,
    pub new_height: u32,
    pub new_fps: u32,
    pub reason: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamGpuFallbackPayload {
    pub error: String,
}

// StreamFramePayload + emit_stream_frame removed — PR7c's promise
// landed: encoded video frames now ride the dedicated binary
// stream-frame channel above (see EventSink::stream_frame / send_stream_frame),
// which carries raw Buffer payloads with no base64 wrapping and no
// JSON serialise. The legacy String-shaped payload here had no
// remaining callers.

pub fn emit_stream_presence_updated(
    server_id: String,
    channel_id: String,
    streams: Vec<StreamInfoPayload>,
) {
    emit(CoreEvent::StreamPresenceUpdated(
        StreamPresenceUpdatedPayload {
            server_id,
            channel_id,
            streams,
        },
    ));
}

/// Push a JPEG thumbnail to the UI. Bytes ride the sink's binary channel —
/// no base64 encode, no JSON serialise, no data: URL wrapping. The
/// renderer turns them into a blob: URL via `URL.createObjectURL`.
pub fn emit_stream_thumbnail_updated(owner_username: String, owner_uid: i64, thumbnail_data: Vec<u8>) {
    let Some(sink) = sink() else {
        return;
    };
    sink.stream_thumbnail(StreamThumbnail {
        owner_username,
        owner_uid,
        data: thumbnail_data,
    });
}

pub fn emit_stream_codec_changed(payload: StreamCodecChangedPayload) {
    emit(CoreEvent::StreamCodecChanged(payload));
}

pub fn emit_takeover_state(snapshot: crate::remote_input::TakeoverSnapshot) {
    emit(CoreEvent::TakeoverStateChanged(snapshot));
}

pub fn emit_stream_gpu_fallback(error: String) {
    emit(CoreEvent::StreamGpuFallback(StreamGpuFallbackPayload { error }));
}

pub fn emit_stream_capture_ended() {
    emit(CoreEvent::StreamCaptureEnded);
}

/// Ask our stream's renderer encoder for a keyframe (StreamCapture.
/// forceKeyframe): a watcher's PLI reached us, or the renderer-encode send
/// queue shed frames.
pub fn emit_keyframe_requested() {
    emit(CoreEvent::KeyframeRequested);
}

/// `native_stream_failed`: why our native encode loop died. The payload is
/// the reason alone, a JSON string.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct NativeStreamFailedPayload {
    pub reason: String,
}

/// Our native encode loop died while streaming (encoder or capture failure,
/// or a panic); the renderer tears the stream down and says why. Never sent
/// for a requested stop.
pub fn emit_native_stream_failed(reason: String) {
    emit(CoreEvent::NativeStreamFailed(NativeStreamFailedPayload { reason }));
}

pub fn emit_caps_refreshed() {
    emit(CoreEvent::CapsRefreshed);
}

// ── Persistent DMs ────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmConversationPreviewPayload {
    pub peer: String,
    pub peer_uid: i64,
    pub last_message_content: String,
    pub last_message_sender: String,
    pub last_message_sender_uid: i64,
    pub last_message_id: i64,
    pub last_timestamp: i64,
    pub unread_count: i64,
    /// See MessageReceivedPayload.encrypted / decrypt_error.
    pub encrypted: bool,
    pub decrypt_error: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmConversationsReceivedPayload {
    pub conversations: Vec<DmConversationPreviewPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmHistoryMessagePayload {
    pub id: i64,
    pub sender: String,
    pub sender_uid: i64,
    pub content: String,
    pub timestamp: i64,
    pub edited_at: i64,
    pub reply_to: i64,
    /// Embedded parent preview (server-resolved). Empty sender with
    /// reply_to>0 = parent was deleted.
    pub reply_to_sender: String,
    pub reply_to_sender_uid: i64,
    pub reply_to_content: String,
    /// See MessageReceivedPayload.encrypted / decrypt_error.
    pub encrypted: bool,
    pub decrypt_error: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<ReactionSummaryPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmHistoryReceivedPayload {
    pub peer: String,
    pub peer_uid: i64,
    pub messages: Vec<DmHistoryMessagePayload>,
    pub has_more: bool,
    pub has_more_after: bool,
    /// Echoes the request mode so the renderer routes the reply:
    /// around_id>0 → replace window; after_id>0 → append newer; both 0 →
    /// older/most-recent prepend.
    pub around_id: i64,
    pub after_id: i64,
    /// Echoed too: all three 0 marks the newest page (review B4).
    pub before_id: i64,
}

pub fn emit_dm_conversations_received(payload: DmConversationsReceivedPayload) {
    emit(CoreEvent::DmConversationsReceived(payload));
}

pub fn emit_dm_history_received(payload: DmHistoryReceivedPayload) {
    emit(CoreEvent::DmHistoryReceived(payload));
}

/// `dm_read_synced`: another device of ours read (or marked unread) the
/// conversation with `peer_uid` up to message `up_to_id`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmReadSyncedPayload {
    pub peer_uid: i64,
    pub up_to_id: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub manual_unread: bool,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub unread_count: i64,
}

pub fn emit_dm_read_synced(peer_uid: i64, up_to_id: i64, manual_unread: bool, unread_count: i64) {
    emit(CoreEvent::DmReadSynced(DmReadSyncedPayload {
        peer_uid,
        up_to_id,
        manual_unread,
        unread_count,
    }));
}

// --- Message deletion ---

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmMessageDeleteRespondedPayload {
    pub success: bool,
    pub message: String,
    pub peer: String,
    pub peer_uid: i64,
    pub message_id: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmMessageDeletedPayload {
    pub peer: String,
    pub peer_uid: i64,
    pub message_id: i64,
    pub deleted_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelMessageDeleteRespondedPayload {
    pub success: bool,
    pub message: String,
    pub server_id: String,
    pub channel_id: String,
    pub message_id: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelMessageDeletedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub message_id: i64,
    pub deleted_at: i64,
    pub deleted_by: String,
    pub deleted_by_uid: i64,
}

pub fn emit_dm_message_delete_responded(payload: DmMessageDeleteRespondedPayload) {
    emit(CoreEvent::DmMessageDeleteResponded(payload));
}

pub fn emit_dm_message_deleted(payload: DmMessageDeletedPayload) {
    emit(CoreEvent::DmMessageDeleted(payload));
}

pub fn emit_channel_message_delete_responded(payload: ChannelMessageDeleteRespondedPayload) {
    emit(CoreEvent::ChannelMessageDeleteResponded(payload));
}

pub fn emit_channel_message_deleted(payload: ChannelMessageDeletedPayload) {
    emit(CoreEvent::ChannelMessageDeleted(payload));
}

// --- Message editing (mirrors delete) ---

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmMessageEditRespondedPayload {
    pub success: bool,
    pub message: String,
    pub peer: String,
    pub peer_uid: i64,
    pub message_id: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmMessageEditedPayload {
    pub peer: String,
    pub peer_uid: i64,
    pub message_id: i64,
    pub content: String,
    pub edited_at: i64,
    /// See MessageReceivedPayload.encrypted / decrypt_error.
    pub encrypted: bool,
    pub decrypt_error: String,
}

// ── E2EE DMs ─────────────────────────────────────────────────────
// See docs/superpowers/specs/2026-09-03-e2ee-dms-design.md.

/// `e2ee_status_changed`: after login bootstrap, setup, unlock, reset,
/// a remote rotation of our own keys, and logout.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct E2eeStatusPayload {
    pub supported: bool,
    /// "unavailable" | "not_set_up" | "locked" | "ready"
    pub status: String,
    pub key_id: u32,
    /// Our identity fingerprint when ready; "" otherwise.
    pub fingerprint: String,
}

/// `e2ee_peer_changed`: a peer's pinned identity changed (they reset
/// their keys). The renderer surfaces it in the conversation.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct E2eePeerChangedPayload {
    pub username: String,
    pub uid: i64,
    pub key_id: u32,
    pub fingerprint: String,
}

pub fn emit_e2ee_status_changed(payload: E2eeStatusPayload) {
    emit(CoreEvent::E2eeStatusChanged(payload));
}

pub fn emit_e2ee_peer_changed(payload: E2eePeerChangedPayload) {
    emit(CoreEvent::E2eePeerChanged(payload));
}

/// `voice_e2ee_state`: the MLS group behind the current voice channel —
/// "joining" | "ready" | "resyncing" | "quarantine" | "failed". See
/// docs/superpowers/specs/2026-09-03-mls-voice-channel-encryption-design.md.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceE2eeStatePayload {
    pub server_id: String,
    pub channel_id: String,
    pub state: String,
    pub epoch: u64,
    pub members: u32,
    /// Members whose leaf identity did not verify against central.
    pub unverified: Vec<String>,
    /// 20-digit spoken Voice Privacy Code derived from `MlsGroup::epoch_authenticator`
    /// while `state == "ready"` (empty otherwise).
    pub privacy_code: String,
}

pub fn emit_voice_e2ee_state(payload: VoiceE2eeStatePayload) {
    emit(CoreEvent::VoiceE2eeState(payload));
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelMessageEditRespondedPayload {
    pub success: bool,
    pub message: String,
    pub server_id: String,
    pub channel_id: String,
    pub message_id: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelMessageEditedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub message_id: i64,
    pub content: String,
    pub edited_at: i64,
    pub editor: String,
    pub editor_uid: i64,
    pub encrypted: bool,
    pub decrypt_error: String,
    /// Encrypted channels: the real metadata + key of each attachment
    /// bound to this message (the server rows carry stand-ins).
    pub encrypted_attachments: Vec<EncryptedAttachmentMetaPayload>,
    /// Re-evaluated at edit time (see ChannelMessagePayload).
    pub suppress_embeds: bool,
}

pub fn emit_dm_message_edit_responded(payload: DmMessageEditRespondedPayload) {
    emit(CoreEvent::DmMessageEditResponded(payload));
}

pub fn emit_dm_message_edited(payload: DmMessageEditedPayload) {
    emit(CoreEvent::DmMessageEdited(payload));
}

pub fn emit_channel_message_edit_responded(payload: ChannelMessageEditRespondedPayload) {
    emit(CoreEvent::ChannelMessageEditResponded(payload));
}

pub fn emit_channel_message_edited(payload: ChannelMessageEditedPayload) {
    emit(CoreEvent::ChannelMessageEdited(payload));
}

// --- Custom server pictures ---

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerPictureUpdateRespondedPayload {
    pub success: bool,
    pub message: String,
    pub server_id: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerPictureReceivedPayload {
    pub server_id: i32,
    pub version: String,
    /// Pre-encoded `data:image/...;base64,...` URL ready to drop into
    /// an <img src>. Empty string when the server has no picture set.
    pub data: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerPictureChangedPayload {
    pub server_id: i32,
    pub version: String,
}

pub fn emit_server_picture_update_responded(payload: ServerPictureUpdateRespondedPayload) {
    emit(CoreEvent::ServerPictureUpdateResponded(payload));
}

pub fn emit_server_picture_received(payload: ServerPictureReceivedPayload) {
    emit(CoreEvent::ServerPictureReceived(payload));
}

pub fn emit_server_picture_changed(payload: ServerPictureChangedPayload) {
    emit(CoreEvent::ServerPictureChanged(payload));
}

/// Convert raw image bytes into a data URL ready for an <img src>.
/// Sniffs JPEG/PNG magic bytes; falls back to image/jpeg if neither
/// matches. Returns an empty string when `bytes` is empty.
pub fn bytes_to_data_url(bytes: &[u8]) -> String {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;

    if bytes.is_empty() {
        return String::new();
    }
    let mime = if bytes.len() >= 4 && bytes[..4] == [0x89, 0x50, 0x4E, 0x47] {
        "image/png"
    } else if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        "image/jpeg"
    } else {
        "image/jpeg"
    };
    let b64 = STANDARD.encode(bytes);
    format!("data:{};base64,{}", mime, b64)
}

// ── P2P DM call payloads ─────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallCandidatePayload {
    /// "VOICE" | "MEDIA" — proto CallCandidate.Socket name.
    pub socket: String,
    /// "HOST" | "SRFLX" — proto CallCandidate.Kind name.
    pub kind: String,
    pub ip: String,
    pub port: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallStreamMetaPayload {
    pub codec: i32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub has_audio: bool,
    #[serde(default)]
    pub takeover_enabled: bool,
    #[serde(default)]
    pub takeover_friends_only: bool,
    #[serde(default)]
    pub annotations_enabled: bool,
    #[serde(default)]
    pub annotations_friends_only: bool,
}

/// Mirror of proto `CallSignal` as the renderer sees it. `kind` is the
/// proto enum name ("INVITE", "ACCEPT", …) so the renderer's state
/// machine and `send_call_signal` speak the same vocabulary.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallSignalPayload {
    pub kind: String,
    pub call_id: String,
    pub from: String,
    pub from_uid: i64,
    pub to: String,
    /// base64 of the 32-byte X25519 public key (INVITE / ACCEPT).
    pub pub_key: Option<String>,
    pub candidates: Vec<CallCandidatePayload>,
    pub stream: Option<CallStreamMetaPayload>,
    pub timestamp: i64,
    /// base64 Ed25519 signature over the ephemeral key by the sender's
    /// E2EE identity (+ the identity generation). None / 0 = unsigned.
    /// Opaque to the renderer — handed back into `call_connect`.
    pub pub_key_sig: Option<String>,
    pub key_id: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallConnectedPayload {
    pub call_id: String,
    pub rtt_ms: f64,
    /// "host" | "srflx" — which candidate kind the voice socket landed on.
    pub path: String,
    /// The peer's ephemeral key was signed by their E2EE identity and
    /// verified against the pinned one. False = the peer has no E2EE
    /// keys (the exchange is sealed but unauthenticated, as before).
    pub verified: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallFailedPayload {
    pub call_id: String,
    /// "no_path" | "stun" | "bind" | "aborted"
    pub reason: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallDroppedPayload {
    pub call_id: String,
    pub reason: String,
}

pub fn emit_call_signal(p: CallSignalPayload) { emit(CoreEvent::CallSignal(p)); }
pub fn emit_call_connected(p: CallConnectedPayload) { emit(CoreEvent::CallConnected(p)); }
pub fn emit_call_failed(p: CallFailedPayload) { emit(CoreEvent::CallFailed(p)); }
pub fn emit_call_dropped(p: CallDroppedPayload) { emit(CoreEvent::CallDropped(p)); }

// ── Threads & Forums ─────────────────────────────────────────────

pub const THREAD_CREATE_RESPONDED: &str = "thread_create_responded";
pub const THREAD_CREATED: &str = "thread_created";
pub const THREAD_LIST_RECEIVED: &str = "thread_list_received";
pub const THREAD_UPDATE_RESPONDED: &str = "thread_update_responded";
pub const THREAD_UPDATED: &str = "thread_updated";
pub const THREAD_DELETE_RESPONDED: &str = "thread_delete_responded";
pub const THREAD_DELETED: &str = "thread_deleted";
pub const THREAD_MEMBERS_RECEIVED: &str = "thread_members_received";
pub const THREAD_MEMBER_UPDATED: &str = "thread_member_updated";
pub const FORUM_TAGS_UPDATED: &str = "forum_tags_updated";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadCreateRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub thread: Option<ThreadInfoPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadCreatedPayload {
    pub server_id: String,
    pub thread: ThreadInfoPayload,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadListReceivedPayload {
    pub server_id: String,
    pub parent_channel_id: String,
    pub archived: bool,
    pub success: bool,
    pub message: String,
    pub threads: Vec<ThreadInfoPayload>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadUpdateRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub thread: Option<ThreadInfoPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadUpdatedPayload {
    pub server_id: String,
    pub thread: ThreadInfoPayload,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadDeleteRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub thread_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadDeletedPayload {
    pub server_id: String,
    pub thread_id: String,
    pub parent_channel_id: String,
    pub parent_message_id: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadMembersReceivedPayload {
    pub server_id: String,
    pub thread_id: String,
    pub success: bool,
    pub message: String,
    pub member_uids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadMemberUpdatedPayload {
    pub server_id: String,
    pub thread_id: String,
    pub parent_channel_id: String,
    pub uid: i64,
    pub joined: bool,
    pub member_count: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForumTagsUpdatedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub tags: Vec<ForumTagPayload>,
}

pub fn emit_thread_create_responded(p: ThreadCreateRespondedPayload) { emit(CoreEvent::ThreadCreateResponded(p)); }
pub fn emit_thread_created(p: ThreadCreatedPayload) { emit(CoreEvent::ThreadCreated(p)); }
pub fn emit_thread_list_received(p: ThreadListReceivedPayload) { emit(CoreEvent::ThreadListReceived(p)); }
pub fn emit_thread_update_responded(p: ThreadUpdateRespondedPayload) { emit(CoreEvent::ThreadUpdateResponded(p)); }
pub fn emit_thread_updated(p: ThreadUpdatedPayload) { emit(CoreEvent::ThreadUpdated(p)); }
pub fn emit_thread_delete_responded(p: ThreadDeleteRespondedPayload) { emit(CoreEvent::ThreadDeleteResponded(p)); }
pub fn emit_thread_deleted(p: ThreadDeletedPayload) { emit(CoreEvent::ThreadDeleted(p)); }
pub fn emit_thread_members_received(p: ThreadMembersReceivedPayload) { emit(CoreEvent::ThreadMembersReceived(p)); }
pub fn emit_thread_member_updated(p: ThreadMemberUpdatedPayload) { emit(CoreEvent::ThreadMemberUpdated(p)); }
pub fn emit_forum_tags_updated(p: ForumTagsUpdatedPayload) { emit(CoreEvent::ForumTagsUpdated(p)); }

// ── Notifications, read state, typing ────────────────────────────

pub const CHANNEL_READ_SYNCED: &str = "channel_read_synced";
pub const TYPING_RECEIVED: &str = "typing_received";
pub const DM_TYPING_RECEIVED: &str = "dm_typing_received";
pub const NOTIFICATION_SETTINGS_RECEIVED: &str = "notification_settings_received";
pub const NOTIFICATION_SETTING_UPDATED: &str = "notification_setting_updated";
pub const NOTIFICATION_SETTING_SYNCED: &str = "notification_setting_synced";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelReadStatePayload {
    pub channel_id: String,
    pub last_read_id: i64,
    pub manual_unread: bool,
    pub mention_count: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelReadSyncedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub up_to_id: i64,
    pub mention_count: i32,
    pub manual_unread: bool,
    pub server_wide: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TypingReceivedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub uid: i64,
    pub username: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmTypingReceivedPayload {
    pub uid: i64,
    pub username: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NotificationSettingPayload {
    pub scope: i32,
    pub server_id: i64,
    pub target_id: String,
    pub level: i32,
    pub muted_until: i64,
    pub suppress_everyone: bool,
    pub suppress_roles: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationSettingsReceivedPayload {
    pub settings: Vec<NotificationSettingPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationSettingUpdatedPayload {
    pub success: bool,
    pub message: String,
    pub setting: Option<NotificationSettingPayload>,
}

pub fn emit_channel_read_synced(p: ChannelReadSyncedPayload) {
    emit(CoreEvent::ChannelReadSynced(p));
}

pub fn emit_typing_received(p: TypingReceivedPayload) {
    emit(CoreEvent::TypingReceived(p));
}

pub fn emit_dm_typing_received(p: DmTypingReceivedPayload) {
    emit(CoreEvent::DmTypingReceived(p));
}

pub fn emit_notification_settings_received(p: NotificationSettingsReceivedPayload) {
    emit(CoreEvent::NotificationSettingsReceived(p));
}

pub fn emit_notification_setting_updated(p: NotificationSettingUpdatedPayload) {
    emit(CoreEvent::NotificationSettingUpdated(p));
}

pub fn emit_notification_setting_synced(p: NotificationSettingPayload) {
    emit(CoreEvent::NotificationSettingSynced(p));
}

// ── Message reactions ────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactionSummaryPayload {
    pub emoji: String,
    pub count: i32,
    pub me: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_uids: Vec<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReactionDeltaOp {
    Added,
    Removed,
    ClearedEmoji,
    ClearedAll,
}

impl ReactionDeltaOp {
    pub fn from_proto(value: i32) -> Self {
        match value {
            1 => Self::Removed,
            2 => Self::ClearedEmoji,
            3 => Self::ClearedAll,
            _ => Self::Added,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageReactionsUpdatedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub message_id: i64,
    pub op: ReactionDeltaOp,
    pub emoji: String,
    pub actor_uid: i64,
    pub target_uid: i64,
    pub new_count: i32,
    pub sample_uids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactionActionRespondedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub message_id: i64,
    pub emoji: String,
    pub success: bool,
    pub message: String,
    pub is_remove: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactionUserPayload {
    pub uid: i64,
    pub username: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactionUserGroupPayload {
    pub emoji: String,
    pub total_count: i32,
    pub users: Vec<ReactionUserPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactionUsersReceivedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub message_id: i64,
    pub success: bool,
    pub groups: Vec<ReactionUserGroupPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmReactionUpdatedPayload {
    pub user_a_uid: i64,
    pub user_b_uid: i64,
    pub message_id: i64,
    pub op: ReactionDeltaOp,
    pub emoji: String,
    pub actor_uid: i64,
    pub new_count: i32,
    pub sample_uids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DmReactionActionRespondedPayload {
    pub peer_uid: i64,
    pub message_id: i64,
    pub emoji: String,
    pub success: bool,
    pub message: String,
}

pub fn emit_message_reactions_updated(p: MessageReactionsUpdatedPayload) {
    emit(CoreEvent::MessageReactionsUpdated(p));
}

pub fn emit_reaction_action_responded(p: ReactionActionRespondedPayload) {
    emit(CoreEvent::ReactionActionResponded(p));
}

pub fn emit_reaction_users_received(p: ReactionUsersReceivedPayload) {
    emit(CoreEvent::ReactionUsersReceived(p));
}

pub fn emit_dm_reaction_updated(p: DmReactionUpdatedPayload) {
    emit(CoreEvent::DmReactionUpdated(p));
}

pub fn emit_dm_reaction_action_responded(p: DmReactionActionRespondedPayload) {
    emit(CoreEvent::DmReactionActionResponded(p));
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamPluginDataPayload {
    pub from_uid: i64,
    pub stream_id: String,
    pub plugin_id: String,
    pub seq: u64,
    pub is_snapshot: bool,
    pub body: Vec<u8>,
}

pub fn emit_stream_plugin_data(p: StreamPluginDataPayload) {
    emit(CoreEvent::StreamPluginData(p));
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamAnnotationPayload {
    pub from_uid: i64,
    pub stream_owner_uid: i64,
    pub body: Vec<u8>,
}

pub fn emit_stream_annotation(p: StreamAnnotationPayload) {
    emit(CoreEvent::StreamAnnotation(p));
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamAnnotationPolicyPayload {
    pub owner_uid: i64,
    pub enabled: bool,
    pub friends_only: bool,
}

pub fn emit_stream_annotation_policy(p: StreamAnnotationPolicyPayload) {
    emit(CoreEvent::StreamAnnotationPolicy(p));
}

// ── Community Soundboards ─────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundboardConfigPayload {
    pub max_sounds: i32,
    pub max_file_bytes: i64,
    pub max_duration_ms: i32,
    pub max_concurrent_plays: i32,
}

impl Default for SoundboardConfigPayload {
    fn default() -> Self {
        Self {
            max_sounds: 32,
            max_file_bytes: 512 * 1024,
            max_duration_ms: 15_000,
            max_concurrent_plays: 8,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundboardSoundPayload {
    pub id: i64,
    pub name: String,
    pub emoji: String,
    pub uploader_uid: i64,
    pub uploader_name: String,
    pub created_at: i64,
    pub duration_ms: i32,
    pub size_bytes: i64,
    pub volume_percent: i32,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundboardListReceivedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub sounds: Vec<SoundboardSoundPayload>,
    pub config: SoundboardConfigPayload,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundboardUpsertPayload {
    pub server_id: String,
    pub sound: SoundboardSoundPayload,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundboardDeletedPayload {
    pub server_id: String,
    pub sound_id: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundboardActionRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub action: String,
    pub sound_id: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundboardConfigUpdatedPayload {
    pub server_id: String,
    pub config: SoundboardConfigPayload,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundboardConfigUpdateRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub config: SoundboardConfigPayload,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundboardPlayEventPayload {
    pub server_id: String,
    pub channel_id: String,
    pub sound_id: i64,
    pub uid: i64,
    pub play_id: u64,
    pub duration_ms: i32,
    pub volume_percent: i32,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundboardPlayRejectedPayload {
    pub server_id: String,
    pub sound_id: i64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundboardUserPlayingPayload {
    pub uid: i64,
    pub playing: bool,
}

pub fn emit_soundboard_list_received(p: SoundboardListReceivedPayload) {
    emit(CoreEvent::SoundboardListReceived(p));
}
pub fn emit_soundboard_upsert(p: SoundboardUpsertPayload) {
    emit(CoreEvent::SoundboardUpsert(p));
}
pub fn emit_soundboard_deleted(p: SoundboardDeletedPayload) {
    emit(CoreEvent::SoundboardDeleted(p));
}
pub fn emit_soundboard_action_responded(p: SoundboardActionRespondedPayload) {
    emit(CoreEvent::SoundboardActionResponded(p));
}
pub fn emit_soundboard_config_updated(p: SoundboardConfigUpdatedPayload) {
    emit(CoreEvent::SoundboardConfigUpdated(p));
}
pub fn emit_soundboard_config_update_responded(p: SoundboardConfigUpdateRespondedPayload) {
    emit(CoreEvent::SoundboardConfigUpdateResponded(p));
}
pub fn emit_soundboard_play_event(p: SoundboardPlayEventPayload) {
    emit(CoreEvent::SoundboardPlayEvent(p));
}
pub fn emit_soundboard_play_rejected(p: SoundboardPlayRejectedPayload) {
    emit(CoreEvent::SoundboardPlayRejected(p));
}
pub fn emit_soundboard_user_playing(uid: i64, playing: bool) {
    emit(CoreEvent::SoundboardUserPlaying(SoundboardUserPlayingPayload { uid, playing }));
}

// --- Direct P2P file transfers ---

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct P2pTransferRemovedPayload {
    pub transfer_id: String,
}

pub fn emit_p2p_transfer_update(snapshot: crate::p2p_transfer::TransferSnapshot) {
    emit(CoreEvent::P2pTransferUpdate(snapshot));
}

pub fn emit_p2p_transfer_removed(transfer_id: String) {
    emit(CoreEvent::P2pTransferRemoved(P2pTransferRemovedPayload { transfer_id }));
}

pub fn emit_p2p_transfer_settings_updated(p: crate::p2p_transfer::P2pTransferSettingsPayload) {
    emit(CoreEvent::P2pTransferSettingsUpdated(p));
}

// --- Community server-side clipping & Clips Gallery ---

pub const CLIP_CONFIG_UPDATED: &str = "clip_config_updated";
pub const CLIP_CONFIG_UPDATE_RESPONDED: &str = "clip_config_update_responded";
pub const CLIP_CREATED: &str = "clip_created";
pub const CLIP_LIST_RECEIVED: &str = "clip_list_received";
pub const CLIP_DELETE_RESPONDED: &str = "clip_delete_responded";
pub const CLIP_DELETED: &str = "clip_deleted";
pub const CLIP_GALLERY_UPSERTED: &str = "clip_gallery_upserted";
pub const STREAM_CLIP_LIMIT_REACHED: &str = "stream_clip_limit_reached";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommunityClipConfigPayload {
    /// 0 = Off, 1 = RAM (default), 2 = Disk.
    pub dvr_mode: i32,
    pub max_clippable_streams: i32,
    pub max_duration_secs: i32,
    pub dvr_buffer_cap_mb: i32,
    pub clip_storage_cap_mb: i32,
    pub private_retention_days: i32,
    pub gallery_retention_days: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommunityClipInfoPayload {
    pub id: i64,
    pub is_published: bool,
    pub title: String,
    pub clipped_by_uid: i64,
    pub clipped_by_name: String,
    pub streamer_uid: i64,
    pub streamer_name: String,
    pub channel_id: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub duration_ms: i32,
    pub width: u32,
    pub height: u32,
    pub size_bytes: i64,
    pub has_thumbnail: bool,
    pub sealed_keys: Vec<u8>,
    pub codec: i32,
    pub stream_id: String,
    /// Non-empty when clipped from a direct window/game stream; empty for screenshares.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_app: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipConfigUpdatedPayload {
    pub server_id: String,
    pub config: CommunityClipConfigPayload,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipConfigUpdateRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub config: CommunityClipConfigPayload,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipCreatedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub clip: Option<CommunityClipInfoPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipListReceivedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub my_clips: Vec<CommunityClipInfoPayload>,
    pub gallery_clips: Vec<CommunityClipInfoPayload>,
    pub unshared_clips: Vec<CommunityClipInfoPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipDeleteRespondedPayload {
    pub server_id: String,
    pub success: bool,
    pub message: String,
    pub clip_id: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipDeletedPayload {
    pub server_id: String,
    pub clip_id: i64,
    pub was_published: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipGalleryUpsertedPayload {
    pub server_id: String,
    pub clip: CommunityClipInfoPayload,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamClipLimitReachedPayload {
    pub server_id: String,
    pub channel_id: String,
    pub max_clippable_streams: i32,
    pub active_clippable_streams: i32,
    pub message: String,
}

pub fn emit_clip_config_updated(p: ClipConfigUpdatedPayload) {
    emit(CoreEvent::ClipConfigUpdated(p));
}
pub fn emit_clip_config_update_responded(p: ClipConfigUpdateRespondedPayload) {
    emit(CoreEvent::ClipConfigUpdateResponded(p));
}
pub fn emit_clip_created(p: ClipCreatedPayload) {
    emit(CoreEvent::ClipCreated(p));
}
pub fn emit_clip_list_received(p: ClipListReceivedPayload) {
    emit(CoreEvent::ClipListReceived(p));
}
pub fn emit_clip_delete_responded(p: ClipDeleteRespondedPayload) {
    emit(CoreEvent::ClipDeleteResponded(p));
}
pub fn emit_clip_deleted(p: ClipDeletedPayload) {
    emit(CoreEvent::ClipDeleted(p));
}
pub fn emit_clip_gallery_upserted(p: ClipGalleryUpsertedPayload) {
    emit(CoreEvent::ClipGalleryUpserted(p));
}
pub fn emit_stream_clip_limit_reached(p: StreamClipLimitReachedPayload) {
    emit(CoreEvent::StreamClipLimitReached(p));
}
