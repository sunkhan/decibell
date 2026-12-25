//! Login / register / logout. The flow:
//!
//!   1. login(args) opens a TLS connection to the central server (if
//!      one isn't already up), sends LoginReq and returns Ok. The actual
//!      `login_succeeded` event fires asynchronously when central's
//!      LoginRes arrives — see net/central.rs::route_packets, which is
//!      also where the typed credentials are saved (only once central
//!      accepts them) or forgotten (when it refuses the password).
//!      auto_login() does the same with the saved sign-in, which never
//!      leaves native.
//!   2. register(args) reuses the central connection and sends a
//!      RegisterReq. Response goes through `register_responded`.
//!   3. logout(args) asks central to forget this device (devices design),
//!      tears down all connections, clears in-memory and on-disk
//!      credentials, and emits `logged_out` (reason "device_kept" when
//!      central couldn't be told: the device stays on the account's list). A device signed out from
//!      elsewhere goes the same way (core `api::auth::signed_out_elsewhere`),
//!      with the reason in the event (`signed_out_elsewhere` below, which
//!      central's router calls).

use crate::api::CoreError;
use crate::config;
use crate::events;
use crate::net::central::CentralClient;
use crate::net::connection::build_packet;
use crate::net::proto::{packet, FetchAvatarReq, RegisterRequest, RenameRequest, UpdateAvatarReq};
use crate::state;
use tokio::sync::oneshot;

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct LoginArgs {
    pub username: String,
    pub password: String,
}

pub async fn login(args: LoginArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let LoginArgs { username, password } = args;
        password_login(username, password, true).await
    })
    .await
}

/// Sign in with the saved credentials, if there are any (the renderer
/// asks at boot when `load_config` reported a `saved_username`). The
/// password stays in native. Ok(false) = nothing saved (or it doesn't
/// open on this machine any more): show the sign-in page.
pub async fn auto_login() -> Result<bool, CoreError> {
    crate::rt::run(async move {
        let saved = config::load().ok().and_then(|c| c.credentials);
        match saved {
            Some(c) => {
                password_login(c.username, c.password, false).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    })
    .await
}

/// Drop an in-flight unauthenticated login connection (e.g. the user clicked
/// "Sign in manually" during a slow auto-login). Leaves saved credentials on
/// disk untouched and is a no-op if the session is already authenticated.
pub async fn cancel_pending_login() -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let old_central = {
            let mut s = state_arc.lock().await;
            if s.token.is_some() {
                return Ok(());
            }
            s.credentials = None;
            s.save_credentials_on_login = false;
            s.resume_token = None;
            s.resume_pending = false;
            s.central.take()
        };
        if let Some(mut old) = old_central {
            old.disconnect();
        }
        Ok(())
    })
    .await
}

/// `save`: the user typed these; persist them once central accepts them.
async fn password_login(username: String, password: String, save: bool) -> Result<(), CoreError> {
    let state_arc = state::shared();

    // Disconnect any existing central client first. Stash credentials
    // for reconnect-time re-authentication.
    let old_central = {
        let mut s = state_arc.lock().await;
        s.credentials = Some((username.clone(), password.clone()));
        s.save_credentials_on_login = save;
        // A new password sign-in hands out its own resume token.
        s.resume_token = None;
        s.resume_pending = false;
        s.central.take()
    };
    if let Some(mut old) = old_central {
        old.disconnect();
    }

    let client = CentralClient::connect(state_arc.clone())
        .await
        .map_err(CoreError::other)?;
    let write_tx = client
        .connection_write_tx()
        .ok_or_else(|| CoreError::other("Central connection closed before sign-in"))?;
    // Not typed: central accepts it only on a device the account has.
    let request = crate::net::central::ThisDevice::read().login(username, password, !save);
    let data = build_packet(packet::Type::LoginReq, packet::Payload::LoginReq(request), None);

    // Store the client BEFORE sending LoginReq so route_packets and tasks spawned
    // on LoginRes (PresenceSubscribe, Activity Presence) always see `s.central`.
    {
        let mut s = state_arc.lock().await;
        s.central = Some(client);
    }

    match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => {
            if let Some(mut old) = state_arc.lock().await.central.take() {
                old.disconnect();
            }
            Err(CoreError::other("Central connection closed while sending login"))
        }
        Err(_) => {
            if let Some(mut old) = state_arc.lock().await.central.take() {
                old.disconnect();
            }
            Err(CoreError::other("Timed out sending login request"))
        }
    }
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct RenameAccountArgs {
    pub new_username: String,
    pub password: String,
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct RenameAccountResult {
    pub username: String,
}

/// Change our username (uid design, stage 5). Central checks the password
/// and the name, and reserves the old name for this account for 14 days.
/// On success the saved credentials follow the new name, the renderer
/// hears `user_renamed {self: true}`, and the fresh token replaces ours and
/// goes to every community session (net/token.rs), which takes the new
/// name in place: no reconnect, so voice and streams carry on (the media
/// plane identifies people by uid).
pub async fn rename_account(args: RenameAccountArgs) -> Result<RenameAccountResult, CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        // A bundle still signed over our old name would read as "no keys" to
        // peers once the name changes: rebind it to the uid first (a no-op
        // when it already is).
        crate::e2ee::session::rebind_if_needed(&state_arc).await;
        let (write_tx, data, rx) = {
            let mut s = state_arc.lock().await;
            let central = s
                .central
                .as_ref()
                .ok_or_else(|| CoreError::other("Not connected to central server"))?;
            let tx = central
                .connection_write_tx()
                .ok_or_else(|| CoreError::other("Central connection lost"))?;
            let (wtx, wrx) = oneshot::channel();
            s.pending_rename = Some(wtx);
            let data = build_packet(
                packet::Type::RenameReq,
                packet::Payload::RenameReq(RenameRequest {
                    new_username: args.new_username.trim().to_string(),
                    password: args.password,
                }),
                s.token.as_deref(),
            );
            (tx, data, wrx)
        };
        match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
            Ok(Ok(())) => {}
            _ => {
                state_arc.lock().await.pending_rename = None;
                return Err(CoreError::other("Couldn't reach the server"));
            }
        }
        let res = match tokio::time::timeout(std::time::Duration::from_secs(10), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => return Err(CoreError::other("Connection closed before the reply")),
            Err(_) => {
                state_arc.lock().await.pending_rename = None;
                return Err(CoreError::other("The server didn't answer"));
            }
        };
        if !res.success {
            return Err(CoreError::refused(res.message));
        }

        let uid = {
            let mut s = state_arc.lock().await;
            s.username = Some(res.username.clone());
            if let Some((_, pass)) = s.credentials.clone() {
                s.credentials = Some((res.username.clone(), pass));
            }
            s.uid
        };
        // Auto-login uses the saved credentials: they follow the new name.
        if let Ok(cfg) = config::load() {
            if let Some(saved) = cfg.credentials {
                let creds = config::Credentials { username: res.username.clone(), password: saved.password };
                let _ = config::save(Some(&creds), &cfg.settings);
            }
        }
        events::emit_user_renamed(events::UserRenamedPayload {
            uid,
            username: res.username.clone(),
            is_self: true,
        });
        // Without a fresh token the communities catch up at the next sign-in.
        crate::net::token::adopt(&state_arc, res.jwt_token).await;
        Ok(RenameAccountResult { username: res.username })
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct RegisterArgs {
    pub username: String,
    pub email: String,
    pub password: String,
}

pub async fn register(args: RegisterArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();

        // If not connected yet, open a central connection on the way in
        // so the register packet has somewhere to land.
        {
            let s = state_arc.lock().await;
            if s.central.is_none() {
                drop(s);
                let client = CentralClient::connect(state_arc.clone())
                    .await
                    .map_err(CoreError::other)?;
                let mut s = state_arc.lock().await;
                s.central = Some(client);
            }
        }

        // Build the packet + clone the write_tx under lock, then drop the
        // lock before awaiting the bounded-channel send. Same pattern as
        // every other AppState-touching network path — never hold the lock
        // across an await that can block on a dead socket.
        let (write_tx, data) = {
            let s = state_arc.lock().await;
            let client = s
                .central
                .as_ref()
                .ok_or_else(|| CoreError::other("Not connected to central server"))?;
            let tx = client
                .connection_write_tx()
                .ok_or_else(|| CoreError::other("Central connection lost"))?;
            let pkt = build_packet(
                packet::Type::RegisterReq,
                packet::Payload::RegisterReq(RegisterRequest {
                    username: args.username,
                    password: args.password,
                    email: args.email,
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

/// Reconnect to central now (the banner's "Review" → "Trust new certificate",
/// A-5): the reconnect loop skips the rest of its back-off, or starts again
/// when a changed certificate had stopped it. Signed in only.
pub async fn retry_central() -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let mut s = state_arc.lock().await;
        if s.token.is_none() {
            return Err(CoreError::other("Not signed in"));
        }
        let central = s
            .central
            .as_mut()
            .ok_or_else(|| CoreError::other("Not connected to central server"))?;
        central.retry_now(state_arc.clone());
        Ok(())
    })
    .await
}

pub async fn logout() -> Result<(), CoreError> {
    crate::rt::run(async move {
        // Central forgets this device first, while the connection is up. When
        // it can't (offline), the device stays on the account's list: the
        // sign-in page says so (`logged_out` with reason "device_kept").
        let forgotten = crate::api::devices::forget_this_device().await;
        crate::api::auth::sign_out_locally((!forgotten).then_some("device_kept")).await;
        Ok(())
    })
    .await
}

// ─── Avatar upload / fetch ───────────────────────────────────────────
// In-band protobuf round-trips against the central server (see docs/
// superpowers/specs/2026-05-12-custom-profile-pictures-design.md §6).
// The central router (net/central.rs route_packets) resolves the
// oneshot Sender we stash on AppState when the matching response
// arrives.

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct UploadAvatarResult {
    pub success: bool,
    pub message: String,
    /// sha256-hex of the uploaded bytes; '' on removal.
    pub version: String,
}

/// Upload or remove the authenticated user's avatar. Empty `jpeg`
/// argument = remove. Returns the server-computed sha256-hex version
/// on success. (The addon passes its JS `Buffer` as is: no copy before the
/// packet is built.)
pub async fn upload_avatar<B>(jpeg: B) -> Result<UploadAvatarResult, CoreError>
where
    B: AsRef<[u8]> + Send + 'static,
{
    crate::rt::run(async move {
        let state_arc = state::shared();

        let (write_tx, data, rx) = {
            let mut s = state_arc.lock().await;
            let central = s.central.as_ref().ok_or_else(|| {
                CoreError::other("Not connected to central server")
            })?;
            let tx = central.connection_write_tx().ok_or_else(|| {
                CoreError::other("Central connection lost")
            })?;
            let token = s.token.clone();
            let pkt = build_packet(
                packet::Type::UpdateAvatarReq,
                packet::Payload::UpdateAvatarReq(UpdateAvatarReq {
                    data: jpeg.as_ref().to_vec(),
                }),
                token.as_deref(),
            );
            let (otx, orx) = oneshot::channel();
            // Single-slot — replace any earlier in-flight upload's
            // waiter (the previous .await will time out).
            s.pending_avatar_update = Some(otx);
            (tx, pkt, orx)
        };

        if tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data))
            .await
            .is_err()
        {
            state_arc.lock().await.pending_avatar_update = None;
            return Err(CoreError::other("Failed to send avatar"));
        }

        match tokio::time::timeout(std::time::Duration::from_secs(5), rx).await {
            Ok(Ok(resp)) => {
                if resp.success {
                    // Central tells an account's watchers about its new picture,
                    // and we don't watch ourselves: announce our own here.
                    let (uid, username) = {
                        let s = state_arc.lock().await;
                        (s.uid, s.username.clone().unwrap_or_default())
                    };
                    events::emit_avatar_changed(uid, username, resp.version.clone());
                }
                Ok(UploadAvatarResult {
                    success: resp.success,
                    message: resp.message,
                    version: resp.version,
                })
            }
            Ok(Err(_)) => Err(CoreError::other(
                "Central connection closed before response",
            )),
            Err(_) => {
                state_arc.lock().await.pending_avatar_update = None;
                Err(CoreError::other("Upload timed out"))
            }
        }
    })
    .await
}

/// The addon's `FetchAvatarResult` carries `data` as a JS Buffer (made from
/// this Vec without a copy); hence no napi derive here.
pub struct FetchAvatarResult {
    pub version: String,
    /// Empty when version == '' (no avatar).
    pub data: Vec<u8>,
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct FetchAvatarArgs {
    /// The account whose avatar to fetch (users by uid).
    pub uid: i64,
}

/// Fetch a specific user's avatar bytes + current version. Empty
/// version + empty data means the user has no avatar (or doesn't
/// exist — same response shape).
pub async fn fetch_avatar(args: FetchAvatarArgs) -> Result<FetchAvatarResult, CoreError> {
    crate::rt::run(async move {
        let FetchAvatarArgs { uid } = args;
        let slot = uid.to_string();
        let state_arc = state::shared();

        let (write_tx, data, rx) = {
            let mut s = state_arc.lock().await;
            let central = s.central.as_ref().ok_or_else(|| {
                CoreError::other("Not connected to central server")
            })?;
            let tx = central.connection_write_tx().ok_or_else(|| {
                CoreError::other("Central connection lost")
            })?;
            let token = s.token.clone();
            let pkt = build_packet(
                packet::Type::FetchAvatarReq,
                packet::Payload::FetchAvatarReq(FetchAvatarReq {
                    username: String::new(),
                    uid,
                }),
                token.as_deref(),
            );
            let (otx, orx) = oneshot::channel();
            // Last-request-wins per account — a previous in-flight
            // fetch for the same user gets its oneshot replaced; the
            // earlier .await times out, no harm.
            s.pending_avatar_fetches.insert(slot.clone(), otx);
            (tx, pkt, orx)
        };

        if tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data))
            .await
            .is_err()
        {
            state_arc.lock().await.pending_avatar_fetches.remove(&slot);
            return Err(CoreError::other("Failed to send fetch request"));
        }

        match tokio::time::timeout(std::time::Duration::from_secs(5), rx).await {
            Ok(Ok(resp)) => Ok(FetchAvatarResult {
                version: resp.version,
                data: resp.data,
            }),
            Ok(Err(_)) => Err(CoreError::other(
                "Central connection closed before response",
            )),
            Err(_) => {
                state_arc
                    .lock()
                    .await
                    .pending_avatar_fetches
                    .remove(&slot);
                Err(CoreError::other("Fetch timed out"))
            }
        }
    })
    .await
}

// ─── Signing out (Log out, and central signing this device out) ───────

/// Central signed this device out: another device did ("signed_out"), or
/// changed the password ("password_changed"). Signs out here as Log out
/// does, saved sign-in and all; the sign-in page says why.
pub(crate) async fn signed_out_elsewhere(reason: &'static str) {
    sign_out_locally(Some(reason)).await;
}

/// Tear the session down on this device: connections, media engines, call,
/// keys in memory, saved credentials; then `logged_out` (with `reason` when
/// it wasn't this device's own Log out).
pub(crate) async fn sign_out_locally(reason: Option<&'static str>) {
    let state_arc = state::shared();

    // Extract clients + media engines and clear state under lock, then
    // disconnect/stop outside. Taking the engines here is what actually
    // stops the mic + screen capture: without it, logging out while in a
    // voice channel or streaming leaves those threads alive and pumping
    // UDP under the old session (privacy leak), and leaves connected_voice_*
    // pointing at a channel we've left.
    crate::presence::reset();
    let (old_central, old_communities, voice, video, audio) = {
        let mut s = state_arc.lock().await;
        let central = s.central.take();
        let communities: Vec<_> = s.communities.drain().map(|(_, c)| c).collect();
        // What this account left is its own: the next account to sign in on this running
        // client must not ignore a MEMBERSHIP_ADDED for one of those communities.
        s.left_communities.clear();
        s.joining_communities.clear();
        // A DM call (punching or connected) dies with the session: stop
        // its punch / watchdog and drop any prepared sockets.
        s.pending_call = None;
        if let Some(ac) = s.active_call.take() {
            ac.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = ac.watchdog {
                h.abort();
            }
        }
        s.p2p_transfers.shutdown_all();
        crate::activity::stop();
        crate::presence::reset();
        crate::media::watched_streams_clear();
        crate::media::clip::recorder().clear_all();
        crate::remote_input::set_udp_transport(None);
        crate::api::annotations::set_p2p_udp_transport(None);
        crate::api::annotations::set_community_transport(None);
        let voice = s.voice_engine.take();
        let video = s.video_engine.take();
        let audio = s.audio_stream_engine.take();
        s.username = None;
        s.uid = 0;
        s.presence_watch.clear();
        s.token = None;
        s.credentials = None;
        s.save_credentials_on_login = false;
        s.resume_token = None;
        s.resume_pending = false;
        s.connected_voice_server = None;
        s.connected_voice_channel = None;
        s.voice_mic = Default::default();
        s.pending_invite_resolves.clear();
        s.pending_friends_in_community.clear();
        s.pending_avatar_fetches.clear();
        s.pending_thumbnail_fetches.clear();
        s.pending_avatar_update = None;
        // E2EE: keys leave memory with the session; the on-disk store
        // stays (it's per account) and reloads on the next login.
        s.voice_mls = None;
        s.channel_keys.clear();
        s.channel_key_loads.clear();
        s.channel_crypto_tx.clear();
        s.pending_channel_keys.clear();
        s.pending_channel_keys_publish.clear();
        s.e2ee.reset();
        s.pending_key_fetches.clear();
        s.pending_key_publish = None;
        s.pending_backup_fetch = None;
        (central, communities, voice, video, audio)
    };

    if let Some(mut central) = old_central {
        central.disconnect();
    }
    for mut client in old_communities {
        client.disconnect();
    }

    // Stop capture/encode engines off the async runtime — their Drop joins
    // native threads, which must not block a Tokio worker or run under the
    // AppState lock.
    if voice.is_some() || video.is_some() || audio.is_some() {
        crate::rt::spawn_blocking(move || {
            drop(voice);
            drop(video);
            drop(audio);
        });
    }

    events::emit_logged_out(reason);
    events::emit_e2ee_status_changed(events::E2eeStatusPayload {
        supported: false,
        status: "unavailable".to_string(),
        key_id: 0,
        fingerprint: String::new(),
    });

    let _ = config::clear_credentials();
}
