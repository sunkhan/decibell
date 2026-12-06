//! Music / Studio Mode and stereo stream audio seen working (audit 2, C-26, C-25, C-14): this app as
//! `perf3`, a headless `perf4` the listener or the streamer. Every sound plays on null sinks the
//! parent made, and every level is read from a sink's monitor by `parec`, both channels apart
//! (`decibell_harness::test_signals`): routing, separation and levels, never quality.
//!
//! - `voice-studio`: our microphone is the monitor of a two-channel sink the check plays 440 Hz into
//!   on the left and 660 Hz on the right; perf4 listens on a sink of its own. Studio Mode switched
//!   on in Settings → Audio reaches the engine at once (the engine's `voice_studio_mode` answer and
//!   its log), the STUDIO badge shows, echo cancellation's system loopback goes (the speech
//!   processing is bypassed), the processing controls are drawn dimmed and clicks on the dimmed
//!   auto-sensitivity, echo-cancellation, noise-suppression and gain-control controls, and Space
//!   and Enter on the last three focused, change nothing (C-25, a3; Space is first shown to flip
//!   gain control with Studio Mode off); perf4 hears 440 Hz on the left and 660 Hz on the
//!   right, apart, at the level played (no suppressor or gain control in the way): a client decodes
//!   a packet in stereo only when it is flagged so. Off again: all of it goes back.
//! - `voice-stream-stereo`: perf4 streams a recording whose sound is 440 Hz left and 660 Hz right;
//!   watched with "Stereo stream audio" off (the default) both ears get both tones; switched on in
//!   Settings → Audio, each ear gets its own; off, both again; on and off four times more, each
//!   ear its own every time (C-44). Then the setting saved on before a session starts: stereo
//!   from the new session's start (C-43).

use decibell_harness::test_signals::{self, Player, Recording, tone_power};

use super::*;

const MIC_ENV: &str = "DECIBELL_TEST_MIC_SINK";
const EAR_ENV: &str = "DECIBELL_TEST_EAR_SINK";
const LEFT_HZ: f32 = 440.;
const RIGHT_HZ: f32 = 660.;
/// The tones' amplitude as played (−12 dBFS).
pub(super) const AMPLITUDE: f32 = 0.25;

const STUDIO_ABOUT: &str = "Studio Mode in a session (C-26, C-25, a3): our microphone is a two-channel test sink playing 440 Hz left and 660 Hz right; switched on in Settings → Audio it reaches the engine at once (its answer and log), the STUDIO badge shows, echo cancellation's loopback goes, the processing controls are drawn dimmed and clicks on the dimmed auto-sensitivity, echo-cancellation, noise-suppression and gain-control controls, and Space and Enter on the last three focused, change nothing (each compared after it; the keyboard first shown to flip gain control with Studio Mode off); perf4, listening on a sink of its own, hears 440 Hz left and 660 Hz right apart at the level played; off again, all back";
const STEREO_ABOUT: &str = "stereo stream audio (C-14): perf4 streams 440 Hz left / 660 Hz right; watched with the switch off both ears get both tones, switched on in Settings → Audio each ear its own, off again both, and four times more by the setting (C-44); saved on before a session: stereo from its start (C-43)";

pub(super) fn tests() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-studio", about: STUDIO_ABOUT, run: |cx| Box::pin(parent_studio(cx)) },
        SelfTest { name: "voice-stream-stereo", about: STEREO_ABOUT, run: |cx| Box::pin(parent_stream_stereo(cx)) },
    ]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-studio", about: "(in the app) Studio Mode in a session", run: |cx| Box::pin(check_studio(cx)) },
        SelfTest { name: "voice-stream-stereo", about: "(in the app) stereo stream audio", run: |cx| Box::pin(check_stream_stereo(cx)) },
    ]
}

// ── shared ──────────────────────────────────────────────────────────────────────────────

/// What `parec` records of `sink` for `seconds`, off the UI thread.
pub(super) async fn listen(cx: &TestCx, sink: &str, seconds: f32) -> Result<Recording> {
    let sink = sink.to_string();
    cx.app().background_executor().spawn(async move { test_signals::record(&sink, Duration::from_secs_f32(seconds)) }).await
}

/// Join `channel` from the sidebar with MLS ready, our microphone on a sink of the test's own (not
/// the test sink: [`join`] checks that one; the parent's guard checks every stream).
pub(super) async fn join_on_own_mic(cx: &TestCx, channel: &str) -> Result<()> {
    click_sidebar_row(cx, &format!("voice:{channel}")).await?;
    let ch = channel.to_string();
    let t = wait_for(cx, Duration::from_secs(20), "the voice session with MLS ready", move |cx| {
        let s = model(cx).live.voice.session.read(cx);
        s.is_connected_to(daily_gaming(), &ch) && s.e2ee.as_ref().is_some_and(|e| e.phase == VoiceE2eePhase::Ready)
    })
    .await?;
    cx.log(format_args!("in {channel}, MLS ready after {} ms", t.as_millis()));
    Ok(())
}

/// Settings → Audio opened while the window keeps drawing (a meter following a sound, a watched
/// stream): [`open_audio_tab`] without waiting for the drawing to stop, which it doesn't. A
/// window that draws every frame has the state's handlers in its last frame.
pub(super) async fn open_audio_tab_live(cx: &TestCx) -> Result<()> {
    cx.update(|_, cx| model(cx).overlays.update(cx, |o, cx| o.open_modal(decibell_model::stores::overlays::modal::SETTINGS, cx)))?;
    let tab = wait_probe(cx, "settings-tab:audio").await?;
    cx.sleep(Duration::from_millis(400)).await;
    cx.click(tab.center())?;
    park_pointer(cx)?;
    wait_for(cx, Duration::from_secs(5), "the Audio tab's meter", |cx| meters(cx) == 1).await?;
    cx.sleep(Duration::from_millis(400)).await;
    Ok(())
}

/// [`scroll_into_view`] while the window keeps drawing: a short wait per wheel step instead of the
/// drawing stopping.
pub(super) async fn scroll_into_view_live(cx: &TestCx, key: &str) -> Result<Bounds<Pixels>> {
    let mut bounds = wait_probe(cx, key).await?;
    let v = cx.update(|window, cx| decibell_ui::visible_window_bounds(window, cx))?;
    let (top, bottom) = (v.top() + gpui::px(120.), v.bottom() - gpui::px(80.));
    let mut notches = 0;
    while bounds.top() < top || bounds.bottom() > bottom {
        ensure!(notches < 40, "{key} at {bounds:?} never scrolled into view ({v:?})");
        let dy = if bounds.bottom() > bottom { gpui::px(-160.) } else { gpui::px(160.) };
        let at = v.center();
        cx.update(move |window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                    position: at,
                    delta: gpui::ScrollDelta::Pixels(point(gpui::px(0.), dy)),
                    modifiers: gpui::Modifiers::default(),
                    touch_phase: gpui::TouchPhase::Moved,
                    source: Default::default(),
                }),
                cx,
            )
        })?;
        cx.sleep(Duration::from_millis(250)).await;
        draw_pending(cx)?;
        bounds = probes::bounds(key).context("the probe vanished")?;
        notches += 1;
    }
    cx.sleep(Duration::from_millis(150)).await;
    Ok(bounds)
}

/// Unmuted and not deafened, set one after the other and each waited for (`set_voice_state`).
pub(super) async fn unmuted_not_deafened(cx: &TestCx) -> Result<()> {
    super::set_voice_state(cx, false, false).await
}

/// Each ear's level of the two tones, dBFS: `[[left 440, left 660], [right 440, right 660]]`.
pub(super) fn ears(rec: &Recording) -> [[f32; 2]; 2] {
    [&rec.left, &rec.right].map(|ch| [test_signals::db(tone_power(ch, LEFT_HZ)), test_signals::db(tone_power(ch, RIGHT_HZ))])
}

pub(super) fn ears_text(e: [[f32; 2]; 2]) -> String {
    format!("left {:.1} / {:.1} dB, right {:.1} / {:.1} dB (440 / 660 Hz)", e[0][0], e[0][1], e[1][0], e[1][1])
}

/// Each ear holds its own tone, the other at least `apart` dB below it.
pub(super) fn apart(e: [[f32; 2]; 2], apart: f32) -> bool {
    e[0][0] - e[0][1] >= apart && e[1][1] - e[1][0] >= apart
}

/// Both ears hold both tones, within `within` dB of each other (a mono mix).
pub(super) fn mixed(e: [[f32; 2]; 2], within: f32) -> bool {
    (e[0][0] - e[1][0]).abs() <= within && (e[0][1] - e[1][1]).abs() <= within && e[0][0] > -40. && e[0][1] > -40.
}

/// A WAV of the left and right tones for `seconds`, in the profile.
pub(super) fn lr_tones(seconds: f32) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("decibell-studio-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let wav = dir.join("lr.wav");
    let samples = test_signals::stereo(&test_signals::sine(LEFT_HZ, AMPLITUDE, seconds), &test_signals::sine(RIGHT_HZ, AMPLITUDE, seconds));
    test_signals::write_wav(&wav, 2, &samples)?;
    Ok(wav)
}

/// The echo canceller's system loopbacks (capture streams of this process, PipeWire-native): the
/// devices they record.
pub(super) fn aec_loopbacks() -> Result<Vec<String>> {
    Ok(test_audio::streams_of_tree(&[std::process::id()])?
        .into_iter()
        .filter(|s| s.capture && s.node.contains("aec-loopback"))
        .map(|s| s.device)
        .collect())
}

pub(super) async fn wait_loopbacks(cx: &TestCx, what: &str, want: impl Fn(&[String]) -> bool) -> Result<Vec<String>> {
    let started = Instant::now();
    loop {
        let now = aec_loopbacks()?;
        if want(&now) {
            return Ok(now);
        }
        ensure!(started.elapsed() < Duration::from_secs(8), "{what}: the echo canceller's loopbacks are {now:?}");
        cx.sleep(Duration::from_millis(100)).await;
    }
}

/// Two more null sinks of the parent's, named to the child; `None` (said so) where there are none.
fn sinks(cx: &TestCx, tags: &[(&str, &str)]) -> Option<Vec<(String, test_audio::NullSink)>> {
    let mut made = Vec::new();
    for (env, tag) in tags {
        match test_audio::NullSink::load(tag) {
            Ok(sink) => made.push((env.to_string(), sink)),
            Err(e) => {
                cx.log(format_args!("SKIP: no null sink ({e:#})"));
                return None;
            }
        }
    }
    Some(made)
}

// ── voice-studio ────────────────────────────────────────────────────────────────────────

/// What the engine logs for `voice-studio`: Studio Mode on after the first mark, off after the
/// second.
const STUDIO_LOG: &[(&str, &[&str])] = &[
    ("selftest-mark: studio on", &["[pipeline] Music / Studio Mode=true"]),
    ("selftest-mark: studio off", &["[pipeline] Music / Studio Mode=false"]),
];

async fn parent_studio(cx: TestCx) -> Result<()> {
    if !test_signals::tools_present() {
        cx.log("SKIP: pw-play or parec is missing (the test's sounds and level reads need them)");
        return Ok(());
    }
    let Some(sinks) = sinks(&cx, &[(MIC_ENV, "-mic"), (EAR_ENV, "-ear")]) else { return Ok(()) };
    let mut extra: Vec<(String, String)> = sinks.iter().map(|(env, s)| (env.clone(), s.name().to_string())).collect();
    extra.push(("DECIBELL_LOG".into(), "info".into()));
    let result = parent_env_log(cx, "voice-studio", ACCOUNT, extra, |lines| {
        in_log_stretches(lines, STUDIO_LOG)?;
        Ok("the engine's log: Music / Studio Mode=true after the switch, =false after it again".into())
    })
    .await;
    drop(sinks);
    result
}

async fn check_studio(cx: TestCx) -> Result<()> {
    let (Ok(mic), Ok(ear)) = (std::env::var(MIC_ENV), std::env::var(EAR_ENV)) else {
        cx.log("SKIP: the test's sinks aren't here (no pactl)");
        return Ok(());
    };
    ready(&cx).await?;
    // A new profile's processing (the owner's defaults): all on, Studio Mode off.
    let s = cx.update(|_, cx| model(cx).settings.read(cx).get().clone())?;
    ensure!(
        (s.aec_enabled, s.noise_suppression_level, s.agc_enabled, s.auto_sensitivity, s.studio_mode) == (true, 1, true, true, false),
        "a new profile's processing isn't the defaults: echo cancellation {}, noise suppression {}, gain control {}, auto sensitivity {}, Studio Mode {}",
        s.aec_enabled,
        s.noise_suppression_level,
        s.agc_enabled,
        s.auto_sensitivity,
        s.studio_mode
    );
    // Our microphone: the left / right sink's monitor (the output stays the test sink).
    {
        let mic = mic.clone();
        cx.update(move |_, cx| actions::voice::set_input_device(Some(format!("{mic}.monitor")), cx))?;
    }
    join_on_own_mic(&cx, LOUNGE).await?;
    let peer = Peer::start(&steps(&[
        "audio-devices", &ear, "voice-join", "Lounge", "wait", "mls", "ready", "undeafen", "print", "joined", "wait-file", "@cue:quit",
        "voice-leave", "logout",
    ]))?;
    peer.wait_line(&cx, "MARK joined", Duration::from_secs(60)).await?;
    let peer_uid = account_uid(PEER)?;
    wait_for(&cx, Duration::from_secs(10), "perf4 in Lounge", move |cx| in_channel(cx, LOUNGE, peer_uid)).await?;
    // We talk (perf4 is muted: nothing comes back).
    unmuted_not_deafened(&cx).await?;
    let loops = wait_loopbacks(&cx, "echo cancellation on (the default)", |l| !l.is_empty()).await?;
    cx.log(format_args!("echo cancellation's system loopback records {loops:?} (the test's sinks)"));
    let wav = lr_tones(120.)?;
    let _tones = Player::start(&wav, &mic, "studio-lr")?;
    cx.sleep(Duration::from_millis(1500)).await;
    let before = ears(&listen(&cx, &ear, 1.5).await?);
    cx.log(format_args!(
        "Studio Mode off (speech processing and automatic sensitivity on): perf4 hears {} (a steady tone isn't speech)",
        ears_text(before)
    ));

    // On, from its switch in Settings → Audio (the meter follows the tones: the window draws on).
    open_audio_tab_live(&cx).await?;
    // First, the keyboard reaches a processing switch while Studio Mode is off (what makes the
    // inert case below mean something): Space on the focused gain-control switch flips it, and
    // again back.
    let agc = |cx: &mut App| model(cx).settings.read(cx).get().agc_enabled;
    let agc0 = cx.update(|_, cx| agc(cx))?;
    let presses = tab_to_control(&cx, "audio-agc").await?;
    cx.press("space")?;
    wait_for(&cx, Duration::from_secs(3), "Space on the focused gain-control switch to flip it", move |cx| agc(cx) != agc0).await?;
    cx.sleep(Duration::from_millis(300)).await;
    draw_pending(&cx)?;
    cx.press("space")?;
    wait_for(&cx, Duration::from_secs(3), "Space again to flip it back", move |cx| agc(cx) == agc0).await?;
    cx.log(format_args!("Studio Mode off: {presses} Tab presses reach the gain-control switch, Space flips it and flips it back"));
    let switch = scroll_into_view_live(&cx, "audio-studio-mode").await?;
    log::warn!("selftest-mark: studio on");
    let clicked = Instant::now();
    cx.click(switch.center())?;
    park_pointer(&cx)?;
    let active = |cx: &mut App| model(cx).live.voice.session.read(cx).studio_active;
    wait_for(&cx, Duration::from_secs(3), "the engine running Studio Mode", active).await?;
    cx.log(format_args!("the switch clicked: the engine runs Studio Mode {} ms later", clicked.elapsed().as_millis()));
    ensure!(cx.update(|_, cx| model(cx).settings.read(cx).get().studio_mode)?, "Studio Mode isn't saved on");
    // The processing is bypassed: echo cancellation's loopback goes (Studio Mode tears it down).
    wait_loopbacks(&cx, "in Studio Mode", |l| l.is_empty()).await?;
    cx.log("echo cancellation's loopback closed: the speech processing is out of the path");
    // The controls drawn dimmed; the dimmed auto-sensitivity switch reads off and a click on it
    // changes nothing (C-25: it flipped the hidden setting).
    cx.sleep(Duration::from_millis(400)).await;
    draw_pending(&cx)?;
    ensure!(probes::text_of("audio-processing-drawn").as_deref() == Some("dimmed"), "the processing controls aren't drawn dimmed in Studio Mode");
    ensure!(probes::text_of("audio-auto-sensitivity-drawn").as_deref() == Some("off"), "the auto-sensitivity switch doesn't read off in Studio Mode");
    let auto = cx.update(|_, cx| model(cx).settings.read(cx).get().auto_sensitivity)?;
    let switch = scroll_into_view_live(&cx, "audio-auto-sensitivity").await?;
    cx.click(switch.center())?;
    park_pointer(&cx)?;
    cx.sleep(Duration::from_millis(400)).await;
    cx.click(switch.center())?;
    park_pointer(&cx)?;
    cx.sleep(Duration::from_millis(700)).await;
    let after = cx.update(|_, cx| model(cx).settings.read(cx).get().auto_sensitivity)?;
    ensure!(after == auto, "a click on the dimmed auto-sensitivity switch changed the saved value ({auto} → {after})");
    ensure!(probes::text_of("audio-auto-sensitivity-drawn").as_deref() == Some("off"), "the auto-sensitivity switch moved");
    cx.log(format_args!("drawn dimmed; the auto-sensitivity switch reads off and two clicks on it left the saved value at {auto}"));
    // The three dimmed processing controls take no clicks either (C-25's second half, D-18, a3):
    // compared after each click, on segments other than the saved level.
    let start = cx.update(|_, cx| processing(cx))?;
    let other_levels: Vec<u8> = (0..=2u8).filter(|l| *l != start.1).collect();
    let mut controls = vec!["audio-aec".to_string()];
    controls.extend(other_levels.iter().map(|l| format!("audio-ns:{l}")));
    controls.push("audio-agc".into());
    for probe in &controls {
        let control = scroll_into_view_live(&cx, probe).await?;
        cx.click(control.center())?;
        park_pointer(&cx)?;
        cx.sleep(Duration::from_millis(300)).await;
        let now = cx.update(|_, cx| processing(cx))?;
        ensure!(now == start, "a click on the dimmed {probe} changed the saved (aec, ns, agc) {start:?} → {now:?}");
    }
    // And the keyboard: Space and Enter on each of them focused (a3).
    for key in ["audio-aec".to_string(), format!("audio-ns:{}", other_levels[0]), "audio-agc".to_string()] {
        let presses = tab_to_control(&cx, &key).await?;
        for press in ["space", "enter"] {
            cx.press(press)?;
            cx.sleep(Duration::from_millis(300)).await;
            draw_pending(&cx)?;
            let now = cx.update(|_, cx| processing(cx))?;
            ensure!(now == start, "{press} on the focused, dimmed {key} ({presses} Tab presses) changed the saved (aec, ns, agc) {start:?} → {now:?}");
        }
    }
    cx.log(format_args!(
        "clicks on the dimmed echo-cancellation, noise-suppression ({other_levels:?}) and gain-control controls, and Space and Enter on each focused, left the saved (aec, ns, agc) at {start:?}"
    ));
    close_settings(&cx).await?;
    wait_probe(&cx, "user-panel-studio").await?;
    cx.log("the user panel shows the STUDIO badge");

    // perf4 hears the two channels apart, at the level they were played.
    cx.sleep(Duration::from_millis(1000)).await;
    let mut studio = ears(&listen(&cx, &ear, 1.5).await?);
    if !apart(studio, 20.) {
        // A frame of the switch's fade may still be in the first read.
        cx.sleep(Duration::from_millis(500)).await;
        studio = ears(&listen(&cx, &ear, 1.5).await?);
    }
    cx.log(format_args!("Studio Mode on: perf4 hears {}", ears_text(studio)));
    ensure!(apart(studio, 20.), "perf4 doesn't hear the left and right channels apart in Studio Mode: {}", ears_text(studio));
    let played = test_signals::db(AMPLITUDE);
    ensure!(
        (studio[0][0] - played).abs() <= 3. && (studio[1][1] - played).abs() <= 3.,
        "perf4 hears the tones at {:.1} / {:.1} dB, played at {played:.1} (something in the path changes the level)",
        studio[0][0],
        studio[1][1]
    );

    // Off again (the store's way: the switch is the same call): mono, the loopback and the
    // badge back.
    log::warn!("selftest-mark: studio off");
    cx.update(|_, cx| actions::voice::set_studio_mode(false, cx))?;
    wait_for(&cx, Duration::from_secs(3), "the engine leaving Studio Mode", move |cx| !active(cx)).await?;
    wait_loopbacks(&cx, "Studio Mode off", |l| !l.is_empty()).await?;
    // The badge is no longer drawn (a probe keeps its last bounds: forgotten, then a frame).
    probes::forget("user-panel-studio");
    draw_pending(&cx)?;
    cx.sleep(Duration::from_millis(500)).await;
    draw_pending(&cx)?;
    ensure!(probes::bounds("user-panel-studio").is_none(), "the STUDIO badge is still drawn with Studio Mode off");
    cx.sleep(Duration::from_millis(1000)).await;
    let off = ears(&listen(&cx, &ear, 1.5).await?);
    cx.log(format_args!("Studio Mode off again: echo cancellation's loopback back; perf4 hears {}", ears_text(off)));
    ensure!(!apart(off, 20.), "perf4 still hears the channels apart with Studio Mode off: {}", ears_text(off));
    cx.update(|_, cx| {
        actions::voice::set_mute(true, cx);
        actions::voice::set_deafen(true, cx);
    })?;
    peer.cue("quit")?;
    leave(&cx).await?;
    Ok(())
}

/// The saved (echo cancellation, noise suppression level, gain control).
fn processing(cx: &mut App) -> (bool, u8, bool) {
    let s = model(cx).settings.read(cx).get();
    (s.aec_enabled, s.noise_suppression_level, s.agc_enabled)
}

/// Tab until the settings control `key` holds the keyboard focus (its `<key>:focus` probe; at most
/// 150 presses), then drawn focused (its keyboard click is registered when it paints focused).
async fn tab_to_control(cx: &TestCx, key: &str) -> Result<u32> {
    let focus = format!("{key}:focus");
    probes::forget_text(&focus);
    for presses in 1..=150 {
        cx.press("tab")?;
        cx.sleep(Duration::from_millis(25)).await;
        draw_pending(cx)?;
        if probes::text_of(&focus).as_deref() == Some("yes") {
            cx.sleep(Duration::from_millis(150)).await;
            draw_pending(cx)?;
            return Ok(presses);
        }
    }
    bail!("150 Tab presses never reached {key}")
}

// ── voice-stream-stereo ─────────────────────────────────────────────────────────────────

async fn parent_stream_stereo(cx: TestCx) -> Result<()> {
    if !test_signals::tools_present() {
        cx.log("SKIP: pw-play or parec is missing (the level reads need them)");
        return Ok(());
    }
    parent(cx, "voice-stream-stereo").await
}

async fn check_stream_stereo(cx: TestCx) -> Result<()> {
    let Some(sink) = test_sink() else {
        cx.log("SKIP: no test sink (no pactl)");
        return Ok(());
    };
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    ready(&cx).await?;
    ensure!(!cx.update(|_, cx| model(cx).settings.read(cx).get().stream_stereo)?, "a new profile starts with stereo stream audio on");
    join(&cx, LOUNGE).await?;
    // Muted, not deafened: a viewer as anyone.
    super::tones::muted_not_deafened(&cx).await?;
    let peer_uid = account_uid(PEER)?;
    let path = file.display().to_string();
    let tones = format!("{LEFT_HZ}/{RIGHT_HZ}");
    let peer = Peer::start(&steps(&[
        "voice-join", "Lounge", "wait", "mls", "ready", "stream-file-tone", &path, &tones, "print", "streaming", "wait-file", "@cue:stop",
        "stream-stop", "voice-leave", "logout",
    ]))?;
    peer.wait_line(&cx, "MARK streaming", Duration::from_secs(60)).await?;
    wait_probe(&cx, &format!("stream-tile:{peer_uid}")).await?;
    cx.sleep(Duration::from_millis(1500)).await;
    let watch = async |cx: &TestCx| -> Result<()> {
        cx.update(move |_, cx| actions::voice::watch_stream_too(peer_uid, cx))?;
        wait_for(cx, Duration::from_secs(15), "the first picture", move |cx| {
            crate::video_events::StreamStates::global(cx).read(cx).get(peer_uid).picture.is_some()
        })
        .await?;
        cx.sleep(Duration::from_millis(1200)).await;
        Ok(())
    };
    watch(&cx).await?;

    // Off (the default): one mix in both ears.
    let mono = ears(&listen(&cx, &sink, 1.5).await?);
    cx.log(format_args!("watched, stereo stream audio off: {}", ears_text(mono)));
    ensure!(mixed(mono, 3.), "with stereo stream audio off each ear doesn't get both tones: {}", ears_text(mono));

    // On, from its switch in Settings → Audio (the watched stream draws on).
    open_audio_tab_live(&cx).await?;
    let switch = scroll_into_view_live(&cx, "audio-stereo").await?;
    cx.click(switch.center())?;
    park_pointer(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "stereo stream audio saved on", |cx| model(cx).settings.read(cx).get().stream_stereo).await?;
    cx.sleep(Duration::from_millis(800)).await;
    let stereo = ears(&listen(&cx, &sink, 1.5).await?);
    cx.log(format_args!("the switch clicked on: {}", ears_text(stereo)));
    let swapped = [[stereo[1][0], stereo[1][1]], [stereo[0][0], stereo[0][1]]];
    ensure!(
        !apart(swapped, 20.),
        "with stereo stream audio switched on mid-stream, left and right are swapped: {} (audit 2, C-44)",
        ears_text(stereo)
    );
    ensure!(apart(stereo, 20.), "with stereo stream audio on the ears don't get their own channels: {}", ears_text(stereo));
    // Off again.
    cx.sleep(Duration::from_millis(700)).await;
    let switch = scroll_into_view_live(&cx, "audio-stereo").await?;
    cx.click(switch.center())?;
    park_pointer(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "stereo stream audio saved off", |cx| !model(cx).settings.read(cx).get().stream_stereo).await?;
    cx.sleep(Duration::from_millis(800)).await;
    let back = ears(&listen(&cx, &sink, 1.5).await?);
    cx.log(format_args!("clicked off again: {}", ears_text(back)));
    ensure!(mixed(back, 3.), "switched off, the ears don't get one mix again: {}", ears_text(back));
    close_settings(&cx).await?;

    // On and off again, four times more (audit 2, C-44: every switch on lands the pairs where
    // they belong, whatever the ring held).
    for round in 1..=4 {
        cx.update(|_, cx| actions::voice::set_stream_stereo(true, cx))?;
        cx.sleep(Duration::from_millis(800)).await;
        let on = ears(&listen(&cx, &sink, 1.2).await?);
        cx.update(|_, cx| actions::voice::set_stream_stereo(false, cx))?;
        cx.sleep(Duration::from_millis(800)).await;
        let off = ears(&listen(&cx, &sink, 1.2).await?);
        cx.log(format_args!("switched on again ({round}): {}; off: {}", ears_text(on), ears_text(off)));
        ensure!(apart(on, 20.), "switched on mid-stream ({round}), the ears don't get their own channels: {}", ears_text(on));
        ensure!(mixed(off, 3.), "switched off mid-stream ({round}), the ears don't get one mix: {}", ears_text(off));
    }

    // The setting saved on, then a new session: stereo from its start (audit 2, C-43: the saved
    // value didn't reach a new engine, which played mono until the switch was clicked again).
    cx.update(|_, cx| actions::voice::set_stream_stereo(true, cx))?;
    leave(&cx).await?;
    join(&cx, LOUNGE).await?;
    watch(&cx).await?;
    let fresh = ears(&listen(&cx, &sink, 1.5).await?);
    cx.log(format_args!("saved on before the session started: {}", ears_text(fresh)));
    ensure!(apart(fresh, 20.), "saved on, a new session doesn't play the stream in stereo: {} (C-43)", ears_text(fresh));
    cx.update(|_, cx| actions::voice::set_stream_stereo(false, cx))?;
    peer.cue("stop")?;
    let _ = peer.wait_line(&cx, "STREAM-STOPPED", Duration::from_secs(15)).await;
    leave(&cx).await?;
    Ok(())
}
