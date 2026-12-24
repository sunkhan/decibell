//! Central server client. Owns the TLS connection to the central
//! authentication / discovery / DM / friends server. Dispatches
//! incoming packets to bus events and supports auto-reconnect with
//! exponential backoff.
//!
//! PR3 scope: route_packets handles login, register, server-list. DM,
//! friends, and invite-resolve handlers land in their feature PRs.
//! Send-side helpers (send_private_message, request_friend_list, etc.)
//! are kept verbatim so subsequent PRs can wire them up to commands
//! without touching this file's connection scaffolding.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;

use super::connection::{backoff_duration, build_packet, Connection};
use super::proto::*;
use crate::events;
use crate::state::AppState;

const CENTRAL_HOST: &str = "178.104.131.247";
const CENTRAL_PORT: u16 = 8080;

/// Resumes refused in a row because the account is signed in on as many
/// devices as it may be (`LoginResponse.device_limit`). The reconnect loop
/// starts this far up its backoff, so a device waiting for a free slot asks
/// every 30 s rather than every second.
static DEVICE_LIMIT_STREAK: AtomicU32 = AtomicU32::new(0);
/// That refusal was reported once since the last sign-in.
static DEVICE_LIMIT_NOTIFIED: AtomicBool = AtomicBool::new(false);

/// Where central is. A debug build (`npm run dev`, `napi build` without
/// `--release`) takes `DECIBELL_CENTRAL=host:port` instead, to run against a
/// local central (e.g. the e2e harness's); release builds compile it out,
/// unless built with the `local-central` feature (optimised test and
/// measurement builds against the local stack; never a shipped build).
fn central_addr() -> (String, u16) {
    #[cfg(test)]
    if let Some(addr) = TEST_CENTRAL.lock().unwrap().clone() {
        return addr;
    }
    #[cfg(any(debug_assertions, feature = "local-central"))]
    if let Some((host, port)) = std::env::var("DECIBELL_CENTRAL")
        .ok()
        .and_then(|v| v.rsplit_once(':').and_then(|(h, p)| Some((h.to_string(), p.parse().ok()?))))
    {
        return (host, port);
    }
    (CENTRAL_HOST.to_string(), CENTRAL_PORT)
}

/// Unit tests: where central is (a stand-in of the test's), instead of the environment.
#[cfg(test)]
static TEST_CENTRAL: std::sync::Mutex<Option<(String, u16)>> = std::sync::Mutex::new(None);

/// What every LoginRequest says about this install (docs/superpowers/specs/
/// 2026-10-19-devices-and-password-design.md): its device id, and for the
/// account's device list the operating system's name (never the computer's
/// name), the platform and the app's version. Read before taking AppState:
/// the first read touches the config file.
pub(crate) struct ThisDevice {
    id: String,
    name: String,
    platform: &'static str,
    app_version: String,
}

impl ThisDevice {
    pub(crate) fn read() -> Self {
        ThisDevice {
            id: crate::config::device_id(),
            name: os_name().to_string(),
            platform: match std::env::consts::OS {
                "macos" => "macos",
                "windows" => "windows",
                _ => "linux",
            },
            app_version: crate::state::boot_opt().map(|b| b.app_version.clone()).unwrap_or_default(),
        }
    }

    /// A password sign-in. `automatic`: not typed just now (the saved
    /// sign-in, or the password kept for reconnecting), which central
    /// accepts only on a device the account has.
    pub(crate) fn login(&self, username: String, password: String, automatic: bool) -> LoginRequest {
        LoginRequest {
            username,
            password,
            automatic,
            ..self.resume(String::new())
        }
    }

    pub(crate) fn resume(&self, resume_token: String) -> LoginRequest {
        LoginRequest {
            username: String::new(),
            password: String::new(),
            resume_token,
            device_id: self.id.clone(),
            device_name: self.name.clone(),
            device_platform: self.platform.to_string(),
            app_version: self.app_version.clone(),
            automatic: false,
        }
    }
}

/// "CachyOS Linux", "Windows", "macOS": what the device list calls this
/// install. Linux names its distribution (os-release's PRETTY_NAME).
fn os_name() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| match std::env::consts::OS {
        "windows" => "Windows".to_string(),
        "macos" => "macOS".to_string(),
        _ => std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|text| pretty_name(&text))
            .unwrap_or_else(|| "Linux".to_string()),
    })
}

/// os-release's PRETTY_NAME (else NAME), unquoted, at most 64 characters.
fn pretty_name(os_release: &str) -> Option<String> {
    let field = |key: &str| {
        os_release.lines().find_map(|line| {
            let value = line.strip_prefix(key)?.strip_prefix('=')?.trim();
            let value = value.trim_matches(|c| c == '"' || c == '\'');
            (!value.is_empty()).then(|| value.chars().take(64).collect::<String>())
        })
    };
    field("PRETTY_NAME").or_else(|| field("NAME"))
}

pub struct CentralClient {
    connection: Option<Connection>,
    router_task: Option<JoinHandle<()>>,
    reconnect_task: Option<JoinHandle<()>>,
    ping_task: Option<JoinHandle<()>>,
    /// Token renewal (net/token.rs), for as long as this client lives.
    refresh_task: Option<JoinHandle<()>>,
    /// Wakes the reconnect loop out of its back-off: [`CentralClient::retry_now`].
    retry: Arc<tokio::sync::Notify>,
}

impl CentralClient {
    /// Connect to the central server and start the packet routing loop.
    pub async fn connect(state: Arc<Mutex<AppState>>) -> Result<Self, String> {
        let (host, port) = central_addr();
        let (connection, read_rx) = Connection::connect(&host, port).await?;

        let router_task = crate::rt::spawn(Self::route_packets(read_rx, state.clone()));

        // Keepalive ping every 30s. Without this, a dead TCP connection
        // can go undetected for minutes.
        //
        // We must NOT hold the AppState lock while calling send(),
        // because send() writes to a bounded channel (cap 64). On a
        // silently-dead TCP connection, the write task blocks, the
        // channel fills, send() blocks, and if we held AppState the
        // entire UI deadlocks. Instead, clone the write_tx sender and
        // send directly without the lock.
        let ping_write_tx = connection.clone_write_tx();
        let ping_task = crate::rt::spawn(async move {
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
                let send_result = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    ping_write_tx.send(data),
                )
                .await;
                match send_result {
                    Ok(Ok(())) => {}
                    _ => break,
                }
            }
        });

        Ok(CentralClient {
            connection: Some(connection),
            router_task: Some(router_task),
            reconnect_task: None,
            ping_task: Some(ping_task),
            refresh_task: Some(crate::net::token::spawn_refresh_loop(state.clone())),
            retry: Arc::new(tokio::sync::Notify::new()),
        })
    }

    /// Reconnect now: the running reconnect loop skips the rest of its
    /// back-off, or a stopped one (a changed certificate, A-5) starts again.
    /// Nothing while the connection is up.
    pub fn retry_now(&mut self, state: Arc<Mutex<AppState>>) {
        if self.reconnect_task.as_ref().is_some_and(|t| !t.is_finished()) {
            self.retry.notify_one();
        } else if !self.connection.as_ref().is_some_and(Connection::is_alive) {
            self.start_reconnect(state);
        }
    }

    /// Clone the underlying write channel for direct sends that bypass AppState lock.
    pub fn connection_write_tx(&self) -> Option<mpsc::Sender<Vec<u8>>> {
        self.connection.as_ref().map(|c| c.clone_write_tx())
    }

    /// Send a raw packet over the connection.
    pub async fn send(&self, data: Vec<u8>) -> Result<(), String> {
        match &self.connection {
            Some(conn) => conn.send(data).await,
            None => Err("Not connected to central server".to_string()),
        }
    }

    /// Send a LoginRequest. `automatic`: the saved sign-in, not typed.
    pub async fn login(&self, username: &str, password: &str, automatic: bool) -> Result<(), String> {
        let request = ThisDevice::read().login(username.into(), password.into(), automatic);
        let data = build_packet(packet::Type::LoginReq, packet::Payload::LoginReq(request), None);
        self.send(data).await
    }

    /// Send a ServerListRequest.
    pub async fn request_server_list(&self, token: Option<&str>) -> Result<(), String> {
        let data = build_packet(
            packet::Type::ServerListReq,
            packet::Payload::ServerListReq(ServerListRequest {}),
            token,
        );
        self.send(data).await
    }

    /// Disconnect from the central server. Stops reconnection and keepalive.
    pub fn disconnect(&mut self) {
        if let Some(task) = self.ping_task.take() {
            task.abort();
        }
        if let Some(task) = self.refresh_task.take() {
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

    /// Start reconnection loop. Called when the read loop ends unexpectedly.
    /// A certificate that no longer matches central's pin stops the loop: it
    /// can't change by retrying, so the UI hears it (`connect_failed` with no
    /// next try: the re-trust prompt) instead of a banner that retries for
    /// ever (A-5); [`CentralClient::retry_now`] starts it again.
    pub fn start_reconnect(&mut self, state: Arc<Mutex<AppState>>) {
        let retry = self.retry.clone();
        let task = crate::rt::spawn(async move {
            events::emit_connection_lost("central", None);

            let mut attempt = DEVICE_LIMIT_STREAK.load(Ordering::Relaxed);
            loop {
                let delay = backoff_duration(attempt);
                log::info!(
                    "Central reconnect attempt {} in {:?}",
                    attempt + 1,
                    delay
                );
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = retry.notified() => log::info!("Central: reconnecting now"),
                }

                let (host, port) = central_addr();
                match Connection::connect(&host, port).await {
                    Ok((connection, read_rx)) => {
                        log::info!("Reconnected to central server");

                        // Re-authenticate: with the resume token (no
                        // password check for central), else with the stored
                        // credentials. A refused resume falls back to the
                        // password in the LoginRes handler. Send after
                        // releasing AppState: connection.send() writes to a
                        // bounded channel that can block on a dead socket.
                        // Read before the lock: the first read touches the config file.
                        let device = ThisDevice::read();
                        let login_data = {
                            let mut s = state.lock().await;
                            let request = if let Some(token) = s.resume_token.clone() {
                                s.resume_pending = true;
                                Some(device.resume(token))
                            } else {
                                s.resume_pending = false;
                                s.credentials
                                    .as_ref()
                                    .map(|(user, pass)| device.login(user.clone(), pass.clone(), true))
                            };
                            request.map(|req| {
                                build_packet(packet::Type::LoginReq, packet::Payload::LoginReq(req), None)
                            })
                        };
                        let login_tx = connection.clone_write_tx();

                        let router = crate::rt::spawn(Self::route_packets(read_rx, state.clone()));

                        // Restart keepalive ping task (lock-free, see connect())
                        let ping_write_tx = connection.clone_write_tx();
                        let ping_task = crate::rt::spawn(async move {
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
                                let send_result = tokio::time::timeout(
                                    std::time::Duration::from_secs(5),
                                    ping_write_tx.send(data),
                                )
                                .await;
                                match send_result {
                                    Ok(Ok(())) => {}
                                    _ => break,
                                }
                            }
                        });

                        let mut s = state.lock().await;
                        if let Some(ref mut central) = s.central {
                            if let Some(old_ping) = central.ping_task.take() {
                                old_ping.abort();
                            }
                            central.connection = Some(connection);
                            central.router_task = Some(router);
                            central.reconnect_task = None;
                            central.ping_task = Some(ping_task);
                        }
                        drop(s);

                        // Only now: the LoginRes handler (re-subscribing, or
                        // falling back to the password) writes through the
                        // connection stored above.
                        if let Some(login_data) = login_data {
                            let _ = login_tx.send(login_data).await;
                        }

                        events::emit_connection_restored("central", None);
                        return;
                    }
                    Err(e) => {
                        log::warn!("Central reconnect failed: {}", e);
                        if e.starts_with("CERT_MISMATCH:") {
                            events::emit_connect_failed("central", None, e, None);
                            return;
                        }
                        attempt += 1;
                    }
                }
            }
        });
        self.reconnect_task = Some(task);
    }

    /// Route incoming packets to bus events.
    ///
    /// PR3 surface: login, register, server-list. DM, friends,
    /// invite-resolve handlers land in their feature PRs (each adds a
    /// new arm here and a matching emit_* in events.rs).
    async fn route_packets(mut read_rx: mpsc::Receiver<Packet>, state: Arc<Mutex<AppState>>) {
        while let Some(packet) = read_rx.recv().await {
            match packet.payload {
                Some(packet::Payload::LoginRes(resp)) => {
                    if resp.success {
                        DEVICE_LIMIT_STREAK.store(0, Ordering::Relaxed);
                        DEVICE_LIMIT_NOTIFIED.store(false, Ordering::Relaxed);
                        let mut s = state.lock().await;
                        s.token = Some(resp.jwt_token.clone());
                        // A community reconnect waiting for a fresh token (its own
                        // was refused, or had expired) goes now.
                        crate::net::token::token_changed();
                        // Typed credentials are saved now that central took
                        // them; a resume never saves (nothing was typed).
                        let was_resume = std::mem::take(&mut s.resume_pending);
                        let save_typed = std::mem::take(&mut s.save_credentials_on_login) && !was_resume;
                        if !resp.resume_token.is_empty() {
                            s.resume_token = Some(resp.resume_token.clone());
                        }
                        // The name as central stores it, else the one we typed.
                        let username = if !resp.username.is_empty() {
                            resp.username.clone()
                        } else {
                            s.credentials
                                .as_ref()
                                .map(|(user, _)| user.clone())
                                .unwrap_or_else(|| "unknown".to_string())
                        };
                        // Signed in with a name the account renamed away
                        // from (still reserved for it): the credentials
                        // follow the current name, saved ones included.
                        let mut persist: Option<(crate::config::Credentials, bool)> = None;
                        if let Some((typed, pass)) = s.credentials.clone() {
                            let renamed = !resp.username.is_empty() && typed != resp.username;
                            let current = if renamed { resp.username.clone() } else { typed };
                            if renamed {
                                s.credentials = Some((current.clone(), pass.clone()));
                            }
                            if save_typed || renamed {
                                // (creds, only if a sign-in is saved already)
                                persist = Some((
                                    crate::config::Credentials { username: current, password: pass },
                                    !save_typed,
                                ));
                            }
                        }
                        s.username = Some(username.clone());
                        // Another account signed in on this run without a
                        // sign-out between (nothing in the app does that, but
                        // the auto-rejoin below keeps every community session
                        // it finds): those sessions are the other account's.
                        let other_account: Vec<_> = if s.uid != 0 && s.uid != resp.uid {
                            // What that account left is not this one's to ignore.
                            s.left_communities.clear();
                            s.communities.drain().map(|(_, c)| c).collect()
                        } else {
                            Vec::new()
                        };
                        s.uid = resp.uid;
                        // P2P DM calls: remember what this central offers
                        // before login_succeeded fires, so the renderer's
                        // get_call_config read on that event is race-free.
                        s.stun_servers = resp.stun_servers.clone();
                        s.call_signaling = resp.call_signaling;
                        // E2EE DMs: `e2ee_keys` is deliberately ignored —
                        // a central must not be able to switch encryption
                        // (and the pins) off (review S8). The bootstrap below
                        // (store load / backup lookup) runs off the router so
                        // the E2EE_FETCH_BACKUP_RES it waits for can be routed.
                        s.e2ee.uid_binding = resp.e2ee_uid_binding;
                        // User statuses: Invisible must be known before the
                        // auto-rejoin below connects to any community (each
                        // auth carries it). Auto-away is session-only on
                        // central, so a reconnect re-reports it.
                        let invisible =
                            resp.status == crate::net::proto::PresenceStatus::PresenceInvisible as i32;
                        let hidden = resp.presence_statuses && invisible;
                        crate::presence::set_hidden(hidden);
                        crate::activity::set_hidden(hidden);
                        let central_tx = s.central.as_ref().and_then(|c| c.connection_write_tx());
                        crate::presence::mark_central_disconnected();
                        let mut resend = Vec::new();
                        if resp.presence_statuses && crate::presence::idle() {
                            resend.push(build_packet(
                                packet::Type::SetIdleReq,
                                packet::Payload::SetIdleReq(crate::net::proto::SetIdleRequest {
                                    idle: true,
                                }),
                                Some(&resp.jwt_token),
                            ));
                        }
                        resend.push(build_packet(
                            packet::Type::P2pTransferSettingsReq,
                            packet::Payload::P2pTransferSettingsReq(
                                crate::net::proto::P2pTransferSettingsRequest {},
                            ),
                            Some(&resp.jwt_token),
                        ));
                        let mut replayed_activities = Vec::new();
                        if resp.presence_statuses {
                            let activities = crate::presence::current_activities();
                            if !activities.is_empty() {
                                replayed_activities = activities.clone();
                                resend.push(build_packet(
                                    packet::Type::SetActivityReq,
                                    packet::Payload::SetActivityReq(crate::net::proto::SetActivityRequest {
                                        activity: activities.first().cloned(),
                                        activities,
                                    }),
                                    Some(&resp.jwt_token),
                                ));
                            }
                        }
                        // The renderer's watch set outlives a reconnect;
                        // central starts every login with an empty one.
                        if !s.presence_watch.is_empty() {
                            resend.push(build_packet(
                                packet::Type::PresenceSubscribe,
                                packet::Payload::PresenceSubscribe(crate::net::proto::PresenceSubscribe {
                                    uids: s.presence_watch.clone(),
                                }),
                                Some(&resp.jwt_token),
                            ));
                        }
                        drop(s);
                        for mut client in other_account {
                            client.disconnect();
                        }
                        if let Some((creds, only_if_saved)) = persist {
                            persist_credentials(creds, only_if_saved).await;
                        }
                        if let (Some(tx), false) = (central_tx, resend.is_empty()) {
                            crate::rt::spawn(async move {
                                let mut all_ok = true;
                                for pkt in resend {
                                    if tx.send(pkt).await.is_err() {
                                        all_ok = false;
                                        break;
                                    }
                                }
                                if all_ok && !replayed_activities.is_empty() {
                                    crate::presence::mark_activities_sent(replayed_activities);
                                }
                            });
                        }
                        let own_activities = crate::presence::activities_from_proto(resp.activity, resp.activities);
                        events::emit_own_presence(events::OwnPresencePayload {
                            supported: resp.presence_statuses,
                            status: crate::presence::status_name(resp.status).to_string(),
                            status_text: resp.status_text.clone(),
                            status_emoji: resp.status_emoji.clone(),
                            status_clear_in: resp.status_clear_in.max(0) as f64,
                            dm_friends_only: resp.dm_friends_only,
                            // A device signing in is active, so the account isn't idle.
                            account_idle: false,
                            activity: own_activities.first().cloned(),
                            activities: own_activities,
                        });
                        events::emit_login_succeeded(username, resp.uid, resp.renames, resp.devices);
                        if resp.presence_statuses {
                            crate::activity::start_signed_in();
                        }
                        crate::rt::spawn(crate::e2ee::session::bootstrap(state.clone()));

                        // Auto-rejoin: ship memberships to the renderer
                        // for placeholder tile rendering, then connect to
                        // each the device has no session with. Each
                        // connection surfaces its own community_auth_responded
                        // event through the existing path; the UI collapses
                        // placeholders to connected tiles there.
                        // Pin each community to the fingerprint central
                        // reports before we connect to it (Theme A).
                        for m in &resp.memberships {
                            crate::net::pins::set_expected(&m.host_ip, m.port as u16, &m.cert_fingerprint);
                            crate::net::directory::record(m.id.into(), &m.host_ip, m.port.into());
                        }
                        let memberships: Vec<events::ServerInfo> = resp
                            .memberships
                            .into_iter()
                            .map(|s| events::ServerInfo {
                                id: s.id,
                                name: s.name,
                                description: s.description,
                                host_ip: s.host_ip,
                                port: s.port,
                                member_count: s.member_count,
                                picture_version: s.picture_version,
                            })
                            .collect();
                        events::emit_memberships_received(memberships.clone());

                        // Every sign-in comes here, the silent resume after a
                        // dropped link included (A-20): a community this
                        // device has a session with keeps it (voice, streams
                        // and all) and gets the fresh token in place, as the
                        // renewal delivers one (SESSION_TOKEN_UPDATE; the
                        // media plane keeps the key of the token the session
                        // authenticated with). Only communities with no client
                        // are connected. A community central no longer lists
                        // is left alone: an older central lists none, and a
                        // membership that is gone is the community's to end
                        // (it closes the session; the reconnect it answers
                        // with `not_member` / `banned` reads as a revoked
                        // membership, and nothing else does: audit 2, V-1).
                        let fresh = resp.jwt_token.clone();
                        let state_for_rejoin = state.clone();
                        crate::rt::spawn(async move {
                            crate::net::token::adopt(&state_for_rejoin, fresh).await;
                            for info in memberships {
                                crate::api::servers::rejoin_membership_in(
                                    &state_for_rejoin,
                                    info.id.to_string(),
                                    info.host_ip,
                                    info.port as u16,
                                )
                                .await;
                            }
                        });
                    } else {
                        // A refused resume (expired, or central restarted
                        // with a new key) falls back to the password,
                        // silently; only a refused password sign-in is a
                        // failure to report. A resume refused because the
                        // account is signed in on as many devices as it may
                        // be would be refused by password too: this
                        // connection goes, and the reconnect loop asks again
                        // later (a slot frees when another device leaves).
                        // This device was signed out (from another device, or
                        // by a password change) while it was away: so it is
                        // here, saved sign-in and all, with the sign-in page
                        // saying why.
                        if resp.signed_out {
                            log::info!("[auth] central says this device was signed out");
                            crate::rt::spawn(crate::api::auth::signed_out_elsewhere("signed_out"));
                            continue;
                        }
                        let mut refused = None;
                        let mut retry_later = false;
                        let fallback = {
                            let mut s = state.lock().await;
                            if s.resume_pending && resp.device_limit {
                                s.resume_pending = false;
                                retry_later = true;
                                None
                            } else if std::mem::take(&mut s.resume_pending) {
                                s.resume_token = None;
                                let tx = s.central.as_ref().and_then(|c| c.connection_write_tx());
                                s.credentials.clone().zip(tx)
                            } else {
                                s.save_credentials_on_login = false;
                                // Wrong password / no such account: these
                                // credentials will never work again. Drop
                                // them (no retry on every reconnect) and the
                                // saved copy if it's this pair (no failed
                                // sign-in on every launch). Rate limits and
                                // network trouble keep them.
                                if is_definitive_refusal(&resp.message) {
                                    refused = s.credentials.take();
                                }
                                None
                            }
                        };
                        if let Some((user, pass)) = refused {
                            forget_saved_credentials(user, pass).await;
                        }
                        if retry_later {
                            let streak = DEVICE_LIMIT_STREAK.load(Ordering::Relaxed);
                            DEVICE_LIMIT_STREAK.store((streak + 1).min(5), Ordering::Relaxed);
                            if !DEVICE_LIMIT_NOTIFIED.swap(true, Ordering::Relaxed) {
                                events::emit_login_failed(resp.message);
                            }
                            // Ends this read loop, which starts the reconnect.
                            let conn = state.lock().await.central.as_mut().and_then(|c| c.connection.take());
                            if let Some(conn) = conn {
                                conn.shutdown();
                            }
                            continue;
                        }
                        match fallback {
                            Some(((user, pass), tx)) => {
                                let data = build_packet(
                                    packet::Type::LoginReq,
                                    packet::Payload::LoginReq(ThisDevice::read().login(user, pass, true)),
                                    None,
                                );
                                crate::rt::spawn(async move {
                                    let _ = tx.send(data).await;
                                });
                            }
                            None => events::emit_login_failed(resp.message),
                        }
                    }
                }
                Some(packet::Payload::RegisterRes(resp)) => {
                    events::emit_register_responded(resp.success, resp.message);
                }
                Some(packet::Payload::ServerListRes(resp)) => {
                    for srv in &resp.servers {
                        crate::net::pins::set_expected(&srv.host_ip, srv.port as u16, &srv.cert_fingerprint);
                        crate::net::directory::record(srv.id.into(), &srv.host_ip, srv.port.into());
                    }
                    let servers: Vec<events::ServerInfo> = resp
                        .servers
                        .into_iter()
                        .map(|s| events::ServerInfo {
                            id: s.id,
                            name: s.name,
                            description: s.description,
                            host_ip: s.host_ip,
                            port: s.port,
                            member_count: s.member_count,
                            picture_version: s.picture_version,
                        })
                        .collect();
                    events::emit_server_list_received(servers);
                }
                // DM packets go through the ordered E2EE worker (which
                // opens envelopes, fetching peer keys as needed) and are
                // emitted from there — see e2ee/session.rs. The router
                // itself never awaits a key lookup: the reply would have
                // to come through this very loop.
                Some(packet::Payload::DirectMsg(msg)) => {
                    crate::e2ee::session::enqueue(&state, crate::e2ee::session::DmJob::Direct(msg))
                        .await;
                }
                Some(packet::Payload::PresenceUpdate(update)) => {
                    // Newly watched: a key change missed while not watching
                    // them is caught by forgetting their cached bundle.
                    {
                        let mut s = state.lock().await;
                        for uid in &update.covered_uids {
                            s.e2ee.fresh.remove(uid);
                            s.e2ee.current_ids.remove(uid);
                        }
                    }
                    let covered = update.covered_uids;
                    let users: Vec<events::UserPresencePayload> = update
                        .users
                        .into_iter()
                        .map(|u| {
                            let activities = crate::presence::activities_from_proto(u.activity, u.activities);
                            events::UserPresencePayload {
                                username: u.username,
                                uid: u.uid,
                                avatar_version: u.avatar_version,
                                status: crate::presence::status_name(u.status).to_string(),
                                status_text: u.status_text,
                                status_emoji: u.status_emoji,
                                activity: activities.first().cloned(),
                                activities,
                            }
                        })
                        .collect();
                    let avatars = update
                        .avatars
                        .into_iter()
                        .map(|a| events::AvatarVersionPayload { uid: a.uid, version: a.version })
                        .collect();
                    events::emit_user_list_updated(users, covered, avatars);
                }
                Some(packet::Payload::PresenceDelta(delta)) => {
                    let user = delta.user.unwrap_or_default();
                    let activities = crate::presence::activities_from_proto(user.activity, user.activities);
                    events::emit_presence_delta(events::PresenceDeltaPayload {
                        username: user.username,
                        uid: user.uid,
                        online: delta.online,
                        status: crate::presence::status_name(user.status).to_string(),
                        avatar_version: user.avatar_version,
                        status_text: user.status_text,
                        status_emoji: user.status_emoji,
                        activity: activities.first().cloned(),
                        activities,
                    });
                }
                Some(packet::Payload::FriendListRes(resp)) => {
                    let mut accepted_uids = std::collections::HashSet::new();
                    let friends: Vec<events::FriendInfoPayload> = resp
                        .friends
                        .into_iter()
                        .map(|f| {
                            let status = match friend_info::Status::try_from(f.status) {
                                Ok(friend_info::Status::Online) => {
                                    accepted_uids.insert(f.uid);
                                    "online"
                                }
                                Ok(friend_info::Status::Offline) => {
                                    accepted_uids.insert(f.uid);
                                    "offline"
                                }
                                Ok(friend_info::Status::PendingIncoming) => "pending_incoming",
                                Ok(friend_info::Status::PendingOutgoing) => "pending_outgoing",
                                Ok(friend_info::Status::Blocked) => "blocked",
                                Err(_) => "unknown",
                            };
                            events::FriendInfoPayload {
                                username: f.username,
                                uid: f.uid,
                                status: status.to_string(),
                                avatar_version: f.avatar_version,
                            }
                        })
                        .collect();
                    crate::remote_input::set_accepted_friends(accepted_uids);
                    events::emit_friend_list_received(friends);
                }
                Some(packet::Payload::FriendActionRes(resp)) => {
                    events::emit_friend_action_responded(resp.success, resp.message);
                }
                Some(packet::Payload::InviteResolveRes(resp)) => {
                    if resp.success {
                        crate::net::pins::set_expected(&resp.host, resp.port as u16, &resp.cert_fingerprint);
                        crate::net::directory::record(resp.server_id, &resp.host, resp.port.into());
                    }
                    // Fulfil the `resolve_invite_code` waiter keyed by
                    // the echoed code. Orphan responses (caller already
                    // timed out) are dropped silently.
                    let waiter = {
                        let mut s = state.lock().await;
                        s.pending_invite_resolves.remove(&resp.code)
                    };
                    if let Some(tx) = waiter {
                        let _ = tx.send(resp);
                    } else {
                        log::debug!("Orphan InviteResolveRes for code {}", resp.code);
                    }
                }
                Some(packet::Payload::FriendsInCommunityRes(resp)) => {
                    let waiter = state.lock().await.pending_friends_in_community.remove(&resp.server_id);
                    if let Some(tx) = waiter {
                        let _ = tx.send(resp);
                    }
                }
                Some(packet::Payload::UpdateAvatarRes(resp)) => {
                    // Fulfil the upload_avatar waiter. Single-slot
                    // (only one upload in flight per session).
                    let waiter = {
                        let mut s = state.lock().await;
                        s.pending_avatar_update.take()
                    };
                    if let Some(tx) = waiter {
                        let _ = tx.send(resp);
                    } else {
                        log::debug!("Orphan UpdateAvatarRes");
                    }
                }
                Some(packet::Payload::FetchAvatarRes(resp)) => {
                    // Fulfil the fetch_avatar waiter keyed by the
                    // echoed uid.
                    let waiter = {
                        let mut s = state.lock().await;
                        s.pending_avatar_fetches.remove(&resp.uid.to_string())
                    };
                    if let Some(tx) = waiter {
                        let _ = tx.send(resp);
                    } else {
                        log::debug!(
                            "Orphan FetchAvatarRes for {}",
                            resp.username
                        );
                    }
                }
                Some(packet::Payload::AvatarChanged(resp)) => {
                    // Server-pushed cache-invalidation notice. Forwarded
                    // to the renderer; avatarStore's listener invalidates
                    // and refetches lazily on next display.
                    events::emit_avatar_changed(resp.uid, resp.username, resp.version);
                }
                Some(packet::Payload::DmConversationsRes(res)) => {
                    crate::e2ee::session::enqueue(
                        &state,
                        crate::e2ee::session::DmJob::Conversations(res),
                    )
                    .await;
                }
                Some(packet::Payload::DmHistoryRes(res)) => {
                    crate::e2ee::session::enqueue(&state, crate::e2ee::session::DmJob::History(res))
                        .await;
                }
                Some(packet::Payload::DmDeleteRes(resp)) => {
                    events::emit_dm_message_delete_responded(
                        events::DmMessageDeleteRespondedPayload {
                            success: resp.success,
                            message: resp.message,
                            peer: resp.peer,
                            peer_uid: resp.peer_uid,
                            message_id: resp.message_id,
                        },
                    );
                }
                // Through the DM worker too, so a delete (or a read on
                // another device) never overtakes the message it is about
                // while that one waits for a key fetch.
                Some(packet::Payload::DmMessageDeleted(b)) => {
                    crate::e2ee::session::enqueue(&state, crate::e2ee::session::DmJob::Deleted(b)).await;
                }
                Some(packet::Payload::DmReadSync(sync)) => {
                    crate::e2ee::session::enqueue(&state, crate::e2ee::session::DmJob::ReadSync(sync)).await;
                }
                // Multi-device (docs/superpowers/specs/2026-10-18-multi-
                // device-design.md): the account's own state changed on one
                // of its devices (or the sweep cleared its message).
                Some(packet::Payload::OwnPresence(own)) => {
                    // Invisible is the account's: this device's communities
                    // follow it too.
                    let invisible = own.status == crate::net::proto::PresenceStatus::PresenceInvisible as i32;
                    crate::rt::spawn(crate::api::presence::apply_hidden(invisible));
                    events::emit_own_presence(own_presence_payload(&own));
                }
                Some(packet::Payload::MembershipAdded(added)) => {
                    if let Some(info) = added.server {
                        crate::net::pins::set_expected(&info.host_ip, info.port as u16, &info.cert_fingerprint);
                        crate::net::directory::record(info.id.into(), &info.host_ip, info.port.into());
                        let uid = state.lock().await.uid;
                        crate::rt::spawn(join_added_membership(state.clone(), uid, info));
                    }
                }
                Some(packet::Payload::MembershipRemoved(removed)) => {
                    if let Some(info) = removed.server {
                        drop_removed_membership(&state, info).await;
                    }
                }
                Some(packet::Payload::SessionClosed(closed)) => {
                    let signed_out = closed.reason == session_closed::Reason::SignedOut as i32;
                    let password_changed = closed.reason == session_closed::Reason::PasswordChanged as i32;
                    if signed_out || password_changed {
                        // Another device signed this one out, or changed the
                        // password: sign out here, saved sign-in and all,
                        // rather than reconnecting.
                        log::info!("[auth] central signed this device out");
                        let reason = if password_changed { "password_changed" } else { "signed_out" };
                        crate::rt::spawn(crate::api::auth::signed_out_elsewhere(reason));
                    } else {
                        // Another connection signed in with our device id while
                        // we are connected: this install was copied. Become a
                        // device of our own before the reconnect that follows
                        // (central closes this connection) signs in.
                        let id = crate::rt::spawn_blocking(crate::config::renew_device_id).await;
                        log::warn!(
                            "[auth] another copy of this install signed in with our device id; now {}",
                            id.unwrap_or_default()
                        );
                    }
                }
                Some(packet::Payload::DmEditRes(resp)) => {
                    events::emit_dm_message_edit_responded(
                        events::DmMessageEditRespondedPayload {
                            success: resp.success,
                            message: resp.message,
                            peer: resp.peer,
                            peer_uid: resp.peer_uid,
                            message_id: resp.message_id,
                        },
                    );
                }
                Some(packet::Payload::DmMessageEdited(b)) => {
                    crate::e2ee::session::enqueue(&state, crate::e2ee::session::DmJob::Edited(b))
                        .await;
                }
                Some(packet::Payload::DmReactionToggleRes(resp)) => {
                    events::emit_dm_reaction_action_responded(
                        events::DmReactionActionRespondedPayload {
                            peer_uid: resp.peer_uid,
                            message_id: resp.message_id,
                            emoji: resp.emoji,
                            success: resp.success,
                            message: resp.message,
                        },
                    );
                }
                Some(packet::Payload::DmReactionUpdated(d)) => {
                    events::emit_dm_reaction_updated(events::DmReactionUpdatedPayload {
                        user_a_uid: d.user_a_uid,
                        user_b_uid: d.user_b_uid,
                        message_id: d.message_id,
                        op: events::ReactionDeltaOp::from_proto(d.op),
                        emoji: d.emoji,
                        actor_uid: d.actor_uid,
                        new_count: d.new_count,
                        sample_uids: d.sample_uids,
                    });
                }
                // E2EE key traffic: resolve the waiters registered by
                // e2ee/session.rs; a key-change broadcast drops the
                // cached "current" bundle for that user.
                Some(packet::Payload::E2eeFetchKeysRes(res)) => {
                    crate::e2ee::session::on_fetch_keys_res(&state, res).await;
                }
                Some(packet::Payload::E2eePublishKeysRes(res)) => {
                    crate::e2ee::session::on_publish_res(&state, res).await;
                }
                Some(packet::Payload::E2eeFetchBackupRes(res)) => {
                    crate::e2ee::session::on_fetch_backup_res(&state, res).await;
                }
                Some(packet::Payload::TokenRefreshRes(res)) => {
                    if res.success {
                        crate::net::token::adopt(&state, res.jwt_token).await;
                    }
                }
                Some(packet::Payload::RenameRes(res)) => {
                    if let Some(w) = state.lock().await.pending_rename.take() {
                        let _ = w.send(res);
                    }
                }
                // Devices and passwords (devices design): answers for the
                // commands waiting on them, and a change in the account's
                // device list (with the "new sign-in" notice).
                Some(packet::Payload::DeviceListRes(res)) => {
                    if let Some(w) = state.lock().await.pending_device_list.take() {
                        let _ = w.send(res);
                    }
                }
                Some(packet::Payload::DeviceSignOutRes(res)) => {
                    if let Some(w) = state.lock().await.pending_device_sign_out.take() {
                        let _ = w.send(res);
                    }
                }
                Some(packet::Payload::PasswordChangeRes(res)) => {
                    if let Some(w) = state.lock().await.pending_password_change.take() {
                        let _ = w.send(res);
                    }
                }
                Some(packet::Payload::DevicesChanged(changed)) => {
                    events::emit_devices_changed(changed.new_device.map(events::DevicePayload::from));
                }
                // Someone else changed their name, or another device of ours
                // changed ours (a rename on this device is announced by
                // `rename_account` once its reply lands; central doesn't echo
                // it here).
                Some(packet::Payload::UserRenamed(b)) => {
                    let (me, own) = {
                        let mut s = state.lock().await;
                        // Re-fetch their bundle on next use: a name-bound
                        // (v1) one stops counting once the name moves on.
                        s.e2ee.fresh.remove(&b.uid);
                        s.e2ee.current_ids.remove(&b.uid);
                        let own = (b.uid > 0 && b.uid == s.uid && s.username.as_deref() != Some(b.username.as_str()))
                            .then(|| {
                                s.username = Some(b.username.clone());
                                let creds = s.credentials.as_mut().map(|(user, pass)| {
                                    *user = b.username.clone();
                                    crate::config::Credentials { username: user.clone(), password: pass.clone() }
                                });
                                // A fresh token names us anew: it goes to our
                                // communities (net/token.rs adopts the reply).
                                let refresh = s.token.as_deref().and_then(|token| {
                                    let tx = s.central.as_ref()?.connection_write_tx()?;
                                    Some((
                                        tx,
                                        build_packet(
                                            packet::Type::TokenRefreshReq,
                                            packet::Payload::TokenRefreshReq(TokenRefreshRequest {}),
                                            Some(token),
                                        ),
                                    ))
                                });
                                (creds, refresh)
                            });
                        (s.uid, own)
                    };
                    if let Some((creds, refresh)) = own {
                        // Auto-login uses the saved credentials: they follow
                        // the new name (only if a sign-in is saved).
                        if let Some(creds) = creds {
                            persist_credentials(creds, true).await;
                        }
                        events::emit_user_renamed(events::UserRenamedPayload {
                            uid: b.uid,
                            username: b.username,
                            is_self: true,
                        });
                        if let Some((tx, data)) = refresh {
                            crate::rt::spawn(async move {
                                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(data)).await;
                            });
                        }
                    } else if b.uid > 0 && b.uid != me {
                        events::emit_user_renamed(events::UserRenamedPayload {
                            uid: b.uid,
                            username: b.username,
                            is_self: false,
                        });
                    }
                }
                Some(packet::Payload::E2eeKeysChanged(b)) => {
                    crate::e2ee::session::on_keys_changed(&state, b.uid, b.key_id).await;
                }
                Some(packet::Payload::FetchServerPictureRes(resp)) => {
                    events::emit_server_picture_received(
                        events::ServerPictureReceivedPayload {
                            server_id: resp.server_id,
                            version: resp.version,
                            data: events::bytes_to_data_url(&resp.data),
                        },
                    );
                }
                Some(packet::Payload::CallSignal(sig)) => {
                    use base64::Engine as _;
                    let kind = call_signal::Kind::try_from(sig.kind)
                        .map(|k| k.as_str_name().to_string())
                        .unwrap_or_else(|_| format!("UNKNOWN_{}", sig.kind));
                    let candidates = sig
                        .candidates
                        .iter()
                        .map(|c| events::CallCandidatePayload {
                            socket: call_candidate::Socket::try_from(c.socket)
                                .map(|v| v.as_str_name().to_string())
                                .unwrap_or_else(|_| "VOICE".to_string()),
                            kind: call_candidate::Kind::try_from(c.kind)
                                .map(|v| v.as_str_name().to_string())
                                .unwrap_or_else(|_| "HOST".to_string()),
                            ip: c.ip.clone(),
                            port: c.port,
                        })
                        .collect();
                    let pub_key = if sig.pub_key.is_empty() {
                        None
                    } else {
                        Some(base64::engine::general_purpose::STANDARD.encode(&sig.pub_key))
                    };
                    let pub_key_sig = if sig.pub_key_sig.is_empty() {
                        None
                    } else {
                        Some(base64::engine::general_purpose::STANDARD.encode(&sig.pub_key_sig))
                    };
                    if sig.kind == call_signal::Kind::Takeover as i32 {
                        if let Some(t) = sig.takeover.as_ref() {
                            if let Some(mut inbound) = crate::api::takeover::from_proto(t) {
                                // Central stamps sig.from_uid; enforce it on the inner takeover signal too.
                                if sig.from_uid > 0 {
                                    inbound.from_uid = sig.from_uid;
                                }
                                crate::remote_input::on_inbound_signal(inbound);
                            }
                        }
                        continue;
                    }
                    if sig.kind == call_signal::Kind::PluginData as i32 {
                        if let Some(pd) = sig.plugin_data {
                            crate::api::plugin_sideband::handle_inbound_call(
                                &state,
                                &sig.call_id,
                                sig.from_uid,
                                pd,
                            )
                            .await;
                        }
                        continue;
                    }
                    if sig.kind == call_signal::Kind::Annotation as i32 {
                        if let Some(ann) = sig.annotation {
                            crate::api::annotations::handle_inbound_call(
                                &state,
                                &sig.call_id,
                                sig.from_uid,
                                ann,
                            )
                            .await;
                        }
                        continue;
                    }
                    let stream = sig.stream.as_ref().map(|m| events::CallStreamMetaPayload {
                        codec: m.codec,
                        width: m.width,
                        height: m.height,
                        fps: m.fps,
                        has_audio: m.has_audio,
                        takeover_enabled: m.takeover_enabled,
                        takeover_friends_only: m.takeover_friends_only,
                        annotations_enabled: m.annotations_enabled,
                        annotations_friends_only: m.annotations_friends_only,
                    });
                    events::emit_call_signal(events::CallSignalPayload {
                        kind,
                        call_id: sig.call_id,
                        from: sig.from,
                        from_uid: sig.from_uid,
                        to: sig.to,
                        pub_key,
                        candidates,
                        stream,
                        timestamp: sig.timestamp,
                        pub_key_sig,
                        key_id: sig.key_id,
                    });
                }
                Some(packet::Payload::P2pTransferSignal(sig)) => {
                    crate::p2p_transfer::handle_central_signal(sig);
                }
                Some(packet::Payload::P2pTransferSettingsRes(res)) => {
                    let payload = crate::p2p_transfer::P2pTransferSettingsPayload {
                        enabled: res.enabled,
                        policy: crate::p2p_transfer::P2pTransferPolicy::from_proto(res.policy),
                        whitelist: res
                            .whitelist
                            .into_iter()
                            .map(|w| crate::p2p_transfer::P2pWhitelistEntry {
                                uid: w.uid,
                                username: w.username,
                            })
                            .collect(),
                        error: None,
                    };
                    crate::state::shared().lock().await.p2p_transfers.privacy_enabled = payload.enabled;
                    events::emit_p2p_transfer_settings_updated(payload);
                }
                Some(packet::Payload::P2pTransferSettingsUpdated(u)) => {
                    let payload = crate::p2p_transfer::P2pTransferSettingsPayload {
                        enabled: u.enabled,
                        policy: crate::p2p_transfer::P2pTransferPolicy::from_proto(u.policy),
                        whitelist: u
                            .whitelist
                            .into_iter()
                            .map(|w| crate::p2p_transfer::P2pWhitelistEntry {
                                uid: w.uid,
                                username: w.username,
                            })
                            .collect(),
                        error: (!u.success && !u.error.is_empty()).then_some(u.error),
                    };
                    crate::state::shared().lock().await.p2p_transfers.privacy_enabled = payload.enabled;
                    events::emit_p2p_transfer_settings_updated(payload);
                }
                Some(packet::Payload::ServerPictureChanged(b)) => {
                    events::emit_server_picture_changed(
                        events::ServerPictureChangedPayload {
                            server_id: b.server_id,
                            version: b.version,
                        },
                    );
                }
                Some(packet::Payload::DmTypingEvent(e)) => {
                    events::emit_dm_typing_received(events::DmTypingReceivedPayload {
                        uid: e.peer_uid,
                        username: e.username,
                    });
                }
                Some(packet::Payload::NotificationSettingsRes(resp)) => {
                    let settings = resp
                        .settings
                        .into_iter()
                        .map(notification_setting_payload)
                        .collect();
                    events::emit_notification_settings_received(
                        events::NotificationSettingsReceivedPayload { settings },
                    );
                }
                Some(packet::Payload::NotificationSettingsSetRes(resp)) => {
                    events::emit_notification_setting_updated(
                        events::NotificationSettingUpdatedPayload {
                            success: resp.success,
                            message: resp.message,
                            setting: resp.setting.map(notification_setting_payload),
                        },
                    );
                }
                Some(packet::Payload::NotificationSettingsSync(sync)) => {
                    if let Some(setting) = sync.setting {
                        events::emit_notification_setting_synced(
                            notification_setting_payload(setting),
                        );
                    }
                }
                _ => {
                    log::debug!("Unhandled central packet type: {}", packet.r#type);
                }
            }
        }

        // Read loop ended — connection lost, start reconnect
        log::warn!("Central server read loop ended, starting reconnect");
        crate::presence::mark_central_disconnected();
        let mut s = state.lock().await;
        // Fail in-flight request/response pairs immediately: dropping
        // the oneshot senders wakes every waiter with RecvError right
        // now, instead of each caller burning its full timeout — and
        // keeps the maps from accumulating stranded entries across
        // connection bounces.
        s.pending_invite_resolves.clear();
        s.pending_avatar_fetches.clear();
        s.pending_avatar_update = None;
        if let Some(ref mut central) = s.central {
            central.start_reconnect(state.clone());
        }
    }
}

/// OWN_PRESENCE as the renderer's `own_presence` event (the same one a
/// sign-in emits).
fn notification_setting_payload(
    s: crate::net::proto::NotificationSetting,
) -> events::NotificationSettingPayload {
    events::NotificationSettingPayload {
        scope: s.scope,
        server_id: s.server_id,
        target_id: s.target_id,
        level: s.level,
        muted_until: s.muted_until,
        suppress_everyone: s.suppress_everyone,
        suppress_roles: s.suppress_roles,
    }
}

fn own_presence_payload(own: &crate::net::proto::OwnPresence) -> events::OwnPresencePayload {
    let activities = crate::presence::activities_from_proto(own.activity.clone(), own.activities.clone());
    events::OwnPresencePayload {
        supported: true,
        status: crate::presence::status_name(own.status).to_string(),
        status_text: own.status_text.clone(),
        status_emoji: own.status_emoji.clone(),
        status_clear_in: own.status_clear_in.max(0) as f64,
        dm_friends_only: own.dm_friends_only,
        account_idle: own.idle,
        activity: activities.first().cloned(),
        activities,
    }
}

/// Whether a community central just told us we joined (MEMBERSHIP_ADDED) is
/// one this device has a connection to already: by central's id, or by
/// address (an invite join opens under "host:port" until the community
/// reports its id).
fn connected_to<'a>(
    mut existing: impl Iterator<Item = (&'a str, &'a str, u16)>,
    info: &crate::net::proto::CommunityServerInfo,
) -> bool {
    let id = info.id.to_string();
    existing.any(|(server_id, host, port)| {
        server_id == id || (port == info.port as u16 && host.eq_ignore_ascii_case(&info.host_ip))
    })
}

/// How long after this device left a community a MEMBERSHIP_ADDED for it counts as the echo of
/// the earlier join (the community reports a join to central on its own connection, and central
/// then tells every device of the account: seconds at most, a minute to be safe).
const STALE_ADDED_AFTER_LEAVING: std::time::Duration = std::time::Duration::from_secs(60);

fn stale_after_leaving(left: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    left.is_some_and(|left| now.saturating_duration_since(left) < STALE_ADDED_AFTER_LEAVING)
}

/// Another device of this account joined a community (MEMBERSHIP_ADDED):
/// show its tile and connect, as auto-rejoin does at sign-in. The device that
/// joined hears it too and is connected already, perhaps still under its
/// "host:port" id: hence the grace before looking.
async fn join_added_membership(
    state: Arc<Mutex<AppState>>,
    uid: i64,
    info: crate::net::proto::CommunityServerInfo,
) {
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    {
        let s = state.lock().await;
        // Signed out (or in as someone else) meanwhile.
        if s.token.is_none() || s.uid != uid {
            return;
        }
        let existing = s.communities.values().map(|c| (c.server_id.as_str(), c.host.as_str(), c.port));
        if connected_to(existing, &info) {
            return;
        }
        // The account left this community (or was removed) a moment ago: this push is the echo
        // of the join before that, perhaps delivered late. Connecting on it would make a public
        // community add the account again, so a leave within seconds of a join did not stick.
        let left = s.left_communities.get(&(info.host_ip.to_ascii_lowercase(), info.port as u16)).copied();
        if stale_after_leaving(left, std::time::Instant::now()) {
            log::info!("[membership] ignoring a MEMBERSHIP_ADDED for a community this device just left");
            return;
        }
    }
    let server_id = info.id.to_string();
    let (host, port) = (info.host_ip.clone(), info.port as u16);
    events::emit_membership_added(events::ServerInfo {
        id: info.id,
        name: info.name,
        description: info.description,
        host_ip: info.host_ip,
        port: info.port,
        member_count: info.member_count,
        picture_version: info.picture_version,
    });
    crate::api::servers::rejoin_membership_in(&state, server_id, host, port).await;
}

/// Central told us one of this account's memberships ended (MEMBERSHIP_REMOVED, a19):
/// remember the address so a stale MEMBERSHIP_ADDED won't reconnect (K1), and stop or
/// quietly leave any core-opened client for that community (K2).
pub(crate) async fn drop_removed_membership(
    state: &Arc<Mutex<AppState>>,
    info: crate::net::proto::CommunityServerInfo,
) {
    use crate::net::community::Removal;

    let id_str = info.id.to_string();
    let (emit_id, removed_client, leave_tx) = {
        let mut s = state.lock().await;
        let found = crate::api::servers::client_for(
            &s.communities,
            &id_str,
            &info.host_ip,
            info.port as u16,
        )
        .map(|c| (c.server_id.clone(), c.host.clone(), c.port, c.removed_elsewhere()));

        let addr = if !info.host_ip.is_empty() && info.port > 0 {
            Some((info.host_ip.to_ascii_lowercase(), info.port as u16))
        } else if let Some((_, ref host, port, _)) = found {
            (!host.is_empty() && port > 0).then(|| (host.to_ascii_lowercase(), port))
        } else {
            crate::net::directory::lookup(info.id.into())
        };

        match found {
            Some((_, _, _, Removal::Spared)) => (None, None, None),
            Some((key, _, _, action)) => {
                if let Some(addr) = addr {
                    s.left_communities.insert(addr, std::time::Instant::now());
                }
                match action {
                    Removal::Spared => unreachable!(),
                    Removal::Leave(tx) => (None, None, Some((key, tx))),
                    Removal::Answering | Removal::Woken => (None, None, None),
                    Removal::Drop => {
                        crate::e2ee::channel_keys::forget_server(&mut s, &key);
                        let client = s.communities.remove(&key);
                        (Some(key), client, None)
                    }
                }
            }
            // A join the user asked for is connecting there right now (its client enters
            // `communities` once the connection is up): the push is about the membership
            // before that join, so it is left alone as its live session would be (K2 case 2).
            None if addr.as_ref().is_some_and(|a| s.joining_communities.contains(a)) => (None, None, None),
            None => {
                if let Some(addr) = addr {
                    s.left_communities.insert(addr, std::time::Instant::now());
                }
                (Some(id_str), None, None)
            }
        }
    };

    if let Some(mut client) = removed_client {
        client.disconnect();
    }
    if let Some((key, tx)) = leave_tx {
        let pkt = build_packet(
            packet::Type::LeaveServerReq,
            packet::Payload::LeaveServerReq(LeaveServerRequest {}),
            None,
        );
        // Not awaited here: this runs in central's router, and a community whose write queue
        // is full (a stalled socket) would hold every later packet from central (DMs,
        // presence, calls) for the whole timeout.
        crate::rt::spawn(async move {
            if !matches!(
                tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(pkt)).await,
                Ok(Ok(()))
            ) {
                log::warn!("[membership] quiet leave for {} failed to send", key);
            }
        });
    }
    if let Some(key) = emit_id {
        events::emit_membership_removed(key);
    }
}

/// Central refused this password sign-in for good: wrong password or no
/// such account (it doesn't say which, on purpose). LoginResponse has no
/// error code, so this matches central's message (src/server/main.cpp
/// LOGIN_REQ); every other refusal ("Too many …" rate limits, an expired
/// resume) is temporary or isn't about the password.
fn is_definitive_refusal(message: &str) -> bool {
    message.trim_start().starts_with("Invalid username or password")
}

/// Save credentials central just accepted. `only_if_saved`: just keep an
/// existing saved sign-in current (a rename), don't create one.
async fn persist_credentials(creds: crate::config::Credentials, only_if_saved: bool) {
    let result = crate::rt::spawn_blocking(move || {
        let cfg = crate::config::load()?;
        if only_if_saved && cfg.credentials.is_none() {
            return Ok(());
        }
        crate::config::save(Some(&creds), &cfg.settings)
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => log::warn!("[auth] couldn't save the sign-in: {}", e),
        Err(e) => log::warn!("[auth] couldn't save the sign-in: {}", e),
    }
}

async fn forget_saved_credentials(username: String, password: String) {
    let result =
        crate::rt::spawn_blocking(move || crate::config::forget_credentials_if(&username, &password)).await;
    match result {
        Ok(Ok(true)) => log::info!("[auth] central refused the saved password; saved sign-in forgotten"),
        Ok(Ok(false)) => {}
        Ok(Err(e)) => log::warn!("[auth] couldn't forget the saved sign-in: {}", e),
        Err(e) => log::warn!("[auth] couldn't forget the saved sign-in: {}", e),
    }
}

/// Abort every spawned tokio task when the client drops. Without this,
/// dropping CentralClient (e.g. during app shutdown via `state.central
/// = None`) leaks the router / ping / reconnect tasks — they keep
/// looping forever, the tokio runtime can't terminate, and Electron's
/// main process hangs in the background after the user closes the
/// window. (Connection's own Drop handles the read/write tasks.)
impl Drop for CentralClient {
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
        if let Some(t) = self.refresh_task.take() {
            t.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        connected_to, is_definitive_refusal, own_presence_payload, pretty_name, stale_after_leaving, ThisDevice, STALE_ADDED_AFTER_LEAVING,
    };
    use crate::net::proto::{CommunityServerInfo, OwnPresence, PresenceStatus};

    #[test]
    fn own_presence_maps_to_the_sign_in_event() {
        let p = own_presence_payload(&OwnPresence {
            status: PresenceStatus::PresenceDnd as i32,
            status_text: "away for lunch".into(),
            status_emoji: "🍜".into(),
            status_clear_in: 1800,
            dm_friends_only: true,
            idle: true,
            activity: None,
            activities: Vec::new(),
        });
        assert!(p.supported);
        assert_eq!(p.status, "dnd");
        assert_eq!((p.status_text.as_str(), p.status_emoji.as_str()), ("away for lunch", "🍜"));
        assert_eq!(p.status_clear_in, 1800.0);
        assert!(p.dm_friends_only && p.account_idle);
        let invisible = own_presence_payload(&OwnPresence {
            status: PresenceStatus::PresenceInvisible as i32,
            status_clear_in: -5,
            ..Default::default()
        });
        assert_eq!(invisible.status, "invisible");
        assert_eq!(invisible.status_clear_in, 0.0);
    }

    #[test]
    fn a_membership_push_right_after_leaving_is_stale() {
        let now = std::time::Instant::now() + std::time::Duration::from_secs(600);
        // Never left here: a join on another device connects.
        assert!(!stale_after_leaving(None, now));
        // Left a moment ago (the join's echo is still on its way, or its 3 s grace is running).
        assert!(stale_after_leaving(Some(now - std::time::Duration::from_secs(2)), now));
        assert!(stale_after_leaving(Some(now), now));
        // Left long ago: a new join elsewhere is real.
        assert!(!stale_after_leaving(Some(now - STALE_ADDED_AFTER_LEAVING), now));
        assert!(!stale_after_leaving(Some(now - std::time::Duration::from_secs(300)), now));
    }

    #[tokio::test(start_paused = true)]
    async fn a_membership_added_then_removed_never_connects() {
        use crate::events::{testing, CoreEvent};
        use crate::net::test_support::state_with_token;
        use std::time::Duration;

        testing::install_recording_sink();
        let state = state_with_token("tok");
        state.lock().await.uid = 42;
        let info = CommunityServerInfo {
            id: 777_001,
            name: "Race Lab".into(),
            host_ip: "127.0.0.1".into(),
            port: 19991,
            ..Default::default()
        };
        let _ = testing::take_events(|e| matches!(e, CoreEvent::MembershipAdded(s) if s.id == info.id));
        let added = tokio::spawn(super::join_added_membership(state.clone(), 42, info.clone()));
        tokio::time::sleep(Duration::from_secs(1)).await;
        super::drop_removed_membership(&state, info.clone()).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        added.await.expect("join_added_membership task");
        assert!(
            !state.lock().await.communities.contains_key("777001"),
            "a removed membership still opened a client"
        );
        let added_events = testing::take_events(|e| matches!(e, CoreEvent::MembershipAdded(s) if s.id == info.id));
        assert!(added_events.is_empty(), "a removed membership still emitted MembershipAdded");
    }

    async fn followed(state: &std::sync::Arc<tokio::sync::Mutex<crate::state::AppState>>, info: &CommunityServerInfo) -> bool {
        use crate::events::{testing, CoreEvent};
        let id = info.id;
        let _ = testing::take_events(|e| matches!(e, CoreEvent::MembershipAdded(s) if s.id == id));
        super::join_added_membership(state.clone(), 42, info.clone()).await;
        let client = state.lock().await.communities.remove(&id.to_string());
        let connected = client.is_some();
        if let Some(mut c) = client {
            c.disconnect();
        }
        let shown = !testing::take_events(|e| matches!(e, CoreEvent::MembershipAdded(s) if s.id == id)).is_empty();
        assert_eq!(shown, connected, "the tile and the connect go together");
        connected
    }

    /// The rule of the guard: a MEMBERSHIP_ADDED within 60 s of a removal is ignored, whether
    /// central told of the removal (MEMBERSHIP_REMOVED) or only the community's answer did;
    /// after the guard it is followed.
    #[tokio::test(start_paused = true)]
    async fn a_membership_added_inside_the_guard_is_ignored_after_either_kind_of_removal() {
        use crate::net::test_support::state_with_token;

        crate::events::testing::install_recording_sink();
        let state = state_with_token("tok");
        state.lock().await.uid = 42;
        let info = CommunityServerInfo { id: 777_002, host_ip: "127.0.0.1".into(), port: 19992, ..Default::default() };
        let addr = ("127.0.0.1".to_string(), 19992u16);

        // Central's own word (no client here).
        super::drop_removed_membership(&state, info.clone()).await;
        assert!(!followed(&state, &info).await, "followed inside the guard after central's MEMBERSHIP_REMOVED");
        assert!(state.lock().await.left_communities.contains_key(&addr), "the entry went with the push");

        // The community's answer only (this device's own leave, as `note_left` records it).
        state.lock().await.left_communities.insert(addr.clone(), std::time::Instant::now());
        assert!(!followed(&state, &info).await, "followed inside the guard after this device's own leave");

        // After the guard: a join elsewhere is followed again.
        let long_ago = std::time::Instant::now().checked_sub(STALE_ADDED_AFTER_LEAVING + std::time::Duration::from_secs(1));
        let Some(long_ago) = long_ago else { return };
        state.lock().await.left_communities.insert(addr.clone(), long_ago);
        assert!(followed(&state, &info).await, "a join after the guard was ignored");
    }

    /// The chain a slow central makes (review of the fixes, B1): A joins and leaves; B, which
    /// connected on the late MEMBERSHIP_ADDED#1, leaves again on MEMBERSHIP_REMOVED#1; central
    /// then pushes ADDED#2 for B's own sign-in. A must not follow it (it would add the account
    /// again, B would follow ADDED#3 after A's bounce, and so on): one bounce, then it holds.
    #[tokio::test(start_paused = true)]
    async fn after_another_devices_bounce_the_device_that_left_does_not_join_again() {
        use crate::net::test_support::state_with_token;

        crate::events::testing::install_recording_sink();
        let info = CommunityServerInfo { id: 777_003, host_ip: "127.0.0.1".into(), port: 19993, ..Default::default() };
        let addr = ("127.0.0.1".to_string(), 19993u16);

        // Device A: its own leave (the community's answer), then central's REMOVED#1 for it.
        let a = state_with_token("tok");
        a.lock().await.uid = 42;
        a.lock().await.left_communities.insert(addr.clone(), std::time::Instant::now());
        super::drop_removed_membership(&a, info.clone()).await;
        // ADDED#2 (B's own re-add), after central's REMOVED#1: not a join to follow.
        assert!(!followed(&a, &info).await, "A followed B's own re-add");

        // Device B, after its quiet leave (the community's answer) and central's REMOVED#2 for
        // it: an ADDED#3 (were A to re-add) is not followed either.
        let b = state_with_token("tok");
        b.lock().await.uid = 42;
        b.lock().await.left_communities.insert(addr.clone(), std::time::Instant::now());
        super::drop_removed_membership(&b, info.clone()).await;
        assert!(!followed(&b, &info).await, "B followed a re-add after its own bounce");
    }

    #[test]
    fn a_community_joined_here_is_recognised_by_id_or_address() {
        let info = CommunityServerInfo { id: 7, host_ip: "Chat.Example.org".into(), port: 7000, ..Default::default() };
        assert!(connected_to([("7", "10.0.0.1", 9000)].into_iter(), &info));
        assert!(connected_to([("chat.example.org:7000", "chat.example.org", 7000)].into_iter(), &info));
        assert!(!connected_to([("8", "chat.example.org", 7001)].into_iter(), &info));
        assert!(!connected_to(std::iter::empty(), &info));
    }

    #[test]
    fn only_a_wrong_password_is_a_definitive_refusal() {
        assert!(is_definitive_refusal("Invalid username or password."));
        assert!(!is_definitive_refusal("Too many sign-in attempts from your network. Try again in a minute."));
        assert!(!is_definitive_refusal("Too many failed sign-ins for this account. Try again in a few minutes."));
        assert!(!is_definitive_refusal("Your session has expired. Please sign in again."));
        assert!(!is_definitive_refusal(""));
    }

    #[test]
    fn the_device_list_names_the_distribution() {
        let cachy = "NAME=\"CachyOS Linux\"\nPRETTY_NAME=\"CachyOS\"\nID=cachyos\n";
        assert_eq!(pretty_name(cachy).as_deref(), Some("CachyOS"));
        assert_eq!(pretty_name("NAME='Arch Linux'\n").as_deref(), Some("Arch Linux"));
        assert_eq!(pretty_name("ID=debian\nPRETTY_NAME=\n").as_deref(), None);
        let long = format!("PRETTY_NAME={}\n", "x".repeat(100));
        assert_eq!(pretty_name(&long).map(|n| n.chars().count()), Some(64));
    }

    #[test]
    fn sign_ins_carry_the_device_and_whether_they_were_typed() {
        // Built by hand: read() takes the id from the config file.
        let device = ThisDevice {
            id: "0123abcd".into(),
            name: "CachyOS".into(),
            platform: "linux",
            app_version: "1.2.3".into(),
        };
        let typed = device.login("ann".into(), "pw".into(), false);
        let saved = device.login("ann".into(), "pw".into(), true);
        let resume = device.resume("rt".into());
        assert!(!typed.automatic && saved.automatic && !resume.automatic);
        assert!(typed.device_id == "0123abcd" && resume.device_id == "0123abcd");
        assert_eq!((typed.device_name.as_str(), typed.device_platform.as_str()), ("CachyOS", "linux"));
        assert_eq!(resume.app_version, "1.2.3");
        assert_eq!((resume.resume_token.as_str(), resume.username.as_str()), ("rt", ""));
    }
}

/// Audit 2 (A-5, A-20): central's reconnect loop against stand-ins on loopback, and the sign-in
/// answer's switch (`token::adopt`, then `rejoin_membership_in`) on a private AppState.
#[cfg(test)]
mod connection_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::{CentralClient, TEST_CENTRAL};
    use crate::events::{testing, CoreEvent};
    use crate::net::community::CommunityClient;
    use crate::net::proto::{packet, CommunityServerInfo, LoginResponse, Packet};
    use crate::net::test_support::{eventually, state_with_token, token, FakeCommunity};

    fn idle_client() -> CentralClient {
        CentralClient {
            connection: None,
            router_task: None,
            reconnect_task: None,
            ping_task: None,
            refresh_task: None,
            retry: Arc::new(tokio::sync::Notify::new()),
        }
    }

    fn central_failures(port: u16) -> Vec<(String, Option<f64>)> {
        let mark = format!(":{port}:");
        testing::take_events(|e| matches!(e, CoreEvent::ConnectFailed(p) if p.server_type == "central" && p.message.contains(&mark)))
            .into_iter()
            .filter_map(|e| match e {
                CoreEvent::ConnectFailed(p) => Some((p.message, p.retry_in_ms)),
                _ => None,
            })
            .collect()
    }

    /// A-5's core half: central presenting a certificate other than its pin stops the reconnect
    /// loop (`connect_failed` with no next try: the UI asks the user) instead of retrying for
    /// ever; Trust (the pin forgotten) and `retry_now` reconnect. A server that is merely down
    /// keeps being tried.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_changed_certificate_stops_centrals_reconnect_and_a_down_server_does_not() {
        testing::install_recording_sink();
        let central = FakeCommunity::accepting().await;
        crate::net::pins::record_seen("127.0.0.1", central.port, &"ab".repeat(32));
        *TEST_CENTRAL.lock().unwrap() = Some(("127.0.0.1".into(), central.port));
        let state = state_with_token(&token(3600, "c"));
        let mut client = idle_client();
        client.start_reconnect(state.clone());
        let mut failures = Vec::new();
        assert!(
            eventually(Duration::from_secs(5), || {
                failures.extend(central_failures(central.port));
                let done = !failures.is_empty();
                async move { done }
            })
            .await,
            "no connect_failed for the changed certificate"
        );
        assert!(failures[0].0.starts_with("CERT_MISMATCH:") && failures[0].1.is_none(), "{failures:?}");
        assert!(client.reconnect_task.as_ref().is_some_and(|t| t.is_finished()) || {
            tokio::time::sleep(Duration::from_millis(200)).await;
            client.reconnect_task.as_ref().is_some_and(|t| t.is_finished())
        }, "the loop goes on after a changed certificate");
        let tries = central.seen().tcp;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(central.seen().tcp, tries, "tried again behind the banner");

        // Trusted: the pin forgotten, a retry starts the loop again and the handshake goes
        // through. (What follows it, the sign-in, reads this install's config, which a unit test
        // has none of: `accounts-central-cert` runs it whole.)
        assert_eq!(central.seen().connections, 0, "a handshake with the changed certificate completed");
        crate::net::pins::retrust("127.0.0.1", central.port);
        client.retry_now(state.clone());
        assert!(central.wait(Duration::from_secs(5), |s| s.connections == 1).await, "Trust didn't reconnect: {:?}", central.seen());
        client.disconnect();

        // Down (TCP accepted and dropped: no certificate at all): tried again and again.
        let down = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let down_port = down.local_addr().unwrap().port();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = accepted.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = down.accept().await {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(tcp);
            }
        });
        *TEST_CENTRAL.lock().unwrap() = Some(("127.0.0.1".into(), down_port));
        let mut client = idle_client();
        client.start_reconnect(state.clone());
        let tried = accepted.clone();
        assert!(
            eventually(Duration::from_secs(7), move || {
                let n = tried.load(std::sync::atomic::Ordering::SeqCst);
                async move { n >= 2 }
            })
            .await,
            "a server that is down wasn't tried again"
        );
        assert!(client.reconnect_task.as_ref().is_some_and(|t| !t.is_finished()), "the loop stopped for a server that is down");
        assert!(central_failures(down_port).is_empty());
        client.disconnect();
        *TEST_CENTRAL.lock().unwrap() = None;
    }

    fn membership(id: i32, port: u16) -> CommunityServerInfo {
        CommunityServerInfo { id, name: format!("c{id}"), host_ip: "127.0.0.1".into(), port: port as i32, ..Default::default() }
    }

    /// A-20's switch: a sign-in answer (a resume's included) listing a community this device has
    /// a live session with and one it has none with: the live one keeps its session (no second
    /// connection, no new sign-in there) and gets the fresh token as SESSION_TOKEN_UPDATE; only
    /// the missing one is connected, with the fresh token.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sign_in_keeps_a_live_community_hands_it_the_token_and_connects_only_the_missing_one() {
        testing::install_recording_sink();
        let (live, missing) = (FakeCommunity::accepting().await, FakeCommunity::accepting().await);
        let (old, fresh) = (token(3600, "old"), token(3600, "fresh"));
        let state = state_with_token(&old);
        let (live_id, missing_id) = (format!("{}", 9_000 + live.port as i32), format!("{}", 9_000 + missing.port as i32));
        let client = CommunityClient::connect(live_id.clone(), "127.0.0.1".into(), live.port, old.clone(), None, state.clone())
            .await
            .expect("the live community");
        state.lock().await.communities.insert(live_id.clone(), client);
        let is_live = |id: String| {
            let state = state.clone();
            move || {
                let (state, id) = (state.clone(), id.clone());
                async move { state.lock().await.communities.get(&id).is_some_and(CommunityClient::is_live) }
            }
        };
        assert!(eventually(Duration::from_secs(3), is_live(live_id.clone())).await);

        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let router = tokio::spawn(CentralClient::route_packets(rx, state.clone()));
        let answer = LoginResponse {
            success: true,
            jwt_token: fresh.clone(),
            memberships: vec![
                membership(live_id.parse().unwrap(), live.port),
                membership(missing_id.parse().unwrap(), missing.port),
            ],
            ..Default::default()
        };
        tx.send(Packet { r#type: packet::Type::LoginRes as i32, payload: Some(packet::Payload::LoginRes(answer)), ..Default::default() })
            .await
            .unwrap();
        assert!(live.wait(Duration::from_secs(3), |s| s.token_updates == [fresh.clone()]).await, "{:?}", live.seen());
        assert!(missing.wait(Duration::from_secs(3), |s| s.auths == [fresh.clone()]).await, "{:?}", missing.seen());
        tokio::time::sleep(Duration::from_millis(500)).await;
        let (connections, auths) = {
            let seen = live.seen();
            (seen.connections, seen.auths.len())
        };
        assert_eq!((connections, auths), (1, 1), "the live community was signed in again");
        {
            let s = state.lock().await;
            assert_eq!(s.token.as_deref(), Some(fresh.as_str()));
            let kept = s.communities.get(&live_id).expect("the live client");
            assert!(kept.is_live() && kept.auth_jwt == old && kept.jwt == fresh, "the live session's tokens: {} / {}", kept.auth_jwt == old, kept.jwt == fresh);
        }
        assert!(eventually(Duration::from_secs(3), is_live(missing_id.clone())).await, "the missing community didn't get in");
        drop(tx);
        let _ = router.await;
        for id in [&live_id, &missing_id] {
            if let Some(mut c) = state.lock().await.communities.remove(id) {
                c.disconnect();
            }
        }
    }
}
