//! Spatial Audio seen working (audit 2, C-27's client half, C-29 … C-32, C-41's keyboard reach):
//! this app as `perf3` listening, a headless `perf4` talking: its microphone is the monitor of a
//! null sink the check plays a 500 Hz tone into (its level swinging as speech does: needed while
//! the voice encoder used DTX, C-45, until a9; kept so recorded measurements stay comparable), sent unprocessed (`audio-raw`). Our two ears are
//! read from the test sink's monitor by `parec` (`decibell_harness::test_signals`): which side is
//! louder, never how it sounds.
//!
//! `voice-spatial`, two runs of the app on one profile:
//! 1. Spatial Audio off (a new profile's): perf4 sits in both ears alike. The dock's Spatial Audio
//!    button opens the popover; its switch turns it on: perf4 on the default arc, in front (both ears
//!    alike). A drag of perf4's node to the right (a grab off its centre, kept: no jump) puts perf4 in
//!    the right ear: during the drag the engine is handed at most one place per frame drawn and the
//!    settings aren't written, at the release once (C-30). A plain click moves and saves nothing
//!    (C-29). Dragged left, the left ear. Tab reaches the node, the arrows move it by 0.1, Shift +
//!    arrow by 0.02 (C-32). A double click puts it back on the arc, so does Reset. Settings →
//!    Audio's Spatial Audio switch off: both ears alike although the place is saved; on: the side
//!    again. Tab reaches the header's privacy-code badge (C-41; its Enter / Space copy is unit-tested
//!    on the test platform's clipboard: the desktop's clipboard and its history are left alone).
//! 2. Restarted: Spatial Audio still on and perf4's place kept; in Lounge the node is drawn there,
//!    the engine is given it, and perf4 is in that ear.

use decibell_harness::test_signals::{self, Player};

use super::*;
use super::studio_flows::listen;

const TALK_ENV: &str = "DECIBELL_TEST_TALK_SINK";
const HANDOFF: &str = "spatial-handoff.txt";
const TONE_HZ: f32 = 500.;
/// The stage's geometry (`crate::spatial`): its centre and the edge ring's radius, px.
const CENTER: f32 = 140.;
const RADIUS: f32 = 110.;

const ABOUT: &str = "Spatial Audio (C-27, C-29 … C-32, C-41): perf4 talks a 500 Hz tone, our ears read from the test sink: off alike; the dock's button opens the popover, its switch on: in front; perf4's node dragged right, then left, moves it to that ear (the grab kept; at most one place handed to the engine per frame, the settings written once at the release); a plain click changes nothing; Tab and the arrows (Shift: finer) move it; a double click and Reset put it back; Settings → Audio's switch off and on; Tab reaches the privacy-code badge; after a restart the switch and the place are kept, drawn and heard";
const STUDIO_ABOUT: &str = "Studio Mode senders in Spatial Audio (a6): perf4 in Studio Mode sends 440 Hz left / 660 Hz right with Spatial Audio on and perf4 placed hard right: default setting on leaves perf4 off the stage (with the Studio Mode footer) and plays stereo as sent at the played level; switched off in Settings → Audio draws perf4's node and folds to mono placed right (both ears carry both tones, right louder by ≥ 6 dB); on again hides the node and restores stereo as sent";

pub(super) fn tests() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-spatial", about: ABOUT, run: |cx| Box::pin(parent_spatial(cx)) },
        SelfTest { name: "voice-spatial-studio", about: STUDIO_ABOUT, run: |cx| Box::pin(parent_spatial_studio(cx)) },
    ]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-spatial", about: "(in the app) Spatial Audio in a session", run: |cx| Box::pin(check_spatial(cx)) },
        SelfTest { name: "voice-spatial-restart", about: "(in the app) Spatial Audio after a restart", run: |cx| Box::pin(check_spatial_restart(cx)) },
        SelfTest { name: "voice-spatial-studio", about: "(in the app) Studio Mode senders in Spatial Audio", run: |cx| Box::pin(check_spatial_studio(cx)) },
    ]
}

async fn parent_spatial(cx: TestCx) -> Result<()> {
    if !test_signals::tools_present() {
        cx.log("SKIP: pw-play or parec is missing (the test's sounds and level reads need them)");
        return Ok(());
    }
    let talk = match test_audio::NullSink::load("-talk") {
        Ok(sink) => sink,
        Err(e) => {
            cx.log(format_args!("SKIP: no null sink ({e:#})"));
            return Ok(());
        }
    };
    let profile = Profile::new("voice-spatial")?;
    let extra = vec![(TALK_ENV.to_string(), talk.name().to_string()), ("DECIBELL_LOG".into(), "info".into())];
    let first = parent_in_profile(cx.clone(), "voice-spatial", ACCOUNT, extra.clone(), &profile.0, |_| Ok(String::new())).await;
    // The restart runs once the first run got through the stage (its handoff written), also when
    // what it heard was wrong: a session that starts with Spatial Audio on is the other case.
    let result = if profile.0.join(HANDOFF).exists() {
        cx.log("restarting on the same profile (the saved sign-in signs in)");
        let second = parent_in_profile(cx, "voice-spatial-restart", ACCOUNT, extra, &profile.0, |_| Ok(String::new())).await;
        first.and(second)
    } else {
        first
    };
    drop(talk);
    result
}

// ── helpers ─────────────────────────────────────────────────────────────────────────────

fn saved(cx: &TestCx, uid: Uid) -> Result<Option<[f32; 2]>> {
    cx.update(move |_, cx| model(cx).settings.read(cx).get().spatial_positions_by_uid.get(&uid.to_string()).copied())
}

fn sent(cx: &TestCx, uid: Uid) -> Result<Option<[f32; 2]>> {
    cx.update(move |_, cx| model(cx).live.voice.session.read(cx).spatial().sent(uid))
}

fn pushes(cx: &TestCx) -> Result<u64> {
    cx.update(|_, cx| model(cx).live.voice.session.read(cx).spatial().pushes())
}

fn near(a: [f32; 2], b: [f32; 2], within: f32) -> bool {
    (a[0] - b[0]).abs() <= within && (a[1] - b[1]).abs() <= within
}

/// What our ears were expected to hear and didn't: collected, so the stage's own checks all run
/// and the run ends with every sound that was wrong (the audio rule: measured, never by ear).
#[derive(Default)]
struct Ears {
    problems: Vec<String>,
}

impl Ears {
    /// Our left ear's level over the right's (dB), perf4's tone; `None` (noted) when it isn't heard.
    async fn balance(&mut self, cx: &TestCx, sink: &str, when: &str) -> Result<Option<f32>> {
        match balance(cx, sink).await {
            Ok(b) => Ok(Some(b)),
            Err(e) => {
                cx.log(format_args!("{when}: {e:#}"));
                self.problems.push(format!("{when}: {e:#}"));
                Ok(None)
            }
        }
    }

    /// `ok` holds of the balance, else `what` is noted.
    fn expect(&mut self, cx: &TestCx, b: Option<f32>, ok: impl Fn(f32) -> bool, what: &str) {
        if let Some(b) = b
            && !ok(b)
        {
            cx.log(format_args!("{what} ({b:+.1} dB)"));
            self.problems.push(format!("{what} ({b:+.1} dB)"));
        }
    }

    fn finish(self) -> Result<()> {
        ensure!(self.problems.is_empty(), "what our ears heard was wrong: {}", self.problems.join("; "));
        Ok(())
    }
}

/// Our left ear's level over the right's (dB), perf4's tone.
async fn balance(cx: &TestCx, sink: &str) -> Result<f32> {
    let rec = listen(cx, sink, 1.5).await?;
    let (l, r) = (test_signals::db(test_signals::tone_power(&rec.left, TONE_HZ)), test_signals::db(test_signals::tone_power(&rec.right, TONE_HZ)));
    let at = |ch: &[f32], hz: f32| test_signals::db(test_signals::tone_power(ch, hz));
    log::warn!(
        "selftest-mark: perf4's tone left {l:.1}, right {r:.1} dBFS; broadband rms left {:.1}, right {:.1}; left at 250 / 1000 Hz {:.1} / {:.1}",
        test_signals::Recording::rms_db(&rec.left),
        test_signals::Recording::rms_db(&rec.right),
        at(&rec.left, 250.),
        at(&rec.left, 1000.)
    );
    if l.max(r) <= -45. {
        // Where did it go? The strongest frequency in 300 … 800 Hz (2 Hz steps), and how the
        // level moves over the recording (four windows).
        let ch = if l >= r { &rec.left } else { &rec.right };
        let (peak_hz, peak_db) = (150..=400).map(|k| (k as f32 * 2., at(ch, k as f32 * 2.))).fold((0., -200.), |b, x| if x.1 > b.1 { x } else { b });
        let quarters: Vec<String> = ch.chunks(ch.len() / 4).map(|w| format!("{:.1}", test_signals::Recording::rms_db(w))).collect();
        bail!("perf4's tone isn't heard (left {l:.1}, right {r:.1} dBFS at {TONE_HZ} Hz; the loudest in 300 … 800 Hz: {peak_hz} Hz at {peak_db:.1} dBFS; rms by quarter [{}])", quarters.join(", "));
    }
    Ok(l - r)
}

/// The window point of a stage position (the stage's probe is its drawn box).
fn stage_point(at: [f32; 2]) -> Result<gpui::Point<Pixels>> {
    let stage = probes::bounds("spatial-stage").context("the spatial stage isn't drawn")?;
    Ok(point(stage.left() + gpui::px(CENTER + at[0] * RADIUS), stage.top() + gpui::px(CENTER - at[1] * RADIUS)))
}

/// What a drag measured.
struct Dragged {
    /// Positions handed to the core while the pointer moved, and frames drawn meanwhile.
    pushes: u64,
    frames: u64,
    /// Settings writes while it moved, and after the release.
    writes_during: u32,
    writes_after: u32,
}

/// Drags `uid`'s node, grabbed 5 / 4 px off its centre, so that its centre ends at `to`: thirty
/// pointer moves in three bursts, a frame after each burst.
async fn drag_node(cx: &TestCx, uid: Uid, to: [f32; 2]) -> Result<Dragged> {
    close_toasts(cx)?;
    settle_drawn(cx).await?;
    let node = wait_probe(cx, &format!("spatial-node:{uid}")).await?;
    let grab = point(gpui::px(5.), gpui::px(4.));
    let start = point(node.center().x + grab.x, node.center().y + grab.y);
    let target = stage_point(to)?;
    let end = point(target.x + grab.x, target.y + grab.y);
    let writes = std::rc::Rc::new(std::cell::Cell::new(0u32));
    let _watch = {
        let writes = writes.clone();
        cx.update(move |_, cx| cx.observe(&model(cx).settings, move |_, _| writes.set(writes.get() + 1)))?
    };
    cx.mouse_down(start, 1, gpui::Modifiers::default())?;
    // The window's pointer listeners are the next frame's.
    draw_pending(cx)?;
    let (pushes0, frames0) = (pushes(cx)?, cx.frames()?);
    for burst in 0..3 {
        for i in 1..=10 {
            let f = (burst * 10 + i) as f32 / 30.;
            cx.mouse_drag(point(start.x + (end.x - start.x) * f, start.y + (end.y - start.y) * f))?;
        }
        cx.sleep(Duration::from_millis(60)).await;
    }
    let report = Dragged {
        pushes: pushes(cx)? - pushes0,
        frames: cx.frames()?.since(frames0).drawn,
        writes_during: writes.get(),
        writes_after: 0,
    };
    cx.mouse_up(end)?;
    cx.sleep(Duration::from_millis(400)).await;
    park_pointer(cx)?;
    Ok(Dragged { writes_after: writes.get() - report.writes_during, ..report })
}

/// Tab until `focused` says the focus is there (at most 120 presses).
async fn tab_to(cx: &TestCx, what: &str, focused: impl Fn(&gpui::Window) -> bool) -> Result<u32> {
    for presses in 1..=120 {
        cx.press("tab")?;
        cx.sleep(Duration::from_millis(25)).await;
        if cx.update(|window, _| focused(window))? {
            settle_drawn(cx).await?;
            return Ok(presses);
        }
    }
    bail!("120 Tab presses never reached {what}")
}

/// perf4, talking the tone in Lounge, and the tone's player. Joined and heard before it returns.
async fn talker(cx: &TestCx, talk: &str) -> Result<(Peer, Player)> {
    // perf4's microphone is the talk sink's monitor; its output and its echo reference stay on the
    // test sink (`Peer`'s `audio-devices`), so nothing could take the tone out as perf4's own echo.
    // Never muted or deafened (a fresh profile is neither): `mute` / `deafen` then `undeafen` /
    // `unmute` race in the core, and undeafening can restore the mute.
    let mic = format!("{talk}.monitor");
    let peer = Peer::start_plain(PEER, &steps(&[
        "e2ee-ready", PASSPHRASE, "audio-input", &mic, "audio-raw", "voice-join", "Lounge", "wait", "mls", "ready", "print", "joined",
        "wait-file", "@cue:quit", "voice-leave", "logout",
    ]))?;
    peer.wait_line(cx, "MARK joined", Duration::from_secs(60)).await?;
    let dir = std::env::temp_dir().join(format!("decibell-spatial-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let wav = dir.join("talk.wav");
    // Its level swings as speech does: needed while perf4's voice encoder used DTX (audit 2, C-45,
    // until a9 turned DTX off), and kept so the recorded measurements stay comparable.
    test_signals::write_wav(&wav, 1, &test_signals::speechlike_sine(TONE_HZ, 0.25, 240.))?;
    let player = Player::start(&wav, talk, "spatial-talk")?;
    let uid = account_uid(PEER)?;
    wait_for(cx, Duration::from_secs(15), "perf4's voice (speaking)", move |cx| model(cx).live.voice.speaking.read(cx).is_speaking(uid)).await?;
    Ok((peer, player))
}

async fn open_popover(cx: &TestCx) -> Result<()> {
    close_toasts(cx)?;
    click_probe(cx, "user-panel-audio-controls").await?;
    wait_probe(cx, "audio-tab-spatial").await?;
    if probes::bounds("spatial-stage").is_none() {
        click_probe(cx, "audio-tab-spatial").await?;
    }
    wait_probe(cx, "spatial-stage").await?;
    settle_drawn(cx).await?;
    Ok(())
}

fn handoff_path() -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var("DECIBELL_USER_DATA_DIR").context("no profile")?).join(HANDOFF))
}

// ── voice-spatial ───────────────────────────────────────────────────────────────────────

async fn check_spatial(cx: TestCx) -> Result<()> {
    let (Some(sink), Ok(talk)) = (test_sink(), std::env::var(TALK_ENV)) else {
        cx.log("SKIP: the test's sinks aren't here (no pactl)");
        return Ok(());
    };
    ready(&cx).await?;
    ensure!(!cx.update(|_, cx| model(cx).settings.read(cx).get().spatial_audio_enabled)?, "a new profile starts with Spatial Audio on");
    join(&cx, LOUNGE).await?;
    // Listening, muted (never sending what we play back to perf4): perf4's voice in our ears.
    super::tones::muted_not_deafened(&cx).await?;
    let (peer, _tone) = talker(&cx, &talk).await?;
    let uid = account_uid(PEER)?;
    cx.sleep(Duration::from_millis(800)).await;
    let mut ears = Ears::default();
    let off = ears.balance(&cx, &sink, "Spatial Audio off").await?;
    cx.log(format_args!("Spatial Audio off: perf4 left − right {off:+.1?} dB"));
    ears.expect(&cx, off, |b| b.abs() <= 1.5, "with Spatial Audio off perf4 isn't in both ears alike");

    // The dock's button opens the popover; its switch turns it on: the default arc, in front.
    open_popover(&cx).await?;
    click_probe(&cx, "spatial-popover-toggle").await?;
    wait_for(&cx, Duration::from_secs(3), "Spatial Audio on", |cx| model(cx).settings.read(cx).get().spatial_audio_enabled).await?;
    let front = decibell_core::media::spatial::default_position(0, 1);
    ensure!(sent(&cx, uid)? == Some(front), "switched on, the engine wasn't given perf4's place on the arc ({:?})", sent(&cx, uid)?);
    cx.sleep(Duration::from_millis(600)).await;
    let center = ears.balance(&cx, &sink, "switched on in a session").await?;
    if center.is_none() {
        // Does it come back? Measured again over the next seconds (perf4 talks on).
        for wait in [2u64, 4] {
            cx.sleep(Duration::from_secs(wait)).await;
            let again = balance(&cx, &sink).await;
            cx.log(format_args!("  {wait} s later: {:?}", again.as_ref().map_err(|e| format!("{e:#}"))));
        }
    }
    cx.log(format_args!("the popover's switch on: perf4 at {front:?} (the arc, in front), left − right {center:+.1?} dB"));
    ears.expect(&cx, center, |b| b.abs() <= 1.5, "perf4 in front isn't in both ears alike");

    // A drag to the right.
    let right = [0.9, 0.];
    let d = drag_node(&cx, uid, right).await?;
    cx.log(format_args!(
        "dragged right: {} place(s) handed to the engine over {} frames drawn while it moved, {} settings write(s) meanwhile, {} at the release",
        d.pushes, d.frames, d.writes_during, d.writes_after
    ));
    ensure!(d.pushes <= d.frames.max(1), "a drag handed the engine {} places over {} frames", d.pushes, d.frames);
    ensure!(d.writes_during == 0, "the settings were written {} times during the drag", d.writes_during);
    ensure!(d.writes_after == 1, "the release wrote the settings {} times", d.writes_after);
    let at = saved(&cx, uid)?.context("the drag saved nothing")?;
    ensure!(near(at, right, 0.03), "dragged with the grab kept to {right:?}, saved at {at:?} (the node jumped?)");
    ensure!(sent(&cx, uid)? == Some(at), "the engine wasn't given the saved place");
    cx.sleep(Duration::from_millis(400)).await;
    let r = ears.balance(&cx, &sink, "placed right").await?;
    cx.log(format_args!("perf4 saved at {at:?}: left − right {r:+.1?} dB"));
    ears.expect(&cx, r, |b| b <= -6., "perf4 placed right isn't in the right ear");

    // A plain click: nothing moves, nothing is saved (C-29).
    let before = (saved(&cx, uid)?, pushes(&cx)?);
    settle_drawn(&cx).await?;
    let node = wait_probe(&cx, &format!("spatial-node:{uid}")).await?;
    cx.click(point(node.center().x + gpui::px(9.), node.center().y - gpui::px(7.)))?;
    cx.sleep(Duration::from_millis(400)).await;
    park_pointer(&cx)?;
    ensure!((saved(&cx, uid)?, pushes(&cx)?) == before, "a plain click on the node moved or saved it: {before:?} → {:?}", (saved(&cx, uid)?, pushes(&cx)?));
    cx.log("a click 11 px off the node's centre moved and saved nothing");

    // Left.
    let left = [-0.9, 0.];
    let d = drag_node(&cx, uid, left).await?;
    let at = saved(&cx, uid)?.context("the drag saved nothing")?;
    ensure!(near(at, left, 0.03) && d.writes_during == 0 && d.writes_after == 1, "dragged left: saved {at:?}, writes {} / {}", d.writes_during, d.writes_after);
    cx.sleep(Duration::from_millis(400)).await;
    let l = ears.balance(&cx, &sink, "placed left").await?;
    cx.log(format_args!("dragged left ({} places over {} frames): saved {at:?}, left − right {l:+.1?} dB", d.pushes, d.frames));
    ears.expect(&cx, l, |b| b >= 6., "perf4 placed left isn't in the left ear");

    // The keyboard (C-32): Tab reaches the node; the arrows step it.
    let presses = tab_to(&cx, "perf4's node", move |w| crate::spatial::focused_node(w) == Some(uid)).await?;
    ensure!(probes::text_of("spatial-footer").is_some_and(|t| t.contains('·')), "the footer doesn't describe the focused person");
    let step = |cx: &TestCx, key: &'static str, want: [f32; 2]| {
        let cx = cx.clone();
        async move {
            cx.press(key)?;
            wait_for(&cx, Duration::from_secs(2), &format!("{key} to move perf4"), move |cx| {
                model(cx).settings.read(cx).get().spatial_positions_by_uid.get(&uid.to_string()).is_some_and(|p| near(*p, want, 0.005))
            })
            .await?;
            anyhow::Ok(())
        }
    };
    let x0 = at[0];
    step(&cx, "right", [x0 + crate::spatial::KEY_STEP, 0.]).await?;
    step(&cx, "right", [x0 + 2. * crate::spatial::KEY_STEP, 0.]).await?;
    step(&cx, "shift-right", [x0 + 2. * crate::spatial::KEY_STEP + crate::spatial::KEY_STEP_FINE, 0.]).await?;
    step(&cx, "up", [x0 + 2. * crate::spatial::KEY_STEP + crate::spatial::KEY_STEP_FINE, crate::spatial::KEY_STEP]).await?;
    cx.log(format_args!(
        "Tab reached perf4's node after {presses} presses (footer \"{}\"); right, right, Shift+right, up moved it to {:?}",
        probes::text_of("spatial-footer").unwrap_or_default(),
        saved(&cx, uid)?
    ));

    // A double click puts it back on the arc (its first press moves nothing).
    park_pointer(&cx)?;
    settle_drawn(&cx).await?;
    let node = wait_probe(&cx, &format!("spatial-node:{uid}")).await?.center();
    cx.mouse_down(node, 1, gpui::Modifiers::default())?;
    cx.mouse_up(node)?;
    cx.mouse_down(node, 2, gpui::Modifiers::default())?;
    cx.mouse_up(node)?;
    wait_for(&cx, Duration::from_secs(2), "the double click's reset", move |cx| {
        !model(cx).settings.read(cx).get().spatial_positions_by_uid.contains_key(&uid.to_string())
    })
    .await?;
    ensure!(sent(&cx, uid)? == Some(front), "after the double click the engine has {:?}, not the arc's {front:?}", sent(&cx, uid)?);
    park_pointer(&cx)?;
    cx.log("a double click put perf4 back on the arc (saved place gone, the engine told)");

    // Reset (shown once someone has a saved place).
    drag_node(&cx, uid, [0.5, 0.5]).await?;
    ensure!(saved(&cx, uid)?.is_some(), "the drag saved nothing");
    settle_drawn(&cx).await?;
    click_probe(&cx, "spatial-reset-all").await?;
    wait_for(&cx, Duration::from_secs(2), "Reset", move |cx| model(cx).settings.read(cx).get().spatial_positions_by_uid.is_empty()).await?;
    ensure!(sent(&cx, uid)? == Some(front), "after Reset the engine has {:?}", sent(&cx, uid)?);
    cx.log("Reset put everyone back on the arc");

    // Right again, kept for the restart. Then Settings → Audio's switch.
    drag_node(&cx, uid, right).await?;
    let kept = saved(&cx, uid)?.context("the drag saved nothing")?;
    click_probe(&cx, "user-panel-audio-controls").await?;
    // (Our input meter follows perf4's voice in our output: the window draws on.)
    super::studio_flows::open_audio_tab_live(&cx).await?;
    let switch = super::studio_flows::scroll_into_view_live(&cx, "audio-spatial-audio").await?;
    // With Spatial Audio on, the Studio Mode override row is drawn.
    wait_probe(&cx, "audio-spatial-ignore-studio").await?;
    cx.click(switch.center())?;
    park_pointer(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "Spatial Audio off", |cx| !model(cx).settings.read(cx).get().spatial_audio_enabled).await?;
    probes::forget("audio-spatial-ignore-studio");
    draw_pending(&cx)?;
    cx.sleep(Duration::from_millis(600)).await;
    draw_pending(&cx)?;
    ensure!(probes::bounds("audio-spatial-ignore-studio").is_none(), "audio-spatial-ignore-studio is still drawn with Spatial Audio off");
    let off_saved = ears.balance(&cx, &sink, "switched off in Settings").await?;
    ears.expect(&cx, off_saved, |b| b.abs() <= 1.5, "switched off in Settings, perf4 (placed right) isn't in both ears alike");
    cx.sleep(Duration::from_millis(700)).await;
    let switch = super::studio_flows::scroll_into_view_live(&cx, "audio-spatial-audio").await?;
    cx.click(switch.center())?;
    park_pointer(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "Spatial Audio on", |cx| model(cx).settings.read(cx).get().spatial_audio_enabled).await?;
    wait_probe(&cx, "audio-spatial-ignore-studio").await?;
    ensure!(sent(&cx, uid)? == Some(kept), "switched on again, the engine wasn't given the saved place");
    cx.sleep(Duration::from_millis(600)).await;
    let on_saved = ears.balance(&cx, &sink, "switched on again in Settings").await?;
    cx.log(format_args!("Settings → Audio's switch: off {off_saved:+.1?} dB, on again {on_saved:+.1?} dB (placed at {kept:?})"));
    ears.expect(&cx, on_saved, |b| b <= -6., "switched on again in Settings, perf4 isn't in the right ear");
    close_settings(&cx).await?;

    // The header's privacy-code badge is a tab stop (C-41).
    wait_for(&cx, Duration::from_secs(5), "the privacy code", |cx| {
        model(cx).live.voice.session.read(cx).e2ee.as_ref().is_some_and(|e| !e.privacy_code.is_empty())
    })
    .await?;
    draw_pending(&cx)?;
    let presses = tab_to(&cx, "the privacy-code badge", crate::pane::e2ee_badge_focused).await?;
    cx.log(format_args!("Tab reached the header's privacy-code badge after {presses} presses (Enter / Space copy: unit-tested, the desktop's clipboard left alone)"));

    std::fs::write(handoff_path()?, format!("{} {}", kept[0], kept[1]))?;
    peer.cue("quit")?;
    leave(&cx).await?;
    ears.finish()
}

// ── voice-spatial-restart ───────────────────────────────────────────────────────────────

async fn check_spatial_restart(cx: TestCx) -> Result<()> {
    let (Some(sink), Ok(talk)) = (test_sink(), std::env::var(TALK_ENV)) else {
        cx.log("SKIP: the test's sinks aren't here (no pactl)");
        return Ok(());
    };
    let text = std::fs::read_to_string(handoff_path()?)?;
    let kept: Vec<f32> = text.split_whitespace().map(str::parse).collect::<Result<_, _>>()?;
    let kept = [kept[0], kept[1]];
    ready(&cx).await?;
    let uid = account_uid(PEER)?;
    ensure!(cx.update(|_, cx| model(cx).settings.read(cx).get().spatial_audio_enabled)?, "Spatial Audio didn't outlive the restart");
    ensure!(saved(&cx, uid)? == Some(kept), "perf4's place didn't outlive the restart: {:?}, saved {kept:?}", saved(&cx, uid)?);
    join(&cx, LOUNGE).await?;
    super::tones::muted_not_deafened(&cx).await?;
    let (peer, _tone) = talker(&cx, &talk).await?;
    ensure!(sent(&cx, uid)? == Some(kept), "the new session's engine has {:?} for perf4, saved {kept:?}", sent(&cx, uid)?);
    open_popover(&cx).await?;
    let node = wait_probe(&cx, &format!("spatial-node:{uid}")).await?.center();
    let want = stage_point(kept)?;
    let off = (f32::from(node.x - want.x), f32::from(node.y - want.y));
    ensure!(off.0.abs() <= 2. && off.1.abs() <= 2., "perf4's node is drawn {off:?} px from its saved place");
    cx.sleep(Duration::from_millis(600)).await;
    let mut ears = Ears::default();
    let b = ears.balance(&cx, &sink, "after the restart (on from the session's start)").await?;
    cx.log(format_args!("after the restart: Spatial Audio on, perf4 kept at {kept:?}, drawn there, the engine given it; left − right {b:+.1?} dB"));
    ears.expect(&cx, b, |b| b <= -6., "after the restart perf4 isn't in the right ear");
    click_probe(&cx, "user-panel-audio-controls").await?;
    peer.cue("quit")?;
    leave(&cx).await?;
    ears.finish()
}

// ── voice-spatial-studio ────────────────────────────────────────────────────────────────

async fn parent_spatial_studio(cx: TestCx) -> Result<()> {
    if !test_signals::tools_present() {
        cx.log("SKIP: pw-play or parec is missing (the test's sounds and level reads need them)");
        return Ok(());
    }
    let talk = match test_audio::NullSink::load("-talk") {
        Ok(sink) => sink,
        Err(e) => {
            cx.log(format_args!("SKIP: no null sink ({e:#})"));
            return Ok(());
        }
    };
    let extra = vec![(TALK_ENV.to_string(), talk.name().to_string()), ("DECIBELL_LOG".into(), "info".into())];
    let result = parent_env(cx, "voice-spatial-studio", ACCOUNT, extra).await;
    drop(talk);
    result
}

async fn check_spatial_studio(cx: TestCx) -> Result<()> {
    use super::studio_flows::{AMPLITUDE, apart, ears, ears_text, lr_tones, open_audio_tab_live, scroll_into_view_live};

    let (Some(sink), Ok(talk)) = (test_sink(), std::env::var(TALK_ENV)) else {
        cx.log("SKIP: the test's sinks aren't here (no pactl)");
        return Ok(());
    };
    ready(&cx).await?;
    let (spatial0, ignore0) = cx.update(|_, cx| {
        let s = model(cx).settings.read(cx).get();
        (s.spatial_audio_enabled, s.spatial_ignore_studio_mode)
    })?;
    ensure!(!spatial0 && ignore0, "new profile defaults wrong: spatial={spatial0}, ignore_studio={ignore0}");

    join(&cx, LOUNGE).await?;
    super::tones::muted_not_deafened(&cx).await?;
    let uid = account_uid(PEER)?;
    // Spatial Audio on, perf4 saved hard right.
    cx.update(move |_, cx| {
        actions::voice::set_spatial_audio_enabled(true, cx);
        actions::voice::set_user_spatial_position(uid, 0.9, 0.0, cx);
    })?;
    wait_for(&cx, Duration::from_secs(3), "Spatial Audio on", |cx| model(cx).settings.read(cx).get().spatial_audio_enabled).await?;

    // perf4 in Studio Mode sends 440 Hz left and 660 Hz right.
    let mic = format!("{talk}.monitor");
    let peer = Peer::start_plain(PEER, &steps(&[
        "e2ee-ready", PASSPHRASE, "audio-input", &mic, "audio-studio", "voice-join", "Lounge", "wait", "mls", "ready", "print", "joined",
        "wait-file", "@cue:quit", "voice-leave", "logout",
    ]))?;
    peer.wait_line(&cx, "MARK joined", Duration::from_secs(60)).await?;
    let wav = lr_tones(180.)?;
    let _player = Player::start(&wav, &talk, "spatial-studio-talk")?;
    wait_for(&cx, Duration::from_secs(15), "perf4 reported in Studio Mode and speaking", move |cx| {
        model(cx).live.voice.session.read(cx).is_studio_peer(uid) && model(cx).live.voice.speaking.read(cx).is_speaking(uid)
    })
    .await?;

    let node_probe = format!("spatial-node:{uid}");
    let played = test_signals::db(AMPLITUDE);
    let want_footer = "People in Studio Mode are heard as they send, not placed";

    // 1. Setting on (default): perf4 off the stage, recommended footer, stereo heard as sent.
    probes::forget(&node_probe);
    open_popover(&cx).await?;
    ensure!(probes::bounds(&node_probe).is_none(), "with ignore-studio on, perf4's node is drawn on the stage");
    ensure!(
        probes::text_of("spatial-footer").as_deref() == Some(want_footer),
        "unexpected spatial footer when everyone is hidden: {:?}",
        probes::text_of("spatial-footer")
    );
    cx.sleep(Duration::from_millis(800)).await;
    let mut on1 = ears(&listen(&cx, &sink, 1.5).await?);
    if !apart(on1, 20.) {
        cx.sleep(Duration::from_millis(500)).await;
        on1 = ears(&listen(&cx, &sink, 1.5).await?);
    }
    cx.log(format_args!("ignore-studio on (default): node hidden, footer ok; ears {}", ears_text(on1)));
    ensure!(apart(on1, 20.), "with ignore-studio on, stereo channels are not separated: {}", ears_text(on1));
    ensure!(
        (on1[0][0] - played).abs() <= 3. && (on1[1][1] - played).abs() <= 3.,
        "with ignore-studio on, tones at {:.1} / {:.1} dB vs played {played:.1} dB",
        on1[0][0],
        on1[1][1]
    );
    click_probe(&cx, "user-panel-audio-controls").await?;

    // 2. Setting off in Settings → Audio: node drawn, folded to mono and placed hard right.
    open_audio_tab_live(&cx).await?;
    let switch = scroll_into_view_live(&cx, "audio-spatial-ignore-studio").await?;
    cx.click(switch.center())?;
    park_pointer(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "ignore-studio off", |cx| !model(cx).settings.read(cx).get().spatial_ignore_studio_mode).await?;
    close_settings(&cx).await?;

    open_popover(&cx).await?;
    wait_probe(&cx, &node_probe).await?;
    cx.sleep(Duration::from_millis(800)).await;
    let off = ears(&listen(&cx, &sink, 1.5).await?);
    cx.log(format_args!("ignore-studio off: node drawn; ears {}", ears_text(off)));
    // Folded: both ears carry both 440 Hz and 660 Hz at similar relative levels.
    ensure!(
        off[0][0] > -45. && off[0][1] > -45. && off[1][0] > -45. && off[1][1] > -45.
            && (off[0][0] - off[0][1]).abs() <= 4.
            && (off[1][0] - off[1][1]).abs() <= 4.,
        "with ignore-studio off, Studio sender isn't folded to mono in both ears: {}",
        ears_text(off)
    );
    // Placed hard right: right ear louder than left ear by at least 6 dB on both tones.
    ensure!(
        off[1][0] - off[0][0] >= 6. && off[1][1] - off[0][1] >= 6.,
        "with ignore-studio off, perf4 placed hard right isn't ≥ 6 dB louder in right ear: {}",
        ears_text(off)
    );
    click_probe(&cx, "user-panel-audio-controls").await?;

    // 3. Setting on again in Settings → Audio: node gone, stereo heard as sent again.
    open_audio_tab_live(&cx).await?;
    let switch = scroll_into_view_live(&cx, "audio-spatial-ignore-studio").await?;
    cx.click(switch.center())?;
    park_pointer(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "ignore-studio on again", |cx| model(cx).settings.read(cx).get().spatial_ignore_studio_mode).await?;
    close_settings(&cx).await?;

    probes::forget(&node_probe);
    open_popover(&cx).await?;
    ensure!(probes::bounds(&node_probe).is_none(), "with ignore-studio back on, perf4's node is still drawn");
    ensure!(
        probes::text_of("spatial-footer").as_deref() == Some(want_footer),
        "unexpected spatial footer when hidden again: {:?}",
        probes::text_of("spatial-footer")
    );
    cx.sleep(Duration::from_millis(800)).await;
    let mut on2 = ears(&listen(&cx, &sink, 1.5).await?);
    if !apart(on2, 20.) {
        cx.sleep(Duration::from_millis(500)).await;
        on2 = ears(&listen(&cx, &sink, 1.5).await?);
    }
    cx.log(format_args!("ignore-studio on again: node hidden; ears {}", ears_text(on2)));
    ensure!(apart(on2, 20.), "with ignore-studio back on, stereo channels are not separated: {}", ears_text(on2));
    ensure!(
        (on2[0][0] - played).abs() <= 3. && (on2[1][1] - played).abs() <= 3.,
        "with ignore-studio back on, tones at {:.1} / {:.1} dB vs played {played:.1} dB",
        on2[0][0],
        on2[1][1]
    );

    click_probe(&cx, "user-panel-audio-controls").await?;
    peer.cue("quit")?;
    leave(&cx).await
}
