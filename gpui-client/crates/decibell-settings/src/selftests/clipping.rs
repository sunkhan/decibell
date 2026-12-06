//! `settings-audio-clipping` (PARITY 7.15, audit 2 C-36): Settings → Audio's Clipping badge as
//! `perf3` sees it, the microphone a null sink of the parent's (the app records its monitor; a tone
//! played into it by `pw-play`, a child of the app, is someone at the mic), the output another. The
//! microphone sink is the one named in `DECIBELL_CUE_SINK`: a self-test's mic test opens only that
//! sink's monitor (`decibell-app/src/audio.rs`); with the output elsewhere the app's own sounds
//! aren't played at all, so nothing but the tone reaches the input:
//!
//! - in the mic test a full-scale tone shows the badge (its tooltip read where the pointer rests on
//!   it: at Input Volume ≤ 100 %, `CLIPPING_TIP_RAW`, advising lowering the mic's level in the
//!   system or moving back; above 100 %, `CLIPPING_TIP_GAIN`, advising lowering Input Volume first),
//!   held 1.5 s after the tone ends; a loud tone below full scale shows none; at Input Volume 50 %
//!   a full-scale tone still clips with `CLIPPING_TIP_RAW`; at Input Volume 150 % a 0.75-amplitude
//!   tone clips with `CLIPPING_TIP_GAIN` (and shows none at 100 %);
//! - in Lounge (unmuted) the same full-scale tone shows it on the session's meter; muted, nothing is
//!   measured and nothing shows.
//!
//! The meter's fill is read as drawn too (the `audio-meter-fill` probe, `tabs/audio.rs`'s
//! `threshold_bar`): red while the badge shows, never while muted or at half scale.
//!
//! The parent guards every stream of the app and of what it starts (no capture from, and no link
//! to, anything this test doesn't own), as the voice tests' parents do.

use std::process::{Child, Command, Stdio};

use decibell_core::api::audio;
use gpui::SharedString;

use super::*;
use crate::tabs::audio::{CLIPPING_TIP_GAIN, CLIPPING_TIP_RAW};

/// The parent's second null sink, the output device (the microphone is `DECIBELL_CUE_SINK`'s).
const OUT_ENV: &str = "DECIBELL_TEST_OUT_SINK";

pub fn selftests() -> Vec<SelfTest> {
    vec![SelfTest {
        name: "settings-audio-clipping",
        about: "(PARITY 7.15) Settings → Audio, a null-sink microphone: a full-scale tone shows the Clipping badge (raw-clipping tooltip at ≤ 100 % Input Volume, including 50 %) and the meter's red fill in the mic test (held 1.5 s after it), a loud tone below full scale shows neither, and at 150 % Input Volume a 0.75-amplitude tone shows the Input Volume tooltip (none at 100 %); in Lounge both show on the session's meter, and muted nothing does",
        run: |cx| Box::pin(parent(cx)),
    }]
}

pub fn checks() -> Vec<SelfTest> {
    vec![SelfTest { name: "settings-audio-clipping", about: "(in the app) the Clipping badge", run: |cx| Box::pin(check(cx)) }]
}

async fn parent(cx: TestCx) -> Result<()> {
    let stack = skip_without_stack!(cx);
    if Command::new("pw-play").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_err() {
        cx.log("SKIP: pw-play is missing (the microphone is a tone it plays)");
        return Ok(());
    }
    let (out, mic) = match (test_audio::NullSink::load("-out"), test_audio::NullSink::load("-mic")) {
        (Ok(out), Ok(mic)) => (out, mic),
        (Err(e), _) | (_, Err(e)) => {
            cx.log(format_args!("SKIP: no null sinks ({e:#}): a voice session would use the desktop's devices"));
            return Ok(());
        }
    };
    cx.log(format_args!("output {} (module {}), microphone {} (module {})", out.name(), out.module(), mic.name(), mic.module()));
    let profile = Profile::new("settings-audio-clipping")?;
    let env = vec![(CUE_SINK_ENV, mic.name().to_string()), (OUT_ENV, out.name().to_string())];
    let child = spawn("settings-audio-clipping", Some("perf3"), &stack, &profile.0, &env, &[])?;
    // Every stream of the app and of what it starts sits on this test's sinks (their monitors for
    // capture), for the whole run.
    let ours = format!("decibell-selftest-{}", std::process::id());
    let guard = test_audio::StreamGuard::start(child.child.id(), move |s| s.device.starts_with(&ours));
    let result = wait_end_or_skip(&cx, child).await;
    let report = guard.finish();
    let unloaded = (out.unload(), mic.unload());
    for v in &report.violations {
        cx.log(format_args!(
            "audio guard: pid {} ({}) {} {}, not a device of this test",
            v.pid,
            v.node,
            if v.capture { "recorded" } else { "played on" },
            v.device
        ));
    }
    result?;
    if let Some(e) = report.error {
        bail!("the audio guard couldn't look at the streams: {e}");
    }
    ensure!(report.violations.is_empty(), "{} audio stream(s) of the app sat on a device that isn't this test's (above)", report.violations.len());
    cx.log(format_args!("audio guard: {} looks, {} stream(s) of the app and its children, all on this test's sinks", report.looks, report.streams.len()));
    unloaded.0?;
    unloaded.1?;
    cx.log("null sinks unloaded; the default devices are as they were");
    Ok(())
}

/// A tone into the microphone (`pw-play`, this process's child), stopped when dropped.
struct Tone {
    child: Child,
    _dir: Profile,
}

impl Tone {
    /// A 440 Hz sine of `amplitude` (above 1: clipped flat at full scale), 48 kHz mono.
    fn play(sink: &str, amplitude: f64, seconds: f64) -> Result<Tone> {
        const RATE: u32 = 48_000;
        let dir = Profile::new(&format!("clip-tone-{}", random_hex(6)))?;
        let wav = dir.0.join("tone.wav");
        let samples = (RATE as f64 * seconds) as u32;
        let mut bytes = Vec::with_capacity(44 + samples as usize * 2);
        for part in [&b"RIFF"[..], &(36 + samples * 2).to_le_bytes(), b"WAVEfmt ", &16u32.to_le_bytes(), &1u16.to_le_bytes(), &1u16.to_le_bytes()] {
            bytes.extend_from_slice(part);
        }
        for part in [&RATE.to_le_bytes()[..], &(RATE * 2).to_le_bytes(), &2u16.to_le_bytes(), &16u16.to_le_bytes(), b"data", &(samples * 2).to_le_bytes()] {
            bytes.extend_from_slice(part);
        }
        let step = std::f64::consts::TAU * 440. / RATE as f64;
        for i in 0..samples {
            let v = (amplitude * (step * i as f64).sin()).clamp(-1., 1.);
            bytes.extend_from_slice(&((v * 32767.).round() as i16).to_le_bytes());
        }
        std::fs::write(&wav, bytes)?;
        let child = Command::new("pw-play")
            .args(["--target", sink])
            .arg(&wav)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("starting a tone (pw-play)")?;
        Ok(Tone { child, _dir: dir })
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Where the Clipping badge is drawn now, if it is: its tooltip, found by resting the pointer
/// along the threshold card's header row (the badges sit at its right end, the Clipping badge left
/// of the sensitivity badge), each spot long enough for GPUI's 500 ms tooltip delay. `hint`: a spot
/// to try first (where it was found before).
async fn clipping_badge(cx: &TestCx, expected_tip: &str, hint: Option<gpui::Point<Pixels>>) -> Result<Result<gpui::Point<Pixels>, String>> {
    let bar = scroll_into_view(cx, "audio-threshold-bar").await?;
    // The header's middle: 12 px above the bar (`mb_3`), half a ~24 px row higher.
    let y = bar.top() - px(24.);
    let spots: Vec<gpui::Point<Pixels>> = hint.into_iter().chain((0..14).map(|i| point(bar.right() - px(16. + 13. * i as f32), y))).collect();
    let mut seen: Vec<String> = Vec::new();
    for at in spots {
        probes::text(decibell_ui::TITLE_TOOLTIP_PROBE, &SharedString::default());
        cx.mouse_move(at)?;
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(900) {
            cx.sleep(Duration::from_millis(50)).await;
            if let Some(tip) = probes::text_of(decibell_ui::TITLE_TOOLTIP_PROBE).filter(|t| !t.is_empty()) {
                if tip.as_ref() == expected_tip {
                    park(cx)?;
                    return Ok(Ok(at));
                }
                seen.push(format!("{tip:?} at ({:.0}, {:.0})", f32::from(at.x), f32::from(at.y)));
                break;
            }
        }
    }
    park(cx)?;
    Ok(Err(format!("the bar at {bar:?}; tooltips met along the header: [{}]", seen.join(", "))))
}

/// The badge isn't drawn: neither clipping tooltip comes where it was.
async fn no_clipping_badge(cx: &TestCx, at: gpui::Point<Pixels>, what: &str) -> Result<()> {
    probes::text(decibell_ui::TITLE_TOOLTIP_PROBE, &SharedString::default());
    cx.mouse_move(at)?;
    cx.sleep(Duration::from_millis(1000)).await;
    let tip = probes::text_of(decibell_ui::TITLE_TOOLTIP_PROBE).unwrap_or_default();
    park(cx)?;
    ensure!(tip.as_ref() != CLIPPING_TIP_RAW && tip.as_ref() != CLIPPING_TIP_GAIN, "{what}: the Clipping badge is drawn ({tip:?})");
    Ok(())
}

/// The meter's fill was last drawn red (clipping).
fn fill_red() -> bool {
    probes::text_of("audio-meter-fill").as_deref() == Some("clipping")
}

/// The meter's fill drawn red within `limit`.
async fn fill_turns_red(cx: &TestCx, what: &str) -> Result<()> {
    draw_pending(cx)?;
    wait_for(cx, Duration::from_secs(2), &format!("{what}: the meter's fill drawn red"), |_| fill_red()).await?;
    Ok(())
}

/// Plays `tone` and watches `clipping` for `limit`: whether it was ever on.
async fn ever(cx: &TestCx, limit: Duration, clipping: impl Fn(&mut App) -> bool) -> Result<bool> {
    let started = Instant::now();
    while started.elapsed() < limit {
        if cx.update(|_, cx| clipping(cx))? {
            return Ok(true);
        }
        cx.sleep(Duration::from_millis(30)).await;
    }
    Ok(false)
}

async fn check(cx: TestCx) -> Result<()> {
    let (out, mic) = (env(OUT_ENV)?, env(CUE_SINK_ENV)?);
    let server = decibell_model::ServerId::from_central(1);
    signed_in(&cx).await?;
    wait_for(&cx, Duration::from_secs(30), "Daily Gaming to connect", move |cx| model(cx).connections.read(cx).is_connected(server)).await?;
    // The identity unlocked (the voice part needs it), as `settings-audio-in-voice` does.
    let started = Instant::now();
    loop {
        let (status, busy) = cx.update(|_, cx| {
            let e = model(cx).live.e2ee.read(cx);
            (e.status, e.passphrase.as_ref().is_some_and(|f| f.busy))
        })?;
        match status {
            E2eeStatus::Ready => break,
            E2eeStatus::Locked if !busy => {
                cx.update(move |_, cx| {
                    model(cx).live.e2ee.update(cx, |e, cx| e.open(decibell_model::live::e2ee::PassphraseMode::Unlock, cx));
                    actions::e2ee::submit_passphrase(VOICE_PASSPHRASE.into(), VOICE_PASSPHRASE.into(), cx);
                })?;
            }
            _ => {}
        }
        ensure!(started.elapsed() < Duration::from_secs(30), "the E2EE keys never became ready ({status:?})");
        cx.sleep(Duration::from_millis(100)).await;
    }
    wait_for(&cx, Duration::from_secs(10), "the passphrase dialog to close", |cx| model(cx).live.e2ee.read(cx).passphrase.is_none()).await?;
    cx.sleep(Duration::from_millis(400)).await;
    // The microphone is the parent's sink's monitor, the output the other sink; no echo canceller.
    {
        let (out, monitor) = (out.clone(), format!("{mic}.monitor"));
        cx.update(move |_, cx| {
            actions::voice::set_input_device(Some(monitor), cx);
            actions::voice::set_output_device(Some(out), cx);
            actions::voice::set_aec_enabled(false, cx);
        })?;
    }
    open_on(&cx, TabId::Audio).await?;
    wait_for(&cx, Duration::from_secs(5), "the Audio tab to hold the meter", |cx| model(cx).live.voice.input_level.read(cx).meters() == 1).await?;
    let tab = audio_tab(&cx)?;
    let monitor = format!("{mic}.monitor");
    let on_mic = |what: &str| -> Result<()> {
        let s = test_audio::streams_of(std::process::id())?;
        ensure!(s.sources.iter().all(|x| *x == monitor) && s.sinks.iter().all(|x| *x == out), "{what}: our streams are {s:?}");
        Ok(())
    };

    // 1. The mic test: a full-scale tone shows the badge, held 1.5 s after it.
    cx.update(|_, cx| tab.update(cx, |t, cx| t.toggle_test(cx)))?;
    ensure!(cx.update(|_, cx| tab.read(cx).test_running())? && audio::mic_test_running(), "the mic test didn't start");
    wait_for(&cx, Duration::from_secs(3), "the mic test's capture stream", |_| {
        test_audio::streams_of(std::process::id()).is_ok_and(|s| !s.sources.is_empty())
    })
    .await?;
    on_mic("the mic test")?;
    cx.sleep(Duration::from_millis(600)).await;
    ensure!(!audio::mic_test_clipping(), "the mic test reports clipping on a silent microphone");
    let tone = Tone::play(&mic, 1.6, 6.)?;
    let t = wait_for(&cx, Duration::from_secs(3), "the mic test to report clipping", |_| audio::mic_test_clipping()).await?;
    fill_turns_red(&cx, "the mic test").await?;
    cx.log("the mic test: the meter's fill is drawn red");
    let found = clipping_badge(&cx, CLIPPING_TIP_RAW, None).await?.map_err(|why| anyhow::anyhow!("a full-scale tone in the mic test: no Clipping badge drawn (its tooltip never came along the header; {why})"))?;
    cx.log(format_args!("the mic test: a full-scale tone reports clipping after {} ms; the Clipping badge is drawn (its tooltip at {found:?})", t.as_millis()));
    drop(tone);
    let ended = Instant::now();
    wait_for(&cx, Duration::from_secs(4), "the clipping to clear", |_| !audio::mic_test_clipping()).await?;
    let held = ended.elapsed();
    ensure!((1.2..=2.4).contains(&held.as_secs_f64()), "clipping cleared {} ms after the tone, not 1.5 s", held.as_millis());
    no_clipping_badge(&cx, found, "after the hold").await?;
    draw_pending(&cx)?;
    ensure!(!fill_red(), "after the hold the meter's fill is still drawn red");
    cx.log(format_args!("the tone stopped: clipping cleared {} ms later (held 1.5 s), the badge gone", held.as_millis()));
    // Loud, not full scale (−6 dBFS peaks): never.
    let tone = Tone::play(&mic, 0.5, 2.5)?;
    let clipped = ever(&cx, Duration::from_millis(2000), |_| audio::mic_test_clipping() || fill_red()).await?;
    no_clipping_badge(&cx, found, "a tone at half scale").await?;
    drop(tone);
    ensure!(!clipped, "a tone at half scale counts as clipping");
    cx.log("a tone at half scale: no clipping, no badge");

    // Input Volume 50 % and 150 % (C-37, a5). Whatever happens in these steps, Input Volume goes
    // back to 100 % (a saved setting: a test that failed here must not leave it to the next one).
    let volumes = async {
        // Input Volume 50 %: a raw full-scale tone still counts, with the raw-clipping tooltip (C-37, a5).
        cx.update(|_, cx| actions::voice::set_input_volume(0.5, cx))?;
        wait_for(&cx, Duration::from_secs(3), "the mic test's capture stream after setting Input Volume to 50%", |_| {
            test_audio::streams_of(std::process::id()).is_ok_and(|s| !s.sources.is_empty())
        })
        .await?;
        on_mic("the mic test at 50% Input Volume")?;
        cx.sleep(Duration::from_millis(600)).await;
        draw_pending(&cx)?;
        ensure!(!audio::mic_test_clipping(), "at 50% Input Volume the mic test reports clipping on a silent microphone");
        let tone = Tone::play(&mic, 1.6, 6.)?;
        let t = wait_for(&cx, Duration::from_secs(3), "the mic test at 50% Input Volume to report clipping", |_| audio::mic_test_clipping()).await?;
        fill_turns_red(&cx, "the mic test at 50% Input Volume").await?;
        let found = clipping_badge(&cx, CLIPPING_TIP_RAW, Some(found))
            .await?
            .map_err(|why| anyhow::anyhow!("a full-scale tone at 50% Input Volume: no Clipping badge with raw-clipping tooltip ({why})"))?;
        drop(tone);
        wait_for(&cx, Duration::from_secs(4), "clipping at 50% Input Volume to clear", |_| !audio::mic_test_clipping()).await?;
        cx.log(format_args!("at 50% Input Volume: a full-scale tone still reports clipping after {} ms, with the raw-clipping tooltip", t.as_millis()));

        // Input Volume 150 %: a 0.75-amplitude tone clips only from Input Volume (0.75 × 1.5 = 1.125),
        // showing the Input Volume tooltip; back at 100 %, the same tone shows none (a5).
        cx.update(|_, cx| actions::voice::set_input_volume(1.5, cx))?;
        wait_for(&cx, Duration::from_secs(3), "the mic test's capture stream after setting Input Volume to 150%", |_| {
            test_audio::streams_of(std::process::id()).is_ok_and(|s| !s.sources.is_empty())
        })
        .await?;
        on_mic("the mic test at 150% Input Volume")?;
        cx.sleep(Duration::from_millis(600)).await;
        draw_pending(&cx)?;
        ensure!(!audio::mic_test_clipping(), "at 150% Input Volume the mic test reports clipping on a silent microphone");
        let tone = Tone::play(&mic, 0.75, 6.)?;
        let t = wait_for(&cx, Duration::from_secs(3), "the mic test at 150% Input Volume to report clipping", |_| audio::mic_test_clipping()).await?;
        fill_turns_red(&cx, "the mic test at 150% Input Volume").await?;
        let found = clipping_badge(&cx, CLIPPING_TIP_GAIN, Some(found))
            .await?
            .map_err(|why| anyhow::anyhow!("a 0.75-amplitude tone at 150% Input Volume: no Clipping badge with Input Volume tooltip ({why})"))?;
        drop(tone);
        wait_for(&cx, Duration::from_secs(4), "clipping at 150% Input Volume to clear", |_| !audio::mic_test_clipping()).await?;
        cx.log(format_args!("at 150% Input Volume: a 0.75-amplitude tone reports clipping after {} ms, with the Input Volume tooltip", t.as_millis()));
        anyhow::Ok(found)
    }
    .await;
    cx.update(|_, cx| actions::voice::set_input_volume(1.0, cx))?;
    let found = volumes?;
    wait_for(&cx, Duration::from_secs(3), "the mic test's capture stream after restoring Input Volume to 100%", |_| {
        test_audio::streams_of(std::process::id()).is_ok_and(|s| !s.sources.is_empty())
    })
    .await?;
    on_mic("the mic test back at 100% Input Volume")?;
    cx.sleep(Duration::from_millis(600)).await;
    draw_pending(&cx)?;
    ensure!(!audio::mic_test_clipping(), "back at 100% Input Volume the mic test reports clipping on a silent microphone");
    let tone = Tone::play(&mic, 0.75, 2.5)?;
    let clipped = ever(&cx, Duration::from_millis(2000), |_| audio::mic_test_clipping() || fill_red()).await?;
    no_clipping_badge(&cx, found, "a 0.75-amplitude tone at 100% Input Volume").await?;
    drop(tone);
    ensure!(!clipped, "a 0.75-amplitude tone at 100% Input Volume counts as clipping");
    cx.log("back at 100% Input Volume: the same 0.75-amplitude tone reports no clipping, no badge");

    cx.update(|_, cx| tab.update(cx, |t, cx| t.toggle_test(cx)))?;
    wait_for(&cx, Duration::from_secs(3), "the mic test to stop", |_| !audio::mic_test_running()).await?;

    // 2. In Lounge, unmuted: the session's meter shows it; muted, nothing.
    let lounge = cx
        .update(move |_, cx| model(cx).community(server, cx)?.channels.read(cx).list().iter().find(|c| &*c.name == "Lounge").map(|c| c.id.clone()))?
        .context("Daily Gaming has no Lounge")?;
    // Undeafened, then unmuted, each once the core has said so: sent together they reach it in
    // either order, and an unmute while deafened isn't what undeafening gives back.
    cx.update(|_, cx| actions::voice::set_deafen(false, cx))?;
    wait_for(&cx, Duration::from_secs(10), "the core to say undeafened", |cx| !model(cx).live.voice.session.read(cx).deafened).await?;
    cx.update(|_, cx| actions::voice::set_mute(false, cx))?;
    wait_for(&cx, Duration::from_secs(10), "the core to say unmuted", |cx| !model(cx).live.voice.session.read(cx).muted).await?;
    let joining = cx.update({
        let lounge = lounge.clone();
        move |_, cx| actions::voice::join_voice_channel(server, lounge, cx)
    })?;
    joining.await.map_err(|e| anyhow::anyhow!("joining Lounge: {e}"))?;
    wait_for(&cx, Duration::from_secs(20), "the voice session in Lounge, unmuted", move |cx| {
        let s = model(cx).live.voice.session.read(cx);
        s.is_connected_to(server, &lounge) && s.media_session_active() && !s.muted && !s.deafened
    })
    .await?;
    let tab = audio_tab(&cx)?;
    wait_for(&cx, Duration::from_secs(5), "the tab to meter the session", move |cx| tab.read(cx).in_session()).await?;
    wait_for(&cx, Duration::from_secs(5), "the session's streams", |_| {
        test_audio::streams_of(std::process::id()).is_ok_and(|s| !s.sources.is_empty() && !s.sinks.is_empty())
    })
    .await?;
    on_mic("in Lounge")?;
    let session_clipping = |cx: &mut App| model(cx).live.voice.input_level.read(cx).clipping;
    cx.sleep(Duration::from_millis(800)).await;
    ensure!(!cx.update(|_, cx| session_clipping(cx))?, "the session reports clipping on a silent microphone");
    let tone = Tone::play(&mic, 1.6, 6.)?;
    let t = wait_for(&cx, Duration::from_secs(3), "the session to report clipping", session_clipping).await?;
    fill_turns_red(&cx, "in Lounge").await?;
    cx.log("in Lounge: the meter's fill is drawn red");
    let found = clipping_badge(&cx, CLIPPING_TIP_RAW, Some(found)).await?.map_err(|why| anyhow::anyhow!("a full-scale tone in Lounge: no Clipping badge drawn ({why})"))?;
    drop(tone);
    cx.log(format_args!("in Lounge, unmuted: clipping after {} ms on the session's meter, the badge drawn (at {found:?})", t.as_millis()));
    wait_for(&cx, Duration::from_secs(4), "the session's clipping to clear", move |cx| !session_clipping(cx)).await?;
    // Muted: nothing measured.
    cx.update(|_, cx| actions::voice::set_mute(true, cx))?;
    wait_for(&cx, Duration::from_secs(5), "muted", |cx| model(cx).live.voice.session.read(cx).muted).await?;
    cx.sleep(Duration::from_millis(400)).await;
    let tone = Tone::play(&mic, 1.6, 3.)?;
    let clipped = ever(&cx, Duration::from_millis(2500), |cx| session_clipping(cx) || fill_red()).await?;
    no_clipping_badge(&cx, found, "muted").await?;
    drop(tone);
    ensure!(!clipped, "muted, a full-scale tone still reports clipping or draws the fill red");
    cx.log("muted: the same tone reports no clipping, no red fill, no badge");

    cx.update(|_, cx| {
        actions::voice::leave_voice_channel(cx);
        actions::voice::set_deafen(false, cx);
        actions::voice::set_mute(false, cx);
    })?;
    wait_for(&cx, Duration::from_secs(10), "leaving Lounge", |cx| !model(cx).live.voice.session.read(cx).media_session_active()).await?;
    cx.keystroke("escape")?;
    cx.sleep(Duration::from_millis(600)).await;
    log_out(&cx).await
}
