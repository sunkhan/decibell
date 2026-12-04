//! Sounds a self-test plays into a null sink of its own (`test_audio::NullSink`), and what it reads
//! back from a sink's monitor, measured: never by ear, never on the desktop's devices.
//!
//! - [`write_wav`]: 48 kHz 16-bit PCM, one or two channels, from samples in −1 … 1.
//! - [`Player`]: `pw-play` of such a file into one sink, its PipeWire node named as the test's, killed
//!   by its pid when dropped (a process of the caller's, so the voice tests' stream guard sees it).
//! - [`record`]: `parec` of a sink's monitor for a while, both channels kept apart.
//! - [`tone_power`]: one frequency's level in a channel (Goertzel), to tell tones apart per ear.
//! - [`speech`] / [`keyboard`]: synthetic speech and typing, the material the core's own tests of
//!   automatic sensitivity use (`crates/decibell-core/src/media/voice_test_support.rs`,
//!   `auto_sensitivity_tests.rs`: copied, the repository has no speech fixture).

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};

pub const RATE: u32 = 48_000;

/// A WAV file of `channels` interleaved channels at [`RATE`].
pub fn write_wav(path: &Path, channels: u16, samples: &[f32]) -> Result<()> {
    let data = (samples.len() * 2) as u32;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 2 * channels as u32).to_le_bytes());
    bytes.extend_from_slice(&(2 * channels).to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    for s in samples {
        bytes.extend_from_slice(&((s.clamp(-1., 1.) * 32767.) as i16).to_le_bytes());
    }
    std::fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
}

/// A sine of `hz` at `amplitude` (full scale 1) for `seconds`, one channel.
pub fn sine(hz: f32, amplitude: f32, seconds: f32) -> Vec<f32> {
    let n = (RATE as f32 * seconds) as usize;
    let step = std::f64::consts::TAU * hz as f64 / RATE as f64;
    (0..n).map(|i| (amplitude as f64 * (step * i as f64).sin()) as f32).collect()
}

/// [`sine`] with its level swinging ±25 % three times a second, as syllables do: a talker's
/// test signal. A steady tone is coded as background noise by the voice encoder (Opus with DTX)
/// after about a second, and the listener then hears comfort noise, not the tone (audit 2, C-45;
/// `decibell-core`'s `a_steady_tone_is_coded_as_background_noise`).
pub fn speechlike_sine(hz: f32, amplitude: f32, seconds: f32) -> Vec<f32> {
    let n = (RATE as f32 * seconds) as usize;
    let step = std::f64::consts::TAU * hz as f64 / RATE as f64;
    let swing = std::f64::consts::TAU * 3.0 / RATE as f64;
    (0..n).map(|i| (amplitude as f64 * (0.75 + 0.25 * (swing * i as f64).sin()) * (step * i as f64).sin()) as f32).collect()
}

/// Two channels interleaved.
pub fn stereo(left: &[f32], right: &[f32]) -> Vec<f32> {
    left.iter().zip(right).flat_map(|(l, r)| [*l, *r]).collect()
}

/// `pw-play` of a WAV into `sink`, killed (by its pid) when dropped.
pub struct Player {
    child: Child,
}

impl Player {
    /// Starts playing `wav` into `sink`, the node named `decibell-test-<identity>-<pid>`.
    pub fn start(wav: &Path, sink: &str, identity: &str) -> Result<Player> {
        let props = format!(
            "{{ application.name = \"{identity}\", node.name = \"decibell-test-{identity}-{}\" }}",
            std::process::id()
        );
        let child = Command::new("pw-play")
            .args(["--target", sink, "-P", &props])
            .arg(wav)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("starting pw-play")?;
        Ok(Player { child })
    }

    /// Whether it still plays (a file plays once).
    pub fn playing(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Whether `pw-play` and `parec` are here.
pub fn tools_present() -> bool {
    ["pw-play", "parec"].iter().all(|tool| {
        Command::new(tool).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    })
}

/// A recording of a sink's monitor: both channels, apart.
#[derive(Debug, Clone, Default)]
pub struct Recording {
    pub left: Vec<f32>,
    pub right: Vec<f32>,
}

impl Recording {
    /// The rms of a channel, dBFS (−120 for silence).
    pub fn rms_db(channel: &[f32]) -> f32 {
        let mean = channel.iter().map(|v| v * v).sum::<f32>() / channel.len().max(1) as f32;
        10. * mean.max(1e-12).log10()
    }

    /// The left channel's rms over the right's, dB.
    pub fn balance_db(&self) -> f32 {
        Self::rms_db(&self.left) - Self::rms_db(&self.right)
    }
}

/// `parec` of `<sink>.monitor` for `duration` (plus 300 ms dropped at the start, the recorder
/// starting), 48 kHz, two channels kept apart. Blocks the calling thread: run it off the UI thread.
pub fn record(sink: &str, duration: Duration) -> Result<Recording> {
    use std::io::Read as _;
    let mut child = Command::new("parec")
        .args(["--device", &format!("{sink}.monitor"), "--format=s16le", "--rate=48000", "--channels=2", "--raw", "--latency-msec=40"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("running parec")?;
    // Read as it records: a pipe holds 64 KiB (a third of a second of this), after which parec
    // would wait.
    let mut stdout = child.stdout.take().context("parec's output")?;
    let reader = std::thread::Builder::new().name("test-parec".into()).spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    })?;
    std::thread::sleep(duration + Duration::from_millis(300));
    let _ = child.kill();
    let _ = child.wait();
    let bytes = reader.join().unwrap_or_default();
    let frames: Vec<[f32; 2]> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|f| [i16::from_le_bytes([f[0], f[1]]) as f32 / 32768., i16::from_le_bytes([f[2], f[3]]) as f32 / 32768.])
        .collect();
    let skip = (RATE as f32 * 0.3) as usize;
    ensure!(frames.len() > skip + RATE as usize / 10, "parec read only {} frames from {sink}.monitor", frames.len());
    let kept = &frames[skip..];
    Ok(Recording { left: kept.iter().map(|f| f[0]).collect(), right: kept.iter().map(|f| f[1]).collect() })
}

/// The level of `hz` in `channel` (Goertzel over the whole of it), as the amplitude of a sine of
/// that frequency would read (full scale 1).
pub fn tone_power(channel: &[f32], hz: f32) -> f32 {
    let n = channel.len().max(1);
    let w = std::f64::consts::TAU * hz as f64 / RATE as f64;
    let coeff = 2. * w.cos();
    let (mut s1, mut s2) = (0f64, 0f64);
    for &x in channel {
        let s = x as f64 + coeff * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    (2. * power.max(0.).sqrt() / n as f64) as f32
}

/// Amplitude as dBFS (−120 for none).
pub fn db(amplitude: f32) -> f32 {
    20. * amplitude.max(1e-6).log10()
}

// ── Speech and typing (the core's test material) ────────────────────────────────────────

/// Speech-like material at 48 kHz: a glottal pulse train whose pitch follows an intonation contour
/// (about 105–185 Hz), its spectral tilt, three formant resonators gliding between vowels every
/// 150 ms, a syllable envelope (about four a second) and a breath of aspiration noise; silent
/// where `pause` says (seconds in). Voiced speech sits near `level_dbfs` rms.
pub fn speech(len: usize, seed: u32, level_dbfs: f64, pause: &dyn Fn(f64) -> bool) -> Vec<f32> {
    const FS: f64 = 48_000.0;
    const VOWELS: [(f64, f64, f64); 6] = [
        (730.0, 1_090.0, 2_440.0),
        (270.0, 2_290.0, 3_010.0),
        (530.0, 1_840.0, 2_480.0),
        (300.0, 870.0, 2_240.0),
        (660.0, 1_720.0, 2_410.0),
        (440.0, 1_020.0, 2_240.0),
    ];
    let tau = 2.0 * std::f64::consts::PI;
    let mut rng = seed.wrapping_mul(0x9E37_79B9) | 1;
    let mut noise = move || {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        rng as f64 / u32::MAX as f64 * 2.0 - 1.0
    };
    let mut phase = 0.0f64;
    let (mut tilt1, mut tilt2) = (0.0f64, 0.0f64);
    let mut res = [[0.0f64; 2]; 3];
    let mut out = Vec::with_capacity(len);
    for n in 0..len {
        let t = n as f64 / FS;
        let f0 = 145.0 + 30.0 * (tau * 0.7 * t + seed as f64).sin() + 10.0 * (tau * 2.3 * t).sin();
        phase += f0 / FS;
        let mut x = 0.0;
        if phase >= 1.0 {
            phase -= 1.0;
            x = 1.0;
        }
        tilt1 += 0.15 * (x - tilt1);
        tilt2 += 0.15 * (tilt1 - tilt2);
        let src = tilt2 * 6.0 + 0.004 * noise();
        let slot = (t / 0.15) as usize + seed as usize;
        let into = ((t % 0.15) / 0.03).min(1.0);
        let (a, b) = (VOWELS[(slot + 5) % 6], VOWELS[slot % 6]);
        let formants = [a.0 + (b.0 - a.0) * into, a.1 + (b.1 - a.1) * into, a.2 + (b.2 - a.2) * into];
        let mut y = src;
        for (k, f) in formants.iter().enumerate() {
            let bw = [90.0, 110.0, 160.0][k];
            let r = (-std::f64::consts::PI * bw / FS).exp();
            let a1 = 2.0 * r * (tau * f / FS).cos();
            let a2 = -r * r;
            let v = (1.0 - r) * y + a1 * res[k][0] + a2 * res[k][1];
            res[k][1] = res[k][0];
            res[k][0] = v;
            y = v;
        }
        let syllable = (tau * 3.7 * t).sin().abs().powf(0.6);
        let env = if pause(t) { 0.0 } else { 0.25 + 0.75 * syllable };
        out.push(y * env);
    }
    let voiced: Vec<f64> = out.iter().copied().filter(|v| v.abs() > 1e-9).collect();
    let rms = (voiced.iter().map(|v| v * v).sum::<f64>() / voiced.len().max(1) as f64).sqrt();
    let g = 10f64.powf(level_dbfs / 20.0) / rms.max(1e-12);
    out.into_iter().map(|v| (v * g) as f32).collect()
}

/// Deterministic white noise in [-1, 1).
fn white(len: usize, seed: u32) -> Vec<f32> {
    let mut s = seed.wrapping_mul(0x85EB_CA6B) | 1;
    (0..len)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            (s as f64 / u32::MAX as f64 * 2.0 - 1.0) as f32
        })
        .collect()
}

/// Typing: 2.5 ms clicks (a noise burst and a 2.4 kHz knock, both decaying) at `peak` (full scale
/// 1), 110–260 ms apart. The core's tests keep typing at −24 dBFS peaks (`0.06`) out of the
/// automatic gate with either suppressor.
pub fn keyboard(len: usize, peak: f32) -> Vec<f32> {
    let fs = RATE as usize;
    let noise = white(len, 7);
    let mut out = vec![0.0f32; len];
    let mut at = 0usize;
    let mut k = 0u32;
    while at < len {
        for i in 0..(fs / 400).min(len - at) {
            let t = i as f32 / fs as f32;
            let env = (-t / 0.000_6).exp();
            out[at + i] = peak * env * (0.7 * noise[at + i] + 0.3 * (2.0 * std::f32::consts::PI * 2_400.0 * t).sin());
        }
        k = k.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        at += fs * (110 + (k >> 16) as usize % 150) / 1_000;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goertzel_reads_a_sines_amplitude_and_not_its_neighbour() {
        let x = sine(440., 0.25, 0.5);
        assert!((tone_power(&x, 440.) - 0.25).abs() < 0.01, "{}", tone_power(&x, 440.));
        assert!(tone_power(&x, 660.) < 0.005, "{}", tone_power(&x, 660.));
        let both = stereo(&sine(440., 0.3, 0.1), &sine(660., 0.3, 0.1));
        assert_eq!(both.len(), 2 * 4_800);
        assert!((both[2] - sine(440., 0.3, 0.1)[1]).abs() < 1e-6);
    }

    #[test]
    fn a_wav_has_its_header_and_samples() {
        let dir = std::env::temp_dir().join(format!("decibell-test-signals-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.wav");
        write_wav(&path, 2, &[0.5, -0.5, 1.0, -1.0]).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 2);
        assert_eq!(bytes.len(), 44 + 8);
        assert_eq!(i16::from_le_bytes([bytes[44], bytes[45]]), 16383);
        assert_eq!(i16::from_le_bytes([bytes[50], bytes[51]]), -32767);
    }

    #[test]
    fn the_material_is_at_its_levels() {
        let talk = speech(RATE as usize * 2, 4, -24.0, &|_| false);
        let rms = Recording::rms_db(&talk);
        assert!((-30. ..-20.).contains(&rms), "speech at {rms:.1} dBFS");
        let keys = keyboard(RATE as usize * 2, 0.06);
        let peak = keys.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak <= 0.06 && peak > 0.03, "typing peaks at {peak}");
    }
}
