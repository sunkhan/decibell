#!/usr/bin/env python3
"""
Generate Decibell's native Velvet Rhodes UI & notification sounds (48 kHz, 16-bit mono PCM WAV).

Pure NumPy — zero external audio dependencies.
Run from repo root or anywhere:
    python gpui-client/tools/gen-sounds.py
"""

from __future__ import annotations

import math
import wave
from pathlib import Path

import numpy as np

SR = 48_000  # Decibell's native voice/cue rate (zero resampling on WASAPI/PipeWire)

NOTE_SEMITONES = {
    "C": -9, "C#": -8, "Db": -8, "D": -7, "D#": -6, "Eb": -6,
    "E": -5, "F": -4, "F#": -3, "Gb": -3, "G": -2, "G#": -1,
    "Ab": -1, "A": 0, "A#": 1, "Bb": 1, "B": 2,
}


def note(name: str, cents: float = 0.0) -> float:
    if len(name) >= 3 and name[1] in ("#", "b"):
        pitch, octave = name[:2], int(name[2:])
    else:
        pitch, octave = name[0], int(name[1:])
    semi = NOTE_SEMITONES[pitch] + (octave - 4) * 12 + cents / 100.0
    return 440.0 * (2.0 ** (semi / 12.0))


def time_axis(duration: float) -> np.ndarray:
    n = max(1, int(round(duration * SR)))
    return np.arange(n, dtype=np.float64) / SR


def exp_env(
    n: int,
    attack_ms: float = 3.0,
    tau_ms: float = 80.0,
    tail_fade_ms: float = 12.0,
) -> np.ndarray:
    t = np.arange(n, dtype=np.float64) / SR
    att_s = max(attack_ms / 1000.0, 1.0 / SR)
    tau_s = max(tau_ms / 1000.0, 1.0 / SR)
    att = np.sin(0.5 * np.pi * np.clip(t / att_s, 0.0, 1.0)) ** 1.4
    dec = np.exp(-np.maximum(t - att_s * 0.5, 0.0) / tau_s)
    env = att * dec
    fo = min(n, max(1, int(round(tail_fade_ms * SR / 1000.0))))
    if fo > 1:
        env[-fo:] *= 0.5 * (1.0 + np.cos(np.pi * np.linspace(0.0, 1.0, fo)))
    env[-1] = 0.0
    return env


def fft_filter(
    sig: np.ndarray,
    lowcut: float | None = None,
    highcut: float | None = None,
    order: float = 2.0,
    band_center: float | None = None,
    band_q: float = 1.5,
) -> np.ndarray:
    n = len(sig)
    nfft = 1 << int(math.ceil(math.log2(max(n * 2, 256))))
    spec = np.fft.rfft(sig, n=nfft)
    freqs = np.fft.rfftfreq(nfft, d=1.0 / SR)
    gain = np.ones_like(freqs)
    if lowcut is not None and lowcut > 0:
        ratio = np.maximum(freqs, 1e-6) / lowcut
        gain *= 1.0 / np.sqrt(1.0 + ratio ** (-2.0 * order))
        gain[0] = 0.0
    if highcut is not None and highcut > 0:
        ratio = freqs / highcut
        gain *= 1.0 / np.sqrt(1.0 + ratio ** (2.0 * order))
    if band_center is not None and band_center > 0:
        f = np.maximum(freqs, 1e-6)
        bw = band_center / max(band_q, 0.1)
        gain *= 1.0 / np.sqrt(1.0 + ((f - band_center) / (0.5 * bw)) ** 2)
        gain[0] = 0.0
    return np.fft.irfft(spec * gain, n=nfft)[:n]


def fft_shelf(sig: np.ndarray, freq: float, gain_db: float, slope: float = 2.0) -> np.ndarray:
    n = len(sig)
    nfft = 1 << int(math.ceil(math.log2(max(n * 2, 256))))
    spec = np.fft.rfft(sig, n=nfft)
    freqs = np.fft.rfftfreq(nfft, d=1.0 / SR)
    g_lin = 10.0 ** (gain_db / 20.0)
    w = (freqs / freq) ** slope
    resp = (1.0 + g_lin * w) / (1.0 + w)
    return np.fft.irfft(spec * resp, n=nfft)[:n]


def soft_saturate(sig: np.ndarray, drive: float = 1.2) -> np.ndarray:
    if drive <= 1.0:
        return sig
    return np.tanh(sig * drive) / math.tanh(drive)


def make_room_ir(
    rt60_ms: float = 155.0,
    damping_hz: float = 3600.0,
    seed: int = 404,
    early_gain: float = 0.40,
) -> np.ndarray:
    rng = np.random.default_rng(seed)
    dur_s = max(0.08, (rt60_ms / 1000.0) * 1.45)
    n = int(round(dur_s * SR))
    t = np.arange(n, dtype=np.float64) / SR
    ir = np.zeros(n, dtype=np.float64)

    for idx, d_ms in enumerate([4.7, 8.3, 12.9, 18.1, 24.7, 31.3]):
        pos = int(round(d_ms * SR / 1000.0))
        if pos < n:
            ir[pos] += (1.0 if idx % 2 == 0 else -1.0) * early_gain * (0.72 ** idx)

    noise = rng.standard_normal(n)
    onset = np.clip((t - 0.005) / 0.012, 0.0, 1.0) ** 1.5
    tau_low = (rt60_ms / 1000.0) / 6.91
    tau_hi = tau_low * 0.42
    low_tail = fft_filter(noise, lowcut=140.0, highcut=damping_hz, order=2.0) * np.exp(-t / tau_low) * onset
    hi_tail = fft_filter(noise, lowcut=damping_hz * 0.7, highcut=9500.0, order=2.0) * np.exp(-t / tau_hi) * onset * 0.35
    ir += (low_tail + hi_tail) * 0.16
    energy = math.sqrt(float(np.sum(ir ** 2)) + 1e-12)
    ir /= max(energy, 1e-6)
    fo = min(n, int(0.015 * SR))
    ir[-fo:] *= 0.5 * (1.0 + np.cos(np.pi * np.linspace(0.0, 1.0, fo)))
    return ir


def apply_reverb(sig: np.ndarray, ir: np.ndarray, wet: float = 0.19, extra_tail_ms: float = 80.0) -> np.ndarray:
    if wet <= 0.0:
        return sig
    extra = int(round(extra_tail_ms * SR / 1000.0))
    out_len = len(sig) + extra
    nfft = 1 << int(math.ceil(math.log2(len(sig) + len(ir))))
    wet_sig = np.fft.irfft(np.fft.rfft(sig, n=nfft) * np.fft.rfft(ir, n=nfft), n=nfft)[:out_len]
    dry_padded = np.zeros(out_len, dtype=np.float64)
    dry_padded[: len(sig)] = sig
    return dry_padded * (1.0 - wet * 0.35) + wet_sig * wet


def place(events: list[tuple[float, np.ndarray]], pad_tail_ms: float = 20.0) -> np.ndarray:
    total = 1
    for start_s, sig in events:
        total = max(total, int(round(start_s * SR)) + len(sig))
    total += int(round(pad_tail_ms * SR / 1000.0))
    out = np.zeros(total, dtype=np.float64)
    for start_s, sig in events:
        idx = max(0, int(round(start_s * SR)))
        out[idx : idx + len(sig)] += sig
    return out


def mallet_transient(
    duration_ms: float = 14.0,
    center_hz: float = 1100.0,
    q: float = 1.4,
    thump_hz: float = 190.0,
    thump_amp: float = 0.18,
    seed: int = 1,
) -> np.ndarray:
    rng = np.random.default_rng(seed)
    n = max(16, int(round(duration_ms * SR / 1000.0)))
    t = np.arange(n, dtype=np.float64) / SR
    noise = rng.standard_normal(n)
    knock = fft_filter(noise, band_center=center_hz, band_q=q) * exp_env(n, attack_ms=0.6, tau_ms=3.2, tail_fade_ms=3.0)
    knock /= float(np.max(np.abs(knock))) + 1e-9
    body = np.sin(2.0 * np.pi * thump_hz * t) * exp_env(n, attack_ms=0.8, tau_ms=5.5, tail_fade_ms=3.0) * thump_amp
    return knock * 0.16 + body


def synth_rhodes(
    freq: float,
    duration: float = 0.36,
    tau_ms: float = 115.0,
    bark: float = 0.45,
    tine: float = 0.35,
    seed: int = 40,
) -> np.ndarray:
    t = time_axis(duration)
    n = len(t)
    bark_env = exp_env(n, attack_ms=1.5, tau_ms=26.0, tail_fade_ms=10.0)
    fm = np.sin(2.0 * np.pi * freq * t) * (0.42 * bark * bark_env)

    f_a = freq * (2.0 ** (1.3 / 1200.0))
    f_b = freq * (2.0 ** (-1.3 / 1200.0))
    env_main = exp_env(n, attack_ms=2.8, tau_ms=tau_ms, tail_fade_ms=20.0)
    core = 0.55 * np.sin(2.0 * np.pi * f_a * t + fm) + 0.45 * np.sin(2.0 * np.pi * f_b * t + fm * 0.8)
    core *= env_main

    h2 = np.sin(2.0 * np.pi * (freq * 2.0) * t) * 0.22 * exp_env(n, attack_ms=2.0, tau_ms=tau_ms * 0.45)
    h3 = np.sin(2.0 * np.pi * (freq * 3.0) * t) * 0.08 * exp_env(n, attack_ms=1.5, tau_ms=tau_ms * 0.24)

    tine_freq = freq * 7.02
    tine_sig = (
        np.sin(2.0 * np.pi * tine_freq * t) * (0.085 * tine) * exp_env(n, attack_ms=0.8, tau_ms=16.0, tail_fade_ms=5.0)
        if tine_freq < 14_000
        else 0.0
    )

    tr = mallet_transient(14.0, center_hz=1100.0, q=1.4, thump_hz=190.0, thump_amp=0.18, seed=seed)
    out = core + h2 + h3 + tine_sig
    ml = min(n, len(tr))
    out[:ml] += tr[:ml] * 0.14
    out = fft_filter(out, highcut=5400.0, order=1.5)
    return soft_saturate(out, 1.25)


def synth_soft_switch(
    bright: bool = True,
    pitch_hz: float = 520.0,
    duration: float = 0.055,
    seed: int = 50,
) -> np.ndarray:
    t = time_axis(duration)
    n = len(t)
    f0 = pitch_hz * (0.86 if bright else 1.15)
    f1 = pitch_hz * (1.14 if bright else 0.78)
    inst = f1 + (f0 - f1) * np.exp(-t / 0.011)
    ph = 2.0 * np.pi * np.cumsum(inst) / SR
    tone = (np.sin(ph) * 0.85 + np.sin(ph * 2.0) * (0.18 if bright else 0.08)) * exp_env(
        n, attack_ms=1.0, tau_ms=14.0, tail_fade_ms=8.0
    )
    rng = np.random.default_rng(seed)
    tr_n = min(n, int(0.008 * SR))
    click = fft_filter(rng.standard_normal(tr_n), band_center=2400.0 if bright else 1300.0, band_q=1.8)
    click /= float(np.max(np.abs(click))) + 1e-9
    tone[:tr_n] += click * (0.18 if bright else 0.14) * exp_env(tr_n, attack_ms=0.4, tau_ms=2.0, tail_fade_ms=2.0)
    return fft_filter(tone, highcut=5200.0, order=1.5)


def trim_and_finish(
    sig: np.ndarray,
    target_lufs: float = -17.0,
    peak_ceil_db: float = -1.8,
    min_zero_tail_samples: int = 160,
    trim_thresh_db: float = -62.0,
    fixed_length_s: float | None = None,
) -> np.ndarray:
    sig = fft_filter(sig, lowcut=55.0, order=2.0)
    if fixed_length_s is not None:
        target_n = int(round(fixed_length_s * SR))
        sig = np.pad(sig, (0, target_n - len(sig))) if len(sig) < target_n else sig[:target_n].copy()
        fade_len = min(int(0.025 * SR), max(1, target_n - min_zero_tail_samples))
        fade_start = max(0, target_n - min_zero_tail_samples - fade_len)
        sig[fade_start : fade_start + fade_len] *= 0.5 * (1.0 + np.cos(np.pi * np.linspace(0.0, 1.0, fade_len)))
        sig[target_n - min_zero_tail_samples :] = 0.0
    else:
        peak = float(np.max(np.abs(sig))) + 1e-12
        thresh = peak * (10.0 ** (trim_thresh_db / 20.0))
        above = np.where(np.abs(sig) > thresh)[0]
        if len(above) > 0:
            sig = sig[: min(len(sig), int(above[-1]) + int(0.018 * SR))].copy()
        fade_len = min(len(sig), int(0.015 * SR))
        if fade_len > 1:
            sig[-fade_len:] *= 0.5 * (1.0 + np.cos(np.pi * np.linspace(0.0, 1.0, fade_len)))
        sig = np.concatenate([sig, np.zeros(min_zero_tail_samples, dtype=np.float64)])

    fi = min(len(sig), int(0.0008 * SR))
    if fi > 1:
        sig[:fi] *= 0.5 * (1.0 - np.cos(np.pi * np.linspace(0.0, 1.0, fi)))

    k_sig = fft_shelf(fft_filter(sig, lowcut=100.0, order=2.0), freq=1500.0, gain_db=4.0, slope=2.0)
    peak_k = float(np.max(np.abs(k_sig))) + 1e-12
    active = k_sig[np.abs(k_sig) > peak_k * 0.06]
    if len(active) < 64:
        active = k_sig
    rms = math.sqrt(float(np.mean(active ** 2)) + 1e-15)
    cur_lufs = 20.0 * math.log10(rms) - 0.691
    sig = sig * (10.0 ** ((target_lufs - cur_lufs) / 20.0))

    ceil_lin = 10.0 ** (peak_ceil_db / 20.0)
    max_val = float(np.max(np.abs(sig)))
    if max_val > ceil_lin:
        sig = ceil_lin * np.tanh(sig / ceil_lin) if (max_val / ceil_lin) < 1.35 else sig * (ceil_lin / max_val)

    sig[-min_zero_tail_samples:] = 0.0
    return np.clip(sig, -1.0, 1.0)


def save_wav(path: Path, sig: np.ndarray) -> None:
    pcm = np.round(np.clip(sig, -1.0, 1.0) * 32767.0).astype("<i2")
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(SR)
        wf.writeframes(pcm.tobytes())


def build_velvet_rhodes() -> list[tuple[str, float, float | None, np.ndarray]]:
    """
    Decibell's Velvet Rhodes sound set (F maj9, DM B melodic arch + Connect 1 arpeggio).
    Returns (id, target_lufs, fixed_length_s, raw_signal).
    """
    ir = make_room_ir(rt60_ms=155.0, damping_hz=3600.0, seed=404, early_gain=0.40)
    wet = lambda s, w=0.19, tail=80.0: apply_reverb(s, ir, wet=w, extra_tail_ms=tail)

    return [
        # Chat Notifications
        ("message", -17.5, None, wet(place([
            (0.000, synth_rhodes(note("C5"), 0.28, tau_ms=76, bark=0.35, tine=0.38, seed=1)),
            (0.004, synth_rhodes(note("G5"), 0.24, tau_ms=65, bark=0.25, tine=0.30, seed=2) * 0.42),
        ]), 0.17, 65)),
        ("mention", -15.5, None, wet(place([
            (0.000, synth_rhodes(note("A4"), 0.24, tau_ms=70, bark=0.40, tine=0.36, seed=3)),
            (0.082, synth_rhodes(note("E5"), 0.34, tau_ms=105, bark=0.48, tine=0.45, seed=4)),
            (0.086, synth_rhodes(note("G5"), 0.30, tau_ms=92, bark=0.30, tine=0.35, seed=5) * 0.38),
        ]), 0.20, 90)),
        # DM B — Warm Melodic Arch (D5 -> A5 -> G5)
        ("dm", -16.0, None, wet(place([
            (0.000, synth_rhodes(note("D5"), 0.18, tau_ms=54, bark=0.36, tine=0.38, seed=54) * 0.80),
            (0.064, synth_rhodes(note("A5"), 0.20, tau_ms=62, bark=0.44, tine=0.48, seed=55) * 0.92),
            (0.136, synth_rhodes(note("G5"), 0.34, tau_ms=102, bark=0.40, tine=0.42, seed=56)),
        ]), 0.20, 85)),

        # Voice Presence (Connect 1 — Velvet Rhodes Arpeggio F4 -> A4 -> C5 -> G5)
        ("connect", -16.0, None, wet(place([
            (0.000, synth_rhodes(note("F4"), 0.30, tau_ms=92, bark=0.38, tine=0.30, seed=9)),
            (0.062, synth_rhodes(note("A4"), 0.30, tau_ms=96, bark=0.40, tine=0.34, seed=10)),
            (0.124, synth_rhodes(note("C5"), 0.36, tau_ms=115, bark=0.44, tine=0.40, seed=11)),
            (0.168, synth_rhodes(note("G5"), 0.40, tau_ms=128, bark=0.46, tine=0.46, seed=12) * 0.72),
        ]), 0.23, 105)),
        ("disconnect", -16.5, None, wet(place([
            (0.000, synth_rhodes(note("C5"), 0.22, tau_ms=62, bark=0.32, tine=0.28, seed=13) * 0.85),
            (0.082, synth_rhodes(note("F4"), 0.30, tau_ms=88, bark=0.28, tine=0.20, seed=14)),
        ]), 0.17, 75)),
        ("user_join", -17.5, None, wet(place([
            (0.000, synth_rhodes(note("G4"), 0.22, tau_ms=62, bark=0.35, tine=0.32, seed=15) * 0.85),
            (0.072, synth_rhodes(note("C5"), 0.30, tau_ms=90, bark=0.42, tine=0.40, seed=16)),
        ]), 0.18, 75)),
        ("user_leave", -18.0, None, wet(place([
            (0.000, synth_rhodes(note("A4"), 0.20, tau_ms=58, bark=0.30, tine=0.26, seed=17) * 0.85),
            (0.074, synth_rhodes(note("F4"), 0.28, tau_ms=80, bark=0.26, tine=0.20, seed=18)),
        ]), 0.16, 70)),
        # Moved by moderator — lateral V-shaped "lift & settle" cadence (C5 -> G4 -> D5 + soft A5 shimmer)
        ("voice_moved", -16.0, None, wet(place([
            (0.000, synth_soft_switch(bright=False, pitch_hz=480.0, duration=0.040, seed=61) * 0.22),
            (0.000, synth_rhodes(note("C5"), 0.17, tau_ms=52, bark=0.34, tine=0.34, seed=62) * 0.82),
            (0.062, synth_rhodes(note("G4"), 0.17, tau_ms=54, bark=0.32, tine=0.30, seed=63) * 0.80),
            (0.128, synth_rhodes(note("D5"), 0.34, tau_ms=102, bark=0.42, tine=0.42, seed=64)),
            (0.132, synth_rhodes(note("A5"), 0.28, tau_ms=82, bark=0.24, tine=0.36, seed=65) * 0.26),
        ]), 0.20, 85)),

        # Mic, Deafen & Push-to-Talk
        ("mute", -20.0, None, wet(place([
            (0.000, synth_rhodes(note("F3"), 0.10, tau_ms=28, bark=0.25, tine=0.10, seed=19) * 0.65),
            (0.000, synth_soft_switch(bright=False, pitch_hz=330.0, duration=0.055, seed=20) * 0.70),
        ]), 0.06, 22)),
        ("unmute", -19.5, None, wet(place([
            (0.000, synth_rhodes(note("C4"), 0.12, tau_ms=34, bark=0.35, tine=0.30, seed=21) * 0.65),
            (0.000, synth_soft_switch(bright=True, pitch_hz=600.0, duration=0.055, seed=22) * 0.65),
        ]), 0.08, 25)),
        ("deafen", -18.5, None, wet(place([
            (0.000, synth_rhodes(note("C4"), 0.13, tau_ms=38, bark=0.30, tine=0.22, seed=23) * 0.85),
            (0.068, synth_rhodes(note("F3"), 0.18, tau_ms=52, bark=0.24, tine=0.14, seed=24)),
        ]), 0.10, 35)),
        ("undeafen", -18.0, None, wet(place([
            (0.000, synth_rhodes(note("F3"), 0.13, tau_ms=38, bark=0.30, tine=0.22, seed=25) * 0.80),
            (0.066, synth_rhodes(note("C4"), 0.20, tau_ms=58, bark=0.40, tine=0.36, seed=26)),
        ]), 0.12, 42)),
        ("ptt_activate", -21.5, None, place([
            (0.000, synth_soft_switch(bright=True, pitch_hz=680.0, duration=0.042, seed=27)),
        ], pad_tail_ms=8)),
        ("ptt_deactivate", -22.5, None, place([
            (0.000, synth_soft_switch(bright=False, pitch_hz=440.0, duration=0.042, seed=28)),
        ], pad_tail_ms=8)),
        ("whisper_activate", -21.5, None, wet(place([
            (0.000, synth_soft_switch(bright=True, pitch_hz=860.0, duration=0.042, seed=57) * 0.65),
            (0.000, synth_rhodes(note("A5"), 0.085, tau_ms=22, bark=0.16, tine=0.42, seed=58) * 0.55),
        ]), 0.08, 22)),
        ("whisper_deactivate", -22.5, None, wet(place([
            (0.000, synth_soft_switch(bright=False, pitch_hz=560.0, duration=0.042, seed=59) * 0.65),
            (0.000, synth_rhodes(note("E5"), 0.075, tau_ms=18, bark=0.14, tine=0.28, seed=60) * 0.50),
        ]), 0.06, 18)),
        ("frequency_switch", -22.0, None, wet(place([
            (0.000, synth_soft_switch(bright=True, pitch_hz=740.0, duration=0.036, seed=66) * 0.60),
            (0.004, synth_rhodes(note("D5"), 0.072, tau_ms=19, bark=0.18, tine=0.38, seed=67) * 0.52),
        ]), 0.07, 20)),

        # Streams
        ("stream_start", -16.0, None, wet(place([
            (0.000, synth_rhodes(note("C4"), 0.24, tau_ms=72, bark=0.36, tine=0.32, seed=29)),
            (0.056, synth_rhodes(note("G4"), 0.26, tau_ms=82, bark=0.40, tine=0.36, seed=30)),
            (0.112, synth_rhodes(note("A4"), 0.28, tau_ms=90, bark=0.44, tine=0.40, seed=31)),
            (0.170, synth_rhodes(note("E5"), 0.40, tau_ms=130, bark=0.48, tine=0.46, seed=32)),
        ]), 0.24, 110)),
        ("stream_stop", -17.0, None, wet(place([
            (0.000, synth_rhodes(note("E5"), 0.20, tau_ms=58, bark=0.34, tine=0.30, seed=33) * 0.85),
            (0.068, synth_rhodes(note("C5"), 0.20, tau_ms=60, bark=0.30, tine=0.26, seed=34) * 0.85),
            (0.136, synth_rhodes(note("F4"), 0.32, tau_ms=92, bark=0.28, tine=0.20, seed=35)),
        ]), 0.19, 80)),

        # Calls (seamless 2.4s loop ending in digital silence)
        ("call_ring", -15.5, 2.4, wet(place([
            (0.04, synth_rhodes(note("F4"), 0.38, tau_ms=115, bark=0.36, tine=0.30, seed=36) * 0.80),
            (0.11, synth_rhodes(note("A4"), 0.38, tau_ms=115, bark=0.38, tine=0.34, seed=37) * 0.78),
            (0.18, synth_rhodes(note("E5"), 0.42, tau_ms=130, bark=0.42, tine=0.40, seed=38) * 0.82),
            (0.56, synth_rhodes(note("G4"), 0.36, tau_ms=110, bark=0.38, tine=0.34, seed=39) * 0.78),
            (0.64, synth_rhodes(note("C5"), 0.44, tau_ms=140, bark=0.42, tine=0.40, seed=40) * 0.85),
            (0.72, synth_rhodes(note("G5"), 0.44, tau_ms=140, bark=0.42, tine=0.44, seed=41) * 0.62),
        ], pad_tail_ms=220), 0.25, 175)),
        ("call_end", -16.5, None, wet(place([
            (0.000, synth_rhodes(note("A4"), 0.22, tau_ms=64, bark=0.32, tine=0.28, seed=42) * 0.85),
            (0.086, synth_rhodes(note("G4"), 0.22, tau_ms=64, bark=0.30, tine=0.24, seed=43) * 0.85),
            (0.174, synth_rhodes(note("F4"), 0.34, tau_ms=102, bark=0.26, tine=0.18, seed=44)),
        ]), 0.19, 85)),
    ]


def main() -> None:
    out_dir = Path(__file__).resolve().parent.parent / "assets" / "sounds"
    out_dir.mkdir(parents=True, exist_ok=True)
    total_bytes = 0
    for cid, lufs, fixed_s, raw in build_velvet_rhodes():
        mastered = trim_and_finish(raw, target_lufs=lufs, peak_ceil_db=-1.8, fixed_length_s=fixed_s)
        dest = out_dir / f"{cid}.wav"
        save_wav(dest, mastered)
        sz = dest.stat().st_size
        total_bytes += sz
        print(f"  {dest.name:20s}  {len(mastered) / SR * 1000:5.0f} ms  ({sz // 1024:3d} KB)")
    print(f"\nGenerated {len(list(out_dir.glob('*.wav')))} Velvet Rhodes WAVs in {out_dir} ({total_bytes / 1024:.0f} KB total)")


if __name__ == "__main__":
    main()
