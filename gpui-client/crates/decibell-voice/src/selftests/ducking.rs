//! Stream ducking seen working (audit 2, D-16; PARITY 8.10, 9.5): this app as `perf3` watching
//! streams with tones while `perf4` talks. perf4's microphone is a null sink of the parent's (its
//! monitor, `talk-input`: echo cancellation, noise suppression, gain control and automatic
//! sensitivity off, the gate at −40 dB), into which the check plays a 1300 Hz "voice" with
//! `pw-play`; what the app plays is recorded from the parent's sink's monitor by `parec` over the
//! whole talk, and each sound's level is followed through the recording with 10 ms Hann windows
//! every 5 ms (Goertzel at its frequency): the streams' tones (440 Hz; 700 Hz the second) and the
//! voice (1300 Hz) are told apart in one recording, so the times compare on one clock. The test
//! measures what the engine does; it judges nothing by ear (the owner's listening test is in
//! HANDOFF §6).
//!
//! The documented shape (FEATURES 8.10, the core's `StreamDucker`): while someone you haven't muted
//! talks (and you aren't deafened) the stream drops by the ducking amount, a third of full range
//! per 20 ms (`ATTACK_STEP`); it holds 25 × 20 ms after the speaker stops (the remote speaking flag
//! clears 5 × 20 ms after their last loud frame, `SILENCE_CLEAR_FRAMES`); then it comes back by a
//! sixteenth of full range per 20 ms (`RELEASE_STEP`).
//!
//! - `voice-ducking`: Settings → Audio's switch and amount, then the stream menu's amount slider,
//!   reach the engine (its log) and set the floor heard; the shape (the drop, the floor, the hold,
//!   the release) against those times at two amounts; no ducking while deafened, while the talker
//!   is muted for us, or once the stream menu's row has switched it off.
//! - `voice-ducking-two`: two watched streams with tones duck together: one envelope for the mix,
//!   both tones at the same floor, dropping and coming back at the same moments (audit 2, D-15).

use std::io::Read as _;
use std::time::Duration;

use super::stream_menu::{engine_log_follows, expect_ducking, listen_only};
use super::*;
use crate::state::{PanelPopover, VoiceUi};

/// The parent's second null sink: perf4's microphone (its monitor).
const TALK_SINK_ENV: &str = "DECIBELL_TEST_TALK_SINK";
const RATE: usize = 48_000;
const STREAM_A_HZ: f64 = 440.;
const STREAM_B_HZ: f64 = 700.;
const VOICE_HZ: f64 = 1300.;
/// The voice at perf4's microphone: a quarter of full scale (−15 dBFS RMS, past its −40 dB gate).
const VOICE_AMP: f64 = 0.25;
const TALK_SECONDS: f64 = 1.2;
/// Recorded before the voice starts (the first 0.3 s are the recorder starting) and after it ends
/// (the hold and the release, with room).
const LEAD: Duration = Duration::from_millis(900);
const TAIL: Duration = Duration::from_millis(1700);
/// The Goertzel windows: 10 ms (480 samples, Hann) every 5 ms.
const WINDOW: usize = 480;
const HOP: usize = 240;

pub(super) fn tests() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: "voice-ducking",
            about: "(audit 2, D-16; PARITY 8.10) perf4 streams a 440 Hz tone and talks (a 1300 Hz voice played into its null-sink microphone), the app's sink recorded: Settings → Audio's ducking switch and amount and the stream menu's amount slider reach the engine (its log) and set the floor heard; the drop, floor, hold and release against the documented steps at two amounts; none while deafened, while perf4 is muted for us, or once the menu's row has switched ducking off",
            run: |cx| Box::pin(parent_ducking(cx, "voice-ducking")),
        },
        SelfTest {
            name: "voice-ducking-two",
            about: "(audit 2, D-16 / D-15; PARITY 8.10) perf4 (440 Hz) and perf5 (700 Hz) stream tones, both watched, perf4 talks (1300 Hz): both tones drop to the same floor and come back together, at the same moments (one envelope for the mix), against the documented steps",
            run: |cx| Box::pin(parent_ducking(cx, "voice-ducking-two")),
        },
    ]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-ducking", about: "(in the app) stream ducking, one stream", run: |cx| Box::pin(check_ducking(cx)) },
        SelfTest { name: "voice-ducking-two", about: "(in the app) stream ducking, two streams", run: |cx| Box::pin(check_ducking_two(cx)) },
    ]
}

async fn parent_ducking(cx: TestCx, name: &'static str) -> Result<()> {
    let have = |program: &str| Command::new(program).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if let Some(tool) = ["pw-play", "parec"].into_iter().find(|p| !have(p)) {
        cx.log(format_args!("SKIP: {tool} is missing (the voice is played and the sink recorded with it)"));
        return Ok(());
    }
    let talk = match test_audio::NullSink::load("-talk") {
        Ok(sink) => sink,
        Err(e) => {
            cx.log(format_args!("SKIP: no null sink for perf4's microphone ({e:#})"));
            return Ok(());
        }
    };
    cx.log(format_args!("perf4's microphone: null sink {} (module {})", talk.name(), talk.module()));
    let extra = vec![(TALK_SINK_ENV.to_string(), talk.name().to_string()), ("DECIBELL_LOG".to_string(), "info".to_string())];
    let result = parent_env_log(cx, name, ACCOUNT, extra, |lines| {
        let n = engine_log_follows(lines)?;
        Ok(format!("the engine's log: each of the {n} ducking settings made reached it"))
    })
    .await;
    // After the app (and the peers it started) have gone: nothing plays into it any more.
    let unloaded = talk.unload();
    result?;
    unloaded
}

// ── the voice and the recording ─────────────────────────────────────────────────────────

/// A sine of `hz`, 48 kHz mono 16-bit, as a WAV file.
fn write_wav(path: &std::path::Path, hz: f64, amplitude: f64, seconds: f64) -> Result<()> {
    let samples = (RATE as f64 * seconds) as u32;
    let mut bytes = Vec::with_capacity(44 + samples as usize * 2);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + samples * 2).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&(RATE as u32).to_le_bytes());
    bytes.extend_from_slice(&(RATE as u32 * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(samples * 2).to_le_bytes());
    let step = std::f64::consts::TAU * hz / RATE as f64;
    for i in 0..samples {
        let v = amplitude * (step * i as f64).sin();
        bytes.extend_from_slice(&((v * 32767.).round() as i16).to_le_bytes());
    }
    std::fs::write(path, bytes)?;
    Ok(())
}

/// perf4 talks for [`TALK_SECONDS`] (the voice played into its microphone sink by `pw-play`, a
/// process of ours killed by its pid) while `sink`'s monitor is recorded from before it starts to
/// well after it ends: the recording, mono at 48 kHz.
async fn talk_and_record(cx: &TestCx, sink: &str, talk: &str, wav: &std::path::Path) -> Result<Vec<f32>> {
    let mut recorder = Command::new("parec")
        .args(["--device", &format!("{sink}.monitor"), "--format=s16le", "--rate=48000", "--channels=1", "--raw", "--latency-msec=10"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("running parec")?;
    let mut out = recorder.stdout.take().expect("piped");
    // Read as it comes: a pipe holds 64 KiB (0.7 s of this), and a recorder that can't write drops.
    let reader = std::thread::Builder::new()
        .name("ducking-recorder".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let _ = out.read_to_end(&mut bytes);
            bytes
        })?;
    cx.sleep(LEAD).await;
    let played = Command::new("pw-play").args(["--target", talk]).arg(wav).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    let result = async {
        let mut player = played.context("running pw-play")?;
        let started = Instant::now();
        loop {
            if let Some(status) = player.try_wait()? {
                ensure!(status.success(), "pw-play ended {status}");
                break;
            }
            if started.elapsed() > Duration::from_secs(10) {
                let _ = player.kill();
                let _ = player.wait();
                bail!("pw-play was still playing after 10 s");
            }
            cx.sleep(Duration::from_millis(20)).await;
        }
        cx.sleep(TAIL).await;
        anyhow::Ok(())
    }
    .await;
    let _ = recorder.kill();
    let _ = recorder.wait();
    let bytes = reader.join().map_err(|_| anyhow::anyhow!("the recorder's reader panicked"))?;
    result?;
    let samples: Vec<f32> = bytes.as_chunks::<2>().0.iter().map(|s| i16::from_le_bytes(*s) as f32 / 32768.).collect();
    ensure!(samples.len() > RATE * 3, "parec recorded only {} samples from {sink}.monitor", samples.len());
    Ok(samples)
}

/// The level of `hz` in `samples`, window by window (10 ms Hann windows every 5 ms, Goertzel): a
/// sine of amplitude `a` there reads `a`.
fn envelope(samples: &[f32], hz: f64) -> Vec<f32> {
    let hann: Vec<f64> = (0..WINDOW).map(|n| 0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / (WINDOW - 1) as f64).cos()).collect();
    let gain: f64 = hann.iter().sum();
    let w = std::f64::consts::TAU * hz / RATE as f64;
    let coeff = 2. * w.cos();
    let mut out = Vec::new();
    let mut start = 0;
    while start + WINDOW <= samples.len() {
        let (mut s1, mut s2) = (0f64, 0f64);
        for (x, h) in samples[start..start + WINDOW].iter().zip(&hann) {
            let s0 = *x as f64 * h + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
        out.push((2. * power.max(0.).sqrt() / gain) as f32);
        start += HOP;
    }
    out
}

/// The time (s) at the middle of window `i`.
fn at(i: usize) -> f32 {
    (i * HOP + WINDOW / 2) as f32 / RATE as f32
}

fn median(values: &mut [f32]) -> f32 {
    values.sort_by(|a, b| a.total_cmp(b));
    values.get(values.len() / 2).copied().unwrap_or(0.)
}

/// When the voice was heard: (its first and last window above 30 % of its peak, the peak); none
/// when it never rose above 0.02.
fn voice_span(voice: &[f32]) -> Option<(usize, usize, f32)> {
    let peak = voice.iter().copied().fold(0f32, f32::max);
    if peak < 0.02 {
        return None;
    }
    let on = voice.iter().position(|&v| v > 0.3 * peak)?;
    let off = voice.iter().rposition(|&v| v > 0.3 * peak)?;
    Some((on, off, peak))
}

/// One stream's tone through a talk, against its level before the talk.
#[derive(Debug, Clone)]
struct Duck {
    /// Before the voice (the tone's own level).
    baseline: f32,
    /// The voice heard (s).
    onset: f32,
    offset: f32,
    /// The tone's level against the baseline while the voice went on, after the drop.
    floor: f32,
    /// Where the tone started down (below 95 %) and reached the floor (within 5 % of it).
    drop_start: f32,
    floor_reached: f32,
    /// Where it started back up (5 % over the floor, after the voice ended) and got back (95 %).
    rise_start: f32,
    back: f32,
}

impl Duck {
    fn attack(&self) -> f32 {
        self.floor_reached - self.drop_start
    }
    fn delay(&self) -> f32 {
        self.drop_start - self.onset
    }
    fn hold(&self) -> f32 {
        self.rise_start - self.offset
    }
    fn release(&self) -> f32 {
        self.back - self.rise_start
    }
    fn describe(&self) -> String {
        format!(
            "the tone at {:.3}, ducked to {:.2} of it; down {:.0} ms after the voice was heard, at the floor {:.0} ms later; back up {:.0} ms after the voice ended, back in {:.0} ms",
            self.baseline,
            self.floor,
            self.delay() * 1000.,
            self.attack() * 1000.,
            self.hold() * 1000.,
            self.release() * 1000.
        )
    }
}

/// The tone's level against `baseline` every 20 ms around the talk, for a failure's message.
fn trace(ratio: &[f32], from: usize, to: usize) -> String {
    (from..to.min(ratio.len())).step_by(4).map(|i| format!("{:.2}@{:.2}", ratio[i], at(i))).collect::<Vec<_>>().join(" ")
}

/// The first window at or after `from` where `test` holds for it and the two after it.
fn first_held(ratio: &[f32], from: usize, test: impl Fn(f32) -> bool) -> Option<usize> {
    (from..ratio.len().saturating_sub(2)).find(|&i| test(ratio[i]) && test(ratio[i + 1]) && test(ratio[i + 2]))
}

/// The stream tone at `hz` through the talk in `rec`, the voice heard at `span`.
fn ducked(rec: &[f32], hz: f64, span: (usize, usize, f32)) -> Result<(Duck, Vec<f32>)> {
    let (on, off, _) = span;
    let tone = envelope(rec, hz);
    let skip = (0.3 * RATE as f32) as usize / HOP;
    let before_end = on.saturating_sub((0.1 * RATE as f32) as usize / HOP);
    ensure!(before_end > skip + 20, "the voice came {:.2} s into the recording: no level before it to compare with", at(on));
    let baseline = median(&mut tone[skip..before_end].to_vec());
    ensure!(baseline > 0.02, "the {hz} Hz tone isn't playing before the talk (level {baseline:.4})");
    let ratio: Vec<f32> = tone.iter().map(|v| v / baseline).collect();
    let settled = on + (0.3 * RATE as f32) as usize / HOP;
    ensure!(settled < off, "the voice was heard for only {:.2} s", at(off) - at(on));
    let floor = median(&mut ratio[settled..=off].to_vec());
    let around = trace(&ratio, on.saturating_sub(20), off + 240);
    let from = on.saturating_sub(10);
    let drop_start = first_held(&ratio, from, |r| r < 0.95).with_context(|| format!("the {hz} Hz tone never went down: {around}"))?;
    let floor_reached = first_held(&ratio, drop_start, |r| r <= floor + 0.05).with_context(|| format!("the {hz} Hz tone never reached its floor: {around}"))?;
    let rise_start = first_held(&ratio, off, |r| r > floor + 0.05).with_context(|| format!("the {hz} Hz tone never came back up: {around}"))?;
    let back = first_held(&ratio, rise_start, |r| r >= 0.95).with_context(|| format!("the {hz} Hz tone never got back: {around}"))?;
    let duck = Duck {
        baseline,
        onset: at(on),
        offset: at(off),
        floor,
        drop_start: at(drop_start),
        floor_reached: at(floor_reached),
        rise_start: at(rise_start),
        back: at(back),
    };
    Ok((duck, ratio))
}

/// Perceptual amplitude floor for a ducking amount in `0..=100` (matches `StreamDucker::perceptual_floor`:
/// 50% reduces loudness by half = −10 dB ≈ 0.316×, 75% = −20 dB = 0.10×, 100% = 0.0 mute).
fn perceptual_duck_floor(amount: u8) -> f32 {
    let remaining = 100u8.saturating_sub(amount.min(100));
    decibell_model::live::voice::gain::percent_to_gain(remaining as f64) as f32
}

/// The shape against the documented steps at `amount` %: the floor at the perceptual curve's
/// remaining loudness (`perceptual_duck_floor(amount)`); the drop (a third of full range per 20 ms)
/// and the release (a sixteenth per 20 ms) as long as their steps take, within the windows' blur;
/// the drop within 200 ms of the voice being heard (the speaking flag needs 3 × 20 ms of it); back
/// up 0.5 to 0.8 s after it ended (5 × 20 ms for the flag to clear, then the 25 × 20 ms hold).
fn shape_holds(duck: &Duck, amount: u8, what: &str, ratio: &[f32]) -> Result<()> {
    let want_floor = perceptual_duck_floor(amount);
    let depth = 1. - want_floor;
    let steps = |per_step: f32| (depth / per_step - 1e-4).ceil() * 0.020;
    let (attack, release) = (steps(1. / 3.), steps(1. / 16.));
    let on = (duck.onset * RATE as f32) as usize / HOP;
    let off = (duck.offset * RATE as f32) as usize / HOP;
    let around = || trace(ratio, on.saturating_sub(20), off + 240);
    ensure!((duck.floor - want_floor).abs() <= 0.07, "{what}: the floor is {:.2} at {amount} % (want {want_floor:.2}): {}", duck.floor, around());
    ensure!(duck.attack() <= attack + 0.03, "{what}: the drop took {:.0} ms (its steps take {:.0} ms): {}", duck.attack() * 1000., attack * 1000., around());
    ensure!((0. ..=0.2).contains(&duck.delay()), "{what}: the drop started {:.0} ms after the voice was heard: {}", duck.delay() * 1000., around());
    ensure!((0.5..=0.8).contains(&duck.hold()), "{what}: back up {:.0} ms after the voice ended (0.1 s to clear the flag, then a 0.5 s hold): {}", duck.hold() * 1000., around());
    ensure!(
        (duck.release() - release).abs() <= 0.07,
        "{what}: back in {:.0} ms (its steps take {:.0} ms at {amount} %): {}",
        duck.release() * 1000.,
        release * 1000.,
        around()
    );
    Ok(())
}

/// No ducking through a talk: the tone stays within 10 % of its level throughout.
fn not_ducked(rec: &[f32], hz: f64, what: &str) -> Result<f32> {
    let tone = envelope(rec, hz);
    let skip = (0.3 * RATE as f32) as usize / HOP;
    let mut before = tone[skip..skip + 80].to_vec();
    let baseline = median(&mut before);
    ensure!(baseline > 0.02, "{what}: the {hz} Hz tone isn't playing (level {baseline:.4})");
    let low = tone[skip..].iter().map(|v| v / baseline).fold(f32::MAX, f32::min);
    ensure!(low >= 0.9, "{what}: the tone went down to {low:.2} of its level: {}", trace(&tone.iter().map(|v| v / baseline).collect::<Vec<_>>(), skip, tone.len()));
    Ok(low)
}

// ── shared steps ────────────────────────────────────────────────────────────────────────

/// A streamer of the stack in Lounge with a tone of `hz`; with `talk`, its microphone on the talk
/// sink, undeafened and then unmuted in the session, so the voice played there is sent as it is.
/// The steps hand the core their changes without waiting for them, and an "unmute" that reaches
/// the core before the "undeafen" beside it is lost in the core's record of the mute
/// (`VoiceEngine::set_mute` while deafened doesn't keep it for the undeafen, as the pipeline does:
/// the engine then reports muted while the pipeline sends), so a second goes between them.
fn streamer(account: &str, path: &str, hz: &str, talk: Option<&str>) -> Result<Peer> {
    let mut list: Vec<&str> = Vec::new();
    if let Some(talk) = talk {
        list.extend(["talk-input", talk]);
    }
    list.extend(["voice-join", "Lounge", "wait", "mls", "ready"]);
    if talk.is_some() {
        list.extend(["undeafen", "idle", "1", "unmute"]);
    }
    list.extend(["stream-file-tone", path, hz, "print", "streaming", "wait-file", "@cue:stop", "stream-stop", "voice-leave", "logout"]);
    Peer::start_as(account, &steps(&list))
}

/// The talker shown unmuted and undeafened in our roster of Lounge (its voice can reach us).
async fn talker_ready(cx: &TestCx, uid: Uid) -> Result<()> {
    let key = (daily_gaming(), decibell_model::ChannelId::from(LOUNGE));
    wait_for(cx, Duration::from_secs(10), "perf4 unmuted and undeafened in our roster", move |cx| {
        model(cx).live.voice.rosters.read(cx).channel(&key).is_some_and(|c| {
            let s = c.state(uid);
            !s.muted && !s.deafened
        })
    })
    .await?;
    Ok(())
}

/// The focused stream's menu opened by a right click (the window's focus held meanwhile: a menu
/// closes when its window isn't active), `body` run in it, the menu closed by Escape.
async fn in_stream_menu<T>(cx: &TestCx, body: impl AsyncFnOnce(&TestCx) -> Result<T>) -> Result<T> {
    cx.update(|_, cx| decibell_harness::focus::hold_window_focus(Some(true), cx))?;
    let result = async {
        let video = wait_probe(cx, "focus-video").await?;
        for key in ["stream-menu:ducking", "stream-menu:ducking-amount", "stream-menu:stop"] {
            probes::forget(key);
        }
        draw_pending(cx)?;
        right_click(cx, video.center())?;
        wait_for(cx, Duration::from_secs(3), "the stream menu", |cx| matches!(VoiceUi::global(cx).read(cx).popover, Some(PanelPopover::StreamMenu { .. }))).await?;
        wait_probe(cx, "stream-menu:stop").await?;
        cx.sleep(Duration::from_millis(250)).await;
        draw_pending(cx)?;
        let out = body(cx).await?;
        draw_pending(cx)?;
        cx.keystroke("escape")?;
        wait_for(cx, Duration::from_secs(3), "the menu to close", |cx| VoiceUi::global(cx).read(cx).popover.is_none()).await?;
        anyhow::Ok(out)
    }
    .await;
    cx.update(|_, cx| decibell_harness::focus::hold_window_focus(None, cx))?;
    result
}

fn deafened(cx: &mut App) -> bool {
    model(cx).live.voice.session.read(cx).deafened
}

fn ducking(cx: &mut App) -> (bool, u8) {
    let s = model(cx).settings.read(cx).get();
    (s.stream_ducking_enabled, s.stream_ducking_amount)
}

// ── voice-ducking ───────────────────────────────────────────────────────────────────────

async fn check_ducking(cx: TestCx) -> Result<()> {
    let (Some(sink), Ok(talk)) = (test_sink(), std::env::var(TALK_SINK_ENV)) else {
        cx.log("SKIP: the test's sinks aren't here (no pactl)");
        return Ok(());
    };
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    let dir = Profile::new("ducking")?;
    let wav = dir.0.join("voice.wav");
    write_wav(&wav, VOICE_HZ, VOICE_AMP, TALK_SECONDS)?;
    ready(&cx).await?;
    listen_only(&cx).await?;
    join(&cx, LOUNGE).await?;
    let perf4 = account_uid(PEER)?;

    // Settings → Audio: the switch, then the amount slider at 80 %, each reaching the engine.
    open_audio_tab(&cx).await?;
    let switch = scroll_into_view(&cx, "audio-stream-ducking").await?;
    log::warn!("selftest-mark: engine change");
    cx.click(switch.center())?;
    wait_for(&cx, Duration::from_secs(3), "Settings → Audio's ducking switch", |cx| ducking(cx).0).await?;
    expect_ducking(&cx)?;
    settle_drawn(&cx).await?;
    let track = scroll_into_view(&cx, "audio-stream-ducking-amount").await?;
    log::warn!("selftest-mark: engine change");
    cx.click(point(track.left() + gpui::px(7. + 0.8 * (f32::from(track.size.width) - 14.)), track.center().y))?;
    wait_for(&cx, Duration::from_secs(3), "Settings → Audio's ducking amount at about 80 %", |cx| (78..=82).contains(&ducking(cx).1)).await?;
    let (_, first_amount) = expect_ducking(&cx)?;
    close_settings(&cx).await?;
    cx.log(format_args!("Settings → Audio: ducking switched on, its amount slider at {first_amount} % (the engine's log is read by the parent)"));

    // perf4 streams the tone and is ready to talk; watched.
    let peer = streamer(PEER, &file.display().to_string(), "440", Some(&talk))?;
    peer.wait_line(&cx, "MARK streaming", Duration::from_secs(60)).await?;
    talker_ready(&cx, perf4).await?;
    click_probe(&cx, &format!("stream-tile:{perf4}")).await?;
    wait_for(&cx, Duration::from_secs(15), "the first picture", move |cx| {
        crate::video_events::StreamStates::global(cx).read(cx).get(perf4).picture.is_some()
    })
    .await?;
    // perf4's join and stream sounds over, the stream's sound steady.
    cx.sleep(Duration::from_millis(2000)).await;

    let result = async {
        // 1. Ducked at the amount Settings set: the whole shape.
        let rec = talk_and_record(&cx, &sink, &talk, &wav).await?;
        let span = voice_span(&envelope(&rec, VOICE_HZ)).context("perf4's voice was never heard (talking with ducking on)")?;
        let (duck, ratio) = ducked(&rec, STREAM_A_HZ, span)?;
        cx.log(format_args!("perf4 talks, ducking at {first_amount} %: {}", duck.describe()));
        shape_holds(&duck, first_amount, "ducking at the Settings amount", &ratio)?;

        // 2. The stream menu's amount slider at 40 %: the engine gets it, the floor follows.
        let second_amount = in_stream_menu(&cx, async |cx| {
            let slider = wait_probe(cx, "stream-menu:ducking-amount").await?;
            log::warn!("selftest-mark: engine change");
            cx.click(point(slider.left() + gpui::px(7. + 0.4 * (f32::from(slider.size.width) - 14.)), slider.center().y))?;
            wait_for(cx, Duration::from_secs(3), "the menu's ducking amount at about 40 %", |cx| (38..=42).contains(&ducking(cx).1)).await?;
            Ok(expect_ducking(cx)?.1)
        })
        .await?;
        park_pointer(&cx)?;
        cx.sleep(Duration::from_millis(600)).await;
        let rec = talk_and_record(&cx, &sink, &talk, &wav).await?;
        let span = voice_span(&envelope(&rec, VOICE_HZ)).context("perf4's voice was never heard (the menu's amount)")?;
        let (duck, ratio) = ducked(&rec, STREAM_A_HZ, span)?;
        cx.log(format_args!("the menu's amount slider at {second_amount} %: {}", duck.describe()));
        shape_holds(&duck, second_amount, "ducking at the menu's amount", &ratio)?;

        // 3. Deafened: no voice, no ducking.
        click_probe(&cx, "dock-deafen").await?;
        wait_for(&cx, Duration::from_secs(5), "deafened", deafened).await?;
        cx.sleep(Duration::from_millis(600)).await;
        let rec = talk_and_record(&cx, &sink, &talk, &wav).await?;
        let voice = voice_span(&envelope(&rec, VOICE_HZ));
        ensure!(voice.is_none(), "deafened, perf4's voice was heard ({voice:?})");
        let low = not_ducked(&rec, STREAM_A_HZ, "deafened while perf4 talks")?;
        click_probe(&cx, "dock-deafen").await?;
        wait_for(&cx, Duration::from_secs(5), "undeafened", |cx| !deafened(cx)).await?;
        cx.log(format_args!("deafened, perf4 talks: its voice isn't heard, the stream stays (lowest {low:.2} of its level)"));

        // 4. perf4 muted for us: no voice, no ducking.
        cx.update(move |_, cx| actions::voice::toggle_local_mute(perf4, cx))?;
        wait_for(&cx, Duration::from_secs(3), "perf4 muted for us", move |cx| {
            decibell_model::live::voice::gain::locally_muted(model(cx).settings.read(cx).get(), perf4)
        })
        .await?;
        cx.sleep(Duration::from_millis(600)).await;
        let rec = talk_and_record(&cx, &sink, &talk, &wav).await?;
        let voice = voice_span(&envelope(&rec, VOICE_HZ));
        ensure!(voice.is_none(), "perf4 muted for us, its voice was heard ({voice:?})");
        let low = not_ducked(&rec, STREAM_A_HZ, "perf4 muted for us while it talks")?;
        cx.update(move |_, cx| actions::voice::toggle_local_mute(perf4, cx))?;
        wait_for(&cx, Duration::from_secs(3), "perf4 unmuted for us", move |cx| {
            !decibell_model::live::voice::gain::locally_muted(model(cx).settings.read(cx).get(), perf4)
        })
        .await?;
        cx.log(format_args!("perf4 muted for us, talking: not heard, the stream stays (lowest {low:.2})"));

        // 5. Ducking off by the stream menu's row (Settings → Audio, open now, would meter the
        // stream's sound on our input and never stop drawing): the voice is heard, the stream stays.
        in_stream_menu(&cx, async |cx| {
            log::warn!("selftest-mark: engine change");
            let row = wait_probe(cx, "stream-menu:ducking").await?;
            cx.click(row.center())?;
            wait_for(cx, Duration::from_secs(3), "the menu's row to switch ducking off", |cx| !ducking(cx).0).await?;
            expect_ducking(cx)?;
            Ok(())
        })
        .await?;
        park_pointer(&cx)?;
        cx.sleep(Duration::from_millis(600)).await;
        let rec = talk_and_record(&cx, &sink, &talk, &wav).await?;
        voice_span(&envelope(&rec, VOICE_HZ)).context("perf4's voice was never heard (ducking off)")?;
        let low = not_ducked(&rec, STREAM_A_HZ, "ducking off while perf4 talks")?;
        cx.log(format_args!("ducking off: perf4's voice is heard, the stream stays (lowest {low:.2})"));
        anyhow::Ok(())
    }
    .await;
    cx.update(|_, cx| {
        actions::voice::set_stream_ducking_enabled(false, cx);
        actions::voice::set_stream_ducking_amount(50, cx);
    })?;
    peer.cue("stop")?;
    let _ = peer.wait_line(&cx, "STREAM-STOPPED", Duration::from_secs(15)).await;
    result?;
    leave(&cx).await
}

// ── voice-ducking-two ───────────────────────────────────────────────────────────────────

async fn check_ducking_two(cx: TestCx) -> Result<()> {
    let (Some(sink), Ok(talk)) = (test_sink(), std::env::var(TALK_SINK_ENV)) else {
        cx.log("SKIP: the test's sinks aren't here (no pactl)");
        return Ok(());
    };
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    let dir = Profile::new("ducking")?;
    let wav = dir.0.join("voice.wav");
    write_wav(&wav, VOICE_HZ, VOICE_AMP, TALK_SECONDS)?;
    ready(&cx).await?;
    listen_only(&cx).await?;
    join(&cx, LOUNGE).await?;
    let (a, b) = (account_uid("perf4")?, account_uid("perf5")?);
    log::warn!("selftest-mark: engine change");
    cx.update(|_, cx| {
        actions::voice::set_stream_ducking_enabled(true, cx);
        actions::voice::set_stream_ducking_amount(80, cx);
    })?;
    wait_for(&cx, Duration::from_secs(3), "ducking on at 80 %", |cx| ducking(cx) == (true, 80)).await?;
    expect_ducking(&cx)?;
    let path = file.display().to_string();
    let pa = streamer("perf4", &path, "440", Some(&talk))?;
    let pb = streamer("perf5", &path, "700", None)?;
    pa.wait_line(&cx, "MARK streaming", Duration::from_secs(60)).await?;
    pb.wait_line(&cx, "MARK streaming", Duration::from_secs(60)).await?;
    talker_ready(&cx, a).await?;
    // Both watched (the grid), the stream volume at 60 %: the two tones and the voice together stay
    // under the output's soft limiter, so each tone's level is the ducker's alone.
    cx.update(move |_, cx| {
        actions::voice::watch_stream_too(a, cx);
        actions::voice::watch_stream_too(b, cx);
        VoiceUi::global(cx).update(cx, |u, cx| u.set_stream_volume(60, cx));
    })?;
    let both = move |cx: &mut App| {
        let w = model(cx).live.voice.watching.read(cx);
        w.list().contains(&a) && w.list().contains(&b)
    };
    wait_for(&cx, Duration::from_secs(10), "both streams watched", both).await?;
    wait_for(&cx, Duration::from_secs(15), "both streams' first pictures", move |cx| {
        let states = crate::video_events::StreamStates::global(cx).read(cx);
        states.get(a).picture.is_some() && states.get(b).picture.is_some()
    })
    .await?;
    cx.sleep(Duration::from_millis(2000)).await;

    let result = async {
        let rec = talk_and_record(&cx, &sink, &talk, &wav).await?;
        let span = voice_span(&envelope(&rec, VOICE_HZ)).context("perf4's voice was never heard")?;
        let (da, ra) = ducked(&rec, STREAM_A_HZ, span)?;
        let (db, rb) = ducked(&rec, STREAM_B_HZ, span)?;
        cx.log(format_args!("two streams, perf4 talks, ducking at 80 %: perf4's 440 Hz tone {}", da.describe()));
        cx.log(format_args!("                                          perf5's 700 Hz tone {}", db.describe()));
        shape_holds(&da, 80, "perf4's stream", &ra)?;
        shape_holds(&db, 80, "perf5's stream", &rb)?;
        ensure!((da.floor - db.floor).abs() <= 0.05, "the two tones duck to different floors ({:.2} and {:.2})", da.floor, db.floor);
        for (what, x, y) in [
            ("start down", da.drop_start, db.drop_start),
            ("reach the floor", da.floor_reached, db.floor_reached),
            ("start back up", da.rise_start, db.rise_start),
            ("get back", da.back, db.back),
        ] {
            ensure!((x - y).abs() <= 0.015, "the two tones {what} {:.0} ms apart: not one envelope", (x - y).abs() * 1000.);
        }
        cx.log("both tones drop to the same floor and come back at the same moments (within one 5 ms step): one envelope for the mix");
        anyhow::Ok(())
    }
    .await;
    cx.update(|_, cx| {
        actions::voice::set_stream_ducking_enabled(false, cx);
        actions::voice::set_stream_ducking_amount(50, cx);
        VoiceUi::global(cx).update(cx, |u, cx| u.set_stream_volume(100, cx));
    })?;
    pa.cue("stop")?;
    pb.cue("stop")?;
    let _ = pa.wait_line(&cx, "STREAM-STOPPED", Duration::from_secs(15)).await;
    let _ = pb.wait_line(&cx, "STREAM-STOPPED", Duration::from_secs(15)).await;
    result?;
    leave(&cx).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(hz: f64, amplitude: f32, seconds: f64) -> Vec<f32> {
        let step = std::f64::consts::TAU * hz / RATE as f64;
        (0..(RATE as f64 * seconds) as usize).map(|i| amplitude * (step * i as f64).sin() as f32).collect()
    }

    #[test]
    fn the_envelope_reads_each_tone_level_and_leaves_the_others_out() {
        let mut mix = sine(STREAM_A_HZ, 0.3, 1.);
        for (m, (b, v)) in mix.iter_mut().zip(sine(STREAM_B_HZ, 0.2, 1.).into_iter().zip(sine(VOICE_HZ, 0.25, 1.))) {
            *m += b + v;
        }
        for (hz, want) in [(STREAM_A_HZ, 0.3), (STREAM_B_HZ, 0.2), (VOICE_HZ, 0.25)] {
            let env = envelope(&mix, hz);
            for (i, level) in env.iter().enumerate() {
                assert!((level - want).abs() < 0.01, "{hz} Hz window {i}: {level} (want {want})");
            }
        }
    }

    /// A tone ducked by the documented steps (as the core's `StreamDucker` ramps it: linearly
    /// across each 20 ms) reads back with the shape `shape_holds` asks for.
    #[test]
    fn a_documented_duck_is_measured_as_one() {
        let amount = 80u8;
        let floor = perceptual_duck_floor(amount);
        let total = RATE * 4;
        let (voice_on, voice_off) = (RATE, RATE + RATE * 6 / 5);
        // The ducker's gain per 20 ms frame: down a third per frame from 60 ms after the voice is
        // heard, held until 600 ms after it ends, then up a sixteenth per frame.
        let frame = RATE / 50;
        let mut gains = vec![1f32; total / frame + 1];
        let mut g = 1f32;
        for (f, gain) in gains.iter_mut().enumerate() {
            let t = f * frame;
            let target = if t >= voice_on + frame * 3 && t < voice_off + frame * 30 { floor } else { 1. };
            g = if target < g { (g - 1. / 3.).max(target) } else { (g + 1. / 16.).min(target) };
            *gain = g;
        }
        let tone = sine(STREAM_A_HZ, 0.3, 4.);
        let voice = sine(VOICE_HZ, 0.25, 4.);
        let rec: Vec<f32> = (0..total)
            .map(|i| {
                let f = i / frame;
                let from = if f == 0 { 1. } else { gains[f - 1] };
                let to = gains[f];
                let gain = from + (to - from) * ((i % frame) + 1) as f32 / frame as f32;
                tone[i] * gain + if (voice_on..voice_off).contains(&i) { voice[i] } else { 0. }
            })
            .collect();
        let span = voice_span(&envelope(&rec, VOICE_HZ)).expect("the voice");
        let (duck, ratio) = ducked(&rec, STREAM_A_HZ, span).expect("a duck");
        shape_holds(&duck, amount, "the reference duck", &ratio).unwrap_or_else(|e| panic!("{e:#}: {}", duck.describe()));
        // And one that holds too short is caught.
        let mut short = duck.clone();
        short.rise_start = short.offset + 0.2;
        assert!(shape_holds(&short, amount, "a short hold", &ratio).is_err());
        // Not ducked at all: caught by `not_ducked`'s counterpart.
        let flat: Vec<f32> = tone.iter().zip(&voice).enumerate().map(|(i, (t, v))| t + if (voice_on..voice_off).contains(&i) { *v } else { 0. }).collect();
        assert!(not_ducked(&flat, STREAM_A_HZ, "flat").is_ok());
        assert!(not_ducked(&rec, STREAM_A_HZ, "ducked").is_err());
    }
}
