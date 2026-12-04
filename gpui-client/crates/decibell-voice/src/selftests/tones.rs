//! What the indicator and gate self-tests (audit 2, the voice UI's part B) hear and play: a
//! **microphone** that is a second null sink of the parent's (the app records its monitor, so a
//! tone played there is someone talking), tones written as WAV files and played into it by
//! `pw-play`, and what plays on a sink read back from its monitor by `parec`. Every process here
//! is the app's own child (the parent's guard sees it, on the test's sinks only) and is killed by
//! its pid; the parent unloads the sinks after the app has gone.

use super::*;

/// The parent's second null sink, the microphone of these tests (its monitor is the app's input).
pub(super) const MIC_SINK_ENV: &str = "DECIBELL_TEST_MIC_SINK";

pub(super) fn mic_sink() -> Option<String> {
    std::env::var(MIC_SINK_ENV).ok().filter(|s| !s.is_empty())
}

/// The tools these tests play and record with, or the first one missing.
fn missing_tool() -> Option<&'static str> {
    let have = |program: &str| Command::new(program).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    ["pw-play", "parec"].into_iter().find(|p| !have(p))
}

/// [`parent_env`] with a microphone: a null sink of this process's named to the child in
/// [`MIC_SINK_ENV`], unloaded after the child has gone (with the guard on, as every voice test).
pub(super) async fn parent_with_mic(cx: TestCx, name: &'static str, account: &str, mut extra: Vec<(String, String)>) -> Result<()> {
    if let Some(tool) = missing_tool() {
        cx.log(format_args!("SKIP: {tool} is missing (the tests' microphone is a tone it plays or reads)"));
        return Ok(());
    }
    let mic = match test_audio::NullSink::load("-mic") {
        Ok(sink) => sink,
        Err(e) => {
            cx.log(format_args!("SKIP: no null sink for the microphone ({e:#})"));
            return Ok(());
        }
    };
    cx.log(format_args!("microphone: null sink {} (module {})", mic.name(), mic.module()));
    extra.push((MIC_SINK_ENV.to_string(), mic.name().to_string()));
    let result = parent_env(cx.clone(), name, account, extra).await;
    let unloaded = mic.unload();
    result?;
    unloaded
}

/// The session's input is the microphone sink's monitor, its output stays the parent's sink (so
/// nothing the app plays reaches its own input), and echo cancellation is off (no reference stream
/// is opened at all). Saved before a session starts; a running one moves at once.
pub(super) fn use_mic(cx: &TestCx, mic: &str) -> Result<()> {
    let monitor = format!("{mic}.monitor");
    cx.update(move |_, cx| {
        actions::voice::set_aec_enabled(false, cx);
        actions::voice::set_input_device(Some(monitor), cx);
    })
}

/// The session's streams as [`use_mic`] puts them: playing on the parent's sink, recording the
/// microphone's monitor (nothing else of ours open).
pub(super) async fn session_on_mic(cx: &TestCx, what: &str, mic: &str) -> Result<()> {
    let out = test_sink().context("no test sink")?;
    wait_streams(cx, what, &[out.as_str()], &[format!("{mic}.monitor").as_str()]).await?;
    Ok(())
}

/// [`join`] with the microphone: the sidebar's channel clicked, in it with MLS ready, the session's
/// streams on the parent's sink and the microphone's monitor.
pub(super) async fn join_with_mic(cx: &TestCx, channel: &str, mic: &str) -> Result<()> {
    click_probe(cx, &format!("voice:{channel}")).await?;
    let ch = channel.to_string();
    let t = wait_for(cx, Duration::from_secs(20), "the voice session with MLS ready", move |cx| {
        let s = model(cx).live.voice.session.read(cx);
        s.is_connected_to(daily_gaming(), &ch) && s.e2ee.as_ref().is_some_and(|e| e.phase == VoiceE2eePhase::Ready)
    })
    .await?;
    cx.log(format_args!("in {channel}, MLS ready after {} ms", t.as_millis()));
    session_on_mic(cx, "in the voice session", mic).await
}

/// Muted and not deafened: where the muted-speech detector listens. Undeafened first, then muted
/// if that unmuted us: `ready` fires its mute and deafen together, and when the deafen lands first
/// the core keeps "not muted before deafening", so undeafening unmutes too.
pub(super) async fn muted_not_deafened(cx: &TestCx) -> Result<()> {
    cx.update(|_, cx| actions::voice::set_deafen(false, cx))?;
    wait_for(cx, Duration::from_secs(5), "undeafened", |cx| !model(cx).live.voice.session.read(cx).deafened).await?;
    if !cx.update(|_, cx| model(cx).live.voice.session.read(cx).muted)? {
        cx.update(|_, cx| actions::voice::set_mute(true, cx))?;
    }
    wait_for(cx, Duration::from_secs(5), "muted, not deafened", |cx| {
        let s = model(cx).live.voice.session.read(cx);
        s.muted && !s.deafened
    })
    .await?;
    Ok(())
}

/// A sine (clipped at full scale when `amplitude` > 1) of `hz`, 48 kHz mono 16-bit.
fn write_tone(path: &std::path::Path, hz: f64, amplitude: f64, seconds: f64) -> Result<()> {
    const RATE: u32 = 48_000;
    let samples = (RATE as f64 * seconds) as u32;
    let mut bytes = Vec::with_capacity(44 + samples as usize * 2);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + samples * 2).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(samples * 2).to_le_bytes());
    let step = std::f64::consts::TAU * hz / RATE as f64;
    for i in 0..samples {
        let v = (amplitude * (step * i as f64).sin()).clamp(-1., 1.);
        bytes.extend_from_slice(&((v * 32767.).round() as i16).to_le_bytes());
    }
    std::fs::write(path, bytes)?;
    Ok(())
}

/// A tone playing into a sink (`pw-play`, a child of this process), stopped when dropped.
pub(super) struct Tone {
    child: Child,
    started: Instant,
    _dir: Profile,
}

impl Tone {
    /// `amplitude` 1 is full scale; above it the sine is clipped flat at full scale.
    pub(super) fn play(sink: &str, hz: f64, amplitude: f64, seconds: f64) -> Result<Tone> {
        let dir = Profile::new("tone")?;
        let wav = dir.0.join("tone.wav");
        write_tone(&wav, hz, amplitude, seconds)?;
        let props = format!("{{ node.name = \"decibell-test-tone-{}\" }}", std::process::id());
        let child = Command::new("pw-play")
            .args(["--target", sink, "-P", &props])
            .arg(&wav)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("starting a tone (pw-play)")?;
        Ok(Tone { child, started: Instant::now(), _dir: dir })
    }

    pub(super) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What plays on a sink from now on, read from its monitor by `parec` (48 kHz mono 16-bit).
pub(super) struct Recorder {
    child: Child,
    reader: Option<std::thread::JoinHandle<Vec<u8>>>,
}

pub(super) const RATE: usize = 48_000;

impl Recorder {
    pub(super) fn start(sink: &str) -> Result<Recorder> {
        let mut child = Command::new("parec")
            .args(["--device", &format!("{sink}.monitor"), "--format=s16le", "--rate=48000", "--channels=1", "--raw", "--latency-msec=20"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("running parec")?;
        let mut stdout = child.stdout.take().expect("piped");
        let reader = std::thread::Builder::new().name("voice-test-parec".into()).spawn(move || {
            let mut bytes = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stdout, &mut bytes);
            bytes
        })?;
        Ok(Recorder { child, reader: Some(reader) })
    }

    /// Stops recording; the samples, as fractions of full scale.
    pub(super) fn finish(mut self) -> Vec<f32> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let bytes = self.reader.take().and_then(|r| r.join().ok()).unwrap_or_default();
        bytes.as_chunks::<2>().0.iter().map(|s| i16::from_le_bytes(*s) as f32 / 32768.).collect()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A stretch of sound in a recording: samples `start..end`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Burst {
    pub start: usize,
    pub end: usize,
}

impl Burst {
    pub(super) fn ms(&self) -> f64 {
        (self.end - self.start) as f64 * 1000. / RATE as f64
    }

    pub(super) fn at_ms(&self) -> f64 {
        self.start as f64 * 1000. / RATE as f64
    }
}

/// The separate sounds in `samples`: runs above `floor` (fraction of full scale), a gap of
/// 20 ms or more between two.
pub(super) fn bursts(samples: &[f32], floor: f32) -> Vec<Burst> {
    let gap = RATE / 50;
    let mut out: Vec<Burst> = Vec::new();
    for (i, s) in samples.iter().enumerate() {
        if s.abs() < floor {
            continue;
        }
        match out.last_mut() {
            Some(b) if i - b.end <= gap => b.end = i + 1,
            _ => out.push(Burst { start: i, end: i + 1 }),
        }
    }
    out
}

/// The frequency (Hz) of the first and of the second half of a burst's loud part (where it is
/// above a quarter of its peak): a rising chirp reads low then high. From the zero crossings, each
/// placed between its two samples by linear interpolation (a 34 ms chirp has some 17 crossings per
/// half: counting them alone would be ±45 Hz).
pub(super) fn sweep(samples: &[f32], burst: Burst) -> (f64, f64) {
    let part = &samples[burst.start..burst.end];
    let peak = part.iter().fold(0f32, |m, s| m.max(s.abs()));
    let loud: Vec<usize> = part.iter().enumerate().filter(|(_, s)| s.abs() >= peak / 4.).map(|(i, _)| i).collect();
    let (Some(&a), Some(&b)) = (loud.first(), loud.last()) else { return (0., 0.) };
    let core = &part[a..=b];
    let crossings: Vec<f64> = core
        .windows(2)
        .enumerate()
        .filter(|(_, w)| (w[0] < 0.) != (w[1] < 0.))
        .map(|(i, w)| i as f64 + (w[0] / (w[0] - w[1])) as f64)
        .collect();
    let freq = |c: &[f64]| match (c.first(), c.last()) {
        (Some(first), Some(last)) if c.len() >= 3 && last > first => (c.len() - 1) as f64 / 2. / ((last - first) / RATE as f64),
        _ => 0.,
    };
    let half = crossings.len() / 2;
    (freq(&crossings[..half]), freq(&crossings[half..]))
}
