//! The M3 router against recorded event sequences (built by hand), through the real queue
//! and pump: voice rosters with our own moves, force-move / disconnect, a reconnect's
//! resync, streams, the call state machine against a fake transport and the test clock,
//! presence routing, hotkey routing, E2EE prompts, the device notice, sign-out. No core,
//! no network: every core call answers "not running" at once, except calls, which go
//! through the fake.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use decibell_core::events::*;
use decibell_core::hotkeys::Action;
use futures::future::LocalBoxFuture;
use gpui::{SharedString, TestAppContext};

use crate::Model;
use crate::error::UiError;
use crate::ids::{ChannelId, ServerId, Uid};
use crate::live::calls::{CallStatus, CallTransport, ConnectArgs, OutSignal, Prepared, RING_TIMEOUT};
use crate::live::e2ee::{E2eeStatus, PassphraseMode};
use crate::live::presence::DisplayStatus;
use crate::live::voice::rosters::SELF_MOVE_TIMEOUT;
use crate::live::{Cue, Sound};
use crate::pump::Incoming;
use crate::stores::navigation::ActiveView;
use crate::stores::toasts::Severity;

// ── Harness ─────────────────────────────────────────────────────────────────

const ME: Uid = 7;

fn deliver(model: &Model, cx: &mut TestAppContext, events: impl IntoIterator<Item = CoreEvent>) {
    for event in events {
        model.sink().queue().push(Incoming::Core(event));
    }
    cx.run_until_parked();
}

fn cues(model: &Model, cx: &mut TestAppContext) -> Rc<RefCell<Vec<Cue>>> {
    let seen: Rc<RefCell<Vec<Cue>>> = Rc::default();
    cx.update(|cx| {
        let seen = seen.clone();
        cx.subscribe(&model.live.cues, move |_, c: &Cue, _| seen.borrow_mut().push(*c)).detach();
    });
    seen
}

fn toasts(model: &Model, cx: &mut TestAppContext) -> Vec<(Severity, String, Option<String>)> {
    model.toasts.read_with(cx, |t, _| {
        t.toasts().iter().map(|t| (t.severity, t.title.to_string(), t.body.as_ref().map(|b| b.to_string()))).collect()
    })
}

fn channel(id: &str, kind: &str) -> ChannelInfoPayload {
    ChannelInfoPayload {
        id: id.into(),
        name: id.into(),
        r#type: kind.into(),
        voice_bitrate_kbps: 64,
        retention_days_text: 0,
        retention_days_image: 0,
        retention_days_video: 0,
        retention_days_document: 0,
        retention_days_audio: 0,
        my_permissions: u64::MAX,
        slowmode_seconds: 0,
        encrypted: false,
        permissions_synced: false,
        category_sync: false,
        topic: String::new(),
        forum_tags: vec![],
        default_auto_archive_minutes: 0,
        default_forum_sort: 0,
        require_forum_tag: false,
        last_message_id: 0,
        voice_user_limit: 0,
    }
}

fn auth_ok() -> CoreEvent {
    CoreEvent::CommunityAuthResponded(CommunityAuthRespondedPayload {
        server_id: "1".into(),
        requested_server_id: "1".into(),
        host: "127.0.0.11".into(),
        port: 8082,
        success: true,
        message: String::new(),
        channels: vec![channel("general", "text"), channel("lounge", "voice"), channel("squad", "voice")],
        error_code: String::new(),
        server_name: "Daily Gaming".into(),
        server_description: String::new(),
        owner_username: "alice".into(),
        owner_uid: 1,
        attachment_port: 0,
        max_attachment_bytes: 0,
        public_listing: true,
        rejoin: false,
        threads: vec![],
        read_states: vec![],
    })
}

fn signed_in(cx: &mut TestAppContext) -> Model {
    let model = cx.update(|cx| Model::init(cx, None));
    deliver(
        &model,
        cx,
        [
            CoreEvent::LoginSucceeded(LoginSucceededPayload { username: "perf2".into(), uid: ME, renames: true, devices: true }),
            auth_ok(),
        ],
    );
    model
}

fn gaming() -> ServerId {
    ServerId::from_central(1)
}

fn key(channel: &str) -> (ServerId, ChannelId) {
    (gaming(), channel.into())
}

fn presence(channel: &str, uids: &[Uid]) -> CoreEvent {
    CoreEvent::VoicePresenceUpdated(VoicePresenceUpdatedPayload {
        server_id: "1".into(),
        channel_id: channel.into(),
        participants: uids.iter().map(|u| format!("u{u}")).collect(),
        participant_uids: uids.to_vec(),
        user_states: uids
            .iter()
            .map(|u| VoiceUserStatePayload {
                username: format!("u{u}"),
                uid: *u,
                is_muted: false,
                is_deafened: false,
                is_server_muted: false,
                is_server_deafened: false,
                is_suppressed: false,
                voice_frequency: 0,
            })
            .collect(),
        user_capabilities: vec![],
        active_duration_ms: None,
    })
}

fn roster(model: &Model, channel: &str, cx: &mut TestAppContext) -> Vec<Uid> {
    model.live.voice.rosters.read_with(cx, |r, _| r.roster(&key(channel)).to_vec())
}

fn participants(model: &Model, cx: &mut TestAppContext) -> Vec<Uid> {
    model.live.voice.participants.read_with(cx, |p, _| p.uids().collect())
}

fn stream(owner: Uid) -> StreamInfoPayload {
    StreamInfoPayload {
        stream_id: format!("{owner}_screen"),
        owner_username: format!("u{owner}"),
        owner_uid: owner,
        has_audio: false,
        resolution_width: 1920,
        resolution_height: 1080,
        fps: 60,
        current_codec: 1,
        enforced_codec: 0,
        watcher_count: 0,
        takeover_enabled: false,
        takeover_friends_only: false,
        annotations_enabled: true,
        annotations_friends_only: false,
        clippable: false,
        source_app: String::new(),
    }
}

fn streams(channel: &str, owners: &[Uid]) -> CoreEvent {
    CoreEvent::StreamPresenceUpdated(StreamPresenceUpdatedPayload {
        server_id: "1".into(),
        channel_id: channel.into(),
        streams: owners.iter().map(|o| stream(*o)).collect(),
    })
}

// ── Voice ───────────────────────────────────────────────────────────────────

/// Our own join shows at once; others' presence arriving meanwhile is corrected; the
/// join / leave sounds play for others in the connected channel only; a moderator's move
/// rebuilds the stage from the destination's roster; a disconnect takes us out; a
/// community's re-authentication drops its rosters until its snapshot arrives.
#[gpui::test]
fn voice_rosters_under_event_sequences(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let cues = cues(&model, cx);
    deliver(&model, cx, [presence("lounge", &[2]), presence("squad", &[3, 4])]);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    assert_eq!(roster(&model, "lounge", cx), vec![2, ME], "shown in at once");
    assert_eq!(participants(&model, cx), vec![2, ME]);
    // Someone joins before the server processed our JOIN: corrected, and a join sound.
    deliver(&model, cx, [presence("lounge", &[2, 5])]);
    assert_eq!(roster(&model, "lounge", cx), vec![2, 5, ME]);
    assert_eq!(*cues.borrow(), vec![Cue::Play(Sound::UserJoin)]);
    // Elsewhere: no sound.
    deliver(&model, cx, [presence("squad", &[3])]);
    assert_eq!(cues.borrow().len(), 1);
    // The server's confirmation; then 2 leaves.
    deliver(&model, cx, [presence("lounge", &[2, 5, ME]), presence("lounge", &[5, ME])]);
    assert_eq!(roster(&model, "lounge", cx), vec![5, ME]);
    assert_eq!(cues.borrow().last(), Some(&Cue::Play(Sound::UserLeave)));
    assert!(!model.live.voice.rosters.read_with(cx, |r, _| r.has_pending_moves()));

    // A moderator moves us to squad while we are deafened: its roster arrived first (with us
    // in it), and the moved sound still plays even while deafened.
    deliver(
        &model,
        cx,
        [CoreEvent::VoiceStateChanged(VoiceStateChangedPayload { is_muted: true, is_deafened: true })],
    );
    model.live.voice.session.read_with(cx, |s, _| assert!(s.deafened));
    deliver(
        &model,
        cx,
        [
            presence("squad", &[3, ME]),
            presence("lounge", &[5]),
            CoreEvent::VoiceForceNotify(VoiceForceNotifyPayload {
                server_id: "1".into(),
                action: "moved".into(),
                channel_id: "squad".into(),
                actor: "carol".into(),
                actor_uid: 3,
            }),
        ],
    );
    model.live.voice.session.read_with(cx, |s, _| assert_eq!(s.connected(), Some(key("squad"))));
    assert_eq!(participants(&model, cx), vec![3, ME]);
    assert_eq!(cues.borrow().last(), Some(&Cue::Play(Sound::VoiceMoved)));
    assert!(toasts(&model, cx).contains(&(Severity::Info, "Moved".into(), Some("carol moved you to squad.".into()))));

    // Then disconnects us.
    deliver(
        &model,
        cx,
        [CoreEvent::VoiceForceNotify(VoiceForceNotifyPayload {
            server_id: "1".into(),
            action: "disconnected".into(),
            channel_id: String::new(),
            actor: "carol".into(),
            actor_uid: 3,
        })],
    );
    model.live.voice.session.read_with(cx, |s, _| assert!(s.connected().is_none()));
    assert!(participants(&model, cx).is_empty());
    assert_eq!(roster(&model, "squad", cx), vec![3], "shown out at once");
    assert!(toasts(&model, cx).iter().any(|t| t.1 == "Disconnected"));
    // The server agrees; the queue empties.
    deliver(&model, cx, [presence("squad", &[3])]);
    assert!(!model.live.voice.rosters.read_with(cx, |r, _| r.has_pending_moves()));

    // A reconnect: the re-authentication drops the community's rosters (its snapshot
    // lists only non-empty channels), then the snapshot fills them again.
    deliver(&model, cx, [auth_ok()]);
    assert!(roster(&model, "squad", cx).is_empty() && roster(&model, "lounge", cx).is_empty());
    deliver(&model, cx, [presence("squad", &[3, 4])]);
    assert_eq!(roster(&model, "squad", cx), vec![3, 4]);
    // A channel list without squad drops it (hidden or deleted).
    deliver(
        &model,
        cx,
        [CoreEvent::ChannelListUpdated(ChannelListUpdatedPayload { server_id: "1".into(), channels: vec![channel("lounge", "voice")] })],
    );
    assert!(roster(&model, "squad", cx).is_empty());
}

/// A join nothing confirms (the server never answered) is shown as the server has it
/// after 10 s.
#[gpui::test]
fn an_unconfirmed_join_expires(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    assert_eq!(roster(&model, "lounge", cx), vec![ME]);
    cx.executor().advance_clock(SELF_MOVE_TIMEOUT + Duration::from_millis(50));
    cx.run_until_parked();
    assert!(roster(&model, "lounge", cx).is_empty());
}

/// Speaking is its own entity: a speaking event notifies nothing else (the stage, the
/// session and the rosters stay put).
#[gpui::test]
fn speaking_is_apart_from_the_stage(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    deliver(&model, cx, [presence("lounge", &[2])]);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    let counts: Rc<RefCell<[u32; 4]>> = Rc::default();
    cx.update(|cx| {
        let v = model.live.voice.clone();
        let c = counts.clone();
        cx.observe(&v.speaking, move |_, _| c.borrow_mut()[0] += 1).detach();
        let c = counts.clone();
        cx.observe(&v.session, move |_, _| c.borrow_mut()[1] += 1).detach();
        let c = counts.clone();
        cx.observe(&v.participants, move |_, _| c.borrow_mut()[2] += 1).detach();
        let c = counts.clone();
        cx.observe(&v.rosters, move |_, _| c.borrow_mut()[3] += 1).detach();
    });
    deliver(
        &model,
        cx,
        [
            CoreEvent::VoiceUserSpeaking(VoiceUserSpeakingPayload { uid: 2, speaking: true }),
            CoreEvent::VoiceUserSpeaking(VoiceUserSpeakingPayload { uid: 0, speaking: true }),
            CoreEvent::VoiceUserSpeaking(VoiceUserSpeakingPayload { uid: 2, speaking: true }),
        ],
    );
    assert_eq!(counts.borrow()[0], 1, "one batch, one notify");
    assert_eq!(&counts.borrow()[1..], &[0, 0, 0]);
    model.live.voice.speaking.read_with(cx, |s, _| assert!(s.is_speaking(ME), "uid 0 is ourselves"));
}

/// Streams in the connected channel: start / stop sounds for others, a watched stream
/// that ended drops its watch and focus.
#[gpui::test]
fn streams_in_the_connected_channel(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    let cues = cues(&model, cx);
    deliver(&model, cx, [streams("lounge", &[2]), streams("squad", &[9])]);
    assert_eq!(*cues.borrow(), vec![Cue::Play(Sound::StreamStart)]);
    cx.update(|cx| crate::actions::voice::focus_stream(2, cx));
    model.live.voice.watching.update(cx, |w, cx| w.set_fullscreen(true, cx));
    deliver(&model, cx, [streams("lounge", &[])]);
    assert_eq!(cues.borrow().last(), Some(&Cue::Play(Sound::StreamStop)));
    model.live.voice.watching.read_with(cx, |w, _| {
        assert!(w.list().is_empty() && w.focused.is_none() && w.fullscreen);
    });
    model.live.voice.streams.read_with(cx, |s, _| assert!(s.of_user(9).is_some(), "other channels keep theirs"));
}

/// Our own stream is always watched while live in the connected channel, survives switching
/// between other streams, unfocuses on `stop_watching_stream(ME)` without unwatching, and leaves
/// `watching` once the stream ends.
#[gpui::test]
fn own_stream_stays_watched_while_live(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    deliver(&model, cx, [streams("lounge", &[ME, 2, 3])]);
    model.live.voice.watching.read_with(cx, |w, _| {
        assert_eq!(w.list(), &[ME], "own stream is watched automatically once live");
        assert_eq!(w.focused, None, "auto-watching own stream does not steal focus");
    });

    // Focusing own stream then calling `stop_watching_stream(ME)` returns to the grid while
    // keeping our own stream watched.
    cx.update(|cx| crate::actions::voice::focus_stream(ME, cx));
    model.live.voice.watching.read_with(cx, |w, _| assert_eq!(w.focused, Some(ME)));
    cx.update(|cx| crate::actions::voice::stop_watching_stream(ME, cx));
    model.live.voice.watching.read_with(cx, |w, _| {
        assert_eq!(w.list(), &[ME]);
        assert_eq!(w.focused, None);
    });

    // Watching and switching between other people's streams never unwatches our own.
    cx.update(|cx| crate::actions::voice::focus_stream(2, cx));
    cx.update(|cx| crate::actions::voice::switch_to_stream(3, cx));
    model.live.voice.watching.read_with(cx, |w, _| {
        assert_eq!(w.list(), &[ME, 3]);
        assert_eq!(w.focused, Some(3));
    });

    // Once our own stream ends, it leaves `watching`.
    deliver(&model, cx, [streams("lounge", &[3])]);
    model.live.voice.watching.read_with(cx, |w, _| {
        assert_eq!(w.list(), &[3]);
    });
}

/// Strict voice: without keys the passphrase prompt opens instead of a join.
#[gpui::test]
fn no_keys_no_voice(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    deliver(
        &model,
        cx,
        [CoreEvent::E2eeStatusChanged(E2eeStatusPayload { supported: true, status: "not_set_up".into(), key_id: 0, fingerprint: String::new() })],
    );
    cx.update(|cx| crate::actions::voice::click_voice_channel(gaming(), "lounge".into(), cx));
    cx.run_until_parked();
    model.live.e2ee.read_with(cx, |e, _| assert_eq!(e.passphrase.as_ref().map(|f| f.mode), Some(PassphraseMode::Setup)));
    assert!(toasts(&model, cx).iter().any(|t| t.1 == "Set up encryption to join voice"));
    model.live.voice.session.read_with(cx, |s, _| assert!(s.connected().is_none()));
    // Locked: the unlock prompt (it also opened on its own at the first report).
    deliver(
        &model,
        cx,
        [CoreEvent::E2eeStatusChanged(E2eeStatusPayload { supported: true, status: "locked".into(), key_id: 1, fingerprint: String::new() })],
    );
    model.live.e2ee.read_with(cx, |e, _| assert_eq!(e.status, E2eeStatus::Locked));
}

/// Without CONNECT_VOICE in a channel (the server's resolved bits) the sidebar's click is refused
/// with the renderer's toast and nothing joins; a channel with no bits sent is not gated.
#[gpui::test]
fn a_voice_channel_without_connect_is_refused_with_a_toast(cx: &mut TestAppContext) {
    use crate::stores::permissions::perm;
    let model = signed_in(cx);
    let mut gated = channel("lounge", "voice");
    gated.my_permissions = perm::VIEW_CHANNEL | perm::SPEAK;
    deliver(&model, cx, [CoreEvent::ChannelListUpdated(ChannelListUpdatedPayload { server_id: "1".into(), channels: vec![gated] })]);
    cx.update(|cx| crate::actions::voice::click_voice_channel(gaming(), "lounge".into(), cx));
    cx.run_until_parked();
    assert!(
        toasts(&model, cx).iter().any(|t| t.0 == Severity::Error && t.1 == "You don't have permission to join this voice channel."),
        "{:?}",
        toasts(&model, cx)
    );
    model.live.voice.session.read_with(cx, |s, _| assert!(s.connected().is_none() && !s.media_session_active()));
}

/// Full voice channels refuse regular members, while MOVE_MEMBERS holders and the server owner
/// bypass the limit (matching Discord).
#[gpui::test]
fn voice_user_limit_blocks_regular_members_but_allows_move_members_and_owner(cx: &mut TestAppContext) {
    use crate::stores::permissions::perm;
    let model = signed_in(cx);
    let mut limited = channel("limited", "voice");
    limited.my_permissions = perm::VIEW_CHANNEL | perm::CONNECT_VOICE | perm::SPEAK;
    limited.voice_user_limit = 2;
    deliver(
        &model,
        cx,
        [
            CoreEvent::ChannelListUpdated(ChannelListUpdatedPayload { server_id: "1".into(), channels: vec![limited.clone()] }),
            presence("limited", &[2, 3]),
        ],
    );
    // Regular member: refused with toast, never enters voice.
    cx.update(|cx| crate::actions::voice::click_voice_channel(gaming(), "limited".into(), cx));
    cx.run_until_parked();
    assert!(
        toasts(&model, cx).iter().any(|t| t.0 == Severity::Error && t.1 == "This voice channel is full."),
        "{:?}",
        toasts(&model, cx)
    );
    model.live.voice.session.read_with(cx, |s, _| assert!(s.connected().is_none()));

    // With MOVE_MEMBERS: allowed even when full (and even over the limit).
    let mut with_move = limited.clone();
    with_move.my_permissions = perm::VIEW_CHANNEL | perm::CONNECT_VOICE | perm::SPEAK | perm::MOVE_MEMBERS;
    deliver(
        &model,
        cx,
        [
            CoreEvent::ChannelListUpdated(ChannelListUpdatedPayload { server_id: "1".into(), channels: vec![with_move] }),
            presence("limited", &[2, 3, 4]),
        ],
    );
    let ok = cx.update(|cx| crate::actions::voice::check_voice_join(&model, gaming(), &"limited".into(), cx));
    assert_eq!(ok, Ok(()));

    // When a race causes the server to reject a join with MOD_ACTION_RES(action="voice"),
    // the optimistic voice session is rolled back cleanly.
    cx.update(|cx| {
        crate::actions::voice::begin_join(&model, gaming(), "limited".into(), cx);
        model.nav.update(cx, |n, cx| n.set_active_view(ActiveView::Voice, cx));
    });
    deliver(
        &model,
        cx,
        [CoreEvent::ModActionResponded(ModActionRespondedPayload {
            server_id: "1".into(),
            action: "voice".into(),
            success: false,
            message: "This voice channel is full.".into(),
            username: "perf2".into(),
            uid: ME,
        })],
    );
    model.live.voice.session.read_with(cx, |s, _| assert!(s.connected().is_none()));
    assert_ne!(model.nav.read_with(cx, |n, _| n.active_view), ActiveView::Voice);
}

/// A join the core fails puts us back out of voice and is only logged (the renderer's
/// `joinVoiceChannel` catch), with no toast. (No core runs here: every core call fails.)
#[gpui::test]
fn a_failed_join_puts_us_back_out_of_voice_without_a_toast(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    deliver(
        &model,
        cx,
        [CoreEvent::E2eeStatusChanged(E2eeStatusPayload { supported: true, status: "ready".into(), key_id: 1, fingerprint: String::new() })],
    );
    let before = toasts(&model, cx).len();
    cx.update(|cx| crate::actions::voice::click_voice_channel(gaming(), "lounge".into(), cx));
    cx.run_until_parked();
    model.live.voice.session.read_with(cx, |s, _| assert!(s.connected().is_none(), "still shown in voice after a failed join"));
    assert_eq!(toasts(&model, cx).len(), before, "a failed join is only logged: {:?}", toasts(&model, cx));
}

/// A join asks the core for the channel's own bitrate (the admin's choice, `voice_bitrate_kbps`).
#[gpui::test]
fn a_join_asks_for_the_channels_bitrate(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let mut squad = channel("squad", "voice");
    squad.voice_bitrate_kbps = 96;
    deliver(&model, cx, [CoreEvent::ChannelListUpdated(ChannelListUpdatedPayload { server_id: "1".into(), channels: vec![squad] })]);
    let plan = cx.update(|cx| crate::actions::voice::begin_join(&model, gaming(), "squad".into(), cx));
    assert_eq!(plan.bitrate, Some(96));
}

/// The threshold the core is handed: the saved one, rounded to halves and clamped to the bar
/// (−60 … 0); the bar's left end is "Off" (−96), unset the core's −50. The same value goes after
/// a join (`apply_voice_prefs`) and on a drag (`set_voice_threshold`).
#[gpui::test]
fn the_threshold_handed_to_the_core_follows_the_saved_one(cx: &mut TestAppContext) {
    use crate::actions::voice::core_threshold_db;
    let model = signed_in(cx);
    assert_eq!(core_threshold_db(None), -50.0);
    assert_eq!(core_threshold_db(Some(-60.0)), -96.0);
    assert_eq!(core_threshold_db(Some(-15.0)), -15.0);
    for (dragged, saved) in [(-15.26, -15.5), (-70.0, -60.0), (3.0, 0.0), (-42.74, -42.5)] {
        cx.update(|cx| crate::actions::voice::set_voice_threshold(dragged, cx));
        let now = model.settings.read_with(cx, |s, _| s.get().voice_threshold_db);
        assert_eq!(now, Some(saved), "dragged to {dragged}");
    }
    assert_eq!(core_threshold_db(Some(-60.0)), -96.0, "the bar's left end opens the gate");
}

/// Without SPEAK in a voice channel (permissions v3) our join predicts the server's "No speak"
/// state on us at once, and the user panel's mic reads blocked (`channel_permission`).
#[gpui::test]
fn joining_without_speak_shows_us_suppressed(cx: &mut TestAppContext) {
    use crate::stores::permissions::perm;
    let model = signed_in(cx);
    let mut squad = channel("squad", "voice");
    squad.my_permissions = perm::VIEW_CHANNEL | perm::CONNECT_VOICE;
    deliver(&model, cx, [CoreEvent::ChannelListUpdated(ChannelListUpdatedPayload { server_id: "1".into(), channels: vec![squad] })]);
    assert!(!cx.update(|cx| model.channel_permission(gaming(), "squad", perm::SPEAK, cx)));
    let _ = cx.update(|cx| crate::actions::voice::begin_join(&model, gaming(), "squad".into(), cx));
    model.live.voice.rosters.read_with(cx, |r, _| {
        let c = r.channel(&key("squad")).expect("our join shows us in Squad");
        assert!(c.state(ME).suppressed, "we aren't shown suppressed without SPEAK");
    });
}

/// Our stream ending without us: the desktop's capture ended → info "Stream ended" (Electron's
/// `streamEnded.ts` wording), the encode loop died → error "Stream stopped"; the stop sound each
/// time, the stream back to idle. Not live: nothing shown.
#[gpui::test]
fn a_stream_ended_by_the_capture_or_the_encoder_says_why(cx: &mut TestAppContext) {
    use crate::live::voice::streams::OwnStreamPhase;
    let model = signed_in(cx);
    let cues = cues(&model, cx);
    let live = |model: &Model, cx: &mut TestAppContext| model.live.voice.own_stream.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Starting, cx));
    live(&model, cx);
    deliver(&model, cx, [CoreEvent::StreamCaptureEnded]);
    live(&model, cx);
    deliver(&model, cx, [CoreEvent::NativeStreamFailed(NativeStreamFailedPayload { reason: "nvenc: device lost".into() })]);
    deliver(&model, cx, [CoreEvent::StreamCaptureEnded]);
    let shown: Vec<_> = toasts(&model, cx).into_iter().filter(|t| t.1.starts_with("Stream")).collect();
    assert_eq!(
        shown,
        vec![
            (Severity::Info, "Stream ended".into(), Some("The shared screen or window is no longer available.".into())),
            (Severity::Error, "Stream stopped".into(), Some("The GPU encoder or screen capture stopped. Try going live again.".into())),
        ]
    );
    assert_eq!(cues.borrow().iter().filter(|c| **c == Cue::Play(Sound::StreamStop)).count(), 2);
    model.live.voice.own_stream.read_with(cx, |o, _| assert!(matches!(o.phase, OwnStreamPhase::Idle)));
}

/// A carry the core refuses ("Take stream with me" on a switch: `move_stream_to_channel` fails;
/// here every core call fails) ends our stream: idle, logged only, no toast (the renderer's
/// `joinVoiceChannel` catch).
#[gpui::test]
fn a_failed_carry_ends_the_stream_without_a_toast(cx: &mut TestAppContext) {
    use crate::live::voice::VideoCodec;
    use crate::live::voice::streams::{LiveStream, OwnStreamPhase};
    let model = signed_in(cx);
    let live = LiveStream {
        codec: VideoCodec::Av1,
        enforced: VideoCodec::Unknown,
        width: 1280,
        height: 720,
        fps: 30,
        has_audio: false,
        encoder: "Software (SVT-AV1)".into(),
        server: Some(gaming()),
        channel: Some("lounge".into()),
    };
    model.live.voice.own_stream.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Live(live), cx));
    let before = toasts(&model, cx).len();
    let m = model.clone();
    cx.spawn(async move |mut cx| crate::actions::voice::carry_stream(&m, gaming(), "squad".into(), &mut cx).await).detach();
    cx.run_until_parked();
    model.live.voice.own_stream.read_with(cx, |o, _| assert!(matches!(o.phase, OwnStreamPhase::Idle), "still live after a failed carry"));
    assert_eq!(toasts(&model, cx).len(), before, "a failed carry is only logged");
}

/// Locked keys: a click on a voice channel opens the Unlock prompt with its toast, and joins
/// nothing.
#[gpui::test]
fn locked_keys_open_the_unlock_prompt_instead_of_voice(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    deliver(
        &model,
        cx,
        [CoreEvent::E2eeStatusChanged(E2eeStatusPayload { supported: true, status: "locked".into(), key_id: 1, fingerprint: String::new() })],
    );
    model.live.e2ee.update(cx, |e, cx| e.cancel(cx));
    cx.update(|cx| crate::actions::voice::click_voice_channel(gaming(), "lounge".into(), cx));
    cx.run_until_parked();
    model.live.e2ee.read_with(cx, |e, _| assert_eq!(e.passphrase.as_ref().map(|f| f.mode), Some(PassphraseMode::Unlock)));
    assert!(toasts(&model, cx).iter().any(|t| t.1 == "Unlock encryption to join voice"));
    model.live.voice.session.read_with(cx, |s, _| assert!(s.connected().is_none()));
}

/// The MLS group's edges are toasted once each: a quarantine names the unverified members, a
/// failure says to rejoin; a state for another channel changes nothing.
#[gpui::test]
fn mls_quarantine_and_failure_are_toasted_once(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    let state = |channel: &str, state: &str, unverified: &[&str]| {
        CoreEvent::VoiceE2eeState(VoiceE2eeStatePayload {
            server_id: "1".into(),
            channel_id: channel.into(),
            state: state.into(),
            epoch: 3,
            members: 2,
            unverified: unverified.iter().map(|u| u.to_string()).collect(),
            privacy_code: if state == "ready" { "04821 91034 55280 77319".into() } else { String::new() },
        })
    };
    deliver(&model, cx, [state("lounge", "ready", &[]), state("squad", "failed", &[])]);
    assert!(toasts(&model, cx).iter().all(|t| t.1 != "Voice encryption failed"), "another channel's state toasted");
    deliver(&model, cx, [state("lounge", "quarantine", &["42"]), state("lounge", "quarantine", &["42"])]);
    let unverified: Vec<_> = toasts(&model, cx).into_iter().filter(|t| t.1 == "Unverified member in voice").collect();
    assert_eq!(unverified.len(), 1, "{unverified:?}");
    assert_eq!(unverified[0].0, Severity::Warning);
    assert!(unverified[0].2.as_deref().is_some_and(|b| b.contains("could not be verified")), "{unverified:?}");
    deliver(&model, cx, [state("lounge", "failed", &[]), state("lounge", "failed", &[])]);
    let failed: Vec<_> = toasts(&model, cx).into_iter().filter(|t| t.1 == "Voice encryption failed").collect();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].0, Severity::Error);
    model.live.voice.session.read_with(cx, |s, _| {
        assert_eq!(s.e2ee.as_ref().map(|e| e.phase), Some(crate::live::voice::session::VoiceE2eePhase::Failed))
    });
}

// ── Calls ───────────────────────────────────────────────────────────────────

#[derive(Default)]
struct FakeCalls {
    sent: RefCell<Vec<(&'static str, String, Uid)>>,
    connects: RefCell<Vec<String>>,
    ends: RefCell<u32>,
}

struct Fake(Rc<FakeCalls>);

impl CallTransport for Fake {
    fn config(&self) -> LocalBoxFuture<'static, Result<(bool, Vec<String>), UiError>> {
        Box::pin(async { Ok((true, vec![])) })
    }
    fn prepare(&self, _: SharedString, _: Uid, _: SharedString) -> LocalBoxFuture<'static, Result<Prepared, UiError>> {
        Box::pin(async { Ok(Prepared { pub_key: "our-key".into(), candidates: vec![] }) })
    }
    fn send(&self, s: OutSignal) -> LocalBoxFuture<'static, Result<(), UiError>> {
        self.0.sent.borrow_mut().push((s.kind, s.call_id.to_string(), s.to_uid));
        Box::pin(async { Ok(()) })
    }
    fn connect(&self, a: ConnectArgs) -> LocalBoxFuture<'static, Result<(), UiError>> {
        self.0.connects.borrow_mut().push(a.call_id.to_string());
        Box::pin(async { Ok(()) })
    }
    fn end(&self) -> LocalBoxFuture<'static, Result<(), UiError>> {
        *self.0.ends.borrow_mut() += 1;
        Box::pin(async { Ok(()) })
    }
    fn watch_stream(&self, _: bool) -> LocalBoxFuture<'static, Result<(), UiError>> {
        Box::pin(async { Ok(()) })
    }
    fn new_call_id(&self) -> SharedString {
        "call-out".into()
    }
}

fn with_fake_calls(model: &Model, cx: &mut TestAppContext) -> Rc<FakeCalls> {
    let fake = Rc::new(FakeCalls::default());
    model.live.calls.update(cx, |c, cx| {
        c.set_transport(Rc::new(Fake(fake.clone())));
        c.set_config(true, vec![], cx);
    });
    fake
}

fn signal(kind: &str, call_id: &str, from: Uid) -> CoreEvent {
    CoreEvent::CallSignal(CallSignalPayload {
        kind: kind.into(),
        call_id: call_id.into(),
        from: format!("u{from}"),
        from_uid: from,
        to: "perf2".into(),
        pub_key: matches!(kind, "INVITE" | "ACCEPT").then(|| "their-key".into()),
        candidates: vec![],
        stream: None,
        timestamp: 0,
        pub_key_sig: None,
        key_id: 0,
    })
}

fn status(model: &Model, cx: &mut TestAppContext) -> CallStatus {
    model.live.calls.read_with(cx, |c, _| c.status)
}

/// Outgoing: INVITE after prepare, the ring loops, RINGING acks, and 45 s without an
/// answer cancels it ("No answer"); the timer exists only while ringing.
#[gpui::test]
fn an_unanswered_call_times_out(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let fake = with_fake_calls(&model, cx);
    let cues = cues(&model, cx);
    cx.update(|cx| crate::actions::calls::start_call(9, cx));
    cx.run_until_parked();
    assert_eq!(status(&model, cx), CallStatus::Outgoing);
    assert_eq!(fake.sent.borrow()[0], ("INVITE", "call-out".into(), 9));
    assert_eq!(*cues.borrow(), vec![Cue::StartRing]);
    assert!(model.live.calls.read_with(cx, |c, _| c.ring_armed()));
    deliver(&model, cx, [signal("RINGING", "call-out", 9)]);
    assert!(model.live.calls.read_with(cx, |c, _| c.ringing_acked));
    cx.executor().advance_clock(RING_TIMEOUT - Duration::from_millis(1));
    cx.run_until_parked();
    assert_eq!(status(&model, cx), CallStatus::Outgoing);
    cx.executor().advance_clock(Duration::from_millis(2));
    cx.run_until_parked();
    assert_eq!(status(&model, cx), CallStatus::Idle);
    model.live.calls.read_with(cx, |c, _| {
        assert_eq!(c.end_reason.as_deref(), Some("No answer"));
        assert!(!c.ring_armed());
    });
    assert_eq!(fake.sent.borrow().last().unwrap().0, "CANCEL");
    assert_eq!(cues.borrow().last(), Some(&Cue::StopRing));
    assert_eq!(*fake.ends.borrow(), 1);
}

/// Incoming on this device: RINGING back, the ring and a flash; another device answers →
/// the card shows "Answered on another device"; a second INVITE while in a call → BUSY.
#[gpui::test]
fn incoming_answered_elsewhere_and_busy(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let fake = with_fake_calls(&model, cx);
    let cues = cues(&model, cx);
    deliver(&model, cx, [signal("INVITE", "c1", 9)]);
    assert_eq!(status(&model, cx), CallStatus::Incoming);
    assert_eq!(fake.sent.borrow()[0], ("RINGING", "c1".into(), 9));
    assert_eq!(*cues.borrow(), vec![Cue::StartRing, Cue::Flash]);
    deliver(&model, cx, [signal("ANSWERED_ELSEWHERE", "c1", 9)]);
    model.live.calls.read_with(cx, |c, _| {
        assert_eq!(c.status, CallStatus::Idle);
        let ended = c.incoming_ended.as_ref().unwrap();
        assert!(ended.answered);
        assert_eq!(ended.reason.as_ref(), "Answered on another device");
        assert!(!c.ring_armed());
    });
    assert_eq!(cues.borrow().last(), Some(&Cue::StopRing));

    // Answer one here; another INVITE meanwhile is busy.
    deliver(&model, cx, [signal("INVITE", "c2", 9)]);
    cx.update(crate::actions::calls::accept_call);
    cx.run_until_parked();
    assert_eq!(status(&model, cx), CallStatus::Connecting);
    assert!(fake.sent.borrow().iter().any(|s| *s == ("ACCEPT", "c2".into(), 9)));
    assert_eq!(*fake.connects.borrow(), vec!["c2".to_string()]);
    model.nav.read_with(cx, |n, _| assert_eq!(n.active_view, ActiveView::Dm));
    deliver(&model, cx, [signal("INVITE", "c3", 4)]);
    assert_eq!(fake.sent.borrow().last().unwrap(), &("BUSY", "c3".into(), 4));
    // Connected: the voice session runs the call with no channel; hang up from the peer.
    deliver(&model, cx, [CoreEvent::CallConnected(CallConnectedPayload { call_id: "c2".into(), rtt_ms: 1.0, path: "host".into(), verified: true })]);
    assert_eq!(status(&model, cx), CallStatus::Active);
    model.live.voice.session.read_with(cx, |s, _| assert_eq!((s.call_peer, s.connected()), (Some(9), None)));
    assert_eq!(participants(&model, cx), vec![ME, 9]);
    deliver(&model, cx, [signal("HANGUP", "c2", 9)]);
    assert_eq!(status(&model, cx), CallStatus::Idle);
    model.live.voice.session.read_with(cx, |s, _| assert!(s.call_peer.is_none()));
    assert_eq!(cues.borrow().last(), Some(&Cue::Play(Sound::CallEnd)));
}

/// Audit 2, A-18: the caller gives up between our Accept and their hearing of it (they send
/// CANCEL, still "outgoing"): the call ends here at once as "Call ended", the punch stopped,
/// no "Couldn't connect" 10 s later.
#[gpui::test]
fn a_cancel_while_connecting_ends_the_call(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let fake = with_fake_calls(&model, cx);
    let cues = cues(&model, cx);
    deliver(&model, cx, [signal("INVITE", "c1", 9)]);
    cx.update(crate::actions::calls::accept_call);
    cx.run_until_parked();
    assert_eq!(status(&model, cx), CallStatus::Connecting);
    assert_eq!(*fake.connects.borrow(), vec!["c1".to_string()]);
    let sent_before = fake.sent.borrow().len();
    // Another call's CANCEL changes nothing.
    deliver(&model, cx, [signal("CANCEL", "other", 9)]);
    assert_eq!(status(&model, cx), CallStatus::Connecting);
    deliver(&model, cx, [signal("CANCEL", "c1", 9)]);
    assert_eq!(status(&model, cx), CallStatus::Idle);
    model.live.calls.read_with(cx, |c, _| assert_eq!(c.end_reason.as_deref(), Some("Call ended")));
    assert_eq!(*fake.ends.borrow(), 1, "the punch is stopped");
    assert_eq!(fake.sent.borrow().len(), sent_before, "nothing is sent back for the caller's own cancel");
    assert_eq!(cues.borrow().last(), Some(&Cue::Play(Sound::CallEnd)));
    assert!(toasts(&model, cx).iter().all(|t| t.1 != "Couldn't connect"), "{:?}", toasts(&model, cx));
    // The punch's own failure, should it still arrive, finds no call.
    deliver(
        &model,
        cx,
        [CoreEvent::CallFailed(CallFailedPayload { call_id: "c1".into(), reason: "no_path".into(), detail: String::new() })],
    );
    assert!(toasts(&model, cx).iter().all(|t| t.1 != "Couldn't connect"), "{:?}", toasts(&model, cx));
    model.live.calls.read_with(cx, |c, _| assert_eq!(c.end_reason.as_deref(), Some("Call ended")));
}

/// Do Not Disturb silences only the ring and the flash: the call still shows, and goes
/// to "Missed call" after 45 s.
#[gpui::test]
fn dnd_silences_only_the_ring(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let _fake = with_fake_calls(&model, cx);
    deliver(
        &model,
        cx,
        [CoreEvent::OwnPresence(OwnPresencePayload {
            supported: true,
            status: "dnd".into(),
            status_text: String::new(),
            status_emoji: String::new(),
            status_clear_in: 0.0,
            dm_friends_only: false,
            account_idle: false,
            activity: None,
            activities: Vec::new(),
        })],
    );
    let cues = cues(&model, cx);
    deliver(&model, cx, [signal("INVITE", "c1", 9)]);
    assert_eq!(status(&model, cx), CallStatus::Incoming);
    assert!(cues.borrow().is_empty());
    cx.executor().advance_clock(RING_TIMEOUT);
    cx.run_until_parked();
    model.live.calls.read_with(cx, |c, _| assert_eq!((c.status, c.end_reason.as_deref()), (CallStatus::Idle, Some("Missed call"))));
    assert!(toasts(&model, cx).iter().any(|t| t.1 == "Missed call"));
}

/// Glare: both rang each other. The higher uid drops its own and answers theirs.
#[gpui::test]
fn glare_resolves_by_uid(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let fake = with_fake_calls(&model, cx);
    cx.update(|cx| crate::actions::calls::start_call(3, cx));
    cx.run_until_parked();
    deliver(&model, cx, [signal("INVITE", "theirs", 3)]);
    cx.run_until_parked();
    let sent = fake.sent.borrow();
    assert!(sent.contains(&("CANCEL", "call-out".into(), 3)), "{sent:?}");
    assert!(sent.contains(&("ACCEPT", "theirs".into(), 3)));
    drop(sent);
    assert_eq!(status(&model, cx), CallStatus::Connecting);
}

// ── Presence, friends, hotkeys, devices, sign-out ───────────────────────────

#[gpui::test]
fn presence_routing(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let user = |uid: Uid, status: &str, text: &str| UserPresencePayload {
        username: format!("u{uid}"),
        uid,
        avatar_version: if uid == 2 { "v2".into() } else { String::new() },
        status: status.into(),
        status_text: text.into(),
        status_emoji: String::new(),
        activity: None,
        activities: Vec::new(),
    };
    deliver(
        &model,
        cx,
        [
            CoreEvent::FriendListReceived(FriendListReceivedPayload {
                friends: vec![
                    FriendInfoPayload { username: "u2".into(), uid: 2, status: "offline".into(), avatar_version: "v2".into() },
                    FriendInfoPayload { username: "u3".into(), uid: 3, status: "online".into(), avatar_version: String::new() },
                ],
            }),
            CoreEvent::UserListUpdated(UserListUpdatedPayload {
                users: vec![user(2, "dnd", "busy")],
                covered: vec![2, 3],
                avatars: vec![],
            }),
            CoreEvent::OwnPresence(OwnPresencePayload {
                supported: true,
                status: "online".into(),
                status_text: String::new(),
                status_emoji: String::new(),
                status_clear_in: 0.0,
                dm_friends_only: true,
                account_idle: true,
                activity: None,
                activities: Vec::new(),
            }),
        ],
    );
    cx.read(|cx| {
        let p = &model.live.presence;
        assert_eq!(p.display(ME, 2, false, cx), DisplayStatus::Dnd);
        assert_eq!(p.display(ME, 3, true, cx), DisplayStatus::Offline);
        assert_eq!(p.display(ME, ME, false, cx), DisplayStatus::Away, "every device idle");
        assert_eq!(p.message(ME, 2, cx).map(|m| m.text.to_string()), Some("busy".into()));
        let friends = model.live.friends.read(cx);
        assert_eq!(friends.get(2).unwrap().status, crate::live::friends::FriendStatus::Online);
        assert_eq!(friends.get(3).unwrap().status, crate::live::friends::FriendStatus::Offline);
        assert!(model.settings.read(cx).get().friends_only_dms, "the account's value is adopted");
        assert_eq!(p.avatars.read(cx).get(2).unwrap().version.as_ref(), "v2");
    });
    // Invisible looks offline: central reports the user offline.
    deliver(
        &model,
        cx,
        [CoreEvent::PresenceDelta(PresenceDeltaPayload {
            username: "u2".into(),
            uid: 2,
            online: false,
            status: String::new(),
            avatar_version: String::new(),
            status_text: String::new(),
            status_emoji: String::new(),
            activity: None,
            activities: Vec::new(),
        })],
    );
    cx.read(|cx| {
        assert_eq!(model.live.presence.display(ME, 2, true, cx), DisplayStatus::Offline);
        assert!(model.live.presence.message(ME, 2, cx).is_none());
        assert_eq!(model.live.friends.read(cx).get(2).unwrap().status, crate::live::friends::FriendStatus::Offline);
    });
    // Central's connection drops: statuses are stale, lists fall back to communities'.
    deliver(&model, cx, [CoreEvent::ConnectionLost(ConnectionEventPayload { server_type: "central".into(), server_id: None })]);
    cx.read(|cx| assert_eq!(model.live.presence.display(ME, 3, true, cx), DisplayStatus::Online));
}

/// The compositor's idle edges (`SystemIdleChanged`, which comes once `CoreIdleSource`
/// subscribed on Wayland) drive auto-away at once: Away on `idled`, back on `resumed`, our own
/// idle flag following, no timer either way; an edge for another threshold is only a reason to
/// read again.
#[gpui::test]
fn system_idle_edges_drive_auto_away(cx: &mut TestAppContext) {
    use crate::live::presence::{IdleReading, IdleSource};
    struct Pushing(Rc<std::cell::Cell<u32>>);
    impl IdleSource for Pushing {
        fn read(&self, _: Duration) -> LocalBoxFuture<'static, IdleReading> {
            self.0.set(self.0.get() + 1);
            Box::pin(async { IdleReading::Active { idle_for: None } })
        }
        fn pushes_resume(&self) -> bool {
            true
        }
    }
    let model = signed_in(cx);
    let reads = Rc::new(std::cell::Cell::new(0));
    model.live.presence.auto_away.update(cx, |a, cx| a.set_source(Rc::new(Pushing(reads.clone())), cx));
    deliver(
        &model,
        cx,
        [CoreEvent::OwnPresence(OwnPresencePayload {
            supported: true,
            status: "online".into(),
            status_text: String::new(),
            status_emoji: String::new(),
            status_clear_in: 0.0,
            dm_friends_only: false,
            account_idle: false,
            activity: None,
            activities: Vec::new(),
        })],
    );
    let threshold_seconds = model.settings.read_with(cx, |s, _| s.get().away_after_minutes) * 60;
    assert!(threshold_seconds > 0);
    assert_eq!(reads.get(), 1, "configured: one read");
    let edge = |idle: bool, threshold_seconds: u32| {
        CoreEvent::SystemIdleChanged(SystemIdleChangedPayload { idle, threshold_seconds })
    };
    let state = |model: &Model, cx: &mut TestAppContext| {
        cx.read(|cx| {
            let away = model.live.presence.auto_away.read(cx);
            (away.idle(), model.live.presence.own.read(cx).idle, away.timer_armed())
        })
    };
    deliver(&model, cx, [edge(true, threshold_seconds)]);
    assert_eq!(state(&model, cx), (true, true, false), "Away at the edge, no timer");
    deliver(&model, cx, [edge(false, threshold_seconds)]);
    assert_eq!(state(&model, cx), (false, false, false), "back at the resume edge");
    assert_eq!(reads.get(), 1, "edges are readings: nothing read");
    deliver(&model, cx, [edge(true, threshold_seconds + 60)]);
    assert_eq!(state(&model, cx), (false, false, false), "another threshold's edge is not believed");
    assert_eq!(reads.get(), 2, "but read again");
}

/// Press actions route to the voice and call actions; holds and releases do nothing here.
#[gpui::test]
fn hotkey_actions_route(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let fake = with_fake_calls(&model, cx);
    let cues = cues(&model, cx);
    let hk = |action, pressed| CoreEvent::HotkeyAction(HotkeyActionPayload { action, pressed });
    deliver(&model, cx, [hk(Action::ToggleMute, true), hk(Action::ToggleMute, false), hk(Action::PushToTalk, true)]);
    assert_eq!(*cues.borrow(), vec![Cue::Play(Sound::Mute)]);
    deliver(&model, cx, [CoreEvent::VoiceStateChanged(VoiceStateChangedPayload { is_muted: true, is_deafened: false })]);
    deliver(&model, cx, [hk(Action::ToggleMute, true), hk(Action::ToggleDeafen, true)]);
    assert_eq!(&cues.borrow()[1..], &[Cue::Play(Sound::Unmute), Cue::Play(Sound::Deafen)]);
    // Answer only while ringing.
    deliver(&model, cx, [hk(Action::AnswerCall, true)]);
    assert!(fake.sent.borrow().is_empty());
    deliver(&model, cx, [signal("INVITE", "c1", 9), hk(Action::DeclineCall, true)]);
    cx.run_until_parked();
    assert_eq!(fake.sent.borrow().last().unwrap(), &("REJECT", "c1".into(), 9));
    assert_eq!(status(&model, cx), CallStatus::Idle);
}

#[gpui::test]
fn channel_frequency_smart_join_and_wrapping_hotkeys(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let cues = cues(&model, cx);
    let presence_freqs = |channel: &str, members: &[(Uid, u8)]| {
        CoreEvent::VoicePresenceUpdated(VoicePresenceUpdatedPayload {
            server_id: "1".into(),
            channel_id: channel.into(),
            participants: members.iter().map(|(u, _)| format!("u{u}")).collect(),
            participant_uids: members.iter().map(|(u, _)| *u).collect(),
            user_states: members
                .iter()
                .map(|(u, f)| VoiceUserStatePayload {
                    username: format!("u{u}"),
                    uid: *u,
                    is_muted: false,
                    is_deafened: false,
                    is_server_muted: false,
                    is_server_deafened: false,
                    is_suppressed: false,
                    voice_frequency: *f,
                })
                .collect(),
            user_capabilities: vec![],
            active_duration_ms: None,
        })
    };

    // Smart join default: all existing peers on frequency 4 -> join on 4.
    deliver(&model, cx, [presence_freqs("lounge", &[(20, 4), (21, 4)])]);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, (ServerId::from_wire("1"), ChannelId::from("lounge")), true, false, cx));
    assert_eq!(cx.read(|cx| model.live.voice.session.read(cx).frequency), 4);

    // Mixed frequencies -> join on 0.
    deliver(&model, cx, [presence_freqs("squad", &[(30, 2), (31, 5)])]);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, (ServerId::from_wire("1"), ChannelId::from("squad")), true, false, cx));
    assert_eq!(cx.read(|cx| model.live.voice.session.read(cx).frequency), 0);

    // Hotkeys wrap 0 -> 9 and 9 -> 0, and play the frequency switch cue.
    let hk = |action, pressed| CoreEvent::HotkeyAction(HotkeyActionPayload { action, pressed });
    deliver(&model, cx, [hk(Action::FrequencyDown, true)]);
    assert_eq!(cx.read(|cx| model.live.voice.session.read(cx).frequency), 9);
    deliver(&model, cx, [hk(Action::FrequencyUp, true)]);
    assert_eq!(cx.read(|cx| model.live.voice.session.read(cx).frequency), 0);
    assert_eq!(*cues.borrow(), vec![Cue::Play(Sound::FrequencySwitch), Cue::Play(Sound::FrequencySwitch)]);
}

#[gpui::test]
fn overlay_hotkey_actions_emit_commands(cx: &mut TestAppContext) {
    use crate::live::OverlayCommand;
    let model = signed_in(cx);
    let seen = Rc::new(RefCell::new(Vec::new()));
    let _sub = cx.update(|cx| {
        let seen = seen.clone();
        cx.subscribe(&model.live.overlay_commands, move |_, cmd: &OverlayCommand, _| {
            seen.borrow_mut().push(*cmd);
        })
    });
    let hk = |action, pressed| CoreEvent::HotkeyAction(HotkeyActionPayload { action, pressed });
    deliver(
        &model,
        cx,
        [
            hk(Action::ToggleOverlayLock, true),
            hk(Action::ToggleOverlayLock, false),
            hk(Action::HoldOverlayInteract, true),
            hk(Action::HoldOverlayInteract, false),
            hk(Action::ToggleOverlayVisible, true),
            hk(Action::ToggleOverlayVisible, false),
        ],
    );
    assert_eq!(
        *seen.borrow(),
        vec![
            OverlayCommand::ToggleLock,
            OverlayCommand::SetUnlocked(true),
            OverlayCommand::SetUnlocked(false),
            OverlayCommand::ToggleVisible,
        ]
    );
}

/// Audit 2, L-7: the mic button while deafened (the dock's and the user panel's call
/// `toggle_mute`, as the mute hotkey does) undeafens and unmutes with one core call, one change of
/// its record, and plays one sound; not deafened, it is one mute call as before.
#[gpui::test]
fn unmuting_while_deafened_is_one_core_call(cx: &mut TestAppContext) {
    use crate::call::sent;
    let model = signed_in(cx);
    let cues = cues(&model, cx);
    let hk = |action, pressed| CoreEvent::HotkeyAction(HotkeyActionPayload { action, pressed });
    let calls = || (sent::count("set_voice_mic"), sent::count("set_voice_mute"), sent::count("set_voice_deafen"));
    deliver(&model, cx, [CoreEvent::VoiceStateChanged(VoiceStateChangedPayload { is_muted: true, is_deafened: true })]);
    sent::clear();
    cx.update(crate::actions::voice::toggle_mute);
    assert_eq!(calls(), (1, 0, 0), "the button: (set_voice_mic, set_voice_mute, set_voice_deafen)");
    assert_eq!(*cues.borrow(), vec![Cue::Play(Sound::Undeafen)]);
    sent::clear();
    deliver(&model, cx, [hk(Action::ToggleMute, true)]);
    assert_eq!(calls(), (1, 0, 0), "the hotkey");
    assert_eq!(cues.borrow().len(), 2);
    // Not deafened: the mute alone.
    deliver(&model, cx, [CoreEvent::VoiceStateChanged(VoiceStateChangedPayload { is_muted: false, is_deafened: false })]);
    sent::clear();
    cx.update(crate::actions::voice::toggle_mute);
    assert_eq!(calls(), (0, 1, 0));
}

#[gpui::test]
fn ptt_and_ptm_play_cues_when_active_unmuted_and_enabled(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let cues = cues(&model, cx);
    let hk = |action, pressed| CoreEvent::HotkeyAction(HotkeyActionPayload { action, pressed });

    // Enter a voice channel in PTT mode with sounds enabled (default).
    cx.update(|cx| {
        crate::actions::voice::enter_channel(&model, key("lounge"), false, false, cx);
        model.settings.update(cx, |s, cx| {
            s.change(
                |cfg| {
                    cfg.input_mode = Some("push_to_talk".into());
                    cfg.ptt_sounds_enabled = true;
                },
                cx,
            );
        });
    });
    cues.borrow_mut().clear();

    // PTT press -> activate, release -> deactivate.
    deliver(&model, cx, [hk(Action::PushToTalk, true), hk(Action::PushToTalk, false)]);
    assert_eq!(*cues.borrow(), vec![Cue::Play(Sound::PttActivate), Cue::Play(Sound::PttDeactivate)]);
    cues.borrow_mut().clear();

    // PTM press -> deactivate (mic muted while held), release -> activate.
    deliver(&model, cx, [hk(Action::PushToMute, true), hk(Action::PushToMute, false)]);
    assert_eq!(*cues.borrow(), vec![Cue::Play(Sound::PttDeactivate), Cue::Play(Sound::PttActivate)]);
    cues.borrow_mut().clear();

    // Disabling ptt_sounds_enabled silences both PTT and PTM cues.
    cx.update(|cx| {
        model.settings.update(cx, |s, cx| {
            s.change(|cfg| cfg.ptt_sounds_enabled = false, cx);
        });
    });
    deliver(
        &model,
        cx,
        [hk(Action::PushToTalk, true), hk(Action::PushToTalk, false), hk(Action::PushToMute, true)],
    );
    assert!(cues.borrow().is_empty());

    // Re-enable sounds, then mute locally: PTT/PTM cues stay silent while muted.
    cx.update(|cx| {
        model.settings.update(cx, |s, cx| {
            s.change(|cfg| cfg.ptt_sounds_enabled = true, cx);
        });
    });
    deliver(
        &model,
        cx,
        [
            CoreEvent::VoiceStateChanged(VoiceStateChangedPayload { is_muted: true, is_deafened: false }),
            hk(Action::PushToTalk, true),
            hk(Action::PushToMute, true),
        ],
    );
    assert!(cues.borrow().is_empty());
}

/// Audit 2, C-23: the STUDIO badge (the user panel reads `studio_active`) says what the engine
/// runs, whatever the setting: its stereo encoder may fail, and the session is mono then.
#[gpui::test]
fn the_studio_badge_follows_the_engine_not_the_setting(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    cx.update(|cx| model.settings.update(cx, |s, cx| s.change(|c| c.studio_mode = true, cx)));
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), false, false, cx));
    assert!(!model.live.voice.session.read_with(cx, |s, _| s.studio_active), "no engine report yet");
    deliver(&model, cx, [CoreEvent::VoiceStudioMode(VoiceStudioModePayload { active: true })]);
    assert!(model.live.voice.session.read_with(cx, |s, _| s.studio_active));
    // A switch the engine couldn't make: the setting stays on, the badge goes.
    deliver(&model, cx, [CoreEvent::VoiceStudioMode(VoiceStudioModePayload { active: false })]);
    assert!(!model.live.voice.session.read_with(cx, |s, _| s.studio_active));
    deliver(&model, cx, [CoreEvent::VoiceStudioMode(VoiceStudioModePayload { active: true })]);
    cx.update(|cx| model.live.voice.session.update(cx, |s, cx| s.disconnect(cx)));
    assert!(!model.live.voice.session.read_with(cx, |s, _| s.studio_active), "leaving clears it");
}

#[gpui::test]
fn muted_speaking_and_clipping_update_live_voice_state(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    // Ignored outside an active voice session.
    deliver(
        &model,
        cx,
        [
            CoreEvent::VoiceStateChanged(VoiceStateChangedPayload { is_muted: true, is_deafened: false }),
            CoreEvent::VoiceMutedSpeaking(VoiceMutedSpeakingPayload { speaking: true }),
        ],
    );
    assert!(!model.live.voice.session.read_with(cx, |s, _| s.muted_speaking));

    // Active inside a voice channel while muted (not deafened).
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    deliver(&model, cx, [CoreEvent::VoiceMutedSpeaking(VoiceMutedSpeakingPayload { speaking: true })]);
    assert!(model.live.voice.session.read_with(cx, |s, _| s.muted_speaking));

    // Unmuting immediately clears muted_speaking without waiting for another event.
    deliver(&model, cx, [CoreEvent::VoiceStateChanged(VoiceStateChangedPayload { is_muted: false, is_deafened: false })]);
    assert!(!model.live.voice.session.read_with(cx, |s, _| s.muted_speaking));

    // Clipping flag propagates with input level and clears when clipping ends.
    deliver(&model, cx, [CoreEvent::VoiceInputLevel(VoiceInputLevelPayload { db: -1.5, clipping: true })]);
    model.live.voice.input_level.read_with(cx, |l, _| {
        assert_eq!(l.db, -1.5);
        assert!(l.clipping);
    });
    deliver(&model, cx, [CoreEvent::VoiceInputLevel(VoiceInputLevelPayload { db: -42.0, clipping: false })]);
    model.live.voice.input_level.read_with(cx, |l, _| {
        assert_eq!(l.db, -42.0);
        assert!(!l.clipping);
    });
}

#[gpui::test]
fn a_new_device_is_announced_and_sign_out_clears_people(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    deliver(
        &model,
        cx,
        [CoreEvent::DevicesChanged(DevicesChangedPayload {
            new_device: Some(DevicePayload {
                id: 5,
                name: String::new(),
                platform: "windows".into(),
                app_version: "0.9".into(),
                address: "203.0.113.4".into(),
                signed_in_at: 0,
                last_active_at: 0,
                online: true,
                current: false,
            }),
        })],
    );
    assert!(model.toasts.read_with(cx, |t, _| t.toasts().is_empty()), "new sign-in uses the banner, not a toast");
    model.live.devices.read_with(cx, |d, _| {
        assert_eq!(d.revision, 1);
        let notice = d.sign_in_notice.as_ref().expect("sign-in notice");
        assert_eq!(notice.count, 1);
        assert_eq!(
            crate::live::devices::sign_in_notice_text(notice).as_ref(),
            "New sign-in to your account: Windows · 203.0.113.4. If this wasn't you, sign that device out and change your password."
        );
    });
    // A second device increments the count and switches to the plural text.
    deliver(
        &model,
        cx,
        [CoreEvent::DevicesChanged(DevicesChangedPayload {
            new_device: Some(DevicePayload {
                id: 6,
                name: "Fedora Linux 41".into(),
                platform: "linux".into(),
                app_version: "0.9".into(),
                address: "198.51.100.9".into(),
                signed_in_at: 0,
                last_active_at: 0,
                online: true,
                current: false,
            }),
        })],
    );
    assert!(model.toasts.read_with(cx, |t, _| t.toasts().is_empty()));
    model.live.devices.read_with(cx, |d, _| {
        let notice = d.sign_in_notice.as_ref().expect("sign-in notice");
        assert_eq!(notice.count, 2);
        assert_eq!(notice.latest.id, 6);
        assert_eq!(
            crate::live::devices::sign_in_notice_text(notice).as_ref(),
            "2 new sign-ins to your account, the latest: Fedora Linux 41 · 198.51.100.9. If one wasn't you, sign it out and change your password."
        );
    });
    // The same device id again leaves the count and latest unchanged.
    deliver(
        &model,
        cx,
        [CoreEvent::DevicesChanged(DevicesChangedPayload {
            new_device: Some(DevicePayload {
                id: 5,
                name: String::new(),
                platform: "windows".into(),
                app_version: "0.9".into(),
                address: "203.0.113.4".into(),
                signed_in_at: 0,
                last_active_at: 0,
                online: true,
                current: false,
            }),
        })],
    );
    model.live.devices.read_with(cx, |d, _| {
        let notice = d.sign_in_notice.as_ref().expect("sign-in notice");
        assert_eq!(notice.count, 2);
        assert_eq!(notice.latest.id, 6);
    });

    deliver(&model, cx, [presence("lounge", &[2])]);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    deliver(&model, cx, [CoreEvent::LoggedOut(LoggedOutPayload { reason: None })]);
    cx.read(|cx| {
        let v = &model.live.voice;
        assert!(v.session.read(cx).connected().is_none());
        assert!(v.rosters.read(cx).keys().next().is_none());
        assert!(model.live.friends.read(cx).list().is_empty());
        assert!(!model.live.presence.own.read(cx).supported);
        assert!(model.live.devices.read(cx).sign_in_notice.is_none());
    });
}

/// A new sign-in the core announces just after `LoggedOut` (its router was handling the packet
/// while the sign-out ran on another task) is not kept: the next account signing in on this
/// machine sees no banner naming the previous account's device and address.
#[gpui::test]
fn a_new_sign_in_announced_after_sign_out_is_not_kept(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let new_device = |id: i64| {
        CoreEvent::DevicesChanged(DevicesChangedPayload {
            new_device: Some(DevicePayload {
                id,
                name: "Fedora Linux 41".into(),
                platform: "linux".into(),
                app_version: "0.9".into(),
                address: "198.51.100.9".into(),
                signed_in_at: 0,
                last_active_at: 0,
                online: true,
                current: false,
            }),
        })
    };
    deliver(&model, cx, [CoreEvent::LoggedOut(LoggedOutPayload { reason: Some("signed_out".into()) }), new_device(7)]);
    model.live.devices.read_with(cx, |d, _| assert!(d.sign_in_notice.is_none(), "a notice was kept after the sign-out"));
    // The next account signs in: no banner from before.
    deliver(
        &model,
        cx,
        [CoreEvent::LoginSucceeded(LoginSucceededPayload { username: "perf3".into(), uid: ME + 1, renames: true, devices: true }), auth_ok()],
    );
    model.live.devices.read_with(cx, |d, _| assert!(d.sign_in_notice.is_none(), "the previous account's sign-in shows to the next one"));
    // Signed in, a new device of this account is announced as before.
    deliver(&model, cx, [new_device(8)]);
    model.live.devices.read_with(cx, |d, _| assert_eq!(d.sign_in_notice.as_ref().map(|n| (n.latest.id, n.count)), Some((8, 1))));
}

/// The membership revocation notice goes after 8 s.
#[gpui::test]
fn the_revocation_notice_lives_eight_seconds(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    deliver(
        &model,
        cx,
        [CoreEvent::MembershipRevoked(MembershipRevokedPayload {
            server_id: "1".into(),
            action: "kick".into(),
            reason: String::new(),
            actor: "alice".into(),
            actor_uid: 1,
            expires_at: 0,
        })],
    );
    assert!(model.overlays.read_with(cx, |o, _| o.membership_revocation.is_some()));
    cx.executor().advance_clock(crate::live::REVOCATION_NOTICE_LIFETIME);
    cx.run_until_parked();
    assert!(model.overlays.read_with(cx, |o, _| o.membership_revocation.is_none()));
    assert_eq!(crate::live::revocation_headline("kick", "Daily Gaming"), "You have been kicked from Daily Gaming");
}

/// The OS window title follows the view, and in the DM view the open conversation (M2's
/// DM list) under its current name.
#[gpui::test]
fn the_window_title(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    cx.read(|cx| assert_eq!(crate::live::window_title(&model, cx).as_ref(), "Decibell"));
    deliver(
        &model,
        cx,
        [CoreEvent::MembershipsReceived(MembershipsReceivedPayload {
            memberships: vec![ServerInfo {
                id: 1,
                name: "Daily Gaming".into(),
                description: String::new(),
                host_ip: "127.0.0.11".into(),
                port: 8082,
                member_count: 1,
                picture_version: String::new(),
            }],
        })],
    );
    cx.update(|cx| crate::actions::servers::open_server(gaming(), cx));
    cx.read(|cx| assert_eq!(crate::live::window_title(&model, cx).as_ref(), "Daily Gaming — Decibell"));
    // The DM view with no conversation open.
    model.nav.update(cx, |n, cx| n.set_active_view(ActiveView::Dm, cx));
    cx.read(|cx| assert_eq!(crate::live::window_title(&model, cx).as_ref(), "Decibell"));
    // A conversation opened (its row's name is the fallback), then renamed by central.
    cx.update(|cx| crate::actions::dm::open_dm(2, "bob".into(), cx));
    cx.read(|cx| assert_eq!(crate::live::window_title(&model, cx).as_ref(), "bob — Decibell"));
    deliver(&model, cx, [CoreEvent::UserRenamed(UserRenamedPayload { uid: 2, username: "robert".into(), is_self: false })]);
    cx.read(|cx| assert_eq!(crate::live::window_title(&model, cx).as_ref(), "robert — Decibell"));
    // Back in the community: its name again.
    model.nav.update(cx, |n, cx| n.set_active_view(ActiveView::Server, cx));
    cx.read(|cx| assert_eq!(crate::live::window_title(&model, cx).as_ref(), "Daily Gaming — Decibell"));
}

/// Settings → Codecs: a switch the core refuses goes back to where it was, with the renderer's
/// "Failed to update codec setting" toast (`CodecsTab.tsx`'s rollback). No core runs here, so
/// the core's answer is a failure.
#[gpui::test]
fn a_refused_codec_switch_rolls_back_with_a_toast(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    cx.update(|cx| model.live.voice.codecs.update(cx, |c, cx| c.set_toggles(true, true, cx)));
    // (Read in the same update: the refusal lands as soon as it ends.)
    let shown = cx.update(|cx| {
        crate::actions::voice::set_codec_toggles(false, true, cx);
        let c = model.live.voice.codecs.read(cx);
        (c.use_av1, c.use_h265)
    });
    assert_eq!(shown, (false, true), "the switch moves at once");
    cx.run_until_parked();
    let (after, toast) = cx.update(|cx| {
        let c = model.live.voice.codecs.read(cx);
        let toast = model.toasts.read(cx).toasts().iter().any(|t| t.severity == Severity::Error && &*t.title == "Failed to update codec setting");
        ((c.use_av1, c.use_h265), toast)
    });
    assert_eq!(after, (true, true), "refused: back to where it was");
    assert!(toast, "the refusal's toast");
}

// Spatial Audio's positions as the engine is given them (audit 2, C-30, C-31).
#[path = "spatial_tests.rs"]
mod spatial;

// Stream and per-user playback as every new engine is handed it (audit 2, L-4).
#[path = "playback_tests.rs"]
mod playback;
