//! Automatic input sensitivity and echo cancellation's reference seen working in a session (audit
//! 2, C-12's and C-3's client halves): this app as `perf3`, alone in Lounge, a new profile's
//! processing (echo cancellation, Standard noise suppression, gain control, automatic sensitivity:
//! all on). Every sound is the test's, on null sinks the parent made.
//!
//! - `voice-auto-sensitivity`: our microphone is the monitor of a sink the check plays into. Typing
//!   (−24 dBFS peaks, what the core's tests keep out) never opens the gate: we never show as
//!   speaking and Settings → Audio's badge stays "Auto"; synthetic speech opens it in each
//!   talkspurt (speaking, the badge "Active"). The same through the microphone test (Test mic,
//!   outside voice: its gate drives the badge).
//! - `voice-echo-reference`: a new profile reads back echo cancellation on; in Lounge its reference
//!   is the system loopback of the voice output (the engine's log, and the loopback's capture
//!   stream on the test sink's monitor); a sound in our own output is taken out of our input (the
//!   meter), and comes through with echo cancellation off, measured unmuted (muted, the engine
//!   doesn't process the microphone at all) with the echo reaching the microphone as in a room:
//!   through the test's loopback module, attenuated and 60 ms after the output (audit 2, C-46:
//!   the microphone was the output's own monitor, the echo there as early as the reference or
//!   before it, and the canceller can't take out what its reference hasn't shown it yet:
//!   `voice-echo-room` measures it); the voice output moved to a second sink
//!   of the test's starts the cascaded stage on the stand-in OS default (the log, two loopbacks,
//!   both on the test's sinks: the guard checks every stream).

use decibell_harness::test_signals::{self, Player};
use decibell_model::live::Sound;

use super::*;
use super::studio_flows::wait_loopbacks;

const MIC_ENV: &str = "DECIBELL_TEST_MIC_SINK";
const OUT_ENV: &str = "DECIBELL_TEST_OUT_SINK";
const VOICE2_ENV: &str = "DECIBELL_TEST_VOICE2_SINK";
const ROOM_ENV: &str = "DECIBELL_TEST_ROOM_SINK";

const SENSITIVITY_ABOUT: &str = "automatic sensitivity (C-12): in Lounge with a new profile's processing, typing at −24 dBFS peaks into our microphone (a test sink) never opens the gate (not speaking, the Audio tab's badge stays Auto); synthetic speech opens it in each talkspurt (speaking, Active); the same through Test mic outside voice";
const ECHO_ABOUT: &str = "echo cancellation's reference (C-3): a new profile has it on; in Lounge it runs on the system loopback of the voice output (log, the loopback's stream on the test sink's monitor); a sound in our output, its echo reaching our microphone 60 ms later as in a room (C-46), is taken out of our input (unmuted) and comes through with it off; the voice output on a second test sink starts the cascaded stage on the stand-in OS default (log, both loopbacks on the test's sinks)";

pub(super) fn tests() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-auto-sensitivity", about: SENSITIVITY_ABOUT, run: |cx| Box::pin(parent_sensitivity(cx)) },
        SelfTest { name: "voice-echo-reference", about: ECHO_ABOUT, run: |cx| Box::pin(parent_echo(cx)) },
    ]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-auto-sensitivity", about: "(in the app) automatic sensitivity", run: |cx| Box::pin(check_sensitivity(cx)) },
        SelfTest { name: "voice-echo-reference", about: "(in the app) echo cancellation's reference", run: |cx| Box::pin(check_echo(cx)) },
    ]
}

/// Null sinks of the parent's named to the child, then the child's run.
async fn parent_with_sinks(
    cx: TestCx,
    name: &'static str,
    sinks: &[(&str, &str)],
    log: bool,
    check: impl FnOnce(&[String]) -> Result<String>,
) -> Result<()> {
    if !test_signals::tools_present() {
        cx.log("SKIP: pw-play or parec is missing (the test's sounds need them)");
        return Ok(());
    }
    let mut made = Vec::new();
    for (env, tag) in sinks {
        match test_audio::NullSink::load(tag) {
            Ok(sink) => made.push((env.to_string(), sink)),
            Err(e) => {
                cx.log(format_args!("SKIP: no null sink ({e:#})"));
                return Ok(());
            }
        }
    }
    let mut extra: Vec<(String, String)> = made.iter().map(|(env, s)| (env.clone(), s.name().to_string())).collect();
    if log {
        extra.push(("DECIBELL_LOG".into(), "info".into()));
    }
    let result = parent_env_log(cx, name, ACCOUNT, extra, check).await;
    drop(made);
    result
}

fn defaults_kept(cx: &TestCx) -> Result<()> {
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
    Ok(())
}

// ── voice-auto-sensitivity ──────────────────────────────────────────────────────────────

async fn parent_sensitivity(cx: TestCx) -> Result<()> {
    parent_with_sinks(cx, "voice-auto-sensitivity", &[(MIC_ENV, "-mic"), (OUT_ENV, "-out")], false, |_| Ok(String::new())).await
}

/// What a sound did to the gate while it played: how many times we went from silent to speaking,
/// and whether the Audio tab's badge ever read Active.
async fn gate_while(cx: &TestCx, wav: &std::path::Path, sink: &str, seconds: f32, gate: impl Fn(&mut App) -> bool) -> Result<(u32, bool)> {
    let _player = Player::start(wav, sink, "sensitivity")?;
    let (mut opened, mut was, mut active) = (0u32, false, false);
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs_f32(seconds) {
        let open = cx.update(|_, cx| gate(cx))?;
        if open && !was {
            opened += 1;
        }
        was = open;
        active |= probes::text_of("audio-sensitivity-badge").as_deref() == Some("Active");
        cx.sleep(Duration::from_millis(20)).await;
    }
    Ok((opened, active))
}

fn material(name: &str, samples: &[f32]) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("decibell-sensitivity-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let wav = dir.join(name);
    test_signals::write_wav(&wav, 1, samples)?;
    Ok(wav)
}

/// Five seconds of typing at −24 dBFS peaks, and of speech (three 1.5 s talkspurts, 0.5 s apart),
/// each after a second of silence.
fn typing_and_speech() -> Result<(PathBuf, PathBuf)> {
    let fs = test_signals::RATE as usize;
    let mut typing = vec![0f32; fs];
    typing.extend(test_signals::keyboard(5 * fs, 0.06));
    let mut talk = vec![0f32; fs];
    talk.extend(test_signals::speech(6 * fs, 4, -24., &|t| t % 2.0 > 1.5));
    Ok((material("typing.wav", &typing)?, material("speech.wav", &talk)?))
}

async fn check_sensitivity(cx: TestCx) -> Result<()> {
    let (Some(sink), Ok(mic), Ok(out)) = (test_sink(), std::env::var(MIC_ENV), std::env::var(OUT_ENV)) else {
        cx.log("SKIP: the test's sinks aren't here (no pactl)");
        return Ok(());
    };
    ready(&cx).await?;
    defaults_kept(&cx)?;
    {
        let mic = mic.clone();
        cx.update(move |_, cx| actions::voice::set_input_device(Some(format!("{mic}.monitor")), cx))?;
    }
    super::studio_flows::join_on_own_mic(&cx, LOUNGE).await?;
    super::studio_flows::unmuted_not_deafened(&cx).await?;
    open_audio_tab(&cx).await?;
    scroll_into_view(&cx, "audio-threshold-bar").await?;
    ensure!(probes::text_of("audio-sensitivity-badge").as_deref() == Some("Auto"), "the badge reads {:?}, not Auto", probes::text_of("audio-sensitivity-badge"));
    let (typing, talk) = typing_and_speech()?;
    let me = me(&cx)?;
    let speaking = move |cx: &mut App| model(cx).live.voice.speaking.read(cx).is_speaking(me);
    // Typing first, from a settled gate.
    cx.sleep(Duration::from_millis(1500)).await;
    let (opened, active) = gate_while(&cx, &typing, &mic, 6.5, speaking).await?;
    cx.log(format_args!("in Lounge, typing at −24 dBFS peaks for 5 s: the gate opened {opened} time(s), the badge {}", if active { "read Active" } else { "stayed Auto" }));
    ensure!(opened == 0 && !active, "typing opened the automatic gate in a session ({opened} times; badge Active: {active})");
    let (opened, active) = gate_while(&cx, &talk, &mic, 7.5, speaking).await?;
    cx.log(format_args!("speech, three talkspurts: the gate opened {opened} time(s), the badge {}", if active { "read Active" } else { "stayed Auto" }));
    ensure!(opened >= 2 && active, "speech didn't open the automatic gate in a session ({opened} times; badge Active: {active})");
    close_settings(&cx).await?;
    cx.update(|_, cx| {
        actions::voice::set_mute(true, cx);
        actions::voice::set_deafen(true, cx);
    })?;
    leave(&cx).await?;

    // The microphone test (a test's input is the test sink's monitor). The test sink also stands
    // in for the OS default output, which echo cancellation's second stage takes as its reference:
    // the material would be cancelled as our own sound, so echo cancellation is off here (noise
    // suppression, whose detector the gate reads, and gain control stay on).
    {
        let input = format!("{sink}.monitor");
        cx.update(move |_, cx| {
            actions::voice::set_output_device(Some(out), cx);
            actions::voice::set_input_device(Some(input), cx);
            actions::voice::set_aec_enabled(false, cx);
        })?;
    }
    open_audio_tab(&cx).await?;
    let button = scroll_into_view(&cx, "audio-test-mic").await?;
    cx.click(button.center())?;
    park_pointer(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "the mic test", |_| audio::mic_test_running()).await?;
    cx.sleep(Duration::from_millis(1500)).await;
    ensure!(probes::text_of("audio-sensitivity-badge").as_deref() == Some("Auto"), "the mic test's badge reads {:?}", probes::text_of("audio-sensitivity-badge"));
    let badge = |_: &mut App| probes::text_of("audio-sensitivity-badge").as_deref() == Some("Active");
    let (opened, _) = gate_while(&cx, &typing, &sink, 6.5, badge).await?;
    cx.log(format_args!("the mic test, typing: the badge read Active {opened} time(s)"));
    ensure!(opened == 0, "typing opened the mic test's automatic gate ({opened} times)");
    let (opened, _) = gate_while(&cx, &talk, &sink, 7.5, badge).await?;
    cx.log(format_args!("the mic test, speech: the badge read Active {opened} time(s)"));
    ensure!(opened >= 2, "speech didn't open the mic test's automatic gate ({opened} times)");
    let button = scroll_into_view(&cx, "audio-test-mic").await?;
    cx.click(button.center())?;
    park_pointer(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "the mic test to stop", |_| !audio::mic_test_running()).await?;
    close_settings(&cx).await?;
    Ok(())
}

// ── voice-echo-reference ────────────────────────────────────────────────────────────────

/// What the engine logs for `voice-echo-reference`: the system loopback after the first mark, the
/// cascaded stage after the second.
const ECHO_LOG: &[(&str, &[&str])] = &[
    ("selftest-mark: echo primary", &["[pipeline] AEC3 switched to system-wide speaker loopback"]),
    ("selftest-mark: echo cascaded", &["[pipeline] Cascaded secondary AEC3 active"]),
];

async fn parent_echo(cx: TestCx) -> Result<()> {
    parent_with_sinks(cx, "voice-echo-reference", &[(VOICE2_ENV, "-voice2"), (ROOM_ENV, "-room")], true, |lines| {
        in_log_stretches(lines, ECHO_LOG)?;
        Ok("the engine's log: the system-wide loopback as the reference in the session, the cascaded stage once the voice output was elsewhere".into())
    })
    .await
}

/// The loudest the session's input meter read while `sound` played (1.5 s).
async fn peak_while(cx: &TestCx, sound: Sound) -> Result<f32> {
    cx.update(move |_, cx| model(cx).live.cues.update(cx, |c, cx| c.play(sound, cx)))?;
    let mut peak = -96f32;
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(1500) {
        peak = peak.max(cx.update(|_, cx| model(cx).live.voice.input_level.read(cx).db)?);
        cx.sleep(Duration::from_millis(20)).await;
    }
    Ok(peak)
}

async fn check_echo(cx: TestCx) -> Result<()> {
    let (Some(sink), Ok(voice2), Ok(room)) = (test_sink(), std::env::var(VOICE2_ENV), std::env::var(ROOM_ENV)) else {
        cx.log("SKIP: the test's sinks aren't here (no pactl)");
        return Ok(());
    };
    ready(&cx).await?;
    defaults_kept(&cx)?;
    cx.log("a new profile reads back echo cancellation on (with Standard suppression and gain control)");
    let monitor = format!("{sink}.monitor");
    log::warn!("selftest-mark: echo primary");
    join(&cx, LOUNGE).await?;
    // Our input is the monitor of our own output (`ready`): what the session plays is its echo.
    let loops = {
        let monitor = monitor.clone();
        wait_loopbacks(&cx, "the system loopback in the session", move |l| l == [monitor.clone()]).await?
    };
    cx.log(format_args!("in Lounge the echo canceller's reference records {loops:?}: the voice output (the test sink stands in for the OS default)"));
    // The room: our output's echo reaches our microphone 60 ms later, attenuated (the test's
    // loopback module), and we are unmuted (muted, the microphone isn't processed).
    let echo = super::echo_room_flows::Loopback::load(&monitor, &room, 60)?;
    {
        let mic = format!("{room}.monitor");
        cx.update(move |_, cx| actions::voice::set_input_device(Some(mic), cx))?;
    }
    super::studio_flows::unmuted_not_deafened(&cx).await?;
    open_audio_tab(&cx).await?;
    cx.sleep(Duration::from_millis(1500)).await;
    // With it on, then off. The canceller finds the echo's delay and converges over the first
    // plays (a short sound every 1.5 s gives it little to go on: continuous speech does it in
    // seconds); the last four are measured.
    let mut with: Vec<f32> = Vec::new();
    for _ in 0..12 {
        with.push(peak_while(&cx, Sound::UserJoin).await?);
    }
    let mut last = with[8..].to_vec();
    last.sort_by(|a, b| a.partial_cmp(b).unwrap());
    // The median of the last four (it degrades now and then after converging: C-46).
    let on = (last[1] + last[2]) / 2.;
    cx.update(|_, cx| actions::voice::set_aec_enabled(false, cx))?;
    cx.sleep(Duration::from_millis(1200)).await;
    let mut without = Vec::new();
    for _ in 0..2 {
        without.push(peak_while(&cx, Sound::UserJoin).await?);
    }
    let off = without.iter().copied().fold(f32::MAX, f32::min);
    cx.log(format_args!(
        "user_join in our output, its echo 60 ms later in our input: the meter {with:.1?} dB with echo cancellation, {without:.1?} dB without"
    ));
    // The last four plays taken out by 15 dB or more at their median (reported at the end, after
    // the reference's other checks).
    let removal = (off - on >= 15.).then_some(()).with_context(|| {
        format!("echo cancellation didn't take our own sound out of the input ({on:.1} dB on, the median of the last four, {off:.1} dB off; C-46)")
    });
    cx.update(|_, cx| {
        actions::voice::set_aec_enabled(true, cx);
        actions::voice::set_mute(true, cx);
    })?;
    close_settings(&cx).await?;
    cx.update(|_, cx| actions::voice::set_deafen(true, cx))?;
    {
        let monitor = monitor.clone();
        cx.update(move |_, cx| actions::voice::set_input_device(Some(monitor), cx))?;
    }
    drop(echo);
    wait_loopbacks_some(&cx).await?;

    // The voice output elsewhere than the (stand-in) OS default: the cascaded second stage.
    log::warn!("selftest-mark: echo cascaded");
    {
        let voice2 = voice2.clone();
        cx.update(move |_, cx| actions::voice::set_output_device(Some(voice2), cx))?;
    }
    let v2 = format!("{voice2}.monitor");
    let loops = {
        let (monitor, v2) = (monitor.clone(), v2.clone());
        wait_loopbacks(&cx, "both loopbacks", move |l| {
            let mut l = l.to_vec();
            l.sort();
            let mut want = vec![monitor.clone(), v2.clone()];
            want.sort();
            l == want
        })
        .await?
    };
    cx.log(format_args!("the voice output on {voice2}: two loopbacks, {loops:?} (the voice output's and the OS default's)"));
    cx.sleep(Duration::from_millis(800)).await;
    leave(&cx).await?;
    removal
}

async fn wait_loopbacks_some(cx: &TestCx) -> Result<()> {
    wait_loopbacks(cx, "echo cancellation back on", |l| !l.is_empty()).await.map(|_| ())
}
