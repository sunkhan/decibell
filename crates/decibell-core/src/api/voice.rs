//! Voice channel + voice-engine controls.
//!
//! Join / leave a voice channel, mute/deafen, voice threshold, AEC/NS/AGC
//! toggles, per-user volume, stream-audio mix controls. JoinVoiceRequest
//! ships the local client's encode + decode capabilities (Plan C) so the
//! community server can drive the LCD codec picker.
//!
//! Audio device list / input + output selection / mic test live in
//! settings.rs. `rebind_voice_group` is the community read loop's (a
//! moderator moved us).

use crate::api::CoreError;
use crate::config;
use crate::events;
use crate::media::caps::{self, CodecKind};
use crate::media::VoiceEngine;
use crate::net::connection::build_packet;
use crate::net::proto::*;
use crate::state;

/// Send a pre-built packet via a cloned write channel with timeout.
async fn send_raw(tx: &tokio::sync::mpsc::Sender<Vec<u8>>, data: Vec<u8>) -> Result<(), String> {
    match tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(data)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err("Connection closed".to_string()),
        Err(_) => Err("Send timed out".to_string()),
    }
}

/// Stop the voice engine on a blocking thread so thread::join() doesn't
/// freeze a Tokio worker (which would hold AppState mutex and deadlock
/// the app). The streaming PR adds AudioStreamEngine + VideoEngine
/// shutdown alongside this one.
pub(crate) fn stop_voice_engine_background(voice: Option<VoiceEngine>) {
    crate::rt::spawn_blocking(move || {
        if let Some(mut e) = voice {
            e.stop();
        }
    });
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct JoinVoiceChannelArgs {
    pub server_id: String,
    pub channel_id: String,
    /// Per-channel voice bitrate from CommunityAuthResponse. `None`
    /// falls back to the default Opus bitrate.
    pub voice_bitrate_kbps: Option<i32>,
}

fn leave_voice_packet() -> Vec<u8> {
    build_packet(
        packet::Type::LeaveVoiceReq,
        packet::Payload::LeaveVoiceReq(LeaveVoiceRequest {}),
        None,
    )
}

/// What a join sends, in order: when switching, our LEAVE to every
/// community; then our mute / deafen to every community; then the JOIN and
/// the MLS group's GroupInfo request on the target's connection. The server
/// forgets mute / deafen on a leave and, out of a channel, only records them,
/// so the JOIN's roster already shows them (sent after it, others saw a muted
/// user unmuted for a moment). The GroupInfo request rides right behind the
/// JOIN: the server answers it only for a member of the channel.
fn join_outbox(
    connections: &[tokio::sync::mpsc::Sender<Vec<u8>>],
    join_tx: &tokio::sync::mpsc::Sender<Vec<u8>>,
    channel_id: &str,
    join_data: Vec<u8>,
    switching: bool,
    is_muted: bool,
    is_deafened: bool,
) -> Vec<(tokio::sync::mpsc::Sender<Vec<u8>>, Vec<u8>)> {
    let mut out = Vec::new();
    if switching {
        for tx in connections {
            out.push((tx.clone(), leave_voice_packet()));
        }
    }
    if is_muted || is_deafened {
        let clip_opt_out = crate::media::clip::suppress_my_voice_in_others_clips();
        for tx in connections {
            let data = build_packet(
                packet::Type::VoiceStateNotify,
                packet::Payload::VoiceStateNotify(VoiceStateNotify {
                    is_muted,
                    is_deafened,
                    clip_opt_out,
                }),
                None,
            );
            out.push((tx.clone(), data));
        }
    }
    out.push((join_tx.clone(), join_data));
    out.push((join_tx.clone(), crate::e2ee::group::group_info_request(channel_id)));
    out
}

pub async fn join_voice_channel(args: JoinVoiceChannelArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let JoinVoiceChannelArgs {
            server_id,
            channel_id,
            voice_bitrate_kbps,
        } = args;

        let bitrate_bps = match voice_bitrate_kbps {
            Some(k) if k > 0 => k * 1000,
            _ => crate::media::codec::OpusEncoder::DEFAULT_BITRATE_BPS,
        };

        let state_arc = state::shared();

        // The whole switch under one lock acquisition, so no other command sees
        // it half done. The server hears first: the JOIN goes out before the new
        // engine and MLS group start, so everyone sees us move without waiting
        // for them, and the group's handshake is under way while the engine
        // starts. (Started first, they held the JOIN back: two DNS lookups, the
        // engine's threads, the group setup.) The old engine's thread joins run
        // off this worker.
        let mut s = state_arc.lock().await;

        // A DM call owns the single VoiceEngine; the renderer hangs up
        // (call_end) before joining a channel. Refuse rather than silently
        // stealing the engine from under the call.
        if s.active_call.is_some() {
            return Err(CoreError::other("Hang up the call first"));
        }

        // Everything that can refuse the join, before the old session is touched.
        let client = s
            .communities
            .get(&server_id)
            .ok_or_else(|| CoreError::other(format!("Not connected to community {}", server_id)))?;
        let join_tx = client
            .connection_write_tx()
            .ok_or_else(|| CoreError::other("Community connection lost"))?;
        let host = client.host.clone();
        let port = client.port;
        // The UDP key is the tail of the token this connection authenticated
        // with, not of a later refresh.
        let udp_jwt = client.auth_jwt.clone();
        // The codec toggles and the saved audio devices. The devices let the
        // pipeline start on them instead of on the system defaults and then
        // hot-swapping; unset, `build_*_stream` tries the OS default, and
        // `get_default_device` falls back to the first device there is.
        let settings = config::load()
            .map_err(CoreError::other)?
            .settings;
        // Plan C: ship encode + decode caps with the join request so the
        // server can drive watch-button gating and the LCD picker. Both
        // encode + decode caps come from the renderer's WebCodecs probes
        // (PR8 — FFmpeg-in-Rust encoding was removed). User toggles for
        // AV1/H.265 are applied here so peers don't see a codec we
        // refuse to encode with.
        let encode_caps_filtered: Vec<_> = s
            .encoder_caps
            .iter()
            .filter(|c| match c.codec {
                CodecKind::Av1 => settings.use_av1,
                CodecKind::H265 => settings.use_h265,
                _ => true,
            })
            .cloned()
            .collect();
        let capabilities =
            caps::build_client_capabilities(&encode_caps_filtered, &s.decoder_caps);
        let join_data = build_packet(
            packet::Type::JoinVoiceReq,
            packet::Payload::JoinVoiceReq(JoinVoiceRequest {
                channel_id: channel_id.clone(),
                capabilities: Some(capabilities),
                clip_opt_out: crate::media::clip::suppress_my_voice_in_others_clips(),
            }),
            None,
        );
        // Strict E2EE: community voice is MLS-encrypted, so this device needs
        // its identity keys loaded. The renderer checks first and opens the
        // set-up / unlock prompt; this is the backstop.
        if s.e2ee.status != crate::e2ee::session::Status::Ready {
            return Err(CoreError::other(
                "Set up encryption (Settings → Privacy) to join voice channels",
            ));
        }
        let uid = s.uid;
        if uid <= 0 {
            return Err(CoreError::other("Not signed in"));
        }
        let identity = s
            .e2ee
            .store
            .as_ref()
            .and_then(|st| st.current())
            .cloned()
            .ok_or_else(|| CoreError::other("Encryption keys not loaded"))?;

        // The old session ends here. Forget its watches now (not in the
        // deferred engine stop) so they can't wipe the new channel's; its MLS
        // group driver goes with it.
        let switching = s.voice_engine.is_some();
        if switching {
            crate::media::watched_streams_clear();
            crate::media::clip::recorder().clear_channel_switch(s.video_engine.is_some());
        }
        stop_voice_engine_background(s.voice_engine.take());
        s.voice_mls = None;
        s.connected_voice_server = None;
        s.connected_voice_channel = None;
        crate::media::voice_gate::set_whisper_has_targets(false);
        crate::api::annotations::set_p2p_udp_transport(None);
        crate::api::annotations::set_community_transport(None);

        // Our mute / deafen, as the engine below will be handed them
        // (deafening mutes too: `MicState::muted`).
        let is_muted = s.voice_mic.muted();
        let is_deafened = s.voice_mic.deafened();

        let connections: Vec<_> = s
            .communities
            .values()
            .filter_map(|c| c.connection_write_tx())
            .collect();
        let outbox = join_outbox(&connections, &join_tx, &channel_id, join_data, switching, is_muted, is_deafened);
        let join_at = outbox.len() - 2;
        for (i, (tx, data)) in outbox.into_iter().enumerate() {
            let sent = send_raw(&tx, data).await;
            if i == join_at {
                sent.map_err(CoreError::other)?;
            }
        }

        // The server lists us in the channel now. The MLS group for it joins
        // (or creates) on the GroupInfo already requested and feeds epoch keys
        // into `ring` — the engine sends nothing until the first epoch lands.
        // Media keys are per sender, named by uid (the media identity).
        let ring = crate::media::frame_crypto::new_shared(&uid.to_string());
        let ring_for_ann = ring.clone();
        let started = crate::e2ee::group::start(
            state_arc.clone(),
            server_id.clone(),
            channel_id.clone(),
            uid,
            &identity,
            join_tx.clone(),
            ring.clone(),
            true,
        )
        .and_then(|handle| {
            VoiceEngine::start(
                &host,
                port,
                &udp_jwt,
                bitrate_bps,
                settings.input_device.clone(),
                settings.output_device.clone(),
                settings.studio_mode,
                ring,
            )
            .map(|engine| (handle, engine))
        });
        let (handle, mut engine) = match started {
            Ok(x) => x,
            Err(e) => {
                // Take the JOIN back, or everyone keeps seeing us in a channel
                // we have no session for.
                drop(s);
                let _ = send_raw(&join_tx, leave_voice_packet()).await;
                return Err(CoreError::other(e));
            }
        };
        s.voice_mls = Some(handle);

        // The user's mute and deafen carry across voice sessions.
        engine.set_mic(s.voice_mic);
        crate::remote_input::set_udp_transport(Some(engine.remote_input_transport()));
        crate::api::annotations::set_community_transport(Some((
            server_id.clone(),
            uid,
            ring_for_ann,
            join_tx,
        )));

        s.voice_engine = Some(engine);
        s.connected_voice_server = Some(server_id);
        s.connected_voice_channel = Some(channel_id);
        drop(s);

        events::emit_voice_state_changed(is_muted, is_deafened);
        Ok(())
    })
    .await
}

pub async fn leave_voice_channel() -> Result<(), CoreError> {
    crate::rt::run(async move {
        crate::plugin_sideband::clear_snapshots();
        let state_arc = state::shared();

        let (old_voice, leave_sends, is_muted, is_deafened) = {
            let mut s = state_arc.lock().await;

            let mut leave_sends: Vec<(tokio::sync::mpsc::Sender<Vec<u8>>, Vec<u8>)> = Vec::new();
            for client in s.communities.values() {
                if let Some(tx) = client.connection_write_tx() {
                    let data = build_packet(
                        packet::Type::LeaveVoiceReq,
                        packet::Payload::LeaveVoiceReq(LeaveVoiceRequest {}),
                        None,
                    );
                    leave_sends.push((tx, data));
                }
            }

            // The MLS group driver goes with the session (the others remove
            // our leaf once the server drops us from the roster).
            s.voice_mls = None;

            // The mute and deafen stay with the core's record for the next session.
            let is_muted = s.voice_mic.muted();
            let is_deafened = s.voice_mic.deafened();

            crate::media::watched_streams_clear();
            crate::media::voice_gate::set_whisper_has_targets(false);
            crate::media::clip::recorder().clear_session();
            crate::media::frame_crypto::clear_clip_epoch_archive();
            crate::remote_input::set_udp_transport(None);
            crate::api::annotations::set_community_transport(None);
            let old_voice = s.voice_engine.take();
            s.connected_voice_server = None;
            s.connected_voice_channel = None;

            (old_voice, leave_sends, is_muted, is_deafened)
        };

        stop_voice_engine_background(old_voice);

        for (tx, data) in leave_sends {
            let _ = send_raw(&tx, data).await;
        }

        events::emit_voice_state_changed(is_muted, is_deafened);
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetWhisperTargetsArgs {
    pub target_uids: Vec<i64>,
}

/// Update the in-session whisper target list on the connected community server
/// and mirror its non-empty state into `voice_gate` for zero-latency UDP routing.
pub async fn set_whisper_targets(args: SetWhisperTargetsArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let send_pair = {
            let s = state_arc.lock().await;
            let self_uid = s.uid;
            let mut targets: Vec<i64> = args
                .target_uids
                .into_iter()
                .filter(|&u| u > 0 && u != self_uid)
                .collect();
            targets.sort_unstable();
            targets.dedup();
            targets.truncate(128);
            let in_community_voice = s.connected_voice_server.is_some() && s.connected_voice_channel.is_some();
            crate::media::voice_gate::set_whisper_has_targets(in_community_voice && !targets.is_empty());
            s.connected_voice_server
                .as_ref()
                .and_then(|sid| s.communities.get(sid))
                .and_then(|c| c.connection_write_tx())
                .map(|tx| {
                    let data = build_packet(
                        packet::Type::WhisperListUpdate,
                        packet::Payload::WhisperListUpdate(WhisperListUpdate { target_uids: targets }),
                        None,
                    );
                    (tx, data)
                })
        };
        if let Some((tx, data)) = send_pair {
            let _ = send_raw(&tx, data).await;
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetVoiceFrequencyArgs {
    pub frequency: u8,
}

/// Switch the local user's active voice channel frequency (0..=9) on the
/// connected community server without touching the MLS group or audio pipeline.
pub async fn set_voice_frequency(args: SetVoiceFrequencyArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let freq = args.frequency.min(9);
        let state_arc = state::shared();
        let send_pair = {
            let s = state_arc.lock().await;
            let in_community_voice =
                s.connected_voice_server.is_some() && s.connected_voice_channel.is_some();
            if !in_community_voice {
                None
            } else {
                s.connected_voice_server
                    .as_ref()
                    .and_then(|sid| s.communities.get(sid))
                    .and_then(|c| c.connection_write_tx())
                    .map(|tx| {
                        let data = build_packet(
                            packet::Type::VoiceFrequencyUpdate,
                            packet::Payload::VoiceFrequencyUpdate(VoiceFrequencyUpdate {
                                frequency: freq as u32,
                            }),
                            None,
                        );
                        (tx, data)
                    })
            }
        };
        if let Some((tx, data)) = send_pair {
            let _ = send_raw(&tx, data).await;
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetVoiceMuteArgs {
    pub muted: bool,
}

/// One change of the microphone's mute or deafen: made on the core's record
/// (`media::mic_state`), with or without an engine, and the running engine
/// handed the result whole. Called under the state's lock: the pipeline gets
/// the changes in the order they were made, and what the client is told is
/// what it does. The new state.
pub(crate) fn change_mic(s: &mut state::AppState, change: impl FnOnce(&mut crate::media::mic_state::MicState)) -> crate::media::mic_state::MicState {
    change(&mut s.voice_mic);
    let mic = s.voice_mic;
    if let Some(engine) = s.voice_engine.as_mut() {
        engine.set_mic(mic);
    }
    mic
}

pub async fn set_voice_mute(args: SetVoiceMuteArgs) -> Result<(), CoreError> {
    announce_mic_change(move |m| m.set_mute(args.muted)).await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetVoiceDeafenArgs {
    pub deafened: bool,
}

pub async fn set_voice_deafen(args: SetVoiceDeafenArgs) -> Result<(), CoreError> {
    announce_mic_change(move |m| m.set_deafen(args.deafened)).await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetVoiceMicArgs {
    /// The mute the user chooses (also kept while deafened, for the undeafen).
    pub muted: bool,
    pub deafened: bool,
}

/// Mute and deafen in one change (audit 2, L-7): the mic button pressed while deafened
/// undeafens and unmutes (Discord's rule). Sent as `set_voice_deafen` and `set_voice_mute`,
/// those were two tasks that announced their states after letting the state's lock go: with
/// the mute chosen before the deafen, the client and the channel were told "muted, not
/// deafened" in between, and in the other order of the two announcements that was the last
/// thing they heard while the microphone was live. One change is one announcement.
pub async fn set_voice_mic(args: SetVoiceMicArgs) -> Result<(), CoreError> {
    announce_mic_change(move |m| {
        m.set_deafen(args.deafened);
        m.set_mute(args.muted);
    })
    .await
}

/// Persist the user's mute/deafen switches to `config.json` so they survive restarts.
/// No-op when `BootConfig` hasn't been initialized (unit tests).
fn persist_mic_state(mic: crate::media::mic_state::MicState) {
    if state::boot_opt().is_none() {
        return;
    }
    let self_muted = mic.muted_before_deafen();
    let self_deafened = mic.deafened();
    if let Err(e) = config::update_settings(|s| {
        if s.self_muted == self_muted && s.self_deafened == self_deafened {
            return false;
        }
        s.self_muted = self_muted;
        s.self_deafened = self_deafened;
        true
    }) {
        log::warn!("[voice] failed to persist mute/deafen state: {e}");
    }
}

/// One change of the record (`change_mic`), then its result to every community
/// (`VOICE_STATE_NOTIFY`) and to the client (`voice_state_changed`).
async fn announce_mic_change(change: impl FnOnce(&mut crate::media::mic_state::MicState) + Send + 'static) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let mut s = state_arc.lock().await;
        let mic = change_mic(&mut s, change);
        persist_mic_state(mic);
        let (is_muted, is_deafened) = (mic.muted(), mic.deafened());

        let clip_opt_out = crate::media::clip::suppress_my_voice_in_others_clips();
        let mut notify_sends: Vec<(tokio::sync::mpsc::Sender<Vec<u8>>, Vec<u8>)> = Vec::new();
        for client in s.communities.values() {
            if let Some(tx) = client.connection_write_tx() {
                let data = build_packet(
                    packet::Type::VoiceStateNotify,
                    packet::Payload::VoiceStateNotify(VoiceStateNotify {
                        is_muted,
                        is_deafened,
                        clip_opt_out,
                    }),
                    None,
                );
                notify_sends.push((tx, data));
            }
        }
        drop(s);

        for (tx, data) in notify_sends {
            let _ = send_raw(&tx, data).await;
        }
        events::emit_voice_state_changed(is_muted, is_deafened);
        Ok(())
    })
    .await
}

/// Immediately sync the current voice clip opt-out flag (`!allow_my_voice`) to all
/// connected community servers so opting out mid-session purges server DVR buffers.
pub async fn sync_clip_opt_out() -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let notify_sends = {
            let s = state_arc.lock().await;
            let (is_muted, is_deafened) = (s.voice_mic.muted(), s.voice_mic.deafened());
            let clip_opt_out = crate::media::clip::suppress_my_voice_in_others_clips();
            let mut out = Vec::new();
            for client in s.communities.values() {
                if let Some(tx) = client.connection_write_tx() {
                    let data = build_packet(
                        packet::Type::VoiceStateNotify,
                        packet::Payload::VoiceStateNotify(VoiceStateNotify {
                            is_muted,
                            is_deafened,
                            clip_opt_out,
                        }),
                        None,
                    );
                    out.push((tx, data));
                }
            }
            out
        };
        for (tx, data) in notify_sends {
            let _ = send_raw(&tx, data).await;
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetVoiceThresholdArgs {
    pub threshold_db: f64,
}

pub async fn set_voice_threshold(args: SetVoiceThresholdArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_voice_threshold(args.threshold_db as f32);
            Ok(())
        } else {
            Err(CoreError::other("Not in a voice channel"))
        }
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetVoiceBitrateArgs {
    /// Channel bitrate in kbps; 0 = client default. Called by the
    /// renderer when the connected channel's bitrate changes mid-call
    /// (channel_updated broadcast) so the running encoder adapts
    /// without a rejoin.
    pub bitrate_kbps: i32,
}

pub async fn set_voice_bitrate(args: SetVoiceBitrateArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let bps = if args.bitrate_kbps > 0 {
            args.bitrate_kbps * 1000
        } else {
            crate::media::codec::OpusEncoder::DEFAULT_BITRATE_BPS
        };
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_voice_bitrate(bps);
            Ok(())
        } else {
            Err(CoreError::other("Not in a voice channel"))
        }
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetStreamVolumeArgs {
    pub volume: f64,
}

pub async fn set_stream_volume(args: SetStreamVolumeArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_stream_volume((args.volume as f32).max(0.0));
            Ok(())
        } else {
            Err(CoreError::other("Not in a voice channel"))
        }
    })
    .await
}

/// Smoothly silence (or restore) live `STREAM_AUDIO` for one remote streamer
/// while the viewer is actively rewound on that stream. Live voice chat and
/// other streams continue uninterrupted.
pub fn set_stream_audio_suppressed(streamer_uid: Option<i64>) {
    crate::media::set_stream_audio_suppressed(streamer_uid);
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetStreamStereoArgs {
    pub enabled: bool,
}

pub async fn set_stream_stereo(args: SetStreamStereoArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_stream_stereo(args.enabled);
            Ok(())
        } else {
            Err(CoreError::other("Not in a voice channel"))
        }
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetUserVolumeArgs {
    /// The speaker's uid: the media plane names senders by uid.
    pub uid: i64,
    pub gain: f64,
}

pub async fn set_user_volume(args: SetUserVolumeArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_user_volume(args.uid.to_string(), (args.gain as f32).max(0.0));
            Ok(())
        } else {
            Err(CoreError::other("Not in a voice channel"))
        }
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetAecEnabledArgs {
    pub enabled: bool,
}

pub async fn set_aec_enabled(args: SetAecEnabledArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_aec_enabled(args.enabled);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetNoiseSuppressionLevelArgs {
    pub level: u8,
}

pub async fn set_noise_suppression_level(args: SetNoiseSuppressionLevelArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_noise_suppression_level(args.level);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetAgcEnabledArgs {
    pub enabled: bool,
}

pub async fn set_agc_enabled(args: SetAgcEnabledArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_agc_enabled(args.enabled);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetMicLoopbackArgs {
    pub enabled: bool,
}

pub async fn set_mic_loopback(args: SetMicLoopbackArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_mic_loopback(args.enabled);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetAutoSensitivityArgs {
    pub enabled: bool,
}

pub async fn set_auto_sensitivity(args: SetAutoSensitivityArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_auto_sensitivity(args.enabled);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetStudioModeArgs {
    pub enabled: bool,
}

pub async fn set_studio_mode(args: SetStudioModeArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_studio_mode(args.enabled);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetSpatialAudioEnabledArgs {
    pub enabled: bool,
}

pub async fn set_spatial_audio_enabled(args: SetSpatialAudioEnabledArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_spatial_audio_enabled(args.enabled);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetSpatialIgnoreStudioModeArgs {
    pub ignore: bool,
}

pub async fn set_spatial_ignore_studio_mode(args: SetSpatialIgnoreStudioModeArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_spatial_ignore_studio_mode(args.ignore);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetUserSpatialPositionArgs {
    pub uid: i64,
    pub x: f32,
    pub y: f32,
}

pub async fn set_user_spatial_position(args: SetUserSpatialPositionArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            let [x, y] = crate::media::spatial::clamp_position(args.x, args.y);
            engine.set_user_spatial_position(args.uid.to_string(), x, y);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetInputVolumeArgs {
    pub gain: f64,
}

pub async fn set_input_volume(args: SetInputVolumeArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_input_volume((args.gain as f32).clamp(0.0, 2.0));
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetOutputVolumeArgs {
    pub gain: f64,
}

pub async fn set_output_volume(args: SetOutputVolumeArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_output_volume((args.gain as f32).clamp(0.0, 2.0));
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetStreamDuckingArgs {
    pub enabled: bool,
    pub amount: u8,
}

pub async fn set_stream_ducking(args: SetStreamDuckingArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_stream_ducking(args.enabled, args.amount.min(100));
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetInputDeviceArgs {
    /// `None` falls back to the system default.
    pub name: Option<String>,
}

pub async fn set_input_device(args: SetInputDeviceArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_input_device(args.name);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetSecondaryInputArgs {
    pub enabled: bool,
    pub device: Option<String>,
}

pub async fn set_secondary_input(args: SetSecondaryInputArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_secondary_input(args.enabled, args.device);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetSecondaryInputDeviceArgs {
    pub name: Option<String>,
}

pub async fn set_secondary_input_device(args: SetSecondaryInputDeviceArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_secondary_input_device(args.name);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetSecondaryInputVolumeArgs {
    pub gain: f64,
}

pub async fn set_secondary_input_volume(args: SetSecondaryInputVolumeArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_secondary_input_volume(args.gain.clamp(0.0, 2.0) as f32);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetSecondaryInputProcessingArgs {
    pub enabled: bool,
}

pub async fn set_secondary_input_processing(args: SetSecondaryInputProcessingArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_secondary_input_processing(args.enabled);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetOutputDeviceArgs {
    pub name: Option<String>,
}

pub async fn set_output_device(args: SetOutputDeviceArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_output_device(args.name);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetSeparateStreamOutputArgs {
    pub enabled: bool,
    pub device: Option<String>,
}

pub async fn set_separate_stream_output(args: SetSeparateStreamOutputArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_separate_stream_output(args.enabled, args.device);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetStreamOutputDeviceArgs {
    pub name: Option<String>,
}

pub async fn set_stream_output_device(args: SetStreamOutputDeviceArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        if let Some(ref engine) = s.voice_engine {
            engine.set_stream_output_device(args.name);
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetInputLevelReportingArgs {
    pub enabled: bool,
}

/// Gate the `voice_input_level` event (~16 Hz while in voice). Only the
/// Settings → Audio meter listens, so it switches reporting on while
/// mounted and off on unmount; default off. Sync: one atomic store.
pub fn set_input_level_reporting(args: SetInputLevelReportingArgs) {
    events::set_input_level_reporting(args.enabled);
}

// ─── Called by the community read loop ──────────────────────────────

/// A moderator moved us (VOICE_FORCE_NOTIFY{MOVED}): the server already
/// switched our session, so the engine (UDP sockets, audio) keeps running
/// and only the MLS group follows — a driver left on the old channel never
/// joins the new one's group, and nobody there can open our media. Called
/// from the community read loop, before any packet for the new channel.
/// Returns the new group's command channel so the caller can seed the roster.
pub(crate) fn rebind_voice_group(
    s: &mut state::AppState,
    state_arc: std::sync::Arc<tokio::sync::Mutex<state::AppState>>,
    server_id: &str,
    channel_id: &str,
) -> Result<Option<tokio::sync::mpsc::UnboundedSender<crate::e2ee::group::GroupCmd>>, String> {
    if s.voice_engine.is_none() || s.connected_voice_server.as_deref() != Some(server_id) {
        return Ok(None);
    }
    if s.connected_voice_channel.as_deref() == Some(channel_id) {
        return Ok(None);
    }
    // The engine's pipelines hold this ring; keep the instance, drop the
    // old group's keys so nothing is sealed until the new epoch lands.
    let Some(old) = s.voice_mls.take() else {
        return Err("no voice encryption group to move".into());
    };
    let ring = old.ring.clone();
    drop(old);
    s.connected_voice_channel = Some(channel_id.to_string());
    // The server dropped our watches with the old channel.
    crate::media::watched_streams_clear();
    crate::media::clip::recorder().clear_channel_switch(s.video_engine.is_some());
    crate::media::frame_crypto::clear_clip_epoch_archive();
    if s.uid <= 0 {
        return Err("Not signed in".into());
    }
    ring.store(std::sync::Arc::new(crate::media::frame_crypto::KeyRing::empty(&s.uid.to_string())));
    let identity = s
        .e2ee
        .store
        .as_ref()
        .and_then(|st| st.current())
        .cloned()
        .ok_or("Encryption keys not loaded")?;
    let client = s
        .communities
        .get(server_id)
        .ok_or_else(|| format!("Not connected to community {server_id}"))?;
    let write_tx = client.connection_write_tx().ok_or("Community connection lost")?;
    let handle = crate::e2ee::group::start(
        state_arc,
        server_id.to_string(),
        channel_id.to_string(),
        s.uid,
        &identity,
        write_tx,
        ring,
        false,
    )?;
    let tx = handle.tx.clone();
    s.voice_mls = Some(handle);
    Ok(Some(tx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    fn kinds(rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>) -> Vec<packet::Type> {
        let mut out = Vec::new();
        while let Ok(data) = rx.try_recv() {
            let p = Packet::decode(data.as_slice()).expect("a packet");
            out.push(packet::Type::try_from(p.r#type).expect("a known type"));
        }
        out
    }

    fn send_all(outbox: Vec<(tokio::sync::mpsc::Sender<Vec<u8>>, Vec<u8>)>) {
        for (tx, data) in outbox {
            tx.try_send(data).expect("room in the test channel");
        }
    }

    /// A muted switch from one community's channel to another's: each
    /// connection hears LEAVE before the mute, and the target hears both
    /// before its JOIN, with the GroupInfo request right behind the JOIN.
    #[test]
    fn a_switch_leaves_then_mutes_then_joins() {
        let (old_tx, mut old_rx) = tokio::sync::mpsc::channel(16);
        let (target_tx, mut target_rx) = tokio::sync::mpsc::channel(16);
        let join = build_packet(
            packet::Type::JoinVoiceReq,
            packet::Payload::JoinVoiceReq(JoinVoiceRequest { channel_id: "lounge".into(), capabilities: None, clip_opt_out: false }),
            None,
        );
        let connections = vec![old_tx, target_tx.clone()];
        send_all(join_outbox(&connections, &target_tx, "lounge", join, true, true, false));
        use packet::Type::*;
        assert_eq!(kinds(&mut old_rx), vec![LeaveVoiceReq, VoiceStateNotify]);
        assert_eq!(
            kinds(&mut target_rx),
            vec![LeaveVoiceReq, VoiceStateNotify, JoinVoiceReq, MlsGroupInfoReq]
        );
    }

    /// Audit 2, L-7: the mic button while deafened, the mute chosen before the
    /// deafen. As two calls (the undeafen, then the unmute) the client and the
    /// channel were told "muted, not deafened" in between: the user panel's mic
    /// flicked to muted with the headphones on, and the two announcements went
    /// out after the state's lock was released, so in the other order "muted"
    /// was the last word while the microphone was live. `set_voice_mic` is one
    /// change and one announcement, and the record ends where the two calls end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unmuting_while_deafened_is_one_change_and_one_announcement() {
        use crate::events::{testing, CoreEvent};
        use crate::media::mic_state::MicState;
        crate::state::init();
        testing::install_recording_sink();
        let told = || -> Vec<(bool, bool)> {
            testing::take_events(|e| matches!(e, CoreEvent::VoiceStateChanged(_)))
                .into_iter()
                .filter_map(|e| match e {
                    CoreEvent::VoiceStateChanged(p) => Some((p.is_muted, p.is_deafened)),
                    _ => None,
                })
                .collect()
        };
        let deafened_with_a_chosen_mute = MicState::from_parts(true, true, true);
        let state = crate::state::shared();
        // No engine: the record and what is announced are the same with one.
        assert!(state.lock().await.voice_engine.is_none());

        // The two calls the button made, in the order it made them.
        state.lock().await.voice_mic = deafened_with_a_chosen_mute;
        told();
        set_voice_deafen(SetVoiceDeafenArgs { deafened: false }).await.unwrap();
        set_voice_mute(SetVoiceMuteArgs { muted: false }).await.unwrap();
        let two = told();
        let after_two = state.lock().await.voice_mic;
        assert_eq!(two, [(true, false), (false, false)], "the in-between state was announced");

        // One call.
        state.lock().await.voice_mic = deafened_with_a_chosen_mute;
        told();
        set_voice_mic(SetVoiceMicArgs { muted: false, deafened: false }).await.unwrap();
        assert_eq!(told(), [(false, false)], "one announcement, of the end state");
        assert_eq!(state.lock().await.voice_mic, after_two, "the record ends where the two calls ended");
        assert!(!after_two.muted() && !after_two.deafened());

        // Every start and end the button and a hotkey can meet: the one call lands on the
        // record the two calls land on, in either order, with one announcement.
        for (muted, deafened, kept) in [(false, false, false), (true, false, true), (true, true, false), (true, true, true)] {
            for (to_mute, to_deafen) in [(false, false), (true, false), (false, true), (true, true)] {
                let start = MicState::from_parts(muted, deafened, kept);
                let mut a = start;
                a.set_deafen(to_deafen);
                a.set_mute(to_mute);
                let mut b = start;
                b.set_mute(to_mute);
                b.set_deafen(to_deafen);
                assert_eq!(a, b, "the two orders differ from {start:?}");
                state.lock().await.voice_mic = start;
                told();
                set_voice_mic(SetVoiceMicArgs { muted: to_mute, deafened: to_deafen }).await.unwrap();
                assert_eq!(state.lock().await.voice_mic, a);
                assert_eq!(told(), [(a.muted(), a.deafened())]);
            }
        }
        state.lock().await.voice_mic = MicState::default();
    }

    /// A first join, unmuted: no LEAVE, no state, just the JOIN and the
    /// GroupInfo request (for the channel joined).
    #[test]
    fn a_first_join_sends_only_the_join() {
        let (target_tx, mut target_rx) = tokio::sync::mpsc::channel(16);
        let join = build_packet(
            packet::Type::JoinVoiceReq,
            packet::Payload::JoinVoiceReq(JoinVoiceRequest { channel_id: "lounge".into(), capabilities: None, clip_opt_out: false }),
            None,
        );
        let outbox = join_outbox(&[target_tx.clone()], &target_tx, "lounge", join, false, false, false);
        let info = outbox.last().map(|(_, d)| Packet::decode(d.as_slice()).unwrap());
        match info.and_then(|p| p.payload) {
            Some(packet::Payload::MlsGroupInfoReq(r)) => assert_eq!(r.channel_id, "lounge"),
            other => panic!("expected a GroupInfo request, got {other:?}"),
        }
        send_all(outbox);
        assert_eq!(kinds(&mut target_rx), vec![packet::Type::JoinVoiceReq, packet::Type::MlsGroupInfoReq]);
    }
}
