//! The voice indicators seen working in a session on the local stack (audit 2: C-34, C-38, C-19),
//! as `perf3` in Lounge, every sound on null sinks of the parent's (the guard on):
//!
//! - `voice-muted-bubble` (7.14): a tone into the null-sink microphone while muted (not deafened)
//!   drives the core's real detector: the bubble over the user panel's mute button, gone 3 s later
//!   though the talking goes on, not again inside the quiet time; unmuting, deafening and leaving
//!   each clear it and the quiet time (talking afterwards shows it at once); a click on it unmutes.
//!   (Hidden without SPEAK: `voice-no-speak`. That it comes back once the 60 s are over is the core's
//!   unit test: nothing here waits a minute.)
//! - `voice-ptt-cues` (7.16): Settings → Audio's switch clicked off and on (saved); push to talk
//!   pressed and released through the core's hotkey dispatch (what a bound key's listener calls:
//!   the core's gate and the model's action, no input into the desktop), the rising and the falling
//!   chirp read back from the session's output (the sink's monitor), mixed into the session's own
//!   stream, the release's at the release (a 400 ms release delay is not waited for); push to mute
//!   the other way round in voice activity; nothing with the switch off, muted, deafened, for push
//!   to talk in voice activity, or outside a session; in a DM call with perf4 the same chirps.
//! - `voice-stats-popover` (7.10): the user panel's latency readout opens the connection-stats
//!   popover; what it draws (the ping, the loss, the points of both lines of the graph) is the
//!   session's history, and it grows while the popover is open; Escape closes it, and so does a
//!   press outside it. (A second click on the readout doesn't: the press dismisses it as a press
//!   outside, the click opens it again; Electron's `UserPanel.tsx` does the same.)

use decibell_core::hotkeys::Action;
use gpui::SharedString;

use super::tones::{self, Recorder, Tone, join_with_mic, mic_sink, parent_with_mic, session_on_mic, use_mic};
use super::*;

pub(super) fn tests() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: "voice-muted-bubble",
            about: "(PARITY 7.14) muted in Lounge, a tone into the null-sink microphone: the \"You're muted\" bubble over the mute button, gone after 3 s though the tone goes on, not again inside the quiet time; unmute, deafen and leave each clear it and the quiet time; a click on it unmutes",
            run: |cx| Box::pin(parent_with_mic(cx, "voice-muted-bubble", ACCOUNT, Vec::new())),
        },
        SelfTest {
            name: "voice-ptt-cues",
            about: "(PARITY 7.16) Settings → Audio's push-to-talk sounds switch clicked off and on; in Lounge push to talk pressed and released (the core's hotkey dispatch): a rising then a falling chirp in the session's output (its sink's monitor), no stream of their own, the release's at the release; push to mute the other way round in voice activity; none with the switch off, muted, deafened, for push to talk in voice activity, or outside a session; the same chirps in a DM call",
            run: |cx| Box::pin(parent_with_mic(cx, "voice-ptt-cues", ACCOUNT, Vec::new())),
        },
        SelfTest {
            name: "voice-stats-popover",
            about: "(PARITY 7.10) in Lounge the latency readout opens the connection-stats popover: the drawn ping and loss are the session's last sample, the graph draws a point per sample on both lines, and it grows while open; Escape closes it, and so does a press outside it",
            run: |cx| Box::pin(parent(cx, "voice-stats-popover")),
        },
    ]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-muted-bubble", about: "(in the app) the \"You're muted\" bubble", run: |cx| Box::pin(check_muted_bubble(cx)) },
        SelfTest { name: "voice-ptt-cues", about: "(in the app) push-to-talk sounds", run: |cx| Box::pin(check_ptt_cues(cx)) },
        SelfTest { name: "voice-stats-popover", about: "(in the app) the connection-stats popover", run: |cx| Box::pin(check_stats_popover(cx)) },
    ]
}

// ── voice-muted-bubble ──────────────────────────────────────────────────────────────────

/// Someone talking: a 440 Hz sine at 0.3 of full scale (−13.5 dBFS RMS; the detector wants
/// 4 of 6 frames above −36 dBFS after its 80 Hz high-pass).
const TALK_HZ: f64 = 440.;
const TALK: f64 = 0.3;

fn self_state(cx: &mut App) -> (bool, bool) {
    let s = model(cx).live.voice.session.read(cx);
    (s.muted, s.deafened)
}

fn muted_speaking(cx: &mut App) -> bool {
    model(cx).live.voice.session.read(cx).muted_speaking
}

/// The user panel drew the bubble (its last render).
fn bubble_drawn() -> bool {
    probes::flag_set("user-panel-muted-speaking")
}

/// Talks into the microphone until the bubble is drawn: the tone (still playing) and how long it took.
async fn talk_until_shown(cx: &TestCx, mic: &str, what: &str, seconds: f64) -> Result<(Tone, Duration)> {
    let tone = Tone::play(mic, TALK_HZ, TALK, seconds)?;
    let t = wait_for(cx, Duration::from_secs(3), &format!("{what}: the core to hear muted speech"), muted_speaking).await?;
    wait_drawn(cx, &format!("{what}: the bubble"), bubble_drawn).await?;
    cx.log(format_args!("{what}: the bubble shows {} ms after the talking started", t.as_millis()));
    Ok((tone, t))
}

/// Talks for `seconds`; the bubble must not show meanwhile.
async fn talk_unheeded(cx: &TestCx, mic: &str, seconds: f64, what: &str) -> Result<()> {
    let tone = Tone::play(mic, TALK_HZ, TALK, seconds)?;
    while tone.elapsed() < Duration::from_secs_f64(seconds) {
        let heard = cx.update(|_, cx| muted_speaking(cx))?;
        ensure!(!heard && !bubble_drawn(), "{what}: the bubble showed {} ms into the talking", tone.elapsed().as_millis());
        cx.sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

async fn self_state_is(cx: &TestCx, what: &str, want: (bool, bool)) -> Result<()> {
    wait_for(cx, Duration::from_secs(5), what, move |cx| self_state(cx) == want).await?;
    Ok(())
}

/// Gone at once: the model's flag within `limit`, then the panel's frame without the bubble.
async fn bubble_gone(cx: &TestCx, what: &str, limit: Duration) -> Result<Duration> {
    let t = wait_for(cx, Duration::from_secs(5), what, |cx| !muted_speaking(cx)).await?;
    wait_drawn(cx, what, || !bubble_drawn()).await?;
    ensure!(t <= limit, "{what}: the bubble stayed {} ms", t.as_millis());
    Ok(t)
}

async fn check_muted_bubble(cx: TestCx) -> Result<()> {
    let Some(mic) = mic_sink() else {
        cx.log("SKIP: no microphone sink (no pactl)");
        return Ok(());
    };
    ready(&cx).await?;
    use_mic(&cx, &mic)?;
    join_with_mic(&cx, LOUNGE, &mic).await?;
    // Muted (ready's) but not deafened: where the detector listens.
    cx.update(|_, cx| actions::voice::set_deafen(false, cx))?;
    self_state_is(&cx, "muted, not deafened", (true, false)).await?;
    cx.sleep(Duration::from_millis(800)).await;
    ensure!(!cx.update(|_, cx| muted_speaking(cx))? && !bubble_drawn(), "the bubble shows on a silent microphone");

    // 1. Talking while muted: the bubble over the mute button, 3 s, and not again while the
    //    talking goes on.
    let (tone, _) = talk_until_shown(&cx, &mic, "talking while muted", 6.5).await?;
    let shown_at = Instant::now();
    let bubble = wait_probe(&cx, "user-panel-muted-speaking").await?;
    let mute = wait_probe(&cx, "user-panel-mute").await?;
    ensure!(
        bubble.bottom() <= mute.top() + gpui::px(1.) && (bubble.center().x - mute.center().x).abs() <= gpui::px(2.),
        "the bubble at {bubble:?} isn't over the mute button at {mute:?}"
    );
    cx.log(format_args!("the bubble sits over the mute button ({bubble:?} over {mute:?})"));
    wait_for(&cx, Duration::from_secs(6), "the bubble to go by itself", |cx| !muted_speaking(cx)).await?;
    let held = shown_at.elapsed();
    wait_drawn(&cx, "the bubble gone after its time", || !bubble_drawn()).await?;
    ensure!((2.6..=3.8).contains(&held.as_secs_f64()), "the bubble showed {} ms, not 3 s", held.as_millis());
    let left = Duration::from_secs_f64(6.4).saturating_sub(tone.elapsed());
    let quiet_from = Instant::now();
    while quiet_from.elapsed() < left {
        let heard = cx.update(|_, cx| muted_speaking(cx))?;
        ensure!(!heard && !bubble_drawn(), "the bubble came back while the talking went on ({} ms after it went)", quiet_from.elapsed().as_millis());
        cx.sleep(Duration::from_millis(50)).await;
    }
    drop(tone);
    cx.log(format_args!("it went {} ms after it showed, the talking going on; not again for the {} ms the talking lasted", held.as_millis(), left.as_millis()));
    // 2. Talking again a moment later, inside the 60 s quiet time: nothing.
    cx.sleep(Duration::from_millis(500)).await;
    talk_unheeded(&cx, &mic, 2.5, "talking again inside the quiet time").await?;
    cx.log("talking again 0.5 s later, inside the quiet time: no bubble");

    // 3. Unmuting clears the quiet time: muted again, talking shows it at once.
    click_probe(&cx, "user-panel-mute").await?;
    self_state_is(&cx, "the mute button to unmute", (false, false)).await?;
    cx.sleep(Duration::from_millis(400)).await;
    click_probe(&cx, "user-panel-mute").await?;
    self_state_is(&cx, "the mute button to mute again", (true, false)).await?;
    let (tone, _) = talk_until_shown(&cx, &mic, "unmuted and muted again", 4.).await?;

    // 4. Deafening clears it at once; undeafened (still muted), the quiet time is gone too.
    click_probe(&cx, "user-panel-deafen").await?;
    let t = bubble_gone(&cx, "deafening", Duration::from_millis(800)).await?;
    drop(tone);
    cx.log(format_args!("deafening cleared the bubble ({} ms)", t.as_millis()));
    click_probe(&cx, "user-panel-deafen").await?;
    self_state_is(&cx, "undeafened, still muted", (true, false)).await?;
    let (tone, _) = talk_until_shown(&cx, &mic, "deafened and undeafened", 4.).await?;

    // 5. A click on the bubble unmutes.
    let bubble = wait_probe(&cx, "user-panel-muted-speaking").await?;
    cx.click(bubble.center())?;
    park_pointer(&cx)?;
    self_state_is(&cx, "the bubble's click to unmute", (false, false)).await?;
    let t = bubble_gone(&cx, "the bubble's click", Duration::from_millis(800)).await?;
    drop(tone);
    cx.log(format_args!("a click on the bubble unmuted; the bubble went ({} ms)", t.as_millis()));

    // 6. Leaving clears it; back in (still muted), talking shows it at once.
    cx.update(|_, cx| actions::voice::set_mute(true, cx))?;
    self_state_is(&cx, "muted again", (true, false)).await?;
    let (tone, _) = talk_until_shown(&cx, &mic, "muted again", 4.).await?;
    cx.update(|_, cx| actions::voice::leave_voice_channel(cx))?;
    let t = bubble_gone(&cx, "leaving", Duration::from_millis(1500)).await?;
    wait_for(&cx, Duration::from_secs(10), "leaving voice", |cx| !model(cx).live.voice.session.read(cx).media_session_active()).await?;
    drop(tone);
    cx.log(format_args!("leaving cleared the bubble ({} ms)", t.as_millis()));
    join_with_mic(&cx, LOUNGE, &mic).await?;
    let state = cx.update(|_, cx| self_state(cx))?;
    if state.1 {
        cx.update(|_, cx| actions::voice::set_deafen(false, cx))?;
    }
    self_state_is(&cx, "back in Lounge, muted", (true, false)).await?;
    let (tone, _) = talk_until_shown(&cx, &mic, "back in Lounge after leaving", 3.).await?;
    drop(tone);
    leave(&cx).await?;
    Ok(())
}

// ── voice-ptt-cues ──────────────────────────────────────────────────────────────────────

/// A hold action through the core's dispatch: what a listener calls once it saw the bound key
/// (`hotkeys::dispatch`: the core's gate, then `hotkey_action` to the model).
fn hold(action: Action, pressed: bool) -> Result<()> {
    let name = serde_json::to_value(action)?.as_str().context("the action's name")?.to_string();
    decibell_core::api::hotkeys::hotkeys_inject(decibell_core::api::hotkeys::HotkeysInjectArgs { action: name, pressed, source: "selftest".into() })
        .map_err(|e| anyhow::anyhow!("hotkeys_inject: {e}"))
}

fn ptt_cues(cues: &CueLog) -> Vec<Cue> {
    cues.take().into_iter().filter(|c| matches!(c, Cue::Play(Sound::PttActivate | Sound::PttDeactivate))).collect()
}

/// Where the session's sound goes: the parent's sink, read from its monitor.
fn chirp_floor() -> f32 {
    0.01
}

/// Press, hold 600 ms, release; the cues asked for, and the bursts the output carried, each with its
/// sweep (Hz at the start, Hz at the end).
async fn press_release(cx: &TestCx, out: &str, cues: &CueLog, action: Action) -> Result<(Vec<Cue>, Vec<(tones::Burst, (f64, f64))>, Duration)> {
    cues.take();
    let rec = Recorder::start(out)?;
    cx.sleep(Duration::from_millis(400)).await;
    hold(action, true)?;
    cx.sleep(Duration::from_millis(600)).await;
    hold(action, false)?;
    let released = Instant::now();
    let release_cue = wait_for(cx, Duration::from_millis(700), "", {
        let seen = cues.seen.clone();
        move |_| seen.borrow().len() >= 2
    })
    .await
    .unwrap_or_else(|_| released.elapsed());
    cx.sleep(Duration::from_millis(500)).await;
    let samples = rec.finish();
    let asked = ptt_cues(cues);
    let found = tones::bursts(&samples, chirp_floor()).into_iter().map(|b| (b, tones::sweep(&samples, b))).collect();
    Ok((asked, found, release_cue))
}

fn describe(found: &[(tones::Burst, (f64, f64))]) -> String {
    found
        .iter()
        .map(|(b, (f0, f1))| format!("{:.0} ms long at {:.0} ms, {f0:.0} → {f1:.0} Hz", b.ms(), b.at_ms()))
        .collect::<Vec<_>>()
        .join("; ")
}

/// A chirp: 15–60 ms long (34 ms, its quiet ends under the floor), in the chirps' band (580 to
/// 960 Hz), sweeping by 40 Hz or more between the halves of its loud part (some 90–100 Hz).
fn chirp(found: &(tones::Burst, (f64, f64)), rising: bool) -> bool {
    let (b, (f0, f1)) = found;
    let band = |f: f64| (520. ..=1020.).contains(&f);
    (15. ..=60.).contains(&b.ms()) && band(*f0) && band(*f1) && if rising { *f1 > f0 + 40. } else { *f1 < f0 - 40. }
}

/// A setting a case turns on (`true`) and back off.
type Toggle = fn(bool, &mut App);

async fn check_ptt_cues(cx: TestCx) -> Result<()> {
    let (Some(mic), Some(out)) = (mic_sink(), test_sink()) else {
        cx.log("SKIP: no test sinks (no pactl)");
        return Ok(());
    };
    ready(&cx).await?;
    use_mic(&cx, &mic)?;
    let enabled = |cx: &mut App| model(cx).settings.read(cx).get().ptt_sounds_enabled;
    ensure!(cx.update(|_, cx| enabled(cx))?, "push-to-talk sounds are off in a new profile");

    // Settings → Audio's switch, clicked off and on again: saved each time.
    open_audio_tab(&cx).await?;
    for want in [false, true] {
        let switch = scroll_into_view(&cx, "audio-ptt-sounds").await?;
        cx.click(switch.center())?;
        park_pointer(&cx)?;
        wait_for(&cx, Duration::from_secs(3), &format!("the switch to turn the sounds {}", if want { "on" } else { "off" }), move |cx| enabled(cx) == want).await?;
        settle_drawn(&cx).await?;
        // Past the double-click interval: the next press is a click of its own.
        cx.sleep(Duration::from_millis(700)).await;
    }
    cx.log("Settings → Audio: \"Push-to-talk & push-to-mute sounds\" clicked off, then on (saved each time)");
    close_settings(&cx).await?;

    // In Lounge, unmuted and undeafened, push to talk with a 400 ms release delay.
    join_with_mic(&cx, LOUNGE, &mic).await?;
    cx.update(|_, cx| {
        actions::voice::set_deafen(false, cx);
        actions::voice::set_mute(false, cx);
        actions::hotkeys::set_input_mode(true, Some(400), cx);
    })?;
    wait_for(&cx, Duration::from_secs(5), "unmuted and undeafened", |cx| {
        let s = model(cx).live.voice.session.read(cx);
        !s.muted && !s.deafened
    })
    .await?;
    // The join's own sound has played out.
    cx.sleep(Duration::from_millis(1500)).await;
    let cues = CueLog::start(&cx)?;

    let (asked, found, release) = press_release(&cx, &out, &cues, Action::PushToTalk).await?;
    cx.log(format_args!("push to talk pressed and released: asked {asked:?}; the output carried {}", describe(&found)));
    ensure!(asked == vec![Cue::Play(Sound::PttActivate), Cue::Play(Sound::PttDeactivate)], "push to talk asked for {asked:?}");
    ensure!(release < Duration::from_millis(250), "the release's chirp was asked for {} ms after the release (the 400 ms delay is the gate's, not the sound's)", release.as_millis());
    ensure!(!test_audio::has_thread("decibell-cue"), "a stream of the sounds' own: the chirps didn't go into the session's output");
    ensure!(found.len() == 2 && chirp(&found[0], true) && chirp(&found[1], false), "the output didn't carry a rising then a falling chirp: {}", describe(&found));
    let apart = found[1].0.at_ms() - found[0].0.at_ms();
    ensure!((450. ..=900.).contains(&apart), "the chirps are {apart:.0} ms apart, the key was held 600 ms");
    session_on_mic(&cx, "the chirps played", &mic).await?;
    cx.log(format_args!("rising at the press, falling {apart:.0} ms later at the release, asked {} ms after it; in the session's own output", release.as_millis()));

    // Push to mute in voice activity: falling at the press, rising at the release.
    cx.update(|_, cx| actions::hotkeys::set_input_mode(false, None, cx))?;
    cx.sleep(Duration::from_millis(300)).await;
    let (asked, found, _) = press_release(&cx, &out, &cues, Action::PushToMute).await?;
    cx.log(format_args!("push to mute in voice activity: asked {asked:?}; the output carried {}", describe(&found)));
    ensure!(asked == vec![Cue::Play(Sound::PttDeactivate), Cue::Play(Sound::PttActivate)], "push to mute asked for {asked:?}");
    ensure!(found.len() == 2 && chirp(&found[0], false) && chirp(&found[1], true), "the output didn't carry a falling then a rising chirp: {}", describe(&found));

    // None for push to talk in voice activity.
    let (asked, found, _) = press_release(&cx, &out, &cues, Action::PushToTalk).await?;
    ensure!(asked.is_empty() && found.is_empty(), "push to talk in voice activity: asked {asked:?}, played {}", describe(&found));
    cx.log("push to talk in voice activity: no sound");

    // None with the switch off, muted, or deafened (push to talk mode again).
    cx.update(|_, cx| actions::hotkeys::set_input_mode(true, Some(400), cx))?;
    let cases: [(&str, Toggle); 3] = [
        ("the switch off", |on, cx| actions::voice::set_ptt_sounds_enabled(!on, cx)),
        ("muted", |on, cx| actions::voice::set_mute(on, cx)),
        ("deafened", |on, cx| actions::voice::set_deafen(on, cx)),
    ];
    for (what, set) in cases {
        cx.update(|_, cx| set(true, cx))?;
        cx.sleep(Duration::from_millis(500)).await;
        let (asked, found, _) = press_release(&cx, &out, &cues, Action::PushToTalk).await?;
        cx.update(|_, cx| set(false, cx))?;
        ensure!(asked.is_empty() && found.is_empty(), "push to talk with {what}: asked {asked:?}, played {}", describe(&found));
        cx.log(format_args!("push to talk with {what}: no sound"));
        cx.sleep(Duration::from_millis(500)).await;
    }
    wait_for(&cx, Duration::from_secs(5), "unmuted and undeafened again", |cx| {
        let s = model(cx).live.voice.session.read(cx);
        !s.muted && !s.deafened && s.media_session_active()
    })
    .await?;

    // None outside a session (the cue would be an interface sound on the same sink). The leave's
    // own sound plays out first, and the session's streams close.
    leave(&cx).await?;
    closed_after_session(&cx).await?;
    cx.sleep(Duration::from_millis(300)).await;
    let (asked, found, _) = press_release(&cx, &out, &cues, Action::PushToTalk).await?;
    ensure!(asked.is_empty() && found.is_empty(), "push to talk outside a session: asked {asked:?}, played {}", describe(&found));
    cx.log("push to talk outside a session: no sound");

    // A DM call is a live session too: the same chirps in its output (perf4 answers, muted, on the
    // parent's sink).
    let peer_uid = account_uid(PEER)?;
    let peer = Peer::start(&steps(&[
        "audio-devices", &out, "print", "ready-for-call", "wait", "call", "incoming", "answer", "wait", "call", "active", "print", "connected",
        "wait", "call", "idle", "print", "ended", "logout",
    ]))?;
    peer.wait_line(&cx, "MARK ready-for-call", Duration::from_secs(60)).await?;
    cx.update(move |_, cx| actions::calls::start_call(peer_uid, cx))?;
    wait_for(&cx, Duration::from_secs(30), "the call to connect", |cx| model(cx).live.calls.read(cx).status == CallStatus::Active).await?;
    peer.wait_line(&cx, "MARK connected", Duration::from_secs(10)).await?;
    wait_for(&cx, Duration::from_secs(5), "the call's session, unmuted and undeafened", |cx| {
        let s = model(cx).live.voice.session.read(cx);
        s.call_peer.is_some() && !s.muted && !s.deafened
    })
    .await?;
    session_on_mic(&cx, "in the call", &mic).await?;
    // The call's own sounds have played out.
    cx.sleep(Duration::from_millis(1500)).await;
    let (asked, found, _) = press_release(&cx, &out, &cues, Action::PushToTalk).await?;
    cx.log(format_args!("push to talk in a DM call: asked {asked:?}; the output carried {}", describe(&found)));
    ensure!(asked == vec![Cue::Play(Sound::PttActivate), Cue::Play(Sound::PttDeactivate)], "push to talk in a call asked for {asked:?}");
    ensure!(found.len() == 2 && chirp(&found[0], true) && chirp(&found[1], false), "the call's output didn't carry a rising then a falling chirp: {}", describe(&found));
    ensure!(!test_audio::has_thread("decibell-cue"), "a stream of the sounds' own in the call: the chirps didn't go into the call's output");
    cx.update(|_, cx| {
        actions::hotkeys::set_input_mode(false, None, cx);
        actions::voice::set_mute(true, cx);
        actions::voice::set_deafen(true, cx);
        actions::calls::end_call(Some("Call ended"), true, cx);
    })?;
    peer.wait_line(&cx, "MARK ended", Duration::from_secs(15)).await?;
    wait_for(&cx, Duration::from_secs(10), "the call's engine to stop", |cx| !model(cx).live.voice.session.read(cx).media_session_active()).await?;
    Ok(())
}

// ── voice-stats-popover ─────────────────────────────────────────────────────────────────

/// The session's history: samples, those with a ping, the last one.
fn history(cx: &mut App) -> (usize, usize, Option<decibell_model::live::voice::stats::StatsSample>) {
    let stats = model(cx).live.voice.stats.read(cx);
    let samples = stats.samples();
    (samples.len(), samples.iter().filter(|s| s.ping_ms.is_some()).count(), samples.back().copied())
}

/// What the popover should draw for the history now: (ping, loss, graph).
fn expected(cx: &mut App) -> (String, String, String) {
    let (n, pinged, last) = history(cx);
    let ping = last.and_then(|s| s.ping_ms).map_or("—".to_string(), |p| format!("{p} ms"));
    let loss = last.map_or(0., |s| s.loss_pct);
    let loss = if loss < 0.1 { "0%".to_string() } else if loss < 10. { format!("{loss:.1}%") } else { format!("{}%", loss.round()) };
    (ping, loss, format!("ping {pinged} loss {n}"))
}

fn drawn() -> (String, String, String) {
    let read = |key: &str| probes::text_of(key).map(|t| t.to_string()).unwrap_or_default();
    (read("stats-ping"), read("stats-loss"), read("stats-graph"))
}

fn stats_open(cx: &mut App) -> bool {
    crate::state::VoiceUi::try_global(cx).is_some_and(|ui| matches!(ui.read(cx).popover, Some(crate::state::PanelPopover::Stats(_))))
}

async fn check_stats_popover(cx: TestCx) -> Result<()> {
    ready(&cx).await?;
    join(&cx, LOUNGE).await?;
    let t = wait_for(&cx, Duration::from_secs(20), "three samples with a ping", |cx| history(cx).1 >= 3).await?;
    cx.log(format_args!("three samples with a ping {} ms after the join", t.as_millis()));
    probes::forget("connection-stats");
    for key in ["stats-ping", "stats-loss", "stats-graph"] {
        probes::text(key, &SharedString::default());
    }
    click_probe(&cx, "user-panel-latency").await?;
    wait_for(&cx, Duration::from_secs(5), "the connection-stats popover", stats_open).await?;
    let card = wait_probe(&cx, "connection-stats").await?;
    // What it drew is the history (a sample landing in between is drawn by the next frame).
    let matched = |cx: &mut App| drawn() == expected(cx);
    wait_for(&cx, Duration::from_secs(3), "the popover to draw the session's history", matched).await.with_context(|| {
        format!("drawn {:?}", drawn())
    })?;
    let (ping, loss, graph) = drawn();
    let n = cx.update(|_, cx| history(cx).0)?;
    cx.log(format_args!("the popover at {card:?} draws Ping {ping}, Loss {loss}, the graph \"{graph}\" ({n} samples)"));
    ensure!(n >= 3 && graph == format!("ping {n} loss {n}"), "the graph drew {graph:?} for {n} samples with a ping each");
    // Open, it follows the history: the next sample is drawn.
    wait_for(&cx, Duration::from_secs(6), "the next sample", move |cx| history(cx).0 > n).await?;
    wait_for(&cx, Duration::from_secs(3), "the popover to draw the next sample", matched).await.with_context(|| format!("drawn {:?}", drawn()))?;
    let (_, _, grown) = drawn();
    cx.log(format_args!("a sample later the graph reads \"{grown}\""));
    // Escape closes it; opened again, a press outside it (on the voice header) closes it too.
    for (how, close) in [("Escape", true), ("a press on the voice header", false)] {
        if !cx.update(|_, cx| stats_open(cx))? {
            click_probe(&cx, "user-panel-latency").await?;
            wait_for(&cx, Duration::from_secs(5), "the popover again", stats_open).await?;
            settle_drawn(&cx).await?;
        }
        if close {
            draw_pending(&cx)?;
            cx.keystroke("escape")?;
        } else {
            let header = wait_probe(&cx, "voice-header").await?;
            cx.click(point(header.left() + header.size.width * 0.6, header.center().y))?;
            park_pointer(&cx)?;
        }
        wait_for(&cx, Duration::from_secs(3), &format!("{how} to close the popover"), |cx| !stats_open(cx)).await?;
        probes::forget("connection-stats");
        cx.update(|window, _| window.refresh())?;
        settle_drawn(&cx).await?;
        ensure!(probes::bounds("connection-stats").is_none(), "the popover is still drawn after {how}");
        cx.log(format_args!("{how} closed it"));
    }
    leave(&cx).await?;
    Ok(())
}
