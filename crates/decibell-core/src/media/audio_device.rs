use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample};
use std::time::Instant;
use std::sync::Arc;
use arc_swap::ArcSwap;
use ringbuf::{HeapProd, HeapCons, traits::{Consumer, Observer, Producer}};
use rubato::{SincFixedOut, SincInterpolationParameters, SincInterpolationType, WindowFunction};

use super::codec::SAMPLE_RATE;
use super::peer::PeerOutput;
use super::cue::{CueBus, CueMix, CueVoices};
use super::soundboard::{SoundboardBus, SoundboardPreviewMix, SoundboardVoices, live_activity_waker};
use super::pipeline::VoiceEvent;

/// Shared peer list used by the output callback. Swapped atomically by the
/// main loop whenever peers join/leave so the callback never blocks.
pub type PeerList = Arc<ArcSwap<Vec<PeerOutput>>>;


// ── Sinc resampler helper ────────────────────────────────────────────────────

pub fn make_sinc_resampler(from_rate: u32, to_rate: u32, chunk_size: usize, channels: usize) -> SincFixedOut<f64> {
    let params = SincInterpolationParameters {
        sinc_len: 24,
        f_cutoff: 0.925,
        interpolation: SincInterpolationType::Cubic,
        oversampling_factor: 32,
        window: WindowFunction::Blackman2,
    };
    SincFixedOut::<f64>::new(
        to_rate as f64 / from_rate as f64,
        1.1, // max relative input size variation
        params,
        chunk_size,
        channels,
    ).expect("failed to create sinc resampler")
}

// ── Windows: default device (`eConsole`) vs communications (`eCommunications`) ─
//
// CPAL's `default_input_device` / `default_output_device` use the `eConsole`
// role ("Default Device" in Windows 11 Quick Settings and Settings → System →
// Sound). That is what `"Default"` (`None`) follows everywhere so switching the
// OS default device in Windows 11 moves Decibell immediately.
//
// Users who want voice (or any picker) to follow Windows' separate "Default
// Communications Device" (`eCommunications`, e.g. dual-endpoint Game/Chat
// headsets) can pick `"Default (Communications)"`, stored as
// [`DEFAULT_COMMUNICATIONS_DEVICE`].

/// Saved device-name sentinel for Windows' "Default Communications Device"
/// (`eCommunications`), distinct from `None` (system "Default", `eConsole`).
/// On non-Windows platforms this resolves to the OS default.
pub const DEFAULT_COMMUNICATIONS_DEVICE: &str = "__default_communications__";

/// True when `device_name` names the Windows Default Communications sentinel.
#[inline]
pub fn is_default_communications_device(device_name: Option<&str>) -> bool {
    device_name == Some(DEFAULT_COMMUNICATIONS_DEVICE)
}

/// Normalize an optional device name from settings/API: empty string becomes `None`.
#[inline]
pub fn normalize_device_name(device_name: Option<String>) -> Option<String> {
    device_name.filter(|s| !s.is_empty())
}

/// Get the OS default device (`eConsole` on Windows, CPAL default elsewhere).
///
/// Last-resort fallback: if CPAL's `default_*_device()` comes up empty, pick
/// the first device from the host's enumeration. We've seen this on Windows
/// with SteelSeries Sonar (and similar virtual-driver setups) where Windows'
/// default endpoint lookup fails even though the host has perfectly usable
/// devices. Same shape fires on any OS where the user's audio state is unusual
/// but real devices exist. Without this final fallback the voice pipeline gives
/// up before the user has a chance to pick a device from Settings → Audio.
pub fn get_default_device(host: &cpal::Host, input: bool) -> Option<cpal::Device> {
    let cpal_default = if input {
        host.default_input_device()
    } else {
        host.default_output_device()
    };
    if let Some(d) = cpal_default {
        return Some(d);
    }

    // Final fallback: any device the host knows about.
    let mut devices = if input {
        host.input_devices().ok()?
    } else {
        host.output_devices().ok()?
    };
    let picked = devices.next()?;
    if let Ok(name) = picked.name() {
        log::info!(
            "[pipeline] No default {} device reported by host; falling back to first available: {}",
            if input { "input" } else { "output" },
            name,
        );
    }
    Some(picked)
}

/// Get Windows' Default Communications Device (`eCommunications`), falling back
/// to [`get_default_device`] (`eConsole` → first available) if unavailable.
/// On non-Windows platforms this is identical to [`get_default_device`].
pub fn get_default_communications_device(host: &cpal::Host, input: bool) -> Option<cpal::Device> {
    #[cfg(target_os = "windows")]
    {
        let comms = if input {
            cpal::platform::WasapiDevice::default_communications_input()
        } else {
            cpal::platform::WasapiDevice::default_communications_output()
        };
        if let Some(dev) = comms {
            let d = cpal::Device::from(dev);
            if let Ok(name) = d.name() {
                log::info!(
                    "[pipeline] Using Windows default communications {} device: {}",
                    if input { "input" } else { "output" },
                    name,
                );
            }
            return Some(d);
        }
        log::info!(
            "[pipeline] No Windows default communications {} device; falling back to default",
            if input { "input" } else { "output" },
        );
    }
    get_default_device(host, input)
}

/// Held while a stream is opened. Streams are opened from more than one thread
/// (the voice pipeline, the interface sounds' stream, the microphone test);
/// serialising opens keeps backend initialisation sequential across callers.
/// On Linux a chosen device is named directly in the ALSA PCM string
/// (`pulse:DEVICE='<node>'`, below) rather than through the process environment.
static DEVICE_OPEN: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device_open_lock() -> std::sync::MutexGuard<'static, ()> {
    DEVICE_OPEN.lock().unwrap_or_else(|e| e.into_inner())
}

// ── Linux: route a stored device selection through PulseAudio / PipeWire ──────
//
// On Linux we enumerate devices with `pactl` (api/settings.rs), so the
// stored device name is a Pulse/PipeWire *node* name (e.g.
// "alsa_input.pci-0000_00_1f.3.analog-stereo"). CPAL's ALSA host cannot open a
// device by that name directly, so we pass it to ALSA's `pulse` plugin via the
// parameterized PCM name `pulse:DEVICE='<node>'` using the vendored
// `AlsaDevice::from_pcm_name` constructor — never mutating the process
// environment at run time. If the plugin isn't present or cannot open the PCM,
// we fall back to the host's default device; if the named node does not exist
// on the server, PulseAudio / pipewire-pulse lands the stream on the server's
// default.
#[cfg(target_os = "linux")]
fn pulse_pcm_name(node: &str) -> Option<String> {
    if node.is_empty()
        || node
            .chars()
            .any(|c| matches!(c, '\'' | '"' | '\\') || c.is_control())
    {
        return None;
    }
    Some(format!("pulse:DEVICE='{node}'"))
}

#[cfg(target_os = "linux")]
fn pulse_routed_device(host: &cpal::Host, node_name: &str, input: bool) -> Option<cpal::Device> {
    let dir = if input { "input" } else { "output" };
    let Some(pcm_name) = pulse_pcm_name(node_name) else {
        log::warn!(
            "[pipeline] {} device {:?} has an invalid Pulse/PipeWire node name; using the default device",
            dir, node_name
        );
        return get_default_device(host, input);
    };
    let device = cpal::Device::from(cpal::platform::AlsaDevice::from_pcm_name(pcm_name));
    let probe = if input {
        device.default_input_config()
    } else {
        device.default_output_config()
    };
    match probe {
        Ok(_) => {
            log::info!(
                "[pipeline] Routing {} to Pulse/PipeWire node '{}' via pulse PCM",
                dir, node_name
            );
            Some(device)
        }
        Err(e) => {
            log::warn!(
                "[pipeline] {} device '{}' can't be opened through the pulse PCM ({}); using the default device",
                dir, node_name, e
            );
            get_default_device(host, input)
        }
    }
}

/// Resolve a stored input-device name to a CPAL capture device. On Linux this
/// routes the pactl node name through Pulse/PipeWire (see `pulse_routed_device`);
/// elsewhere it matches CPAL's own device names directly. `None` (or `""`) uses
/// the OS default (`eConsole` on Windows); [`DEFAULT_COMMUNICATIONS_DEVICE`]
/// uses Windows' Default Communications Device (`eCommunications`).
fn resolve_capture_device(host: &cpal::Host, device_name: Option<&str>) -> Option<cpal::Device> {
    let Some(name) = device_name.filter(|s| !s.is_empty()) else {
        return get_default_device(host, true);
    };
    if name == DEFAULT_COMMUNICATIONS_DEVICE {
        return get_default_communications_device(host, true);
    }
    #[cfg(target_os = "linux")]
    { pulse_routed_device(host, name, true) }
    #[cfg(not(target_os = "linux"))]
    {
        match host.input_devices().ok()?.find(|d| d.name().map(|n| n == name).unwrap_or(false)) {
            Some(d) => Some(d),
            None => {
                log::info!("[pipeline] Input device '{}' not found, falling back to default", name);
                get_default_device(host, true)
            }
        }
    }
}

/// Returns true if `primary` and `secondary` resolve to the same physical capture
/// device (so we don't open two streams on the same mic, which causes +6 dB
/// comb-filtering or exclusive-mode driver errors).
pub(crate) fn same_capture_device(host: &cpal::Host, primary: Option<&str>, secondary: Option<&str>) -> bool {
    let primary = primary.filter(|s| !s.is_empty());
    let secondary = secondary.filter(|s| !s.is_empty());
    if primary == secondary {
        return true;
    }
    let resolve_name = |sel: Option<&str>| -> Option<String> {
        match sel {
            None => {
                #[cfg(target_os = "linux")]
                {
                    let _ = host;
                    let out = std::process::Command::new("pactl")
                        .args(["get-default-source"])
                        .output()
                        .ok()?;
                    if !out.status.success() {
                        return None;
                    }
                    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    (!s.is_empty()).then_some(s)
                }
                #[cfg(not(target_os = "linux"))]
                {
                    get_default_device(host, true).and_then(|d| d.name().ok())
                }
            }
            Some(DEFAULT_COMMUNICATIONS_DEVICE) => {
                #[cfg(target_os = "windows")]
                {
                    get_default_communications_device(host, true).and_then(|d| d.name().ok())
                }
                #[cfg(not(target_os = "windows"))]
                {
                    // Same as system default off Windows.
                    #[cfg(target_os = "linux")]
                    {
                        let _ = host;
                        let out = std::process::Command::new("pactl")
                            .args(["get-default-source"])
                            .output()
                            .ok()?;
                        if !out.status.success() {
                            return None;
                        }
                        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        (!s.is_empty()).then_some(s)
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        get_default_device(host, true).and_then(|d| d.name().ok())
                    }
                }
            }
            Some(explicit) => Some(explicit.to_string()),
        }
    };
    let is_virtual = |s: Option<&str>| s.is_none() || s == Some(DEFAULT_COMMUNICATIONS_DEVICE);
    if is_virtual(primary) || is_virtual(secondary) {
        if let (Some(a), Some(b)) = (resolve_name(primary), resolve_name(secondary)) {
            return a == b;
        }
    }
    false
}

/// Resolve a stored output-device name to a CPAL playback device. On Linux this
/// routes the pactl node name through Pulse/PipeWire; elsewhere it matches
/// CPAL's own device names directly. `None` (or `""`) uses the OS default
/// (`eConsole` on Windows); [`DEFAULT_COMMUNICATIONS_DEVICE`] uses Windows'
/// Default Communications Device (`eCommunications`).
fn resolve_playback_device(host: &cpal::Host, device_name: Option<&str>) -> Option<cpal::Device> {
    let Some(name) = device_name.filter(|s| !s.is_empty()) else {
        return get_default_device(host, false);
    };
    if name == DEFAULT_COMMUNICATIONS_DEVICE {
        return get_default_communications_device(host, false);
    }
    #[cfg(target_os = "linux")]
    { pulse_routed_device(host, name, false) }
    #[cfg(not(target_os = "linux"))]
    {
        match host.output_devices().ok()?.find(|d| d.name().map(|n| n == name).unwrap_or(false)) {
            Some(d) => Some(d),
            None => {
                log::info!("[pipeline] Output device '{}' not found, falling back to default", name);
                get_default_device(host, false)
            }
        }
    }
}

// ── Device-format handling ───────────────────────────────────────────────────
//
// CPAL streams are typed by sample format (f32 / i16 / u16 / …). We used to
// force an f32 stream and ignore the device's real format, which silently
// failed to open on devices whose WASAPI shared-mode format isn't f32 — the
// SteelSeries Sonar / Voicemeeter / VB-Cable class of virtual drivers. Now we
// read the device's reported format and build a stream in THAT format,
// converting at the callback boundary. `dasp`/CPAL's FromSample handles the
// per-sample conversion both ways.

/// Soft-knee waveshaper used by the stream-audio mixer and mic-test loopback.
/// Exactly unity below `0.75` and smoothly compresses above it toward ±1.
#[inline]
pub(crate) fn soft_clip(x: f32) -> f32 {
    const KNEE: f32 = 0.75; // ≈ -2.5 dBFS; speech peaks sit well below this
    let a = x.abs();
    if a <= KNEE {
        x
    } else {
        let over = a - KNEE;
        let headroom = 1.0 - KNEE;
        x.signum() * (KNEE + headroom * (over / (over + headroom)))
    }
}

/// Zero-latency stereo-linked envelope peak limiter.
///
/// Exactly unity (`1.0`, bit-exact passthrough) whenever signal peaks stay at
/// or below `THRESHOLD` (`0.85` ≈ −1.4 dBFS), so normal speech is untouched.
/// When a peak exceeds `THRESHOLD` (from a per-user volume boost or multiple
/// speakers summing), gain drops immediately to keep the peak below `CEILING`
/// (`0.96` ≈ −0.35 dBFS) via a C1-continuous knee curve, holds for `5 ms` so
/// vocal pitch cycles are scaled linearly instead of waveshaped on every crest,
/// then releases smoothly back toward `1.0` over `50 ms`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PeakLimiter {
    gain: f32,
    hold_samples: u32,
    hold_remaining: u32,
    release_coeff: f32,
}

impl PeakLimiter {
    pub(crate) const THRESHOLD: f32 = 0.85;
    pub(crate) const CEILING: f32 = 0.96;
    const HOLD_SECS: f64 = 0.005;
    const RELEASE_SECS: f64 = 0.050;

    pub(crate) fn new(sample_rate: u32) -> Self {
        let sr = (sample_rate.max(8_000)) as f64;
        let hold_samples = (sr * Self::HOLD_SECS).round().max(1.0) as u32;
        let release_coeff = (1.0 - (-1.0 / (sr * Self::RELEASE_SECS)).exp()) as f32;
        Self { gain: 1.0, hold_samples, hold_remaining: 0, release_coeff }
    }

    pub(crate) fn reset(&mut self) {
        self.gain = 1.0;
        self.hold_remaining = 0;
    }

    #[inline]
    fn target_gain(peak: f32) -> f32 {
        if peak <= Self::THRESHOLD {
            1.0
        } else {
            let headroom = Self::CEILING - Self::THRESHOLD;
            let over = peak - Self::THRESHOLD;
            let out = Self::THRESHOLD + headroom * (over / (over + headroom));
            out / peak
        }
    }

    #[inline]
    fn step_gain(&mut self, peak: f32) -> f32 {
        if peak <= Self::THRESHOLD && self.gain == 1.0 {
            return 1.0;
        }
        let target = Self::target_gain(peak);
        if target < self.gain {
            self.gain = target;
            self.hold_remaining = self.hold_samples;
        } else if peak * self.gain > Self::THRESHOLD {
            // Still at peak output level: refresh peak-hold so steady vowels stay
            // linearly scaled instead of rippling during release.
            self.hold_remaining = self.hold_samples;
        } else if self.hold_remaining > 0 {
            self.hold_remaining -= 1;
        } else {
            self.gain += (target - self.gain) * self.release_coeff;
            if self.gain > 0.9999 {
                self.gain = 1.0;
            }
        }
        self.gain
    }

    #[inline]
    pub(crate) fn process_mono(&mut self, x: f32) -> f32 {
        let x = if x.is_finite() { x } else { 0.0 };
        let g = self.step_gain(x.abs());
        if g == 1.0 { x } else { x * g }
    }

    #[inline]
    pub(crate) fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        let l = if l.is_finite() { l } else { 0.0 };
        let r = if r.is_finite() { r } else { 0.0 };
        let g = self.step_gain(l.abs().max(r.abs()));
        if g == 1.0 { (l, r) } else { (l * g, r * g) }
    }
}

/// What the output callback actually pulls per call, reported back to the
/// pipeline. The pipeline keeps each playback ring at least one pull (plus a
/// loop-tick margin) deep, so a callback never finds the ring short and
/// splices zeros into speech. `recent_max` is read-and-reset by the pipeline
/// every couple of seconds; the very first callback is skipped because many
/// backends prime their whole device buffer in one oversized pull.
pub struct OutputPullStats {
    recent_max_frames: std::sync::atomic::AtomicUsize,
    callbacks: std::sync::atomic::AtomicU64,
    /// Callbacks where some peer ring had audio but less than the pull —
    /// i.e. zeros got spliced into that peer's voice. Should stay 0.
    short_pulls: std::sync::atomic::AtomicU64,
    /// Longest gap between consecutive callbacks (µs) since last read. A gap
    /// of several periods means the device stalled/xrun'd underneath us.
    max_gap_us: std::sync::atomic::AtomicU64,
    last_cb_ns: std::sync::atomic::AtomicU64,
    base: Instant,
    /// Optional tap of the mono mix handed to the device (debug dump).
    tap: Option<Arc<std::sync::Mutex<HeapProd<i16>>>>,
    /// Optional post-mixer mono f32 tap for AEC3 render reference, pushed at
    /// the output device's native sample rate on the playback callback clock.
    aec_render: Option<Arc<std::sync::Mutex<HeapProd<f32>>>>,
    /// Gates `aec_render` pushes so disabling AEC costs a single Relaxed load.
    aec_active: std::sync::atomic::AtomicBool,
}

impl OutputPullStats {
    pub fn new(tap: Option<Arc<std::sync::Mutex<HeapProd<i16>>>>) -> Self {
        Self::with_aec_render(tap, None)
    }

    pub fn with_aec_render(
        tap: Option<Arc<std::sync::Mutex<HeapProd<i16>>>>,
        aec_render: Option<Arc<std::sync::Mutex<HeapProd<f32>>>>,
    ) -> Self {
        Self {
            recent_max_frames: std::sync::atomic::AtomicUsize::new(0),
            callbacks: std::sync::atomic::AtomicU64::new(0),
            short_pulls: std::sync::atomic::AtomicU64::new(0),
            max_gap_us: std::sync::atomic::AtomicU64::new(0),
            last_cb_ns: std::sync::atomic::AtomicU64::new(0),
            base: Instant::now(),
            tap,
            aec_render,
            aec_active: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn set_aec_active(&self, active: bool) {
        self.aec_active.store(active, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn aec_active(&self) -> bool {
        self.aec_active.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[inline]
    fn try_lock_aec(&self) -> Option<std::sync::MutexGuard<'_, HeapProd<f32>>> {
        if !self.aec_active.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        self.aec_render.as_ref()?.try_lock().ok()
    }
    #[inline]
    fn record(&self, frames: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        let now_ns = self.base.elapsed().as_nanos() as u64;
        let prev = self.last_cb_ns.fetch_max(now_ns, Relaxed);
        if self.callbacks.fetch_add(1, Relaxed) == 0 {
            return; // initial device-buffer fill, not the steady-state pull
        }
        self.recent_max_frames.fetch_max(frames, Relaxed);
        if prev > 0 && now_ns > prev {
            self.max_gap_us.fetch_max((now_ns - prev) / 1000, Relaxed);
        }
    }
    #[inline]
    fn note_short(&self) {
        self.short_pulls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    /// A new stream reports here from now: forget the old one's pulls, and
    /// skip the new one's first (priming) pull as at start.
    pub fn reset(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.callbacks.store(0, Relaxed);
        self.recent_max_frames.store(0, Relaxed);
        self.max_gap_us.store(0, Relaxed);
        self.last_cb_ns.store(0, Relaxed);
    }

    /// Largest pull (in device frames) since the previous call; 0 if none.
    pub fn take_recent_max(&self) -> usize {
        self.recent_max_frames.swap(0, std::sync::atomic::Ordering::Relaxed)
    }
    pub fn take_max_gap_us(&self) -> u64 {
        self.max_gap_us.swap(0, std::sync::atomic::Ordering::Relaxed)
    }
    pub fn short_pulls(&self) -> u64 {
        self.short_pulls.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn callbacks(&self) -> u64 {
        self.callbacks.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[inline]
    fn tap_push(&self, mono: f32) {
        if let Some(t) = &self.tap {
            if let Ok(mut p) = t.try_lock() {
                let _ = p.try_push((mono.clamp(-1.0, 1.0) * 32767.0) as i16);
            }
        }
    }
}

fn capture_stream_err(e: cpal::StreamError) {
    log::warn!("[pipeline] capture stream error: {}", e);
}
fn playback_stream_err(e: cpal::StreamError) {
    log::warn!("[pipeline] playback stream error: {}", e);
}

/// Resolve a capture device's stream config, guarding against a virtual driver
/// reporting a 0-channel / 0-rate config (which would later panic a resampler
/// or `chunks_exact`). Returns (config, channels, sample_format).
fn input_config(device: &cpal::Device) -> (cpal::StreamConfig, u16, cpal::SampleFormat) {
    match device.default_input_config() {
        Ok(cfg) => {
            let default_rate = cfg.sample_rate().0;
            #[cfg(target_os = "linux")]
            let cfg = match device.supported_input_configs() {
                Ok(ranges) => at_voice_rate(cfg, ranges),
                Err(_) => cfg,
            };
            let ch = cfg.channels();
            let rate = cfg.sample_rate();
            let fmt = cfg.sample_format();
            if rate.0 != default_rate {
                log::info!(
                    "[pipeline] Input device: {}ch @ {}Hz (default {}Hz, sample format: {:?})",
                    ch, rate.0, default_rate, fmt
                );
            } else {
                log::info!(
                    "[pipeline] Input device: {}ch @ {}Hz (sample format: {:?})",
                    ch, rate.0, fmt
                );
            }
            if ch == 0 || rate.0 == 0 {
                log::warn!("[pipeline] Input device reports invalid config ({}ch @ {}Hz) — falling back to mono 48kHz f32", ch, rate.0);
                return (default_stream_config(1), 1, cpal::SampleFormat::F32);
            }
            (
                cpal::StreamConfig { channels: ch, sample_rate: rate, buffer_size: cpal::BufferSize::Default },
                ch,
                fmt,
            )
        }
        Err(e) => {
            log::warn!("[pipeline] default_input_config failed ({}), trying mono 48kHz f32", e);
            (default_stream_config(1), 1, cpal::SampleFormat::F32)
        }
    }
}

/// Resolve a playback device's stream config with the same 0-channel / 0-rate
/// guard. `label` distinguishes the three output roles in the logs.
fn output_config(device: &cpal::Device, label: &str) -> (cpal::StreamConfig, u16, cpal::SampleFormat) {
    match device.default_output_config() {
        Ok(cfg) => {
            let default_rate = cfg.sample_rate().0;
            #[cfg(target_os = "linux")]
            let cfg = match device.supported_output_configs() {
                Ok(ranges) => at_voice_rate(cfg, ranges),
                Err(_) => cfg,
            };
            let ch = cfg.channels();
            let rate = cfg.sample_rate();
            let fmt = cfg.sample_format();
            if rate.0 != default_rate {
                log::info!(
                    "[pipeline] {} device: {}ch @ {}Hz (default {}Hz, sample format: {:?})",
                    label, ch, rate.0, default_rate, fmt
                );
            } else {
                log::info!("[pipeline] {} device: {}ch @ {}Hz (sample format: {:?})", label, ch, rate.0, fmt);
            }
            if ch == 0 || rate.0 == 0 {
                log::warn!("[pipeline] {} device reports invalid config ({}ch @ {}Hz) — falling back to stereo 48kHz f32", label, ch, rate.0);
                return (default_stream_config(2), 2, cpal::SampleFormat::F32);
            }
            (
                cpal::StreamConfig { channels: ch, sample_rate: rate, buffer_size: cpal::BufferSize::Default },
                ch,
                fmt,
            )
        }
        Err(e) => {
            log::warn!("[pipeline] {} default_output_config failed ({}), trying stereo 48kHz f32", label, e);
            (default_stream_config(2), 2, cpal::SampleFormat::F32)
        }
    }
}

/// On Linux the voice rate is asked for first (owner, 2026-12-05, a10): cpal's ALSA host proposes
/// 44,100 Hz whenever a device's range holds it, and the pulse plugin's always does, so a 48 kHz
/// PipeWire graph resampled every stream twice. The default's channels and format are kept.
#[cfg(target_os = "linux")]
fn at_voice_rate(
    default: cpal::SupportedStreamConfig,
    ranges: impl IntoIterator<Item = cpal::SupportedStreamConfigRange>,
) -> cpal::SupportedStreamConfig {
    if default.sample_rate().0 == SAMPLE_RATE {
        return default;
    }
    ranges
        .into_iter()
        .filter(|r| r.channels() == default.channels() && r.sample_format() == default.sample_format())
        .find_map(|r| r.try_with_sample_rate(cpal::SampleRate(SAMPLE_RATE)))
        .unwrap_or(default)
}

fn default_stream_config(channels: u16) -> cpal::StreamConfig {
    cpal::StreamConfig {
        channels,
        sample_rate: cpal::SampleRate(SAMPLE_RATE),
        buffer_size: cpal::BufferSize::Default,
    }
}

/// Device buffer we ask for on capture and playback streams: 40ms total,
/// which on ALSA (cpal sets period = buffer/4) means ~10ms callbacks. cpal's default is a
/// 100ms buffer with ~25ms periods — that alone was ~60ms of output latency,
/// and a 25ms pull is what the per-peer rings must be kept primed against
/// (see OutputPullStats). Backends that reject a fixed size (WASAPI shared
/// mode) fall back to the default; the pipeline measures the real pull size
/// either way.
fn preferred_buffer_frames(rate: u32) -> u32 {
    rate / 25
}

/// Try the stream with our preferred fixed buffer first, then the backend
/// default. `$build` is an expression over `$cfg` producing
/// `Result<cpal::Stream, cpal::BuildStreamError>`.
macro_rules! build_with_buffer_fallback {
    ($cfg:ident, $label:expr, $build:expr) => {{
        let mut fixed = $cfg.clone();
        fixed.buffer_size = cpal::BufferSize::Fixed(preferred_buffer_frames($cfg.sample_rate.0));
        let attempt = { let $cfg = &fixed; $build };
        match attempt {
            Ok(s) => Ok(s),
            Err(e) => {
                log::info!("[pipeline] {}: fixed {}-frame buffer rejected ({}), using backend default",
                    $label, preferred_buffer_frames($cfg.sample_rate.0), e);
                let $cfg = &$cfg;
                $build
            }
        }
    }};
}

// ── Generic capture callback ─────────────────────────────────────────────────

/// Build the capture callback for sample type `T`. Converts to i16 at the
/// device's native sample rate: downmixes to mono when `stereo == false`, or
/// preserves interleaved `(L, R)` pairs when `stereo == true` (duplicating
/// mono mics as `(s, s)`). `in_ch.max(1)` guards against a 0-channel device.
fn input_capture_cb<T>(
    in_ch: u16,
    stereo: bool,
    cap_prod: Arc<std::sync::Mutex<HeapProd<i16>>>,
    wake: Option<std::thread::Thread>,
    pull_frames: Option<Arc<std::sync::atomic::AtomicUsize>>,
) -> impl FnMut(&[T], &cpal::InputCallbackInfo)
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let n = in_ch.max(1) as usize;
    move |data: &[T], _: &cpal::InputCallbackInfo| {
        if let Some(ref pf) = pull_frames {
            let frames = data.len() / n;
            if frames > 0 {
                pf.store(frames, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let Ok(mut prod) = cap_prod.try_lock() else { return };
        if stereo {
            if n == 1 {
                for &s in data {
                    let q = (f32::from_sample(s) * 32767.0).clamp(-32768.0, 32767.0) as i16;
                    if prod.vacant_len() >= 2 {
                        let _ = prod.try_push(q);
                        let _ = prod.try_push(q);
                    }
                }
            } else {
                for frame in data.chunks_exact(n) {
                    let ql = (f32::from_sample(frame[0]) * 32767.0).clamp(-32768.0, 32767.0) as i16;
                    let qr = (f32::from_sample(frame[1]) * 32767.0).clamp(-32768.0, 32767.0) as i16;
                    if prod.vacant_len() >= 2 {
                        let _ = prod.try_push(ql);
                        let _ = prod.try_push(qr);
                    }
                }
            }
        } else if n == 1 {
            for &s in data {
                let f = f32::from_sample(s);
                let _ = prod.try_push((f * 32767.0).clamp(-32768.0, 32767.0) as i16);
            }
        } else {
            for frame in data.chunks_exact(n) {
                let mut sum = 0.0f32;
                for &s in frame {
                    sum += f32::from_sample(s);
                }
                let mono = sum / n as f32;
                let _ = prod.try_push((mono * 32767.0).clamp(-32768.0, 32767.0) as i16);
            }
        }
        drop(prod);
        if let Some(t) = &wake {
            t.unpark();
        }
    }
}

/// Build an input stream in the device's native sample format, dispatching to
/// `input_capture_cb::<T>`. Returns None on build/play failure.
fn build_input_stream_fmt(
    device: &cpal::Device,
    cfg: &cpal::StreamConfig,
    fmt: cpal::SampleFormat,
    in_ch: u16,
    stereo: bool,
    cap_prod: Arc<std::sync::Mutex<HeapProd<i16>>>,
    wake: Option<std::thread::Thread>,
    pull_frames: Option<Arc<std::sync::atomic::AtomicUsize>>,
) -> Result<cpal::Stream, cpal::BuildStreamError> {
    use cpal::SampleFormat as F;
    match fmt {
        F::I16 => device.build_input_stream(cfg, input_capture_cb::<i16>(in_ch, stereo, cap_prod, wake, pull_frames), capture_stream_err, None),
        F::U16 => device.build_input_stream(cfg, input_capture_cb::<u16>(in_ch, stereo, cap_prod, wake, pull_frames), capture_stream_err, None),
        F::I32 => device.build_input_stream(cfg, input_capture_cb::<i32>(in_ch, stereo, cap_prod, wake, pull_frames), capture_stream_err, None),
        // F32 and any other format: use the f32 path (the common case, and the
        // safest best-effort fallback for exotic formats).
        _ => device.build_input_stream(cfg, input_capture_cb::<f32>(in_ch, stereo, cap_prod, wake, pull_frames), capture_stream_err, None),
    }
}

// ── Input stream builder ─────────────────────────────────────────────────────

/// Build a CPAL input (capture) stream that pushes mono i16 samples at the
/// device's native sample rate into `capture_prod`.
/// Returns (stream, device_sample_rate) or None if no usable device is found.
///
/// The callback does NO resampling — just downmixes to mono and converts to i16.
/// Resampling from device rate → 48kHz happens in the main pipeline loop.
/// `wake`: a thread to unpark after each callback (the microphone test sleeps
/// until there are samples; the voice pipeline has its own tick and passes None).
pub fn build_input_stream(
    host: &cpal::Host,
    device_name: Option<&str>,
    capture_prod: Arc<std::sync::Mutex<HeapProd<i16>>>,
    wake: Option<std::thread::Thread>,
) -> Option<(cpal::Stream, u32)> {
    build_input_stream_with_mode(host, device_name, capture_prod, wake, None, false)
}

/// Like [`build_input_stream`], also recording the capture callback's frame
/// count into `pull_frames` (used to estimate AEC3 capture buffer delay).
pub fn build_input_stream_with_stats(
    host: &cpal::Host,
    device_name: Option<&str>,
    capture_prod: Arc<std::sync::Mutex<HeapProd<i16>>>,
    wake: Option<std::thread::Thread>,
    pull_frames: Option<Arc<std::sync::atomic::AtomicUsize>>,
) -> Option<(cpal::Stream, u32)> {
    build_input_stream_with_mode(host, device_name, capture_prod, wake, pull_frames, false)
}

/// Like [`build_input_stream_with_stats`], optionally preserving interleaved
/// stereo `(L, R)` capture for Music / Studio Mode (`stereo = true`).
pub fn build_input_stream_with_mode(
    host: &cpal::Host,
    device_name: Option<&str>,
    capture_prod: Arc<std::sync::Mutex<HeapProd<i16>>>,
    wake: Option<std::thread::Thread>,
    pull_frames: Option<Arc<std::sync::atomic::AtomicUsize>>,
    stereo: bool,
) -> Option<(cpal::Stream, u32)> {
    let _open = device_open_lock();
    let input_device = resolve_capture_device(host, device_name)?;
    let (input_cfg, in_ch, fmt) = input_config(&input_device);
    let input_sample_rate = input_cfg.sample_rate.0;

    let built = build_with_buffer_fallback!(input_cfg, "Capture",
        build_input_stream_fmt(&input_device, input_cfg, fmt, in_ch, stereo, Arc::clone(&capture_prod), wake.clone(), pull_frames.clone()));
    match built {
        Ok(stream) => {
            if let Err(e) = stream.play() {
                log::warn!("[pipeline] failed to start capture stream: {}", e);
                None
            } else {
                log::info!(
                    "[pipeline] Capture stream started: {} ({}ch dev) @ {}Hz ({:?} device)",
                    if stereo { "stereo" } else { "mono" },
                    in_ch,
                    input_sample_rate,
                    fmt
                );
                Some((stream, input_sample_rate))
            }
        }
        Err(e) => {
            log::warn!("[pipeline] build_input_stream failed: {}", e);
            None
        }
    }
}

// ── Generic playback callbacks ───────────────────────────────────────────────
//
// Each returns a callback for sample type `T`. All mixing is done in f32,
// soft-clipped, then converted to the device's format via `T::from_sample`.
// `out_ch.max(1)` guards against a 0-channel device reaching `chunks_exact_mut`.

/// Frames mixed at a time: a device period longer than this is mixed in
/// passes. The voices' sums for a pass are kept in `OutputMix::voice_acc`,
/// allocated with the mix, so the callback allocates nothing however many
/// peers are listed (audit 2, C-11: their guards were collected into a
/// `SmallVec<[_; 8]>`, which spilled to the heap on every callback past 8).
pub(crate) const MIX_CHUNK: usize = 1024;

/// Add one peer's next `acc.len()` frames to `acc` (normalized f32 sum per
/// channel), as the device plays them: a stereo ring's samples as (L, R)
/// pairs, a mono ring's to both. A peer whose ring runs short adds nothing
/// for the frames it lacks.
#[inline]
fn add_peer_voice(acc: &mut [(f32, f32)], cons: &mut HeapCons<f32>, stereo: bool) {
    for a in acc.iter_mut() {
        if stereo {
            // A pair whole or nothing: half of one taken now would pair every
            // later sample with the wrong one (left and right swapped).
            if cons.occupied_len() >= 2 {
                let l = cons.try_pop().unwrap_or(0.0);
                let r = cons.try_pop().unwrap_or(0.0);
                a.0 += l;
                a.1 += r;
            }
        } else if let Some(v) = cons.try_pop() {
            a.0 += v;
            a.1 += v;
        }
    }
}

/// What the pipeline tells a live output stream's callback, and what the
/// callback reports back. Each switch is a 5 ms linear gain ramp inside the
/// callback, so nothing the pipeline does to a stream is a step in what the
/// device plays.
pub struct OutputCtl {
    /// Voice plays (false while deafened).
    voice_on: std::sync::atomic::AtomicBool,
    /// Voice and stream audio play (false once the session is ending and
    /// only the interface sounds still playing are let finish).
    program_on: std::sync::atomic::AtomicBool,
    /// The stream is in use. False: everything fades out, then the callback
    /// writes silence and leaves the rings alone (the stream is about to be
    /// closed; closing it mid-signal would cut the waveform).
    live: std::sync::atomic::AtomicBool,
    /// The fade to silence is complete.
    faded: std::sync::atomic::AtomicBool,
    /// Frames of silence written since.
    silent_frames: std::sync::atomic::AtomicU64,
    /// The pipeline thread: woken when the fade completes.
    waiter: std::thread::Thread,
    rate: u32,
}

impl OutputCtl {
    pub(crate) fn new(rate: u32) -> Arc<Self> {
        use std::sync::atomic::{AtomicBool, AtomicU64};
        Arc::new(OutputCtl {
            voice_on: AtomicBool::new(true),
            program_on: AtomicBool::new(true),
            live: AtomicBool::new(true),
            faded: AtomicBool::new(false),
            silent_frames: AtomicU64::new(0),
            waiter: std::thread::current(),
            rate,
        })
    }

    /// Deafen (false) / undeafen: the voices' sum ramps over 5 ms.
    pub fn set_voice(&self, on: bool) {
        self.voice_on.store(on, std::sync::atomic::Ordering::Release);
    }

    pub fn set_program(&self, on: bool) {
        self.program_on.store(on, std::sync::atomic::Ordering::Release);
    }

    /// Start the fade to silence. One way: a stream is closed after it.
    pub fn fade_out(&self) {
        self.live.store(false, std::sync::atomic::Ordering::Release);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_live(&self) -> bool {
        self.live.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn is_faded(&self) -> bool {
        self.faded.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Milliseconds of silence the device has been handed since the fade.
    pub fn silent_ms(&self) -> u64 {
        self.silent_frames.load(std::sync::atomic::Ordering::Acquire) * 1000 / self.rate.max(1) as u64
    }

    /// Fade out and wait for the callback to report it (it takes 5 ms of
    /// audio, so one or two callbacks), then for `flush_ms` of silence to be
    /// handed to the device, at most `max` altogether (a device whose callback
    /// has stopped never reports). Called on the thread that built the stream.
    pub fn fade_out_and_wait(&self, flush_ms: u64, max: std::time::Duration) {
        self.fade_out();
        let deadline = Instant::now() + max;
        while !(self.is_faded() && self.silent_ms() >= flush_ms) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            std::thread::park_timeout(deadline - now);
        }
    }

    #[inline]
    fn note_silence(&self, frames: usize) {
        use std::sync::atomic::Ordering::{AcqRel, Release};
        let before = self.silent_frames.fetch_add(frames as u64, AcqRel);
        if !self.faded.swap(true, Release) {
            self.waiter.unpark();
        }
        // Wake the waiter again as each further 10 ms of silence goes out
        // (it may be waiting for the device's buffer to play out).
        let step = (self.rate as u64 / 100).max(1);
        if before / step != (before + frames as u64) / step {
            self.waiter.unpark();
        }
    }
}

/// The callback's own gain state for an `OutputCtl`.
struct Gains {
    voice: f32,
    program: f32,
    master: f32,
    /// Per-frame step of a 5 ms ramp.
    step: f32,
}

impl Gains {
    fn new(rate: u32) -> Self {
        Gains { voice: 1.0, program: 1.0, master: 1.0, step: 200.0 / rate.max(1) as f32 }
    }
    #[inline]
    fn approach(g: &mut f32, target: f32, step: f32) {
        if *g < target {
            *g = (*g + step).min(target);
        } else if *g > target {
            *g = (*g - step).max(target);
        }
    }
}

/// `x` (a normalized f32 sample) at gain `g`; exact at unity.
#[inline]
fn f32_scaled(x: f32, g: f32) -> f32 {
    if g == 1.0 { x } else { x * g }
}

/// The main output's mix, one device callback at a time: every peer's f32 voice
/// ring summed, plus stream audio when it plays on this device (`stream`)
/// and the interface sounds (`cues`), peak-limited and converted to the
/// device's format. Held by the callback; `render` is the callback's whole
/// body, so tests drive it without a device.
pub(crate) struct OutputMix {
    n: usize,
    peers: PeerList,
    /// Stream audio's f32 ring and its stereo flag; None for the voice-only
    /// output (stream audio on a separate device).
    stream: Option<(Arc<std::sync::Mutex<HeapCons<f32>>>, Arc<std::sync::atomic::AtomicBool>)>,
    pull_stats: Arc<OutputPullStats>,
    ctl: Arc<OutputCtl>,
    gains: Gains,
    cues: CueVoices,
    soundboard: SoundboardVoices,
    /// The voices' f32 sum for one pass of at most `MIX_CHUNK` frames.
    voice_acc: Box<[(f32, f32)]>,
    /// Master bus peak limiter for multi-speaker / stream / cue sums.
    limiter: PeakLimiter,
}

impl OutputMix {
    #[allow(dead_code)]
    pub(crate) fn new(
        out_ch: u16,
        peers: PeerList,
        stream: Option<(Arc<std::sync::Mutex<HeapCons<f32>>>, Arc<std::sync::atomic::AtomicBool>)>,
        pull_stats: Arc<OutputPullStats>,
        ctl: Arc<OutputCtl>,
        cues: CueVoices,
    ) -> Self {
        let (_sb_bus, soundboard) = SoundboardBus::new(ctl.rate, None, u64::MAX, None);
        Self::with_soundboard(out_ch, peers, stream, pull_stats, ctl, cues, soundboard)
    }

    pub(crate) fn with_soundboard(
        out_ch: u16,
        peers: PeerList,
        stream: Option<(Arc<std::sync::Mutex<HeapCons<f32>>>, Arc<std::sync::atomic::AtomicBool>)>,
        pull_stats: Arc<OutputPullStats>,
        ctl: Arc<OutputCtl>,
        cues: CueVoices,
        soundboard: SoundboardVoices,
    ) -> Self {
        // `max(1)` guards against a 0-channel device reaching `chunks_exact_mut`.
        let gains = Gains::new(ctl.rate);
        let limiter = PeakLimiter::new(ctl.rate);
        let voice_acc = vec![(0.0, 0.0); MIX_CHUNK].into_boxed_slice();
        OutputMix { n: out_ch.max(1) as usize, peers, stream, pull_stats, ctl, gains, cues, soundboard, voice_acc, limiter }
    }

    pub(crate) fn render<T>(&mut self, data: &mut [T])
    where
        T: SizedSample + FromSample<f32>,
    {
        use std::sync::atomic::Ordering::Acquire;
        let n = self.n;
        let pull_stats = &self.pull_stats;
        let frames = data.len() / n;
        let live = self.ctl.live.load(Acquire);
        if live {
            pull_stats.record(frames);
        }
        self.cues.begin();
        self.soundboard.begin();
        let target_voice = if self.ctl.voice_on.load(Acquire) { 1.0 } else { 0.0 };
        let target_program = if self.ctl.program_on.load(Acquire) { 1.0 } else { 0.0 };
        let target_master = if live { 1.0 } else { 0.0 };
        if self.gains.master == 0.0 && target_master == 0.0 {
            // Faded out and about to be closed: silence, rings untouched.
            let silence = T::from_sample(0.0f32);
            for sample in data.iter_mut() { *sample = silence; }
            self.ctl.note_silence(frames);
            self.cues.end(frames);
            self.soundboard.end(frames);
            return;
        }
        let peer_snapshot = self.peers.load();
        // A peer whose ring holds audio, but less than this period: zeros
        // get spliced into its voice. Read under its lock, as its samples are.
        let mut short = false;

        // The stream-audio ring's lock is the pipeline's for an instant now
        // and then (it empties the ring on a device switch): stream audio
        // sits this period out, the voices and sounds play on. Writing the
        // whole period as silence, as before, cut every voice mid-wave.
        let mut stream_guard = match &self.stream {
            None => None,
            Some((stream_cons_out, _)) => stream_cons_out.try_lock().ok(),
        };
        let stream_ring_stereo = self
            .stream
            .as_ref()
            .is_some_and(|(_, flag)| flag.load(std::sync::atomic::Ordering::Relaxed));

        let mut aec_guard = pull_stats.try_lock_aec();
        let step = self.gains.step;
        for (pass, chunk) in data.chunks_mut(MIX_CHUNK * n).enumerate() {
            let pass_frames = chunk.len() / n;
            let acc = &mut self.voice_acc[..pass_frames];
            acc.fill((0.0, 0.0));
            // Each peer's frames for this pass, one peer at a time under its
            // own lock (a peer whose lock the pipeline holds this instant sits
            // the pass out). Read the stereo flag under the lock, so a
            // mono↔stereo switch never misaligns the ring.
            let mut any_peer_stereo = false;
            for p in peer_snapshot.iter() {
                let Ok(mut g) = p.cons.try_lock() else { continue };
                let stereo = p.stereo.load(Acquire);
                if pass == 0 {
                    let need = if stereo { frames * 2 } else { frames };
                    let a = g.occupied_len();
                    short |= a > 0 && a < need;
                }
                any_peer_stereo |= stereo;
                add_peer_voice(acc, &mut g, stereo);
            }
            let render_stereo = n >= 2 && (stream_ring_stereo || any_peer_stereo || self.soundboard.has_live_stereo());

            for (frame, &(raw_vl, raw_vr)) in chunk.chunks_exact_mut(n).zip(self.voice_acc[..pass_frames].iter()) {
                Gains::approach(&mut self.gains.voice, target_voice, step);
                Gains::approach(&mut self.gains.program, target_program, step);
                Gains::approach(&mut self.gains.master, target_master, step);
                let (gp, gm) = (self.gains.program, self.gains.master);
                let vg = self.gains.voice * gp;
                let vl = if vg == 1.0 { raw_vl } else { raw_vl * vg };
                let vr = if vg == 1.0 { raw_vr } else { raw_vr * vg };
                let c = self.cues.sample() as f32 / 32768.0;
                let (raw_sbl, raw_sbr) = self.soundboard.sample_stereo();
                let sbl = raw_sbl * vg;
                let sbr = raw_sbr * vg;
                if render_stereo {
                    let (sl, sr) = match (&mut stream_guard, stream_ring_stereo) {
                        // A pair whole or nothing (as a peer's voice).
                        (Some(g), true) if g.occupied_len() >= 2 => (
                            f32_scaled(g.try_pop().unwrap_or(0.0), gp),
                            f32_scaled(g.try_pop().unwrap_or(0.0), gp),
                        ),
                        (Some(_), true) => (0.0, 0.0),
                        (Some(g), false) => {
                            let s = f32_scaled(g.try_pop().unwrap_or(0.0), gp);
                            (s, s)
                        }
                        (None, _) => (0.0, 0.0),
                    };
                    let (mut ml, mut mr) = self.limiter.process_stereo(vl + sbl + sl + c, vr + sbr + sr + c);
                    if gm != 1.0 {
                        ml *= gm;
                        mr *= gm;
                    }
                    let mono = (ml + mr) * 0.5;
                    pull_stats.tap_push(mono);
                    if let Some(ref mut aec) = aec_guard {
                        let _ = aec.try_push(mono);
                    }
                    let left = T::from_sample(ml);
                    let right = T::from_sample(mr);
                    frame[0] = left;
                    frame[1] = right;
                    for ch in &mut frame[2..] { *ch = left; }
                } else {
                    let v = if any_peer_stereo { (vl + vr) * 0.5 } else { vl };
                    let sb = (sbl + sbr) * 0.5;
                    let s = match (&mut stream_guard, stream_ring_stereo) {
                        // Mono output device reading a stereo stream ring: fold (L + R) / 2
                        // whole pair at a time instead of dropping R.
                        (Some(g), true) if g.occupied_len() >= 2 => {
                            let l = g.try_pop().unwrap_or(0.0);
                            let r = g.try_pop().unwrap_or(0.0);
                            f32_scaled((l + r) * 0.5, gp)
                        }
                        (Some(_), true) => 0.0,
                        (Some(g), false) => f32_scaled(g.try_pop().unwrap_or(0.0), gp),
                        (None, _) => 0.0,
                    };
                    let mut m = self.limiter.process_mono(v + sb + s + c);
                    if gm != 1.0 {
                        m *= gm;
                    }
                    pull_stats.tap_push(m);
                    if let Some(ref mut aec) = aec_guard {
                        let _ = aec.try_push(m);
                    }
                    let mixed = T::from_sample(m);
                    for ch in frame.iter_mut() { *ch = mixed; }
                }
            }
        }
        if short {
            pull_stats.note_short();
        }
        self.cues.end(frames);
        self.soundboard.end(frames);
    }
}

/// Voice + stream mix (main output).
fn output_mix_cb<T>(mix: &SharedMix<OutputMix>) -> impl FnMut(&mut [T], &cpal::OutputCallbackInfo)
where
    T: SizedSample + FromSample<f32>,
{
    let mut mix = mix.take();
    move |data: &mut [T], _: &cpal::OutputCallbackInfo| mix.render(data)
}

/// Stream audio only (separate stream-output device), with stereo support and
/// zero-latency peak limiting.
pub(crate) struct StreamMix {
    n: usize,
    stream_cons_out: Arc<std::sync::Mutex<HeapCons<f32>>>,
    pb_stereo: Arc<std::sync::atomic::AtomicBool>,
    pull_stats: Arc<OutputPullStats>,
    ctl: Arc<OutputCtl>,
    gains: Gains,
    limiter: PeakLimiter,
}

impl StreamMix {
    pub(crate) fn new(
        out_ch: u16,
        stream_cons_out: Arc<std::sync::Mutex<HeapCons<f32>>>,
        pb_stereo: Arc<std::sync::atomic::AtomicBool>,
        pull_stats: Arc<OutputPullStats>,
        ctl: Arc<OutputCtl>,
    ) -> Self {
        let gains = Gains::new(ctl.rate);
        let limiter = PeakLimiter::new(ctl.rate);
        StreamMix { n: out_ch.max(1) as usize, stream_cons_out, pb_stereo, pull_stats, ctl, gains, limiter }
    }

    pub(crate) fn render<T>(&mut self, data: &mut [T])
    where
        T: SizedSample + FromSample<f32>,
    {
        let n = self.n;
        let live = self.ctl.live.load(std::sync::atomic::Ordering::Acquire);
        if live {
            self.pull_stats.record(data.len() / n);
        }
        // The stream is being closed (a device switch, the session's end):
        // a 5 ms fade, then silence with the ring left alone.
        let target_master = if live { 1.0 } else { 0.0 };
        if self.gains.master == 0.0 && target_master == 0.0 {
            let silence = T::from_sample(0.0f32);
            for sample in data.iter_mut() { *sample = silence; }
            self.ctl.note_silence(data.len() / n);
            return;
        }
        let Ok(mut guard) = self.stream_cons_out.try_lock() else {
            let silence = T::from_sample(0.0f32);
            for sample in data.iter_mut() { *sample = silence; }
            return;
        };
        let is_stereo = self.pb_stereo.load(std::sync::atomic::Ordering::Relaxed);
        let step = self.gains.step;
        // Exactly the ring's sample at unity gain.
        let gain = |g: &mut Gains| {
            Gains::approach(&mut g.master, target_master, step);
            g.master
        };
        let at = |s: f32, g: f32| if g == 1.0 { s } else { s * g };
        // A stereo ring gives a pair whole or nothing: half of one taken now
        // would pair every later sample with the wrong one.
        if n == 1 {
            for sample in data.iter_mut() {
                let g = gain(&mut self.gains);
                let s = if is_stereo {
                    if guard.occupied_len() >= 2 {
                        let l = guard.try_pop().unwrap_or(0.0);
                        let r = guard.try_pop().unwrap_or(0.0);
                        (l + r) * 0.5
                    } else {
                        0.0
                    }
                } else {
                    guard.try_pop().unwrap_or(0.0)
                };
                *sample = T::from_sample(at(self.limiter.process_mono(s), g));
            }
        } else {
            for frame in data.chunks_exact_mut(n) {
                let g = gain(&mut self.gains);
                if is_stereo && n >= 2 {
                    let (l, r) = if guard.occupied_len() >= 2 {
                        (guard.try_pop().unwrap_or(0.0), guard.try_pop().unwrap_or(0.0))
                    } else {
                        (0.0, 0.0)
                    };
                    let (ll, lr) = self.limiter.process_stereo(l, r);
                    let sl = T::from_sample(at(ll, g));
                    let sr = T::from_sample(at(lr, g));
                    frame[0] = sl;
                    frame[1] = sr;
                    for ch in &mut frame[2..] { *ch = sl; }
                } else {
                    let s = self.limiter.process_mono(guard.try_pop().unwrap_or(0.0));
                    let out = T::from_sample(at(s, g));
                    for ch in frame.iter_mut() { *ch = out; }
                }
            }
        }
    }
}

fn stream_only_cb<T>(mix: &SharedMix<StreamMix>) -> impl FnMut(&mut [T], &cpal::OutputCallbackInfo)
where
    T: SizedSample + FromSample<f32>,
{
    let mut mix = mix.take();
    move |data: &mut [T], _: &cpal::OutputCallbackInfo| mix.render(data)
}

/// A mix on its way into a stream's callback. The build macros below make
/// one callback per sample format and per buffer-size attempt, each from the
/// same arguments, but only the stream that is kept runs: the mix moves into
/// a callback when it is made and back out if that stream is not built.
pub(crate) struct SharedMix<M>(Arc<std::sync::Mutex<Option<M>>>);

impl<M> Clone for SharedMix<M> {
    fn clone(&self) -> Self {
        SharedMix(Arc::clone(&self.0))
    }
}

impl<M> SharedMix<M> {
    pub(crate) fn new(mix: M) -> Self {
        SharedMix(Arc::new(std::sync::Mutex::new(Some(mix))))
    }
    fn take(&self) -> Returning<M> {
        Returning { mix: self.0.lock().unwrap().take(), home: Arc::clone(&self.0) }
    }
}

/// The mix inside a callback; goes back to its `SharedMix` when the callback
/// is dropped (a failed build, or the stream's end).
struct Returning<M> {
    mix: Option<M>,
    home: Arc<std::sync::Mutex<Option<M>>>,
}

impl<M> std::ops::Deref for Returning<M> {
    type Target = M;
    fn deref(&self) -> &M {
        self.mix.as_ref().expect("one callback holds the mix")
    }
}

impl<M> std::ops::DerefMut for Returning<M> {
    fn deref_mut(&mut self) -> &mut M {
        self.mix.as_mut().expect("one callback holds the mix")
    }
}

impl<M> Drop for Returning<M> {
    fn drop(&mut self) {
        if let (Some(m), Ok(mut home)) = (self.mix.take(), self.home.lock()) {
            *home = Some(m);
        }
    }
}

/// Dispatch a playback-callback maker across the device's sample format. The
/// maker is invoked with the concrete `T`; the format arm picks it. `$mk` is a
/// generic fn and each of its owned args is cloned per arm (Arc clones are
/// cheap; only one arm is ever built at runtime).
macro_rules! build_output_dispatch {
    ($device:expr, $cfg:expr, $fmt:expr, $mk:ident ( $($arg:expr),* $(,)? )) => {{
        use cpal::SampleFormat as F;
        match $fmt {
            F::I16 => $device.build_output_stream($cfg, $mk::<i16>($($arg),*), playback_stream_err, None),
            F::U16 => $device.build_output_stream($cfg, $mk::<u16>($($arg),*), playback_stream_err, None),
            F::I32 => $device.build_output_stream($cfg, $mk::<i32>($($arg),*), playback_stream_err, None),
            _ => $device.build_output_stream($cfg, $mk::<f32>($($arg),*), playback_stream_err, None),
        }
    }};
}

// ── Output stream builders ───────────────────────────────────────────────────

/// A live output stream and the handles to its callback.
pub struct OutputHandle {
    /// The open stream (a `cpal::Stream`): held to keep the device open,
    /// dropping it closes it.
    #[allow(dead_code)]
    pub(crate) stream: Box<dyn std::any::Any>,
    pub rate: u32,
    #[cfg(target_os = "macos")]
    pub(crate) audio_device_id: u32,
    pub ctl: Arc<OutputCtl>,
    /// Where interface sounds are sent while this stream is the voice
    /// output; None for the stream-audio-only output.
    pub(crate) cues: Option<Arc<CueBus>>,
    /// Where community soundboards are mixed while this stream is the voice output.
    pub(crate) soundboard: Option<Arc<SoundboardBus>>,
}

/// The device's buffer as we ask for it (`preferred_buffer_frames`), in ms:
/// how much silence follows a fade-out before a stream is closed, so the
/// fade itself has been played.
pub(crate) const DEVICE_BUFFER_MS: u64 = 40;

fn started(stream: cpal::Stream, what: &str, event_tx: &std::sync::mpsc::Sender<VoiceEvent>) -> Option<cpal::Stream> {
    if let Err(e) = stream.play() {
        let _ = event_tx.send(VoiceEvent::Error(format!("Failed to start {}: {}", what, e)));
        return None;
    }
    Some(stream)
}

/// The main output: voice, interface sounds, and stream audio too when
/// `stream` is given (else it plays on a separate device). The ring buffers
/// carry i16 samples at the output device's native rate — all resampling
/// happens in the main loop. Built in the device's native sample format (see
/// build_output_dispatch!): the mix sums each peer's ring as i32, adds stream
/// audio, soft-limits, and converts to the device format.
pub fn build_output_stream(
    host: &cpal::Host,
    device_name: Option<&str>,
    peers: PeerList,
    stream: Option<(Arc<std::sync::Mutex<HeapCons<f32>>>, Arc<std::sync::atomic::AtomicBool>)>,
    pull_stats: Arc<OutputPullStats>,
    event_tx: &std::sync::mpsc::Sender<VoiceEvent>,
) -> Option<OutputHandle> {
    let label = if stream.is_some() { "Output" } else { "Voice output" };
    let what = if stream.is_some() { "output stream" } else { "voice output stream" };
    let _open = device_open_lock();
    let output_device = resolve_playback_device(host, device_name)?;
    let (stream_config, out_ch, fmt) = output_config(&output_device, label);
    let rate = stream_config.sample_rate.0;
    let ctl = OutputCtl::new(rate);
    let (cues, voices) = CueBus::new(rate, std::thread::current(), u64::MAX);
    let (soundboard_bus, soundboard_voices) = SoundboardBus::new(rate, None, u64::MAX, Some(live_activity_waker()));
    let mix = SharedMix::new(OutputMix::with_soundboard(
        out_ch, peers, stream, pull_stats, Arc::clone(&ctl), voices, soundboard_voices,
    ));
    let built = match build_with_buffer_fallback!(stream_config, label, build_output_dispatch!(
        &output_device, stream_config, fmt,
        output_mix_cb(&mix)
    )) {
        Ok(s) => s,
        Err(e) => {
            let _ = event_tx.send(VoiceEvent::Error(format!("Failed to build {}: {}", what, e)));
            return None;
        }
    };
    #[cfg(target_os = "macos")]
    let audio_device_id = output_device.audio_device_id();
    let stream = started(built, what, event_tx)?;
    Some(OutputHandle {
        stream: Box::new(stream),
        rate,
        #[cfg(target_os = "macos")]
        audio_device_id,
        ctl,
        cues: Some(cues),
        soundboard: Some(soundboard_bus),
    })
}

/// Stream audio only (with stereo support), for when it is routed to a
/// separate device. Ring buffer carries normalized f32 at device native rate.
pub fn build_stream_output_stream(
    host: &cpal::Host,
    device_name: Option<&str>,
    stream_cons: Arc<std::sync::Mutex<HeapCons<f32>>>,
    stream_stereo: Arc<std::sync::atomic::AtomicBool>,
    pull_stats: Arc<OutputPullStats>,
    event_tx: &std::sync::mpsc::Sender<VoiceEvent>,
) -> Option<OutputHandle> {
    let _open = device_open_lock();
    let output_device = resolve_playback_device(host, device_name)?;
    let (stream_config, out_ch, fmt) = output_config(&output_device, "Stream output");
    let rate = stream_config.sample_rate.0;
    let ctl = OutputCtl::new(rate);
    let mix = SharedMix::new(StreamMix::new(out_ch, stream_cons, stream_stereo, pull_stats, Arc::clone(&ctl)));
    let built = match build_with_buffer_fallback!(stream_config, "Stream output", build_output_dispatch!(
        &output_device, stream_config, fmt,
        stream_only_cb(&mix)
    )) {
        Ok(s) => s,
        Err(e) => {
            let _ = event_tx.send(VoiceEvent::Error(format!("Failed to build stream output: {}", e)));
            return None;
        }
    };
    #[cfg(target_os = "macos")]
    let audio_device_id = output_device.audio_device_id();
    let stream = started(built, "stream output", event_tx)?;
    Some(OutputHandle {
        stream: Box::new(stream),
        rate,
        #[cfg(target_os = "macos")]
        audio_device_id,
        ctl,
        cues: None,
        soundboard: None,
    })
}

fn cue_cb<T>(mix: &SharedMix<CueMix>) -> impl FnMut(&mut [T], &cpal::OutputCallbackInfo)
where
    T: SizedSample + FromSample<f32>,
{
    let mut mix = mix.take();
    move |data: &mut [T], _: &cpal::OutputCallbackInfo| mix.render(data)
}

/// Minimal mono-ring playback mix for Settings → Audio's "Hear myself" mic test.
pub(crate) struct LoopbackMix {
    n: usize,
    cons: Arc<std::sync::Mutex<HeapCons<i16>>>,
}

impl LoopbackMix {
    fn render<T>(&mut self, data: &mut [T])
    where
        T: SizedSample + FromSample<f32>,
    {
        let Ok(mut guard) = self.cons.try_lock() else {
            let silence = T::from_sample(0.0f32);
            for s in data.iter_mut() { *s = silence; }
            return;
        };
        for frame in data.chunks_exact_mut(self.n) {
            let v = soft_clip(guard.try_pop().unwrap_or(0) as f32 / 32768.0);
            let sample = T::from_sample(v);
            for ch in frame.iter_mut() { *ch = sample; }
        }
    }
}

fn loopback_cb<T>(mix: &SharedMix<LoopbackMix>) -> impl FnMut(&mut [T], &cpal::OutputCallbackInfo)
where
    T: SizedSample + FromSample<f32>,
{
    let mut mix = mix.take();
    move |data: &mut [T], _: &cpal::OutputCallbackInfo| mix.render(data)
}

/// Mono playback stream for the microphone test's "Hear myself" loopback.
/// Returns the running stream and the device's native sample rate.
pub(crate) fn build_loopback_output_stream(
    host: &cpal::Host,
    device_name: Option<&str>,
    cons: Arc<std::sync::Mutex<HeapCons<i16>>>,
) -> Option<(cpal::Stream, u32)> {
    let _open = device_open_lock();
    let output_device = resolve_playback_device(host, device_name)?;
    let (stream_config, out_ch, fmt) = output_config(&output_device, "Mic test loopback");
    let rate = stream_config.sample_rate.0;
    let mix = SharedMix::new(LoopbackMix { n: out_ch.max(1) as usize, cons });
    let built = build_with_buffer_fallback!(stream_config, "Mic test loopback", build_output_dispatch!(
        &output_device, stream_config, fmt,
        loopback_cb(&mix)
    ));
    match built {
        Ok(stream) => match stream.play() {
            Ok(()) => Some((stream, rate)),
            Err(e) => {
                log::warn!("[mic-test] failed to start loopback output: {}", e);
                None
            }
        },
        Err(e) => {
            log::warn!("[mic-test] failed to build loopback output: {}", e);
            None
        }
    }
}

/// The interface sounds' own stream, for when no voice output is live
/// (cue.rs). `make(rate, channels)` builds its mix.
pub(crate) fn build_cue_output_stream(
    host: &cpal::Host,
    device_name: Option<&str>,
    make: Box<dyn FnOnce(u32, u16) -> CueMix + Send>,
) -> Option<cpal::Stream> {
    let _open = device_open_lock();
    let output_device = resolve_playback_device(host, device_name)?;
    let (stream_config, out_ch, fmt) = output_config(&output_device, "Sounds output");
    let mix = SharedMix::new(make(stream_config.sample_rate.0, out_ch));
    let built = build_with_buffer_fallback!(stream_config, "Sounds output", build_output_dispatch!(
        &output_device, stream_config, fmt,
        cue_cb(&mix)
    ));
    match built {
        Ok(stream) => match stream.play() {
            Ok(()) => Some(stream),
            Err(e) => {
                log::warn!("[cue] failed to start the sounds output: {}", e);
                None
            }
        },
        Err(e) => {
            log::warn!("[cue] failed to build the sounds output: {}", e);
            None
        }
    }
}

fn sb_preview_cb<T>(mix: &SharedMix<SoundboardPreviewMix>) -> impl FnMut(&mut [T], &cpal::OutputCallbackInfo)
where
    T: SizedSample + FromSample<f32>,
{
    let mut mix = mix.take();
    move |data: &mut [T], _: &cpal::OutputCallbackInfo| mix.render(data)
}

/// Short-lived stereo output stream for soundboard previews outside a voice session.
pub(crate) fn build_soundboard_preview_stream(
    device_name: Option<&str>,
    make: Box<dyn FnOnce(u32, u16) -> SoundboardPreviewMix + Send>,
) -> Option<cpal::Stream> {
    let host = cpal::default_host();
    let _open = device_open_lock();
    let output_device = resolve_playback_device(&host, device_name)?;
    let (stream_config, out_ch, fmt) = output_config(&output_device, "Soundboard preview");
    let mix = SharedMix::new(make(stream_config.sample_rate.0, out_ch));
    let built = build_with_buffer_fallback!(stream_config, "Soundboard preview", build_output_dispatch!(
        &output_device, stream_config, fmt,
        sb_preview_cb(&mix)
    ));
    match built {
        Ok(stream) => match stream.play() {
            Ok(()) => Some(stream),
            Err(e) => {
                log::warn!("[soundboard] failed to start preview output: {}", e);
                None
            }
        },
        Err(e) => {
            log::warn!("[soundboard] failed to build preview output: {}", e);
            None
        }
    }
}

#[cfg(test)]
pub(crate) mod mix_tests {
    //! The output mixes driven as the device would drive them, without one.
    use super::*;
    use crate::media::cue::tests::file;
    use ringbuf::{traits::Split, HeapRb};
    use std::sync::atomic::AtomicBool;

    pub(crate) struct Rig {
        pub mix: OutputMix,
        pub ctl: Arc<OutputCtl>,
        pub cues: Arc<CueBus>,
        pub voice: HeapProd<f32>,
        pub stream: HeapProd<f32>,
        pub stream_cons: Arc<std::sync::Mutex<HeapCons<f32>>>,
        pub stereo: Arc<AtomicBool>,
        pub pull: Arc<OutputPullStats>,
    }

    /// A main output at 48 kHz with one peer and (if `with_stream`) stream
    /// audio in its mix.
    pub(crate) fn rig(channels: u16, with_stream: bool) -> Rig {
        let (voice, vcons) = HeapRb::<f32>::new(48_000 * 4).split();
        let (stream, scons) = HeapRb::<f32>::new(48_000 * 4).split();
        let peers: PeerList = Arc::new(ArcSwap::from_pointee(vec![PeerOutput {
            username: "101".into(),
            cons: Arc::new(std::sync::Mutex::new(vcons)),
            stereo: Arc::new(AtomicBool::new(false)),
        }]));
        let stream_cons = Arc::new(std::sync::Mutex::new(scons));
        let stereo = Arc::new(AtomicBool::new(false));
        let ctl = OutputCtl::new(48_000);
        let (cues, voices) = CueBus::new(48_000, std::thread::current(), u64::MAX);
        let pull = Arc::new(OutputPullStats::new(None));
        let mix = OutputMix::new(
            channels,
            peers,
            with_stream.then(|| (Arc::clone(&stream_cons), Arc::clone(&stereo))),
            Arc::clone(&pull),
            Arc::clone(&ctl),
            voices,
        );
        Rig { mix, ctl, cues, voice, stream, stream_cons, stereo, pull }
    }

    pub(crate) fn tone(freq: f64, amp: f64, n: usize) -> Vec<i16> {
        (0..n).map(|i| ((2.0 * std::f64::consts::PI * freq * i as f64 / 48_000.0).sin() * amp) as i16).collect()
    }

    pub(crate) fn tone_f32(freq: f64, amp: f64, n: usize) -> Vec<f32> {
        tone(freq, amp, n).into_iter().map(|s| s as f32 / 32768.0).collect()
    }

    /// Render `frames` frames in 10 ms callbacks; channel 0 (and 1).
    pub(crate) fn render(mix: &mut OutputMix, channels: usize, frames: usize) -> (Vec<f32>, Vec<f32>) {
        let (mut l, mut r) = (Vec::new(), Vec::new());
        let mut buf = vec![0f32; channels * 480];
        let mut left = frames;
        while left > 0 {
            let n = left.min(480);
            mix.render(&mut buf[..channels * n]);
            for f in buf[..channels * n].chunks_exact(channels) {
                l.push(f[0]);
                r.push(f[channels - 1]);
            }
            left -= n;
        }
        (l, r)
    }

    /// The largest step between neighbouring samples.
    pub(crate) fn max_step(x: &[f32]) -> f32 {
        x.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max)
    }

    /// With no interface sound playing and nothing fading, the mix is voice
    /// plus stream audio through the master peak limiter, bit for bit (mono,
    /// stereo with a mono and with a stereo stream, voice only).
    #[test]
    fn the_mix_is_unchanged_at_rest() {
        let v = tone_f32(180.0, 9_000.0, 4_800);
        let s = tone_f32(410.0, 21_000.0, 9_600);
        for (channels, with_stream, stereo) in [(1, true, false), (2, true, false), (2, true, true), (2, false, false), (6, true, true)] {
            let mut rig = rig(channels, with_stream);
            rig.stereo.store(stereo, std::sync::atomic::Ordering::Relaxed);
            rig.voice.push_slice(&v);
            rig.stream.push_slice(&s);
            let (l, r) = render(&mut rig.mix, channels as usize, 4_800);
            let mut lim = PeakLimiter::new(48_000);
            let render_stereo = channels >= 2 && with_stream && stereo;
            for i in 0..4_800 {
                let vf = v[i];
                let (want_l, want_r) = if !with_stream {
                    let m = lim.process_mono(vf);
                    (m, m)
                } else if render_stereo {
                    lim.process_stereo(vf + s[2 * i], vf + s[2 * i + 1])
                } else if stereo {
                    let m = lim.process_mono(vf + (s[2 * i] + s[2 * i + 1]) * 0.5);
                    (m, m)
                } else {
                    let m = lim.process_mono(vf + s[i]);
                    (m, m)
                };
                // Past stereo, the other channels repeat the left one.
                let want_last = if channels > 2 { want_l } else { want_r };
                assert_eq!((l[i], r[i]), (want_l, want_last), "{channels} ch, stream {with_stream}, stereo {stereo}, frame {i}");
            }
        }
    }

    /// In voice an interface sound is one more term of the sum the limiter
    /// sees: the peer's voice goes on exactly as it was, with the file's
    /// samples added while the sound plays.
    #[test]
    fn a_sound_is_added_to_the_voice_mix() {
        let mut rig = rig(2, true);
        let v = tone_f32(180.0, 4_000.0, 48_000);
        rig.voice.push_slice(&v);
        let (before, _) = render(&mut rig.mix, 2, 960);
        let sound = file("user_join");
        let pcm = sound.at_rate(48_000);
        crate::media::cue::tests::play_on(&rig.cues, &sound);
        let (during, _) = render(&mut rig.mix, 2, pcm.len() + 960);
        let mut lim = PeakLimiter::new(48_000);
        for i in 0..960 {
            assert_eq!(before[i], lim.process_mono(v[i]));
        }
        for i in 0..pcm.len() + 960 {
            let c = pcm.get(i).copied().unwrap_or(0) as f32 / 32768.0;
            assert_eq!(during[i], lim.process_mono(v[960 + i] + c), "frame {i}");
        }
        assert_eq!(rig.cues.busy(), 0);
    }

    /// Even while deafened (`set_voice(false)` silences peer voices), the
    /// `voice_moved` cue still renders sample-exact into the output mix.
    #[test]
    fn voice_moved_cue_plays_while_deafened() {
        let mut rig = rig(2, true);
        let v = tone_f32(180.0, 4_000.0, 48_000);
        rig.voice.push_slice(&v);
        rig.ctl.set_voice(false);
        // Let the 5 ms deafen ramp reach 0.0.
        let _ = render(&mut rig.mix, 2, 480);
        let sound = file("voice_moved");
        let pcm = sound.at_rate(48_000);
        crate::media::cue::tests::play_on(&rig.cues, &sound);
        let (during, _) = render(&mut rig.mix, 2, pcm.len() + 480);
        let mut lim = PeakLimiter::new(48_000);
        assert!(during.iter().any(|&s| s.abs() > 0.05), "voice_moved cue must be audible while deafened");
        for i in 0..pcm.len() + 480 {
            let c = pcm.get(i).copied().unwrap_or(0) as f32 / 32768.0;
            assert_eq!(during[i], lim.process_mono(c), "frame {i}");
        }
        assert_eq!(rig.cues.busy(), 0);
    }

    /// A stream that is about to be closed: everything fades to silence over
    /// 5 ms (no step larger than the tone's own slope plus the ramp's), the
    /// callback then writes silence, leaves the rings alone and reports how
    /// much silence the device got.
    #[test]
    fn closing_an_output_fades_it_out() {
        let mut rig = rig(2, true);
        let amp = 12_000.0;
        rig.voice.push_slice(&tone_f32(300.0, amp, 48_000));
        let (a, _) = render(&mut rig.mix, 2, 4_800);
        rig.ctl.fade_out();
        assert!(!rig.ctl.is_faded());
        let (b, _) = render(&mut rig.mix, 2, 4_800);
        let all: Vec<f32> = a.iter().chain(&b).copied().collect();
        // The tone's largest step, plus the 240-sample ramp's share.
        let slope = (amp as f32 / 32768.0) * (2.0 * std::f32::consts::PI * 300.0 / 48_000.0);
        let bound = slope + (amp as f32 / 32768.0) / 240.0 + 2.0 / 32768.0;
        assert!(max_step(&all) <= bound, "step {} > {}", max_step(&all), bound);
        assert!(b[..200].iter().any(|&s| s != 0.0), "still fading");
        assert!(b[241..].iter().all(|&s| s == 0.0), "silent 5 ms after the fade began");
        assert!(rig.ctl.is_faded());
        // 4,800 frames rendered since: the fade's 480-frame callback, then
        // nine of silence.
        assert_eq!(rig.ctl.silent_ms(), 90);
        // The ring is left alone once silent: 480 frames taken by the fade's
        // callback, none after.
        use ringbuf::traits::Observer;
        assert_eq!(rig.voice.occupied_len(), 48_000 - 4_800 - 480);
    }

    #[test]
    fn aec_render_tap_captures_post_mixer_mono_only_when_active() {
        use ringbuf::traits::{Consumer, Observer, Producer};
        let (voice_prod, vcons) = HeapRb::<f32>::new(4800).split();
        let mut voice = voice_prod;
        let (aec_prod, mut aec_cons) = HeapRb::<f32>::new(4800).split();
        let peers: PeerList = Arc::new(ArcSwap::from_pointee(vec![PeerOutput {
            username: "101".into(),
            cons: Arc::new(std::sync::Mutex::new(vcons)),
            stereo: Arc::new(AtomicBool::new(false)),
        }]));
        let ctl = OutputCtl::new(48_000);
        let (_cues, voices) = CueBus::new(48_000, std::thread::current(), u64::MAX);
        let pull = Arc::new(OutputPullStats::with_aec_render(
            None,
            Some(Arc::new(std::sync::Mutex::new(aec_prod))),
        ));
        let mut mix = OutputMix::new(2, peers, None, Arc::clone(&pull), Arc::clone(&ctl), voices);

        for i in 0..960 {
            let _ = voice.try_push((i as f32 * 0.05).sin() * (12000.0 / 32768.0));
        }

        // Inactive by default: nothing pushed to AEC ring.
        let _ = render(&mut mix, 2, 480);
        assert_eq!(aec_cons.occupied_len(), 0);

        // Active: pushes exact post-mixer mono samples matching rendered output.
        pull.set_aec_active(true);
        let (left, right) = render(&mut mix, 2, 480);
        assert_eq!(aec_cons.occupied_len(), 480);
        for i in 0..480 {
            let tapped = aec_cons.try_pop().unwrap();
            let expected = (left[i] + right[i]) * 0.5;
            assert!((tapped - expected).abs() < 1e-6, "sample {i}: tapped {tapped} != {expected}");
        }
    }

    #[test]
    fn pull_stats_concurrent_record_never_underflows_and_retired_mix_does_not_record() {
        let stats = Arc::new(OutputPullStats::new(None));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let s = Arc::clone(&stats);
                std::thread::spawn(move || {
                    for _ in 0..5_000 {
                        s.record(480);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().expect("concurrent OutputPullStats::record must not panic");
        }
        assert_eq!(stats.callbacks(), 20_000);

        // A retired stream draining silence must not touch the shared OutputPullStats
        // after reset (it would otherwise race with / pollute the replacement stream).
        let mut rig = rig(2, false);
        rig.ctl.fade_out();
        rig.pull.reset();
        let mut buf = vec![0.0f32; 960];
        rig.mix.render(&mut buf);
        rig.mix.render(&mut buf);
        assert_eq!(rig.pull.callbacks(), 0);
        assert_eq!(rig.pull.take_recent_max(), 0);
    }

    #[test]
    fn stereo_peer_voice_preserves_lr_separation_and_mixes_with_mono_peer() {
        use ringbuf::traits::Producer;
        let (mut st_prod, st_cons) = HeapRb::<f32>::new(4800).split();
        let (mut mo_prod, mo_cons) = HeapRb::<f32>::new(4800).split();
        // Stereo peer: +16000/32768 on Left, -8000/32768 on Right.
        for _ in 0..240 {
            let _ = st_prod.try_push(16_000.0 / 32768.0);
            let _ = st_prod.try_push(-8_000.0 / 32768.0);
            // Mono peer: +4000/32768 on both L & R.
            let _ = mo_prod.try_push(4_000.0 / 32768.0);
        }
        let peers: PeerList = Arc::new(ArcSwap::from_pointee(vec![
            PeerOutput {
                username: "studio".into(),
                cons: Arc::new(std::sync::Mutex::new(st_cons)),
                stereo: Arc::new(AtomicBool::new(true)),
                },
            PeerOutput {
                username: "mono".into(),
                cons: Arc::new(std::sync::Mutex::new(mo_cons)),
                stereo: Arc::new(AtomicBool::new(false)),
                },
        ]));
        let ctl = OutputCtl::new(48_000);
        let (_cues, voices) = CueBus::new(48_000, std::thread::current(), u64::MAX);
        let pull = Arc::new(OutputPullStats::new(None));
        let mut mix = OutputMix::new(2, peers, None, pull, ctl, voices);
        let mut out = vec![0.0f32; 480];
        mix.render(&mut out);

        // Expected: L = (16000 + 4000) / 32768 = +0.610, R = (-8000 + 4000) / 32768 = -0.122
        let l = out[200];
        let r = out[201];
        assert!((l - (20_000.0 / 32768.0)).abs() < 0.01, "expected L≈0.610, got {l}");
        assert!((r - (-4_000.0 / 32768.0)).abs() < 0.01, "expected R≈-0.122, got {r}");
    }

    #[test]
    fn peak_limiter_is_transparent_below_threshold_clean_above_and_sanitizes_nan() {
        let mut lim = PeakLimiter::new(48_000);

        // Bit-exact transparency below threshold (0.85).
        for i in 0..960 {
            let x = (2.0 * std::f32::consts::PI * 300.0 * i as f32 / 48_000.0).sin() * 0.80;
            assert_eq!(lim.process_mono(x), x, "below threshold must be bit-exact");
        }

        // Boosted 200 Hz vocal fundamental at 300% loudness (+15.85 dB ≈ 6.2× amplitude
        // on a 0.5 peak → 3.1 peak): must stay strictly below CEILING (0.96) with far
        // lower harmonic distortion than memoryless `soft_clip`.
        let n = 4800; // 100 ms
        let mut lim_out = Vec::with_capacity(n);
        let mut sc_out = Vec::with_capacity(n);
        for i in 0..n {
            let x = (2.0 * std::f64::consts::PI * 200.0 * i as f64 / 48_000.0).sin() as f32 * 3.1;
            let y = lim.process_mono(x);
            assert!(y.abs() <= PeakLimiter::CEILING, "sample {i} exceeded ceiling: {y}");
            lim_out.push(y);
            sc_out.push(soft_clip(x));
        }

        // Measure THD (ratio of non-200 Hz energy to 200 Hz fundamental) over the steady
        // second half (50..100 ms, exact integer number of 200 Hz cycles = 10 cycles).
        let thd = |sig: &[f32]| -> f64 {
            let m = sig.len() as f64;
            let (mut re, mut im, mut total) = (0.0f64, 0.0f64, 0.0f64);
            for (i, &s) in sig.iter().enumerate() {
                let v = s as f64;
                total += v * v;
                let a = 2.0 * std::f64::consts::PI * 200.0 * i as f64 / 48_000.0;
                re += v * a.cos();
                im += v * a.sin();
            }
            let fund = 2.0 * (re * re + im * im) / m;
            let noise = (total - fund).max(0.0);
            (noise / fund.max(1e-12)).sqrt()
        };
        let lim_thd = thd(&lim_out[2400..]);
        let sc_thd = thd(&sc_out[2400..]);
        assert!(lim_thd < 0.01, "PeakLimiter steady-state THD should be <1%, got {:.2}%", lim_thd * 100.0);
        assert!(sc_thd > 0.15, "reference soft_clip should show heavy distortion, got {:.2}%", sc_thd * 100.0);

        // Stereo-linked limiting preserves exact L/R ratio.
        lim.reset();
        let (l, r) = lim.process_stereo(2.0, 1.0);
        assert!((l / r - 2.0).abs() < 1e-6, "stereo link must preserve L/R ratio: l={l}, r={r}");
        assert!(l <= PeakLimiter::CEILING);

        // NaN / Inf are sanitized to 0.0 without poisoning state.
        assert_eq!(lim.process_mono(f32::NAN), 0.0);
        assert_eq!(lim.process_mono(f32::INFINITY), 0.0);
        assert!(lim.process_mono(0.25).is_finite());

        // Release recovers smoothly back to exact unity after silence.
        for _ in 0..48_000 {
            let _ = lim.process_mono(0.0);
        }
        assert_eq!(lim.process_mono(0.5), 0.5, "limiter must recover to exact unity");
    }

    #[test]
    fn boosted_peer_does_not_duck_other_peers_in_shared_mix() {
        use crate::media::peer::PeerAudio;
        let now = std::time::Instant::now();
        let mut loud = PeerAudio::new("loud".into(), 48_000, now);
        let mut normal = PeerAudio::new("normal".into(), 48_000, now);

        // Loud peer boosted to 300% (6.2×) shouting at peak ~3.1; normal peer talking at 0.20.
        let mut loud_frame = [0.0f32; 960];
        let mut normal_frame = [0.0f32; 960];
        for i in 0..960 {
            let t = i as f32 / 48_000.0;
            loud_frame[i] = (2.0 * std::f32::consts::PI * 220.0 * t).sin() * 3.1;
            normal_frame[i] = (2.0 * std::f32::consts::PI * 1000.0 * t).sin() * 0.20;
        }
        for _ in 0..3 {
            loud.push_voice_frame(&loud_frame);
            normal.push_voice_frame(&normal_frame);
        }

        // Because PeerAudio limits per-peer before the f32 ring, `loud`'s ring stays bounded
        // below CEILING (0.96) instead of entering OutputMix at 3.1 and ducking `normal` by ~10 dB.
        let loud_h = loud.output_handle();
        let normal_h = normal.output_handle();
        let peers: PeerList = Arc::new(ArcSwap::from_pointee(vec![loud_h, normal_h]));
        let ctl = OutputCtl::new(48_000);
        let (_cues, voices) = CueBus::new(48_000, std::thread::current(), u64::MAX);
        let pull = Arc::new(OutputPullStats::new(None));
        let mut mix = OutputMix::new(2, peers, None, pull, ctl, voices);

        let (out, _) = render(&mut mix, 2, 2400);
        // Check 1000 Hz (normal peer's tone) energy in the steady second half:
        // must stay within ~2 dB of 0.20 (without per-peer limiting it would be ducked by ~10 dB).
        let seg = &out[960..1920];
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (i, &s) in seg.iter().enumerate() {
            let a = 2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48_000.0;
            re += s as f64 * a.cos();
            im += s as f64 * a.sin();
        }
        let amp_1k = 2.0 * (re * re + im * im).sqrt() / seg.len() as f64;
        assert!(
            amp_1k > 0.14,
            "normal peer (0.20) must not be heavily ducked by boosted shouter, got 1kHz amp {amp_1k:.3}"
        );
    }

    #[test]
    fn stream_mix_folds_stereo_to_mono_on_mono_device() {
        use ringbuf::traits::Producer;
        let (mut prod, cons) = HeapRb::<f32>::new(64).split();
        let cons = Arc::new(std::sync::Mutex::new(cons));
        let stereo = Arc::new(AtomicBool::new(true));
        let mut mix = StreamMix::new(
            1,
            cons,
            stereo,
            Arc::new(OutputPullStats::new(None)),
            OutputCtl::new(48_000),
        );
        // L = 0.2, R = 0.6 → mono device must fold (L + R) * 0.5 = 0.4 (not drop R).
        prod.push_slice(&[0.2, 0.6, -0.4, 0.2]);
        let mut buf = [0.0f32; 2];
        mix.render(&mut buf);
        assert!((buf[0] - 0.4).abs() < 1e-6, "expected 0.4, got {}", buf[0]);
        assert!((buf[1] - -0.1).abs() < 1e-6, "expected -0.1, got {}", buf[1]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_voice_rate_is_asked_for_where_the_range_holds_it() {
        use cpal::{SampleFormat, SampleRate, SupportedBufferSize, SupportedStreamConfig, SupportedStreamConfigRange};

        let buf = SupportedBufferSize::Range { min: 64, max: 16_384 };
        let cfg = |ch, rate, fmt| SupportedStreamConfig::new(ch, SampleRate(rate), buf, fmt);
        let range = |ch, min, max, fmt| {
            SupportedStreamConfigRange::new(ch, SampleRate(min), SampleRate(max), buf, fmt)
        };

        // 1. 44.1 kHz default and a continuous range holding 48 kHz → 48 kHz.
        let picked = at_voice_rate(
            cfg(2, 44_100, SampleFormat::F32),
            [range(2, 1, 384_000, SampleFormat::F32)],
        );
        assert_eq!(picked.sample_rate().0, 48_000);
        assert_eq!(picked.channels(), 2);
        assert_eq!(picked.sample_format(), SampleFormat::F32);

        // 2. 44.1 kHz default and only 44100..=44100 → 44.1 kHz unchanged.
        let default = cfg(2, 44_100, SampleFormat::F32);
        let picked = at_voice_rate(
            default.clone(),
            [range(2, 44_100, 44_100, SampleFormat::F32)],
        );
        assert_eq!(picked, default);

        // 3. Ranges holding 48 kHz only with another channel count or sample format → default unchanged.
        let picked = at_voice_rate(
            default.clone(),
            [
                range(1, 1, 384_000, SampleFormat::F32),
                range(2, 1, 384_000, SampleFormat::I16),
            ],
        );
        assert_eq!(picked, default);

        // 4. 48 kHz default → unchanged.
        let default_48k = cfg(2, 48_000, SampleFormat::F32);
        let picked = at_voice_rate(
            default_48k.clone(),
            [range(2, 44_100, 44_100, SampleFormat::F32)],
        );
        assert_eq!(picked, default_48k);

        // 5. Several ranges, the matching one second → 48 kHz.
        let picked = at_voice_rate(
            default,
            [
                range(2, 44_100, 44_100, SampleFormat::F32),
                range(2, 48_000, 96_000, SampleFormat::F32),
            ],
        );
        assert_eq!(picked.sample_rate().0, 48_000);
        assert_eq!(picked.channels(), 2);
        assert_eq!(picked.sample_format(), SampleFormat::F32);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pulse_pcm_name_accepts_valid_and_rejects_unsafe_chars() {
        assert_eq!(
            pulse_pcm_name("headphones").as_deref(),
            Some("pulse:DEVICE='headphones'")
        );
        assert_eq!(
            pulse_pcm_name("alsa_output.pci-0000_00_1f.3.analog-stereo:0").as_deref(),
            Some("pulse:DEVICE='alsa_output.pci-0000_00_1f.3.analog-stereo:0'")
        );
        assert_eq!(pulse_pcm_name(""), None);
        assert_eq!(pulse_pcm_name("bad'sink"), None);
        assert_eq!(pulse_pcm_name("bad\"sink"), None);
        assert_eq!(pulse_pcm_name("bad\\sink"), None);
        for ctrl in ['\0', '\n', '\r', '\t', '\x1b', '\x7f', '\u{0085}'] {
            let bad = format!("bad{ctrl}sink");
            assert_eq!(pulse_pcm_name(&bad), None, "expected control char {ctrl:?} to be rejected");
        }
    }

    /// Routes playback and capture to a fresh PipeWire / PulseAudio null sink
    /// via `pulse:DEVICE='<node>'` without touching `PULSE_SINK` / `PULSE_SOURCE`,
    /// and verifies a nonexistent node still opens on the server's default.
    /// Nothing audible: silence into a null sink. Ignored by default: needs a
    /// running PulseAudio / pipewire-pulse server and `pactl`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn pulse_pcm_routes_playback_and_capture_without_env() {
        use std::process::Command;
        use std::time::Duration;

        struct UnloadGuard(String);
        impl Drop for UnloadGuard {
            fn drop(&mut self) {
                let _ = Command::new("pactl")
                    .args(["unload-module", &self.0])
                    .status();
            }
        }

        fn pactl_lines(args: &[&str]) -> Vec<String> {
            let out = Command::new("pactl")
                .args(args)
                .output()
                .expect("pactl");
            assert!(out.status.success(), "pactl {args:?} failed");
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn find_index(kind: &str, wanted_name: &str) -> Option<String> {
            pactl_lines(&["list", "short", kind]).into_iter().find_map(|line| {
                let mut cols = line.split('\t');
                let idx = cols.next()?;
                let name = cols.next()?;
                (name == wanted_name).then(|| idx.to_owned())
            })
        }

        fn build_silent_output(
            dev: &cpal::Device,
            cfg: &cpal::StreamConfig,
            fmt: cpal::SampleFormat,
        ) -> Result<cpal::Stream, cpal::BuildStreamError> {
            use cpal::SampleFormat as F;
            match fmt {
                F::I16 => dev.build_output_stream(cfg, |d: &mut [i16], _| d.fill(0), playback_stream_err, None),
                F::U16 => dev.build_output_stream(cfg, |d: &mut [u16], _| d.fill(u16::EQUILIBRIUM), playback_stream_err, None),
                F::I32 => dev.build_output_stream(cfg, |d: &mut [i32], _| d.fill(0), playback_stream_err, None),
                _ => dev.build_output_stream(cfg, |d: &mut [f32], _| d.fill(0.0), playback_stream_err, None),
            }
        }

        fn build_discard_input(
            dev: &cpal::Device,
            cfg: &cpal::StreamConfig,
            fmt: cpal::SampleFormat,
        ) -> Result<cpal::Stream, cpal::BuildStreamError> {
            use cpal::SampleFormat as F;
            match fmt {
                F::I16 => dev.build_input_stream(cfg, |_: &[i16], _| {}, capture_stream_err, None),
                F::U16 => dev.build_input_stream(cfg, |_: &[u16], _| {}, capture_stream_err, None),
                F::I32 => dev.build_input_stream(cfg, |_: &[i32], _| {}, capture_stream_err, None),
                _ => dev.build_input_stream(cfg, |_: &[f32], _| {}, capture_stream_err, None),
            }
        }

        let prev_sink = std::env::var_os("PULSE_SINK");
        let prev_source = std::env::var_os("PULSE_SOURCE");

        let sink_name = format!("decibell-test-{}", std::process::id());
        let monitor_name = format!("{sink_name}.monitor");
        let out = Command::new("pactl")
            .args(["load-module", "module-null-sink", &format!("sink_name={sink_name}")])
            .output()
            .expect("pactl load-module");
        let module = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert!(out.status.success() && !module.is_empty(), "load-module failed");
        let _guard = UnloadGuard(module);

        let deadline = Instant::now() + Duration::from_secs(3);
        let (sink_id, source_id) = loop {
            if let (Some(si), Some(so)) = (
                find_index("sinks", &sink_name),
                find_index("sources", &monitor_name),
            ) {
                break (si, so);
            }
            assert!(Instant::now() < deadline, "null sink {sink_name} did not appear");
            std::thread::sleep(Duration::from_millis(25));
        };

        let host = cpal::default_host();

        let pb_dev = resolve_playback_device(&host, Some(&sink_name))
            .expect("resolve_playback_device on null sink");
        let (pb_cfg, _, pb_fmt) = output_config(&pb_dev, "Test playback");
        assert_eq!(pb_cfg.sample_rate.0, 48_000, "playback on null sink should open at 48 kHz");
        let pb_stream = build_silent_output(&pb_dev, &pb_cfg, pb_fmt)
            .expect("build_output_stream on null sink");
        pb_stream.play().expect("start playback stream");

        let cap_dev = resolve_capture_device(&host, Some(&monitor_name))
            .expect("resolve_capture_device on null sink monitor");
        let (cap_cfg, _, cap_fmt) = input_config(&cap_dev);
        assert_eq!(cap_cfg.sample_rate.0, 48_000, "capture on null sink monitor should open at 48 kHz");
        let cap_stream = build_discard_input(&cap_dev, &cap_cfg, cap_fmt)
            .expect("build_input_stream on null sink monitor");
        cap_stream.play().expect("start capture stream");

        std::thread::sleep(Duration::from_millis(300));

        let sink_inputs = pactl_lines(&["list", "short", "sink-inputs"]);
        let source_outputs = pactl_lines(&["list", "short", "source-outputs"]);
        let matched_sink_input = sink_inputs
            .iter()
            .find(|line| line.split('\t').nth(1) == Some(sink_id.as_str()));
        let matched_source_output = source_outputs
            .iter()
            .find(|line| line.split('\t').nth(1) == Some(source_id.as_str()));
        println!(
            "null sink {sink_name} (sink #{sink_id}, monitor #{source_id}):\n  sink-input:    {matched_sink_input:?}\n  source-output: {matched_source_output:?}"
        );
        let sink_input = matched_sink_input.unwrap_or_else(|| {
            panic!("expected a sink-input on sink #{sink_id} ({sink_name}); got: {sink_inputs:?}")
        });
        let source_output = matched_source_output.unwrap_or_else(|| {
            panic!("expected a source-output on source #{source_id} ({monitor_name}); got: {source_outputs:?}")
        });
        assert!(
            sink_input
                .split('\t')
                .nth(4)
                .is_some_and(|spec| spec.split_whitespace().any(|t| t == "48000Hz")),
            "expected 48000Hz sample spec on sink #{sink_id}; got: {sink_input:?}"
        );
        assert!(
            source_output
                .split('\t')
                .nth(4)
                .is_some_and(|spec| spec.split_whitespace().any(|t| t == "48000Hz")),
            "expected 48000Hz sample spec on source #{source_id}; got: {source_output:?}"
        );

        drop(cap_stream);
        drop(pb_stream);

        assert_eq!(std::env::var_os("PULSE_SINK"), prev_sink, "PULSE_SINK was modified");
        assert_eq!(std::env::var_os("PULSE_SOURCE"), prev_source, "PULSE_SOURCE was modified");

        let missing = format!("decibell-nonexistent-{}", std::process::id());
        let missing_pb = resolve_playback_device(&host, Some(&missing))
            .expect("nonexistent playback node should still resolve");
        let (missing_pb_cfg, _, missing_pb_fmt) = output_config(&missing_pb, "Test missing playback");
        let _missing_pb_stream = build_silent_output(&missing_pb, &missing_pb_cfg, missing_pb_fmt)
            .expect("nonexistent playback node should still open");

        let missing_cap = resolve_capture_device(&host, Some(&missing))
            .expect("nonexistent capture node should still resolve");
        let (missing_cap_cfg, _, missing_cap_fmt) = input_config(&missing_cap);
        let _missing_cap_stream = build_discard_input(&missing_cap, &missing_cap_cfg, missing_cap_fmt)
            .expect("nonexistent capture node should still open");

        assert_eq!(std::env::var_os("PULSE_SINK"), prev_sink, "PULSE_SINK was modified on fallback");
        assert_eq!(std::env::var_os("PULSE_SOURCE"), prev_source, "PULSE_SOURCE was modified on fallback");
    }

    #[test]
    fn device_name_normalization_and_comms_sentinel() {
        assert_eq!(normalize_device_name(None), None);
        assert_eq!(normalize_device_name(Some(String::new())), None);
        assert_eq!(normalize_device_name(Some("Speakers".into())), Some("Speakers".into()));
        assert_eq!(
            normalize_device_name(Some(DEFAULT_COMMUNICATIONS_DEVICE.into())),
            Some(DEFAULT_COMMUNICATIONS_DEVICE.into())
        );
        assert!(!is_default_communications_device(None));
        assert!(!is_default_communications_device(Some("Speakers")));
        assert!(is_default_communications_device(Some(DEFAULT_COMMUNICATIONS_DEVICE)));
    }

    /// On Windows, `None` ("Default") resolves to `eConsole` (CPAL's default),
    /// while `Some(DEFAULT_COMMUNICATIONS_DEVICE)` resolves to `eCommunications`.
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_default_follows_console_and_sentinel_follows_communications() {
        let host = cpal::default_host();
        for input in [true, false] {
            let expected_console = if input {
                host.default_input_device().and_then(|d| d.name().ok())
            } else {
                host.default_output_device().and_then(|d| d.name().ok())
            };
            if let Some(expected) = expected_console {
                let resolved = if input {
                    resolve_capture_device(&host, None)
                } else {
                    resolve_playback_device(&host, None)
                }
                .and_then(|d| d.name().ok());
                assert_eq!(
                    resolved.as_deref(),
                    Some(expected.as_str()),
                    "Default (None) must resolve to Windows eConsole"
                );
            }

            let expected_comms = if input {
                cpal::platform::WasapiDevice::default_communications_input()
            } else {
                cpal::platform::WasapiDevice::default_communications_output()
            }
            .map(cpal::Device::from)
            .and_then(|d| d.name().ok());
            if let Some(expected) = expected_comms {
                let resolved = if input {
                    resolve_capture_device(&host, Some(DEFAULT_COMMUNICATIONS_DEVICE))
                } else {
                    resolve_playback_device(&host, Some(DEFAULT_COMMUNICATIONS_DEVICE))
                }
                .and_then(|d| d.name().ok());
                assert_eq!(
                    resolved.as_deref(),
                    Some(expected.as_str()),
                    "DEFAULT_COMMUNICATIONS_DEVICE must resolve to Windows eCommunications"
                );
            }
        }
    }
}
