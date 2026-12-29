//! What reaches the voice engine of the spatial stage's positions (audit 2, C-30, C-31): nothing
//! while Spatial Audio is off, everyone once when it comes on or an engine starts, then only the
//! people whose place changed; a drag in progress moves the voice without touching the settings,
//! which get the position once, at its end.

use decibell_core::media::spatial::default_position;

use super::*;

fn pushes(model: &Model, cx: &mut TestAppContext) -> u64 {
    model.live.voice.session.read_with(cx, |s, _| s.spatial().pushes())
}

fn sent(model: &Model, uid: Uid, cx: &mut TestAppContext) -> Option<[f32; 2]> {
    model.live.voice.session.read_with(cx, |s, _| s.spatial().sent(uid))
}

fn saved(model: &Model, uid: Uid, cx: &mut TestAppContext) -> Option<[f32; 2]> {
    model.settings.read_with(cx, |s, _| s.get().spatial_positions_by_uid.get(&uid.to_string()).copied())
}

#[gpui::test]
fn spatial_positions_reach_the_engine_only_while_on_and_only_what_changed(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    deliver(&model, cx, [presence("lounge", &[2])]);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    assert!(!model.settings.read_with(cx, |s, _| s.get().spatial_audio_enabled), "a new profile starts with Spatial Audio off");
    // Off: roster changes send nothing (each one sent every position before).
    deliver(&model, cx, [presence("lounge", &[2, 5, ME]), presence("lounge", &[2, 5, 6, ME])]);
    assert_eq!(pushes(&model, cx), 0, "positions sent while Spatial Audio is off");
    // A new engine with it off: nothing either.
    cx.update(|cx| crate::actions::voice::apply_voice_prefs(&model, cx));
    assert_eq!(pushes(&model, cx), 0);

    // On: everyone once, on the default arc.
    cx.update(|cx| crate::actions::voice::set_spatial_audio_enabled(true, cx));
    assert_eq!(pushes(&model, cx), 3, "switched on: 2, 5 and 6 once each");
    assert_eq!(sent(&model, 2, cx), Some(default_position(0, 3)));
    assert_eq!(sent(&model, 6, cx), Some(default_position(2, 3)));
    // The same roster again: nothing.
    deliver(&model, cx, [presence("lounge", &[2, 5, 6, ME])]);
    assert_eq!(pushes(&model, cx), 3, "an unchanged roster sent positions again");
    // 6 leaves: 2 and 5 move along the arc (three places become two); 6 is nobody's business.
    deliver(&model, cx, [presence("lounge", &[2, 5, ME])]);
    assert_eq!(pushes(&model, cx), 5, "a leave sends the two whose place moved");
    assert_eq!((sent(&model, 2, cx), sent(&model, 5, cx)), (Some(default_position(0, 2)), Some(default_position(1, 2))));
    // A new engine (a rejoin, a call) knows none: everyone again.
    cx.update(|cx| crate::actions::voice::apply_voice_prefs(&model, cx));
    assert_eq!(pushes(&model, cx), 7);

    // A drag: the voice follows each step, the settings stay as they were until its end, and a
    // roster change meanwhile keeps the dragged place.
    let writes = Rc::new(std::cell::Cell::new(0u32));
    let _watch = cx.update(|cx| {
        let writes = writes.clone();
        cx.observe(&model.settings, move |_, _| writes.set(writes.get() + 1))
    });
    cx.update(|cx| crate::actions::voice::drag_user_spatial_position(5, 0.4, 0.1, cx));
    cx.update(|cx| crate::actions::voice::drag_user_spatial_position(5, 0.5, 0.1, cx));
    assert_eq!(pushes(&model, cx), 9);
    assert_eq!(sent(&model, 5, cx), Some([0.5, 0.1]));
    cx.run_until_parked();
    assert_eq!(writes.get(), 0, "a drag in progress changed the settings");
    deliver(&model, cx, [presence("lounge", &[2, 5, 8, ME])]);
    assert_eq!(sent(&model, 5, cx), Some([0.5, 0.1]), "a roster change during the drag put the voice back");
    assert_eq!(saved(&model, 5, cx), None);
    let after_join = pushes(&model, cx);
    // Its end saves the place once; the engine has it already.
    cx.update(|cx| crate::actions::voice::set_user_spatial_position(5, 0.5, 0.1, cx));
    cx.run_until_parked();
    assert_eq!(writes.get(), 1, "the drag's end wrote the settings {} times", writes.get());
    assert_eq!(saved(&model, 5, cx), Some([0.5, 0.1]));
    assert_eq!(pushes(&model, cx), after_join, "the drag's end sent the same place again");
    // A keyboard step (or any saved move): that person alone.
    cx.update(|cx| crate::actions::voice::set_user_spatial_position(2, -0.3, 0.2, cx));
    assert_eq!(pushes(&model, cx), after_join + 1);
    // Reset puts 2 back on the arc: 2 alone.
    cx.update(|cx| crate::actions::voice::reset_spatial_positions(&[2], cx));
    assert_eq!(pushes(&model, cx), after_join + 2);
    assert_eq!(saved(&model, 2, cx), None);

    // Off again: nothing, also for a roster change or a drag.
    cx.update(|cx| crate::actions::voice::set_spatial_audio_enabled(false, cx));
    let off = pushes(&model, cx);
    deliver(&model, cx, [presence("lounge", &[2, 5, 8, 9, ME])]);
    cx.update(|cx| crate::actions::voice::drag_user_spatial_position(8, 0.1, 0.1, cx));
    cx.update(|cx| crate::actions::voice::set_user_spatial_position(8, 0.1, 0.1, cx));
    assert_eq!(pushes(&model, cx), off, "positions sent while Spatial Audio is off");
    assert_eq!(saved(&model, 8, cx), Some([0.1, 0.1]), "the layout is still saved while off");
    // On: everyone in the session once more (2, 5, 8, 9).
    cx.update(|cx| crate::actions::voice::set_spatial_audio_enabled(true, cx));
    assert_eq!(pushes(&model, cx), off + 4);
    assert_eq!(sent(&model, 8, cx), Some([0.1, 0.1]));
}

fn engine(id: u64, running: bool) -> CoreEvent {
    CoreEvent::VoiceEngineState(VoiceEngineStatePayload { engine: id, running })
}

fn studio(id: u64, uid: Uid, active: bool) -> CoreEvent {
    CoreEvent::VoiceUserStudioMode(VoiceUserStudioModePayload { engine: id, uid, active })
}

/// Of `among`, the people the session holds as sending in Studio Mode.
fn studio_senders(model: &Model, among: &[Uid], cx: &mut TestAppContext) -> Vec<Uid> {
    model.live.voice.session.read_with(cx, |s, _| among.iter().copied().filter(|u| s.is_studio_peer(*u)).collect())
}

/// Decision a6: `voice_user_studio_mode` reports remote Studio Mode senders on the session; a
/// uid of 0 names nobody; the same channel entered again keeps them; a disconnect forgets them.
#[gpui::test]
fn a_studio_sender_is_reported_and_forgotten(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    deliver(&model, cx, [presence("lounge", &[2, 5, ME])]);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    assert!(studio_senders(&model, &[0, 2, 5], cx).is_empty());

    deliver(&model, cx, [engine(1, true), studio(1, 0, true), studio(1, 5, true)]);
    assert_eq!(studio_senders(&model, &[0, 2, 5], cx), vec![5]);
    deliver(&model, cx, [studio(1, 5, false)]);
    assert!(studio_senders(&model, &[0, 2, 5], cx).is_empty());

    deliver(&model, cx, [studio(1, 5, true)]);
    cx.update(|cx| model.live.voice.session.update(cx, |s, cx| s.enter(&key("lounge"), 0, cx)));
    assert_eq!(studio_senders(&model, &[5], cx), vec![5], "the same channel entered again");

    cx.update(|cx| crate::actions::voice::disconnect(&model, cx));
    assert!(studio_senders(&model, &[5], cx).is_empty(), "a disconnect keeps nobody");
    // The stopping engine's last report, and its end, after we left: nothing.
    deliver(&model, cx, [studio(1, 2, true), engine(1, false)]);
    assert!(studio_senders(&model, &[2, 5], cx).is_empty(), "a report of the engine we left counted");
}

/// Review of a6, F1: a moderator's move keeps the engine (only its encryption group changes), so
/// what that engine reported stays: the Studio sender moved along with us stays hidden from the
/// stage (it was forgotten, and the engine, reporting changes only, never said it again), one
/// already in the destination is reported by the same engine when its packets come, and one who
/// stays behind is the engine's until it drops them.
#[gpui::test]
fn a_moderators_move_keeps_every_studio_sender(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    deliver(&model, cx, [presence("lounge", &[2, 5, ME]), presence("squad", &[3])]);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    // 2 (moved with us) and 5 (stays behind) in Studio Mode.
    deliver(&model, cx, [engine(1, true), studio(1, 2, true), studio(1, 5, true)]);

    deliver(
        &model,
        cx,
        [
            presence("squad", &[2, 3, ME]),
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
    assert_eq!(studio_senders(&model, &[2, 3, 5], cx), vec![2, 5], "the move forgot what the running engine reported");
    // 3, already in squad, sends in Studio Mode: its first packet is a change for the engine.
    deliver(&model, cx, [studio(1, 3, true)]);
    assert_eq!(studio_senders(&model, &[2, 3, 5], cx), vec![2, 3, 5]);
    // 5 is dropped by the engine (no packet for 5 s): reported off.
    deliver(&model, cx, [studio(1, 5, false)]);
    assert_eq!(studio_senders(&model, &[2, 3, 5], cx), vec![2, 3]);
}

/// Review of a6, F1's minor: our own switch stops the old engine in the background and starts a
/// new one; a report of the old engine arriving after the new one started, or its end, changes
/// nothing; the new engine's start replaces what the old one reported, before or after our switch
/// was drawn.
#[gpui::test]
fn our_switch_keeps_only_the_new_engines_studio_senders(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    deliver(&model, cx, [presence("lounge", &[2, 6, ME]), presence("squad", &[3])]);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    deliver(&model, cx, [engine(1, true), studio(1, 2, true)]);

    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("squad"), true, false, cx));
    // Until the new engine starts, the old one's report stands (2 isn't in squad: not drawn).
    assert_eq!(studio_senders(&model, &[2, 3, 6], cx), vec![2]);
    deliver(&model, cx, [engine(2, true), studio(1, 6, true), studio(2, 3, true), engine(1, false)]);
    assert_eq!(studio_senders(&model, &[2, 3, 6], cx), vec![3], "a late report or the end of the old engine counted");

    // The other order: the old engine's late report first, then the new engine's start.
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    deliver(&model, cx, [studio(2, 6, true), engine(3, true), studio(3, 2, true), engine(2, false)]);
    assert_eq!(studio_senders(&model, &[2, 3, 6], cx), vec![2]);
}

/// A DM call after a channel: the call's engine starts, and may report the peer's Studio Mode,
/// before the call shows as connected; that report stays (it used to be cleared by the
/// connection, and the engine never said it again). The channel engine's late end changes nothing;
/// the hang-up forgets it.
#[gpui::test]
fn a_call_after_a_channel_keeps_the_peers_studio_mode(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    let _fake = with_fake_calls(&model, cx);
    deliver(&model, cx, [presence("lounge", &[2, ME])]);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    deliver(&model, cx, [engine(1, true), studio(1, 2, true)]);
    cx.update(|cx| crate::actions::voice::disconnect(&model, cx));

    deliver(&model, cx, [signal("INVITE", "c1", 9)]);
    cx.update(crate::actions::calls::accept_call);
    cx.run_until_parked();
    deliver(
        &model,
        cx,
        [
            engine(2, true),
            studio(2, 9, true),
            CoreEvent::CallConnected(CallConnectedPayload { call_id: "c1".into(), rtt_ms: 1.0, path: "host".into(), verified: true }),
            engine(1, false),
        ],
    );
    model.live.voice.session.read_with(cx, |s, _| assert_eq!(s.call_peer, Some(9)));
    assert_eq!(studio_senders(&model, &[2, 9], cx), vec![9], "the call's peer was forgotten as the call connected");

    deliver(&model, cx, [signal("HANGUP", "c1", 9)]);
    assert!(studio_senders(&model, &[2, 9], cx).is_empty());
    deliver(&model, cx, [studio(2, 9, true), engine(2, false)]);
    assert!(studio_senders(&model, &[2, 9], cx).is_empty(), "the hung-up call's engine still counted");
}

/// Sign-out: nobody is held, and a report of the signed-out session's engine arriving later
/// doesn't count; the next session's engine starts afresh.
#[gpui::test]
fn sign_out_forgets_every_studio_sender(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    deliver(&model, cx, [presence("lounge", &[2, ME])]);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));
    deliver(&model, cx, [engine(4, true), studio(4, 2, true)]);
    deliver(&model, cx, [CoreEvent::LoggedOut(LoggedOutPayload { reason: None })]);
    assert!(studio_senders(&model, &[2, 3], cx).is_empty());
    deliver(&model, cx, [studio(4, 3, true), engine(4, false)]);
    assert!(studio_senders(&model, &[2, 3], cx).is_empty(), "a report of the signed-out session's engine counted");

    deliver(&model, cx, [CoreEvent::LoginSucceeded(LoginSucceededPayload { username: "perf2".into(), uid: ME, renames: true, devices: true })]);
    deliver(&model, cx, [engine(5, true), studio(5, 2, true)]);
    assert_eq!(studio_senders(&model, &[2, 3], cx), vec![2]);
}
