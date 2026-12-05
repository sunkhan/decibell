//! What the 44.1 kHz streams cost (audit 2, the stream-rate question).
//!
//! Until decision a10 (2026-12-05), on Linux the engine opened every stream
//! (the voice output, the stream output, the microphone) through ALSA's
//! `pulse` plugin with cpal's default configuration, and cpal's ALSA host
//! picked 44,100 Hz whenever the device's range held it (`host/alsa/mod.rs`,
//! `default_config`: `HZ_44100`), which the plugin's always did. PipeWire's
//! nodes run at 48 kHz, so every voice was resampled twice on the way out
//! (the engine's 48 → 44.1, the sound server's 44.1 → 48) and the microphone
//! twice on the way in. With a10, Linux streams ask for 48 kHz whenever the
//! device's range holds it (`audio_device::at_voice_rate`). The 44.1 kHz path
//! and this measurement stand for devices without 48 kHz and for Windows
//! devices whose mix format (`GetMixFormat`) is 44.1 kHz.
//!
//! Measured here: a tone at -6 dBFS through the engine's resampler
//! (`make_sinc_resampler`, as a peer's ring uses it) 48 → 44.1 kHz and back
//! (the same resampler standing in for the server's), its signal-to-noise
//! ratio after the round trip; and the engine's half's cost per second of audio.

use rubato::Resampler;

use super::audio_device::make_sinc_resampler;

/// `x` through a fresh resampler `from` → `to`, in 480-frame output chunks
/// (as the peers' rings), zero-padded at the end.
fn resample(x: &[f64], from: u32, to: u32) -> Vec<f64> {
    let mut r = make_sinc_resampler(from, to, 480, 1);
    let mut out = Vec::new();
    let mut at = 0;
    let mut buf = r.output_buffer_allocate(true);
    while at < x.len() {
        let need = r.input_frames_next();
        let mut chunk: Vec<f64> = x[at..(at + need).min(x.len())].to_vec();
        chunk.resize(need, 0.0);
        let (_, n) = r.process_into_buffer(&[&chunk], &mut buf, None).unwrap();
        out.extend_from_slice(&buf[0][..n]);
        at += need;
    }
    out
}

/// The tone's power and what else is there (noise and distortion), by a
/// least-squares fit of a sine at `hz` over `y` at `rate`.
fn snr_db(y: &[f64], hz: f64, rate: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * hz / rate;
    let (mut ss, mut sc, mut cc, mut ys, mut yc) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (n, &v) in y.iter().enumerate() {
        let (s, c) = (w * n as f64).sin_cos();
        ss += s * s;
        sc += s * c;
        cc += c * c;
        ys += v * s;
        yc += v * c;
    }
    let det = ss * cc - sc * sc;
    let (a, b) = ((ys * cc - yc * sc) / det, (yc * ss - ys * sc) / det);
    let (mut sig, mut res) = (0.0, 0.0);
    for (n, &v) in y.iter().enumerate() {
        let (s, c) = (w * n as f64).sin_cos();
        let fit = a * s + b * c;
        sig += fit * fit;
        res += (v - fit) * (v - fit);
    }
    10.0 * (sig / res.max(1e-30)).log10()
}

#[test]
fn what_the_44_1_khz_round_trip_costs() {
    let mut worst_speech = f64::MAX;
    for hz in [100.0, 440.0, 1_000.0, 3_000.0, 6_000.0, 10_000.0, 15_000.0, 18_000.0, 20_000.0] {
        let x: Vec<f64> = (0..96_000).map(|n| 0.5 * (2.0 * std::f64::consts::PI * hz * n as f64 / 48_000.0).sin()).collect();
        let down = resample(&x, 48_000, 44_100);
        let back = resample(&down, 44_100, 48_000);
        // Away from both ends' transients.
        let snr = snr_db(&back[12_000..84_000], hz, 48_000.0);
        let one_way = snr_db(&down[11_025..77_175], hz, 44_100.0);
        println!("{hz:6.0} Hz: 48 → 44.1 kHz {one_way:5.1} dB, there and back {snr:5.1} dB");
        if hz <= 8_000.0 {
            worst_speech = worst_speech.min(snr);
        }
    }
    println!("speech band (≤ 8 kHz): the round trip at worst {worst_speech:.1} dB");
    assert!(worst_speech > 60.0, "the round trip costs more than measured ({worst_speech:.1} dB)");

    // The engine's half's cost: a minute of mono, and of stereo (a spatialized
    // or Studio peer), in 20 ms frames as the drain pushes them.
    for channels in [1usize, 2] {
        let mut r = make_sinc_resampler(48_000, 44_100, 480, channels);
        let mut buf = r.output_buffer_allocate(true);
        let frame: Vec<f64> = (0..960).map(|n| (n as f64 * 0.01).sin() * 0.3).collect();
        let mut acc: Vec<Vec<f64>> = vec![Vec::new(); channels];
        let started = std::time::Instant::now();
        for _ in 0..3_000 {
            for a in acc.iter_mut() {
                a.extend_from_slice(&frame);
            }
            while acc[0].len() >= r.input_frames_next() {
                let need = r.input_frames_next();
                let chunks: Vec<Vec<f64>> = acc.iter_mut().map(|a| a.drain(..need).collect()).collect();
                let _ = r.process_into_buffer(&chunks, &mut buf, None).unwrap();
            }
        }
        let per_second = started.elapsed() / 60;
        println!("48 → 44.1 kHz, {channels} channel(s): {:.0} µs per second of audio ({:.2} % of a core)", per_second.as_secs_f64() * 1e6, per_second.as_secs_f64() * 100.0);
    }
}
