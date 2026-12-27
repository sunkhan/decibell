//! P2P DM call commands.
//!
//! Central-signaling half:
//!   - `get_call_config()`: what the central we're logged into offers
//!     (`call_signaling` gate + STUN list) — read after `login_succeeded`.
//!   - `send_call_signal(args)`: ship one `CALL_SIGNAL` through central to
//!     a peer. Central stamps `from`, applies the DM policy on INVITE and
//!     answers PEER_OFFLINE / NOT_ALLOWED itself; the reply arrives on the
//!     `call_signal` event like any relayed signal.
//!
//! Media half (see `media::{media_socket, call_crypto, stun, punch}`):
//!   - `call_prepare({callId, peer})`: bind the voice + media sockets, learn
//!     their reflexive addresses via STUN, enumerate host addresses, mint an
//!     ephemeral X25519 keypair → `{pubKey, candidates}` for INVITE/ACCEPT.
//!   - `call_connect({… remotePubKey, remoteCandidates})`: derive the
//!     per-call keys, seal both sockets, hole-punch them in parallel, then
//!     start the VoiceEngine in P2P mode. Returns immediately; the outcome
//!     is `call_connected` / `call_failed`, and a 15 s peer-silence
//!     watchdog later emits `call_dropped`.
//!   - `call_end()`: abort a punch in flight or tear the call's engines
//!     down. Idempotent.
//!   - `call_watch_stream({watch})`: gate the peer's stream frames through
//!     to the renderer (the P2P analogue of watch_stream / stop_watching).
//!
//! Mutual exclusion with community voice: the single `AppState.voice_engine`
//! belongs to whichever started first. `call_prepare` / `call_connect`
//! refuse while a channel session is up; `join_voice_channel` refuses
//! while `active_call` is set. The renderer leaves / hangs up first.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::api::CoreError;
use crate::e2ee::session::{self as e2ee, CallKeyAuth};
use crate::events;
use crate::media::call_crypto;
use crate::media::media_socket::MediaSocket;
use crate::media::punch::{self, CandidateKind, RemoteCandidate};
use crate::media::stun;
use crate::media::{configure_media_udp_socket, configure_udp_socket, watch_stream_add, watch_stream_remove, VoiceEngine};
use crate::net::connection::build_packet;
use crate::net::proto::{
    call_candidate, call_signal, packet, CallCandidate, CallSignal, CallStreamMeta,
};
use crate::state::{self, ActiveCall, PendingCall};

/// Whole hole-punch budget per call (both sockets run in parallel).
const PUNCH_DEADLINE: Duration = Duration::from_secs(10);
/// No authenticated datagram on the voice socket for this long → the peer
/// is gone (their keepalives run every 500 ms, PINGs every 3 s).
const PEER_LOST_AFTER: Duration = Duration::from_secs(15);
const MAX_HOST_IPS: usize = 6;

// ── Central signaling ────────────────────────────────────────────────

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct CallConfig {
    pub call_signaling: bool,
    pub stun_servers: Vec<String>,
}

pub async fn get_call_config() -> Result<CallConfig, CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        Ok(CallConfig {
            call_signaling: s.call_signaling,
            stun_servers: s.stun_servers.clone(),
        })
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
#[derive(Clone)]
pub struct CallCandidateArg {
    /// "VOICE" | "MEDIA"
    pub socket: String,
    /// "HOST" | "SRFLX"
    pub kind: String,
    pub ip: String,
    pub port: u32,
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct CallStreamMetaArg {
    pub codec: i32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub has_audio: bool,
    pub takeover_enabled: Option<bool>,
    pub takeover_friends_only: Option<bool>,
    pub annotations_enabled: Option<bool>,
    pub annotations_friends_only: Option<bool>,
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SendCallSignalArgs {
    pub call_id: String,
    pub to: String,
    /// The peer's uid (users by uid): central routes by it.
    pub to_uid: i64,
    /// proto CallSignal.Kind name: "INVITE", "ACCEPT", "HANGUP", …
    pub kind: String,
    /// base64 X25519 public key — INVITE / ACCEPT only.
    pub pub_key: Option<String>,
    pub candidates: Option<Vec<CallCandidateArg>>,
    pub stream: Option<CallStreamMetaArg>,
}

pub async fn send_call_signal(args: SendCallSignalArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        use base64::Engine as _;

        let kind = call_signal::Kind::from_str_name(&args.kind)
            .ok_or_else(|| CoreError::invalid(format!("Unknown call signal kind {}", args.kind)))?;
        let pub_key = match args.pub_key.as_deref() {
            Some(b64) if !b64.is_empty() => base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| CoreError::invalid(format!("Bad pub_key base64: {e}")))?,
            _ => Vec::new(),
        };
        let mut candidates = Vec::new();
        for c in args.candidates.unwrap_or_default() {
            let socket = call_candidate::Socket::from_str_name(&c.socket)
                .ok_or_else(|| CoreError::invalid(format!("Unknown candidate socket {}", c.socket)))?;
            let ckind = call_candidate::Kind::from_str_name(&c.kind)
                .ok_or_else(|| CoreError::invalid(format!("Unknown candidate kind {}", c.kind)))?;
            candidates.push(CallCandidate {
                socket: socket as i32,
                kind: ckind as i32,
                ip: c.ip,
                port: c.port,
            });
        }
        let stream = args.stream.map(|m| CallStreamMeta {
            codec: m.codec,
            width: m.width,
            height: m.height,
            fps: m.fps,
            has_audio: m.has_audio,
            takeover_enabled: m.takeover_enabled.unwrap_or(false),
            takeover_friends_only: m.takeover_friends_only.unwrap_or(false),
            annotations_enabled: m.annotations_enabled.unwrap_or(false),
            annotations_friends_only: m.annotations_friends_only.unwrap_or(false),
        });

        let state_arc = state::shared();
        // Authenticated exchange: sign our ephemeral key with the E2EE
        // identity when we have one (INVITE / ACCEPT carry a key). Unsigned
        // when encryption isn't set up — the peer then treats the call as
        // unverified, or refuses it if it knows we do have keys.
        let (pub_key_sig, key_id) = if !pub_key.is_empty()
            && matches!(kind, call_signal::Kind::Invite | call_signal::Kind::Accept)
        {
            e2ee::sign_own_call_key(&state_arc, &args.call_id, args.to_uid, &args.to, &pub_key)
                .await
                .unwrap_or_default()
        } else {
            (Vec::new(), 0)
        };
        let (write_tx, data) = {
            let s = state_arc.lock().await;
            let central = s
                .central
                .as_ref()
                .ok_or_else(|| CoreError::other("Not connected to central server"))?;
            let tx = central
                .connection_write_tx()
                .ok_or_else(|| CoreError::other("Central connection lost"))?;
            let token = s.token.clone();
            let pkt = build_packet(
                packet::Type::CallSignal,
                packet::Payload::CallSignal(CallSignal {
                    kind: kind as i32,
                    call_id: args.call_id,
                    // Central overwrites `from` with the authenticated username;
                    // sending it empty makes that explicit.
                    from: String::new(),
                    to: args.to,
                    pub_key,
                    candidates,
                    stream,
                    timestamp: 0,
                    pub_key_sig,
                    key_id,
                    from_uid: 0, // central stamps it
                    to_uid: args.to_uid,
                    takeover: None,
                    plugin_data: None,
                    annotation: None,
                }),
                token.as_deref(),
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

// ── Candidate gathering ──────────────────────────────────────────────

/// Local IPv4 addresses worth advertising as host candidates: every
/// non-loopback, non-link-local interface (LAN, VPN, bridges), capped.
/// Falls back to the default-route source address if enumeration yields
/// nothing.
fn host_ips() -> Vec<std::net::Ipv4Addr> {
    let mut out: Vec<std::net::Ipv4Addr> = Vec::new();
    match if_addrs::get_if_addrs() {
        Ok(ifaces) => {
            for i in ifaces {
                if let IpAddr::V4(v4) = i.ip() {
                    if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() {
                        continue;
                    }
                    if !out.contains(&v4) {
                        out.push(v4);
                    }
                }
            }
        }
        Err(e) => log::warn!("[call] interface enumeration failed: {e}"),
    }
    if out.is_empty() {
        // `connect` on a UDP socket picks the outbound interface without
        // sending anything.
        if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
            if s.connect("1.1.1.1:53").is_ok() {
                if let Ok(SocketAddr::V4(a)) = s.local_addr() {
                    out.push(*a.ip());
                }
            }
        }
    }
    out.truncate(MAX_HOST_IPS);
    out
}

fn random_txid() -> [u8; 12] {
    use ring::rand::SecureRandom;
    let mut t = [0u8; 12];
    let _ = ring::rand::SystemRandom::new().fill(&mut t);
    t
}

fn candidate(socket: &str, kind: &str, ip: impl ToString, port: u16) -> CallCandidateArg {
    CallCandidateArg {
        socket: socket.to_string(),
        kind: kind.to_string(),
        ip: ip.to_string(),
        port: port as u32,
    }
}

fn parse_remote(cands: &[CallCandidateArg], socket: &str) -> Vec<RemoteCandidate> {
    let mut out: Vec<RemoteCandidate> = Vec::new();
    for c in cands.iter().filter(|c| c.socket == socket) {
        let Ok(ip) = c.ip.parse::<IpAddr>() else { continue };
        if !ip.is_ipv4() {
            continue;
        }
        let Ok(port) = u16::try_from(c.port) else { continue };
        if port == 0 {
            continue;
        }
        let addr = SocketAddr::new(ip, port);
        if out.iter().any(|r| r.addr == addr) {
            continue;
        }
        let kind = if c.kind == "HOST" { CandidateKind::Host } else { CandidateKind::Srflx };
        out.push(RemoteCandidate { addr, kind });
    }
    out
}

// ── call_prepare ─────────────────────────────────────────────────────

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct CallPrepareArgs {
    pub call_id: String,
    /// The peer's name (logs only).
    pub peer: String,
    /// The peer's uid: the call is theirs, whatever name they go by.
    pub peer_uid: i64,
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct CallPrepareResult {
    /// base64 of our 32-byte X25519 public key.
    pub pub_key: String,
    pub candidates: Vec<CallCandidateArg>,
}

pub async fn call_prepare(args: CallPrepareArgs) -> Result<CallPrepareResult, CoreError> {
    crate::rt::run(async move {
        use base64::Engine as _;

        let state_arc = state::shared();
        let stun_servers = {
            let mut s = state_arc.lock().await;
            if s.active_call.is_some() {
                return Err(CoreError::other("Already in a call"));
            }
            if s.voice_engine.is_some() {
                return Err(CoreError::other("Leave the voice channel first"));
            }
            // A newer prepare supersedes an older one — its sockets just close.
            s.pending_call = None;
            if s.uid <= 0 {
                return Err(CoreError::other("Not authenticated"));
            }
            if args.peer_uid <= 0 || args.peer_uid == s.uid {
                return Err(CoreError::invalid("Cannot call yourself"));
            }
            let servers: Vec<String> = if s.stun_servers.is_empty() {
                stun::DEFAULT_STUN_SERVERS.iter().map(|x| x.to_string()).collect()
            } else {
                s.stun_servers.clone()
            };
            servers
        };
        // Bind + STUN off the async runtime: each query blocks up to 2.5 s, the
        // two sockets are queried in parallel.
        let gathered = crate::rt::spawn_blocking(
            move || -> Result<(UdpSocket, UdpSocket, Vec<CallCandidateArg>), String> {
                let voice = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("voice bind: {e}"))?;
                let media = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("media bind: {e}"))?;
                configure_udp_socket(&voice);
                configure_media_udp_socket(&media);
                let vport = voice.local_addr().map_err(|e| e.to_string())?.port();
                let mport = media.local_addr().map_err(|e| e.to_string())?.port();

                let voice_c = voice.try_clone().map_err(|e| e.to_string())?;
                let media_c = media.try_clone().map_err(|e| e.to_string())?;
                let servers_v = stun_servers.clone();
                let servers_m = stun_servers;
                let tv = std::thread::spawn(move || stun::query(&voice_c, &servers_v, &random_txid()));
                let tm = std::thread::spawn(move || stun::query(&media_c, &servers_m, &random_txid()));
                let srflx_v = tv.join().ok().flatten();
                let srflx_m = tm.join().ok().flatten();

                let mut cands = Vec::new();
                for ip in host_ips() {
                    cands.push(candidate("VOICE", "HOST", ip, vport));
                    cands.push(candidate("MEDIA", "HOST", ip, mport));
                }
                match srflx_v {
                    Some(a) => cands.push(candidate("VOICE", "SRFLX", a.ip(), a.port())),
                    None => log::warn!("[call] no STUN answer for the voice socket — host candidates only"),
                }
                match srflx_m {
                    Some(a) => cands.push(candidate("MEDIA", "SRFLX", a.ip(), a.port())),
                    None => log::warn!("[call] no STUN answer for the media socket — host candidates only"),
                }
                if cands.is_empty() {
                    return Err("No usable network address found".to_string());
                }
                Ok((voice, media, cands))
            },
        )
        .await
        .map_err(|e| CoreError::other(format!("candidate gathering failed: {e}")))?
        .map_err(CoreError::other)?;

        let (voice, media, candidates) = gathered;
        let local = call_crypto::generate().map_err(CoreError::other)?;
        let pub_key = base64::engine::general_purpose::STANDARD.encode(local.public);
        log::info!(
            "[call] prepared {} → {}: {} candidates",
            args.call_id,
            args.peer,
            candidates.len()
        );

        {
            let mut s = state_arc.lock().await;
            if s.active_call.is_some() {
                return Err(CoreError::other("Already in a call"));
            }
            s.pending_call = Some(PendingCall {
                call_id: args.call_id,
                peer_uid: args.peer_uid,
                local,
                voice,
                media,
            });
        }
        Ok(CallPrepareResult { pub_key, candidates })
    })
    .await
}

// ── call_connect ─────────────────────────────────────────────────────

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct CallConnectArgs {
    pub call_id: String,
    /// The peer's current name (labels only).
    pub peer: String,
    /// The peer's uid (users by uid): their call key signature binds it,
    /// and it must be the prepared call's.
    pub peer_uid: i64,
    /// base64 of the peer's 32-byte X25519 public key.
    pub remote_pub_key: String,
    pub remote_candidates: Vec<CallCandidateArg>,
    pub voice_bitrate_kbps: Option<i32>,
    /// The peer's signature over that key (base64) + their identity
    /// generation, straight from the INVITE / ACCEPT signal. Absent when
    /// they sent none.
    pub remote_pub_key_sig: Option<String>,
    pub remote_key_id: Option<u32>,
}

pub async fn call_connect(args: CallConnectArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        use base64::Engine as _;

        let peer_pub = base64::engine::general_purpose::STANDARD
            .decode(&args.remote_pub_key)
            .map_err(|e| CoreError::invalid(format!("Bad remote pub_key: {e}")))?;
        let bitrate_bps = match args.voice_bitrate_kbps {
            Some(k) if k > 0 => k * 1000,
            _ => crate::media::codec::OpusEncoder::DEFAULT_BITRATE_BPS,
        };
        let remote_sig = match args.remote_pub_key_sig.as_deref() {
            Some(b64) if !b64.is_empty() => base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| CoreError::invalid(format!("Bad remote pub_key_sig: {e}")))?,
            _ => Vec::new(),
        };

        let state_arc = state::shared();
        // The media plane names both ends by uid (sender ids, socket self ids,
        // key direction), so the call needs the peer's.
        let peer_uid = args.peer_uid;
        if peer_uid <= 0 {
            return Err(CoreError::invalid(format!("{} isn't an account", args.peer)));
        }
        // Verify the peer's identity over their ephemeral key BEFORE any key
        // is derived. Fails closed: a peer who has E2EE keys must have signed,
        // and the signature must verify under their current (pinned)
        // identity. A peer without keys yields an unverified-but-allowed call,
        // unless we pinned one for them (then central withholding it refuses).
        let verified = match e2ee::verify_peer_call_key(
            &state_arc,
            peer_uid,
            &args.peer,
            &args.call_id,
            &peer_pub,
            &remote_sig,
            args.remote_key_id.unwrap_or(0),
        )
        .await
        {
            CallKeyAuth::Verified => true,
            CallKeyAuth::Unverified => false,
            CallKeyAuth::Rejected(why) => {
                log::warn!("[call] {} refused: {why}", args.call_id);
                let mut s = state_arc.lock().await;
                s.pending_call = None;
                return Err(CoreError::other(format!("Couldn't verify {}: {why}", args.peer)));
            }
        };
        let (pending, username, stop) = {
            let mut s = state_arc.lock().await;
            if s.active_call.is_some() {
                return Err(CoreError::other("Already in a call"));
            }
            if s.voice_engine.is_some() {
                return Err(CoreError::other("Leave the voice channel first"));
            }
            let matches = match s.pending_call.as_ref() {
                None => return Err(CoreError::other("Call not prepared")),
                Some(p) => p.call_id == args.call_id && p.peer_uid == peer_uid,
            };
            if !matches {
                return Err(CoreError::other("Prepared call does not match"));
            }
            // Our media key: the uid, as the peer's pipeline expects it in
            // sender ids (the same identity a relay would stamp).
            if s.uid <= 0 {
                return Err(CoreError::other("Not authenticated"));
            }
            let pending = s.pending_call.take().expect("checked Some above");
            let username = s.uid.to_string();
            let stop = Arc::new(AtomicBool::new(false));
            s.active_call = Some(ActiveCall {
                call_id: args.call_id.clone(),
                peer: args.peer.clone(),
                peer_uid,
                stop: stop.clone(),
                watchdog: None,
                plugin_data_crypto: None,
            });
            (pending, username, stop)
        };

        let keys = match call_crypto::derive(pending.local, &peer_pub, &args.call_id, &username, &peer_uid.to_string()) {
            Ok(k) => k,
            Err(e) => {
                let mut s = state_arc.lock().await;
                s.active_call = None;
                return Err(CoreError::other(format!("Key agreement failed: {e}")));
            }
        };
        {
            let mut s = state_arc.lock().await;
            if let Some(ac) = s.active_call.as_mut() {
                if ac.call_id == args.call_id {
                    ac.plugin_data_crypto = Some(Arc::new(call_crypto::PluginCallCrypto::new(
                        keys.plugin_data,
                    )));
                }
            }
        }
        let voice = Arc::new(MediaSocket::sealed(pending.voice, keys.voice, &username));
        let media = Arc::new(MediaSocket::sealed(pending.media, keys.media, &username));
        let remote_voice = parse_remote(&args.remote_candidates, "VOICE");
        let remote_media = parse_remote(&args.remote_candidates, "MEDIA");

        // Saved device prefs, same as join_voice_channel.
        let (saved_input, saved_output, saved_studio) = match crate::config::load() {
            Ok(loaded) => (
                loaded.settings.input_device.clone(),
                loaded.settings.output_device.clone(),
                loaded.settings.studio_mode,
            ),
            Err(_) => (None, None, false),
        };

        let call_id = args.call_id;
        let peer = args.peer;
        crate::rt::spawn(async move {
            let pv = {
                let v = voice.clone();
                let stop = stop.clone();
                let u = username.clone();
                crate::rt::spawn_blocking(move || punch::punch(&v, &u, &remote_voice, PUNCH_DEADLINE, &stop))
            };
            let pm = {
                let m = media.clone();
                let stop = stop.clone();
                let u = username.clone();
                crate::rt::spawn_blocking(move || punch::punch(&m, &u, &remote_media, PUNCH_DEADLINE, &stop))
            };
            let (rv, rm) = tokio::join!(pv, pm);
            let outcome = match (rv, rm) {
                (Ok(Ok(v)), Ok(Ok(m))) => Ok((v, m)),
                (Ok(Err(e)), _) | (_, Ok(Err(e))) => Err(e),
                _ => Err(punch::PunchError::Io("punch task panicked".to_string())),
            };

            let (pv, pm) = match outcome {
                Ok(x) => x,
                Err(e) => {
                    let (reason, detail) = match e {
                        punch::PunchError::NoPath => (
                            "no_path",
                            "No direct path between the two networks (symmetric NAT or firewall)".to_string(),
                        ),
                        punch::PunchError::Aborted => ("aborted", String::new()),
                        punch::PunchError::Io(m) => ("bind", m),
                    };
                    log::warn!("[call] {} punch failed: {} {}", call_id, reason, detail);
                    {
                        let mut s = state_arc.lock().await;
                        if s.active_call.as_ref().map(|a| a.call_id == call_id).unwrap_or(false) {
                            s.active_call = None;
                        }
                    }
                    if reason != "aborted" {
                        events::emit_call_failed(events::CallFailedPayload {
                            call_id,
                            reason: reason.to_string(),
                            detail,
                        });
                    }
                    return;
                }
            };
            log::info!(
                "[call] {} punched: voice {} ({}), media {} ({})",
                call_id,
                pv.peer,
                pv.kind.as_str(),
                pm.peer,
                pm.kind.as_str()
            );

            // Bind the P2P annotation transport BEFORE `VoiceEngine::start_p2p` spawns the
            // media receive thread so early reliable annotation packets are never dropped.
            {
                let s = state_arc.lock().await;
                let still_ours = s.active_call.as_ref().map(|a| a.call_id == call_id).unwrap_or(false);
                if stop.load(Ordering::Relaxed) || !still_ours || s.voice_engine.is_some() {
                    return;
                }
                if let Some(peer_uid) = s.active_call.as_ref().map(|a| a.peer_uid) {
                    crate::api::annotations::set_p2p_udp_transport(Some((
                        media.clone(),
                        s.uid,
                        peer_uid,
                    )));
                }
            }

            let media_for_cleanup = media.clone();
            let mut engine = match VoiceEngine::start_p2p(
                voice.clone(),
                media,
                username.clone(),
                bitrate_bps,
                saved_input,
                saved_output,
                saved_studio,
            ) {
                Ok(e) => e,
                Err(e) => {
                    crate::api::annotations::clear_p2p_udp_transport_if(&media_for_cleanup);
                    let mut s = state_arc.lock().await;
                    if s.active_call.as_ref().map(|a| a.call_id == call_id).unwrap_or(false) {
                        s.active_call = None;
                    }
                    drop(s);
                    events::emit_call_failed(events::CallFailedPayload {
                        call_id,
                        reason: "bind".to_string(),
                        detail: e,
                    });
                    return;
                }
            };

            let (is_muted, is_deafened) = {
                let mut s = state_arc.lock().await;
                let still_ours = s.active_call.as_ref().map(|a| a.call_id == call_id).unwrap_or(false);
                if stop.load(Ordering::Relaxed) || !still_ours || s.voice_engine.is_some() {
                    // call_end raced us (or a channel join slipped in): tear the
                    // fresh engine straight back down.
                    crate::api::annotations::clear_p2p_udp_transport_if(&media_for_cleanup);
                    drop(s);
                    crate::api::voice::stop_voice_engine_background(Some(engine));
                    return;
                }
                // The user's mute and deafen, as join_voice_channel hands them.
                engine.set_mic(s.voice_mic);
                crate::remote_input::set_udp_transport(Some(engine.remote_input_transport()));
                let is_muted = s.voice_mic.muted();
                let is_deafened = s.voice_mic.deafened();
                s.voice_engine = Some(engine);

                let wd_stop = stop.clone();
                let wd_voice = voice.clone();
                let wd_call = call_id.clone();
                let watchdog = crate::rt::spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        if wd_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if wd_voice.last_rx_age() > PEER_LOST_AFTER {
                            log::warn!("[call] {} peer silent for {:?} — dropping", wd_call, PEER_LOST_AFTER);
                            events::emit_call_dropped(events::CallDroppedPayload {
                                call_id: wd_call,
                                reason: "peer_lost".to_string(),
                            });
                            break;
                        }
                    }
                });
                if let Some(ac) = s.active_call.as_mut() {
                    ac.watchdog = Some(watchdog);
                }
                (is_muted, is_deafened)
            };

            events::emit_voice_state_changed(is_muted, is_deafened);
            events::emit_call_connected(events::CallConnectedPayload {
                call_id,
                rtt_ms: pv.rtt_ms.or(pm.rtt_ms).unwrap_or(0.0),
                path: pv.kind.as_str().to_string(),
                verified,
            });
            let _ = peer;
        });
        Ok(())
    })
    .await
}

// ── call_end ─────────────────────────────────────────────────────────

pub async fn call_end() -> Result<(), CoreError> {
    crate::rt::run(async move {
        crate::plugin_sideband::clear_snapshots();
        let state_arc = state::shared();
        let (old_voice, video, audio, is_muted, is_deafened, had_call) = {
            let mut s = state_arc.lock().await;
            s.pending_call = None;
            let had_call = s.active_call.is_some();
            if let Some(ac) = s.active_call.take() {
                ac.stop.store(true, Ordering::Relaxed);
                if let Some(h) = ac.watchdog {
                    h.abort();
                }
            }
            // The engine is the call's only when no channel session owns it.
            let (old_voice, video, audio) = if had_call && s.connected_voice_channel.is_none() {
                // Synchronously — a watch registered for the NEXT call must not
                // be wiped by this engine's deferred stop.
                crate::media::watched_streams_clear();
                crate::media::clip::recorder().clear_session();
                crate::remote_input::set_host_streaming(false, None, false, false);
                crate::remote_input::set_udp_transport(None);
                crate::api::annotations::set_p2p_udp_transport(None);
                (
                    s.voice_engine.take(),
                    s.video_engine.take(),
                    s.audio_stream_engine.take(),
                )
            } else {
                (None, None, None)
            };
            (old_voice, video, audio, s.voice_mic.muted(), s.voice_mic.deafened(), had_call)
        };

        // Engine drops join native threads — keep that off the async runtime,
        // and shout if a join wedges (see stop_screen_share).
        if video.is_some() || audio.is_some() {
            let handle = crate::rt::spawn_blocking(move || {
                let t0 = std::time::Instant::now();
                drop(video);
                drop(audio);
                log::info!("[call] stream engine teardown took {:?}", t0.elapsed());
            });
            crate::rt::spawn(async move {
                if tokio::time::timeout(std::time::Duration::from_secs(5), handle).await.is_err() {
                    log::warn!("[call] stream engine teardown still running after 5 s — capture/encoder thread wedged?");
                }
            });
        }
        crate::api::voice::stop_voice_engine_background(old_voice);
        if had_call {
            events::emit_voice_state_changed(is_muted, is_deafened);
        }
        Ok(())
    })
    .await
}

// ── call_watch_stream ────────────────────────────────────────────────

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct CallWatchStreamArgs {
    pub watch: bool,
}

pub async fn call_watch_stream(args: CallWatchStreamArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let peer = {
            let state_arc = state::shared();
            let s = state_arc.lock().await;
            s.active_call
                .as_ref()
                .map(|a| a.peer_uid.to_string())
                .ok_or_else(|| CoreError::other("Not in a call"))?
        };
        if args.watch {
            watch_stream_add(&peer);
        } else {
            watch_stream_remove(&peer);
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_candidates_keep_usable_ipv4_addresses_once() {
        let cands = vec![
            candidate("VOICE", "HOST", "192.168.1.5", 4000),
            candidate("VOICE", "SRFLX", "203.0.113.7", 4001),
            candidate("VOICE", "HOST", "192.168.1.5", 4000), // duplicate
            candidate("VOICE", "HOST", "::1", 4002),         // not IPv4
            candidate("VOICE", "HOST", "10.0.0.1", 0),       // no port
            candidate("VOICE", "HOST", "not an ip", 1),
            candidate("MEDIA", "HOST", "192.168.1.5", 5000), // other socket
            CallCandidateArg { socket: "VOICE".into(), kind: "HOST".into(), ip: "10.0.0.2".into(), port: 70000 },
        ];
        let voice = parse_remote(&cands, "VOICE");
        let got: Vec<_> = voice.iter().map(|r| (r.addr.to_string(), matches!(r.kind, CandidateKind::Host))).collect();
        assert_eq!(
            got,
            vec![("192.168.1.5:4000".to_string(), true), ("203.0.113.7:4001".to_string(), false)]
        );
        assert_eq!(parse_remote(&cands, "MEDIA").len(), 1);
    }
}
