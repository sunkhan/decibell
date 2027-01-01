//! Voice and streams: joining, leaving, switching, mute / deafen, per-user volume, the
//! audio settings, watching streams, Go Live, codec probes (`features/voice/voiceActions.ts`,
//! `streaming/joinVoiceChannel.ts`, `streaming/applyVoicePrefs.ts`, `streaming/streamEnded.ts`,
//! `stage/streamActions.ts`, `userGain.ts`, `streamAudioFilter.ts`, `useStreamThumbnails.ts`,
//! `CaptureSourcePicker.tsx`'s Go Live, `codecSettingsStore.ts`, `encoderProbe.ts`,
//! `voiceStore.enterChannel` / `disconnect`).

use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;

use decibell_core::api::{self, CoreError};
use futures::future::LocalBoxFuture;
use gpui::{App, AsyncApp, SharedString, Task};

use crate::Model;
use crate::call::call;
use crate::error::UiError;
use crate::ids::{ChannelId, ServerId, Uid};
use crate::live::voice::codecs::{self, CodecCap, DecodeReport, EncoderCap, VideoCodec};
use crate::live::voice::devices::{AudioDevice, DeviceList, StreamAudioApp};
use crate::live::voice::gain;
use crate::live::voice::go_live::{StreamAudioMode, StreamSettings, normalize_app_id};
use crate::live::voice::rosters::{VoiceKey, VoiceUserState};
use crate::live::voice::session::Participant;
use crate::live::voice::streams::{LiveStream, OwnStreamPhase};
use crate::live::Sound;
use crate::stores::navigation::ActiveView;
use crate::stores::permissions::{has_bits, perm};

/// Run a core call from async code: "not running" instead of calling into a core that
/// was never started (the core panics on a call before `init`).
pub(crate) async fn core<T>(request: impl Future<Output = Result<T, CoreError>>) -> Result<T, UiError> {
    if !crate::core::is_running() {
        return Err(UiError::not_running());
    }
    request.await.map_err(UiError::from)
}

/// A fire-and-forget core call whose failure is only logged (`.catch(console.error)`).
pub(crate) fn fire(what: &'static str, request: impl Future<Output = Result<(), CoreError>> + 'static, cx: &mut App) {
    call(cx, request, move |result, _| {
        if let Err(e) = result {
            log::debug!("{what}: {e}");
        }
    });
}

fn model(cx: &App) -> Option<Model> {
    cx.try_global::<Model>().cloned()
}

pub(crate) fn play(model: &Model, sound: Sound, cx: &mut App) {
    model.live.cues.update(cx, |c, cx| c.play(sound, cx));
}

// ── Wiring the stores to the core ───────────────────────────────────────────

/// `InputLevel`'s switch: the core's `voice_input_level` reporting.
pub(crate) fn set_level_reporting(on: bool) {
    api::voice::set_input_level_reporting(api::voice::SetInputLevelReportingArgs { enabled: on });
}

/// `AudioDevices`' switch: the core's device notifications (`audio_devices_changed`, from
/// the platform's own; its listener thread exists only while they are on). Nothing to
/// switch without a core (screens drawn from fixtures).
pub(crate) fn watch_audio_devices(on: bool) -> bool {
    if !crate::core::is_running() {
        return false;
    }
    api::audio::watch_devices(on);
    true
}

pub use api::audio::{
    DEFAULT_COMMUNICATIONS_DEVICE, DefaultOutputWatch, DefaultRole, followed_default_role,
};

/// Watch OS default output device changes (Windows / macOS; `None` on Linux or when the core
/// is not running, e.g. fixture screens). Drop the returned handle to stop watching.
pub fn watch_default_output(
    on_change: impl Fn(DefaultRole) + Send + Sync + 'static,
) -> Option<DefaultOutputWatch> {
    if !crate::core::is_running() {
        return None;
    }
    api::audio::watch_default_output(on_change)
}

pub(crate) fn list_audio_devices() -> LocalBoxFuture<'static, Result<DeviceList, UiError>> {
    Box::pin(async {
        let list = core(api::settings::list_audio_devices()).await?;
        let map = |d: api::settings::AudioDevice| AudioDevice { name: d.name.into(), label: d.label.into() };
        Ok((list.inputs.into_iter().map(map).collect(), list.outputs.into_iter().map(map).collect()))
    })
}

pub(crate) fn list_stream_audio_apps(
    source_id: Option<String>,
) -> LocalBoxFuture<'static, Result<(bool, Vec<StreamAudioApp>), UiError>> {
    Box::pin(async move {
        let list = core(api::stream_audio::list_stream_audio_apps(api::stream_audio::ListStreamAudioAppsArgs { source_id })).await?;
        let apps = list
            .apps
            .into_iter()
            .map(|a| StreamAudioApp { id: a.id.into(), name: a.name.into(), active: a.active, owns_window_source: a.owns_window_source })
            .collect();
        Ok((list.supported, apps))
    })
}

// ── The session ─────────────────────────────────────────────────────────────

/// Make `(server, channel)` the connected channel (`voiceStore.enterChannel`): a join, a
/// switch, or a moderator's move. The old channel's session state (MLS state, speaking
/// rings) goes and the participants are seeded from the channel's roster in the same
/// update, so nothing of the old channel shows under the new one. `optimistic` (our own
/// join or switch) also shows us in the new channel and out of the old one before the
/// server's broadcasts do, `suppressed` being our no-SPEAK badge meanwhile.
pub fn enter_channel(model: &Model, key: VoiceKey, optimistic: bool, suppressed: bool, cx: &mut App) {
    let me = model.auth.read(cx).uid;
    let voice = model.live.voice.clone();
    let (from, muted, deafened) = {
        let s = voice.session.read(cx);
        (s.connected(), s.muted, s.deafened)
    };
    let changed = from.as_ref() != Some(&key);
    // Smart join default (mirrors community server): if existing members in `key` are all
    // on the same frequency, predict that frequency optimistically; otherwise default to 0.
    let join_frequency = if changed {
        voice
            .rosters
            .read(cx)
            .channel(&key)
            .map(|ch| {
                let mut common: Option<u8> = None;
                for &uid in &ch.roster {
                    if uid == me {
                        continue;
                    }
                    let f = ch.state(uid).frequency;
                    match common {
                        None => common = Some(f),
                        Some(prev) if prev != f => return 0,
                        _ => {}
                    }
                }
                common.unwrap_or(0)
            })
            .unwrap_or(0)
    } else {
        voice.session.read(cx).frequency
    };
    if optimistic && changed && me > 0 {
        // A moderator's mute / deafen is the member's: it follows us.
        let was = from.as_ref().and_then(|f| voice.rosters.read(cx).channel(f).and_then(|c| c.states.get(&me).copied()));
        let self_state = VoiceUserState {
            muted,
            deafened,
            server_muted: was.is_some_and(|w| w.server_muted),
            server_deafened: was.is_some_and(|w| w.server_deafened),
            suppressed,
            frequency: join_frequency,
        };
        let now = cx.background_executor().now();
        voice.rosters.update(cx, |r, cx| r.queue_switch(from.as_ref(), &key, me, self_state, now, cx));
    }
    voice.session.update(cx, |s, cx| {
        s.enter(&key, join_frequency, cx);
        // The join / leave and stream sounds compare against the new channel from here.
        s.prev_participants = None;
        s.prev_stream_owners = None;
    });
    seed_participants(model, &key, cx);
    if changed {
        // Speaking rings come from the engine: a new one starts silent; one that carries
        // on through a move doesn't announce us again while we talk.
        let keep = (!optimistic && me > 0).then_some(me);
        voice.speaking.update(cx, |s, cx| s.reset(keep, cx));
        if optimistic {
            voice.whisper_list.update(cx, |w, cx| w.clear(cx));
        }
        voice.thumbnails.update(cx, |t, _| t.requested.clear());
    }
    let roster: HashSet<Uid> = voice.rosters.read(cx).roster(&key).iter().copied().collect();
    let owners: HashSet<Uid> = voice.streams.read(cx).in_channel(&key).map(|s| s.owner_uid).collect();
    voice.session.update(cx, |s, _| {
        s.prev_participants = Some(roster);
        s.prev_stream_owners = Some(owners);
    });
    fetch_missing_thumbnails(model, cx);
}

/// The participants of `key` as the rosters show them.
pub(crate) fn seed_participants(model: &Model, key: &VoiceKey, cx: &mut App) {
    let list: Vec<Participant> = {
        let rosters = model.live.voice.rosters.read(cx);
        let Some(channel) = rosters.channel(key) else {
            model.live.voice.participants.update(cx, |p, cx| p.clear(cx));
            return;
        };
        channel
            .roster
            .iter()
            .map(|uid| Participant { uid: *uid, name: model.name_of(*uid, &SharedString::default(), cx), state: channel.state(*uid) })
            .collect()
    };
    model.live.voice.participants.update(cx, |p, cx| p.set(list, cx));
}

/// Leave the session's state (`voiceStore.disconnect`): out of the channel's roster now
/// (a no-op when the server already took us out: a moderator's disconnect, a DM call),
/// the session, its participants, speaking rings, watches, posters and stats go. Every
/// channel's roster and stream list stays: they mirror the communities, not our session.
pub fn disconnect(model: &Model, cx: &mut App) {
    let me = model.auth.read(cx).uid;
    let voice = model.live.voice.clone();
    voice.stats.update(cx, |s, cx| s.clear(cx));
    let (leaving, muted, deafened) = {
        let s = voice.session.read(cx);
        (s.connected().filter(|_| me > 0), s.muted, s.deafened)
    };
    if let Some(key) = leaving {
        let now = cx.background_executor().now();
        let state = VoiceUserState { muted, deafened, ..Default::default() };
        voice.rosters.update(cx, |r, cx| r.queue_leave(&key, me, state, now, cx));
    }
    voice.thumbnails.update(cx, |t, cx| t.clear(cx));
    voice.session.update(cx, |s, cx| s.disconnect(cx));
    voice.participants.update(cx, |p, cx| p.clear(cx));
    voice.speaking.update(cx, |s, cx| s.reset(None, cx));
    voice.whisper_list.update(cx, |w, cx| w.clear(cx));
    voice.watching.update(cx, |w, cx| w.reset(cx));
    voice.annotations.update(cx, |a, cx| a.clear_all(cx));
    voice.own_stream.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Idle, cx));
    voice.streams.update(cx, |s, cx| s.clear_call(cx));
    voice.rosters.update(cx, |r, _| r.clear_capabilities());
}

/// True when `channel` has reached its user limit and the local user cannot bypass it
/// (neither the server owner nor holding `MOVE_MEMBERS` in the channel, and not already connected).
pub fn is_voice_channel_full_for_me(model: &Model, server: ServerId, channel: &ChannelId, cx: &App) -> bool {
    let Some(ch) = model.community(server, cx).and_then(|c| c.channels.read(cx).get(channel).cloned()) else {
        return false;
    };
    if ch.voice_user_limit <= 0 {
        return false;
    }
    if model.live.voice.session.read(cx).is_connected_to(server, channel) {
        return false;
    }
    if model.is_owner(server, cx) || has_bits(ch.my_permissions, perm::MOVE_MEMBERS) {
        return false;
    }
    let me = model.auth.read(cx).uid;
    let count = model
        .live
        .voice
        .rosters
        .read(cx)
        .roster(&(server, channel.clone()))
        .iter()
        .filter(|&&uid| uid != me)
        .count();
    count >= ch.voice_user_limit as usize
}

/// Permission and user-limit gate before joining a voice channel.
pub fn check_voice_join(model: &Model, server: ServerId, channel: &ChannelId, cx: &App) -> Result<(), &'static str> {
    let my_permissions = model.community(server, cx).and_then(|c| c.channels.read(cx).get(channel).map(|c| c.my_permissions));
    if my_permissions.is_some_and(|p| p != 0 && !has_bits(p, perm::CONNECT_VOICE)) {
        return Err("You don't have permission to join this voice channel.");
    }
    if is_voice_channel_full_for_me(model, server, channel, cx) {
        return Err("This voice channel is full.");
    }
    Ok(())
}

/// Sidebar: a voice channel clicked (`handleVoiceChannelClick`). The one we're in just
/// shows the voice view; without CONNECT_VOICE (the server's resolved bits; none sent =
/// no gate) or when the channel is full without MOVE_MEMBERS it's refused with a toast;
/// otherwise join and show the voice view at once.
pub fn click_voice_channel(server: ServerId, channel: ChannelId, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    if model.live.voice.session.read(cx).is_connected_to(server, &channel) {
        model.nav.update(cx, |nav, cx| nav.set_active_view(ActiveView::Voice, cx));
        return;
    }
    if let Err(msg) = check_voice_join(&model, server, &channel, cx) {
        model.toasts.update(cx, |t, cx| t.error(msg, None, cx));
        return;
    }
    join_voice_channel(server, channel, cx).detach();
    model.nav.update(cx, |nav, cx| nav.set_active_view(ActiveView::Voice, cx));
}

/// Join (or switch to) a voice channel (`joinVoiceChannel`). Strict E2EE: without keys
/// loaded the passphrase prompt opens instead. A DM call is hung up first (one engine,
/// one mic). The switch shows at once; the core is called after. A mid-stream switch
/// ends the stream, or carries it along within one community when "Take stream with me"
/// is on. A failed join puts us back out of voice and is only logged, as in the renderer.
pub fn join_voice_channel(server: ServerId, channel: ChannelId, cx: &mut App) -> Task<Result<(), UiError>> {
    let Some(model) = model(cx) else { return Task::ready(Ok(())) };
    if !voice_keys_ready(&model, cx) {
        return Task::ready(Ok(()));
    }
    let call_active = model.live.calls.read(cx).status != crate::live::calls::CallStatus::Idle;
    cx.spawn(async move |cx| {
        if call_active {
            super::calls::end_call_async(&model, Some("Joined a voice channel"), true, cx).await;
        }
        let plan = cx.update(|cx| begin_join(&model, server, channel.clone(), cx));
        let JoinPlan { prev, switching, was_streaming, take_along, bitrate } = plan;
        if was_streaming && switching && !take_along {
            stop_stream_engine(prev.as_ref()).await;
            cx.update(|cx| model.live.voice.own_stream.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Idle, cx)));
        }
        // The core reads config.json to pick the devices when the engine starts: a device
        // changed inside the save debounce must be on disk first.
        super::settings::flush_saved(&model, cx).await;
        let joined = core(api::voice::join_voice_channel(api::voice::JoinVoiceChannelArgs {
            server_id: server.wire(),
            channel_id: channel.to_string(),
            voice_bitrate_kbps: bitrate,
        }))
        .await;
        if let Err(e) = joined {
            log::error!("join_voice_channel: {e}");
            if was_streaming {
                stop_stream_engine(prev.as_ref()).await;
                cx.update(|cx| model.live.voice.own_stream.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Idle, cx)));
            }
            cx.update(|cx| disconnect(&model, cx));
            return Err(e);
        }
        cx.update(|cx| apply_voice_prefs(&model, cx));
        if take_along {
            carry_stream(&model, server, channel, cx).await;
        }
        Ok(())
    })
}

/// "No keys → no voice": the voice-channel join path's E2EE gate. Opens the prompt (or
/// says the keys are still loading) and returns false when the keys aren't ready.
pub fn voice_keys_ready(model: &Model, cx: &mut App) -> bool {
    use crate::live::e2ee::{E2eeStatus, PassphraseMode};
    let status = model.live.e2ee.read(cx).status;
    match status {
        E2eeStatus::Ready => true,
        E2eeStatus::Unavailable => {
            model.toasts.update(cx, |t, cx| {
                t.warning("Voice unavailable", Some("Your encryption keys are still loading. Try again in a moment.".into()), cx)
            });
            false
        }
        E2eeStatus::Locked | E2eeStatus::NotSetUp => {
            let locked = status == E2eeStatus::Locked;
            let title = if locked { "Unlock encryption to join voice" } else { "Set up encryption to join voice" };
            model.toasts.update(cx, |t, cx| {
                t.info(title, Some("Voice channels are end-to-end encrypted with your identity keys.".into()), cx)
            });
            let mode = if locked { PassphraseMode::Unlock } else { PassphraseMode::Setup };
            model.live.e2ee.update(cx, |e, cx| e.open(mode, cx));
            false
        }
    }
}

pub(crate) struct JoinPlan {
    prev: Option<VoiceKey>,
    switching: bool,
    was_streaming: bool,
    take_along: bool,
    /// The channel's Opus bitrate (kbps; 0 = the client's default), asked of the core at join.
    pub(crate) bitrate: Option<i32>,
}

/// The synchronous half of a join: capture the stream state, show the switch, stop the
/// old channel's watches.
pub(crate) fn begin_join(model: &Model, server: ServerId, channel: ChannelId, cx: &mut App) -> JoinPlan {
    let voice = model.live.voice.clone();
    let prev = voice.session.read(cx).connected();
    // Channel ids are slugs: the same id on another server is a switch too.
    let switching = prev.as_ref().is_some_and(|p| p.0 != server || p.1 != channel);
    let was_streaming = voice.own_stream.read(cx).is_live() && prev.is_some();
    // Only a same-community switch while streaming, and only when opted in.
    let take_along = was_streaming
        && switching
        && prev.as_ref().is_some_and(|p| p.0 == server)
        && model.settings.read(cx).get().take_stream_on_channel_switch;
    let ch = model.community(server, cx).and_then(|c| c.channels.read(cx).get(&channel).cloned());
    // Without SPEAK there the server shows a "No speak" badge on us: predict it.
    let suppressed = ch.as_ref().is_some_and(|c| !has_bits(c.my_permissions, perm::SPEAK));
    play(model, Sound::Connect, cx);
    enter_channel(model, (server, channel), true, suppressed, cx);
    if switching && let Some(p) = &prev {
        stop_watches_in(model, p, cx);
        voice.watching.update(cx, |w, cx| w.clear_watches(cx));
        let me = model.auth.read(cx).uid;
        if take_along && me > 0 {
            voice.annotations.update(cx, |a, cx| a.clear_except(me, cx));
        } else {
            voice.annotations.update(cx, |a, cx| a.clear_all(cx));
        }
    }
    JoinPlan { prev, switching, was_streaming, take_along, bitrate: ch.map(|c| c.voice_bitrate_kbps) }
}

/// Best-effort `stop_watching` for every watched stream of `key` but our own (un-awaited:
/// leaving drops the watches server-side anyway).
fn stop_watches_in(model: &Model, key: &VoiceKey, cx: &mut App) {
    let me = model.auth.read(cx).uid;
    let watching: Vec<Uid> = model.live.voice.watching.read(cx).list().to_vec();
    for uid in watching.into_iter().filter(|u| *u != me) {
        let name = model.name_of(uid, &SharedString::default(), cx).to_string();
        fire(
            "stop_watching",
            api::streaming::stop_watching(api::streaming::StopWatchingArgs {
                server_id: key.0.wire(),
                channel_id: key.1.to_string(),
                target_uid: uid,
                target_username: Some(name),
            }),
            cx,
        );
    }
}

/// Stop our screen share's engine, announced in `key` (none: wherever it is).
async fn stop_stream_engine(key: Option<&VoiceKey>) {
    let _ = core(api::streaming::stop_screen_share(api::streaming::StopScreenShareArgs {
        server_id: key.map(|k| k.0.wire()),
        channel_id: key.map(|k| k.1.to_string()),
    }))
    .await;
}

/// Carry the live stream into the channel just joined (`StreamCapture.retarget`): the
/// core re-points the senders and re-announces; capture and the encoder keep running.
/// On failure the stream ends.
pub(crate) async fn carry_stream(model: &Model, server: ServerId, channel: ChannelId, cx: &mut AsyncApp) {
    let (live, source_app, settings, blocked_annotators) = cx.update(|cx| {
        let s = model.settings.read(cx).get();
        let own = model.live.voice.own_stream.read(cx);
        (
            own.live().cloned(),
            own.source_app.clone(),
            StreamSettings::of(s),
            s.annotation_blocked_uids.clone(),
        )
    });
    let Some(live) = live else {
        cx.update(|cx| model.live.voice.own_stream.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Idle, cx)));
        return;
    };
    let moved = core(api::streaming::move_stream_to_channel(api::streaming::MoveStreamToChannelArgs {
        server_id: server.wire(),
        channel_id: channel.to_string(),
        fps: live.fps,
        width: live.width,
        height: live.height,
        video_bitrate_kbps: settings.effective_bitrate_kbps_for_size((live.width, live.height), live.fps, live.codec),
        share_audio: live.has_audio,
        initial_codec: live.codec.wire(),
        // The enforcement it was announced with at the start (Auto: none), not the codec
        // it encodes in: a carry must not lock an Auto stream.
        enforced_codec: live.enforced.wire(),
        blocked_annotators: Some(blocked_annotators),
        allow_clipping: Some(settings.allow_clipping),
        source_app,
    }))
    .await;
    match moved {
        Ok(()) => cx.update(|cx| {
            model.live.voice.own_stream.update(cx, |o, cx| {
                o.set_phase(OwnStreamPhase::Live(LiveStream { server: Some(server), channel: Some(channel), ..live }), cx)
            });
            let me = model.auth.read(cx).uid;
            if me > 0 {
                model.live.voice.watching.update(cx, |w, cx| w.add(me, cx));
            }
        }),
        Err(e) => {
            log::error!("[joinVoiceChannel] failed to carry stream to new channel: {e}");
            let key = (server, channel);
            stop_stream_engine(Some(&key)).await;
            cx.update(|cx| {
                model.live.voice.own_stream.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Idle, cx));
                let me = model.auth.read(cx).uid;
                if me > 0 {
                    let focused_before = model.live.voice.watching.read(cx).focused;
                    model.live.voice.watching.update(cx, |w, cx| w.remove(me, cx));
                    model
                        .live
                        .voice
                        .annotations
                        .update(cx, |a, cx| a.clear_stream(me, focused_before, cx));
                }
            });
        }
    }
}

/// A saved audio preference as a newly started engine is handed it (`apply_voice_prefs`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EnginePref {
    /// The voice-activity threshold, as the core takes it (`core_threshold_db`).
    Threshold(f64),
    EchoCancellation(bool),
    NoiseSuppression(u8),
    AutoGain(bool),
    AutoSensitivity(bool),
    StudioMode(bool),
    SpatialAudio(bool),
    InputVolume(f64),
    SecondaryInputVolume(f64),
    SecondaryInputProcessing(bool),
    OutputVolume(f64),
    StreamDucking(bool, u8),
    StreamStereo(bool),
    SpatialIgnoreStudioMode(bool),
}

/// What of Settings → Audio a new engine (a voice channel joined or rejoined, a DM call)
/// doesn't read from the config itself, in the order it is sent. It reads the input and
/// output devices and Studio Mode as it starts (the config flushed first: `flush_saved`);
/// the separate stream output, the spatial places and the per-user volumes go separately;
/// push to talk, its release delay and keys are the process's (`voice_gate`, the hotkeys),
/// not an engine's; the push-to-talk cues are played here. Every engine starts with "Stereo
/// stream audio" off: until audit 2's C-43 it wasn't in this list, so a saved "on" played
/// stream sound in mono in every session until the switch was clicked again.
pub(crate) fn engine_prefs(s: &decibell_core::config::AppSettings) -> [EnginePref; 14] {
    [
        EnginePref::Threshold(core_threshold_db(s.voice_threshold_db)),
        EnginePref::EchoCancellation(s.aec_enabled),
        EnginePref::NoiseSuppression(s.noise_suppression_level),
        EnginePref::AutoGain(s.agc_enabled),
        EnginePref::AutoSensitivity(s.auto_sensitivity),
        EnginePref::StudioMode(s.studio_mode),
        EnginePref::SpatialAudio(s.spatial_audio_enabled),
        EnginePref::InputVolume(s.input_volume.clamp(0.0, 2.0)),
        EnginePref::SecondaryInputVolume(s.secondary_input_volume.clamp(0.0, 2.0)),
        EnginePref::SecondaryInputProcessing(s.secondary_input_processing),
        EnginePref::OutputVolume(s.output_volume.clamp(0.0, 2.0)),
        EnginePref::StreamDucking(s.stream_ducking_enabled, s.stream_ducking_amount.min(100)),
        EnginePref::StreamStereo(s.stream_stereo),
        EnginePref::SpatialIgnoreStudioMode(s.spatial_ignore_studio_mode),
    ]
}

fn send_pref(pref: EnginePref, cx: &mut App) {
    use api::voice as v;
    #[cfg(test)]
    pushed::record(pushed::Push::Pref(pref.clone()));
    match pref {
        EnginePref::Threshold(threshold_db) => fire("set_voice_threshold", v::set_voice_threshold(v::SetVoiceThresholdArgs { threshold_db }), cx),
        EnginePref::EchoCancellation(enabled) => fire("set_aec_enabled", v::set_aec_enabled(v::SetAecEnabledArgs { enabled }), cx),
        EnginePref::NoiseSuppression(level) => {
            fire("set_noise_suppression_level", v::set_noise_suppression_level(v::SetNoiseSuppressionLevelArgs { level }), cx)
        }
        EnginePref::AutoGain(enabled) => fire("set_agc_enabled", v::set_agc_enabled(v::SetAgcEnabledArgs { enabled }), cx),
        EnginePref::AutoSensitivity(enabled) => fire("set_auto_sensitivity", v::set_auto_sensitivity(v::SetAutoSensitivityArgs { enabled }), cx),
        EnginePref::StudioMode(enabled) => fire("set_studio_mode", v::set_studio_mode(v::SetStudioModeArgs { enabled }), cx),
        EnginePref::SpatialAudio(enabled) => {
            fire("set_spatial_audio_enabled", v::set_spatial_audio_enabled(v::SetSpatialAudioEnabledArgs { enabled }), cx)
        }
        EnginePref::InputVolume(gain) => fire("set_input_volume", v::set_input_volume(v::SetInputVolumeArgs { gain }), cx),
        EnginePref::SecondaryInputVolume(gain) => {
            fire("set_secondary_input_volume", v::set_secondary_input_volume(v::SetSecondaryInputVolumeArgs { gain }), cx)
        }
        EnginePref::SecondaryInputProcessing(enabled) => {
            fire("set_secondary_input_processing", v::set_secondary_input_processing(v::SetSecondaryInputProcessingArgs { enabled }), cx)
        }
        EnginePref::OutputVolume(gain) => fire("set_output_volume", v::set_output_volume(v::SetOutputVolumeArgs { gain }), cx),
        EnginePref::StreamDucking(enabled, amount) => {
            fire("set_stream_ducking", v::set_stream_ducking(v::SetStreamDuckingArgs { enabled, amount }), cx)
        }
        EnginePref::StreamStereo(enabled) => fire("set_stream_stereo", v::set_stream_stereo(v::SetStreamStereoArgs { enabled }), cx),
        EnginePref::SpatialIgnoreStudioMode(ignore) => {
            fire("set_spatial_ignore_studio_mode", v::set_spatial_ignore_studio_mode(v::SetSpatialIgnoreStudioModeArgs { ignore }), cx)
        }
    }
}

/// Push the preferences a freshly started engine does not read from the config itself
/// (`engine_prefs`; `applyVoicePrefs`). Shared by the community join and the DM call. The
/// devices are not re-sent: the engine opened the saved ones (a re-send was an audible pop).
pub fn apply_voice_prefs(model: &Model, cx: &mut App) {
    let s = model.settings.read(cx).get().clone();
    for pref in engine_prefs(&s) {
        let after = pref.clone();
        send_pref(pref, cx);
        match after {
            EnginePref::Threshold(_) if s.separate_stream_output => {
                // Enabling the split rebuilds the voice output on the default device: the
                // chosen devices go after it.
                let (output, stream_output) = (s.output_device.clone(), s.stream_output_device.clone());
                #[cfg(test)]
                for push in [
                    pushed::Push::SeparateStreamOutput(true, stream_output.clone()),
                    pushed::Push::OutputDevice(output.clone()),
                    pushed::Push::StreamOutputDevice(stream_output.clone()),
                ] {
                    pushed::record(push);
                }
                cx.spawn(async move |_| {
                    let _ = core(api::voice::set_separate_stream_output(api::voice::SetSeparateStreamOutputArgs {
                        enabled: true,
                        device: stream_output.clone(),
                    }))
                    .await;
                    let _ = core(api::voice::set_output_device(api::voice::SetOutputDeviceArgs { name: output })).await;
                    let _ = core(api::voice::set_stream_output_device(api::voice::SetStreamOutputDeviceArgs { name: stream_output })).await;
                })
                .detach();
            }
            EnginePref::SpatialAudio(_) => {
                // A new engine knows no positions: everyone's, once (roster changes then send
                // what changes).
                let uids = current_session_peer_uids(model, cx);
                push_spatial_positions(model, &uids, true, cx);
            }
            _ => {}
        }
    }
    if s.secondary_input_enabled {
        let device = s.secondary_input_device.clone();
        #[cfg(test)]
        pushed::record(pushed::Push::SecondaryInput(true, device.clone()));
        fire(
            "set_secondary_input",
            api::voice::set_secondary_input(api::voice::SetSecondaryInputArgs { enabled: true, device }),
            cx,
        );
    }
    // A new engine plays streams at full volume (100%): push the live session
    // override (mute / own-preview / slider drag) if set, else the persisted
    // `stream_volume` from config.json when non-default (audit 2, L-4).
    if let Some(gain) = model.live.voice.session.read(cx).stream_gain {
        push_stream_gain(gain, cx);
    } else if s.stream_volume != 100 {
        push_stream_gain(crate::live::voice::gain::percent_to_gain(s.stream_volume.min(300) as f64), cx);
    }
}

/// The last stream gain handed to the core (`f64` bits; NaN: none yet), for the self-tests: the
/// core has no getter.
pub static STREAM_GAIN_SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x7ff8_0000_0000_0000);

/// [`STREAM_GAIN_SENT`] as a number (`None`: nothing sent yet).
pub fn stream_gain_sent() -> Option<f64> {
    let gain = f64::from_bits(STREAM_GAIN_SENT.load(std::sync::atomic::Ordering::Relaxed));
    (!gain.is_nan()).then_some(gain)
}

/// Persist the viewer's preferred stream loudness percent (`0..=300`) in `config.json`.
pub fn set_stream_volume_setting(volume_percent: u16, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let clamped = volume_percent.min(300);
    change(&model, |s| s.stream_volume = clamped, cx);
}

/// The gain other people's stream audio plays at, from the voice view's controls (the stream
/// volume and its mute; 0 while the focused stream is our own preview: `decibell-voice`'s
/// `StreamGain`): to the running engine, and kept for the next ones (`apply_voice_prefs`). One
/// level for every watched stream (the engine mixes them, then applies it).
pub fn set_stream_gain(gain: f64, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let max_gain = crate::live::voice::gain::db_to_gain(crate::live::voice::gain::MAX_DB);
    let gain = gain.clamp(0.0, max_gain);
    let active = model.live.voice.session.update(cx, |s, _| {
        s.stream_gain = Some(gain);
        s.media_session_active()
    });
    if active {
        push_stream_gain(gain, cx);
    }
}

fn push_stream_gain(gain: f64, cx: &mut App) {
    #[cfg(test)]
    pushed::record(pushed::Push::StreamGain(gain));
    if crate::core::is_running() {
        STREAM_GAIN_SENT.store(gain.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }
    fire("set_stream_volume", api::voice::set_stream_volume(api::voice::SetStreamVolumeArgs { volume: gain }), cx);
}

/// What the model handed a voice engine, with the values (`call::sent` keeps only which calls
/// went out): the unit tests of what a new engine gets (audit 2, L-4).
#[cfg(test)]
pub(crate) mod pushed {
    use std::cell::RefCell;

    use super::EnginePref;
    use crate::ids::Uid;

    #[derive(Debug, Clone, PartialEq)]
    pub(crate) enum Push {
        Pref(EnginePref),
        StreamGain(f64),
        UserGain(Uid, f64),
        SeparateStreamOutput(bool, Option<String>),
        SecondaryInput(bool, Option<String>),
        OutputDevice(Option<String>),
        StreamOutputDevice(Option<String>),
        SpatialPosition(Uid, [f32; 2]),
    }

    thread_local! {
        static LOG: RefCell<Vec<Push>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn record(push: Push) {
        LOG.with(|l| l.borrow_mut().push(push));
    }

    /// What was handed over since the last `take`, in order.
    pub(crate) fn take() -> Vec<Push> {
        LOG.with(|l| std::mem::take(&mut *l.borrow_mut()))
    }
}

// ── Mic, headphones, leaving ────────────────────────────────────────────────

/// The mic button (the dock's, the user panel's, the mute hotkey). Unmuting while deafened
/// also undeafens (Discord's rule): one change of the core's record (`set_voice_mic`), not an
/// undeafen and an unmute (audit 2, L-7: two calls announced "muted, not deafened" in between,
/// and in the other order of their announcements that was the last word).
pub fn toggle_mute(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let (muted, deafened) = {
        let s = model.live.voice.session.read(cx);
        (s.muted, s.deafened)
    };
    if deafened {
        play(&model, Sound::Undeafen, cx);
        fire("set_voice_mic", api::voice::set_voice_mic(api::voice::SetVoiceMicArgs { muted: false, deafened: false }), cx);
    } else {
        play(&model, if muted { Sound::Unmute } else { Sound::Mute }, cx);
        set_mute(!muted, cx);
    }
}

/// The headphones button.
pub fn toggle_deafen(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let deafened = model.live.voice.session.read(cx).deafened;
    play(&model, if deafened { Sound::Undeafen } else { Sound::Deafen }, cx);
    set_deafen(!deafened, cx);
}

/// Our mute, without the sound (the core keeps it for the next session; the answer is
/// `voice_state_changed`).
pub fn set_mute(muted: bool, cx: &mut App) {
    fire("set_voice_mute", api::voice::set_voice_mute(api::voice::SetVoiceMuteArgs { muted }), cx);
}

pub fn set_deafen(deafened: bool, cx: &mut App) {
    fire("set_voice_deafen", api::voice::set_voice_deafen(api::voice::SetVoiceDeafenArgs { deafened }), cx);
}

/// Leave the community voice channel (`leaveVoiceChannel`): our stream ends first (the
/// dock that could stop it goes with the session), watches are dropped (best effort),
/// the core leaves, the session goes, and the server view shows.
pub fn leave_voice_channel(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    play(&model, Sound::Disconnect, cx);
    let connected = model.live.voice.session.read(cx).connected();
    let streaming = model.live.voice.own_stream.read(cx).is_live();
    if let Some(key) = &connected {
        stop_watches_in(&model, key, cx);
    }
    let key = connected.clone();
    crate::actions::soundboard::on_voice_left();
    cx.spawn(async move |_| {
        if streaming {
            stop_stream_engine(key.as_ref()).await;
        }
        if let Err(e) = core(api::voice::leave_voice_channel()).await {
            log::error!("leave_voice_channel: {e}");
        }
    })
    .detach();
    disconnect(&model, cx);
    model.nav.update(cx, |nav, cx| nav.set_active_view(ActiveView::Server, cx));
}

/// The leave hotkey: hang up (or cancel) a DM call, else leave the voice channel. A
/// ringing incoming call is decline's job.
pub fn leave_voice_or_call(cx: &mut App) {
    use crate::live::calls::CallStatus;
    let Some(model) = model(cx) else { return };
    match model.live.calls.read(cx).status {
        CallStatus::Outgoing => super::calls::end_call(Some("Cancelled"), true, cx),
        CallStatus::Connecting | CallStatus::Active => super::calls::end_call(Some("Call ended"), true, cx),
        _ if model.live.voice.session.read(cx).channel.is_some() => leave_voice_channel(cx),
        _ => {}
    }
}

/// A moderator's action on a member in voice (permissions v3: MOVE_MEMBERS in their
/// channel, VIEW on the destination; the server checks and refuses through
/// `mod_action_responded`). `action`: "server_mute" | "server_unmute" | "server_deafen"
/// | "server_undeafen" | "move" | "disconnect".
pub fn voice_mod(server: ServerId, uid: Uid, action: &'static str, to_channel: Option<ChannelId>, cx: &mut App) {
    // The user menu's wording (`UserContextMenu.tsx`).
    voice_mod_or_toast(server, uid, action, to_channel, None, "Voice moderation failed", cx);
}

/// A member dragged onto another voice channel (`memberDrag.ts`): the "move" of [`voice_mod`],
/// with the drag's own failure toast.
pub fn drag_move_member(server: ServerId, uid: Uid, to_channel: ChannelId, cx: &mut App) {
    voice_mod_or_toast(server, uid, "move", Some(to_channel), None, "Couldn't move member", cx);
}

/// Change another voice member's active subchannel frequency (`0..=9`). Requires `MOVE_MEMBERS`
/// in their current voice channel; ignores role hierarchy.
pub fn set_member_voice_frequency(server: ServerId, uid: Uid, frequency: u8, cx: &mut App) {
    voice_mod_or_toast(
        server,
        uid,
        "set_frequency",
        None,
        Some(frequency.min(9) as u32),
        "Couldn't change frequency",
        cx,
    );
}

fn voice_mod_or_toast(
    server: ServerId,
    uid: Uid,
    action: &'static str,
    to_channel: Option<ChannelId>,
    frequency: Option<u32>,
    failure: &'static str,
    cx: &mut App,
) {
    crate::call::call_or_toast(
        cx,
        failure,
        api::community::voice_mod(api::community::VoiceModArgs {
            server_id: server.wire(),
            username: None,
            uid,
            action: action.to_string(),
            channel_id: to_channel.map(|c| c.to_string()),
            frequency,
        }),
    );
}

// ── Per-user volume ─────────────────────────────────────────────────────────

/// Push `uid`'s effective gain to the engine (no-op without a session: the saved value
/// is replayed when one starts).
pub fn push_user_gain(model: &Model, uid: Uid, cx: &mut App) {
    if uid <= 0 || !model.live.voice.session.read(cx).media_session_active() {
        return;
    }
    let g = gain::effective_gain(model.settings.read(cx).get(), uid);
    #[cfg(test)]
    pushed::record(pushed::Push::UserGain(uid, g));
    fire("set_user_volume", api::voice::set_user_volume(api::voice::SetUserVolumeArgs { uid, gain: g }), cx);
}

/// Replay saved volume / local mute and spatial audio positions for every listed user
/// (a roster change, a call connecting): someone muted or positioned earlier stays that way.
pub fn apply_saved_gains(model: &Model, uids: impl IntoIterator<Item = Uid>, cx: &mut App) {
    let all: Vec<Uid> = uids.into_iter().collect();
    let saved: Vec<Uid> = {
        let s = model.settings.read(cx).get();
        all.iter().copied().filter(|u| gain::has_saved_gain(s, *u)).collect()
    };
    for uid in saved {
        push_user_gain(model, uid, cx);
    }
    crate::actions::soundboard::apply_saved_gains(model, &all, cx);
    apply_spatial_positions(model, &all, cx);
}

/// Resolve a peer's effective 2D spatial position `[x, y]` in the unit disc:
/// their saved coordinate if present, otherwise an evenly spaced default on the
/// front-to-side arc based on the ordered list of other participants.
pub fn spatial_position_of(
    settings: &decibell_core::config::AppSettings,
    uid: Uid,
    other_uids: &[Uid],
) -> [f32; 2] {
    if let Some(&pos) = settings.spatial_positions_by_uid.get(&uid.to_string()) {
        return decibell_core::media::spatial::clamp_position(pos[0], pos[1]);
    }
    let idx = other_uids.iter().position(|&u| u == uid).unwrap_or(0);
    decibell_core::media::spatial::default_position(idx, other_uids.len().max(1))
}

/// Push effective spatial positions (saved or default arc) of the session's remote peers to the
/// core: only while Spatial Audio is on, and only those the engine doesn't have yet (a person who
/// joined, or one whose place on the default arc moved because someone joined or left; audit 2,
/// C-31). `uids` is everyone in the session.
pub fn apply_spatial_positions(model: &Model, uids: &[Uid], cx: &mut App) {
    push_spatial_positions(model, uids, false, cx);
}

/// [`apply_spatial_positions`] for an engine that has none of them: one just started, or Spatial
/// Audio just came on.
fn push_spatial_positions(model: &Model, uids: &[Uid], fresh: bool, cx: &mut App) {
    if !model.live.voice.session.read(cx).media_session_active() {
        return;
    }
    if !model.settings.read(cx).get().spatial_audio_enabled {
        // The engine ignores positions while it's off; switching it on sends them all.
        model.live.voice.session.update(cx, |s, _| s.spatial.forget());
        return;
    }
    let me = model.auth.read(cx).uid;
    let mut others: Vec<Uid> = uids.iter().copied().filter(|&u| u > 0 && u != me).collect();
    others.sort_unstable();
    others.dedup();
    let positions: Vec<(Uid, [f32; 2])> = {
        let s = model.settings.read(cx).get();
        others.iter().map(|&uid| (uid, spatial_position_of(s, uid, &others))).collect()
    };
    let send = model.live.voice.session.update(cx, |s, _| s.spatial.changes(&positions, fresh));
    for (uid, [x, y]) in send {
        #[cfg(test)]
        pushed::record(pushed::Push::SpatialPosition(uid, [x, y]));
        fire(
            "set_user_spatial_position",
            api::voice::set_user_spatial_position(api::voice::SetUserSpatialPositionArgs { uid, x, y }),
            cx,
        );
    }
}

/// Toggle binaural 2D Spatial Audio (saved across restarts).
pub fn set_spatial_audio_enabled(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.spatial_audio_enabled = enabled, cx);
    fire(
        "set_spatial_audio_enabled",
        api::voice::set_spatial_audio_enabled(api::voice::SetSpatialAudioEnabledArgs { enabled }),
        cx,
    );
    let uids = current_session_peer_uids(&model, cx);
    push_spatial_positions(&model, &uids, true, cx);
}

/// Remember the active tab of the combined Mic & Spatial Audio popover (`"mic"` or `"spatial"`).
pub fn set_audio_popover_tab(tab: &str, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let next = tab.to_string();
    if model.settings.read(cx).get().audio_popover_tab == next {
        return;
    }
    change(&model, |s| s.audio_popover_tab = next, cx);
}

/// "Ignore spatial position for Studio Mode" (saved; the running engine changes each Studio
/// sender's layout at its next drain, faded).
pub fn set_spatial_ignore_studio_mode(ignore: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.spatial_ignore_studio_mode = ignore, cx);
    fire(
        "set_spatial_ignore_studio_mode",
        api::voice::set_spatial_ignore_studio_mode(api::voice::SetSpatialIgnoreStudioModeArgs { ignore }),
        cx,
    );
}

/// Move a peer to `[x, y]` in the 2D spatial stage (clamped to unit disc, applied immediately to
/// the audio engine, and saved per friend UID): a drag's end, a keyboard step.
pub fn set_user_spatial_position(uid: Uid, x: f32, y: f32, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    if uid <= 0 {
        return;
    }
    let [x, y] = decibell_core::media::spatial::clamp_position(x, y);
    model.live.voice.session.update(cx, |s, _| s.spatial.set_dragging(None));
    change(&model, |s| {
        s.spatial_positions_by_uid.insert(uid.to_string(), [x, y]);
    }, cx);
    push_one_spatial_position(&model, uid, [x, y], cx);
}

/// A drag on the stage in progress: the engine hears `uid` at `[x, y]` now, the settings get it at
/// the drag's end ([`set_user_spatial_position`]; audit 2, C-30). The stage calls this at most once
/// per frame it draws.
pub fn drag_user_spatial_position(uid: Uid, x: f32, y: f32, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    if uid <= 0 {
        return;
    }
    let pos = decibell_core::media::spatial::clamp_position(x, y);
    model.live.voice.session.update(cx, |s, _| s.spatial.set_dragging(Some((uid, pos))));
    push_one_spatial_position(&model, uid, pos, cx);
}

/// A drag that ends unsaved (its person left the session): the engine gets the saved place back.
pub fn cancel_spatial_drag(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    model.live.voice.session.update(cx, |s, _| s.spatial.set_dragging(None));
    let uids = current_session_peer_uids(&model, cx);
    apply_spatial_positions(&model, &uids, cx);
}

fn push_one_spatial_position(model: &Model, uid: Uid, [x, y]: [f32; 2], cx: &mut App) {
    let live = {
        let session = model.live.voice.session.read(cx);
        session.media_session_active() && model.settings.read(cx).get().spatial_audio_enabled
    };
    if live && model.live.voice.session.update(cx, |s, _| s.spatial.one(uid, [x, y])) {
        #[cfg(test)]
        pushed::record(pushed::Push::SpatialPosition(uid, [x, y]));
        fire(
            "set_user_spatial_position",
            api::voice::set_user_spatial_position(api::voice::SetUserSpatialPositionArgs { uid, x, y }),
            cx,
        );
    }
}

/// Reset one peer (or all given peers) back to their default arc positions.
pub fn reset_spatial_positions(uids: &[Uid], cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| {
        for &uid in uids {
            s.spatial_positions_by_uid.remove(&uid.to_string());
        }
    }, cx);
    let session_uids = current_session_peer_uids(&model, cx);
    apply_spatial_positions(&model, &session_uids, cx);
}

fn current_session_peer_uids(model: &Model, cx: &App) -> Vec<Uid> {
    let session = model.live.voice.session.read(cx);
    if let Some(peer) = session.call_peer {
        return vec![peer];
    }
    model.live.voice.participants.read(cx).list().iter().map(|p| p.uid).collect()
}

/// The user context menu's volume slider (dB, saved).
pub fn set_user_volume(uid: Uid, db: f64, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    model.settings.update(cx, |s, cx| s.change(|v| gain::set_user_db(v, uid, db), cx));
    push_user_gain(&model, uid, cx);
}

/// The user context menu's "Mute" (local, saved).
pub fn toggle_local_mute(uid: Uid, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    model.settings.update(cx, |s, cx| {
        s.change(|v| {
            gain::toggle_local_mute(v, uid);
        }, cx)
    });
    push_user_gain(&model, uid, cx);
}

/// Toggle `uid` in our in-session whisper list (middle-click or right-click menu).
/// Only applies while connected to a community voice channel and never targets ourselves.
pub fn toggle_whisper_target(uid: Uid, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let me = model.auth.read(cx).uid;
    if uid <= 0 || uid == me {
        return;
    }
    if model.live.voice.session.read(cx).channel.is_none() {
        return;
    }
    let targets = model.live.voice.whisper_list.update(cx, |w, cx| {
        w.toggle(uid, cx);
        w.targets()
    });
    fire(
        "set_whisper_targets",
        api::voice::set_whisper_targets(api::voice::SetWhisperTargetsArgs { target_uids: targets }),
        cx,
    );
}

/// Wipe our in-session whisper list and sync the empty list to the community server.
pub fn clear_whisper_targets(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    model.live.voice.whisper_list.update(cx, |w, cx| w.clear(cx));
    fire(
        "set_whisper_targets",
        api::voice::set_whisper_targets(api::voice::SetWhisperTargetsArgs { target_uids: Vec::new() }),
        cx,
    );
}

/// Switch our active voice channel frequency (`0..=9`). Only applies while connected to
/// a community voice channel (no-op in DM calls or out of voice).
pub fn set_voice_frequency(frequency: u8, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let freq = frequency.min(9);
    let session = model.live.voice.session.read(cx);
    if session.connected().is_none() || session.call_peer.is_some() {
        return;
    }
    if session.frequency == freq {
        return;
    }
    let now = cx.background_executor().now();
    model.live.voice.session.update(cx, |s, cx| {
        s.set_frequency_optimistic(freq, now, cx);
    });
    play(&model, Sound::FrequencySwitch, cx);
    fire(
        "set_voice_frequency",
        api::voice::set_voice_frequency(api::voice::SetVoiceFrequencyArgs { frequency: freq }),
        cx,
    );
}

/// Step our active voice channel frequency up (`+1`) or down (`-1`), wrapping `9 -> 0` and `0 -> 9`.
pub fn step_voice_frequency(delta: i8, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let session = model.live.voice.session.read(cx);
    if session.connected().is_none() || session.call_peer.is_some() {
        return;
    }
    let next = (session.frequency as i16 + delta as i16).rem_euclid(10) as u8;
    set_voice_frequency(next, cx);
}

// ── Audio settings (Settings → Audio) ───────────────────────────────────────

fn change(model: &Model, f: impl FnOnce(&mut decibell_core::config::AppSettings), cx: &mut App) {
    model.settings.update(cx, |s, cx| s.change(f, cx));
}

pub fn set_input_device(name: Option<String>, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.input_device = name.clone(), cx);
    fire("set_input_device", api::voice::set_input_device(api::voice::SetInputDeviceArgs { name }), cx);
}

pub fn set_secondary_input_enabled(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.secondary_input_enabled = enabled, cx);
    let device = model.settings.read(cx).get().secondary_input_device.clone();
    fire(
        "set_secondary_input",
        api::voice::set_secondary_input(api::voice::SetSecondaryInputArgs { enabled, device }),
        cx,
    );
}

pub fn set_secondary_input_device(name: Option<String>, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.secondary_input_device = name.clone(), cx);
    fire(
        "set_secondary_input_device",
        api::voice::set_secondary_input_device(api::voice::SetSecondaryInputDeviceArgs { name }),
        cx,
    );
}

pub fn set_secondary_input_volume(gain: f64, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let gain = gain.clamp(0.0, 2.0);
    change(&model, |s| s.secondary_input_volume = gain, cx);
    fire(
        "set_secondary_input_volume",
        api::voice::set_secondary_input_volume(api::voice::SetSecondaryInputVolumeArgs { gain }),
        cx,
    );
}

pub fn set_secondary_input_processing(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.secondary_input_processing = enabled, cx);
    fire(
        "set_secondary_input_processing",
        api::voice::set_secondary_input_processing(api::voice::SetSecondaryInputProcessingArgs { enabled }),
        cx,
    );
}

pub fn set_output_device(name: Option<String>, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.output_device = name.clone(), cx);
    fire("set_output_device", api::voice::set_output_device(api::voice::SetOutputDeviceArgs { name }), cx);
}

pub fn set_separate_stream_output(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.separate_stream_output = enabled, cx);
    let device = model.settings.read(cx).get().stream_output_device.clone();
    fire(
        "set_separate_stream_output",
        api::voice::set_separate_stream_output(api::voice::SetSeparateStreamOutputArgs { enabled, device }),
        cx,
    );
}

pub fn set_stream_output_device(name: Option<String>, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.stream_output_device = name.clone(), cx);
    fire("set_stream_output_device", api::voice::set_stream_output_device(api::voice::SetStreamOutputDeviceArgs { name }), cx);
}

pub fn set_stream_stereo(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.stream_stereo = enabled, cx);
    fire("set_stream_stereo", api::voice::set_stream_stereo(api::voice::SetStreamStereoArgs { enabled }), cx);
}

pub fn set_aec_enabled(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.aec_enabled = enabled, cx);
    fire("set_aec_enabled", api::voice::set_aec_enabled(api::voice::SetAecEnabledArgs { enabled }), cx);
}

pub fn set_noise_suppression_level(level: u8, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.noise_suppression_level = level, cx);
    fire(
        "set_noise_suppression_level",
        api::voice::set_noise_suppression_level(api::voice::SetNoiseSuppressionLevelArgs { level }),
        cx,
    );
}

pub fn set_agc_enabled(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.agc_enabled = enabled, cx);
    fire("set_agc_enabled", api::voice::set_agc_enabled(api::voice::SetAgcEnabledArgs { enabled }), cx);
}

pub fn set_mic_loopback(enabled: bool, cx: &mut App) {
    fire("set_mic_loopback", api::voice::set_mic_loopback(api::voice::SetMicLoopbackArgs { enabled }), cx);
}

pub fn set_auto_sensitivity(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.auto_sensitivity = enabled, cx);
    fire("set_auto_sensitivity", api::voice::set_auto_sensitivity(api::voice::SetAutoSensitivityArgs { enabled }), cx);
}

pub fn set_studio_mode(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.studio_mode = enabled, cx);
    fire("set_studio_mode", api::voice::set_studio_mode(api::voice::SetStudioModeArgs { enabled }), cx);
}

pub fn set_ptt_sounds_enabled(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(
        &model,
        |s| {
            s.ptt_sounds_enabled = enabled;
            if enabled {
                s.disabled_sounds.retain(|id| id != Sound::PttActivate.id() && id != Sound::PttDeactivate.id());
            }
        },
        cx,
    );
}

/// Software pre-DSP microphone gain (0.0..=2.0, saved in 1% steps).
pub fn set_input_volume(gain: f64, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let gain = (gain.clamp(0.0, 2.0) * 100.0).round() / 100.0;
    change(&model, |s| s.input_volume = gain, cx);
    fire("set_input_volume", api::voice::set_input_volume(api::voice::SetInputVolumeArgs { gain }), cx);
}

/// Master voice output volume (0.0..=2.0, saved in 1% steps).
pub fn set_output_volume(gain: f64, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let gain = (gain.clamp(0.0, 2.0) * 100.0).round() / 100.0;
    change(&model, |s| s.output_volume = gain, cx);
    fire("set_output_volume", api::voice::set_output_volume(api::voice::SetOutputVolumeArgs { gain }), cx);
}

/// Toggle global stream audio ducking when others speak in voice.
pub fn set_stream_ducking_enabled(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.stream_ducking_enabled = enabled, cx);
    let amount = model.settings.read(cx).get().stream_ducking_amount.min(100);
    fire(
        "set_stream_ducking",
        api::voice::set_stream_ducking(api::voice::SetStreamDuckingArgs { enabled, amount }),
        cx,
    );
}

/// Adjust global stream audio ducking damping percentage (0..=100).
pub fn set_stream_ducking_amount(amount: u8, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let amount = amount.min(100);
    change(&model, |s| s.stream_ducking_amount = amount, cx);
    let enabled = model.settings.read(cx).get().stream_ducking_enabled;
    fire(
        "set_stream_ducking",
        api::voice::set_stream_ducking(api::voice::SetStreamDuckingArgs { enabled, amount }),
        cx,
    );
}

/// Toggle whether the stream stats overlay is shown on focused streams (persisted in config).
pub fn set_show_stream_stats(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    change(&model, |s| s.show_stream_stats = enabled, cx);
}

/// The threshold slider (dB, −60..0, half-dB steps). The core takes −96 for the floor
/// ("always open"). Saved through the settings debounce, so a drag is one write.
pub fn set_voice_threshold(db: f64, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let db = ((db.clamp(-60.0, 0.0)) * 2.0).round() / 2.0;
    change(&model, |s| s.voice_threshold_db = Some(db), cx);
    fire(
        "set_voice_threshold",
        api::voice::set_voice_threshold(api::voice::SetVoiceThresholdArgs { threshold_db: core_threshold_db(Some(db)) }),
        cx,
    );
}

/// The gate threshold the core is handed for the saved one (`setVoiceThreshold`): unset is the
/// core's −50 dB, the bar's left end (−60) is "Off" (−96: the gate always open).
pub(crate) fn core_threshold_db(saved: Option<f64>) -> f64 {
    let threshold = saved.unwrap_or(-50.0);
    if threshold <= -60.0 { -96.0 } else { threshold }
}

/// Retune the running encoder for a new channel bitrate (`m3::channel_updated`).
pub fn set_voice_bitrate(kbps: i32, cx: &mut App) {
    fire("set_voice_bitrate", api::voice::set_voice_bitrate(api::voice::SetVoiceBitrateArgs { bitrate_kbps: kbps }), cx);
}

// ── Watching streams ────────────────────────────────────────────────────────

/// Subscribe to `uid`'s stream if we aren't already. Our own stream is the self-preview
/// (the core fans our encoder's frames out locally): never a server watch.
fn start_watching(model: &Model, uid: Uid, cx: &mut App) -> bool {
    let Some(key) = model.live.voice.session.read(cx).connected() else { return false };
    if !model.live.voice.watching.read(cx).is_watching(uid) {
        if uid != model.auth.read(cx).uid {
            let name = model.name_of(uid, &SharedString::default(), cx).to_string();
            let model_sync = model.clone();
            cx.spawn(async move |cx| {
                let res = core(api::streaming::watch_stream(api::streaming::WatchStreamArgs {
                    server_id: key.0.wire(),
                    channel_id: key.1.to_string(),
                    target_uid: uid,
                    target_username: Some(name),
                }))
                .await;
                if let Err(e) = res {
                    log::error!("watch_stream: {e}");
                } else {
                    let _ = cx.update(|cx| {
                        if model_sync.live.voice.watching.read(cx).is_watching(uid) {
                            super::annotations::request_sync(uid, cx);
                        }
                    });
                }
            })
            .detach();
        }
        model.live.voice.watching.update(cx, |w, cx| w.add(uid, cx));
    }
    true
}

/// Watch (if needed) and show it large; other watched streams keep playing.
pub fn focus_stream(uid: Uid, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    if start_watching(&model, uid, cx) {
        model.live.voice.watching.update(cx, |w, cx| w.set_focused(Some(uid), cx));
    }
}

/// Join `(server, channel)` if not already connected there, switch to the voice view, and watch
/// `uid`'s stream large. Used by double-clicking a streaming participant in the channel sidebar.
pub fn join_and_watch_stream(uid: Uid, server: ServerId, channel: ChannelId, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    model.overlays.update(cx, |o, cx| o.close_profile_popup(cx));
    if model.nav.read(cx).active_server != Some(server) {
        super::servers::open_server(server, cx);
    }
    if model.live.voice.session.read(cx).is_connected_to(server, &channel) {
        model.nav.update(cx, |nav, cx| nav.set_active_view(ActiveView::Voice, cx));
        focus_stream(uid, cx);
        return;
    }
    if let Err(msg) = check_voice_join(&model, server, &channel, cx) {
        model.toasts.update(cx, |t, cx| t.error(msg, None, cx));
        return;
    }
    model.nav.update(cx, |nav, cx| nav.set_active_view(ActiveView::Voice, cx));
    let target_channel = channel.clone();
    let join = join_voice_channel(server, channel, cx);
    cx.spawn(async move |cx| match join.await {
        Ok(()) => {
            cx.update(|cx| {
                if model.live.voice.session.read(cx).is_connected_to(server, &target_channel) {
                    focus_stream(uid, cx);
                }
            });
        }
        Err(e) => log::error!("Join + watch stream failed: {e}"),
    })
    .detach();
}

/// Watch alongside what already plays, staying on the grid.
pub fn watch_stream_too(uid: Uid, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    start_watching(&model, uid, cx);
}

/// Stop every other watched stream (except our own, which stays watched while live), then focus this one.
pub fn switch_to_stream(uid: Uid, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let me = model.auth.read(cx).uid;
    let others: Vec<Uid> = model
        .live
        .voice
        .watching
        .read(cx)
        .list()
        .iter()
        .copied()
        .filter(|u| *u != uid && *u != me)
        .collect();
    for other in others {
        stop_watching_stream(other, cx);
    }
    focus_stream(uid, cx);
}

pub fn stop_watching_stream(uid: Uid, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    super::takeover::viewer_release_if_host(uid, cx);
    let me = model.auth.read(cx).uid;
    if uid == me && me > 0 {
        let own_live = model.live.voice.own_stream.read(cx).is_live()
            || model
                .live
                .voice
                .session
                .read(cx)
                .connected()
                .is_some_and(|k| model.live.voice.streams.read(cx).in_channel(&k).any(|s| s.owner_uid == me));
        if own_live {
            // Our own stream stays watched while live (decoding is focus-gated instead):
            // closing its preview unfocuses back to the grid without unwatching it.
            let was_focused = model.live.voice.watching.read(cx).focused == Some(me);
            model.live.voice.watching.update(cx, |w, cx| {
                if w.focused == Some(me) {
                    w.set_focused(None, cx);
                }
                if w.pip == Some(me) {
                    w.set_pip(None, cx);
                }
            });
            if was_focused {
                model.live.voice.annotations.update(cx, |a, cx| a.set_active(false, cx));
            }
            return;
        }
    }
    if uid != me
        && let Some(key) = model.live.voice.session.read(cx).connected()
    {
        let name = model.name_of(uid, &SharedString::default(), cx).to_string();
        fire(
            "stop_watching",
            api::streaming::stop_watching(api::streaming::StopWatchingArgs {
                server_id: key.0.wire(),
                channel_id: key.1.to_string(),
                target_uid: uid,
                target_username: Some(name),
            }),
            cx,
        );
    }
    let focused_before = model.live.voice.watching.read(cx).focused;
    model.live.voice.watching.update(cx, |w, cx| w.remove(uid, cx));
    model.live.voice.annotations.update(cx, |a, cx| a.clear_stream_content(uid, focused_before, cx));
}

/// A view started drawing `uid`'s stream: the first one switches the core's frame sink
/// on, so the video hub receives only what is displayed.
pub fn show_stream(uid: Uid, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    if model.live.voice.stream_views.update(cx, |v, _| v.retain(uid)) && crate::core::is_running() {
        api::streaming::set_stream_frame_sink(api::streaming::SetStreamFrameSinkArgs { key: uid.to_string(), enabled: true });
    }
}

/// The view stopped drawing it: the last one switches the sink off.
pub fn hide_stream(uid: Uid, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    if model.live.voice.stream_views.update(cx, |v, _| v.release(uid)) && crate::core::is_running() {
        api::streaming::set_stream_frame_sink(api::streaming::SetStreamFrameSinkArgs { key: uid.to_string(), enabled: false });
    }
}

/// The voice view mounted: keep posters (and fetch the missing ones) while it is shown.
pub fn retain_thumbnails(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    if model.live.voice.thumbnails.update(cx, |t, _| t.retain()) {
        fetch_missing_thumbnails(&model, cx);
    }
}

pub fn release_thumbnails(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    model.live.voice.thumbnails.update(cx, |t, _| t.release());
}

/// Any session stream without a poster gets one fetch of the server's cached copy, once
/// per stream per channel visit (posters are pushed every 15 s; a newcomer would stare at
/// an avatar meanwhile).
pub fn fetch_missing_thumbnails(model: &Model, cx: &mut App) {
    if !model.live.voice.thumbnails.read(cx).wanted() {
        return;
    }
    let Some(key) = model.live.voice.session.read(cx).connected() else { return };
    let missing: Vec<(Uid, SharedString)> = {
        let thumbs = model.live.voice.thumbnails.read(cx);
        model
            .live
            .voice
            .streams
            .read(cx)
            .in_channel(&key)
            .filter(|s| thumbs.get(s.owner_uid).is_none() && !thumbs.requested.contains(&s.stream_id))
            .map(|s| (s.owner_uid, s.stream_id.clone()))
            .collect()
    };
    for (owner, stream_id) in missing {
        model.live.voice.thumbnails.update(cx, |t, _| t.requested.insert(stream_id.clone()));
        let (model, server) = (model.clone(), key.0);
        call(
            cx,
            api::streaming::fetch_stream_thumbnail(api::streaming::FetchStreamThumbnailArgs { server_id: server.wire(), uid: owner }),
            move |result, cx| {
                let Ok(res) = result else { return };
                if res.jpeg.is_empty() {
                    return; // nothing cached yet: a push follows
                }
                // A push may have landed meanwhile: it's at least as new.
                let still = model.live.voice.thumbnails.read(cx).get(owner).is_none()
                    && model.live.voice.session.read(cx).connected().is_some_and(|k| {
                        model.live.voice.streams.read(cx).in_channel(&k).any(|s| s.stream_id == stream_id)
                    });
                if still {
                    model.live.voice.thumbnails.update(cx, |t, cx| t.set(owner, res.jpeg, cx));
                }
            },
        );
    }
}

/// The profile popup's live preview: the server's cached poster of `uid`'s stream.
pub fn fetch_stream_thumbnail(server: ServerId, uid: Uid, cx: &mut App, done: impl FnOnce(Option<Vec<u8>>, &mut App) + 'static) {
    call(
        cx,
        api::streaming::fetch_stream_thumbnail(api::streaming::FetchStreamThumbnailArgs { server_id: server.wire(), uid }),
        move |result, cx| done(result.ok().map(|r| r.jpeg).filter(|j| !j.is_empty()), cx),
    );
}

// ── Go Live ─────────────────────────────────────────────────────────────────

/// Change the Go Live settings (saved through `Settings`).
pub fn update_stream_settings(f: impl FnOnce(&mut StreamSettings), cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let mut st = StreamSettings::of(model.settings.read(cx).get());
    f(&mut st);
    change(&model, |s| st.store(s), cx);
}

/// While live, the same filter goes to the running capture so it re-plans at once.
fn push_live_audio_filter(model: &Model, cx: &mut App) {
    let own = model.live.voice.own_stream.read(cx);
    if !own.is_live() {
        return;
    }
    let st = StreamSettings::of(model.settings.read(cx).get());
    let apps = own.effective_audio_apps(&st.audio_apps);
    fire(
        "set_stream_audio_filter",
        api::stream_audio::set_stream_audio_filter(api::stream_audio::SetStreamAudioFilterArgs {
            mode: st.audio_mode.as_setting().to_string(),
            apps,
        }),
        cx,
    );
}

pub fn set_stream_audio_mode(mode: StreamAudioMode, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    update_stream_settings(|s| s.audio_mode = mode, cx);
    push_live_audio_filter(&model, cx);
}

pub fn toggle_stream_audio_app(id: &str, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let norm = normalize_app_id(id);
    if norm.is_empty() {
        return;
    }
    let cleared_auto = model.live.voice.own_stream.update(cx, |o, cx| {
        if o.auto_audio_app.as_deref() == Some(norm.as_str()) {
            o.set_auto_audio_app(None, cx);
            true
        } else {
            false
        }
    });
    if !cleared_auto {
        update_stream_settings(
            |s| {
                if let Some(i) = s.audio_apps.iter().position(|a| *a == norm) {
                    s.audio_apps.remove(i);
                } else {
                    s.audio_apps.push(norm);
                }
            },
            cx,
        );
    }
    push_live_audio_filter(&model, cx);
}

/// Whether this session can pick stream-audio apps (native capture across
/// Linux, Windows, and macOS ScreenCaptureKit).
pub fn can_pick_stream_audio_apps() -> bool {
    true
}

/// Go Live (`handleGoLive` on the native path): the core opens capture (the portal's
/// picker on Linux; `OwnStream::source_id` on Windows) and the encoder, and announces
/// the stream in the connected channel, or to the DM call's peer. The dialog shows
/// `OwnStream::error` on refusal.
pub fn go_live(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let (key, in_call) = {
        let s = model.live.voice.session.read(cx);
        (s.connected(), s.call_peer.is_some())
    };
    if key.is_none() && !in_call {
        return;
    }
    let (source_id, attempt) = model.live.voice.own_stream.update(cx, |o, cx| {
        o.attempt += 1;
        o.set_error(None, cx);
        o.set_auto_audio_app(None, cx);
        o.set_phase(OwnStreamPhase::Starting, cx);
        (o.source_id.clone(), o.attempt)
    });
    if cfg!(any(target_os = "windows", target_os = "macos")) && source_id.is_none() {
        model.live.voice.own_stream.update(cx, |o, cx| {
            o.set_error(Some("Pick a screen or window to share first.".into()), cx);
            o.set_phase(OwnStreamPhase::Idle, cx);
        });
        return;
    }
    let st = StreamSettings::of(model.settings.read(cx).get());
    let share_audio = can_pick_stream_audio_apps() && st.share_audio;

    // On Windows and macOS, when streaming a window with sound on in "Only these" mode,
    // automatically include the chosen window's owning app for this stream.
    let resolve_window_audio = cfg!(any(target_os = "windows", target_os = "macos"))
        && share_audio
        && st.audio_mode == StreamAudioMode::Selected
        && source_id.as_deref().is_some_and(|id| id.starts_with("window:"));
    if resolve_window_audio {
        let model_for_task = model.clone();
        let source_for_lookup = source_id.clone();
        cx.spawn(async move |cx| {
            let owner_id = list_stream_audio_apps(source_for_lookup)
                .await
                .ok()
                .and_then(|(_, apps)| apps.into_iter().find(|a| a.owns_window_source).map(|a| normalize_app_id(&a.id)))
                .filter(|id| !id.is_empty());
            let _ = cx.update(|cx| {
                let current = model_for_task.live.voice.own_stream.read(cx).attempt == attempt
                    && model_for_task.live.voice.own_stream.read(cx).phase == OwnStreamPhase::Starting;
                if !current {
                    return;
                }
                let latest = StreamSettings::of(model_for_task.settings.read(cx).get());
                if let Some(id) = owner_id
                    && !latest.audio_apps.contains(&id)
                {
                    model_for_task.live.voice.own_stream.update(cx, |o, cx| o.set_auto_audio_app(Some(id), cx));
                }
                launch_screen_share(&model_for_task, key, source_id, attempt, latest, share_audio, cx);
            });
        })
        .detach();
        return;
    }

    launch_screen_share(&model, key, source_id, attempt, st, share_audio, cx);
}

fn launch_screen_share(
    model: &Model,
    key: Option<VoiceKey>,
    source_id: Option<String>,
    attempt: u64,
    st: StreamSettings,
    share_audio: bool,
    cx: &mut App,
) {
    let model = model.clone();
    // Auto doesn't pin the codec, so a machine without a hardware encoder for it still
    // streams, in software (`StreamSettings::start_codecs`).
    let first_probed = model.live.voice.codecs.read(cx).encoders.first().map(|e| e.codec);
    let (initial, enforced) = st.start_codecs(first_probed);
    let (width, height) = st.resolution.request_size();
    let audio_apps = model.live.voice.own_stream.read(cx).effective_audio_apps(&st.audio_apps);
    let clippable_gop = st.allow_clipping
        && key.as_ref().is_some_and(|k| {
            model
                .community(k.0, cx)
                .is_some_and(|c| c.clips.read(cx).config.dvr_mode != 0)
        });
    let args = api::streaming::StartScreenShareArgs {
        server_id: key.as_ref().map(|k| k.0.wire()),
        channel_id: key.as_ref().map(|k| k.1.to_string()),
        fps: st.fps,
        width,
        height,
        video_bitrate_kbps: st.effective_bitrate_kbps(initial),
        share_audio,
        audio_bitrate_kbps: st.audio_bitrate_kbps,
        initial_codec: initial.wire(),
        enforced_codec: enforced.wire(),
        source_id,
        native_encode: Some(true),
        include_cursor: Some(st.include_cursor),
        detail: Some(st.detail()),
        chroma_444: Some(st.chroma_444),
        audio_mode: Some(st.audio_mode.as_setting().to_string()),
        audio_apps: Some(audio_apps),
        takeover_enabled: Some(model.settings.read(cx).get().allow_remote_control),
        takeover_friends_only: Some(model.settings.read(cx).get().remote_control_friends_only),
        annotations_enabled: Some(model.settings.read(cx).get().allow_stream_annotations),
        annotations_friends_only: Some(model.settings.read(cx).get().stream_annotations_friends_only),
        blocked_annotators: Some(model.settings.read(cx).get().annotation_blocked_uids.clone()),
        auto_bitrate: Some(st.auto_bitrate),
        allow_clipping: Some(st.allow_clipping),
        clippable_gop: Some(clippable_gop),
        source_app: model.live.voice.own_stream.read(cx).source_app.clone(),
    };
    let fps = st.fps;
    let unnamed = st.start_codec();
    call(cx, api::streaming::start_screen_share(args), move |result, cx| {
        let current = model.live.voice.own_stream.read(cx).attempt == attempt
            && model.live.voice.own_stream.read(cx).phase == OwnStreamPhase::Starting;
        match result {
            Ok(size) if current => {
                let live = LiveStream {
                    // What the stream really encodes in, as the core reports it (Auto's
                    // pick, or the software encoder an unpinned start fell through to).
                    codec: match VideoCodec::from_wire(size.codec as i32) {
                        VideoCodec::Unknown => unnamed,
                        started => started,
                    },
                    enforced,
                    width: size.width,
                    height: size.height,
                    fps,
                    has_audio: share_audio,
                    encoder: size.encoder.into(),
                    server: key.as_ref().map(|k| k.0),
                    channel: key.as_ref().map(|k| k.1.clone()),
                };
                model.live.voice.own_stream.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Live(live.clone()), cx));
                let me = model.auth.read(cx).uid;
                if me > 0 {
                    let focused = model.live.voice.watching.read(cx).focused;
                    model.live.voice.annotations.update(cx, |a, cx| a.clear_stream(me, focused, cx));
                    model.live.voice.watching.update(cx, |w, cx| w.add(me, cx));
                }
                super::calls::announce_stream_start(&model, &live, cx);
                play(&model, Sound::StreamStart, cx);
            }
            Ok(_) => {
                // The session ended while starting (a stop, a failure event): don't
                // resurrect it as live.
                cx.spawn(async move |_| stop_stream_engine(key.as_ref()).await).detach();
                model.live.voice.own_stream.update(cx, |o, cx| {
                    o.set_error(Some("Stream ended while starting".into()), cx)
                });
            }
            Err(e) => model.live.voice.own_stream.update(cx, |o, cx| {
                o.set_error(Some(e.js_string()), cx);
                o.set_phase(OwnStreamPhase::Idle, cx);
            }),
        }
    });
}

/// "Stop sharing" (the user panel, the dock): the stream ends and is announced as ended.
pub fn stop_stream(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    play(&model, Sound::StreamStop, cx);
    let key = model.live.voice.session.read(cx).connected();
    cx.spawn(async move |_| stop_stream_engine(key.as_ref()).await).detach();
    model.live.voice.own_stream.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Idle, cx));
    let me = model.auth.read(cx).uid;
    if me > 0 {
        let focused_before = model.live.voice.watching.read(cx).focused;
        model.live.voice.watching.update(cx, |w, cx| w.remove(me, cx));
        model.live.voice.annotations.update(cx, |a, cx| a.clear_stream(me, focused_before, cx));
    }
    super::calls::announce_stream_stop(&model, cx);
}

/// Apply the current saved `StreamSettings` (resolution, FPS, bitrate) to an already-live
/// stream in-place without stopping capture, stream audio, or dropping viewers.
pub fn update_live_stream_params(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let (live, seq) = model.live.voice.own_stream.update(cx, |o, cx| {
        let Some(live) = o.live().cloned() else {
            return (None, o.reconfig_seq);
        };
        o.reconfig_seq = o.reconfig_seq.wrapping_add(1);
        o.set_reconfiguring(true, cx);
        (Some(live), o.reconfig_seq)
    });
    let Some(live) = live else { return };
    let st = StreamSettings::of(model.settings.read(cx).get());
    let (width, height) = st.resolution.request_size();
    let clippable_gop = st.allow_clipping
        && live.server.is_some_and(|srv| {
            model
                .community(srv, cx)
                .is_some_and(|c| c.clips.read(cx).config.dvr_mode != 0)
        });
    let args = api::streaming::UpdateStreamParamsArgs {
        width,
        height,
        fps: st.fps,
        video_bitrate_kbps: st.effective_bitrate_kbps(live.codec),
        auto_bitrate: Some(st.auto_bitrate),
        detail: Some(st.detail()),
        chroma_444: Some(st.chroma_444),
        clippable_gop: Some(clippable_gop),
    };
    let fps = st.fps;
    call(cx, api::streaming::update_stream_params(args), move |result, cx| {
        let still_current = model.live.voice.own_stream.read(cx).reconfig_seq == seq
            && model.live.voice.own_stream.read(cx).is_live();
        if !still_current {
            return;
        }
        match result {
            Ok(res) => {
                let updated = model.live.voice.own_stream.update(cx, |o, cx| {
                    o.set_reconfiguring(false, cx);
                    let Some(cur) = o.live().cloned() else { return None };
                    let next = LiveStream {
                        codec: match VideoCodec::from_wire(res.codec as i32) {
                            VideoCodec::Unknown => cur.codec,
                            c => c,
                        },
                        width: res.width,
                        height: res.height,
                        fps,
                        encoder: if res.encoder.is_empty() { cur.encoder } else { res.encoder.into() },
                        ..cur
                    };
                    o.set_phase(OwnStreamPhase::Live(next.clone()), cx);
                    Some(next)
                });
                if let Some(next) = updated {
                    super::calls::announce_stream_start(&model, &next, cx);
                }
            }
            Err(e) => {
                log::warn!("[stream] live parameter update failed: {e}");
                model.live.voice.own_stream.update(cx, |o, cx| o.set_reconfiguring(false, cx));
                model
                    .toasts
                    .update(cx, |t, cx| t.error("Couldn't update stream quality", Some(e.js_string()), cx));
            }
        }
    });
}

/// Toggle stream audio on/off (saved to settings, and if a stream is currently live,
/// starts or stops `AudioStreamEngine` immediately without touching video).
pub fn set_live_stream_audio(enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    if enabled && !can_pick_stream_audio_apps() {
        return;
    }
    update_stream_settings(|st| st.share_audio = enabled, cx);
    if !model.live.voice.own_stream.read(cx).is_live() {
        return;
    }
    let st = StreamSettings::of(model.settings.read(cx).get());
    let source_id = model.live.voice.own_stream.read(cx).source_id.clone();

    let resolve_window_audio = cfg!(any(target_os = "windows", target_os = "macos"))
        && enabled
        && st.audio_mode == StreamAudioMode::Selected
        && source_id.as_deref().is_some_and(|id| id.starts_with("window:"));
    if resolve_window_audio {
        let model_task = model.clone();
        cx.spawn(async move |cx| {
            let owner_id = list_stream_audio_apps(source_id)
                .await
                .ok()
                .and_then(|(_, apps)| apps.into_iter().find(|a| a.owns_window_source).map(|a| normalize_app_id(&a.id)))
                .filter(|id| !id.is_empty());
            let _ = cx.update(|cx| {
                if !model_task.live.voice.own_stream.read(cx).is_live() {
                    return;
                }
                let latest = StreamSettings::of(model_task.settings.read(cx).get());
                if !latest.share_audio {
                    return;
                }
                if let Some(id) = owner_id
                    && !latest.audio_apps.contains(&id)
                {
                    model_task.live.voice.own_stream.update(cx, |o, cx| o.set_auto_audio_app(Some(id), cx));
                }
                apply_live_stream_audio(&model_task, true, latest, cx);
            });
        })
        .detach();
        return;
    }
    apply_live_stream_audio(&model, enabled, st, cx);
}

fn apply_live_stream_audio(model: &Model, enabled: bool, st: StreamSettings, cx: &mut App) {
    let model = model.clone();
    let audio_apps = model.live.voice.own_stream.read(cx).effective_audio_apps(&st.audio_apps);
    let args = api::streaming::SetStreamAudioEnabledArgs {
        enabled,
        audio_bitrate_kbps: st.audio_bitrate_kbps,
        audio_mode: Some(st.audio_mode.as_setting().to_string()),
        audio_apps: Some(audio_apps),
    };
    call(cx, api::streaming::set_stream_audio_enabled(args), move |result, cx| {
        if !model.live.voice.own_stream.read(cx).is_live() {
            return;
        }
        match result {
            Ok(active) => {
                let updated = model.live.voice.own_stream.update(cx, |o, cx| {
                    let Some(cur) = o.live().cloned() else { return None };
                    let next = LiveStream { has_audio: active, ..cur };
                    o.set_phase(OwnStreamPhase::Live(next.clone()), cx);
                    Some(next)
                });
                if let Some(next) = updated {
                    super::calls::announce_stream_start(&model, &next, cx);
                }
            }
            Err(e) => {
                log::warn!("[stream-audio] mid-stream audio toggle failed: {e}");
                update_stream_settings(|s| s.share_audio = !enabled, cx);
                model
                    .toasts
                    .update(cx, |t, cx| t.warning("Couldn't change stream sound", Some(e.js_string()), cx));
            }
        }
    });
}

/// Swap the capture source of a live stream in-place (Windows: picked from Go Live grid;
/// Linux: opens the OS ScreenCast portal picker). Failure or portal cancellation leaves
/// the existing stream running uninterrupted.
pub fn switch_stream_source(
    source_id: Option<String>,
    source_label: Option<SharedString>,
    source_app: Option<String>,
    is_window: bool,
    source_icon: Option<std::sync::Arc<gpui::RenderImage>>,
    cx: &mut App,
) {
    let Some(model) = model(cx) else {
        if let Some(icon) = source_icon {
            cx.drop_image(icon, None);
        }
        return;
    };
    let seq = model.live.voice.own_stream.update(cx, |o, cx| {
        if !o.is_live() {
            return None;
        }
        o.reconfig_seq = o.reconfig_seq.wrapping_add(1);
        o.set_error(None, cx);
        o.set_reconfiguring(true, cx);
        Some(o.reconfig_seq)
    });
    let Some(seq) = seq else {
        if let Some(icon) = source_icon {
            cx.drop_image(icon, None);
        }
        return;
    };
    let args = api::streaming::SwitchStreamSourceArgs {
        source_id: source_id.clone(),
        source_app: source_app.clone(),
    };
    call(cx, api::streaming::switch_stream_source(args), move |result, cx| {
        let still_current = model.live.voice.own_stream.read(cx).reconfig_seq == seq
            && model.live.voice.own_stream.read(cx).is_live();
        if !still_current {
            if let Some(icon) = source_icon {
                cx.drop_image(icon, None);
            }
            return;
        }
        match result {
            Ok(res) => {
                let updated = model.live.voice.own_stream.update(cx, |o, cx| {
                    o.set_reconfiguring(false, cx);
                    o.set_error(None, cx);
                    o.set_source(source_id.clone(), cx);
                    o.set_source_app(source_app.clone(), cx);
                    o.set_source_display(source_label, is_window, source_icon, cx);
                    let Some(cur) = o.live().cloned() else { return None };
                    let next = LiveStream {
                        codec: match VideoCodec::from_wire(res.codec as i32) {
                            VideoCodec::Unknown => cur.codec,
                            c => c,
                        },
                        width: res.width,
                        height: res.height,
                        encoder: if res.encoder.is_empty() { cur.encoder } else { res.encoder.into() },
                        ..cur
                    };
                    o.set_phase(OwnStreamPhase::Live(next.clone()), cx);
                    Some(next)
                });
                if let Some(next) = updated {
                    super::calls::announce_stream_start(&model, &next, cx);
                    // On Windows, keep auto-included window audio aligned when switching windows/screens
                    // in "Only these" audio mode without restarting the audio mixer.
                    if cfg!(any(target_os = "windows", target_os = "macos")) && next.has_audio {
                        let st = StreamSettings::of(model.settings.read(cx).get());
                        if st.audio_mode == StreamAudioMode::Selected {
                            if source_id.as_deref().is_some_and(|id| id.starts_with("window:")) {
                                let model_task = model.clone();
                                cx.spawn(async move |cx| {
                                    let owner_id = list_stream_audio_apps(source_id)
                                        .await
                                        .ok()
                                        .and_then(|(_, apps)| {
                                            apps.into_iter().find(|a| a.owns_window_source).map(|a| normalize_app_id(&a.id))
                                        })
                                        .filter(|id| !id.is_empty());
                                    let _ = cx.update(|cx| {
                                        if !model_task.live.voice.own_stream.read(cx).is_live() {
                                            return;
                                        }
                                        let latest = StreamSettings::of(model_task.settings.read(cx).get());
                                        let auto = owner_id.filter(|id| !latest.audio_apps.contains(id));
                                        model_task.live.voice.own_stream.update(cx, |o, cx| o.set_auto_audio_app(auto, cx));
                                        push_live_audio_filter(&model_task, cx);
                                    });
                                })
                                .detach();
                            } else {
                                model.live.voice.own_stream.update(cx, |o, cx| o.set_auto_audio_app(None, cx));
                                push_live_audio_filter(&model, cx);
                            }
                        }
                    }
                }
            }
            Err(e) => {
                if let Some(icon) = source_icon {
                    cx.drop_image(icon, None);
                }
                let msg = e.js_string();
                let lower = msg.to_lowercase();
                let cancelled = lower.contains("cancel") || lower.contains("dismissed");
                model.live.voice.own_stream.update(cx, |o, cx| {
                    o.set_reconfiguring(false, cx);
                    if !cancelled {
                        o.set_error(Some(msg.clone()), cx);
                    }
                });
                if !cancelled {
                    log::warn!("[stream] source switch failed: {msg}");
                    model
                        .toasts
                        .update(cx, |t, cx| t.error("Couldn't switch stream source", Some(msg), cx));
                }
            }
        }
    });
}

/// Why a stream ended without the user pressing Stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEnd {
    /// The shared window closed, the monitor went, the desktop's "stop sharing".
    Source,
    /// The capture or the encoder broke (the core's reason, logged).
    Failed(String),
}

/// The one end-of-stream path for an end the user didn't ask for (`endStreamFromCapture`):
/// the engine is stopped, the LIVE state clears, fullscreen of our own stream is left, a
/// DM-call peer hears STREAM_STOP, and the user sees why.
pub fn end_stream_from_capture(end: StreamEnd, notify: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    if let StreamEnd::Failed(reason) = &end {
        log::error!("[stream] stream failed: {reason}");
    }
    let was_live = !matches!(model.live.voice.own_stream.read(cx).phase, OwnStreamPhase::Idle);
    cx.spawn(async move |_| stop_stream_engine(None).await).detach();
    if !was_live {
        return;
    }
    model.live.voice.own_stream.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Idle, cx));
    let me = model.auth.read(cx).uid;
    let in_call = model.live.voice.session.read(cx).call_peer.is_some();
    let focused_before = model.live.voice.watching.read(cx).focused;
    model.live.voice.watching.update(cx, |w, cx| {
        if w.focused == Some(me) && in_call && w.fullscreen {
            w.set_fullscreen(false, cx);
        }
        if me > 0 {
            w.remove(me, cx);
        }
    });
    if me > 0 {
        model
            .live
            .voice
            .annotations
            .update(cx, |a, cx| a.clear_stream(me, focused_before, cx));
    }
    super::calls::announce_stream_stop(&model, cx);
    play(&model, Sound::StreamStop, cx);
    if !notify {
        return;
    }
    model.toasts.update(cx, |t, cx| match end {
        StreamEnd::Source => t.info("Stream ended", Some("The shared screen or window is no longer available.".into()), cx),
        StreamEnd::Failed(_) => {
            t.error("Stream stopped", Some("The GPU encoder or screen capture stopped. Try going live again.".into()), cx)
        }
    });
}

// ── Codec capabilities ──────────────────────────────────────────────────────

fn cap_values(caps: &[CodecCap]) -> Vec<api::streaming::CodecCapValue> {
    caps.iter()
        .map(|c| api::streaming::CodecCapValue {
            codec: c.codec.wire(),
            max_width: c.max_width,
            max_height: c.max_height,
            max_fps: c.max_fps,
        })
        .collect()
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
async fn probe_encoders(force: bool) -> Result<Vec<EncoderCap>, UiError> {
    let raw = if force {
        let res = core(api::streaming::probe_native_encoders()).await;
        #[cfg(target_os = "linux")]
        if crate::core::is_running() {
            // SAFETY: `malloc_trim(0)` returns unused glibc heap pages allocated during live
            // GPU encoder probing back to the OS.
            unsafe {
                libc::malloc_trim(0);
            }
        }
        res?
    } else {
        core(api::streaming::cached_native_encoders()).await?
    };
    Ok(raw
        .into_iter()
        .map(|c| EncoderCap {
            codec: VideoCodec::from_wire(c.codec),
            max_width: c.max_width,
            max_height: c.max_height,
            max_fps: c.max_fps,
            hardware: c.hardware,
            backend: c.backend.into(),
            label: c.label.into(),
            max_pixel_rate: c.max_pixel_rate,
            chroma_444: c.chroma_444,
            chroma_444_label: c.chroma_444_label.map(Into::into),
        })
        .collect())
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
async fn probe_encoders(_force: bool) -> Result<Vec<EncoderCap>, UiError> {
    Ok(Vec::new())
}

/// Retained for API compatibility; hardware encoders are fingerprinted in
/// `<user_data>/encoder_probe.json` by `decibell-core` so no timed live re-probe runs during calls.
pub const ENCODER_REPROBE_DELAY: Duration = Duration::from_secs(15);

/// Ask the decoder probe (the video crate's: a real probe, off the UI thread, kept per GPU
/// and driver), keep its answer and ship it to the core. Returns what is advertised.
async fn refresh_decode_caps(model: &Model, force: bool, cx: &mut AsyncApp) -> Vec<CodecCap> {
    let probe = cx.update(|cx| model.live.voice.codecs.read(cx).decoder_probe.clone());
    let report = match &probe {
        Some(p) => p.probe(force).await,
        None => DecodeReport::default(),
    };
    let (decode, encode) = cx.update(|cx| {
        model.live.voice.codecs.update(cx, |c, cx| {
            c.set_decode(report, cx);
            // The advertised encoders follow what decodes: shipped again once they are loaded.
            (c.decode.clone(), c.loaded.then(|| c.encode.clone()))
        })
    });
    let _ = core(api::streaming::set_decoder_caps(api::streaming::SetDecoderCapsArgs { decoder_caps: cap_values(&decode) })).await;
    if let Some(encode) = encode {
        let _ = core(api::streaming::set_encoder_caps(api::streaming::SetEncoderCapsArgs { encoder_caps: cap_values(&encode) })).await;
    }
    decode
}

/// The decode capabilities alone: what the app runs once its first frame is on screen (and
/// again when the GPU device was replaced or a decoder was given up), so a voice join
/// advertises what was really probed. Cheap when nothing changed (the video crate keeps
/// the answer); opens no encoder.
pub fn load_decode_caps(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    cx.spawn(async move |cx| {
        refresh_decode_caps(&model, false, cx).await;
    })
    .detach();
}

/// Ship the decode capabilities the store holds to the core (its caps are in memory: after
/// every start of the core). Nothing while the store has none.
pub fn ship_decode_caps(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let decode = model.live.voice.codecs.read(cx).decode.clone();
    if decode.is_empty() {
        return;
    }
    fire(
        "set_decoder_caps",
        async move {
            api::streaming::set_decoder_caps(api::streaming::SetDecoderCapsArgs { decoder_caps: cap_values(&decode) }).await.map(|_| ())
        },
        cx,
    );
}

/// The one loader of the codec capabilities: the decode probe's answer, the encoders (from
/// `decibell-core`'s fingerprinted `encoder_probe.json` cache when `!force`, else a fresh
/// hardware probe, off the UI thread), the encoders we can also decode shipped to the core
/// with the decode caps, and Settings → Codecs' toggles.
/// `force`: Settings' "Refresh codec capabilities" (both probes run again).
///
/// Never at start: the first-ever encoder probe opens encoder sessions. Whoever needs the
/// caps first calls this (the first voice session, the Go Live dialog, Settings → Codecs);
/// callers while a load runs share it, and a forced one asked for meanwhile runs after it.
pub fn init_codec_caps(force: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    if !model.live.voice.codecs.update(cx, |c, cx| c.begin_load(force, cx)) {
        return;
    }
    model.layout.update(cx, |l, cx| {
        for key in codecs::STALE_CAPS_KEYS {
            l.set_extra::<()>(key, None, cx);
        }
    });
    cx.spawn(async move |cx| {
        refresh_decode_caps(&model, force, cx).await;
        let encoders = match probe_encoders(force).await {
            Ok(caps) => {
                cx.update(|cx| model.layout.update(cx, |l, cx| l.set_extra(codecs::ENCODER_CAPS_KEY, Some(&caps), cx)));
                caps
            }
            Err(e) => {
                log::error!("[encoderProbe/native] probe failed: {e}");
                Vec::new()
            }
        };
        let toggles = core(api::streaming::get_codec_settings()).await;
        let (encode, again) = cx.update(|cx| {
            model.live.voice.codecs.update(cx, |c, cx| {
                if let Ok(t) = &toggles {
                    c.set_toggles(t.use_av1, t.use_h265, cx);
                }
                c.set_encoders(encoders, cx);
                (c.encode.clone(), c.end_load(cx))
            })
        });
        let _ = core(api::streaming::set_encoder_caps(api::streaming::SetEncoderCapsArgs { encoder_caps: cap_values(&encode) })).await;
        if again {
            cx.update(|cx| init_codec_caps(true, cx));
        }
    })
    .detach();
}

/// Settings → Codecs' AV1 / H.265 switches (`setUseAv1` / `setUseH265`): optimistic, the
/// core persists them and re-filters its advertisement; rolled back on failure.
pub fn set_codec_toggles(use_av1: bool, use_h265: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let (prev_av1, prev_h265) = {
        let c = model.live.voice.codecs.read(cx);
        (c.use_av1, c.use_h265)
    };
    model.live.voice.codecs.update(cx, |c, cx| c.set_toggles(use_av1, use_h265, cx));
    call(
        cx,
        api::streaming::set_codec_settings(api::streaming::CodecSettingsValue { use_av1, use_h265 }),
        move |result, cx| {
            if let Err(e) = result {
                log::error!("[codecSettings] {e}");
                model.live.voice.codecs.update(cx, |c, cx| c.set_toggles(prev_av1, prev_h265, cx));
                model.toasts.update(cx, |t, cx| t.error("Failed to update codec setting", None, cx));
            }
        },
    );
}

/// `keyframe_requested`: the native encoder owns keyframes (`force_keyframe`).
pub fn force_keyframe(cx: &mut App) {
    fire("force_keyframe", api::streaming::force_keyframe(), cx);
}

#[cfg(test)]
#[path = "voice_prefs_tests.rs"]
mod voice_prefs_tests;
