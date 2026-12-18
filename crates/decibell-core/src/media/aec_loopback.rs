//! System-wide speaker loopback capture for WebRTC AEC3.
//!
//! Captures the full OS output mix (games, browser video, music, *and*
//! Decibell's own audio) directly from the active speaker device into a
//! lock-free SPSC ring buffer (`HeapCons<f32>`), so AEC3 can cancel speaker
//! bleed from every application—not just Decibell.
//!
//! Backends:
//!  - **Linux**: PipeWire capture stream with `stream.capture.sink = true`
//!    attached to the active output sink (or the system default sink).
//!  - **Windows**: WASAPI shared-mode device loopback
//!    (`AUDCLNT_STREAMFLAGS_LOOPBACK`) on the active `eRender` endpoint.
//!
//! Startup is non-blocking: the pipeline keeps its in-app `OutputMix` tap
//! active until `is_ready()` becomes true, and automatically falls back to
//! `OutputMix` if loopback fails to open or exits unexpectedly.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use ringbuf::{
    traits::{Producer, Split},
    HeapCons, HeapProd, HeapRb,
};

use super::codec::SAMPLE_RATE;

/// ~500 ms at 48 kHz mono — plenty of headroom while `CaptureChain::feed_render`
/// caps stale backlog at 200 ms.
const LOOPBACK_RING_CAP: usize = (SAMPLE_RATE as usize) / 2;

/// Resolved AEC loopback targets: `(primary, secondary)`.
/// `secondary` is `Some(...)` ONLY when two distinct physical output devices
/// are active (e.g. voice on headset + separate stream output or OS default
/// speakers for games/media), so single-device users run one AEC3 instance at
/// zero extra cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AecTargets {
    /// Device target for primary AEC3 (`None` = OS default output).
    pub primary: Option<String>,
    /// Distinct second output device for cascaded secondary AEC3, if any.
    pub secondary: Option<String>,
}

/// Pure planner for primary + optional cascaded secondary AEC3 render targets.
///
/// `voice_device` / `stream_device`:
/// - `None` (or `""`) follows the OS default output (`eConsole` on Windows).
/// - `Some(DEFAULT_COMMUNICATIONS_DEVICE)` follows Windows' Default
///   Communications Device (`eCommunications`, falling back to `eConsole`).
/// - Any other `Some(name)` is an explicit device name.
pub(crate) fn plan_aec_targets(
    voice_device: Option<&str>,
    separate_stream: bool,
    stream_device: Option<&str>,
    default_console: Option<&str>,
    default_comms: Option<&str>,
) -> AecTargets {
    use super::audio_device::DEFAULT_COMMUNICATIONS_DEVICE;
    fn clean(opt: Option<&str>) -> Option<&str> {
        opt.map(str::trim).filter(|s| !s.is_empty())
    }
    let voice = clean(voice_device);
    let stream = clean(stream_device);
    let console = clean(default_console);
    let comms = clean(default_comms);

    // Effective physical device where Decibell's voice chat plays.
    let eff_voice = match voice {
        None => console,
        Some(v) if v == DEFAULT_COMMUNICATIONS_DEVICE => comms.or(console),
        Some(v) => Some(v),
    };

    // Primary target: explicit voice device, or the Windows communications
    // endpoint when selected and distinct from console default, else None
    // (follow OS console default).
    let primary = match voice {
        None => None,
        Some(v) if v == DEFAULT_COMMUNICATIONS_DEVICE => match (comms, console) {
            (Some(cm), Some(cn)) if cm != cn => Some(DEFAULT_COMMUNICATIONS_DEVICE.to_string()),
            _ => None,
        },
        Some(v) => Some(v.to_string()),
    };

    // Secondary candidate: separate stream output device (or OS console default
    // speakers) whenever it differs from the voice device.
    let (candidate_phys, candidate_target) = if separate_stream {
        match stream {
            None => (console, console.map(str::to_string)),
            Some(s) if s == DEFAULT_COMMUNICATIONS_DEVICE => {
                (comms.or(console), Some(DEFAULT_COMMUNICATIONS_DEVICE.to_string()))
            }
            Some(s) => (Some(s), Some(s.to_string())),
        }
    } else {
        (console, console.map(str::to_string))
    };

    let secondary = match (candidate_phys, eff_voice) {
        (Some(cand), Some(ev)) if cand != ev => candidate_target,
        (Some(cand), None) if separate_stream && Some(cand) != voice => candidate_target,
        _ => None,
    };

    AecTargets { primary, secondary }
}

/// What stands in for "the OS default output" while it is set: self-tests and
/// development builds only (`api::audio::set_default_output_override`, set by
/// a client from its test sink). The second stage's reference is the OS
/// default output (the owner's design: games and media on the desktop's
/// speakers while voice plays on a headset), so a test whose voice output is
/// pinned to its null sink captured the monitor of the desktop's real output
/// device (audit 2, C-15). With the override every loopback targets either a
/// device the user (the test) chose or this sink, never the desktop's default.
static DEFAULT_OUTPUT_OVERRIDE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub(crate) fn set_default_output_override(sink: Option<String>) {
    let sink = sink.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    *DEFAULT_OUTPUT_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = sink;
}

pub(crate) fn default_output_override() -> Option<String> {
    DEFAULT_OUTPUT_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Query OS default render endpoints `(default_console, default_comms)` and
/// resolve primary + optional cascaded secondary AEC targets.
/// Fast-paths without spawning any OS query on Linux when `voice_device` is
/// `None` and `separate_stream` is `false` (single default sink). Blocks for
/// the OS query (`pactl` on Linux, COM on Windows): never call it on the
/// voice pipeline's thread (`aec_reference.rs` runs it on a helper).
pub(crate) fn resolve_aec_targets(
    voice_device: Option<&str>,
    separate_stream: bool,
    stream_device: Option<&str>,
) -> AecTargets {
    let pinned = default_output_override();
    #[cfg(target_os = "linux")]
    if voice_device.is_none() && !separate_stream && pinned.is_none() {
        return AecTargets { primary: None, secondary: None };
    }

    let (default_console, default_comms) = match &pinned {
        Some(sink) => (Some(sink.clone()), None),
        None => query_default_outputs(),
    };
    pin_to_override(
        plan_aec_targets(
            voice_device,
            separate_stream,
            stream_device,
            default_console.as_deref(),
            default_comms.as_deref(),
        ),
        pinned.as_deref(),
    )
}

/// With the override set, a primary that would follow the OS default
/// (`None`) targets the override instead.
pub(crate) fn pin_to_override(mut targets: AecTargets, pinned: Option<&str>) -> AecTargets {
    if let Some(sink) = pinned {
        targets.primary.get_or_insert_with(|| sink.to_string());
    }
    targets
}

#[cfg(target_os = "linux")]
fn query_default_outputs() -> (Option<String>, Option<String>) {
    let console = std::process::Command::new("pactl")
        .arg("get-default-sink")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    (console, None)
}

#[cfg(target_os = "windows")]
fn query_default_outputs() -> (Option<String>, Option<String>) {
    windows_wasapi::query_default_render_names()
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn query_default_outputs() -> (Option<String>, Option<String>) {
    (None, None)
}

/// What a unit test hands a loopback (Linux: extra stream properties and a
/// log of its states); nothing outside tests.
#[cfg(test)]
type TestHooks = Option<Arc<tests::Hooks>>;
#[cfg(not(test))]
struct TestHooks;

#[cfg(test)]
fn no_hooks() -> TestHooks {
    None
}
#[cfg(not(test))]
fn no_hooks() -> TestHooks {
    TestHooks
}

/// Handle to a running system-wide AEC loopback capture.
/// Dropping stops the background capture thread and closes the OS audio stream
/// (and waits for the thread: [`Self::stop_detached`] doesn't).
pub(crate) struct AecLoopback {
    cons: HeapCons<f32>,
    ready: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    sample_rate: Arc<AtomicU32>,
    default_report: Arc<DefaultReport>,
    stop: StopHandle,
    thread: Option<JoinHandle<()>>,
}

/// The OS default output as the loopback's PipeWire connection hears it named
/// (`default.audio.sink` of PipeWire's `default` metadata: an event, no
/// polling), for the second stage to follow it (audit 2, C-6). Linux only;
/// never reported elsewhere (Windows has `DefaultOutputChanged`).
#[derive(Default)]
pub(crate) struct DefaultReport {
    /// Bumped on each report.
    generation: std::sync::atomic::AtomicU64,
    sink: std::sync::Mutex<Option<String>>,
}

impl DefaultReport {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn report(&self, sink: Option<String>) {
        *self.sink.lock().unwrap_or_else(|e| e.into_inner()) = sink;
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

/// What a PipeWire stream state means for the reference (audit 2, C-5). A
/// loopback is only ever "ready" while samples flow; anything that stops them
/// without an error used to leave it ready, the in-app reference switched off
/// and echo cancellation fed from an empty ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StateAction {
    /// Nothing changes.
    Keep,
    /// Samples stopped for now (unlinked: its sink went and nothing took its
    /// place yet, or the graph paused it): not ready until they flow again.
    NotReady,
    /// The stream is over (an error, or disconnected: the sink's node was
    /// destroyed, PipeWire went away): stop, report failed, the pipeline
    /// falls back to its in-app reference and tries again later.
    Stop,
}

/// The pure part of the Linux loopback's state listener: `streamed` is
/// whether this stream has been streaming before (its first `Paused` is
/// part of connecting, not a stop).
pub(crate) fn loopback_state_action(new: LoopbackStreamState, streamed: bool) -> StateAction {
    match new {
        LoopbackStreamState::Error | LoopbackStreamState::Unconnected => StateAction::Stop,
        LoopbackStreamState::Paused if streamed => StateAction::NotReady,
        LoopbackStreamState::Paused | LoopbackStreamState::Connecting | LoopbackStreamState::Streaming => StateAction::Keep,
    }
}

/// `pipewire::stream::StreamState` without the PipeWire types (testable on
/// every platform).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoopbackStreamState {
    Error,
    Unconnected,
    Connecting,
    Paused,
    Streaming,
}

enum StopHandle {
    #[cfg(target_os = "linux")]
    PipeWire(pipewire::channel::Sender<()>),
    #[cfg(target_os = "windows")]
    Flag(Arc<AtomicBool>),
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    None,
}

impl AecLoopback {
    /// Start capturing the system output mix for `target_device` (`None` = system
    /// default output, or the test override's sink while one is set: never the
    /// desktop's default in a test). Returns `None` on unsupported platforms or
    /// if spawning the capture thread fails.
    pub fn start(target_device: Option<&str>) -> Option<Self> {
        Self::start_with(target_device, false)
    }

    /// [`Self::start`]; with `watch_default`, the loopback's PipeWire
    /// connection also reports the OS default output whenever it is named
    /// (Linux; [`Self::default_output_report`]).
    pub fn start_with(target_device: Option<&str>, watch_default: bool) -> Option<Self> {
        Self::spawn(target_device, watch_default, no_hooks())
    }

    fn spawn(target_device: Option<&str>, watch_default: bool, hooks: TestHooks) -> Option<Self> {
        #[cfg(not(all(test, target_os = "linux")))]
        let _ = &hooks;
        let (prod, cons) = HeapRb::<f32>::new(LOOPBACK_RING_CAP).split();
        let ready = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let sample_rate = Arc::new(AtomicU32::new(SAMPLE_RATE));
        let default_report = Arc::new(DefaultReport::default());
        let target_device = target_device.map(str::to_string).or_else(default_output_override);

        #[cfg(target_os = "linux")]
        {
            let target = target_device;
            let (quit_tx, quit_rx) = pipewire::channel::channel::<()>();
            let shared = linux::Shared {
                ready: Arc::clone(&ready),
                sample_rate: Arc::clone(&sample_rate),
                default_report: watch_default.then(|| Arc::clone(&default_report)),
                #[cfg(test)]
                test: hooks,
            };
            let f = Arc::clone(&failed);
            let r = Arc::clone(&ready);
            let thread = std::thread::Builder::new()
                .name("decibell-aec-loopback".into())
                .spawn(move || {
                    if let Err(e) = linux::run_pipewire(target, prod, quit_rx, shared) {
                        log::warn!("[aec-loopback] PipeWire loopback stopped: {}", e);
                    }
                    r.store(false, Ordering::Release);
                    f.store(true, Ordering::Release);
                })
                .ok()?;
            Some(Self {
                cons,
                ready,
                failed,
                sample_rate,
                default_report,
                stop: StopHandle::PipeWire(quit_tx),
                thread: Some(thread),
            })
        }

        #[cfg(target_os = "windows")]
        {
            let _ = watch_default;
            let target = target_device;
            let stop_flag = Arc::new(AtomicBool::new(false));
            let s = Arc::clone(&stop_flag);
            let r = Arc::clone(&ready);
            let f = Arc::clone(&failed);
            let sr = Arc::clone(&sample_rate);
            let thread = std::thread::Builder::new()
                .name("decibell-aec-loopback".into())
                .spawn(move || {
                    if let Err(e) = windows_wasapi::run_wasapi(target, prod, s, Arc::clone(&r), sr) {
                        log::warn!("[aec-loopback] WASAPI loopback stopped: {}", e);
                    }
                    r.store(false, Ordering::Release);
                    f.store(true, Ordering::Release);
                })
                .ok()?;
            Some(Self {
                cons,
                ready,
                failed,
                sample_rate,
                default_report,
                stop: StopHandle::Flag(stop_flag),
                thread: Some(thread),
            })
        }

        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = (target_device, watch_default, prod, cons, ready, failed, sample_rate, default_report);
            None
        }
    }

    /// The OS default output's name as last reported, when it was reported
    /// since `seen` (which is moved on): `Some(None)` = no default output.
    /// Never on Windows / macOS, or without `watch_default`.
    pub fn default_output_report(&self, seen: &mut u64) -> Option<Option<String>> {
        let generation = self.default_report.generation.load(Ordering::Acquire);
        if generation == *seen {
            return None;
        }
        *seen = generation;
        Some(self.default_report.sink.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    /// Stop it without waiting: the capture thread is told to end and is
    /// joined by a thread that exists only for that, so the caller (the voice
    /// pipeline, which refills the playback rings) never waits on PipeWire or
    /// WASAPI (audit 2, C-4).
    pub fn stop_detached(mut self) {
        self.signal_stop();
        if let Some(t) = self.thread.take() {
            let _ = std::thread::Builder::new().name("decibell-aec-reap".into()).spawn(move || {
                let _ = t.join();
            });
        }
    }

    fn signal_stop(&self) {
        match &self.stop {
            #[cfg(target_os = "linux")]
            StopHandle::PipeWire(tx) => {
                let _ = tx.send(());
            }
            #[cfg(target_os = "windows")]
            StopHandle::Flag(flag) => {
                flag.store(true, Ordering::Release);
            }
            #[cfg(not(any(target_os = "linux", target_os = "windows")))]
            StopHandle::None => {}
        }
    }

    /// True once the OS loopback stream is actively delivering samples.
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.failed.load(Ordering::Acquire)
    }

    /// True if the loopback stream failed or exited unexpectedly.
    pub fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Negotiated sample rate of the loopback stream (Hz).
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Acquire).max(8_000)
    }

    /// Consumer end of the lock-free mono `f32` render-reference ring.
    pub fn consumer_mut(&mut self) -> &mut HeapCons<f32> {
        &mut self.cons
    }
}

impl Drop for AecLoopback {
    fn drop(&mut self) {
        self.signal_stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ── Zero-allocation mono downmix helpers ─────────────────────────────────────

/// The loopback mix formats the downmix reads: 32-bit float, 16- and 32-bit
/// signed integer (WASAPI's shared-mode mix format is 32-bit float almost
/// always).
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn loopback_format_readable(is_float: bool, bits: u16) -> bool {
    matches!((is_float, bits), (true, 32) | (false, 16) | (false, 32))
}

#[inline]
fn sanitize(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// Downmix interleaved 32-bit little-endian float PCM to mono `f32` into `prod`.
pub(crate) fn push_f32le_mono(raw: &[u8], channels: usize, prod: &mut HeapProd<f32>) -> usize {
    let ch = channels.max(1);
    let stride = ch * 4;
    let mut pushed = 0usize;
    let inv = 1.0 / ch as f32;
    for frame in raw.chunks_exact(stride) {
        let mut sum = 0.0f32;
        for c in 0..ch {
            let off = c * 4;
            let s = f32::from_le_bytes([frame[off], frame[off + 1], frame[off + 2], frame[off + 3]]);
            sum += sanitize(s);
        }
        let _ = prod.try_push(sum * inv);
        pushed += 1;
    }
    pushed
}

/// Downmix interleaved 16-bit little-endian signed PCM to mono `f32` into `prod`.
pub(crate) fn push_s16le_mono(raw: &[u8], channels: usize, prod: &mut HeapProd<f32>) -> usize {
    let ch = channels.max(1);
    let stride = ch * 2;
    let mut pushed = 0usize;
    let inv = 1.0 / (ch as f32 * 32768.0);
    for frame in raw.chunks_exact(stride) {
        let mut sum = 0.0f32;
        for c in 0..ch {
            let off = c * 2;
            let s = i16::from_le_bytes([frame[off], frame[off + 1]]) as f32;
            sum += s;
        }
        let _ = prod.try_push(sum * inv);
        pushed += 1;
    }
    pushed
}

/// Downmix interleaved 32-bit little-endian signed PCM to mono `f32` into `prod`.
pub(crate) fn push_s32le_mono(raw: &[u8], channels: usize, prod: &mut HeapProd<f32>) -> usize {
    let ch = channels.max(1);
    let stride = ch * 4;
    let mut pushed = 0usize;
    let inv = 1.0 / (ch as f32 * 2_147_483_648.0);
    for frame in raw.chunks_exact(stride) {
        let mut sum = 0.0f32;
        for c in 0..ch {
            let off = c * 4;
            let s = i32::from_le_bytes([frame[off], frame[off + 1], frame[off + 2], frame[off + 3]]) as f32;
            sum += s;
        }
        let _ = prod.try_push(sum * inv);
        pushed += 1;
    }
    pushed
}

// ── Linux: PipeWire sink monitor capture ─────────────────────────────────────

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use pipewire as pw;
    use pw::spa;
    use pw::spa::pod::Pod;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// What the capture thread shares with the handle.
    pub(super) struct Shared {
        pub ready: Arc<AtomicBool>,
        pub sample_rate: Arc<AtomicU32>,
        /// Set: also watch PipeWire's `default` metadata and report the OS
        /// default output into it.
        pub default_report: Option<Arc<DefaultReport>>,
        /// Tests: extra stream properties (`node.dont-fallback`, so a test's
        /// loopback can never be moved onto the desktop's default sink) and a
        /// log of the stream's state changes.
        #[cfg(test)]
        pub test: Option<Arc<super::tests::Hooks>>,
    }

    struct PwLoopbackData {
        prod: HeapProd<f32>,
        format: spa::param::audio::AudioInfoRaw,
        channels: u32,
        sample_rate_out: Arc<AtomicU32>,
        ready: Arc<AtomicBool>,
        logged_unsupported: bool,
        /// The stream has been streaming (a later pause is a stop of the samples).
        streamed: bool,
        #[cfg(test)]
        test: Option<Arc<super::tests::Hooks>>,
    }

    fn state_of(s: &pw::stream::StreamState) -> LoopbackStreamState {
        match s {
            pw::stream::StreamState::Error(_) => LoopbackStreamState::Error,
            pw::stream::StreamState::Unconnected => LoopbackStreamState::Unconnected,
            pw::stream::StreamState::Connecting => LoopbackStreamState::Connecting,
            pw::stream::StreamState::Paused => LoopbackStreamState::Paused,
            pw::stream::StreamState::Streaming => LoopbackStreamState::Streaming,
        }
    }

    /// The sink named in a `default.audio.sink` value (`{"name":"<node>"}`).
    pub(crate) fn default_sink_name(value: &str) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(value).ok()?;
        v.get("name")?.as_str().map(str::to_string).filter(|s| !s.is_empty())
    }

    pub(super) fn run_pipewire(
        target_device: Option<String>,
        prod: HeapProd<f32>,
        quit_rx: pw::channel::Receiver<()>,
        shared: Shared,
    ) -> Result<(), String> {
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None)
            .map_err(|e| format!("MainLoop: {:?}", e))?;
        let context = pw::context::ContextRc::new(&mainloop, None)
            .map_err(|e| format!("Context: {:?}", e))?;
        let core = context
            .connect_rc(None)
            .map_err(|e| format!("Core connect: {:?}", e))?;

        let _quit = quit_rx.attach(mainloop.loop_(), {
            let ml = mainloop.downgrade();
            move |()| {
                if let Some(ml) = ml.upgrade() {
                    ml.quit();
                }
            }
        });

        // PipeWire itself going away (a restart, a crash) is an error on the
        // core, not always a stream state: the loopback is over then (C-5).
        let _core_listener = core
            .add_listener_local()
            .error({
                let ml = mainloop.downgrade();
                let ready = Arc::clone(&shared.ready);
                move |id, _seq, res, message| {
                    if id == pw::core::PW_ID_CORE {
                        log::warn!("[aec-loopback] PipeWire connection error {res}: {message}");
                        ready.store(false, Ordering::Release);
                        if let Some(ml) = ml.upgrade() {
                            ml.quit();
                        }
                    }
                }
            })
            .register();

        // The OS default output, from PipeWire's `default` metadata: its
        // `default.audio.sink` is announced when bound and on every change.
        let registry = core.get_registry_rc().map_err(|e| format!("registry: {e:?}"))?;
        let metadata: Rc<RefCell<Option<(pw::metadata::Metadata, pw::metadata::MetadataListener)>>> = Rc::new(RefCell::new(None));
        let _registry_listener = shared.default_report.clone().map(|report| {
            let (registry_bind, metadata) = (registry.clone(), metadata.clone());
            registry
                .add_listener_local()
                .global(move |global| {
                    if global.type_ != pw::types::ObjectType::Metadata
                        || metadata.borrow().is_some()
                        || global.props.and_then(|p| p.get("metadata.name")) != Some("default")
                    {
                        return;
                    }
                    let Ok(bound) = registry_bind.bind::<pw::metadata::Metadata, _>(global) else { return };
                    let report = Arc::clone(&report);
                    let listener = bound
                        .add_listener_local()
                        .property(move |subject, key, _type, value| {
                            if subject == pw::core::PW_ID_CORE && key == Some("default.audio.sink") {
                                let sink = value.and_then(default_sink_name);
                                log::info!("[aec-loopback] OS default output: {:?}", sink);
                                report.report(sink);
                            }
                            0
                        })
                        .register();
                    *metadata.borrow_mut() = Some((bound, listener));
                })
                .register()
        });

        let mut props = pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Communication",
            *pw::keys::NODE_NAME => "decibell-aec-loopback",
            *pw::keys::NODE_DESCRIPTION => "Decibell Echo Cancellation Reference",
            "stream.capture.sink" => "true",
            *pw::keys::NODE_LATENCY => "480/48000",
        };
        if let Some(ref target) = target_device {
            if !target.is_empty() {
                props.insert("target.object", target.as_str());
            }
        }
        #[cfg(test)]
        if let Some(hooks) = &shared.test {
            for (k, v) in &hooks.props {
                props.insert(*k, *v);
            }
        }

        let stream = pw::stream::StreamRc::new(core, "decibell-aec-loopback", props)
            .map_err(|e| format!("Stream: {:?}", e))?;

        let data = PwLoopbackData {
            prod,
            format: Default::default(),
            channels: 0,
            sample_rate_out: Arc::clone(&shared.sample_rate),
            ready: Arc::clone(&shared.ready),
            logged_unsupported: false,
            streamed: false,
            #[cfg(test)]
            test: shared.test.clone(),
        };

        let ml_weak = mainloop.downgrade();
        let _listener = stream
            .add_local_listener_with_user_data(data)
            .state_changed(move |_stream, data, old, new| {
                log::debug!("[aec-loopback] PipeWire stream: {:?} -> {:?}", old, new);
                #[cfg(test)]
                if let Some(hooks) = &data.test {
                    hooks.transitions.lock().unwrap().push(format!("{:?} -> {:?}", old, new));
                }
                match loopback_state_action(state_of(&new), data.streamed) {
                    StateAction::Stop => {
                        log::warn!("[aec-loopback] PipeWire stream ended: {:?} -> {:?}", old, new);
                        data.ready.store(false, Ordering::Release);
                        if let Some(ml) = ml_weak.upgrade() {
                            ml.quit();
                        }
                    }
                    StateAction::NotReady => {
                        log::info!("[aec-loopback] PipeWire stream paused: no samples until it streams again");
                        data.ready.store(false, Ordering::Release);
                    }
                    StateAction::Keep => {
                        if matches!(new, pw::stream::StreamState::Streaming) {
                            data.streamed = true;
                            if data.channels > 0 {
                                data.ready.store(true, Ordering::Release);
                            }
                        }
                    }
                }
            })
            .param_changed(|_stream, data, id, param| {
                let Some(param) = param else { return };
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let Ok((media_type, media_subtype)) = spa::param::format_utils::parse_format(param) else {
                    return;
                };
                if media_type != spa::param::format::MediaType::Audio
                    || media_subtype != spa::param::format::MediaSubtype::Raw
                {
                    return;
                }
                if let Err(e) = data.format.parse(param) {
                    log::warn!("[aec-loopback] failed to parse AudioInfoRaw: {:?}", e);
                    return;
                }
                let ch = data.format.channels();
                let rate = data.format.rate();
                if ch > 0 && rate > 0 {
                    data.channels = ch;
                    data.sample_rate_out.store(rate, Ordering::Release);
                    log::info!(
                        "[aec-loopback] PipeWire sink loopback negotiated: {:?} {}ch @ {}Hz",
                        data.format.format(),
                        ch,
                        rate
                    );
                }
            })
            .process(|stream, data| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let datas = buffer.datas_mut();
                if datas.is_empty() {
                    return;
                }
                let d = &mut datas[0];
                let chunk_size = d.chunk().size() as usize;
                let chunk_offset = d.chunk().offset() as usize;
                if chunk_size == 0 {
                    return;
                }
                let Some(raw_data) = d.data() else { return };
                let Some(end) = chunk_offset.checked_add(chunk_size).filter(|&e| e <= raw_data.len()) else {
                    return;
                };
                let raw = &raw_data[chunk_offset..end];
                let ch = data.channels.max(1) as usize;
                match data.format.format() {
                    spa::param::audio::AudioFormat::F32LE => {
                        push_f32le_mono(raw, ch, &mut data.prod);
                    }
                    spa::param::audio::AudioFormat::S16LE => {
                        push_s16le_mono(raw, ch, &mut data.prod);
                    }
                    spa::param::audio::AudioFormat::S32LE => {
                        push_s32le_mono(raw, ch, &mut data.prod);
                    }
                    other => {
                        if !data.logged_unsupported {
                            log::warn!("[aec-loopback] Unsupported PipeWire format: {:?}", other);
                            data.logged_unsupported = true;
                        }
                        return;
                    }
                }
                if !data.ready.load(Ordering::Relaxed) {
                    data.ready.store(true, Ordering::Release);
                }
            })
            .register()
            .map_err(|e| format!("Stream listener: {:?}", e))?;

        let format_obj = spa::pod::object!(
            spa::utils::SpaTypes::ObjectParamFormat,
            spa::param::ParamType::EnumFormat,
            spa::pod::property!(
                spa::param::format::FormatProperties::MediaType,
                Id,
                spa::param::format::MediaType::Audio
            ),
            spa::pod::property!(
                spa::param::format::FormatProperties::MediaSubtype,
                Id,
                spa::param::format::MediaSubtype::Raw
            ),
            spa::pod::property!(
                spa::param::format::FormatProperties::AudioFormat,
                Choice,
                Enum,
                Id,
                spa::param::audio::AudioFormat::F32LE,
                spa::param::audio::AudioFormat::F32LE,
                spa::param::audio::AudioFormat::S16LE,
                spa::param::audio::AudioFormat::S32LE
            ),
        );

        let pod_bytes: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(format_obj),
        )
        .map_err(|e| format!("PodSerializer: {:?}", e))?
        .0
        .into_inner();
        let pod = Pod::from_bytes(&pod_bytes).ok_or_else(|| "Pod::from_bytes failed".to_string())?;
        let mut params = [pod];

        stream
            .connect(
                spa::utils::Direction::Input,
                None,
                pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                &mut params,
            )
            .map_err(|e| format!("Stream connect: {:?}", e))?;

        log::info!(
            "[aec-loopback] PipeWire system sink loopback started (target={:?})",
            target_device
        );
        mainloop.run();
        // The metadata proxy before the registry and core it came from.
        metadata.borrow_mut().take();
        log::info!("[aec-loopback] PipeWire system sink loopback stopped");
        Ok(())
    }
}

// ── Windows: WASAPI render-endpoint loopback capture ─────────────────────────

/// Wall-clock-anchored zero padder for loopback backends (WASAPI) that stop
/// delivering packets while the output endpoint is completely idle.
///
/// Tracks total elapsed time from the last real audio packet so padded zeros
/// stay strictly 1:1 with `rate` regardless of OS sleep/timer resolution (e.g.
/// Windows' default 15.6 ms timer tick, where pushing a fixed 10 ms every
/// >=15 ms previously ran the render clock at ~64% speed and caused continuous
/// AEC3 `RenderUnderrun` delay resets).
#[cfg(any(target_os = "windows", test))]
pub(crate) struct IdleZeroPadder {
    rate: u32,
    anchor: std::time::Instant,
    padded_samples: u64,
}

#[cfg(any(target_os = "windows", test))]
impl IdleZeroPadder {
    /// Wait this long after the last real packet before padding zeros so normal
    /// ~10 ms WASAPI packet jitter never gets double-counted.
    const IDLE_GRACE: std::time::Duration = std::time::Duration::from_millis(20);
    /// Cap a single tick's burst (e.g. after thread stall or system sleep).
    const MAX_STEP_MS: u64 = 50;

    pub(crate) fn new(rate: u32, now: std::time::Instant) -> Self {
        Self {
            rate: rate.max(1),
            anchor: now,
            padded_samples: 0,
        }
    }

    pub(crate) fn on_packet(&mut self, now: std::time::Instant) {
        self.anchor = now;
        self.padded_samples = 0;
    }

    /// Returns how many zero samples are due at `now` when no real packet
    /// arrived on this wake.
    pub(crate) fn samples_due(&mut self, now: std::time::Instant) -> usize {
        let elapsed = now.saturating_duration_since(self.anchor);
        if self.padded_samples == 0 && elapsed < Self::IDLE_GRACE {
            return 0;
        }
        let total_due = (elapsed.as_nanos() * (self.rate as u128) / 1_000_000_000) as u64;
        let delta = total_due.saturating_sub(self.padded_samples);
        let max_step = (self.rate as u64 * Self::MAX_STEP_MS) / 1_000;
        if delta > max_step {
            // Thread paused / system slept: re-anchor instead of dumping a
            // huge backlog of zeros into the ring.
            self.anchor = now;
            self.padded_samples = 0;
            max_step as usize
        } else {
            self.padded_samples = total_due;
            delta as usize
        }
    }
}

/// Push `count` zero samples into `prod` in fixed stack chunks to avoid
/// per-sample atomic updates.
#[cfg(target_os = "windows")]
fn push_zeros(prod: &mut HeapProd<f32>, mut count: usize) {
    const ZEROS: [f32; 256] = [0.0; 256];
    while count > 0 {
        let n = count.min(ZEROS.len());
        let pushed = prod.push_slice(&ZEROS[..n]);
        if pushed < n {
            break;
        }
        count -= n;
    }
}

#[cfg(target_os = "windows")]
mod windows_wasapi {
    use super::*;
    use std::time::{Duration, Instant};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED, STGM,
    };

    const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
    const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID: windows::core::GUID =
        windows::core::GUID::from_values(
            0x00000003,
            0x0000,
            0x0010,
            [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
        );

    /// 20 ms in 100 ns units.
    const BUFFER_DURATION_100NS: i64 = 200_000;

    /// Query `(default_console_name, default_comms_name)` for active Windows
    /// render endpoints so dual-output setups (headset comms + speaker console)
    /// are detected automatically.
    pub fn query_default_render_names() -> (Option<String>, Option<String>) {
        unsafe {
            let init_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let res = (|| {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
                let read_role = |role: ERole| -> Option<String> {
                    let dev = enumerator.GetDefaultAudioEndpoint(eRender, role).ok()?;
                    let store = dev.OpenPropertyStore(STGM(0)).ok()?;
                    let prop = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
                    let name = prop.to_string();
                    (!name.is_empty()).then_some(name)
                };
                Some((read_role(eConsole), read_role(eCommunications)))
            })();
            if init_ok {
                CoUninitialize();
            }
            res.unwrap_or((None, None))
        }
    }

    unsafe fn resolve_render_device(
        enumerator: &IMMDeviceEnumerator,
        target_name: Option<&str>,
    ) -> Result<IMMDevice, String> {
        if let Some(wanted) = target_name.filter(|s| !s.is_empty()) {
            if wanted == super::super::audio_device::DEFAULT_COMMUNICATIONS_DEVICE {
                if let Ok(dev) = enumerator.GetDefaultAudioEndpoint(eRender, eCommunications) {
                    return Ok(dev);
                }
                log::info!(
                    "[aec-loopback] Windows default communications render endpoint unavailable; falling back to default console endpoint"
                );
                return enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|e| format!("GetDefaultAudioEndpoint(eRender, eConsole): {}", e));
            }
            if let Ok(collection) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) {
                let count = collection.GetCount().unwrap_or(0);
                for i in 0..count {
                    let Ok(dev) = collection.Item(i) else { continue };
                    let Ok(store) = dev.OpenPropertyStore(STGM(0)) else { continue };
                    let Ok(prop) = store.GetValue(&PKEY_Device_FriendlyName) else { continue };
                    if prop.to_string() == wanted {
                        return Ok(dev);
                    }
                }
            }
            log::info!(
                "[aec-loopback] Windows render device {:?} not found; falling back to default console endpoint",
                wanted
            );
        }
        enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("GetDefaultAudioEndpoint(eRender, eConsole): {}", e))
    }

    pub fn run_wasapi(
        target_device: Option<String>,
        mut prod: HeapProd<f32>,
        stop: Arc<AtomicBool>,
        ready: Arc<AtomicBool>,
        sample_rate_out: Arc<AtomicU32>,
    ) -> Result<(), String> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(|e| format!("CoInitializeEx: {}", e))?;

            let result = (|| -> Result<(), String> {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .map_err(|e| format!("MMDeviceEnumerator: {}", e))?;
                let device = resolve_render_device(&enumerator, target_device.as_deref())?;
                let audio_client: IAudioClient = device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| format!("IAudioClient Activate: {}", e))?;

                let mix_ptr = audio_client
                    .GetMixFormat()
                    .map_err(|e| format!("GetMixFormat: {}", e))?;
                let mix = &*mix_ptr;
                let channels = mix.nChannels as usize;
                let rate = mix.nSamplesPerSec;
                let bits = mix.wBitsPerSample;
                let block_align = mix.nBlockAlign as usize;
                let is_float = if mix.wFormatTag == WAVE_FORMAT_EXTENSIBLE_TAG {
                    let ext = &*(mix_ptr as *const WAVEFORMATEXTENSIBLE);
                    let sub = std::ptr::addr_of!(ext.SubFormat).read_unaligned();
                    sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID
                } else {
                    mix.wFormatTag == 3
                };
                // A mix format the downmix can't read (24-bit packed, 64-bit
                // float, ...) is not a reference: it was marked ready and fed
                // AEC3 zeros (audit 2, C-8). Fail instead: the pipeline keeps
                // its in-app reference and tries again later.
                if !loopback_format_readable(is_float, bits) {
                    CoTaskMemFree(Some(mix_ptr as *const _));
                    return Err(format!(
                        "WASAPI loopback mix format not supported: {}-bit {} ({}ch @ {}Hz)",
                        bits,
                        if is_float { "float" } else { "integer" },
                        channels,
                        rate
                    ));
                }

                let init_res = audio_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    BUFFER_DURATION_100NS,
                    0,
                    mix_ptr,
                    None,
                );
                CoTaskMemFree(Some(mix_ptr as *const _));
                init_res.map_err(|e| format!("IAudioClient::Initialize(LOOPBACK): {}", e))?;

                if channels == 0 || rate == 0 || block_align == 0 {
                    return Err("WASAPI render endpoint returned empty mix format".to_string());
                }

                let capture_client: IAudioCaptureClient = audio_client
                    .GetService()
                    .map_err(|e| format!("GetService(IAudioCaptureClient): {}", e))?;

                audio_client
                    .Start()
                    .map_err(|e| format!("IAudioClient::Start: {}", e))?;

                sample_rate_out.store(rate, Ordering::Release);
                ready.store(true, Ordering::Release);
                log::info!(
                    "[aec-loopback] WASAPI system loopback started: {}ch @ {}Hz ({}bit{}, target={:?})",
                    channels,
                    rate,
                    bits,
                    if is_float { " float" } else { "" },
                    target_device
                );

                // WASAPI loopback stops delivering packets when the endpoint is
                // completely idle. Anchor zero-padding to wall-clock time so
                // AEC3's render clock stays strictly 1:1 with capture regardless
                // of Windows' timer tick (~15.6 ms).
                let mut padder = IdleZeroPadder::new(rate, Instant::now());

                while !stop.load(Ordering::Relaxed) {
                    let mut got_packet = false;
                    loop {
                        let next_frames = capture_client
                            .GetNextPacketSize()
                            .map_err(|e| format!("GetNextPacketSize: {}", e))?;
                        if next_frames == 0 {
                            break;
                        }
                        let mut data_ptr = std::ptr::null_mut();
                        let mut num_frames = 0u32;
                        let mut flags = 0u32;
                        capture_client
                            .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                            .map_err(|e| format!("GetBuffer: {}", e))?;

                        if num_frames > 0 {
                            got_packet = true;
                            let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                            if is_silent || data_ptr.is_null() {
                                push_zeros(&mut prod, num_frames as usize);
                            } else {
                                let bytes = (num_frames as usize) * block_align;
                                let raw = std::slice::from_raw_parts(data_ptr, bytes);
                                if is_float {
                                    push_f32le_mono(raw, channels, &mut prod);
                                } else if bits == 16 {
                                    push_s16le_mono(raw, channels, &mut prod);
                                } else {
                                    push_s32le_mono(raw, channels, &mut prod);
                                }
                            }
                        }

                        capture_client
                            .ReleaseBuffer(num_frames)
                            .map_err(|e| format!("ReleaseBuffer: {}", e))?;
                    }

                    let now = Instant::now();
                    if got_packet {
                        padder.on_packet(now);
                    } else {
                        let due = padder.samples_due(now);
                        if due > 0 {
                            push_zeros(&mut prod, due);
                        }
                    }

                    std::thread::sleep(Duration::from_millis(5));
                }

                let _ = audio_client.Stop();
                log::info!("[aec-loopback] WASAPI system loopback stopped");
                Ok(())
            })();

            CoUninitialize();
            result
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ringbuf::traits::{Consumer, Observer};

    #[test]
    fn downmix_helpers_convert_f32_s16_and_s32_to_mono() {
        let (mut prod, mut cons) = HeapRb::<f32>::new(64).split();

        // Stereo f32: [0.5, -0.25] -> 0.125; [NaN, 0.5] -> 0.25
        let mut raw_f32 = Vec::new();
        for s in [0.5f32, -0.25, f32::NAN, 0.5] {
            raw_f32.extend_from_slice(&s.to_le_bytes());
        }
        assert_eq!(push_f32le_mono(&raw_f32, 2, &mut prod), 2);
        assert!((cons.try_pop().unwrap() - 0.125).abs() < 1e-6);
        assert!((cons.try_pop().unwrap() - 0.25).abs() < 1e-6);

        // Stereo s16: [16384, -8192] -> (0.5 - 0.25) / 2 = 0.125
        let mut raw_s16 = Vec::new();
        for s in [16384i16, -8192] {
            raw_s16.extend_from_slice(&s.to_le_bytes());
        }
        assert_eq!(push_s16le_mono(&raw_s16, 2, &mut prod), 1);
        assert!((cons.try_pop().unwrap() - 0.125).abs() < 1e-5);

        // Quad s32: [i32::MAX/2, 0, 0, 0] -> ~0.125
        let mut raw_s32 = Vec::new();
        for s in [1_073_741_824i32, 0, 0, 0] {
            raw_s32.extend_from_slice(&s.to_le_bytes());
        }
        assert_eq!(push_s32le_mono(&raw_s32, 4, &mut prod), 1);
        assert!((cons.try_pop().unwrap() - 0.125).abs() < 1e-5);
        assert_eq!(cons.occupied_len(), 0);
    }

    #[test]
    fn plan_aec_targets_only_enables_secondary_for_two_distinct_outputs() {
        // 1. Linux single default device -> 1 AEC3.
        assert_eq!(
            plan_aec_targets(None, false, None, Some("speakers"), None),
            AecTargets { primary: None, secondary: None }
        );
        // 2. Explicit voice device == OS default -> 1 AEC3 (no duplicate).
        assert_eq!(
            plan_aec_targets(Some("speakers"), false, None, Some("speakers"), None),
            AecTargets { primary: Some("speakers".into()), secondary: None }
        );
        // 3. Voice on headset, OS default is speakers -> cascaded dual AEC3.
        assert_eq!(
            plan_aec_targets(Some("headset"), false, None, Some("speakers"), None),
            AecTargets { primary: Some("headset".into()), secondary: Some("speakers".into()) }
        );
        // 4. Separate stream output on speakers while voice is on headset -> dual AEC3.
        assert_eq!(
            plan_aec_targets(Some("headset"), true, Some("speakers"), Some("speakers"), None),
            AecTargets { primary: Some("headset".into()), secondary: Some("speakers".into()) }
        );
        // 5. Separate stream output with same device as voice -> deduplicated to 1 AEC3.
        assert_eq!(
            plan_aec_targets(Some("speakers"), true, Some("speakers"), Some("speakers"), None),
            AecTargets { primary: Some("speakers".into()), secondary: None }
        );
        // 6. Windows "Default" (eConsole) even when comms differs -> 1 AEC3 on eConsole.
        assert_eq!(
            plan_aec_targets(None, false, None, Some("Speakers"), Some("Headset")),
            AecTargets { primary: None, secondary: None }
        );
        // 7. Windows "Default (Communications)" when comms != console -> dual AEC3.
        let comms = super::super::audio_device::DEFAULT_COMMUNICATIONS_DEVICE;
        assert_eq!(
            plan_aec_targets(Some(comms), false, None, Some("Speakers"), Some("Headset")),
            AecTargets { primary: Some(comms.into()), secondary: Some("Speakers".into()) }
        );
        // 8. Windows "Default (Communications)" when comms == console -> 1 AEC3.
        assert_eq!(
            plan_aec_targets(Some(comms), false, None, Some("Speakers"), Some("Speakers")),
            AecTargets { primary: None, secondary: None }
        );
        // 9. Separate stream output on speakers when voice follows default (headset).
        assert_eq!(
            plan_aec_targets(None, true, Some("speakers"), Some("headset"), None),
            AecTargets { primary: None, secondary: Some("speakers".into()) }
        );
        // 10. Separate stream output on Windows comms while voice follows eConsole (speakers).
        assert_eq!(
            plan_aec_targets(None, true, Some(comms), Some("Speakers"), Some("Headset")),
            AecTargets { primary: None, secondary: Some(comms.into()) }
        );
    }

    /// What a test hands a loopback.
    #[derive(Default)]
    pub(crate) struct Hooks {
        pub props: Vec<(&'static str, &'static str)>,
        pub transitions: std::sync::Mutex<Vec<String>>,
    }

    impl AecLoopback {
        /// A loopback on a test's own sink that can never be moved onto the
        /// desktop's default sink: `node.dont-fallback` (WirePlumber 0.5's
        /// `find-defined-target.lua`: a missing defined target is an error,
        /// never the default).
        pub(crate) fn start_pinned_for_test(sink: &str, watch_default: bool) -> (AecLoopback, Arc<Hooks>) {
            let hooks = Arc::new(Hooks { props: vec![("node.dont-fallback", "true"), ("node.dont-reconnect", "true")], ..Hooks::default() });
            let lb = AecLoopback::spawn(Some(sink), watch_default, Some(Arc::clone(&hooks))).expect("spawn the loopback thread");
            (lb, hooks)
        }

        /// As the PipeWire connection reports the OS default output.
        pub(crate) fn report_default_for_test(&self, sink: Option<&str>) {
            self.default_report.report(sink.map(str::to_string));
        }
    }

    /// `aec_reference::Starter` for tests: only ever a test's own null sink
    /// (`decibell-core-test-*`), pinned there, never watching the desktop's
    /// default output (a test injects the reports it wants).
    pub(crate) fn test_starter(target: Option<&str>, _watch_default: bool) -> Option<AecLoopback> {
        let target = target.expect("a test's loopback names its own sink, never the OS default");
        assert!(target.starts_with("decibell-core-test-"), "a test's loopback on {target}");
        Some(AecLoopback::start_pinned_for_test(target, false).0)
    }

    fn wait(what: &str, limit: std::time::Duration, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + limit;
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Starts on a null sink of the test's own (never the desktop's default
    /// sink: it used to start on `None`, the OS default, and record the
    /// desktop's output for the test), streams, and stops promptly.
    #[cfg(target_os = "linux")]
    #[test]
    fn pipewire_loopback_starts_and_stops_cleanly() {
        let Some(sink) = crate::media::test_sink::TestSink::load("aec-start") else { return };
        let (lb, _hooks) = AecLoopback::start_pinned_for_test(sink.name(), false);
        wait("the loopback to stream", std::time::Duration::from_secs(3), || lb.is_ready() || lb.is_failed());
        assert!(lb.is_ready(), "the loopback on the test sink failed");
        let ours: Vec<_> = crate::media::test_sink::own_capture_sources()
            .into_iter()
            .filter(|(node, _)| node == "decibell-aec-loopback")
            // Another test's loopback being linked this instant records nothing yet.
            .filter(|(_, source)| source != "#4294967295")
            .collect();
        assert!(
            !ours.is_empty() && ours.iter().all(|(_, source)| *source == format!("{}.monitor", sink.name()) || source.starts_with("decibell-core-test-")),
            "the loopback records only the test's sinks: {ours:?}"
        );
        let t0 = std::time::Instant::now();
        drop(lb);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "dropping AecLoopback must stop cleanly and promptly"
        );
    }

    /// Audit 2, C-5: the loopback's sink goes away. PipeWire (WirePlumber
    /// 0.5) moves an ordinary pinned stream onto the default sink, which a
    /// test can't allow, so this one is `node.dont-fallback`: its node is
    /// destroyed with an error. Whatever the stream reports, the loopback
    /// must stop being "ready" (the pipeline then falls back to its in-app
    /// reference) and say it failed (the pipeline tries it again later).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_loopback_whose_sink_goes_away_stops_being_ready() {
        let Some(mut sink) = crate::media::test_sink::TestSink::load("aec-gone") else { return };
        let (lb, hooks) = AecLoopback::start_pinned_for_test(sink.name(), false);
        wait("the loopback to stream", std::time::Duration::from_secs(3), || lb.is_ready() || lb.is_failed());
        assert!(lb.is_ready());
        let before = hooks.transitions.lock().unwrap().len();
        let t0 = std::time::Instant::now();
        sink.unload();
        wait("the loopback to stop being ready", std::time::Duration::from_secs(3), || !lb.is_ready());
        let not_ready_after = t0.elapsed();
        wait("the loopback to report it failed", std::time::Duration::from_secs(3), || lb.is_failed());
        let after: Vec<String> = hooks.transitions.lock().unwrap()[before..].to_vec();
        println!("sink unloaded: not ready after {not_ready_after:?}; the stream reported {after:?}");
    }

    /// Audit 2, C-8: a mix format the downmix can't read is refused (the
    /// WASAPI loopback fails before it is marked ready) instead of feeding
    /// AEC3 zeros as a live reference.
    #[test]
    fn only_readable_mix_formats_make_a_loopback() {
        assert!(loopback_format_readable(true, 32));
        assert!(loopback_format_readable(false, 16));
        assert!(loopback_format_readable(false, 32));
        for (float, bits) in [(false, 24), (false, 8), (true, 64), (true, 16), (false, 20)] {
            assert!(!loopback_format_readable(float, bits), "{bits}-bit float={float}");
        }
    }

    #[test]
    fn stream_states_that_stop_the_samples_end_ready() {
        use LoopbackStreamState::*;
        // Connecting is Connecting → Paused → Streaming: that first pause is no stop.
        assert_eq!(loopback_state_action(Connecting, false), StateAction::Keep);
        assert_eq!(loopback_state_action(Paused, false), StateAction::Keep);
        assert_eq!(loopback_state_action(Streaming, false), StateAction::Keep);
        // Unlinked after streaming (its sink went, WirePlumber found nothing to move it to).
        assert_eq!(loopback_state_action(Paused, true), StateAction::NotReady);
        assert_eq!(loopback_state_action(Streaming, true), StateAction::Keep);
        // Its node destroyed, PipeWire gone: over, whether or not it streamed.
        for streamed in [false, true] {
            assert_eq!(loopback_state_action(Unconnected, streamed), StateAction::Stop);
            assert_eq!(loopback_state_action(Error, streamed), StateAction::Stop);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_default_sink_is_read_from_its_metadata_value() {
        assert_eq!(linux::default_sink_name(r#"{"name":"alsa_output.usb-HP_x.analog-stereo"}"#).as_deref(), Some("alsa_output.usb-HP_x.analog-stereo"));
        assert_eq!(linux::default_sink_name(r#"{"name":""}"#).as_deref(), None);
        assert_eq!(linux::default_sink_name("not json"), None);
    }

    #[test]
    fn idle_zero_padder_keeps_exact_sample_rate_under_windows_timer_jitter() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut padder = IdleZeroPadder::new(48_000, t0);

        // Within the 20 ms grace window after a real packet, no zeros are padded
        // so normal ~10 ms WASAPI packet jitter is never double-counted.
        assert_eq!(padder.samples_due(t0 + Duration::from_millis(10)), 0);
        assert_eq!(padder.samples_due(t0 + Duration::from_millis(19)), 0);

        // Simulate 1 full second of idle output woken on Windows' ~15.625 ms
        // default timer tick (previously pushed ~30,720 samples = 64% speed).
        let mut total = 0usize;
        let mut t = t0;
        for _ in 0..64 {
            t += Duration::from_micros(15_625); // 64 * 15.625 ms == 1000 ms
            total += padder.samples_due(t);
        }
        assert_eq!(total, 48_000, "1 s of idle padding at 48 kHz must stay exact");

        // A real packet resets the anchor and grace window cleanly.
        padder.on_packet(t);
        assert_eq!(padder.samples_due(t + Duration::from_millis(15)), 0);

        // A long stall / system sleep (>50 ms) is capped to 50 ms (2,400 samples)
        // and re-anchors instead of dumping a huge burst into the ring.
        let burst = padder.samples_due(t + Duration::from_millis(500));
        assert_eq!(burst, 2_400);
        assert_eq!(padder.samples_due(t + Duration::from_millis(510)), 0);
    }
}
