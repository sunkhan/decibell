//! Echo cancellation's render reference for the voice loop.
//!
//! **Section 1b of the loop** (`feed_aec_reference`): which signal each AEC3
//! stage cancels this tick. Moved out of `run_audio_pipeline` (audit 2, C-3)
//! so tests can drive the choice without devices. The primary stage prefers
//! the system-wide speaker loopback (it cancels games, browser video and
//! music as well as Decibell) while it streams, and takes Decibell's own mix
//! (`OutputMix`'s in-app tap) while the loopback starts, whenever it stops
//! streaming (C-5) and if it fails. The cascaded secondary stage runs only
//! while its own loopback (the second output device) is ready, and stops if
//! that one fails.
//!
//! **The loopbacks themselves** ([`EchoReference`]: which devices, started
//! and stopped when) without holding up the voice pipeline's thread, which
//! refills the playback rings (one device pull plus 10 ms each) every 5 ms
//! (audit 2):
//! - **C-4.** Which devices to capture depends on the OS default output, a
//!   blocking lookup (`pactl get-default-sink`, no timeout; COM on Windows),
//!   and a loopback that is replaced or dropped joins its capture thread. The
//!   lookup runs on a helper thread that exists only for it, its plan coming
//!   back on a channel drained in the loop's tick; a loopback that goes is
//!   joined by a thread of its own (`AecLoopback::stop_detached`). Starting
//!   one only spawns its thread.
//! - **C-5.** A loopback whose samples stop without an error (unlinked, its
//!   node gone, PipeWire gone) stops being ready (`aec_loopback.rs`), and a
//!   primary that is not ready, for whatever reason, hands the reference back
//!   to the in-app tap until it streams again.
//! - **C-6.** The second stage's device is the OS default output as it was
//!   when the stage started. On Linux the primary loopback's PipeWire
//!   connection reports the default (`default.audio.sink` of the `default`
//!   metadata: an event) and the plan is made again from it, with no lookup;
//!   on Windows `DefaultOutputChanged` asks for a new plan.
//! - **C-7.** A loopback that fails is tried again after 1, 2, 4, 8 and 16 s
//!   (checked in the loop's tick: no timer of its own), then not until the
//!   next device change; it starts over once one streams.
//!
//! Switching between the two references is what the pipeline did before
//! (AEC3's render rate and buffer start over); only the moment differs by the
//! lookup's few milliseconds. Nothing here touches when samples are captured,
//! played or handed to a device.

use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ringbuf::{traits::Consumer, HeapCons};

use super::aec_loopback::{self, AecLoopback, AecTargets};
use super::audio_device::OutputPullStats;
use super::capture_chain::CaptureChain;

/// What the loop reads of a loopback capture.
pub(crate) trait RenderSource {
    fn is_failed(&self) -> bool;
    fn is_ready(&self) -> bool;
    fn sample_rate(&self) -> u32;
    fn consumer_mut(&mut self) -> &mut HeapCons<f32>;
}

impl RenderSource for AecLoopback {
    fn is_failed(&self) -> bool {
        AecLoopback::is_failed(self)
    }
    fn is_ready(&self) -> bool {
        AecLoopback::is_ready(self)
    }
    fn sample_rate(&self) -> u32 {
        AecLoopback::sample_rate(self)
    }
    fn consumer_mut(&mut self) -> &mut HeapCons<f32> {
        AecLoopback::consumer_mut(self)
    }
}

/// The loop's echo-reference state, borrowed for one tick.
pub(crate) struct AecReference<'a, L> {
    pub loopback: &'a mut Option<L>,
    /// The primary stage is fed from `loopback` (not the in-app tap).
    pub using_system_loopback: &'a mut bool,
    /// The rate the primary stage's reference is resampled from.
    pub render_rate: &'a mut u32,
    pub secondary_loopback: &'a mut Option<L>,
    pub secondary_active: &'a mut bool,
    pub secondary_render_rate: &'a mut u32,
}

/// How `feed_aec_reference` / `EchoReference::tick_with_mode` should route
/// reference audio on this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AecFeedMode {
    /// Normal operation: prefer system-wide speaker loopback, falling back to
    /// `OutputMix`'s in-app tap when loopback is not ready or unavailable.
    Normal,
    /// Mic loopback ("Hear myself") is playing our own processed voice to the
    /// primary output device. Drain the primary system loopback ring to keep it
    /// fresh without feeding our own voice into AEC3, and feed the in-app
    /// `OutputMix` tap instead (which carries peers/streams/cues without our
    /// mic monitor).
    InAppOnly,
    /// Capture processing is paused (mic muted). Drain all reference rings so
    /// no stale backlog builds up, without pushing render frames into AEC3
    /// (preventing `RenderOverrun` from wiping AEC3's converged/transparent
    /// state while muted).
    DrainOnly,
}

/// Feed the echo canceller's stage(s) their reference for this tick. Called
/// while echo cancellation is on and Studio Mode off.
#[cfg(test)]
pub(crate) fn feed_aec_reference<L: RenderSource>(
    chain: &mut CaptureChain,
    st: AecReference<'_, L>,
    main_pull: &OutputPullStats,
    render_ref_cons: &Mutex<HeapCons<f32>>,
    output_sample_rate: u32,
) {
    feed_aec_reference_with_mode(chain, st, main_pull, render_ref_cons, output_sample_rate, AecFeedMode::Normal);
}

/// Like [`feed_aec_reference`], honoring `mode` for mic loopback (`InAppOnly`)
/// and mute-paused capture (`DrainOnly`).
pub(crate) fn feed_aec_reference_with_mode<L: RenderSource>(
    chain: &mut CaptureChain,
    st: AecReference<'_, L>,
    main_pull: &OutputPullStats,
    render_ref_cons: &Mutex<HeapCons<f32>>,
    output_sample_rate: u32,
    mode: AecFeedMode,
) {
    let AecReference {
        loopback: aec_loopback,
        using_system_loopback: aec_using_system_loopback,
        render_rate: aec_render_rate,
        secondary_loopback: aec_secondary_loopback,
        secondary_active: aec_secondary_active,
        secondary_render_rate: aec_secondary_render_rate,
    } = st;

    if mode == AecFeedMode::DrainOnly {
        if let Some(lb) = aec_loopback.as_mut() {
            let c = lb.consumer_mut();
            while c.try_pop().is_some() {}
        }
        if let Some(lb2) = aec_secondary_loopback.as_mut() {
            let c = lb2.consumer_mut();
            while c.try_pop().is_some() {}
        }
        if let Ok(mut c) = render_ref_cons.lock() {
            while c.try_pop().is_some() {}
        }
        chain.clear_render();
        chain.clear_secondary_render();
        return;
    }

    let mut fed_from_system = false;
    if let Some(lb) = aec_loopback.as_mut() {
        if lb.is_failed() {
            log::info!("[pipeline] System AEC loopback unavailable — using in-app OutputMix render reference");
            *aec_loopback = None;
            if *aec_using_system_loopback {
                *aec_using_system_loopback = false;
                main_pull.set_aec_active(true);
                if let Ok(mut c) = render_ref_cons.lock() { while c.try_pop().is_some() {} }
                if *aec_render_rate != output_sample_rate {
                    *aec_render_rate = output_sample_rate;
                    chain.set_render_rate(*aec_render_rate);
                } else {
                    chain.clear_render();
                }
            }
        } else if mode == AecFeedMode::InAppOnly {
            // Drain system loopback while "Hear myself" is active so the ring
            // never stalls, without feeding our own looped-back voice into AEC3.
            let c = lb.consumer_mut();
            while c.try_pop().is_some() {}
        } else if lb.is_ready() {
            let rate = lb.sample_rate();
            if !*aec_using_system_loopback {
                *aec_using_system_loopback = true;
                main_pull.set_aec_active(false);
                if let Ok(mut c) = render_ref_cons.lock() { while c.try_pop().is_some() {} }
                if rate != *aec_render_rate {
                    *aec_render_rate = rate;
                    chain.set_render_rate(rate);
                } else {
                    chain.clear_render();
                }
                log::info!("[pipeline] AEC3 switched to system-wide speaker loopback ({}Hz)", rate);
            } else if rate != *aec_render_rate {
                *aec_render_rate = rate;
                chain.set_render_rate(rate);
            }
            chain.feed_render(lb.consumer_mut());
            fed_from_system = true;
        }
    }
    if !fed_from_system {
        // Present but not streaming (unlinked, PipeWire gone: audit 2, C-5), or
        // bypassed for `InAppOnly` during "Hear myself": the in-app tap feeds
        // AEC3 until system loopback resumes.
        if *aec_using_system_loopback {
            if mode == AecFeedMode::InAppOnly {
                log::info!("[pipeline] Mic loopback active — switching AEC3 primary reference to in-app OutputMix tap");
            } else {
                log::info!("[pipeline] System AEC loopback not streaming — using in-app OutputMix render reference");
            }
            *aec_using_system_loopback = false;
            main_pull.set_aec_active(true);
            if let Ok(mut c) = render_ref_cons.lock() { while c.try_pop().is_some() {} }
            if *aec_render_rate != output_sample_rate {
                *aec_render_rate = output_sample_rate;
                chain.set_render_rate(*aec_render_rate);
            } else {
                chain.clear_render();
            }
        }
        if *aec_render_rate != output_sample_rate {
            *aec_render_rate = output_sample_rate;
            chain.set_render_rate(*aec_render_rate);
        }
        if let Ok(mut rr_cons) = render_ref_cons.lock() {
            chain.feed_render(&mut rr_cons);
        }
    }

    // Secondary cascaded AEC3 stage (only active when two distinct
    // output devices are in play, e.g. headset voice + desk speakers).
    if let Some(lb2) = aec_secondary_loopback.as_mut() {
        if lb2.is_failed() {
            log::info!("[pipeline] Secondary AEC loopback unavailable — disabling cascaded AEC3 stage");
            *aec_secondary_loopback = None;
            if *aec_secondary_active {
                *aec_secondary_active = false;
                chain.set_secondary_aec(false);
            }
        } else if lb2.is_ready() {
            let rate = lb2.sample_rate();
            if !*aec_secondary_active {
                *aec_secondary_active = true;
                *aec_secondary_render_rate = rate;
                chain.set_secondary_render_rate(rate);
                chain.set_secondary_aec(true);
                log::info!("[pipeline] Cascaded secondary AEC3 active ({}Hz)", rate);
            } else if rate != *aec_secondary_render_rate {
                *aec_secondary_render_rate = rate;
                chain.set_secondary_render_rate(rate);
            }
            chain.feed_secondary_render(lb2.consumer_mut());
        }
    }
}

// ── The loopbacks: which devices, started and stopped when ─────────────────

/// The device settings the reference is planned from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AecWant {
    /// The voice output device (None: the OS default).
    pub voice: Option<String>,
    /// Stream audio plays on a device of its own.
    pub separate: bool,
    pub stream: Option<String>,
}

/// Plans the targets of a want: blocking (an OS lookup). Tests hand in a slow one.
pub(crate) type Resolver = std::sync::Arc<dyn Fn(&AecWant) -> AecTargets + Send + Sync>;

/// Starts a loopback on a device (None: the OS default), the primary one
/// watching the OS default output. Tests hand in one that only ever opens
/// their own sinks.
pub(crate) type Starter = fn(Option<&str>, bool) -> Option<AecLoopback>;

fn resolve(want: &AecWant) -> AecTargets {
    aec_loopback::resolve_aec_targets(want.voice.as_deref(), want.separate, want.stream.as_deref())
}

/// What a request keeps of the loopbacks running now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Restart {
    /// Both go now (a device the primary captures changed).
    All,
    /// The second stage goes now (the stream output changed).
    Secondary,
    /// Each stays if the new plan keeps its device.
    Changed,
}

/// The pipeline's state the reference works on.
pub(crate) struct AecCx<'a> {
    pub chain: &'a mut CaptureChain,
    /// The main output's statistics, which carry the in-app reference tap.
    pub main_pull: &'a OutputPullStats,
    /// The in-app reference ring (post-mixer mono at the output's rate).
    pub render_ref_cons: &'a Mutex<HeapCons<f32>>,
    /// The rate AEC3's primary render input is set to.
    pub render_rate: &'a mut u32,
    /// The main output device's rate (the in-app reference's).
    pub output_rate: u32,
}

const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRIES: u32 = 5;

pub(crate) struct EchoReference {
    resolver: Resolver,
    starter: Starter,
    /// What is wanted (None: no system loopback: echo cancellation off, or
    /// Studio Mode).
    want: Option<AecWant>,
    /// Bumped by every request and cancel: a plan for an older one is dropped.
    generation: u64,
    pending: bool,
    plan_tx: mpsc::Sender<(u64, AecTargets)>,
    plan_rx: mpsc::Receiver<(u64, AecTargets)>,
    primary: Option<AecLoopback>,
    primary_target: Option<String>,
    secondary: Option<AecLoopback>,
    secondary_target: Option<String>,
    /// The primary loopback's default-output reports read so far.
    default_seen: u64,
    /// AEC3 is fed from the primary loopback (else from the in-app tap).
    using_system: bool,
    secondary_active: bool,
    secondary_render_rate: u32,
    retry_at: Option<Instant>,
    retries: u32,
    /// Helper threads started (tests count them).
    pub(crate) helpers_started: u32,
}

impl EchoReference {
    pub fn new() -> Self {
        Self::with(std::sync::Arc::new(resolve), AecLoopback::start_with)
    }

    pub fn with(resolver: Resolver, starter: Starter) -> Self {
        let (plan_tx, plan_rx) = mpsc::channel();
        EchoReference {
            resolver,
            starter,
            want: None,
            generation: 0,
            pending: false,
            plan_tx,
            plan_rx,
            primary: None,
            primary_target: None,
            secondary: None,
            secondary_target: None,
            default_seen: 0,
            using_system: false,
            secondary_active: false,
            secondary_render_rate: super::codec::SAMPLE_RATE,
            retry_at: None,
            retries: 0,
            helpers_started: 0,
        }
    }

    /// The cascaded second stage is running (fed from its loopback).
    pub fn secondary_active(&self) -> bool {
        self.secondary_active
    }

    pub fn secondary_render_rate(&self) -> u32 {
        self.secondary_render_rate
    }

    #[cfg(test)]
    pub fn using_system(&self) -> bool {
        self.using_system
    }

    #[cfg(test)]
    pub fn primary_for_test(&self) -> Option<&AecLoopback> {
        self.primary.as_ref()
    }

    #[cfg(test)]
    pub fn targets(&self) -> (Option<&str>, Option<&str>, bool, bool) {
        (self.primary_target.as_deref(), self.secondary_target.as_deref(), self.primary.is_some(), self.secondary.is_some())
    }

    /// Plan the reference for `want` again. Returns at once: what `restart`
    /// says goes now, and the plan (an OS lookup on a helper thread) is
    /// applied in a later [`Self::tick`].
    pub fn request(&mut self, want: AecWant, restart: Restart, cx: &mut AecCx<'_>) {
        match restart {
            Restart::All => {
                self.retire_primary(cx);
                self.retire_secondary(cx);
            }
            Restart::Secondary => self.retire_secondary(cx),
            Restart::Changed => {}
        }
        self.generation += 1;
        self.want = Some(want.clone());
        self.pending = true;
        self.retry_at = None;
        let (generation, tx, resolver) = (self.generation, self.plan_tx.clone(), std::sync::Arc::clone(&self.resolver));
        let spawned = std::thread::Builder::new().name("decibell-aec-plan".into()).spawn(move || {
            let targets = resolver(&want);
            let _ = tx.send((generation, targets));
        });
        match spawned {
            Ok(_) => self.helpers_started += 1,
            Err(e) => {
                // No thread: no system reference this time (the in-app one
                // plays on), tried again as after a failure.
                log::warn!("[pipeline] AEC loopback plan: no helper thread ({e})");
                self.pending = false;
                self.schedule_retry(Instant::now());
            }
        }
    }

    /// No system reference wanted (echo cancellation off, or Studio Mode):
    /// the loopbacks go now, a plan on its way is dropped.
    pub fn cancel(&mut self) {
        self.generation += 1;
        self.want = None;
        self.pending = false;
        self.retry_at = None;
        self.retries = 0;
        if let Some(lb) = self.primary.take() {
            lb.stop_detached();
        }
        if let Some(lb) = self.secondary.take() {
            lb.stop_detached();
        }
        self.primary_target = None;
        self.secondary_target = None;
        self.using_system = false;
        self.secondary_active = false;
    }

    /// The OS default output changed (Windows' notification): plan again,
    /// keeping what the new plan keeps.
    pub fn default_output_changed(&mut self, cx: &mut AecCx<'_>) {
        if let Some(want) = self.want.clone() {
            self.request(want, Restart::Changed, cx);
        }
    }

    /// Once per loop: a plan that came back, a loopback that failed or
    /// reported a new default output, a retry that is due; then AEC3's
    /// render input for this tick (section 1b of the pipeline's loop).
    #[allow(dead_code)]
    pub fn tick(&mut self, now: Instant, cx: &mut AecCx<'_>) {
        self.tick_with_mode(now, AecFeedMode::Normal, cx);
    }

    /// Like [`Self::tick`], honoring `mode` for mic loopback (`InAppOnly`) and
    /// mute-paused capture (`DrainOnly`).
    pub fn tick_with_mode(&mut self, now: Instant, mode: AecFeedMode, cx: &mut AecCx<'_>) {
        let mut planned = None;
        while let Ok((generation, targets)) = self.plan_rx.try_recv() {
            if generation == self.generation && self.want.is_some() {
                planned = Some(targets);
            }
        }
        if let Some(targets) = planned {
            self.pending = false;
            self.apply(targets, cx);
        }

        if self.primary.as_ref().is_some_and(AecLoopback::is_failed) {
            log::info!("[pipeline] System AEC loopback unavailable — using in-app OutputMix render reference");
            self.retire_primary(cx);
            self.schedule_retry(now);
        }
        if self.secondary.as_ref().is_some_and(AecLoopback::is_failed) {
            log::info!("[pipeline] Secondary AEC loopback unavailable — disabling cascaded AEC3 stage");
            self.retire_secondary(cx);
            self.schedule_retry(now);
        }

        // Linux: the OS default output, as the primary's PipeWire connection
        // heard it named. Planned again at once (no lookup): only a loopback
        // whose device changes is replaced.
        let report = self.primary.as_ref().and_then(|lb| lb.default_output_report(&mut self.default_seen));
        if let (Some(reported), Some(want)) = (report, self.want.clone()) {
            if self.pending {
                // A lookup is on its way and may have read the old default.
                self.request(want, Restart::Changed, cx);
            } else {
                let default = aec_loopback::default_output_override().or(reported);
                let targets = aec_loopback::pin_to_override(
                    aec_loopback::plan_aec_targets(want.voice.as_deref(), want.separate, want.stream.as_deref(), default.as_deref(), None),
                    aec_loopback::default_output_override().as_deref(),
                );
                self.apply(targets, cx);
            }
        }

        if self.retry_at.is_some_and(|at| now >= at) {
            self.retry_at = None;
            if let Some(want) = self.want.clone() {
                log::info!("[pipeline] AEC loopback: trying again ({} of {RETRIES})", self.retries);
                self.request(want, Restart::Changed, cx);
            }
        }

        self.feed(mode, cx);
    }

    /// Start what the plan wants and isn't running on its device; stop what
    /// it no longer wants.
    fn apply(&mut self, targets: AecTargets, cx: &mut AecCx<'_>) {
        if self.primary.is_none() || self.primary_target != targets.primary {
            self.retire_primary(cx);
            self.primary = (self.starter)(targets.primary.as_deref(), true);
            self.primary_target = targets.primary.clone();
            self.default_seen = 0;
        }
        if self.secondary_target != targets.secondary || (targets.secondary.is_some() && self.secondary.is_none()) {
            self.retire_secondary(cx);
            self.secondary = targets.secondary.as_deref().and_then(|d| (self.starter)(Some(d), false));
            self.secondary_target = targets.secondary;
        }
    }

    fn retire_primary(&mut self, cx: &mut AecCx<'_>) {
        if let Some(lb) = self.primary.take() {
            lb.stop_detached();
        }
        self.primary_target = None;
        if self.using_system {
            self.use_in_app(cx);
        }
    }

    fn retire_secondary(&mut self, cx: &mut AecCx<'_>) {
        if let Some(lb) = self.secondary.take() {
            lb.stop_detached();
        }
        self.secondary_target = None;
        if self.secondary_active {
            self.secondary_active = false;
            cx.chain.set_secondary_aec(false);
        }
    }

    fn schedule_retry(&mut self, now: Instant) {
        if self.retries < RETRIES && self.retry_at.is_none() {
            self.retry_at = Some(now + RETRY_FIRST * (1 << self.retries));
            self.retries += 1;
        }
    }

    /// AEC3's primary reference back to the in-app tap at once (a primary
    /// stopped by a request; the feed does the same for one not streaming).
    fn use_in_app(&mut self, cx: &mut AecCx<'_>) {
        self.using_system = false;
        cx.main_pull.set_aec_active(true);
        if let Ok(mut c) = cx.render_ref_cons.lock() {
            while c.try_pop().is_some() {}
        }
        if *cx.render_rate != cx.output_rate {
            *cx.render_rate = cx.output_rate;
            cx.chain.set_render_rate(cx.output_rate);
        } else {
            cx.chain.clear_render();
        }
    }

    /// Section 1b for this tick ([`feed_aec_reference_with_mode`]); a loopback
    /// that starts streaming ends the retries' count.
    fn feed(&mut self, mode: AecFeedMode, cx: &mut AecCx<'_>) {
        let (was_system, was_secondary) = (self.using_system, self.secondary_active);
        feed_aec_reference_with_mode(
            cx.chain,
            AecReference {
                loopback: &mut self.primary,
                using_system_loopback: &mut self.using_system,
                render_rate: cx.render_rate,
                secondary_loopback: &mut self.secondary,
                secondary_active: &mut self.secondary_active,
                secondary_render_rate: &mut self.secondary_render_rate,
            },
            cx.main_pull,
            cx.render_ref_cons,
            cx.output_rate,
            mode,
        );
        if (self.using_system && !was_system) || (self.secondary_active && !was_secondary) {
            self.retries = 0;
        }
    }
}
