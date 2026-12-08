//! What of the client's stream and per-user playback a new voice engine is handed (audit 2, L-4):
//! the stream volume, its mute, ducking and its amount, each person's volume and local mute, the
//! separate stream output and its device, the spatial positions. Each value for a new session, a
//! rejoin (the engine is replaced: the same path as a channel switch or a join after a reconnect),
//! a DM call, and a second watched stream (which starts no engine: the engine plays every watched
//! stream through one mix, one volume, one ducker, one output, so it must be handed nothing again).
//! A new engine starts with the core's defaults: full stream volume, no ducking, every person at
//! full, streams on the voice output, nobody placed. "Handed" is what the model gives the core
//! (`actions::voice::pushed`); no core runs here.

use decibell_core::media::spatial::default_position;

use super::*;
use crate::actions::voice::EnginePref;
use crate::actions::voice::pushed::{self, Push};
use crate::live::voice::gain;

/// A community session's new engine, as a join makes it once the core has answered: the switch
/// shown, the preferences handed over, the channel's roster (us and `others`) from the server.
fn join(model: &Model, channel: &str, others: &[Uid], cx: &mut TestAppContext) {
    cx.update(|cx| crate::actions::voice::enter_channel(model, key(channel), true, false, cx));
    cx.update(|cx| crate::actions::voice::apply_voice_prefs(model, cx));
    let mut roster = others.to_vec();
    roster.push(ME);
    deliver(model, cx, [presence(channel, &roster)]);
}

fn leave(model: &Model, cx: &mut TestAppContext) {
    cx.update(|cx| crate::actions::voice::disconnect(model, cx));
}

/// A DM call with 9, answered here: its engine is up when the core says the call connected.
fn call(model: &Model, id: &str, cx: &mut TestAppContext) {
    deliver(model, cx, [signal("INVITE", id, 9)]);
    cx.update(crate::actions::calls::accept_call);
    cx.run_until_parked();
    deliver(model, cx, [CoreEvent::CallConnected(CallConnectedPayload { call_id: id.into(), rtt_ms: 1.0, path: "host".into(), verified: true })]);
    assert_eq!(status(model, cx), CallStatus::Active);
}

fn hang_up(model: &Model, id: &str, cx: &mut TestAppContext) {
    deliver(model, cx, [signal("HANGUP", id, 9)]);
    assert_eq!(status(model, cx), CallStatus::Idle);
}

/// In the session `channel` (us and 2, 3, 4 streaming): one stream watched, then a second.
fn watch_two(model: &Model, channel: &str, cx: &mut TestAppContext) {
    deliver(model, cx, [streams(channel, &[3, 4])]);
    cx.update(|cx| crate::actions::voice::focus_stream(3, cx));
    pushed::take();
    cx.update(|cx| crate::actions::voice::watch_stream_too(4, cx));
    cx.run_until_parked();
    assert_eq!(model.live.voice.watching.read_with(cx, |w, _| w.list().to_vec()), vec![3, 4]);
}

fn settings(model: &Model, cx: &mut TestAppContext, f: impl FnOnce(&mut decibell_core::config::AppSettings)) {
    model.settings.update(cx, |s, cx| s.change(f, cx));
}

fn stream_gains(pushes: &[Push]) -> Vec<f64> {
    pushes.iter().filter_map(|p| if let Push::StreamGain(g) = p { Some(*g) } else { None }).collect()
}

/// A session, a rejoin, a call, and a second watched stream, with what each new engine was
/// handed checked by `check` (`what` names the value in the failures).
fn every_engine(model: &Model, cx: &mut TestAppContext, what: &str, check: impl Fn(&[Push], &str)) {
    let _fake = with_fake_calls(model, cx);
    pushed::take();
    join(model, "lounge", &[2, 3, 4], cx);
    check(&pushed::take(), &format!("{what}: a new session"));
    leave(model, cx);
    pushed::take();
    join(model, "lounge", &[2, 3, 4], cx);
    check(&pushed::take(), &format!("{what}: a rejoin"));
    watch_two(model, "lounge", cx);
    let second = pushed::take();
    assert!(second.is_empty(), "{what}: a second watched stream handed the engine {second:?} (it has them all)");
    leave(model, cx);
    pushed::take();
    call(model, "c1", cx);
    check(&pushed::take(), &format!("{what}: a DM call"));
    hang_up(model, "c1", cx);
}

/// The stream volume (the voice view's slider). Before L-4 it went only to the engine running
/// when it moved: after a rejoin, a switch or a call the streams played at full again while the
/// slider still showed the level the user chose.
#[gpui::test]
fn the_stream_volume_reaches_every_new_engine(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    // Never moved: a new engine's full volume is right, nothing to hand it.
    join(&model, "lounge", &[2], cx);
    assert_eq!(stream_gains(&pushed::take()), Vec::<f64>::new());
    // Moved in a session: the engine gets it at once.
    cx.update(|cx| crate::actions::voice::set_stream_gain(0.45, cx));
    assert_eq!(pushed::take(), [Push::StreamGain(0.45)]);
    leave(&model, cx);
    // Moved out of voice: nothing to tell now, kept for the next engine.
    cx.update(|cx| crate::actions::voice::set_stream_gain(0.6, cx));
    assert_eq!(pushed::take(), []);
    every_engine(&model, cx, "the stream volume", |p, what| assert_eq!(stream_gains(p), [0.6], "{what}"));
    // A sign-out keeps it, as the view keeps its slider.
    model.live.voice.session.update(cx, |s, cx| s.reset(cx));
    pushed::take();
    join(&model, "lounge", &[2], cx);
    assert_eq!(stream_gains(&pushed::take()), [0.6], "after a reset of the session");
}

/// The stream mute (the slider at 0, or its mute toggle): the same level, 0. A muted stream
/// played at full in the next session before L-4.
#[gpui::test]
fn the_stream_mute_reaches_every_new_engine(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    join(&model, "lounge", &[2], cx);
    pushed::take();
    cx.update(|cx| crate::actions::voice::set_stream_gain(0.0, cx));
    assert_eq!(pushed::take(), [Push::StreamGain(0.0)]);
    leave(&model, cx);
    every_engine(&model, cx, "the stream mute", |p, what| assert_eq!(stream_gains(p), [0.0], "{what}"));
}

/// Ducking and its amount (Settings → Audio, saved).
#[gpui::test]
fn ducking_and_its_amount_reach_every_new_engine(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    settings(&model, cx, |s| {
        s.stream_ducking_enabled = true;
        s.stream_ducking_amount = 70;
    });
    every_engine(&model, cx, "ducking", |p, what| {
        let ducking: Vec<&Push> = p.iter().filter(|p| matches!(p, Push::Pref(EnginePref::StreamDucking(..)))).collect();
        assert_eq!(ducking, [&Push::Pref(EnginePref::StreamDucking(true, 70))], "{what}");
    });
}

/// Each person's volume and local mute (the user menu, saved by uid): every person in the
/// session who has one, from the roster the new session brings, and the call's peer.
#[gpui::test]
fn per_user_volume_and_local_mute_reach_every_new_engine(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    settings(&model, cx, |s| {
        gain::set_user_db(s, 2, -12.0);
        gain::toggle_local_mute(s, 3);
        gain::set_user_db(s, 9, 6.0);
    });
    let (two, nine) = model.settings.read_with(cx, |s, _| (gain::effective_gain(s.get(), 2), gain::effective_gain(s.get(), 9)));
    assert!(two < 1.0 && nine > 1.0);
    let user_gains = |p: &[Push]| -> Vec<(Uid, f64)> {
        let mut g: Vec<(Uid, f64)> = p.iter().filter_map(|p| if let Push::UserGain(u, g) = p { Some((*u, *g)) } else { None }).collect();
        g.sort_by_key(|(u, _)| *u);
        g.dedup();
        g
    };
    let _fake = with_fake_calls(&model, cx);
    for (round, what) in ["a new session", "a rejoin"].iter().enumerate() {
        pushed::take();
        join(&model, "lounge", &[2, 3, 4], cx);
        assert_eq!(user_gains(&pushed::take()), [(2, two), (3, 0.0)], "{what} (round {round})");
        if round == 1 {
            watch_two(&model, "lounge", cx);
            let second = pushed::take();
            assert!(second.is_empty(), "a second watched stream handed the engine {second:?}");
        }
        leave(&model, cx);
    }
    pushed::take();
    call(&model, "c1", cx);
    assert_eq!(user_gains(&pushed::take()), [(9, nine)], "a DM call");
    hang_up(&model, "c1", cx);
}

/// "Play streams on a separate output" and its device (Settings → Audio, saved): switched on
/// in the new engine, then the chosen devices after it (the switch rebuilds the voice output on
/// the default device).
#[gpui::test]
fn the_separate_stream_output_reaches_every_new_engine(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    settings(&model, cx, |s| {
        s.separate_stream_output = true;
        s.output_device = Some("voice-out".into());
        s.stream_output_device = Some("stream-out".into());
    });
    every_engine(&model, cx, "the separate stream output", |p, what| {
        let outputs: Vec<&Push> =
            p.iter().filter(|p| matches!(p, Push::SeparateStreamOutput(..) | Push::OutputDevice(_) | Push::StreamOutputDevice(_))).collect();
        assert_eq!(
            outputs,
            [
                &Push::SeparateStreamOutput(true, Some("stream-out".into())),
                &Push::OutputDevice(Some("voice-out".into())),
                &Push::StreamOutputDevice(Some("stream-out".into())),
            ],
            "{what}"
        );
    });
    // Off: a new engine plays streams on the voice output already; nothing to hand it.
    settings(&model, cx, |s| s.separate_stream_output = false);
    pushed::take();
    join(&model, "lounge", &[2], cx);
    let outputs: Vec<Push> = pushed::take().into_iter().filter(|p| matches!(p, Push::SeparateStreamOutput(..))).collect();
    assert!(outputs.is_empty(), "{outputs:?}");
}

/// Secondary input (enabled, device, volume, processing): reaches every newly started engine.
#[gpui::test]
fn the_secondary_input_reaches_every_new_engine(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    settings(&model, cx, |s| {
        s.secondary_input_enabled = true;
        s.secondary_input_device = Some("soundboard-in".into());
        s.secondary_input_volume = 0.75;
        s.secondary_input_processing = true;
    });
    every_engine(&model, cx, "secondary input", |p, what| {
        assert!(p.contains(&Push::Pref(EnginePref::SecondaryInputVolume(0.75))), "{what}");
        assert!(p.contains(&Push::Pref(EnginePref::SecondaryInputProcessing(true))), "{what}");
        assert!(p.contains(&Push::SecondaryInput(true, Some("soundboard-in".into()))), "{what}");
    });
    settings(&model, cx, |s| s.secondary_input_enabled = false);
    pushed::take();
    join(&model, "lounge", &[2], cx);
    let sec: Vec<Push> = pushed::take().into_iter().filter(|p| matches!(p, Push::SecondaryInput(..))).collect();
    assert!(sec.is_empty(), "{sec:?}");
}

/// The spatial positions (the stage, saved by uid; the others on the default arc): everyone in
/// the session once, Spatial Audio switched on first.
#[gpui::test]
fn spatial_positions_reach_every_new_engine(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    settings(&model, cx, |s| {
        s.spatial_audio_enabled = true;
        s.spatial_positions_by_uid.insert("3".into(), [0.5, -0.25]);
    });
    let placed = |p: &[Push]| -> Vec<(Uid, [f32; 2])> {
        let mut out: Vec<(Uid, [f32; 2])> = p.iter().filter_map(|p| if let Push::SpatialPosition(u, at) = p { Some((*u, *at)) } else { None }).collect();
        out.sort_by_key(|(u, _)| *u);
        out
    };
    let session = [(2, default_position(0, 3)), (3, [0.5, -0.25]), (4, default_position(2, 3))];
    let _fake = with_fake_calls(&model, cx);
    for what in ["a new session", "a rejoin"] {
        pushed::take();
        join(&model, "lounge", &[2, 3, 4], cx);
        let p = pushed::take();
        assert!(p.contains(&Push::Pref(EnginePref::SpatialAudio(true))), "{what}");
        assert_eq!(placed(&p), session, "{what}");
        if what == "a rejoin" {
            watch_two(&model, "lounge", cx);
            let second = pushed::take();
            assert!(second.is_empty(), "a second watched stream handed the engine {second:?}");
        }
        leave(&model, cx);
    }
    pushed::take();
    call(&model, "c1", cx);
    let p = pushed::take();
    assert!(p.contains(&Push::Pref(EnginePref::SpatialAudio(true))), "a DM call");
    assert_eq!(placed(&p), [(9, default_position(0, 1))], "a DM call");
    hang_up(&model, "c1", cx);
}
