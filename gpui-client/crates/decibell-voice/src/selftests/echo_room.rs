//! Echo cancellation in a room (audit 2, C-46): is `voice-echo-reference`'s rig fair, and how much
//! does echo cancellation take out when it is?
//!
//! That rig's microphone was the monitor of the very sink our output plays on, so the "echo"
//! reached the capture with no delay, as early as the reference or before it (the reference is
//! a second capture of the same monitor, or the in-app mix), which no room does; and it was
//! measured while muted, when the engine doesn't process the microphone at all (`TxGate::
//! wants_processing`). A real room delays the echo: the output's latency, the air, the input's.
//!
//! `voice-echo-room` (a measurement, not part of a group run): our output on the test sink; a
//! loopback module (the test's, unloaded by its id) copies the test sink's monitor into a second
//! null sink, attenuated (50 %, about −18 dB) and delayed by 20, 60 or 150 ms; our microphone is
//! that sink's monitor ("0 ms" is the old rig: the test sink's own monitor). Unmuted, so the
//! microphone is processed. For each delay, the system loopback the reference, 12 plays of the
//! join sound with echo cancellation on and 3 with it off: the input meter's peak while each
//! plays. The numbers go to the log; the run fails only if a fair rig (20 ms or more) leaves the
//! echo in after converging (≥ 15 dB taken out of each of the last six plays).
//!
//! Measured 2026-12-04 (20 plays on, 5 off): the system loopback took out 3.3 dB at the median
//! with the echo 0 ms late (≥ 15 dB in 0 of 18 plays), 35.9 dB at 20 ms, 72.0 at 60 ms, 80.3 at
//! 150 ms (18 of 18 each); the in-app mix 86.1, 62.2, 78.4, 73.5 dB (16, 18, 18, 18 of 18) in
//! that run only: forcing it put the system loopback on the desktop's own default output's
//! monitor (the guard caught it), so it is not measured again.

use decibell_model::live::Sound;
use decibell_harness::test_signals;

use super::*;

const ROOM_ENV: &str = "DECIBELL_TEST_ROOM_SINK";

const ABOUT: &str = "echo cancellation in a room (C-46, a measurement): the echo of our output reaches our microphone through a loopback module, attenuated and 20, 60 or 150 ms late (0: the old rig); unmuted; the system loopback the reference, 12 plays of the join sound with echo cancellation on, 3 off: the input meter's peaks, logged";

pub(super) fn tests() -> Vec<SelfTest> {
    vec![SelfTest { name: "voice-echo-room", about: ABOUT, run: |cx| Box::pin(parent_room(cx)) }]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![SelfTest { name: "voice-echo-room", about: "(in the app) echo cancellation in a room", run: |cx| Box::pin(check_room(cx)) }]
}

async fn parent_room(cx: TestCx) -> Result<()> {
    if !test_signals::tools_present() {
        cx.log("SKIP: pw-play or parec is missing");
        return Ok(());
    }
    let room = match test_audio::NullSink::load("-room") {
        Ok(sink) => sink,
        Err(e) => {
            cx.log(format_args!("SKIP: no null sink ({e:#})"));
            return Ok(());
        }
    };
    let extra = vec![(ROOM_ENV.to_string(), room.name().to_string()), ("DECIBELL_LOG".into(), "info".into())];
    let result = parent_env(cx, "voice-echo-room", ACCOUNT, extra).await;
    drop(room);
    result
}

fn pactl(args: &[&str]) -> Result<String> {
    let out = Command::new("pactl").args(args).output().context("pactl")?;
    ensure!(out.status.success(), "pactl {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The test's loopback from `source` into `sink`, `latency_ms` late, at 50 % volume; unloaded by
/// its module id when dropped.
pub(super) struct Loopback(u32);

impl Loopback {
    pub(super) fn load(source: &str, sink: &str, latency_ms: u32) -> Result<Loopback> {
        let module: u32 = pactl(&[
            "load-module",
            "module-loopback",
            &format!("source={source}"),
            &format!("sink={sink}"),
            &format!("latency_msec={latency_ms}"),
            "source_dont_move=true",
            "sink_dont_move=true",
        ])?
        .trim()
        .parse()
        .context("the loopback's module id")?;
        let lb = Loopback(module);
        // Its playback stream: attenuated as a room would (the echo below the voice).
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let list: serde_json::Value = serde_json::from_str(&pactl(&["-f", "json", "list", "sink-inputs"])?)?;
            let input = list.as_array().into_iter().flatten().find(|i| {
                let owner = i["owner_module"].as_u64().or_else(|| i["owner_module"].as_str().and_then(|s| s.parse().ok()));
                owner == Some(module as u64)
            });
            if let Some(index) = input.and_then(|i| i["index"].as_u64()) {
                pactl(&["set-sink-input-volume", &index.to_string(), "50%"])?;
                break;
            }
            ensure!(Instant::now() < deadline, "the loopback's playback stream never appeared");
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(lb)
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        let _ = pactl(&["unload-module", &self.0.to_string()]);
    }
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

/// The median and the worst (highest) of `v`.
fn median_worst(v: &[f32]) -> (f32, f32) {
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (s[s.len() / 2], s[s.len() - 1])
}

async fn check_room(cx: TestCx) -> Result<()> {
    let (Some(sink), Ok(room)) = (test_sink(), std::env::var(ROOM_ENV)) else {
        cx.log("SKIP: the test's sinks aren't here (no pactl)");
        return Ok(());
    };
    ready(&cx).await?;
    // Our microphone: the room's sink (its echo of our output), or for "0 ms" the test sink's own
    // monitor. Unmuted (the microphone is processed only then), automatic sensitivity as a new
    // profile has it, nobody else in Lounge.
    let mut problems = Vec::new();
    let mut table = Vec::new();
    // The system loopback, the reference a session runs on. (The in-app mix can't be forced
    // without pointing the stand-in OS default output at a sink that doesn't exist, and the
    // sound server then puts the loopback on the desktop's own default output's monitor: tried
    // once, caught by the guard, not done again.)
    for reference in ["system loopback"] {
        for delay in [0u32, 20, 60, 150] {
            let mic = if delay == 0 { format!("{sink}.monitor") } else { format!("{room}.monitor") };
            let _room = if delay == 0 { None } else { Some(Loopback::load(&format!("{sink}.monitor"), &room, delay)?) };
            {
                let mic = mic.clone();
                cx.update(move |_, cx| actions::voice::set_input_device(Some(mic), cx))?;
            }
            super::studio_flows::join_on_own_mic(&cx, LOUNGE).await?;
            super::studio_flows::unmuted_not_deafened(&cx).await?;
            open_audio_tab(&cx).await?;
            cx.sleep(Duration::from_millis(1500)).await;
            let mut on = Vec::new();
            for _ in 0..12 {
                on.push(peak_while(&cx, Sound::UserJoin).await?);
            }
            cx.update(|_, cx| actions::voice::set_aec_enabled(false, cx))?;
            cx.sleep(Duration::from_millis(1200)).await;
            let mut off = Vec::new();
            for _ in 0..3 {
                off.push(peak_while(&cx, Sound::UserJoin).await?);
            }
            cx.update(|_, cx| actions::voice::set_aec_enabled(true, cx))?;
            close_settings(&cx).await?;
            cx.update(|_, cx| {
                actions::voice::set_mute(true, cx);
                actions::voice::set_deafen(true, cx);
            })?;
            leave(&cx).await?;
            // Removal per play, against the median with it off; the first six plays are the
            // canceller finding the echo's delay and converging (a short sound every 1.5 s gives
            // it little to go on).
            let (off_med, _) = median_worst(&off);
            let (on_med, on_worst) = median_worst(&on[6..]);
            let removed: Vec<f32> = on[6..].iter().map(|p| off_med - p).collect();
            let at_least_15 = removed.iter().filter(|r| **r >= 15.).count();
            let early = on[..6].iter().filter(|p| off_med - **p >= 15.).count();
            let line = format!(
                "{reference}, echo {delay} ms late: off {off_med:.1} dB (median of 3), on median {on_med:.1} / worst {on_worst:.1} dB over plays 7–12: removed {:.1} dB at the median, ≥ 15 dB in {at_least_15} of 6 (plays 1–6: {early} of 6; all plays: {})",
                off_med - on_med,
                on.iter().map(|p| format!("{p:.0}")).collect::<Vec<_>>().join(" ")
            );
            cx.log(&line);
            log::warn!("selftest-mark: {line}");
            table.push(line);
            if delay >= 20 && at_least_15 < 6 {
                problems.push(format!("{reference}, echo {delay} ms late: removed ≥ 15 dB in only {at_least_15} of the last 6 plays"));
            }
        }
    }
    cx.log(format_args!("the table:\n{}", table.join("\n")));
    ensure!(problems.is_empty(), "echo cancellation left the echo in on a fair rig: {}", problems.join("; "));
    Ok(())
}
