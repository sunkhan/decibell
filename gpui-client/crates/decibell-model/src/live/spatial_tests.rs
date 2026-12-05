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

/// Decision a6: `voice_user_studio_mode` reports remote Studio Mode senders on the session, and
/// switching channels, disconnecting, or entering a DM call clears the set so stale reports from a
/// stopped engine do not linger.
#[gpui::test]
fn a_studio_sender_is_reported_and_forgotten(cx: &mut TestAppContext) {
    let model = signed_in(cx);
    deliver(&model, cx, [presence("lounge", &[2, 5, ME])]);
    cx.update(|cx| crate::actions::voice::enter_channel(&model, key("lounge"), true, false, cx));

    let is_studio = |uid: Uid, cx: &mut TestAppContext| model.live.voice.session.read_with(cx, |s, _| s.is_studio_peer(uid));
    assert!(!is_studio(5, cx));

    // Reported active, then inactive; non-positive uid ignored.
    deliver(
        &model,
        cx,
        [
            CoreEvent::VoiceUserStudioMode(VoiceUserStudioModePayload { uid: 0, active: true }),
            CoreEvent::VoiceUserStudioMode(VoiceUserStudioModePayload { uid: 5, active: true }),
        ],
    );
    assert!(!is_studio(0, cx));
    assert!(is_studio(5, cx));
    assert!(!is_studio(2, cx));
    deliver(&model, cx, [CoreEvent::VoiceUserStudioMode(VoiceUserStudioModePayload { uid: 5, active: false })]);
    assert!(!is_studio(5, cx));

    // Re-entering the same channel keeps it; switching channels clears it.
    deliver(&model, cx, [CoreEvent::VoiceUserStudioMode(VoiceUserStudioModePayload { uid: 5, active: true })]);
    cx.update(|cx| model.live.voice.session.update(cx, |s, cx| s.enter(&key("lounge"), cx)));
    assert!(is_studio(5, cx), "re-entering the same channel must not clear studio_peers");
    cx.update(|cx| model.live.voice.session.update(cx, |s, cx| s.enter(&key("squad"), cx)));
    assert!(!is_studio(5, cx), "switching channels must clear studio_peers");

    // Disconnect clears it.
    deliver(&model, cx, [CoreEvent::VoiceUserStudioMode(VoiceUserStudioModePayload { uid: 5, active: true })]);
    assert!(is_studio(5, cx));
    cx.update(|cx| model.live.voice.session.update(cx, |s, cx| s.disconnect(cx)));
    assert!(!is_studio(5, cx), "disconnect must clear studio_peers");

    // Entering a DM call clears it.
    deliver(&model, cx, [CoreEvent::VoiceUserStudioMode(VoiceUserStudioModePayload { uid: 5, active: true })]);
    assert!(is_studio(5, cx));
    cx.update(|cx| model.live.voice.session.update(cx, |s, cx| s.enter_call(2, cx)));
    assert!(!is_studio(5, cx), "entering a DM call must clear studio_peers");
}
