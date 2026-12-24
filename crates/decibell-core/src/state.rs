//! Process-global state.
//!
//! Two layers:
//!   - `BootConfig` is set once from `init(opts, bus)` and never changes.
//!     Anything that needs `userDataDir` / `appVersion` reads it without
//!     locking.
//!   - `AppState` is the mutable engine state (network clients, voice/video
//!     engines, etc.). Wrapped in `Arc<tokio::sync::Mutex<_>>` so commands
//!     can hold the lock across `.await` points (TLS writes, SQLite, etc.).
//!     Mirrors the existing tauri-client `state.rs` shape — fields land here
//!     as the corresponding modules port over.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tokio::sync::{broadcast, oneshot, Mutex};

use crate::media::caps::CodecCap;
use crate::media::{AudioStreamEngine, VideoEngine, VoiceEngine};
use crate::net::central::CentralClient;
use crate::net::community::CommunityClient;
use crate::net::proto::{
    ChannelKeysPublishRes, ChannelKeysRes, E2eeFetchBackupRes, E2eeFetchKeysRes,
    E2eePublishKeysRes, FetchAvatarRes, FetchStreamThumbnailRes, FriendsInCommunityResponse, InviteResolveResponse,
    UpdateAvatarRes,
};

/// Plan C: server-pushed event when a watcher starts or stops watching the
/// LOCAL user's stream. Distributed to the active video pipeline via a tokio
/// broadcast channel so the CodecSelector can recompute the LCD codec choice.
#[derive(Clone, Debug)]
pub struct WatcherEvent {
    pub channel_id: String,
    pub streamer_uid: i64,
    pub watcher_uid: i64,
    /// Mirrors chatproj::StreamWatcherNotify::Action — 1 = JOINED, 2 = LEFT.
    pub action: i32,
}

/// See `AppState::pending_call`.
pub struct PendingCall {
    pub call_id: String,
    pub peer_uid: i64,
    pub local: crate::media::call_crypto::LocalKeyPair,
    pub voice: std::net::UdpSocket,
    pub media: std::net::UdpSocket,
}

/// See `AppState::active_call`.
pub struct ActiveCall {
    pub call_id: String,
    pub peer: String,
    /// The peer's uid: their media key (what their packets name as sender).
    pub peer_uid: i64,
    /// Set by `call_end` to abort an in-flight punch / silence the watchdog.
    pub stop: Arc<std::sync::atomic::AtomicBool>,
    pub watchdog: Option<tokio::task::JoinHandle<()>>,
    /// E2EE cipher state for TCP `CallSignal::PLUGIN_DATA` sideband payloads.
    pub plugin_data_crypto: Option<Arc<crate::media::call_crypto::PluginCallCrypto>>,
}

pub struct BootConfig {
    pub user_data_dir: PathBuf,
    pub app_version: String,
    /// At-rest key for the E2EE key store (from Electron safeStorage);
    /// None → config.rs derivation. See e2ee/keystore.rs.
    pub e2ee_local_key: Option<[u8; 32]>,
}

pub struct AppState {
    pub central: Option<CentralClient>,
    pub communities: HashMap<String, CommunityClient>,
    /// Communities this account left or was removed from, on this device and in this run
    /// (address → when): the answer to a leave, a kick or a ban. A MEMBERSHIP_ADDED that
    /// central sends for one of them soon after is a stale echo of the join before it, and
    /// connecting on it would join a public community again (`net::central`,
    /// `join_added_membership`). Only a join the user asks for on this device clears the entry:
    /// a MEMBERSHIP_ADDED inside the guard is ignored whoever told of the removal (the community's
    /// answer or central's MEMBERSHIP_REMOVED), because it may as well be another device's own
    /// connect adding the account again, which that device is about to undo.
    /// The account's, not the device's: emptied at sign-out and when another account signs in.
    pub left_communities: HashMap<(String, u16), std::time::Instant>,
    /// Communities (lowercased host, port) a join the user asked for is connecting to right
    /// now: its client isn't in `communities` until the connection is up, and a
    /// MEMBERSHIP_REMOVED in between is about the membership before this join.
    pub joining_communities: std::collections::HashSet<(String, u16)>,
    pub username: Option<String>,
    /// Our account uid (LoginResponse.uid; users by uid). 0 until login,
    /// or against a central from before it was sent.
    pub uid: i64,
    pub token: Option<String>,
    /// Login credentials so a dropped central connection can silently
    /// re-authenticate. Cleared on logout and when central refuses the
    /// password. Persisted (sealed, config.rs) once central accepts a typed
    /// sign-in, so an app restart signs in again (`auto_login`).
    pub credentials: Option<(String, String)>,
    /// LoginResponse.resume_token: a dropped central connection signs back
    /// in with it, costing central no password check (a restart brings
    /// everyone back at once). Central-only: never sent to a community.
    /// Cleared on logout, in memory only.
    pub resume_token: Option<String>,
    /// The last LOGIN_REQ was a resume: a refusal falls back to the
    /// password instead of reporting a failed sign-in.
    pub resume_pending: bool,
    /// The user typed `credentials` (`login`): save them once central
    /// accepts them, never before the reply and never on a resume.
    pub save_credentials_on_login: bool,
    /// In-flight `resolve_invite_code` calls keyed by (uppercased)
    /// invite code. The central router fulfils each waiter when the
    /// matching INVITE_RESOLVE_RES arrives; the caller drops its half
    /// after a 5s timeout.
    pub pending_invite_resolves: HashMap<String, oneshot::Sender<InviteResolveResponse>>,
    /// friends_in_community waiters, by central's community id (the newest
    /// request for a community wins).
    pub pending_friends_in_community: HashMap<i64, oneshot::Sender<FriendsInCommunityResponse>>,
    /// Active voice channel session. None when not in a voice channel.
    /// Lifecycle: created in `join_voice_channel`, dropped in
    /// `leave_voice_channel` or on logout.
    pub voice_engine: Option<VoiceEngine>,
    /// Active screen-share encoding pipeline. None when not streaming.
    pub video_engine: Option<VideoEngine>,
    /// Active stream-audio encoding pipeline. None when not streaming
    /// (or streaming without share-audio).
    pub audio_stream_engine: Option<AudioStreamEngine>,
    /// Application filter for share-audio (mode + ticked app identities).
    /// Set by `set_stream_audio_filter` and by `start_screen_share`'s
    /// args; remembered here so a filter chosen before the engine exists
    /// applies when the next stream starts. Mirrored on the live
    /// `AudioStreamEngine` when one is running.
    pub stream_audio_filter: crate::media::stream_audio_filter::StreamAudioFilter,
    pub connected_voice_server: Option<String>,
    pub connected_voice_channel: Option<String>,
    /// The microphone's mute and deafen: the one record of them, kept across
    /// voice sessions and calls; a running engine is handed it after every
    /// change (`media::mic_state`, `api::voice::change_mic`).
    pub voice_mic: crate::media::mic_state::MicState,
    /// Stop signal for the temporary mic-test capture (settings UI
    /// level meter). Setting this to true stops the test. None when
    /// no test is running.
    pub mic_test_stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// WebCodecs decoder capabilities probed in the React layer at boot
    /// and shipped here via `set_decoder_caps`. PR8: encoder caps now
    /// also come from the renderer (WebCodecs.VideoEncoder.isConfigSupported)
    /// and live alongside decode caps; native-side FFmpeg encoder probing
    /// went away with the FFmpeg removal.
    pub decoder_caps: Vec<CodecCap>,
    pub encoder_caps: Vec<CodecCap>,
    /// P2P DM calls — from LoginResponse. `stun_servers` empty means
    /// "use the built-in default list"; `call_signaling` is false on an
    /// older central that never relays CALL_SIGNAL (the renderer gates
    /// the Call button on it).
    pub stun_servers: Vec<String>,
    /// The accounts the renderer is showing (PRESENCE_SUBSCRIBE): sent on
    /// change and again after every central login, so a reconnect keeps
    /// the subscription (central-scaling-design.md).
    pub presence_watch: Vec<i64>,
    pub call_signaling: bool,
    /// A DM call between `call_prepare` (sockets bound, STUN done, keypair
    /// minted) and `call_connect`. Replaced by a newer prepare; aborted by
    /// `call_end`.
    pub pending_call: Option<PendingCall>,
    /// The DM call currently punching or connected. While set, the
    /// VoiceEngine belongs to the call (connected_voice_* stay None) and
    /// join_voice_channel refuses.
    pub active_call: Option<ActiveCall>,
    /// Plan C: tokio broadcast channel for STREAM_WATCHER_NOTIFY events
    /// inbound from the community server. Pipeline subscribes once at
    /// startup, drops the AppState lock, and processes events without
    /// touching AppState again.
    pub watcher_event_tx: broadcast::Sender<WatcherEvent>,
    /// In-flight UPDATE_AVATAR_REQ — at most one upload at a time per
    /// session (the AccountTab disables its buttons during the round-
    /// trip). Replaced if a new upload starts; the previous oneshot
    /// resolves to nothing and the renderer-side .await times out
    /// at 5s.
    pub pending_avatar_update: Option<oneshot::Sender<UpdateAvatarRes>>,
    /// In-flight FETCH_AVATAR_REQ calls keyed by target uid (decimal). The
    /// central router resolves each waiter when the matching
    /// FETCH_AVATAR_RES arrives; the caller drops its half after a 5s
    /// timeout.
    pub pending_avatar_fetches: HashMap<String, oneshot::Sender<FetchAvatarRes>>,
    /// In-flight FETCH_STREAM_THUMBNAIL_REQ calls keyed by
    /// streamer uid (decimal). Resolved by the community router when the
    /// matching FETCH_STREAM_THUMBNAIL_RES arrives. Last-request-wins per
    /// streamer — a previous in-flight fetch for the same user gets
    /// its sender replaced; the earlier .await times out, harmless.
    pub pending_thumbnail_fetches: HashMap<String, oneshot::Sender<FetchStreamThumbnailRes>>,
    /// E2EE DMs: status, own keys, peer pins, session caches. Reset on
    /// logout; bootstrapped after every LoginRes.
    pub e2ee: crate::e2ee::session::E2ee,
    /// In-flight E2EE_FETCH_KEYS_REQ waiters keyed by ("u:<uid>" or
    /// "n:<name>", key_id as requested — 0 = current). Several callers may
    /// want the same bundle.
    pub pending_key_fetches:
        HashMap<(String, u32), Vec<oneshot::Sender<E2eeFetchKeysRes>>>,
    /// In-flight E2EE_PUBLISH_KEYS_REQ (setup / reset / passphrase change
    /// serialise through the settings UI — one at a time).
    pub pending_key_publish: Option<oneshot::Sender<E2eePublishKeysRes>>,
    /// In-flight E2EE_FETCH_BACKUP_REQ.
    pub pending_backup_fetch: Option<oneshot::Sender<E2eeFetchBackupRes>>,
    /// In-flight RENAME_REQ (one at a time, from the account settings).
    pub pending_rename: Option<oneshot::Sender<crate::net::proto::RenameResponse>>,
    /// Devices and passwords (api/devices.rs): the command waiting on
    /// each answer.
    pub pending_device_list: Option<oneshot::Sender<crate::net::proto::DeviceListResponse>>,
    pub pending_device_sign_out: Option<oneshot::Sender<crate::net::proto::DeviceSignOutResponse>>,
    pub pending_password_change: Option<oneshot::Sender<crate::net::proto::PasswordChangeResponse>>,
    /// The ordered DM crypto worker's queue (installed on first DM
    /// packet; outlives reconnects). See e2ee/session.rs.
    pub dm_crypto_tx: Option<tokio::sync::mpsc::Sender<crate::e2ee::session::DmJob>>,
    /// The MLS group driver for the current voice channel session
    /// (community path only). Created in `join_voice_channel`, dropped
    /// with the engine. Its `ring` is what the pipelines seal with.
    pub voice_mls: Option<crate::e2ee::group::GroupHandle>,
    /// Encrypted text channels: epoch keys per (server, channel), the
    /// in-flight key fetch / publish waiters, and the ordered worker that
    /// opens incoming channel packets. See e2ee/channel_keys.rs.
    pub channel_keys: HashMap<crate::e2ee::channel_keys::KeyId, crate::e2ee::channel_keys::ChannelKeyring>,
    pub pending_channel_keys: HashMap<crate::e2ee::channel_keys::FetchId, Vec<oneshot::Sender<ChannelKeysRes>>>,
    pub pending_channel_keys_publish: HashMap<crate::e2ee::channel_keys::KeyId, oneshot::Sender<ChannelKeysPublishRes>>,
    /// One ordered worker per community (review A4).
    pub channel_crypto_tx: HashMap<String, tokio::sync::mpsc::UnboundedSender<crate::e2ee::channel_keys::ChannelJob>>,
    pub channel_key_loads: HashMap<crate::e2ee::channel_keys::KeyId, Arc<crate::e2ee::channel_keys::LoadSlot>>,
    /// (server_id, thread_id) -> parent_channel_id so threads inside E2EE text
    /// channels inherit their parent channel's epoch keys seamlessly.
    pub thread_parents: HashMap<(String, String), String>,
    /// Direct P2P unlimited file transfers (zero threads/sockets at rest).
    pub p2p_transfers: crate::p2p_transfer::P2pTransferManager,
}

impl Default for AppState {
    fn default() -> Self {
        let (watcher_event_tx, _) = broadcast::channel(64);
        Self {
            central: None,
            communities: HashMap::new(),
            left_communities: HashMap::new(),
            joining_communities: std::collections::HashSet::new(),
            username: None,
            uid: 0,
            token: None,
            credentials: None,
            resume_token: None,
            resume_pending: false,
            save_credentials_on_login: false,
            pending_invite_resolves: HashMap::new(),
            pending_friends_in_community: HashMap::new(),
            voice_engine: None,
            video_engine: None,
            audio_stream_engine: None,
            stream_audio_filter: Default::default(),
            connected_voice_server: None,
            connected_voice_channel: None,
            voice_mic: Default::default(),
            mic_test_stop: None,
            decoder_caps: Vec::new(),
            encoder_caps: Vec::new(),
            stun_servers: Vec::new(),
            presence_watch: Vec::new(),
            call_signaling: false,
            pending_call: None,
            active_call: None,
            watcher_event_tx,
            pending_avatar_update: None,
            pending_avatar_fetches: HashMap::new(),
            pending_thumbnail_fetches: HashMap::new(),
            e2ee: Default::default(),
            pending_key_fetches: HashMap::new(),
            pending_key_publish: None,
            pending_backup_fetch: None,
            pending_rename: None,
            pending_device_list: None,
            pending_device_sign_out: None,
            pending_password_change: None,
            dm_crypto_tx: None,
            voice_mls: None,
            channel_keys: HashMap::new(),
            pending_channel_keys: HashMap::new(),
            pending_channel_keys_publish: HashMap::new(),
            channel_crypto_tx: HashMap::new(),
            channel_key_loads: HashMap::new(),
            thread_parents: HashMap::new(),
            p2p_transfers: Default::default(),
        }
    }
}

static BOOT: OnceLock<BootConfig> = OnceLock::new();
static APP: OnceLock<Arc<Mutex<AppState>>> = OnceLock::new();

/// Called once from `#[napi::module_init]`. Allocates the AppState
/// holder; BootConfig is filled in later by `init(opts, bus)`.
pub fn init() {
    let _ = APP.set(Arc::new(Mutex::new(AppState::default())));
}

pub fn set_boot(cfg: BootConfig) {
    let _ = BOOT.set(cfg);
}

pub fn boot() -> &'static BootConfig {
    BOOT.get().expect("state::set_boot has not been called")
}

/// boot(), or None before init (unit tests).
pub fn boot_opt() -> Option<&'static BootConfig> {
    BOOT.get()
}

pub fn shared() -> Arc<Mutex<AppState>> {
    APP.get()
        .expect("state::init has not been called")
        .clone()
}
