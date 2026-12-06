//! Settings → Audio's controls seen working (audit 2, D-19 part A, D-20, C-12's mic-test badge):
//! `perf1`, out of voice, the microphone test on the parent's null sink (its monitor is the test's
//! input here) and "Hear myself" playing on a second sink of the parent's; levels read from that
//! sink's monitor by `parec`, never heard. The parent watches every stream of the app (the voice
//! tests' guard): each must sit on a sink of this test's.
//!
//! - Input Volume and Output Volume (0–200 %): Hear myself plays a −20 dBFS tone at about its
//!   level; Input Volume at 200 % doubles it on the meter and in the loopback; Output Volume at 50 %
//!   halves the loopback only; their Reset links put 100 % back, Input Volume's reached by Tab and
//!   pressed with Enter (D-20), the ducking amount's with Space.
//! - The Enhanced segment: saved as level 2 and the test's chain runs DeepFilterNet3 (the core's log,
//!   read by the parent).
//! - The Auto badge at rest; the automatic-sensitivity description and the bar's caption follow
//!   Noise Suppression (Off: it only follows loudness; Standard: speech detection); Stereo stream audio's
//!   switch saves both ways (what it does to a stream: `voice-stream-stereo`).

use decibell_harness::test_signals::{self, Player};

use super::*;
use crate::tabs::audio::{AUTO_SENSITIVITY_DESC_DEFAULT, AUTO_SENSITIVITY_DESC_NS_OFF, SENSITIVITY_CAPTION_DEFAULT, SENSITIVITY_CAPTION_NS_OFF};

const OUT_ENV: &str = "DECIBELL_TEST_OUT_SINK";
const NAME: &str = "settings-audio-controls";
const TONE_HZ: f32 = 1_000.;
/// The tone as played (−20 dBFS).
const AMPLITUDE: f32 = 0.1;

pub fn selftests() -> Vec<SelfTest> {
    vec![SelfTest {
        name: NAME,
        about: "Settings → Audio out of voice, on null sinks: Hear myself plays the mic test's input on the output device; Input Volume 200 % doubles the meter and the loopback, Output Volume 50 % halves the loopback; Reset puts 100 % back (Tab + Enter, Space for the ducking amount's); Enhanced runs DeepFilterNet3 (the log); the Auto badge, and the automatic-sensitivity description and the bar's caption following Noise Suppression; Stereo stream audio's switch saved both ways",
        run: |cx| Box::pin(parent(cx)),
    }]
}

pub fn checks() -> Vec<SelfTest> {
    vec![SelfTest { name: NAME, about: "(in the app) Settings → Audio's controls", run: |cx| Box::pin(check(cx)) }]
}

async fn parent(cx: TestCx) -> Result<()> {
    let stack = skip_without_stack!(cx);
    if !test_signals::tools_present() {
        cx.log("SKIP: pw-play or parec is missing (the test's sounds and level reads need them)");
        return Ok(());
    }
    let (sink, out) = match (test_audio::NullSink::load(""), test_audio::NullSink::load("-out")) {
        (Ok(sink), Ok(out)) => (sink, out),
        (Err(e), _) | (_, Err(e)) => {
            cx.log(format_args!("SKIP: no null sink ({e:#})"));
            return Ok(());
        }
    };
    let profile = Profile::new(NAME)?;
    let env = vec![(CUE_SINK_ENV, sink.name().to_string()), (OUT_ENV, out.name().to_string()), ("DECIBELL_LOG", "info".to_string())];
    let running = spawn(NAME, Some("perf1"), &stack, &profile.0, &env, &[])?;
    let ours = format!("decibell-selftest-{}", std::process::id());
    let guard = test_audio::StreamGuard::start(running.child.id(), move |s| s.device.starts_with(&ours));
    let lines = running.lines.clone();
    let result = wait_end_or_skip(&cx, running).await;
    let report = guard.finish();
    sink.unload()?;
    out.unload()?;
    result?;
    if let Some(e) = report.error {
        bail!("the audio guard couldn't look at the streams: {e}");
    }
    for v in &report.violations {
        cx.log(format_args!("audio guard: pid {} ({}) {} {}, not a device of this test", v.pid, v.node, if v.capture { "recorded" } else { "played on" }, v.device));
    }
    ensure!(report.violations.is_empty(), "{} audio stream(s) of the app sat on a device that isn't this test's", report.violations.len());
    cx.log(format_args!("audio guard: {} looks, {} stream(s) of the app, all on this test's sinks", report.looks, report.streams.len()));
    let lines = lines.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mark = lines.iter().position(|l| l.contains("selftest-mark: enhanced")).context("the child's log has no Enhanced mark")?;
    let want = "[pipeline] Enhanced noise suppression enabled (DeepFilterNet3)";
    ensure!(lines[mark..].iter().any(|l| l.contains(want)), "the child's log has no {want:?} after the Enhanced segment was clicked");
    cx.log(format_args!("the core's log after the Enhanced click: {want:?}"));
    Ok(())
}

/// What the test's loopback plays on `out` (the tone's level, dBFS), off the UI thread.
async fn loopback_db(cx: &TestCx, out: &str) -> Result<f32> {
    let out = out.to_string();
    let rec = cx.app().background_executor().spawn(async move { test_signals::record(&out, Duration::from_millis(1200)) }).await?;
    Ok(test_signals::db(test_signals::tone_power(&rec.left, TONE_HZ)))
}

/// The meter's reading, averaged over 600 ms (it is smoothed per report).
async fn meter_db(cx: &TestCx) -> Result<f32> {
    let tab = audio_tab(cx)?;
    let mut sum = 0f32;
    for _ in 0..20 {
        sum += cx.update(|_, cx| tab.read(cx).level())?;
        cx.sleep(Duration::from_millis(30)).await;
    }
    Ok(sum / 20.)
}

/// A click on a slider at `fraction` of its range (its probe is the track's row: the thumb's
/// centre runs from 7 px in from each end).
async fn slider_to(cx: &TestCx, key: &str, fraction: f32) -> Result<()> {
    let b = scroll_into_view(cx, key).await?;
    let x = b.left() + px(7.) + (b.size.width - px(14.)) * fraction;
    cx.click(point(x, b.center().y))?;
    park(cx)?;
    Ok(())
}

/// Tab until the link `key` holds the keyboard focus (its probe says so), then `press` it.
async fn tab_and_press(cx: &TestCx, key: &str, press: &'static str) -> Result<u32> {
    let focus = format!("{key}:focus");
    for presses in 1..=120 {
        cx.press("tab")?;
        cx.sleep(Duration::from_millis(25)).await;
        draw_pending(cx)?;
        if probes::text_of(&focus).as_deref() == Some("yes") {
            settle_drawn(cx).await?;
            cx.press(press)?;
            return Ok(presses);
        }
    }
    bail!("120 Tab presses never reached {key}")
}

async fn check(cx: TestCx) -> Result<()> {
    let (sink, out) = (env(CUE_SINK_ENV)?, env(OUT_ENV)?);
    signed_in(&cx).await?;
    let s = |cx: &App| model(cx).settings.read(cx).get().clone();
    // The microphone test meters the sink's monitor; its loopback plays on the second sink.
    {
        let (out, input) = (out.clone(), format!("{sink}.monitor"));
        cx.update(move |_, cx| {
            actions::voice::set_output_device(Some(out), cx);
            actions::voice::set_input_device(Some(input), cx);
        })?;
    }
    open_on(&cx, TabId::Audio).await?;
    scroll_into_view(&cx, "audio-threshold-bar").await?;
    ensure!(probes::text_of("audio-sensitivity-badge").as_deref() == Some("Auto"), "a new profile's sensitivity badge reads {:?}", probes::text_of("audio-sensitivity-badge"));
    cx.log("a new profile: automatic sensitivity, the badge reads Auto");

    // Auto sensitivity's description follows Noise Suppression (a7): Standard uses speech
    // detection; Off warns that it only follows loudness.
    // So does the caption under the bar (a7): "speech" only where the gate listens for it.
    let texts = || (probes::text_of("audio-auto-sensitivity-text"), probes::text_of("audio-sensitivity-caption"));
    let reads = move |description: &str, caption: &str| {
        let (d, c) = texts();
        d.as_deref() == Some(description) && c.as_deref() == Some(caption)
    };
    ensure!(reads(AUTO_SENSITIVITY_DESC_DEFAULT, SENSITIVITY_CAPTION_DEFAULT), "with Standard noise suppression the description and caption read {:?}", texts());
    click_probe(&cx, "audio-ns:0").await?;
    wait_for(&cx, Duration::from_secs(3), "noise suppression off", move |cx| s(cx).noise_suppression_level == 0).await?;
    draw_pending(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "the description and caption for Noise Suppression Off", move |_| {
        reads(AUTO_SENSITIVITY_DESC_NS_OFF, SENSITIVITY_CAPTION_NS_OFF)
    })
    .await?;
    click_probe(&cx, "audio-ns:1").await?;
    wait_for(&cx, Duration::from_secs(3), "noise suppression Standard", move |cx| s(cx).noise_suppression_level == 1).await?;
    draw_pending(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "the description and caption back for Standard", move |_| {
        reads(AUTO_SENSITIVITY_DESC_DEFAULT, SENSITIVITY_CAPTION_DEFAULT)
    })
    .await?;
    cx.log("the automatic-sensitivity description and the bar's caption follow Noise Suppression (Off: loudness; Standard: speech)");
    // Measured raw: no processing, the gate open.
    cx.update(|_, cx| {
        actions::voice::set_auto_sensitivity(false, cx);
        actions::voice::set_aec_enabled(false, cx);
        actions::voice::set_noise_suppression_level(0, cx);
        actions::voice::set_agc_enabled(false, cx);
        actions::voice::set_voice_threshold(-60., cx);
    })?;
    settle_drawn(&cx).await?;
    let dir = std::env::temp_dir().join(format!("decibell-audio-controls-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let wav = dir.join("tone.wav");
    test_signals::write_wav(&wav, 1, &test_signals::sine(TONE_HZ, AMPLITUDE, 240.))?;
    let _tone = Player::start(&wav, &sink, "audio-controls")?;

    // Hear myself: the test runs and plays its input on the output device.
    let hear = scroll_into_view(&cx, "audio-hear-myself").await?;
    cx.click(hear.center())?;
    park(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "the mic test with Hear myself", |_| decibell_core::api::audio::mic_test_running()).await?;
    cx.sleep(Duration::from_millis(1200)).await;
    let played = test_signals::db(AMPLITUDE);
    let (meter, back) = (meter_db(&cx).await?, loopback_db(&cx, &out).await?);
    cx.log(format_args!("Hear myself: a {played:.1} dBFS tone into the input; the meter {meter:.1} dB, the loopback plays it at {back:.1} dBFS on {out}"));
    ensure!((back - played).abs() <= 3., "Hear myself plays the tone at {back:.1} dBFS, played at {played:.1}");

    // Input Volume at 200 %: the meter and the loopback 6 dB up.
    slider_to(&cx, "audio-input-volume", 1.).await?;
    wait_for(&cx, Duration::from_secs(3), "Input Volume 200 %", move |cx| s(cx).input_volume == 2.).await?;
    draw_pending(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "the Input Volume badge drawn at 200 %", |_| {
        probes::text_of("audio-input-volume-value").as_deref() == Some("200%")
    })
    .await?;
    cx.sleep(Duration::from_millis(1200)).await;
    let (meter2, back2) = (meter_db(&cx).await?, loopback_db(&cx, &out).await?);
    cx.log(format_args!("Input Volume 200 %: the meter {meter2:.1} dB ({:+.1}), the loopback {back2:.1} dBFS ({:+.1})", meter2 - meter, back2 - back));
    ensure!((back2 - back - 6.).abs() <= 1.5 && (meter2 - meter - 6.).abs() <= 2., "Input Volume 200 % moved the loopback {:+.1} dB and the meter {:+.1} dB, not +6", back2 - back, meter2 - meter);
    // Its Reset, from the keyboard: Tab to it, Enter (D-20).
    let presses = tab_and_press(&cx, "audio-input-volume-reset", "enter").await?;
    wait_for(&cx, Duration::from_secs(3), "Input Volume reset to 100 %", move |cx| s(cx).input_volume == 1.).await?;
    cx.log(format_args!("Input Volume's Reset: reached by Tab after {presses} presses, Enter put 100 % back"));

    // Output Volume at 50 %: the loopback 6 dB down, the meter as it was.
    slider_to(&cx, "audio-output-volume", 0.25).await?;
    wait_for(&cx, Duration::from_secs(3), "Output Volume 50 %", move |cx| s(cx).output_volume == 0.5).await?;
    cx.sleep(Duration::from_millis(1200)).await;
    let (meter3, back3) = (meter_db(&cx).await?, loopback_db(&cx, &out).await?);
    cx.log(format_args!("Output Volume 50 %: the loopback {back3:.1} dBFS ({:+.1}), the meter {meter3:.1} dB ({:+.1})", back3 - back, meter3 - meter));
    ensure!((back3 - back + 6.).abs() <= 1.5, "Output Volume 50 % moved the loopback {:+.1} dB, not −6", back3 - back);
    ensure!((meter3 - meter).abs() <= 2., "Output Volume moved the input meter {:+.1} dB", meter3 - meter);
    click_probe(&cx, "audio-output-volume-reset").await?;
    wait_for(&cx, Duration::from_secs(3), "Output Volume reset to 100 %", move |cx| s(cx).output_volume == 1.).await?;
    cx.log("Output Volume's Reset (a click) put 100 % back");

    // The Enhanced segment: saved, and the running test's chain builds DeepFilterNet3.
    log::warn!("selftest-mark: enhanced");
    click_probe(&cx, "audio-ns:2").await?;
    wait_for(&cx, Duration::from_secs(3), "Enhanced saved", move |cx| s(cx).noise_suppression_level == 2).await?;
    cx.sleep(Duration::from_millis(1500)).await;
    let enhanced = loopback_db(&cx, &out).await?;
    cx.log(format_args!("Enhanced clicked: saved as level 2; the loopback's steady tone now {enhanced:.1} dBFS (was {back:.1}: the suppressor's work)"));

    // Hear myself again: the loopback stops, the test meters on; Stop test ends it. (Back to Off
    // first: Enhanced takes the steady tone out of the meter.)
    click_probe(&cx, "audio-ns:0").await?;
    wait_for(&cx, Duration::from_secs(3), "noise suppression off", move |cx| s(cx).noise_suppression_level == 0).await?;
    let hear = scroll_into_view(&cx, "audio-hear-myself").await?;
    cx.click(hear.center())?;
    park(&cx)?;
    cx.sleep(Duration::from_millis(1200)).await;
    ensure!(decibell_core::api::audio::mic_test_running(), "Hear myself off stopped the test");
    let (meter_off, back_off) = (meter_db(&cx).await?, loopback_db(&cx, &out).await?);
    cx.log(format_args!("Hear myself off: the test meters on ({meter_off:.1} dB), the loopback is silent ({back_off:.1} dBFS)"));
    ensure!(back_off < -60. && meter_off > -40., "Hear myself off: the loopback plays {back_off:.1} dBFS, the meter reads {meter_off:.1} dB");
    let stop = scroll_into_view(&cx, "audio-test-mic").await?;
    cx.click(stop.center())?;
    park(&cx)?;
    wait_for(&cx, Duration::from_secs(3), "the mic test to stop", |_| !decibell_core::api::audio::mic_test_running()).await?;

    // The ducking amount's Reset, from the keyboard with Space.
    click_probe(&cx, "audio-stream-ducking").await?;
    wait_for(&cx, Duration::from_secs(3), "stream ducking on", move |cx| s(cx).stream_ducking_enabled).await?;
    slider_to(&cx, "audio-stream-ducking-amount", 0.8).await?;
    wait_for(&cx, Duration::from_secs(3), "the ducking amount at 80 %", move |cx| s(cx).stream_ducking_amount == 80).await?;
    let presses = tab_and_press(&cx, "audio-stream-ducking-amount-reset", "space").await?;
    wait_for(&cx, Duration::from_secs(3), "the ducking amount reset to 50 %", move |cx| s(cx).stream_ducking_amount == 50).await?;
    cx.log(format_args!("the ducking amount's Reset: reached by Tab after {presses} presses, Space put 50 % back"));
    cx.sleep(Duration::from_millis(700)).await;
    click_probe(&cx, "audio-stream-ducking").await?;
    wait_for(&cx, Duration::from_secs(3), "stream ducking off", move |cx| !s(cx).stream_ducking_enabled).await?;

    // Stereo stream audio: saved on, then off.
    cx.sleep(Duration::from_millis(700)).await;
    click_probe(&cx, "audio-stereo").await?;
    wait_for(&cx, Duration::from_secs(3), "stereo stream audio on", move |cx| s(cx).stream_stereo).await?;
    cx.sleep(Duration::from_millis(700)).await;
    click_probe(&cx, "audio-stereo").await?;
    wait_for(&cx, Duration::from_secs(3), "stereo stream audio off", move |cx| !s(cx).stream_stereo).await?;
    cx.log("Stereo stream audio's switch: saved on, then off");

    cx.keystroke("escape")?;
    cx.sleep(Duration::from_millis(500)).await;
    cx.update(|_, cx| {
        actions::voice::set_output_device(None, cx);
        actions::voice::set_input_device(None, cx);
    })?;
    log_out(&cx).await
}
