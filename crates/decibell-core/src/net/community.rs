//! Community server client. Each entry in `AppState.communities` owns
//! one of these. Auth handshake is part of `connect`; subsequent
//! requests (channel ops, voice, streaming, attachments) go through
//! the protocol-helper methods (send_channel_message, etc.) and are
//! wired up to user-facing commands as their feature PRs land.
//!
//! PR3 scope: route_packets handles only CommunityAuthRes — that's
//! the response that establishes a community session and ships the
//! channel list. Future PRs add handlers for messages, channel
//! lifecycle, voice presence, streaming, invites, members.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;

use super::connection::{backoff_duration, build_packet, Connection};
use super::proto::*;
use crate::events;
use crate::state::AppState;

fn forum_tag_payload(t: ForumTag) -> events::ForumTagPayload {
    events::ForumTagPayload {
        id: t.id,
        name: t.name,
        color: t.color,
        emoji: t.emoji,
        moderated: t.moderated,
        position: t.position,
    }
}

fn thread_info_payload(t: ThreadInfo) -> events::ThreadInfoPayload {
    events::ThreadInfoPayload {
        id: t.id,
        parent_channel_id: t.parent_channel_id,
        parent_message_id: t.parent_message_id,
        name: t.name,
        creator_uid: t.creator_uid,
        creator_name: t.creator_name,
        created_at: t.created_at,
        archived: t.archived,
        archived_at: t.archived_at,
        locked: t.locked,
        pinned: t.pinned,
        auto_archive_minutes: t.auto_archive_minutes,
        message_count: t.message_count,
        last_message_id: t.last_message_id,
        last_activity_at: t.last_activity_at,
        member_count: t.member_count,
        joined: t.joined,
        tag_ids: t.tag_ids,
        starter_message_id: t.starter_message_id,
        starter_preview: t.starter_preview,
        starter_attachment_count: t.starter_attachment_count,
        starter_thumbnail: t.starter_thumbnail.map(map_attachment),
        encrypted: t.encrypted,
        parent_message_sender: t.parent_message_sender,
        parent_message_preview: t.parent_message_preview,
    }
}

/// Map a wire-format ChannelInfo to the bus-side ChannelInfoPayload.
fn channel_info_payload(c: ChannelInfo) -> events::ChannelInfoPayload {
    events::ChannelInfoPayload {
        id: c.id,
        name: c.name,
        r#type: match channel_info::Type::try_from(c.r#type) {
            Ok(channel_info::Type::Text) => "text",
            Ok(channel_info::Type::Voice) => "voice",
            Ok(channel_info::Type::Category) => "category",
            Ok(channel_info::Type::Forum) => "forum",
            Err(_) => "unknown",
        }
        .to_string(),
        voice_bitrate_kbps: c.voice_bitrate_kbps,
        retention_days_text: c.retention_days_text,
        retention_days_image: c.retention_days_image,
        retention_days_video: c.retention_days_video,
        retention_days_document: c.retention_days_document,
        retention_days_audio: c.retention_days_audio,
        my_permissions: c.my_permissions,
        slowmode_seconds: c.slowmode_seconds,
        encrypted: c.encrypted,
        permissions_synced: c.permissions_synced,
        category_sync: c.category_sync,
        topic: c.topic,
        forum_tags: c.forum_tags.into_iter().map(forum_tag_payload).collect(),
        default_auto_archive_minutes: c.default_auto_archive_minutes,
        default_forum_sort: c.default_forum_sort,
        require_forum_tag: c.require_forum_tag,
        last_message_id: c.last_message_id,
        voice_user_limit: c.voice_user_limit,
    }
}

fn member_info_payload(m: MemberInfo) -> events::MemberInfoPayload {
    events::MemberInfoPayload {
        username: m.username,
        uid: m.uid,
        joined_at: m.joined_at,
        nickname: m.nickname,
        is_owner: m.is_owner,
        is_online: m.is_online,
        role_ids: m.role_ids,
        timed_out_until: m.timed_out_until,
    }
}

pub(crate) fn map_attachment(a: Attachment) -> events::AttachmentPayload {
    events::AttachmentPayload {
        id: a.id,
        message_id: a.message_id,
        kind: match attachment::Kind::try_from(a.kind) {
            Ok(attachment::Kind::Image) => "image",
            Ok(attachment::Kind::Video) => "video",
            Ok(attachment::Kind::Document) => "document",
            Ok(attachment::Kind::Audio) => "audio",
            Err(_) => "unknown",
        }
        .to_string(),
        filename: a.filename,
        mime: a.mime,
        size_bytes: a.size_bytes,
        url: a.url,
        position: a.position,
        created_at: a.created_at,
        purged_at: a.purged_at,
        width: a.width,
        height: a.height,
        thumbnail_size_bytes: a.thumbnail_size_bytes,
        thumbnail_sizes_mask: a.thumbnail_sizes_mask,
        duration_ms: a.duration_ms,
        placeholder: a.placeholder,
        encrypted: a.encrypted,
    }
}

/// What a successful COMMUNITY_AUTH_RES naming the server's central id
/// does to the client's key in `AppState.communities`.
#[derive(Debug, PartialEq)]
enum Rekey {
    /// Stay under the current id (with the reason worth logging, if any).
    Keep(Option<&'static str>),
    /// Move onto this central id.
    To(String),
}

/// Decide whether the client opened as `current` (connected to
/// `host:port`) may move onto the id the server reports. The community's
/// claim is untrusted; central's record (`net/directory.rs`) is not:
///
/// * only a synthetic id — the connection's own "host:port", what an
///   invite join opens under — is ever re-keyed. A client opened under a
///   central id already has its real key;
/// * central must put the reported id at this very host:port;
/// * a client already filed under that id stays unless it is connected to
///   the same address (a stale earlier attempt at this server).
fn rekey_decision(
    current: &str,
    host: &str,
    port: u16,
    reported: i64,
    central_record: Option<(String, u16)>,
    occupant: Option<(String, u16)>,
) -> Rekey {
    if reported <= 0 {
        return Rekey::Keep(None);
    }
    let real = reported.to_string();
    if real == current {
        return Rekey::Keep(None);
    }
    let same_addr = |h: &str, p: u16| p == port && h.eq_ignore_ascii_case(host);
    let synthetic = current
        .rsplit_once(':')
        .is_some_and(|(h, p)| p.parse::<u16>().ok().is_some_and(|p| same_addr(h, p)));
    if !synthetic {
        return Rekey::Keep(Some("the connection already has its central id"));
    }
    match central_record {
        None => return Rekey::Keep(Some("central has no address on record for that id")),
        Some((h, p)) if !same_addr(&h, p) => {
            return Rekey::Keep(Some("central puts that id at a different address"))
        }
        Some(_) => {}
    }
    if let Some((h, p)) = occupant {
        if !same_addr(&h, p) {
            return Rekey::Keep(Some("a connection to another address already holds that id"));
        }
    }
    Rekey::To(real)
}

pub struct CommunityClient {
    connection: Option<Connection>,
    router_task: Option<JoinHandle<()>>,
    reconnect_task: Option<JoinHandle<()>>,
    ping_task: Option<JoinHandle<()>>,
    pub server_id: String,
    pub host: String,
    pub port: u16,
    /// The newest token (refreshes replace it). Only ever sent inside a
    /// COMMUNITY_AUTH_REQ / SESSION_TOKEN_UPDATE payload: community packets
    /// carry no per-packet `auth_token` (the server never reads it, and a
    /// relayed copy of a packet must not hand the token on).
    pub jwt: String,
    /// The token this connection authenticated with. The server derives
    /// the session's UDP key from it (its tail), so media engines must use
    /// this one even after a refresh replaced `jwt`.
    pub auth_jwt: String,
    /// Populated from CommunityAuthResponse. 0 means the server didn't
    /// report an attachment endpoint (old server or HTTP disabled).
    pub attachment_port: u16,
    /// Per-file upload cap reported by the server. 0 = unlimited.
    pub max_attachment_bytes: i64,
    /// sha256-hex of the TLS certificate accepted for this connection. The
    /// attachment HTTPS listener shares it, so Electron's certificate
    /// verifier pins the attachment host to this value.
    pub cert_fingerprint: String,
    /// What the routers of this client's connections tell each other and
    /// the rest of the core (see [`SessionFlags`]).
    flags: Arc<SessionFlags>,
    /// Wakes the connect loop out of its back-off now (a click on the tile,
    /// a certificate trusted): [`CommunityClient::retry_now`].
    retry: Arc<tokio::sync::Notify>,
}

/// Shared by a client and the router of each of its connections.
#[derive(Default)]
struct SessionFlags {
    /// Set once the server has told us this connection is over for good:
    /// a failed COMMUNITY_AUTH_RES (the server closes the socket after
    /// every rejection, and the same JWT with no invite can't do better
    /// next time), a MEMBERSHIP_REVOKED (kick/ban), or a successful leave.
    /// The read loop consults it when the socket drops: without it the
    /// reconnect loop ran forever after a kick — re-auth, get `not_member`,
    /// toast "Couldn't join server", back off, repeat every 30 s.
    terminated: AtomicBool,
    /// The community accepted this connection's authentication and the
    /// connection is still up: a live session (voice, streams, the
    /// channels' delivery ride on it). Cleared when its read loop ends.
    signed_in: AtomicBool,
    /// This connection was opened by the core on its own (the sign-in's
    /// auto-rejoin, another device's join, or a reconnect), not by a join
    /// the user asked for: its answer says so (`rejoin`).
    rejoin: AtomicBool,
    /// This device sent LEAVE_SERVER_REQ on this session (cleared if the
    /// community refuses the leave): a MEMBERSHIP_REMOVED push arriving
    /// before the community's answer leaves this session alone (K2 case 1).
    leave_sent: AtomicBool,
    /// Central told us this account's membership ended (MEMBERSHIP_REMOVED,
    /// a19): a running connect loop stops without signing in, and a
    /// core-opened connection leaves quietly once answered (K2 cases 3–5).
    removed_elsewhere: AtomicBool,
    /// When the community accepted this session's authentication (for the
    /// 10 s grace in K2 case 3). Cleared when its read loop ends.
    signed_in_at: std::sync::Mutex<Option<std::time::Instant>>,
    /// The community's last sign-in answer said it is public (`public_listing`): it adds
    /// whoever signs in without an invite, so a session the core opened may have added the
    /// account. A private one accepts members only: a session there never did (K2 case 3).
    public: AtomicBool,
    /// The token (as this device holds it) presented on the current
    /// connection.
    presented: std::sync::Mutex<Option<String>>,
    /// A token the community refused for itself (`"auth"`: it didn't
    /// verify or had expired, its device was signed out, the community
    /// couldn't record us). The connect loop doesn't present it again: it
    /// waits for central's next one (a resume, a renewal). Audit 2, V-1.
    refused: std::sync::Mutex<Option<String>>,
}

/// The core's own connection reads a community's refusal (its codes:
/// `src/community/main.cpp`, COMMUNITY_AUTH_REQ). Only `not_member` and
/// `banned` say the community no longer has us: the client ends, and the UI
/// drops the membership. `auth` is about this token: the loop waits for
/// central's next one. Anything else (an older server's answer without a
/// code included) is tried again on the back-off. Nothing but those two
/// ends a membership (audit 2, V-1).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    Gone,
    Token,
    Retry,
}

pub(crate) fn refusal(error_code: &str) -> Refusal {
    match error_code {
        "not_member" | "banned" => Refusal::Gone,
        "auth" => Refusal::Token,
        _ => Refusal::Retry,
    }
}

/// How old a core-opened live session may be and still count as a race with a
/// removal (a connect that re-added the account right after another device
/// left): younger leaves again quietly; older is left alone (K2 case 3, a19).
pub(crate) const REMOVED_REJOIN_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemovalKind {
    Spared,
    Leave,
    Answering,
    Woken,
    Drop,
}

pub(crate) enum Removal {
    Spared,
    Leave(mpsc::Sender<Vec<u8>>),
    Answering,
    Woken,
    Drop,
}

/// Pure decision for K2 (a19): given a client's state when central pushes
/// `MEMBERSHIP_REMOVED`, decide whether to leave it alone, quietly leave it,
/// let its in-flight sign-in answer decide, wake its connect loop, or drop it.
/// `public`: the community said it takes invite-less joins. Only there can a session the
/// core opened have re-added the account; a private community accepted it as the member it
/// already was (invited again since the removal), and leaving would need a new invite.
pub(crate) fn removal(
    terminated: bool,
    leave_sent: bool,
    alive: bool,
    rejoin: bool,
    signed_in_for: Option<std::time::Duration>,
    public: bool,
    loop_running: bool,
) -> RemovalKind {
    if terminated || leave_sent {
        return RemovalKind::Spared;
    }
    if alive {
        if !rejoin {
            return RemovalKind::Spared;
        }
        return match signed_in_for {
            Some(age) if age >= REMOVED_REJOIN_GRACE => RemovalKind::Spared,
            Some(_) if !public => RemovalKind::Spared,
            Some(_) => RemovalKind::Leave,
            None => RemovalKind::Answering,
        };
    }
    if loop_running {
        RemovalKind::Woken
    } else {
        RemovalKind::Drop
    }
}

/// What the connect loop says while it waits for central's next token
/// (`connect_failed`'s message starts so; the UI reads it).
pub const WAITING_FOR_TOKEN: &str = "WAITING_FOR_TOKEN: ";

/// Development and test builds (`local-central`) only: while the file
/// `DECIBELL_TEST_STALE_TOKEN_FILE` names exists, the next reconnect presents
/// the token it holds with its signature broken, once, and the file goes:
/// what an expired or revoked token is to the community ("Invalid token.",
/// `auth`), with the token this device holds still the one refused. The
/// servers are unchanged. Self-test `accounts-community-stale-token`.
#[cfg(feature = "local-central")]
fn stale_token_seam(jwt: &str) -> String {
    match std::env::var_os("DECIBELL_TEST_STALE_TOKEN_FILE") {
        Some(path) if std::fs::remove_file(&path).is_ok() => {
            log::info!("[test seam] presenting a broken copy of the held token once");
            format!("{jwt}x")
        }
        _ => jwt.to_string(),
    }
}

#[cfg(not(feature = "local-central"))]
fn stale_token_seam(jwt: &str) -> String {
    jwt.to_string()
}

/// Unit tests only: hold a server's connect loop after it connected and
/// before it looks for its client (audit 2, V-3's window), until released.
#[cfg(test)]
static HOLD_BEFORE_STORE: std::sync::Mutex<Vec<(String, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
async fn hold_before_store(server_id: &str) {
    let hold = HOLD_BEFORE_STORE
        .lock()
        .unwrap()
        .iter()
        .find(|(id, _, _)| id == server_id)
        .map(|(_, reached, release)| (reached.clone(), release.clone()));
    if let Some((reached, release)) = hold {
        reached.notify_one();
        release.notified().await;
    }
}

/// End a connecting client whose membership was removed on central: remove it
/// (only if this loop still owns it), forget its channel keys, emit
/// `membership_removed`, and drop the removed client last (its `Drop` aborts
/// this task).
async fn stop_removed(
    state: &Arc<Mutex<AppState>>,
    server_id: &str,
    flags: &Arc<SessionFlags>,
) {
    let removed = {
        let mut s = state.lock().await;
        match s.communities.get(server_id) {
            Some(c) if c.owns(flags) => {
                crate::e2ee::channel_keys::forget_server(&mut s, server_id);
                s.communities.remove(server_id)
            }
            _ => None,
        }
    };
    if removed.is_some() {
        events::emit_membership_removed(server_id.to_string());
    }
    drop(removed);
}

/// Remember that this account is out of the community at `server_id`'s address (it left, or
/// was kicked or banned): see `AppState::left_communities`.
async fn note_left(state: &Arc<Mutex<AppState>>, server_id: &str) {
    let mut s = state.lock().await;
    if let Some((host, port)) = s.communities.get(server_id).map(|c| (c.host.to_ascii_lowercase(), c.port)) {
        s.left_communities.insert((host, port), std::time::Instant::now());
    }
}

impl CommunityClient {
    /// Connect to a community server and authenticate with JWT.
    /// If `invite_code` is supplied, the server will consume it to grant
    /// membership as part of the same handshake.
    pub async fn connect(
        server_id: String,
        host: String,
        port: u16,
        jwt: String,
        invite_code: Option<String>,
        state: Arc<Mutex<AppState>>,
    ) -> Result<Self, String> {
        let (connection, read_rx, cert_fingerprint) = Connection::connect_pinned(&host, port).await?;
        let flags = Arc::new(SessionFlags::default());
        *flags.presented.lock().unwrap() = Some(jwt.clone());

        // Send CommunityAuthRequest
        let auth_data = build_packet(
            packet::Type::CommunityAuthReq,
            packet::Payload::CommunityAuthReq(CommunityAuthRequest {
                jwt_token: jwt.clone(),
                invite_code: invite_code.unwrap_or_default(),
                presence_hidden: crate::presence::hidden(),
            }),
            None,
        );
        connection.send(auth_data).await?;

        let sid = server_id.clone();
        let router_task = crate::rt::spawn(Self::route_packets(
            read_rx,
            state.clone(),
            sid,
            flags.clone(),
        ));
        let ping_task = spawn_keepalive(&connection);

        Ok(CommunityClient {
            connection: Some(connection),
            router_task: Some(router_task),
            reconnect_task: None,
            ping_task: Some(ping_task),
            server_id,
            host,
            port,
            auth_jwt: jwt.clone(),
            jwt,
            attachment_port: 0,
            max_attachment_bytes: 0,
            cert_fingerprint,
            flags,
            retry: Arc::new(tokio::sync::Notify::new()),
        })
    }

    /// A client with no connection yet, for the core's own connect loop
    /// ([`CommunityClient::start_connecting`]): it holds the community's place
    /// in `AppState.communities` from the first attempt on, so a second
    /// sign-in reply, another device's join or the user's retry finds it
    /// rather than opening a second session.
    pub(crate) fn pending(server_id: String, host: String, port: u16, jwt: String) -> Self {
        CommunityClient {
            connection: None,
            router_task: None,
            reconnect_task: None,
            ping_task: None,
            server_id,
            host,
            port,
            auth_jwt: jwt.clone(),
            jwt,
            attachment_port: 0,
            max_attachment_bytes: 0,
            cert_fingerprint: String::new(),
            flags: Arc::new(SessionFlags::default()),
            retry: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// A live session: connected, and the community accepted its sign-in.
    /// A central sign-in never reconnects one (it gets the fresh token in
    /// place: `net::token::adopt`), and an explicit join of the same
    /// community leaves it alone.
    pub(crate) fn is_live(&self) -> bool {
        self.connection.as_ref().is_some_and(Connection::is_alive) && self.flags.signed_in.load(Ordering::SeqCst)
    }

    /// This client is the one `flags` belong to: a connect loop or a router
    /// of a client set aside (a join replaced it) never touches the client
    /// now in its place (audit 2, V-3).
    fn owns(&self, flags: &Arc<SessionFlags>) -> bool {
        Arc::ptr_eq(&self.flags, flags)
    }

    /// Stop it for good, its connect loop and router included, and keep it
    /// to put back (`connect_with_invite` sets a client aside while a join
    /// connects): the client returned can start its loop again
    /// ([`CommunityClient::start_connecting`]).
    pub(crate) fn stopped(mut self) -> Self {
        self.disconnect();
        self
    }

    /// On its way in: the connect loop is running (waiting out a back-off, or
    /// connecting), or the connection is up and its sign-in not answered yet.
    pub(crate) fn is_connecting(&self) -> bool {
        self.reconnect_task.as_ref().is_some_and(|t| !t.is_finished())
            || (self.connection.as_ref().is_some_and(Connection::is_alive)
                && !self.flags.signed_in.load(Ordering::SeqCst)
                && !self.flags.terminated.load(Ordering::SeqCst))
    }

    /// Wake the connect loop now (it tries at once instead of finishing its
    /// back-off). Nothing when no loop runs.
    pub(crate) fn retry_now(&self) {
        // Only into a running loop: a permit left behind would cut the first
        // back-off of a later reconnect short.
        if self.reconnect_task.as_ref().is_some_and(|t| !t.is_finished()) {
            self.retry.notify_one();
        }
    }

    /// Central told us this account's membership ended (`MEMBERSHIP_REMOVED`, a19):
    /// decide what to do with this client (K2) and flag / wake it accordingly.
    pub(crate) fn removed_elsewhere(&self) -> Removal {
        let terminated = self.flags.terminated.load(Ordering::SeqCst);
        let leave_sent = self.flags.leave_sent.load(Ordering::SeqCst);
        let alive = self.connection.as_ref().is_some_and(Connection::is_alive);
        let rejoin = self.flags.rejoin.load(Ordering::SeqCst);
        let signed_in_for = if self.flags.signed_in.load(Ordering::SeqCst) {
            Some(
                self.flags
                    .signed_in_at
                    .lock()
                    .unwrap()
                    .map_or(std::time::Duration::ZERO, |at| at.elapsed()),
            )
        } else {
            None
        };
        let loop_running = self.reconnect_task.as_ref().is_some_and(|t| !t.is_finished());

        let public = self.flags.public.load(Ordering::SeqCst);
        let kind = removal(terminated, leave_sent, alive, rejoin, signed_in_for, public, loop_running);
        let already = kind != RemovalKind::Spared && self.flags.removed_elsewhere.swap(true, Ordering::SeqCst);
        match kind {
            RemovalKind::Spared => Removal::Spared,
            // A second push while the quiet leave of the first awaits its answer (the leave
            // itself makes central push again): one leave is enough.
            RemovalKind::Leave if already => Removal::Answering,
            RemovalKind::Leave => match self.connection_write_tx() {
                Some(tx) => Removal::Leave(tx),
                None => Removal::Drop,
            },
            RemovalKind::Answering => {
                self.retry_now();
                Removal::Answering
            }
            RemovalKind::Woken => {
                self.retry_now();
                Removal::Woken
            }
            RemovalKind::Drop => Removal::Drop,
        }
    }

    /// Note that this device sent `LEAVE_SERVER_REQ` on this session (K2 case 1).
    pub(crate) fn mark_leaving(&self) {
        self.flags.leave_sent.store(true, Ordering::SeqCst);
    }

    /// Clear `leave_sent` if the leave failed to go out.
    pub(crate) fn clear_leaving(&self) {
        self.flags.leave_sent.store(false, Ordering::SeqCst);
    }

    /// Start the core's connect loop for a client made by
    /// [`CommunityClient::pending`] (the auto-rejoin, another device's join, a
    /// retry after the loop stopped): the first attempt at once, then the
    /// back-off a dropped connection's reconnect uses. Must be in
    /// `AppState.communities` under `server_id`.
    pub(crate) fn start_connecting(&self, state: Arc<Mutex<AppState>>) {
        Self::start_reconnect(
            self.server_id.clone(),
            self.host.clone(),
            self.port,
            self.jwt.clone(),
            state,
            self.flags.clone(),
            self.retry.clone(),
            true,
        );
    }

    /// Clone the underlying write channel for direct sends that bypass AppState lock.
    pub fn connection_write_tx(&self) -> Option<mpsc::Sender<Vec<u8>>> {
        self.connection.as_ref().map(|c| c.clone_write_tx())
    }

    /// Send a raw packet.
    pub async fn send(&self, data: Vec<u8>) -> Result<(), String> {
        match &self.connection {
            Some(conn) => conn.send(data).await,
            None => Err("Not connected to community server".to_string()),
        }
    }

    /// Start screen sharing in a voice channel. Server creates a stream
    /// registry entry and broadcasts StreamPresenceUpdate to peers.
    pub async fn start_stream(
        &self,
        channel_id: &str,
        target_fps: i32,
        target_bitrate_kbps: i32,
        has_audio: bool,
        resolution_width: u32,
        resolution_height: u32,
        chosen_codec: i32,
        enforced_codec: i32,
    ) -> Result<(), String> {
        let data = build_packet(
            packet::Type::StartStreamReq,
            packet::Payload::StartStreamReq(StartStreamRequest {
                channel_id: channel_id.into(),
                target_fps,
                target_bitrate_kbps,
                has_audio,
                resolution_width,
                resolution_height,
                chosen_codec,
                enforced_codec,
                takeover_enabled: false,
                takeover_friends_only: false,
                annotations_enabled: true,
                annotations_friends_only: false,
                blocked_annotators: Vec::new(),
                allow_clipping: true,
                source_app: String::new(),
            }),
            None,
        );
        self.send(data).await
    }

    pub async fn stop_stream(&self, channel_id: &str) -> Result<(), String> {
        let data = build_packet(
            packet::Type::StopStreamReq,
            packet::Payload::StopStreamReq(StopStreamRequest {
                channel_id: channel_id.into(),
            }),
            None,
        );
        self.send(data).await
    }

    /// Build the StreamThumbnailUpdate packet and clone the write channel,
    /// without awaiting. This lets a caller holding the AppState lock
    /// release it *before* awaiting the send — holding the global mutex
    /// across a network send (thumbnails fire every ~3s) stalls every other
    /// command. Returns None if the connection is down. Server enforces
    /// identity from the session, so `owner_username` is left blank.
    pub fn thumbnail_send_parts(
        &self,
        channel_id: &str,
        jpeg_data: &[u8],
    ) -> Option<(tokio::sync::mpsc::Sender<Vec<u8>>, Vec<u8>)> {
        let tx = self.connection_write_tx()?;
        let data = build_packet(
            packet::Type::StreamThumbnailUpdate,
            packet::Payload::StreamThumbnailUpdate(StreamThumbnailUpdate {
                channel_id: channel_id.into(),
                owner_username: String::new(),
                thumbnail_data: jpeg_data.to_vec(),
                owner_uid: 0,
            }),
            None,
        );
        Some((tx, data))
    }

    /// Disconnect from the community server. Stops reconnection and keepalive.
    pub fn disconnect(&mut self) {
        if let Some(task) = self.ping_task.take() {
            task.abort();
        }
        if let Some(task) = self.reconnect_task.take() {
            task.abort();
        }
        if let Some(task) = self.router_task.take() {
            task.abort();
        }
        if let Some(conn) = self.connection.take() {
            conn.shutdown();
        }
    }

    /// The connect loop: after a dropped connection (`first` false: the UI
    /// hears `connection_lost` first), and for the core's own first connect
    /// to a community (`first`: the auto-rejoin at sign-in, another device's
    /// join; the first attempt goes at once). Every failed attempt is
    /// reported (`connect_failed`, with when the next one goes) and waits out
    /// the back-off: one sleep per attempt, cut short by
    /// [`CommunityClient::retry_now`]. A certificate that no longer matches
    /// its pin ends the loop: retrying can't change it, the user decides
    /// (the re-trust prompt), and a retry starts the loop again.
    #[allow(clippy::too_many_arguments)]
    fn start_reconnect(
        server_id: String,
        host: String,
        port: u16,
        jwt: String,
        state: Arc<Mutex<AppState>>,
        flags: Arc<SessionFlags>,
        retry: Arc<tokio::sync::Notify>,
        first: bool,
    ) {
        let sid_for_task = server_id.clone();
        let state_for_store = state.clone();
        let flags_for_store = flags.clone();
        let task = crate::rt::spawn(async move {
            if !first {
                events::emit_connection_lost("community", Some(sid_for_task.clone()));
            }

            // A first connect tries at once and backs off from the first step
            // on; a reconnect waits the first step before its first try.
            let mut attempt = 1u32;
            let mut next_step = if first { 0 } else { 1 };
            let mut delay = if first { std::time::Duration::ZERO } else { backoff_duration(0) };
            loop {
                if flags.removed_elsewhere.load(Ordering::SeqCst) {
                    stop_removed(&state, &sid_for_task, &flags).await;
                    return;
                }
                if !delay.is_zero() {
                    log::info!("Community {} connect attempt {} in {:?}", sid_for_task, attempt, delay);
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = retry.notified() => log::info!("Community {}: retrying now", sid_for_task),
                    }
                }
                if flags.removed_elsewhere.load(Ordering::SeqCst) {
                    stop_removed(&state, &sid_for_task, &flags).await;
                    return;
                }

                // Central's next token, should this one not do (registered
                // before the token is read: a change in between counts).
                let changed = crate::net::token::changed().notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                // The newest token we hold: the one this loop started with
                // may have expired, or carry a name since changed.
                let jwt = state.lock().await.token.clone().unwrap_or_else(|| jwt.clone());
                // One this device knows has expired, or the one the
                // community just refused for itself, would only be refused:
                // wait for central's next (a resume, a renewal). Audit 2,
                // V-1: presented after a long sleep, before central's resume,
                // the refusal used to end the membership.
                let expired = crate::net::token::expired(&jwt);
                if expired || flags.refused.lock().unwrap().as_deref() == Some(jwt.as_str()) {
                    let why = if expired { "this device's sign-in has expired" } else { "the community didn't accept this sign-in" };
                    log::info!("Community {}: {}; waiting for central's next token", sid_for_task, why);
                    events::emit_connect_failed(
                        "community",
                        Some(sid_for_task.clone()),
                        format!("{WAITING_FOR_TOKEN}{why}; waiting for a fresh one from the server"),
                        None,
                    );
                    tokio::select! {
                        _ = &mut changed => {}
                        // The user asks: a refused token is tried once more
                        // (whatever failed on the community's side may be
                        // fixed); an expired one never.
                        _ = retry.notified() => {
                            if !expired {
                                flags.refused.lock().unwrap().take();
                            }
                        }
                    }
                    delay = std::time::Duration::ZERO;
                    continue;
                }
                match Connection::connect_pinned(&host, port).await {
                    Ok((connection, read_rx, fp)) => {
                        if flags.removed_elsewhere.load(Ordering::SeqCst) {
                            drop(connection);
                            stop_removed(&state, &sid_for_task, &flags).await;
                            return;
                        }
                        log::info!("Connected to community server {}", sid_for_task);

                        // Authenticate. No invite code: the user is already a
                        // member. Text channels are implicit subscriptions, so
                        // no per-channel rejoin is needed; auth success alone
                        // restores delivery.
                        let auth_data = build_packet(
                            packet::Type::CommunityAuthReq,
                            packet::Payload::CommunityAuthReq(CommunityAuthRequest {
                                jwt_token: stale_token_seam(&jwt),
                                invite_code: String::new(),
                                presence_hidden: crate::presence::hidden(),
                            }),
                            None,
                        );
                        *flags.presented.lock().unwrap() = Some(jwt.clone());
                        flags.rejoin.store(true, Ordering::SeqCst);
                        let _ = connection.send(auth_data).await;

                        #[cfg(test)]
                        hold_before_store(&sid_for_task).await;

                        // Only into the client this loop belongs to. Set aside
                        // or gone (a join took its place meanwhile: audit 2,
                        // V-3), it gets nothing: this connection closes and no
                        // router of it ever runs (the community's answer waits
                        // in the channel until a router is spawned, here, under
                        // the lock, for the owner only).
                        let mut s = state.lock().await;
                        let Some(client) = s.communities.get_mut(&sid_for_task).filter(|c| c.owns(&flags)) else {
                            drop(s);
                            log::info!("Community {}: its client was replaced meanwhile; this connection goes", sid_for_task);
                            drop(connection);
                            return;
                        };
                        let router = crate::rt::spawn(Self::route_packets(
                            read_rx,
                            state.clone(),
                            sid_for_task.clone(),
                            flags.clone(),
                        ));
                        let ping_task = spawn_keepalive(&connection);
                        if let Some(old_ping) = client.ping_task.take() {
                            old_ping.abort();
                        }
                        client.connection = Some(connection);
                        client.router_task = Some(router);
                        client.reconnect_task = None;
                        client.ping_task = Some(ping_task);
                        client.cert_fingerprint = fp;
                        client.jwt = jwt.clone();
                        client.auth_jwt = jwt.clone();
                        drop(s);

                        if !first && !flags.removed_elsewhere.load(Ordering::SeqCst) {
                            events::emit_connection_restored("community", Some(sid_for_task.clone()));
                        }
                        return;
                    }
                    Err(e) => {
                        if flags.removed_elsewhere.load(Ordering::SeqCst) {
                            stop_removed(&state, &sid_for_task, &flags).await;
                            return;
                        }
                        log::warn!("Community {} connect attempt {} failed: {}", sid_for_task, attempt, e);
                        if e.starts_with("CERT_MISMATCH:") {
                            events::emit_connect_failed("community", Some(sid_for_task.clone()), e, None);
                            return;
                        }
                        delay = backoff_duration(next_step);
                        next_step += 1;
                        attempt += 1;
                        events::emit_connect_failed("community", Some(sid_for_task.clone()), e, Some(delay));
                    }
                }
            }
        });

        // Store the reconnect task handle (in its own client only).
        let owner = flags_for_store;
        crate::rt::spawn(async move {
            let mut s = state_for_store.lock().await;
            match s.communities.get_mut(&server_id).filter(|c| c.owns(&owner)) {
                Some(client) => client.reconnect_task = Some(task),
                None => task.abort(),
            }
        });
    }

    /// Route incoming packets to bus events.
    ///
    /// PR3 surface: CommunityAuthRes. Other handlers (channel
    /// messages, history, voice presence, streaming, invites,
    /// members) port in their feature PRs.
    async fn route_packets(
        mut read_rx: mpsc::Receiver<Packet>,
        state: Arc<Mutex<AppState>>,
        mut server_id: String,
        flags: Arc<SessionFlags>,
    ) {
        // Last roster per voice channel: a move's destination presence
        // arrives before VOICE_FORCE_NOTIFY, while the group driver still
        // points at the old channel, so the rebound driver is seeded here.
        let mut voice_rosters: std::collections::HashMap<String, Vec<i64>> =
            std::collections::HashMap::new();
        while let Some(packet) = read_rx.recv().await {
            match packet.payload {
                Some(packet::Payload::CommunityAuthRes(resp)) => {
                    let channels: Vec<events::ChannelInfoPayload> = resp
                        .channels
                        .into_iter()
                        .map(channel_info_payload)
                        .collect();
                    let threads: Vec<events::ThreadInfoPayload> = resp
                        .threads
                        .into_iter()
                        .map(thread_info_payload)
                        .collect();
                    let requested_server_id = server_id.clone();
                    let (mut host, mut port) = (String::new(), 0u16);
                    // Check `removed_elsewhere` and update `signed_in` / re-key
                    // under one AppState lock so `drop_removed_membership` can
                    // never miss a sign-in transitioning from Answering to live.
                    let removed_action = {
                        let mut s = state.lock().await;
                        if resp.success {
                            flags.public.store(resp.public_listing, Ordering::SeqCst);
                            // A private community accepted this sign-in: the account is a
                            // member there (invited again since the removal central told us
                            // of; a sign-in can't add anyone to it), so there is nothing to
                            // undo and the session is an ordinary one.
                            if !resp.public_listing && flags.removed_elsewhere.swap(false, Ordering::SeqCst) {
                                let addr = s.communities.get(&server_id).map(|c| (c.host.to_ascii_lowercase(), c.port));
                                if let Some(addr) = addr {
                                    s.left_communities.remove(&addr);
                                }
                            }
                        }
                        if flags.removed_elsewhere.load(Ordering::SeqCst) {
                            if resp.success {
                                flags.signed_in.store(true, Ordering::SeqCst);
                                *flags.signed_in_at.lock().unwrap() = Some(std::time::Instant::now());
                                let tx = s
                                    .communities
                                    .get(&server_id)
                                    .filter(|c| c.owns(&flags))
                                    .and_then(CommunityClient::connection_write_tx);
                                Some(tx)
                            } else {
                                flags.terminated.store(true, Ordering::SeqCst);
                                Some(None)
                            }
                        } else {
                            if !resp.success {
                                // The server closes the socket after any rejection.
                                // A join the user asked for ends on any of them (they
                                // see why). The core's own connection ends only when
                                // the community no longer has us; refused for its
                                // token, it waits for central's next one; anything
                                // else is tried again (`refusal`).
                                match (flags.rejoin.load(Ordering::SeqCst), refusal(&resp.error_code)) {
                                    (false, _) | (true, Refusal::Gone) => flags.terminated.store(true, Ordering::SeqCst),
                                    (true, Refusal::Token) => {
                                        let presented = flags.presented.lock().unwrap().clone();
                                        *flags.refused.lock().unwrap() = presented;
                                    }
                                    (true, Refusal::Retry) => {}
                                }
                            } else {
                                flags.signed_in.store(true, Ordering::SeqCst);
                                *flags.signed_in_at.lock().unwrap() = Some(std::time::Instant::now());
                                // Re-key onto central's id. An invite join only
                                // knows host:port, so the renderer opened this
                                // connection under a synthetic "host:port" id; the
                                // server now tells us the id central's directory
                                // and membership list use. Without this the same
                                // server showed up twice (and the invite-joined
                                // one had no ServerBar tile until re-login).
                                //
                                // The server's word alone is not enough: a hostile
                                // community could name another community's id and
                                // take its place (its messages, attachment target
                                // and channel keys). Only central's record decides.
                                let me = s.communities.get(&server_id).map(|c| (c.host.clone(), c.port));
                                if let (true, Some((my_host, my_port))) = (resp.server_id > 0, me) {
                                    let real = resp.server_id.to_string();
                                    let occupant = s.communities.get(&real).map(|c| (c.host.clone(), c.port));
                                    match rekey_decision(
                                        &server_id,
                                        &my_host,
                                        my_port,
                                        resp.server_id,
                                        crate::net::directory::lookup(resp.server_id),
                                        occupant,
                                    ) {
                                        Rekey::To(real) => {
                                            // A stale client under the real id (an
                                            // earlier attempt at this same address)
                                            // would shadow this live one.
                                            if let Some(mut old) = s.communities.remove(&real) {
                                                old.disconnect();
                                            }
                                            if let Some(mut client) = s.communities.remove(&server_id) {
                                                client.server_id = real.clone();
                                                s.communities.insert(real.clone(), client);
                                            }
                                            log::info!(
                                                "Community {} re-keyed to central id {}",
                                                server_id,
                                                real
                                            );
                                            server_id = real;
                                        }
                                        Rekey::Keep(None) => {}
                                        Rekey::Keep(Some(why)) => log::warn!(
                                            "Community {} says it is central id {}; not re-keying: {}",
                                            server_id,
                                            real,
                                            why
                                        ),
                                    }
                                }
                                // Cache attachment endpoint on the client so
                                // upload commands don't have to re-resolve.
                                if let Some(client) = s.communities.get_mut(&server_id) {
                                    if resp.attachment_port > 0 {
                                        client.attachment_port = resp.attachment_port as u16;
                                    }
                                    client.max_attachment_bytes = resp.max_attachment_bytes;
                                    host = client.host.clone();
                                    port = client.port;
                                }
                            }
                            None
                        }
                    };
                    if let Some(quiet_leave_tx) = removed_action {
                        if resp.success {
                            let sent = match quiet_leave_tx {
                                Some(tx) => {
                                    let pkt = build_packet(
                                        packet::Type::LeaveServerReq,
                                        packet::Payload::LeaveServerReq(LeaveServerRequest {}),
                                        None,
                                    );
                                    matches!(
                                        tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(pkt)).await,
                                        Ok(Ok(()))
                                    )
                                }
                                None => false,
                            };
                            if !sent {
                                flags.terminated.store(true, Ordering::SeqCst);
                                note_left(&state, &server_id).await;
                                events::emit_membership_removed(server_id.clone());
                                break;
                            }
                            continue;
                        }
                        events::emit_membership_removed(server_id.clone());
                        break;
                    }
                    if !threads.is_empty() {
                        let mut s = state.lock().await;
                        for th in &threads {
                            s.thread_parents.insert(
                                (server_id.clone(), th.id.clone()),
                                th.parent_channel_id.clone(),
                            );
                        }
                    }
                    let read_states = resp
                        .read_states
                        .into_iter()
                        .map(|r| events::ChannelReadStatePayload {
                            channel_id: r.channel_id,
                            last_read_id: r.last_read_id,
                            manual_unread: r.manual_unread,
                            mention_count: r.mention_count,
                        })
                        .collect();
                    events::emit_community_auth_responded(events::CommunityAuthRespondedPayload {
                        server_id: server_id.clone(),
                        requested_server_id,
                        host,
                        port,
                        success: resp.success,
                        message: resp.message,
                        channels,
                        error_code: resp.error_code,
                        server_name: resp.server_name,
                        server_description: resp.server_description,
                        owner_username: resp.owner_username,
                        owner_uid: resp.owner_uid,
                        attachment_port: resp.attachment_port,
                        max_attachment_bytes: resp.max_attachment_bytes,
                        public_listing: resp.public_listing,
                        rejoin: flags.rejoin.load(Ordering::SeqCst),
                        threads,
                        read_states,
                    });
                }
                // Channel messages go through the ordered channel-crypto
                // worker (plaintext rows pass straight through it): an
                // encrypted channel's envelope may need an epoch key that
                // is a round-trip away, and that reply lands on this loop.
                Some(packet::Payload::ChannelMsg(msg)) => {
                    crate::e2ee::channel_keys::enqueue(
                        &state,
                        crate::e2ee::channel_keys::ChannelJob::Msg(server_id.clone(), msg),
                    )
                    .await;
                }
                Some(packet::Payload::ChannelHistoryRes(resp)) => {
                    crate::e2ee::channel_keys::enqueue(
                        &state,
                        crate::e2ee::channel_keys::ChannelJob::History(server_id.clone(), resp),
                    )
                    .await;
                }
                // Search results: through the crypto worker only when some row
                // is sealed, so a key fetch for another channel never holds up
                // a plaintext page.
                Some(packet::Payload::MessageSearchRes(resp)) => {
                    if resp.messages.iter().any(|m| !m.envelope.is_empty() || !m.reply_to_envelope.is_empty()) {
                        crate::e2ee::channel_keys::enqueue(
                            &state,
                            crate::e2ee::channel_keys::ChannelJob::Search(server_id.clone(), resp),
                        )
                        .await;
                    } else {
                        crate::e2ee::channel_keys::emit_search_plain(&server_id, resp);
                    }
                }
                Some(packet::Payload::ChannelKeysRes(res)) => {
                    crate::e2ee::channel_keys::on_keys_res(&state, &server_id, res).await;
                }
                Some(packet::Payload::ChannelKeysPublishRes(res)) => {
                    crate::e2ee::channel_keys::on_publish_res(&state, &server_id, res).await;
                }
                Some(packet::Payload::ChannelKeysChanged(b)) => {
                    crate::e2ee::channel_keys::on_keys_changed(&state, &server_id, b).await;
                }
                Some(packet::Payload::ChannelPruned(msg)) => {
                    let purged_attachments = msg
                        .purged_attachments
                        .into_iter()
                        .map(|t| events::AttachmentTombstonePayload {
                            attachment_id: t.attachment_id,
                            purged_at: t.purged_at,
                        })
                        .collect();
                    events::emit_channel_pruned(events::ChannelPrunedPayload {
                        server_id: server_id.clone(),
                        channel_id: msg.channel_id,
                        deleted_message_ids: msg.deleted_message_ids,
                        purged_attachments,
                    });
                }
                Some(packet::Payload::ChannelWipeRes(resp)) => {
                    events::emit_channel_wipe_responded(events::ChannelWipeRespondedPayload {
                        server_id: server_id.clone(),
                        channel_id: resp.channel_id,
                        success: resp.success,
                        message: resp.message,
                        deleted_message_count: resp.deleted_message_count,
                        deleted_attachment_count: resp.deleted_attachment_count,
                    });
                }
                Some(packet::Payload::ChannelWiped(msg)) => {
                    events::emit_channel_wiped(events::ChannelWipedPayload {
                        server_id: server_id.clone(),
                        channel_id: msg.channel_id,
                        wiped_at: msg.wiped_at,
                        wiped_by: msg.wiped_by,
                        wiped_by_uid: msg.wiped_by_uid,
                    });
                }
                Some(packet::Payload::MessageDeleteRes(resp)) => {
                    events::emit_channel_message_delete_responded(
                        events::ChannelMessageDeleteRespondedPayload {
                            success: resp.success,
                            message: resp.message,
                            server_id: server_id.clone(),
                            channel_id: resp.channel_id,
                            message_id: resp.message_id,
                        },
                    );
                }
                Some(packet::Payload::ChannelMessageDeleted(b)) => {
                    events::emit_channel_message_deleted(
                        events::ChannelMessageDeletedPayload {
                            server_id: server_id.clone(),
                            channel_id: b.channel_id,
                            message_id: b.message_id,
                            deleted_at: b.deleted_at,
                            deleted_by: b.deleted_by,
                            deleted_by_uid: b.deleted_by_uid,
                        },
                    );
                }
                Some(packet::Payload::MessageEditRes(resp)) => {
                    events::emit_channel_message_edit_responded(
                        events::ChannelMessageEditRespondedPayload {
                            success: resp.success,
                            message: resp.message,
                            server_id: server_id.clone(),
                            channel_id: resp.channel_id,
                            message_id: resp.message_id,
                        },
                    );
                }
                Some(packet::Payload::ChannelMessageEdited(b)) => {
                    crate::e2ee::channel_keys::enqueue(
                        &state,
                        crate::e2ee::channel_keys::ChannelJob::Edited(server_id.clone(), b),
                    )
                    .await;
                }
                Some(packet::Payload::ReactionToggleRes(resp)) => {
                    events::emit_reaction_action_responded(
                        events::ReactionActionRespondedPayload {
                            server_id: server_id.clone(),
                            channel_id: resp.channel_id,
                            message_id: resp.message_id,
                            emoji: resp.emoji,
                            success: resp.success,
                            message: resp.message,
                            is_remove: false,
                        },
                    );
                }
                Some(packet::Payload::ReactionRemoveRes(resp)) => {
                    events::emit_reaction_action_responded(
                        events::ReactionActionRespondedPayload {
                            server_id: server_id.clone(),
                            channel_id: resp.channel_id,
                            message_id: resp.message_id,
                            emoji: resp.emoji,
                            success: resp.success,
                            message: resp.message,
                            is_remove: true,
                        },
                    );
                }
                Some(packet::Payload::ReactionDelta(d)) => {
                    events::emit_message_reactions_updated(
                        events::MessageReactionsUpdatedPayload {
                            server_id: server_id.clone(),
                            channel_id: d.channel_id,
                            message_id: d.message_id,
                            op: events::ReactionDeltaOp::from_proto(d.op),
                            emoji: d.emoji,
                            actor_uid: d.actor_uid,
                            target_uid: d.target_uid,
                            new_count: d.new_count,
                            sample_uids: d.sample_uids,
                        },
                    );
                }
                Some(packet::Payload::ReactionUsersRes(resp)) => {
                    events::emit_reaction_users_received(
                        events::ReactionUsersReceivedPayload {
                            server_id: server_id.clone(),
                            channel_id: resp.channel_id,
                            message_id: resp.message_id,
                            success: resp.success,
                            groups: resp
                                .groups
                                .into_iter()
                                .map(|g| events::ReactionUserGroupPayload {
                                    emoji: g.emoji,
                                    total_count: g.total_count,
                                    users: g
                                        .users
                                        .into_iter()
                                        .map(|u| events::ReactionUserPayload {
                                            uid: u.uid,
                                            username: u.username,
                                        })
                                        .collect(),
                                })
                                .collect(),
                        },
                    );
                }
                Some(packet::Payload::UpdateServerPictureRes(resp)) => {
                    events::emit_server_picture_update_responded(
                        events::ServerPictureUpdateRespondedPayload {
                            success: resp.success,
                            message: resp.message,
                            server_id: server_id.clone(),
                            version: resp.version,
                        },
                    );
                }
                Some(packet::Payload::InviteCreateRes(resp)) => {
                    let invite = resp.invite.map(|i| events::InviteInfoPayload {
                        code: i.code,
                        created_by: i.created_by,
                        created_by_uid: i.created_by_uid,
                        created_at: i.created_at,
                        expires_at: i.expires_at,
                        max_uses: i.max_uses,
                        uses: i.uses,
                        for_user: i.for_user,
                        for_uid: i.for_uid,
                    });
                    events::emit_invite_create_responded(events::InviteCreateRespondedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        invite,
                        request_id: resp.request_id,
                        already_member: resp.already_member,
                    });
                }
                Some(packet::Payload::InviteListRes(resp)) => {
                    let invites: Vec<events::InviteInfoPayload> = resp
                        .invites
                        .into_iter()
                        .map(|i| events::InviteInfoPayload {
                            code: i.code,
                            created_by: i.created_by,
                            created_by_uid: i.created_by_uid,
                            created_at: i.created_at,
                            expires_at: i.expires_at,
                            max_uses: i.max_uses,
                            uses: i.uses,
                            for_user: i.for_user,
                            for_uid: i.for_uid,
                        })
                        .collect();
                    events::emit_invite_list_received(events::InviteListReceivedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        invites,
                        truncated: resp.truncated,
                    });
                }
                Some(packet::Payload::InviteRevokeRes(resp)) => {
                    events::emit_invite_revoke_responded(events::InviteRevokeRespondedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        code: resp.code,
                    });
                }
                Some(packet::Payload::MemberListRes(resp)) => {
                    let members: Vec<events::MemberInfoPayload> =
                        resp.members.into_iter().map(member_info_payload).collect();
                    events::emit_member_list_received(events::MemberListReceivedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        members,
                        revision: resp.revision,
                        total_members: resp.total_members,
                        has_more: resp.has_more,
                        next_after: resp.next_after,
                        first_page: resp.first_page,
                        online_count: resp.online_count,
                        online_complete: resp.online_complete,
                        extra: resp.extra.into_iter().map(member_info_payload).collect(),
                        lookup_uids: resp.lookup_uids,
                    });
                }
                Some(packet::Payload::MemberSearchRes(resp)) => {
                    events::emit_member_search_received(events::MemberSearchReceivedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        members: resp.members.into_iter().map(member_info_payload).collect(),
                        total_matches: resp.total_matches,
                        has_more: resp.has_more,
                        next_after: resp.next_after,
                        seq: resp.seq,
                        first_page: resp.first_page,
                    });
                }
                Some(packet::Payload::MemberUpsert(up)) => {
                    if let Some(m) = up.member {
                        events::emit_member_upsert(events::MemberUpsertPayload {
                            server_id: server_id.clone(),
                            member: member_info_payload(m),
                            revision: up.revision,
                            online_count: up.online_count,
                            total_members: up.total_members,
                        });
                    }
                }
                Some(packet::Payload::MemberRemove(rm)) => {
                    events::emit_member_remove(events::MemberRemovePayload {
                        server_id: server_id.clone(),
                        username: rm.username,
                        uid: rm.uid,
                        revision: rm.revision,
                        online_count: rm.online_count,
                        total_members: rm.total_members,
                    });
                }
                Some(packet::Payload::BanListRes(resp)) => {
                    let entries = resp
                        .entries
                        .into_iter()
                        .map(|b| events::BanInfoPayload {
                            username: b.username,
                            uid: b.uid,
                            banned_by: b.banned_by,
                            banned_by_uid: b.banned_by_uid,
                            reason: b.reason,
                            banned_at: b.banned_at,
                            expires_at: b.expires_at,
                        })
                        .collect();
                    events::emit_ban_list_received(events::BanListReceivedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        entries,
                        revision: resp.revision,
                        truncated: resp.truncated,
                    });
                }
                Some(packet::Payload::ServerMetaUpdate(m)) => {
                    events::emit_server_meta_updated(events::ServerMetaUpdatedPayload {
                        server_id: server_id.clone(),
                        server_name: m.server_name,
                        server_description: m.server_description,
                        owner_username: m.owner_username,
                        owner_uid: m.owner_uid,
                        public_listing: m.public_listing,
                    });
                }
                Some(packet::Payload::ServerUpdateRes(resp)) => {
                    events::emit_server_update_responded(events::ServerUpdateRespondedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                    });
                }
                Some(packet::Payload::AuditLogRes(resp)) => {
                    let entries = resp
                        .entries
                        .into_iter()
                        .map(|e| events::AuditEntryPayload {
                            id: e.id,
                            timestamp: e.timestamp,
                            actor: e.actor,
                            actor_uid: e.actor_uid,
                            action: e.action,
                            target: e.target,
                            target_uid: e.target_uid,
                            channel_id: e.channel_id,
                            details: e.details,
                        })
                        .collect();
                    events::emit_audit_log_received(events::AuditLogReceivedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        entries,
                        has_more: resp.has_more,
                        seq: resp.seq,
                    });
                }
                Some(packet::Payload::StorageInfoRes(resp)) => {
                    let by_kind = resp
                        .by_kind
                        .into_iter()
                        .map(|k| events::StorageKindUsagePayload {
                            kind: k.kind,
                            bytes: k.bytes,
                            count: k.count,
                        })
                        .collect();
                    let by_channel = resp
                        .by_channel
                        .into_iter()
                        .map(|c| events::StorageChannelUsagePayload {
                            channel_id: c.channel_id,
                            bytes: c.bytes,
                            count: c.count,
                        })
                        .collect();
                    let largest = resp
                        .largest
                        .into_iter()
                        .map(|l| events::StorageLargestItemPayload {
                            attachment_id: l.attachment_id,
                            filename: l.filename,
                            size_bytes: l.size_bytes,
                            channel_id: l.channel_id,
                            kind: l.kind,
                        })
                        .collect();
                    events::emit_storage_info_received(events::StorageInfoReceivedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        volume_total_bytes: resp.volume_total_bytes,
                        volume_available_bytes: resp.volume_available_bytes,
                        attachments_bytes: resp.attachments_bytes,
                        thumbnails_bytes: resp.thumbnails_bytes,
                        database_bytes: resp.database_bytes,
                        attachment_count: resp.attachment_count,
                        min_free_bytes: resp.min_free_bytes,
                        by_kind,
                        by_channel,
                        largest,
                        soundboard_bytes: resp.soundboard_bytes,
                        soundboard_count: resp.soundboard_count,
                        clips_bytes: resp.clips_bytes,
                        clips_count: resp.clips_count,
                    });
                }
                Some(packet::Payload::VoiceForceNotify(n)) => {
                    let moved = !matches!(
                        voice_force_notify::Action::try_from(n.action),
                        Ok(voice_force_notify::Action::Disconnected)
                    );
                    events::emit_voice_force_notify(events::VoiceForceNotifyPayload {
                        server_id: server_id.clone(),
                        action: if moved { "moved" } else { "disconnected" }.to_string(),
                        channel_id: n.channel_id.clone(),
                        actor: n.actor,
                        actor_uid: n.actor_uid,
                    });
                    // Rebind the MLS group here, not from the renderer, so
                    // the new channel's GroupInfo / commits that follow on
                    // this loop already find the new driver.
                    if moved {
                        let mut s = state.lock().await;
                        match crate::api::voice::rebind_voice_group(
                            &mut s,
                            state.clone(),
                            &server_id,
                            &n.channel_id,
                        ) {
                            Ok(Some(tx)) => {
                                if let Some(roster) = voice_rosters.get(&n.channel_id) {
                                    let _ = tx.send(crate::e2ee::group::GroupCmd::Presence(roster.clone()));
                                }
                            }
                            Ok(None) => {}
                            Err(e) => log::warn!("[mls] rebind after move to {} failed: {e}", n.channel_id),
                        }
                    }
                }
                Some(packet::Payload::ChannelMsgRejected(r)) => {
                    events::emit_channel_message_rejected(events::ChannelMessageRejectedPayload {
                        server_id: server_id.clone(),
                        channel_id: r.channel_id,
                        nonce: r.nonce,
                        reason: r.reason,
                        retry_after_seconds: r.retry_after_seconds,
                    });
                }
                Some(packet::Payload::ModActionRes(resp)) => {
                    if resp.action == "leave" {
                        if flags.removed_elsewhere.load(Ordering::SeqCst) {
                            if !resp.success {
                                log::warn!(
                                    "Community {}: quiet leave after MEMBERSHIP_REMOVED was refused: {}",
                                    server_id,
                                    resp.message
                                );
                            }
                            flags.terminated.store(true, Ordering::SeqCst);
                            if resp.success {
                                // As after any leave: the MEMBERSHIP_ADDED central sends for
                                // the sign-in this leave undoes is ignored, here and on the
                                // account's other devices (they heard central's
                                // MEMBERSHIP_REMOVED before it).
                                note_left(&state, &server_id).await;
                            }
                            events::emit_membership_removed(server_id.clone());
                            break;
                        }
                        if resp.success {
                            flags.terminated.store(true, Ordering::SeqCst);
                            note_left(&state, &server_id).await;
                        } else {
                            flags.leave_sent.store(false, Ordering::SeqCst);
                        }
                    }
                    events::emit_mod_action_responded(events::ModActionRespondedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        username: resp.username,
                        uid: resp.uid,
                        action: resp.action,
                    });
                }
                Some(packet::Payload::ChannelOverwritesRes(resp)) => {
                    let overwrites = resp
                        .overwrites
                        .into_iter()
                        .map(|o| events::ChannelOverwritePayload {
                            channel_id: o.channel_id,
                            target_type: match channel_overwrite::TargetType::try_from(o.target_type) {
                                Ok(channel_overwrite::TargetType::Member) => "member",
                                _ => "role",
                            }
                            .to_string(),
                            target_id: o.target_id,
                            target_uid: o.target_uid,
                            allow: o.allow,
                            deny: o.deny,
                        })
                        .collect();
                    events::emit_channel_overwrites_received(events::ChannelOverwritesReceivedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        channel_id: resp.channel_id,
                        overwrites,
                    });
                }
                Some(packet::Payload::RoleListRes(resp)) => {
                    let roles = resp
                        .roles
                        .into_iter()
                        .map(|r| events::RoleInfoPayload {
                            id: r.id,
                            name: r.name,
                            color: r.color,
                            position: r.position,
                            permissions: r.permissions,
                            is_default: r.is_default,
                            manage_each_other: r.manage_each_other,
                            member_count: r.member_count,
                            mentionable: r.mentionable,
                        })
                        .collect();
                    events::emit_role_list_received(events::RoleListReceivedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        roles,
                    });
                }
                Some(packet::Payload::RoleActionRes(resp)) => {
                    let role = resp.role.map(|r| events::RoleInfoPayload {
                        id: r.id,
                        name: r.name,
                        color: r.color,
                        position: r.position,
                        permissions: r.permissions,
                        is_default: r.is_default,
                        manage_each_other: r.manage_each_other,
                        member_count: r.member_count,
                        mentionable: r.mentionable,
                    });
                    events::emit_role_action_responded(events::RoleActionRespondedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        action: resp.action,
                        role,
                    });
                }
                Some(packet::Payload::MembershipRevoked(rev)) => {
                    flags.terminated.store(true, Ordering::SeqCst);
                    note_left(&state, &server_id).await;
                    events::emit_membership_revoked(events::MembershipRevokedPayload {
                        server_id: server_id.clone(),
                        action: rev.action,
                        reason: rev.reason,
                        actor: rev.actor,
                        actor_uid: rev.actor_uid,
                        expires_at: rev.expires_at,
                    });
                }
                Some(packet::Payload::VoicePresenceUpdate(update)) => {
                    let user_states = update
                        .user_states
                        .into_iter()
                        .map(|s| events::VoiceUserStatePayload {
                            username: s.username,
                            uid: s.uid,
                            is_muted: s.is_muted,
                            is_deafened: s.is_deafened,
                            is_server_muted: s.is_server_muted,
                            is_server_deafened: s.is_server_deafened,
                            is_suppressed: s.is_suppressed,
                            voice_frequency: s.voice_frequency.min(9) as u8,
                        })
                        .collect();

                    // Per-user codec capabilities for the renderer's voiceStore
                    // (watch-button gating + codec badges).
                    let participants = update.active_users.clone();
                    let user_capabilities: Vec<events::ClientCapabilitiesPayload> = update
                        .user_capabilities
                        .iter()
                        .map(|caps| events::ClientCapabilitiesPayload {
                            encode: caps
                                .encode
                                .iter()
                                .map(|c| events::CodecCapabilityPayload {
                                    codec: c.codec,
                                    max_width: c.max_width,
                                    max_height: c.max_height,
                                    max_fps: c.max_fps,
                                })
                                .collect(),
                            decode: caps
                                .decode
                                .iter()
                                .map(|c| events::CodecCapabilityPayload {
                                    codec: c.codec,
                                    max_width: c.max_width,
                                    max_height: c.max_height,
                                    max_fps: c.max_fps,
                                })
                                .collect(),
                        })
                        .collect();


                    // The MLS roster goes by uid (its credentials carry them).
                    let roster_uids = update.active_uids.clone();
                    voice_rosters.insert(update.channel_id.clone(), roster_uids.clone());
                    // The MLS group driver reconciles the roster (ghost
                    // removal, elected remover) from this same update.
                    {
                        let s = state.lock().await;
                        if let Some(h) = s.voice_mls.as_ref() {
                            if h.server_id == server_id && h.channel_id == update.channel_id {
                                let _ = h.tx.send(crate::e2ee::group::GroupCmd::Presence(roster_uids.clone()));
                            }
                        }
                    }
                    events::emit_voice_presence_updated(events::VoicePresenceUpdatedPayload {
                        server_id: server_id.clone(),
                        channel_id: update.channel_id,
                        participants,
                        participant_uids: update.active_uids,
                        user_states,
                        user_capabilities,
                        active_duration_ms: update.active_duration_ms,
                    });
                }
                // MLS delivery-service replies + other members' commits go
                // straight to the group driver for this channel.
                Some(packet::Payload::MlsGroupInfoRes(res)) => {
                    let s = state.lock().await;
                    if let Some(h) = s.voice_mls.as_ref() {
                        if h.server_id == server_id && h.channel_id == res.channel_id {
                            let _ = h.tx.send(crate::e2ee::group::GroupCmd::GroupInfoRes {
                                exists: res.exists,
                                epoch: res.epoch,
                                group_info: res.group_info,
                            });
                        }
                    }
                }
                Some(packet::Payload::MlsCommitRes(res)) => {
                    let s = state.lock().await;
                    if let Some(h) = s.voice_mls.as_ref() {
                        if h.server_id == server_id && h.channel_id == res.channel_id {
                            let _ = h.tx.send(crate::e2ee::group::GroupCmd::CommitRes {
                                success: res.success,
                                message: res.message,
                                epoch: res.epoch,
                            });
                        }
                    }
                }
                Some(packet::Payload::MlsCommitBroadcast(b)) => {
                    let s = state.lock().await;
                    if let Some(h) = s.voice_mls.as_ref() {
                        if h.server_id == server_id && h.channel_id == b.channel_id {
                            let _ = h.tx.send(crate::e2ee::group::GroupCmd::CommitBroadcast {
                                epoch: b.epoch,
                                sender: b.sender,
                                commit: b.commit,
                            });
                        }
                    }
                }
                Some(packet::Payload::StreamPresenceUpdate(update)) => {
                    let streams = update
                        .active_streams
                        .into_iter()
                        .map(|s| events::StreamInfoPayload {
                            stream_id: s.stream_id,
                            owner_username: s.owner_username,
                            owner_uid: s.owner_uid,
                            has_audio: s.has_audio,
                            resolution_width: s.resolution_width,
                            resolution_height: s.resolution_height,
                            fps: s.fps,
                            current_codec: s.current_codec,
                            enforced_codec: s.enforced_codec,
                            watcher_count: s.watcher_count,
                            takeover_enabled: s.takeover_enabled,
                            takeover_friends_only: s.takeover_friends_only,
                            annotations_enabled: s.annotations_enabled,
                            annotations_friends_only: s.annotations_friends_only,
                            clippable: s.clippable,
                            source_app: s.source_app,
                        })
                        .collect();
                    events::emit_stream_presence_updated(
                        server_id.clone(),
                        update.channel_id,
                        streams,
                    );
                }
                Some(packet::Payload::StreamThumbnailUpdate(thumb)) => {
                    events::emit_stream_thumbnail_updated(
                        thumb.owner_username,
                        thumb.owner_uid,
                        thumb.thumbnail_data,
                    );
                }
                Some(packet::Payload::FetchStreamThumbnailRes(res)) => {
                    // Resolve the matching oneshot waiter. If no waiter
                    // is registered (response arrived after timeout),
                    // drop silently — the caller already returned an
                    // error.
                    let mut s = state.lock().await;
                    if let Some(tx) = s.pending_thumbnail_fetches.remove(&res.owner_uid.to_string()) {
                        let _ = tx.send(res);
                    }
                }
                Some(packet::Payload::StreamCodecChangedNotify(notify)) => {
                    events::emit_stream_codec_changed(events::StreamCodecChangedPayload {
                        channel_id: notify.channel_id,
                        streamer_username: notify.streamer_username,
                        streamer_uid: notify.streamer_uid,
                        new_codec: notify.new_codec,
                        new_width: notify.new_width,
                        new_height: notify.new_height,
                        new_fps: notify.new_fps,
                        reason: notify.reason,
                    });
                }
                Some(packet::Payload::TakeoverSignal(sig)) => {
                    if let Some(inbound) = crate::api::takeover::from_proto(&sig) {
                        crate::remote_input::on_inbound_signal(inbound);
                    }
                }
                Some(packet::Payload::StreamPluginData(msg)) => {
                    crate::api::plugin_sideband::handle_inbound_community(&state, msg).await;
                }
                Some(packet::Payload::StreamAnnotation(msg)) => {
                    crate::api::annotations::handle_inbound_community(&state, &server_id, msg).await;
                }
                Some(packet::Payload::SoundboardListRes(resp)) => {
                    let config = resp
                        .config
                        .map(|c| events::SoundboardConfigPayload {
                            max_sounds: c.max_sounds,
                            max_file_bytes: c.max_file_bytes,
                            max_duration_ms: c.max_duration_ms,
                            max_concurrent_plays: c.max_concurrent_plays,
                        })
                        .unwrap_or_default();
                    let sounds = resp
                        .sounds
                        .into_iter()
                        .map(|s| events::SoundboardSoundPayload {
                            id: s.id,
                            name: s.name,
                            emoji: s.emoji,
                            uploader_uid: s.uploader_uid,
                            uploader_name: s.uploader_name,
                            created_at: s.created_at,
                            duration_ms: s.duration_ms,
                            size_bytes: s.size_bytes,
                            volume_percent: s.volume_percent,
                            sha256: s.sha256,
                        })
                        .collect();
                    events::emit_soundboard_list_received(events::SoundboardListReceivedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        sounds,
                        config,
                    });
                }
                Some(packet::Payload::SoundboardUpsert(s)) => {
                    events::emit_soundboard_upsert(events::SoundboardUpsertPayload {
                        server_id: server_id.clone(),
                        sound: events::SoundboardSoundPayload {
                            id: s.id,
                            name: s.name,
                            emoji: s.emoji,
                            uploader_uid: s.uploader_uid,
                            uploader_name: s.uploader_name,
                            created_at: s.created_at,
                            duration_ms: s.duration_ms,
                            size_bytes: s.size_bytes,
                            volume_percent: s.volume_percent,
                            sha256: s.sha256,
                        },
                    });
                }
                Some(packet::Payload::SoundboardDeleted(d)) => {
                    events::emit_soundboard_deleted(events::SoundboardDeletedPayload {
                        server_id: server_id.clone(),
                        sound_id: d.sound_id,
                    });
                }
                Some(packet::Payload::SoundboardActionRes(r)) => {
                    events::emit_soundboard_action_responded(events::SoundboardActionRespondedPayload {
                        server_id: server_id.clone(),
                        success: r.success,
                        message: r.message,
                        action: r.action,
                        sound_id: r.sound_id,
                    });
                }
                Some(packet::Payload::SoundboardConfigUpdated(c)) => {
                    events::emit_soundboard_config_updated(events::SoundboardConfigUpdatedPayload {
                        server_id: server_id.clone(),
                        config: events::SoundboardConfigPayload {
                            max_sounds: c.max_sounds,
                            max_file_bytes: c.max_file_bytes,
                            max_duration_ms: c.max_duration_ms,
                            max_concurrent_plays: c.max_concurrent_plays,
                        },
                    });
                }
                Some(packet::Payload::SoundboardConfigUpdateRes(r)) => {
                    let config = r
                        .config
                        .map(|c| events::SoundboardConfigPayload {
                            max_sounds: c.max_sounds,
                            max_file_bytes: c.max_file_bytes,
                            max_duration_ms: c.max_duration_ms,
                            max_concurrent_plays: c.max_concurrent_plays,
                        })
                        .unwrap_or_default();
                    events::emit_soundboard_config_update_responded(
                        events::SoundboardConfigUpdateRespondedPayload {
                            server_id: server_id.clone(),
                            success: r.success,
                            message: r.message,
                            config,
                        },
                    );
                }
                Some(packet::Payload::ClipConfigUpdated(c)) => {
                    events::emit_clip_config_updated(events::ClipConfigUpdatedPayload {
                        server_id: server_id.clone(),
                        config: map_clip_config(c),
                    });
                }
                Some(packet::Payload::ClipConfigUpdateRes(r)) => {
                    events::emit_clip_config_update_responded(events::ClipConfigUpdateRespondedPayload {
                        server_id: server_id.clone(),
                        success: r.success,
                        message: r.message,
                        config: r.config.map(map_clip_config).unwrap_or_default(),
                    });
                }
                Some(packet::Payload::ClipCreateRes(r)) => {
                    events::emit_clip_created(events::ClipCreatedPayload {
                        server_id: server_id.clone(),
                        success: r.success,
                        message: r.message,
                        clip: r.clip.map(map_clip_info),
                    });
                }
                Some(packet::Payload::ClipListRes(r)) => {
                    events::emit_clip_list_received(events::ClipListReceivedPayload {
                        server_id: server_id.clone(),
                        success: r.success,
                        message: r.message,
                        my_clips: r.my_clips.into_iter().map(map_clip_info).collect(),
                        gallery_clips: r.gallery_clips.into_iter().map(map_clip_info).collect(),
                        unshared_clips: r.unshared_clips.into_iter().map(map_clip_info).collect(),
                    });
                }
                Some(packet::Payload::ClipDeleteRes(r)) => {
                    events::emit_clip_delete_responded(events::ClipDeleteRespondedPayload {
                        server_id: server_id.clone(),
                        success: r.success,
                        message: r.message,
                        clip_id: r.clip_id,
                    });
                }
                Some(packet::Payload::ClipDeleted(d)) => {
                    events::emit_clip_deleted(events::ClipDeletedPayload {
                        server_id: server_id.clone(),
                        clip_id: d.clip_id,
                        was_published: d.was_published,
                    });
                }
                Some(packet::Payload::ClipGalleryUpsert(c)) => {
                    events::emit_clip_gallery_upserted(events::ClipGalleryUpsertedPayload {
                        server_id: server_id.clone(),
                        clip: map_clip_info(c),
                    });
                }
                Some(packet::Payload::StreamClipLimitNotify(n)) => {
                    events::emit_stream_clip_limit_reached(events::StreamClipLimitReachedPayload {
                        server_id: server_id.clone(),
                        channel_id: n.channel_id,
                        max_clippable_streams: n.max_clippable_streams,
                        active_clippable_streams: n.active_clippable_streams,
                        message: n.message,
                    });
                }
                Some(packet::Payload::SoundboardPlayEvent(ev)) => {
                    events::emit_soundboard_play_event(events::SoundboardPlayEventPayload {
                        server_id: server_id.clone(),
                        channel_id: ev.channel_id,
                        sound_id: ev.sound_id,
                        uid: ev.uid,
                        play_id: ev.play_id,
                        duration_ms: ev.duration_ms,
                        volume_percent: ev.volume_percent,
                        sha256: ev.sha256,
                    });
                }
                Some(packet::Payload::SoundboardPlayRejected(r)) => {
                    events::emit_soundboard_play_rejected(events::SoundboardPlayRejectedPayload {
                        server_id: server_id.clone(),
                        sound_id: r.sound_id,
                        reason: r.reason,
                    });
                }
                Some(packet::Payload::StreamWatcherNotify(notify)) => {
                    if notify.action == 1 {
                        crate::plugin_sideband::on_watcher_joined();
                        crate::media::video_pipeline::note_watcher_joined();
                    }
                    let evt = crate::state::WatcherEvent {
                        channel_id: notify.channel_id,
                        streamer_uid: notify.streamer_uid,
                        watcher_uid: notify.watcher_uid,
                        action: notify.action,
                    };
                    let s = state.lock().await;
                    let _ = s.watcher_event_tx.send(evt);
                }
                Some(packet::Payload::ChannelUpdateRes(resp)) => {
                    let channel = resp.channel.map(channel_info_payload);
                    events::emit_channel_updated(events::ChannelUpdatedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        channel,
                    });
                }
                Some(packet::Payload::ChannelActionRes(resp)) => {
                    let channel = resp.channel.map(channel_info_payload);
                    events::emit_channel_action_responded(
                        events::ChannelActionRespondedPayload {
                            server_id: server_id.clone(),
                            success: resp.success,
                            message: resp.message,
                            action: resp.action,
                            channel,
                        },
                    );
                }
                Some(packet::Payload::ChannelListUpdate(update)) => {
                    let channels = update
                        .channels
                        .into_iter()
                        .map(channel_info_payload)
                        .collect();
                    events::emit_channel_list_updated(events::ChannelListUpdatedPayload {
                        server_id: server_id.clone(),
                        channels,
                    });
                }
                Some(packet::Payload::ThreadCreateRes(resp)) => {
                    let thread = resp.thread.map(thread_info_payload);
                    if let Some(ref th) = thread {
                        let mut s = state.lock().await;
                        s.thread_parents.insert(
                            (server_id.clone(), th.id.clone()),
                            th.parent_channel_id.clone(),
                        );
                    }
                    events::emit_thread_create_responded(events::ThreadCreateRespondedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        thread,
                    });
                }
                Some(packet::Payload::ThreadCreated(b)) => {
                    if let Some(th) = b.thread.map(thread_info_payload) {
                        {
                            let mut s = state.lock().await;
                            s.thread_parents.insert(
                                (server_id.clone(), th.id.clone()),
                                th.parent_channel_id.clone(),
                            );
                        }
                        events::emit_thread_created(events::ThreadCreatedPayload {
                            server_id: server_id.clone(),
                            thread: th,
                        });
                    }
                }
                Some(packet::Payload::ThreadListRes(resp)) => {
                    let threads: Vec<events::ThreadInfoPayload> = resp
                        .threads
                        .into_iter()
                        .map(thread_info_payload)
                        .collect();
                    if !threads.is_empty() {
                        let mut s = state.lock().await;
                        for th in &threads {
                            s.thread_parents.insert(
                                (server_id.clone(), th.id.clone()),
                                th.parent_channel_id.clone(),
                            );
                        }
                    }
                    events::emit_thread_list_received(events::ThreadListReceivedPayload {
                        server_id: server_id.clone(),
                        parent_channel_id: resp.parent_channel_id,
                        archived: resp.archived,
                        success: resp.success,
                        message: resp.message,
                        threads,
                        has_more: resp.has_more,
                    });
                }
                Some(packet::Payload::ThreadUpdateRes(resp)) => {
                    let thread = resp.thread.map(thread_info_payload);
                    if let Some(ref th) = thread {
                        let mut s = state.lock().await;
                        s.thread_parents.insert(
                            (server_id.clone(), th.id.clone()),
                            th.parent_channel_id.clone(),
                        );
                    }
                    events::emit_thread_update_responded(events::ThreadUpdateRespondedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        thread,
                    });
                }
                Some(packet::Payload::ThreadUpdated(b)) => {
                    if let Some(th) = b.thread.map(thread_info_payload) {
                        {
                            let mut s = state.lock().await;
                            s.thread_parents.insert(
                                (server_id.clone(), th.id.clone()),
                                th.parent_channel_id.clone(),
                            );
                        }
                        events::emit_thread_updated(events::ThreadUpdatedPayload {
                            server_id: server_id.clone(),
                            thread: th,
                        });
                    }
                }
                Some(packet::Payload::ThreadDeleteRes(resp)) => {
                    events::emit_thread_delete_responded(events::ThreadDeleteRespondedPayload {
                        server_id: server_id.clone(),
                        success: resp.success,
                        message: resp.message,
                        thread_id: resp.thread_id,
                    });
                }
                Some(packet::Payload::ThreadDeleted(b)) => {
                    {
                        let mut s = state.lock().await;
                        s.thread_parents.remove(&(server_id.clone(), b.thread_id.clone()));
                    }
                    events::emit_thread_deleted(events::ThreadDeletedPayload {
                        server_id: server_id.clone(),
                        thread_id: b.thread_id,
                        parent_channel_id: b.parent_channel_id,
                        parent_message_id: b.parent_message_id,
                    });
                }
                Some(packet::Payload::ThreadMembersRes(resp)) => {
                    events::emit_thread_members_received(events::ThreadMembersReceivedPayload {
                        server_id: server_id.clone(),
                        thread_id: resp.thread_id,
                        success: resp.success,
                        message: resp.message,
                        member_uids: resp.member_uids,
                    });
                }
                Some(packet::Payload::ThreadMemberUpdated(b)) => {
                    events::emit_thread_member_updated(events::ThreadMemberUpdatedPayload {
                        server_id: server_id.clone(),
                        thread_id: b.thread_id,
                        parent_channel_id: b.parent_channel_id,
                        uid: b.uid,
                        joined: b.joined,
                        member_count: b.member_count,
                    });
                }
                Some(packet::Payload::ForumTagsUpdated(b)) => {
                    let tags = b.tags.into_iter().map(forum_tag_payload).collect();
                    events::emit_forum_tags_updated(events::ForumTagsUpdatedPayload {
                        server_id: server_id.clone(),
                        channel_id: b.channel_id,
                        tags,
                    });
                }
                Some(packet::Payload::ChannelReadSync(b)) => {
                    events::emit_channel_read_synced(events::ChannelReadSyncedPayload {
                        server_id: server_id.clone(),
                        channel_id: b.channel_id,
                        up_to_id: b.up_to_id,
                        mention_count: b.mention_count,
                        manual_unread: b.manual_unread,
                        server_wide: b.server_wide,
                    });
                }
                Some(packet::Payload::TypingEvent(e)) => {
                    events::emit_typing_received(events::TypingReceivedPayload {
                        server_id: server_id.clone(),
                        channel_id: e.channel_id,
                        uid: e.uid,
                        username: e.username,
                    });
                }
                _ => {
                    log::debug!("Unhandled community packet type: {}", packet.r#type);
                }
            }
        }

        // Read loop ended. If the server told us this session is over
        // for good (rejected auth, kicked/banned, left), retire the
        // client instead of reconnecting: the renderer has already
        // processed the corresponding event, and connection_lost lets
        // it clear connectedServers + the attachment registry.
        flags.signed_in.store(false, Ordering::SeqCst);
        *flags.signed_in_at.lock().unwrap() = None;
        if flags.terminated.load(Ordering::SeqCst) {
            log::info!(
                "Community {} session ended by server; not reconnecting",
                server_id
            );
            let removed = {
                let mut s = state.lock().await;
                s.pending_thumbnail_fetches.clear();
                match s.communities.get(&server_id) {
                    Some(c) if c.owns(&flags) => s.communities.remove(&server_id),
                    _ => None,
                }
            };
            if removed.is_none() {
                return;
            }
            events::emit_connection_lost("community", Some(server_id.clone()));
            // Dropping the client aborts its tasks — including this one,
            // which takes effect at the next await; we return right away.
            drop(removed);
            return;
        }
        if flags.removed_elsewhere.load(Ordering::SeqCst) {
            log::info!(
                "Community {} ended after MEMBERSHIP_REMOVED; not reconnecting",
                server_id
            );
            let removed = {
                let mut s = state.lock().await;
                s.pending_thumbnail_fetches.clear();
                match s.communities.get(&server_id) {
                    Some(c) if c.owns(&flags) => {
                        crate::e2ee::channel_keys::forget_server(&mut s, &server_id);
                        s.communities.remove(&server_id)
                    }
                    _ => None,
                }
            };
            if removed.is_none() {
                return;
            }
            events::emit_membership_removed(server_id.clone());
            events::emit_connection_lost("community", Some(server_id.clone()));
            drop(removed);
            return;
        }
        flags.leave_sent.store(false, Ordering::SeqCst);

        // Connection lost unexpectedly. Pull host/port/jwt from
        // current AppState so a moved client doesn't lose its config.
        let (host, port, jwt, retry) = {
            let mut s = state.lock().await;
            // Drop in-flight thumbnail waiters so their callers fail
            // fast (RecvError) instead of riding out the full timeout.
            s.pending_thumbnail_fetches.clear();
            match s.communities.get(&server_id) {
                Some(c) if c.owns(&flags) => (c.host.clone(), c.port, c.jwt.clone(), c.retry.clone()),
                Some(_) => {
                    // Another client took this one's place (a join): it is
                    // that one's to keep.
                    log::info!("Community {}: a replaced connection ended", server_id);
                    return;
                }
                None => {
                    log::warn!(
                        "Community {} read loop ended but client missing from state",
                        server_id
                    );
                    return;
                }
            }
        };
        log::warn!(
            "Community server {} read loop ended, starting reconnect",
            server_id
        );
        Self::start_reconnect(server_id, host, port, jwt, state, flags, retry, false);
    }
}

/// Keepalive ping every 30 s on `connection`. Lock-free (the write channel
/// cloned): a send blocking on a dead socket must never hold AppState.
fn spawn_keepalive(connection: &Connection) -> JoinHandle<()> {
    let ping_write_tx = connection.clone_write_tx();
    crate::rt::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            let data = build_packet(
                packet::Type::ClientPing,
                packet::Payload::Handshake(Handshake {
                    protocol_version: 0,
                    client_id: String::new(),
                }),
                None,
            );
            let send_result = tokio::time::timeout(std::time::Duration::from_secs(5), ping_write_tx.send(data)).await;
            match send_result {
                Ok(Ok(())) => {}
                _ => break,
            }
        }
    })
}

/// Abort every spawned tokio task when the client drops. Same reason
/// as CentralClient: without this, dropping a CommunityClient leaks
/// the router / ping / reconnect tasks and the tokio runtime can't
/// terminate, so closing the Electron window leaves decibell.exe
/// hanging in the background. (Connection's own Drop handles the
/// read/write tasks underneath.)
impl Drop for CommunityClient {
    fn drop(&mut self) {
        if let Some(t) = self.router_task.take() {
            t.abort();
        }
        if let Some(t) = self.reconnect_task.take() {
            t.abort();
        }
        if let Some(t) = self.ping_task.take() {
            t.abort();
        }
    }
}

fn map_clip_config(c: CommunityClipConfig) -> events::CommunityClipConfigPayload {
    events::CommunityClipConfigPayload {
        dvr_mode: c.dvr_mode,
        max_clippable_streams: c.max_clippable_streams,
        max_duration_secs: c.max_duration_secs,
        dvr_buffer_cap_mb: c.dvr_buffer_cap_mb,
        clip_storage_cap_mb: c.clip_storage_cap_mb,
        private_retention_days: c.private_retention_days,
        gallery_retention_days: c.gallery_retention_days,
    }
}

fn map_clip_info(c: CommunityClipInfo) -> events::CommunityClipInfoPayload {
    events::CommunityClipInfoPayload {
        id: c.id,
        is_published: c.is_published,
        title: c.title,
        clipped_by_uid: c.clipped_by_uid,
        clipped_by_name: c.clipped_by_name,
        streamer_uid: c.streamer_uid,
        streamer_name: c.streamer_name,
        channel_id: c.channel_id,
        created_at: c.created_at,
        expires_at: c.expires_at,
        duration_ms: c.duration_ms,
        width: c.width,
        height: c.height,
        size_bytes: c.size_bytes,
        has_thumbnail: c.has_thumbnail,
        sealed_keys: c.sealed_keys,
        codec: c.codec,
        stream_id: c.stream_id,
        source_app: c.source_app,
    }
}

#[cfg(test)]
mod tests {
    use super::{rekey_decision, Rekey};

    fn addr(h: &str, p: u16) -> Option<(String, u16)> {
        Some((h.to_string(), p))
    }

    #[test]
    fn invite_join_moves_onto_the_id_central_puts_here() {
        let d = rekey_decision("chat.example.org:7000", "chat.example.org", 7000, 5, addr("chat.example.org", 7000), None);
        assert_eq!(d, Rekey::To("5".into()));
        // Host case doesn't matter; central's record is stored lowercased.
        let d = rekey_decision("Chat.Example.org:7000", "Chat.Example.org", 7000, 5, addr("chat.example.org", 7000), None);
        assert_eq!(d, Rekey::To("5".into()));
    }

    #[test]
    fn a_hostile_server_cannot_claim_another_communitys_id() {
        // Central puts community 5 elsewhere: the claim is refused.
        let d = rekey_decision("evil.example:7000", "evil.example", 7000, 5, addr("chat.example.org", 7000), None);
        assert!(matches!(d, Rekey::Keep(Some(_))));
        // Same host, different port: still another address.
        let d = rekey_decision("1.2.3.4:7001", "1.2.3.4", 7001, 5, addr("1.2.3.4", 7000), None);
        assert!(matches!(d, Rekey::Keep(Some(_))));
        // Central has never told us where 5 is: unconfirmed, keep.
        let d = rekey_decision("1.2.3.4:7001", "1.2.3.4", 7001, 5, None, None);
        assert!(matches!(d, Rekey::Keep(Some(_))));
    }

    #[test]
    fn only_a_synthetic_host_port_id_is_rekeyed() {
        // Opened under a central id (auto-rejoin): never moves.
        let d = rekey_decision("7", "chat.example.org", 7000, 5, addr("chat.example.org", 7000), None);
        assert!(matches!(d, Rekey::Keep(Some(_))));
        // A "host:port" id for some other address than this connection's.
        let d = rekey_decision("other.example:7000", "chat.example.org", 7000, 5, addr("chat.example.org", 7000), None);
        assert!(matches!(d, Rekey::Keep(Some(_))));
        // Already keyed / nothing reported: silently kept.
        assert_eq!(rekey_decision("5", "h", 1, 5, addr("h", 1), None), Rekey::Keep(None));
        assert_eq!(rekey_decision("h:1", "h", 1, 0, addr("h", 1), None), Rekey::Keep(None));
    }

    #[test]
    fn never_displaces_a_client_connected_elsewhere() {
        let d = rekey_decision("h:1", "h", 1, 5, addr("h", 1), addr("other", 1));
        assert!(matches!(d, Rekey::Keep(Some(_))));
        // A stale client at this same address is replaced.
        let d = rekey_decision("h:1", "h", 1, 5, addr("h", 1), addr("H", 1));
        assert_eq!(d, Rekey::To("5".into()));
    }
}

/// Audit 2, V-1 and V-3: the connect loop against a community stand-in on loopback TLS
/// (`net::test_support`), each on a private AppState.
#[cfg(test)]
mod loop_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::{
        refusal, removal, CommunityClient, Refusal, RemovalKind, HOLD_BEFORE_STORE,
        REMOVED_REJOIN_GRACE, WAITING_FOR_TOKEN,
    };
    use crate::events::{testing, CoreEvent};
    use crate::net::proto::CommunityServerInfo;
    use crate::net::test_support::{eventually, state_with_token, token, FakeCommunity};

    fn set_hold(id: &str) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let (reached, release) = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
        let mut holds = HOLD_BEFORE_STORE.lock().unwrap();
        holds.retain(|(k, _, _)| k != id);
        holds.push((id.to_string(), reached.clone(), release.clone()));
        (reached, release)
    }

    fn clear_hold(id: &str) {
        HOLD_BEFORE_STORE.lock().unwrap().retain(|(k, _, _)| k != id);
    }

    fn removed_events(id: &str) -> usize {
        testing::take_events(|e| matches!(e, CoreEvent::MembershipRemoved(p) if p.server_id == id)).len()
    }

    /// A placeholder client for the core's own connect (the auto-rejoin's), started.
    async fn rejoin(state: &Arc<tokio::sync::Mutex<crate::state::AppState>>, id: &str, port: u16) {
        let mut s = state.lock().await;
        let jwt = s.token.clone().unwrap_or_default();
        s.communities.insert(id.to_string(), CommunityClient::pending(id.to_string(), "127.0.0.1".into(), port, jwt));
        s.communities.get(id).unwrap().start_connecting(state.clone());
    }

    async fn live(state: &Arc<tokio::sync::Mutex<crate::state::AppState>>, id: &str) -> bool {
        state.lock().await.communities.get(id).is_some_and(CommunityClient::is_live)
    }

    fn connect_failed(id: &str) -> Vec<String> {
        testing::take_events(|e| matches!(e, CoreEvent::ConnectFailed(p) if p.server_id.as_deref() == Some(id)))
            .into_iter()
            .filter_map(|e| match e {
                CoreEvent::ConnectFailed(p) => Some(p.message),
                _ => None,
            })
            .collect()
    }

    fn lost(id: &str) -> usize {
        testing::take_events(|e| matches!(e, CoreEvent::ConnectionLost(p) if p.server_id.as_deref() == Some(id))).len()
    }

    #[test]
    fn only_not_member_and_banned_end_a_membership() {
        assert_eq!(refusal("not_member"), Refusal::Gone);
        assert_eq!(refusal("banned"), Refusal::Gone);
        assert_eq!(refusal("auth"), Refusal::Token);
        for other in ["", "invalid_invite", "something_new"] {
            assert_eq!(refusal(other), Refusal::Retry, "{other:?}");
        }
    }

    /// A token this device knows has expired (its `exp` is past: a laptop woken after a day
    /// asleep, central's resume not back yet) is never presented: the loop says it waits and
    /// connects with central's next token, as soon as it comes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reconnect_never_presents_a_token_it_knows_has_expired() {
        testing::install_recording_sink();
        let community = FakeCommunity::accepting().await;
        let state = state_with_token(&token(-60, "expired"));
        let id = format!("v1-expired-{}", community.port);
        rejoin(&state, &id, community.port).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(community.seen().connections, 0, "an expired token was presented");
        let said = connect_failed(&id);
        assert!(said.iter().any(|m| m.starts_with(WAITING_FOR_TOKEN)), "{said:?}");
        let fresh = token(3600, "fresh");
        state.lock().await.token = Some(fresh.clone());
        crate::net::token::token_changed();
        assert!(community.wait(Duration::from_secs(3), |s| s.auths == [fresh.clone()]).await, "{:?}", community.seen());
        assert!(eventually(Duration::from_secs(3), || live(&state, &id)).await, "not signed in with the fresh token");
    }

    /// Refused for its token (`auth`), the client stays and its loop doesn't present that token
    /// again: it waits for central's next, then gets in. Refused as no longer a member, the
    /// client ends. Refused with any other code (an older server's empty one), it tries again on
    /// its back-off.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_reconnect_waits_for_a_fresh_token_and_only_gone_ends_it() {
        testing::install_recording_sink();
        let (stale, fresh) = (token(3600, "stale"), token(3600, "fresh"));
        let refuse = stale.clone();
        let community = FakeCommunity::start(Arc::new(move |t| (t == refuse).then_some("auth"))).await;
        let state = state_with_token(&stale);
        let id = format!("v1-auth-{}", community.port);
        rejoin(&state, &id, community.port).await;
        assert!(community.wait(Duration::from_secs(3), |s| s.auths.len() == 1 && s.closed == 1).await);
        // The back-off's first step is 0.5–1.5 s: by 3 s a loop that presented it again would have.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(community.seen().auths, [stale.clone()], "the refused token was presented again");
        assert!(state.lock().await.communities.contains_key(&id), "the client ended on `auth`");
        assert!(connect_failed(&id).iter().any(|m| m.starts_with(WAITING_FOR_TOKEN)));
        state.lock().await.token = Some(fresh.clone());
        crate::net::token::token_changed();
        assert!(community.wait(Duration::from_secs(3), |s| s.auths == [stale.clone(), fresh.clone()]).await, "{:?}", community.seen());
        assert!(eventually(Duration::from_secs(3), || live(&state, &id)).await);

        // Gone: the client ends, nothing is tried again.
        let gone = FakeCommunity::start(Arc::new(|_| Some("not_member"))).await;
        let gone_id = format!("v1-gone-{}", gone.port);
        rejoin(&state, &gone_id, gone.port).await;
        let state2 = state.clone();
        let g = gone_id.clone();
        assert!(
            eventually(Duration::from_secs(3), move || {
                let (state, g) = (state2.clone(), g.clone());
                async move { !state.lock().await.communities.contains_key(&g) }
            })
            .await,
            "not_member didn't end the client"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(gone.seen().connections, 1);

        // Any other code: tried again on the back-off, the client kept.
        let other = FakeCommunity::start(Arc::new(|_| Some(""))).await;
        let other_id = format!("v1-other-{}", other.port);
        rejoin(&state, &other_id, other.port).await;
        assert!(other.wait(Duration::from_secs(5), |s| s.connections >= 2).await, "an unexplained refusal wasn't tried again");
        assert!(state.lock().await.communities.contains_key(&other_id));
        for id in [&id, &other_id] {
            if let Some(mut c) = state.lock().await.communities.remove(id) {
                c.disconnect();
            }
        }
    }

    /// Audit 2, V-3, ordered: the core's own loop has connected and is held before it looks for
    /// its client; a join takes the community's place meanwhile; released, the loop finds a
    /// client not its own and goes, its connection closed and no router of it started: the
    /// join's session stays, nothing reconnects, nothing says the community was lost. Then the
    /// backstop alone: a loop whose client was swapped out without being stopped (as the join
    /// used to do) stores nothing into the one in its place.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_join_that_replaces_a_connecting_client_wins_the_race() {
        testing::install_recording_sink();
        let community = FakeCommunity::accepting().await;
        let state = state_with_token(&token(3600, "t"));
        let id = format!("v3-{}", community.port);
        let (reached, release) = set_hold(&id);
        rejoin(&state, &id, community.port).await;
        tokio::time::timeout(Duration::from_secs(5), reached.notified()).await.expect("the loop never connected");
        let _ = lost(&id);
        crate::api::servers::connect_with_invite_in(&state, id.clone(), "127.0.0.1".into(), community.port, None)
            .await
            .expect("the join");
        assert!(eventually(Duration::from_secs(3), || live(&state, &id)).await, "the join's session isn't live");
        release.notify_one();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let seen = format!("{:?}", community.seen());
        assert!(live(&state, &id).await, "the join's session went: {seen}");
        assert_eq!(community.seen().connections, 2, "a reconnect started over the join's session: {seen}");
        assert_eq!(community.seen().closed, 1, "the held loop's connection is still open: {seen}");
        assert_eq!(lost(&id), 0, "connection_lost for a healthy community");

        // The backstop: swap the client out without stopping its loop.
        let backstop = format!("v3b-{}", community.port);
        let (reached, release) = set_hold(&backstop);
        rejoin(&state, &backstop, community.port).await;
        tokio::time::timeout(Duration::from_secs(5), reached.notified()).await.expect("the loop never connected");
        let swapped = {
            let mut s = state.lock().await;
            let old = s.communities.remove(&backstop);
            let jwt = s.token.clone().unwrap();
            s.communities.insert(backstop.clone(), CommunityClient::pending(backstop.clone(), "127.0.0.1".into(), community.port, jwt));
            old
        };
        release.notify_one();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        {
            let s = state.lock().await;
            let now = s.communities.get(&backstop).expect("the client in its place");
            assert!(now.connection_write_tx().is_none() && !now.is_live(), "the swapped-out loop stored its connection into another client");
        }
        assert_eq!(community.seen().closed, 2, "the swapped-out loop's connection stayed open");
        assert_eq!(lost(&backstop), 0);
        clear_hold(&id);
        clear_hold(&backstop);
        drop(swapped);
        for id in [&id, &backstop] {
            if let Some(mut c) = state.lock().await.communities.remove(id) {
                c.disconnect();
            }
        }
    }

    #[test]
    fn a_removal_is_decided_by_who_opened_the_session() {
        // Case 1: already ending or this device sent a leave.
        assert_eq!(removal(true, false, true, true, Some(Duration::from_secs(1)), true, false), RemovalKind::Spared);
        assert_eq!(removal(false, true, true, true, Some(Duration::from_secs(1)), true, false), RemovalKind::Spared);
        assert_eq!(removal(true, false, false, false, None, true, true), RemovalKind::Spared);
        // Case 2: user-opened connection (live or awaiting answer).
        assert_eq!(removal(false, false, true, false, Some(Duration::from_secs(1)), true, false), RemovalKind::Spared);
        assert_eq!(removal(false, false, true, false, None, true, false), RemovalKind::Spared);
        // Case 3: core-opened live session within vs past the 10 s grace.
        assert_eq!(removal(false, false, true, true, Some(Duration::from_secs(9)), true, false), RemovalKind::Leave);
        assert_eq!(removal(false, false, true, true, Some(REMOVED_REJOIN_GRACE), true, false), RemovalKind::Spared);
        assert_eq!(removal(false, false, true, true, Some(Duration::from_secs(11)), true, false), RemovalKind::Spared);
        // Case 3 in a private community: the session never added the account (a private
        // community accepts members only), so it is left alone whatever its age.
        assert_eq!(removal(false, false, true, true, Some(Duration::from_secs(1)), false, false), RemovalKind::Spared);
        assert_eq!(removal(false, false, true, true, Some(Duration::from_secs(11)), false, false), RemovalKind::Spared);
        // Case 4: core-opened connection awaiting its sign-in answer.
        assert_eq!(removal(false, false, true, true, None, true, false), RemovalKind::Answering);
        // Case 5: no live connection, connect loop running.
        assert_eq!(removal(false, false, false, true, None, true, true), RemovalKind::Woken);
        assert_eq!(removal(false, false, false, false, None, true, true), RemovalKind::Woken);
        // Case 6: no live connection, no loop (e.g. stopped on cert mismatch).
        assert_eq!(removal(false, false, false, false, None, true, false), RemovalKind::Drop);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_stops_the_cores_own_connect_before_it_signs_in() {
        testing::install_recording_sink();
        let community = FakeCommunity::start(Arc::new(|_| Some(""))).await;
        let state = state_with_token(&token(3600, "t"));
        let num_id = 100_000 + community.port as i32;
        let id = num_id.to_string();
        rejoin(&state, &id, community.port).await;
        assert!(
            community.wait(Duration::from_secs(3), |s| s.connections == 1 && s.closed == 1).await,
            "first attempt didn't fail into back-off: {:?}",
            community.seen()
        );
        assert!(
            eventually(Duration::from_secs(3), || {
                let state = state.clone();
                let id = id.clone();
                async move { state.lock().await.communities.get(&id).is_some_and(CommunityClient::is_connecting) }
            })
            .await,
            "connect loop handle wasn't stored yet"
        );
        let _ = removed_events(&id);
        let info = CommunityServerInfo {
            id: num_id,
            host_ip: "127.0.0.1".into(),
            port: community.port as i32,
            ..Default::default()
        };
        crate::net::central::drop_removed_membership(&state, info).await;
        let mut got_removed = 0usize;
        let done = eventually(Duration::from_millis(300), || {
            got_removed += removed_events(&id);
            let seen = got_removed;
            let state = state.clone();
            let id = id.clone();
            async move { seen > 0 && !state.lock().await.communities.contains_key(&id) }
        })
        .await;
        assert!(done, "removal didn't stop the connecting loop within 300 ms");
        tokio::time::sleep(Duration::from_millis(150)).await;
        got_removed += removed_events(&id);
        assert_eq!(community.seen().connections, 1, "another sign-in was attempted after removal");
        assert_eq!(got_removed, 1, "expected exactly one MembershipRemoved event");
        assert!(
            state.lock().await.left_communities.contains_key(&("127.0.0.1".into(), community.port)),
            "address wasn't remembered in left_communities"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_answered_mid_sign_in_leaves_again_quietly() {
        testing::install_recording_sink();
        let community = FakeCommunity::accepting().await;
        let state = state_with_token(&token(3600, "t"));
        let num_id = 200_000 + community.port as i32;
        let id = num_id.to_string();
        let (reached, release) = set_hold(&id);
        rejoin(&state, &id, community.port).await;
        tokio::time::timeout(Duration::from_secs(5), reached.notified())
            .await
            .expect("the loop never sent its sign-in");
        assert!(
            eventually(Duration::from_secs(3), || {
                let state = state.clone();
                let id = id.clone();
                async move { state.lock().await.communities.get(&id).is_some_and(CommunityClient::is_connecting) }
            })
            .await,
            "connect loop handle wasn't stored yet"
        );
        let _ = removed_events(&id);
        let _ = testing::take_events(|e| {
            matches!(
                e,
                CoreEvent::CommunityAuthResponded(p) if p.server_id == id
            ) || matches!(
                e,
                CoreEvent::ModActionResponded(p) if p.server_id == id
            )
        });
        let info = CommunityServerInfo {
            id: num_id,
            host_ip: "127.0.0.1".into(),
            port: community.port as i32,
            ..Default::default()
        };
        crate::net::central::drop_removed_membership(&state, info).await;
        release.notify_one();
        let gone = eventually(Duration::from_secs(3), || {
            let state = state.clone();
            let id = id.clone();
            async move { !state.lock().await.communities.contains_key(&id) }
        })
        .await;
        clear_hold(&id);
        assert!(gone, "client wasn't removed after quiet leave: {:?}", community.seen());
        assert!(
            community.wait(Duration::from_secs(3), |s| s.leaves == 1 && s.closed == 1).await,
            "expected one quiet leave and closed connection: {:?}",
            community.seen()
        );
        let auth_ok = testing::take_events(|e| {
            matches!(e, CoreEvent::CommunityAuthResponded(p) if p.server_id == id && p.success)
        });
        let mod_res = testing::take_events(|e| {
            matches!(e, CoreEvent::ModActionResponded(p) if p.server_id == id)
        });
        assert!(auth_ok.is_empty(), "quiet leave emitted CommunityAuthResponded success");
        assert!(mod_res.is_empty(), "quiet leave emitted ModActionResponded");
        assert_eq!(removed_events(&id), 1, "expected one MembershipRemoved event");
        assert!(
            state.lock().await.left_communities.contains_key(&("127.0.0.1".into(), community.port)),
            "address wasn't remembered in left_communities"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_spares_the_users_own_session_and_a_leave_in_flight() {
        testing::install_recording_sink();
        let state = state_with_token(&token(3600, "t"));

        // 1. Live session opened by the user (connect_with_invite_in): spared.
        let community = FakeCommunity::accepting().await;
        let num_id = 300_000 + community.port as i32;
        let id = num_id.to_string();
        crate::api::servers::connect_with_invite_in(&state, id.clone(), "127.0.0.1".into(), community.port, None)
            .await
            .expect("the user's join");
        assert!(eventually(Duration::from_secs(3), || live(&state, &id)).await, "user's session isn't live");
        let _ = removed_events(&id);
        let info = CommunityServerInfo {
            id: num_id,
            host_ip: "127.0.0.1".into(),
            port: community.port as i32,
            ..Default::default()
        };
        crate::net::central::drop_removed_membership(&state, info).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(live(&state, &id).await, "user's own session was dropped");
        assert_eq!(community.seen().leaves, 0, "user's own session sent a leave");
        assert_eq!(removed_events(&id), 0, "user's own session emitted MembershipRemoved");
        assert!(
            !state.lock().await.left_communities.contains_key(&("127.0.0.1".into(), community.port)),
            "K1 ran for a spared user session"
        );

        // 2. Core-opened session with this device's own leave in flight: spared.
        let community2 = FakeCommunity::accepting().await;
        let num_id2 = 400_000 + community2.port as i32;
        let id2 = num_id2.to_string();
        rejoin(&state, &id2, community2.port).await;
        assert!(eventually(Duration::from_secs(3), || live(&state, &id2)).await, "rejoin session isn't live");
        state.lock().await.communities.get(&id2).expect("client").mark_leaving();
        let _ = removed_events(&id2);
        let info2 = CommunityServerInfo {
            id: num_id2,
            host_ip: "127.0.0.1".into(),
            port: community2.port as i32,
            ..Default::default()
        };
        crate::net::central::drop_removed_membership(&state, info2).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(live(&state, &id2).await, "leave-in-flight session was dropped");
        assert_eq!(community2.seen().leaves, 0, "leave-in-flight session sent another leave");
        assert_eq!(removed_events(&id2), 0, "leave-in-flight session emitted MembershipRemoved");
        assert!(
            !state.lock().await.left_communities.contains_key(&("127.0.0.1".into(), community2.port)),
            "K1 ran for a leave-in-flight session"
        );

        for id in [&id, &id2] {
            if let Some(mut c) = state.lock().await.communities.remove(id) {
                c.disconnect();
            }
        }
    }

    fn info(id: i32, port: u16) -> CommunityServerInfo {
        CommunityServerInfo { id, host_ip: "127.0.0.1".into(), port: port as i32, ..Default::default() }
    }

    async fn gone(state: &Arc<tokio::sync::Mutex<crate::state::AppState>>, id: &str) -> bool {
        !state.lock().await.communities.contains_key(id)
    }

    async fn remembered_left(state: &Arc<tokio::sync::Mutex<crate::state::AppState>>, port: u16) -> bool {
        state.lock().await.left_communities.contains_key(&("127.0.0.1".into(), port))
    }

    /// K2 case 3 itself (review F6): a session the core opened moments ago, live and answered,
    /// in a public community: exactly one leave goes out, nothing reaches the UI but
    /// `membership_removed`, and the client is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_leaves_a_session_the_core_opened_moments_ago() {
        testing::install_recording_sink();
        let community = FakeCommunity::accepting().await;
        let state = state_with_token(&token(3600, "t"));
        let num_id = 500_000 + community.port as i32;
        let id = num_id.to_string();
        rejoin(&state, &id, community.port).await;
        assert!(eventually(Duration::from_secs(3), || live(&state, &id)).await, "the core's session isn't live");
        let _ = removed_events(&id);
        let _ = testing::take_events(|e| matches!(e, CoreEvent::ModActionResponded(p) if p.server_id == id));
        crate::net::central::drop_removed_membership(&state, info(num_id, community.port)).await;
        assert!(eventually(Duration::from_secs(3), || gone(&state, &id)).await, "the client stayed: {:?}", community.seen());
        assert!(community.wait(Duration::from_secs(3), |s| s.closed == 1).await);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(community.seen().leaves, 1, "exactly one leave");
        assert_eq!(community.seen().connections, 1, "it connected again");
        assert_eq!(removed_events(&id), 1, "exactly one MembershipRemoved");
        assert!(
            testing::take_events(|e| matches!(e, CoreEvent::ModActionResponded(p) if p.server_id == id)).is_empty(),
            "the quiet leave reached the UI as the user's own"
        );
        // Remembered as left: central's push for this session's own sign-in (it added the
        // account) is still on its way and is ignored.
        assert!(remembered_left(&state, community.port).await);
    }

    /// A second push while the quiet leave of the first awaits its answer (the leave itself
    /// makes central push again) sends no second leave.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_removal_sends_no_second_leave() {
        let community = FakeCommunity::accepting().await;
        let state = state_with_token(&token(3600, "t"));
        let id = format!("{}", 550_000 + community.port as i32);
        rejoin(&state, &id, community.port).await;
        assert!(eventually(Duration::from_secs(3), || live(&state, &id)).await, "the core's session isn't live");
        {
            let s = state.lock().await;
            let client = s.communities.get(&id).expect("client");
            assert!(matches!(client.removed_elsewhere(), super::Removal::Leave(_)), "the first push leaves");
            assert!(matches!(client.removed_elsewhere(), super::Removal::Answering), "the second waits for the first's answer");
        }
        let client = state.lock().await.communities.remove(&id);
        if let Some(mut c) = client {
            c.disconnect();
        }
    }

    /// K2 case 4, refused: the sign-in was on the wire when the push came and the community
    /// refuses it (here with the code that is otherwise retried): the client ends, nothing
    /// is tried again and the UI hears only `membership_removed`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refusal_after_a_removal_ends_the_client_without_a_retry() {
        testing::install_recording_sink();
        let community = FakeCommunity::start(Arc::new(|_| Some(""))).await;
        let state = state_with_token(&token(3600, "t"));
        let num_id = 600_000 + community.port as i32;
        let id = num_id.to_string();
        let (reached, release) = set_hold(&id);
        rejoin(&state, &id, community.port).await;
        tokio::time::timeout(Duration::from_secs(5), reached.notified()).await.expect("the loop never sent its sign-in");
        assert!(
            eventually(Duration::from_secs(3), || {
                let (state, id) = (state.clone(), id.clone());
                async move { state.lock().await.communities.get(&id).is_some_and(CommunityClient::is_connecting) }
            })
            .await
        );
        let _ = removed_events(&id);
        let _ = testing::take_events(|e| matches!(e, CoreEvent::CommunityAuthResponded(p) if p.requested_server_id == id));
        let _ = connect_failed(&id);
        crate::net::central::drop_removed_membership(&state, info(num_id, community.port)).await;
        release.notify_one();
        let ended = eventually(Duration::from_secs(3), || gone(&state, &id)).await;
        clear_hold(&id);
        assert!(ended, "the refused client stayed: {:?}", community.seen());
        // Longer than the first back-off step would be cut to by nothing: a retry would show.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(community.seen().connections, 1, "the refusal was retried");
        assert_eq!(removed_events(&id), 1, "exactly one MembershipRemoved");
        assert!(
            testing::take_events(|e| matches!(e, CoreEvent::CommunityAuthResponded(p) if p.requested_server_id == id)).is_empty(),
            "the refusal reached the UI (it would toast and ask central to drop the membership)"
        );
        assert!(connect_failed(&id).is_empty(), "a failed connect was reported");
    }

    /// K2 cases 6 and 7: a client with no connection and no loop goes at once; a community
    /// this device has no client for is still reported (the model drops a stale tile), and
    /// both are remembered as left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_drops_a_stopped_client_and_reports_one_it_has_no_client_for() {
        testing::install_recording_sink();
        let state = state_with_token(&token(3600, "t"));
        let (stopped, absent) = (700_001, 700_002);
        {
            let mut s = state.lock().await;
            let jwt = s.token.clone().unwrap_or_default();
            s.communities.insert(stopped.to_string(), CommunityClient::pending(stopped.to_string(), "127.0.0.1".into(), 7001, jwt));
        }
        let _ = (removed_events(&stopped.to_string()), removed_events(&absent.to_string()));
        crate::net::central::drop_removed_membership(&state, info(stopped, 7001)).await;
        assert!(gone(&state, &stopped.to_string()).await, "a stopped client stayed");
        assert_eq!(removed_events(&stopped.to_string()), 1);
        assert!(remembered_left(&state, 7001).await);

        crate::net::central::drop_removed_membership(&state, info(absent, 7002)).await;
        assert_eq!(removed_events(&absent.to_string()), 1);
        assert!(remembered_left(&state, 7002).await);
    }

    /// A private community accepts members only: a session there never added the account, so
    /// a removal neither leaves a live one the core opened moments ago nor one whose sign-in
    /// was on the wire (it was invited again since: leaving would cost a new invite).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_never_leaves_a_private_community() {
        testing::install_recording_sink();
        let state = state_with_token(&token(3600, "t"));

        let community = FakeCommunity::start_listed(Arc::new(|_| None), false).await;
        let num_id = 800_000 + community.port as i32;
        let id = num_id.to_string();
        rejoin(&state, &id, community.port).await;
        assert!(eventually(Duration::from_secs(3), || live(&state, &id)).await, "the core's session isn't live");
        let _ = removed_events(&id);
        crate::net::central::drop_removed_membership(&state, info(num_id, community.port)).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(live(&state, &id).await, "a member's session in a private community was dropped");
        assert_eq!(community.seen().leaves, 0);
        assert_eq!(removed_events(&id), 0);
        assert!(!remembered_left(&state, community.port).await, "K1 ran for a spared session");

        // The sign-in on the wire when the push comes.
        let community2 = FakeCommunity::start_listed(Arc::new(|_| None), false).await;
        let num_id2 = 850_000 + community2.port as i32;
        let id2 = num_id2.to_string();
        let (reached, release) = set_hold(&id2);
        rejoin(&state, &id2, community2.port).await;
        tokio::time::timeout(Duration::from_secs(5), reached.notified()).await.expect("the loop never sent its sign-in");
        assert!(
            eventually(Duration::from_secs(3), || {
                let (state, id) = (state.clone(), id2.clone());
                async move { state.lock().await.communities.get(&id).is_some_and(CommunityClient::is_connecting) }
            })
            .await
        );
        let _ = removed_events(&id2);
        let _ = testing::take_events(|e| matches!(e, CoreEvent::CommunityAuthResponded(p) if p.server_id == id2));
        crate::net::central::drop_removed_membership(&state, info(num_id2, community2.port)).await;
        release.notify_one();
        let in_ = eventually(Duration::from_secs(3), || live(&state, &id2)).await;
        clear_hold(&id2);
        assert!(in_, "the member's sign-in didn't become a session: {:?}", community2.seen());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(live(&state, &id2).await);
        assert_eq!(community2.seen().leaves, 0, "it left a private community");
        assert_eq!(removed_events(&id2), 0);
        assert_eq!(
            testing::take_events(|e| matches!(e, CoreEvent::CommunityAuthResponded(p) if p.server_id == id2 && p.success)).len(),
            1,
            "the session wasn't reported to the UI"
        );
        assert!(!remembered_left(&state, community2.port).await, "the entry of a membership that exists stayed");

        for id in [&id, &id2] {
            if let Some(mut c) = state.lock().await.communities.remove(id) {
                c.disconnect();
            }
        }
    }

    /// A push while a join the user asked for is still connecting (its client not yet in
    /// `communities`) is about the membership before that join: nothing is reported or
    /// remembered, and the mark goes when the join ends, either way.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_during_the_users_own_join_is_left_alone() {
        testing::install_recording_sink();
        let state = state_with_token(&token(3600, "t"));
        let num_id = 900_001;
        let id = num_id.to_string();
        state.lock().await.joining_communities.insert(("127.0.0.1".into(), 9001));
        let _ = removed_events(&id);
        crate::net::central::drop_removed_membership(&state, info(num_id, 9001)).await;
        assert_eq!(removed_events(&id), 0, "the join in flight was reported as removed");
        assert!(!remembered_left(&state, 9001).await, "K1 ran over the user's join");
        state.lock().await.joining_communities.clear();

        let community = FakeCommunity::accepting().await;
        let joined = format!("{}", 950_000 + community.port as i32);
        crate::api::servers::connect_with_invite_in(&state, joined.clone(), "127.0.0.1".into(), community.port, None)
            .await
            .expect("the user's join");
        assert!(state.lock().await.joining_communities.is_empty(), "the mark outlived a join that got in");
        // A port nothing listens on: the join fails.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        assert!(crate::api::servers::connect_with_invite_in(&state, "950000".into(), "127.0.0.1".into(), dead, None).await.is_err());
        assert!(state.lock().await.joining_communities.is_empty(), "the mark outlived a join that failed");
        let client = state.lock().await.communities.remove(&joined);
        if let Some(mut c) = client {
            c.disconnect();
        }
    }
}
