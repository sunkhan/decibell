//! The echo canceller's reference without holding up the voice loop (audit 2,
//! C-4 to C-7): `aec_reference.rs` driven as the pipeline drives it (a
//! request from a control message, a tick every 5 ms), against null sinks the
//! tests make (`test_sink.rs`; skipped without a sound server). Every
//! loopback here is on a test's own sink, pinned there (`test_starter`): none
//! records the desktop's output.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapRb};

use super::aec_loopback::tests::test_starter;
use super::aec_loopback::AecTargets;
use super::aec_reference::{AecCx, AecWant, EchoReference, Restart, Resolver};
use super::audio_device::OutputPullStats;
use super::capture_chain::CaptureChain;

/// The pipeline's state the reference works on.
struct Rig {
    chain: CaptureChain,
    pull: OutputPullStats,
    render_ref: Mutex<HeapCons<f32>>,
    render_rate: u32,
}

impl Rig {
    fn new() -> Rig {
        let (_prod, cons) = HeapRb::<f32>::new(4_800).split();
        let mut chain = CaptureChain::new(48_000);
        let _ = chain.set_aec(true);
        Rig { chain, pull: OutputPullStats::new(None), render_ref: Mutex::new(cons), render_rate: 48_000 }
    }

    fn cx(&mut self) -> AecCx<'_> {
        AecCx { chain: &mut self.chain, main_pull: &self.pull, render_ref_cons: &self.render_ref, render_rate: &mut self.render_rate, output_rate: 48_000 }
    }
}

fn want(voice: &str) -> AecWant {
    AecWant { voice: Some(voice.to_string()), separate: false, stream: None }
}

/// A plan that takes `delay` to make (the OS lookup: `pactl get-default-sink`
/// has no timeout, COM can stall) and names `primary`.
fn slow_resolver(primary: String, delay: Duration) -> Resolver {
    Arc::new(move |_| {
        std::thread::sleep(delay);
        AecTargets { primary: Some(primary.clone()), secondary: None }
    })
}

/// How long a gated lookup waits for its gate before it gives up: only a
/// lookup run where the gate's own opener waits for it ever gets there.
const GATE_GIVES_UP: Duration = Duration::from_secs(30);

/// A lookup that lasts until the test says it is done ([`Gate::open`]), not a
/// span of time: whether the loop waited for it then doesn't depend on how
/// busy the machine is. One that waits [`GATE_GIVES_UP`] for its gate (the
/// thread that would open it was waiting on the lookup) says so.
#[derive(Default)]
struct Gate {
    /// (opened by the test, the lookup gave up waiting)
    state: Mutex<(bool, bool)>,
    opened: std::sync::Condvar,
}

impl Gate {
    fn open(&self) {
        self.state.lock().unwrap().0 = true;
        self.opened.notify_all();
    }

    fn is_open(&self) -> bool {
        self.state.lock().unwrap().0
    }

    fn gave_up(&self) -> bool {
        self.state.lock().unwrap().1
    }
}

/// A plan that is made when `gate` opens and names `primary`.
fn gated_resolver(primary: String, gate: Arc<Gate>) -> Resolver {
    Arc::new(move |_| {
        let state = gate.state.lock().unwrap();
        let (mut state, waited) = gate.opened.wait_timeout_while(state, GATE_GIVES_UP, |s| !s.0).unwrap();
        if waited.timed_out() {
            state.1 = true;
        }
        AecTargets { primary: Some(primary.clone()), secondary: None }
    })
}

/// The voice loop as it paces a playback ring: every 5 ms it refills the ring
/// to its low-water mark, and a device thread pulls 10 ms every 10 ms of real
/// time. The pipeline's mark is one pull plus 10 ms; here it is four pulls, so
/// that a busy machine's scheduling (other builds, other tests) can't starve
/// the device: only a real stall of the loop does. `work(tick)` runs in the tick
/// before the refill, as the control messages do; the loop runs `ticks` ticks,
/// then on until `work` says it is done (at most [`GATE_GIVES_UP`] more).
/// Returns the pulls that found the ring short (a gap in every voice) and the
/// longest tick.
fn voice_loop(ticks: usize, mut work: impl FnMut(usize) -> bool) -> (u32, Duration) {
    const PULL: usize = 480;
    const LOW_WATER: usize = 4 * PULL;
    let (mut prod, mut cons) = HeapRb::<i16>::new(48_000).split();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let short = Arc::new(std::sync::atomic::AtomicU32::new(0));
    for _ in 0..LOW_WATER {
        let _ = prod.try_push(1);
    }
    let device = {
        let (stop, short) = (Arc::clone(&stop), Arc::clone(&short));
        std::thread::spawn(move || {
            let mut next = Instant::now() + Duration::from_millis(10);
            let mut buf = [0i16; PULL];
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                }
                next += Duration::from_millis(10);
                if cons.pop_slice(&mut buf) < PULL {
                    short.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        })
    };
    // Let the device settle into its period first.
    std::thread::sleep(Duration::from_millis(30));
    let mut longest = Duration::ZERO;
    let started = Instant::now();
    for tick in 0.. {
        let start = Instant::now();
        let done = work(tick);
        while prod.occupied_len() < LOW_WATER {
            let _ = prod.try_push(1);
        }
        let took = start.elapsed();
        longest = longest.max(took);
        if tick + 1 >= ticks && (done || started.elapsed() > GATE_GIVES_UP) {
            break;
        }
        if took < Duration::from_millis(5) {
            std::thread::sleep(Duration::from_millis(5) - took);
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Release);
    let _ = device.join();
    (short.load(std::sync::atomic::Ordering::Relaxed), longest)
}

/// Audit 2, C-4. The plan's OS lookup made slow (300 ms; `pactl` has no
/// timeout): run inline on the voice loop, as it was, the tick stalls for it
/// and the device finds the ring short again and again; through
/// `EchoReference`, the request returns at once, the loop keeps the ring
/// filled, and the plan is applied ticks later (the loopback starts on the
/// test's sink).
///
/// Off the loop the lookup is gated rather than timed: it lasts until the
/// loop has ticked through what 300 ms are to it (60 ticks), and it is the
/// loop's own thread that ends it. Before (a 300 ms sleep) "the plan came back
/// after the lookup" was a count of ticks against a span of real time, and a
/// busy machine's longer ticks fit fewer into it (applied at tick 77 against
/// 78, 2026-12-04); and "the request returns at once" / "no tick waits on the
/// lookup" were read off the clock (under 5 ms, under 20 ms), which a busy
/// machine's scheduling alone broke (a request of 7.4 ms with a build beside
/// it). Gated, the plan can't come back before the lookup ended, and a
/// request or tick that waited for the lookup at all, for any time, would
/// wait for a gate only its own thread opens (the lookup gives up after
/// [`GATE_GIVES_UP`] and says so): neither depends on how busy the machine
/// is. The times are still measured and printed; the device's ring (four
/// pulls deep, see [`voice_loop`]) is what a real stall shows in.
#[cfg(target_os = "linux")]
#[test]
fn a_slow_default_output_lookup_never_holds_up_the_voice_loop() {
    let Some(sink) = super::test_sink::TestSink::load("c4") else { return };
    let delay = Duration::from_millis(300);
    let resolver = slow_resolver(sink.name().to_string(), delay);
    const ASKED: usize = 20;
    const LOOKED_UP: usize = ASKED + 300 / 5;

    // Before: the lookup on the loop's thread.
    let inline = Arc::clone(&resolver);
    let w = want(sink.name());
    let (short_before, longest_before) = voice_loop(120, |tick| {
        if tick == ASKED {
            let _ = inline(&w);
        }
        true
    });

    // After.
    let gate = Arc::new(Gate::default());
    let mut rig = Rig::new();
    let mut aec = EchoReference::with(gated_resolver(sink.name().to_string(), Arc::clone(&gate)), test_starter);
    let mut request_took = Duration::ZERO;
    let mut applied_at = None;
    let mut applied_while_looking_up = false;
    let (short_after, longest_after) = voice_loop(120, |tick| {
        if tick == ASKED {
            let t = Instant::now();
            aec.request(want(sink.name()), Restart::All, &mut rig.cx());
            request_took = t.elapsed();
        }
        if tick == LOOKED_UP {
            gate.open();
        }
        aec.tick(Instant::now(), &mut rig.cx());
        if applied_at.is_none() && aec.targets().2 {
            applied_at = Some(tick);
            applied_while_looking_up = !gate.is_open();
        }
        applied_at.is_some()
    });
    println!(
        "C-4, a 300 ms lookup: inline, the longest tick {:.1} ms and {short_before} short device pulls; \
         off the loop (the lookup ended at tick {LOOKED_UP}), the request {:.3} ms, the longest tick {:.2} ms, {short_after} short pulls, the plan applied at tick {applied_at:?}",
        longest_before.as_secs_f64() * 1e3,
        request_took.as_secs_f64() * 1e3,
        longest_after.as_secs_f64() * 1e3,
    );
    assert!(longest_before >= delay && short_before >= 20, "the inline lookup stalls the loop (the harness sees it)");
    assert!(!gate.gave_up(), "the request or a tick waited for the lookup ({request_took:?}, the longest tick {longest_after:?})");
    assert_eq!(short_after, 0, "the device never finds the ring short");
    assert!(!applied_while_looking_up && applied_at.is_some_and(|t| t >= LOOKED_UP), "the plan came back after the lookup ({applied_at:?})");
    drop(aec);
}

/// A request superseded by another before its lookup is done: only the last
/// one's plan is applied; and a cancel drops a plan on its way.
#[cfg(target_os = "linux")]
#[test]
fn only_the_latest_plan_is_applied() {
    let Some(first) = super::test_sink::TestSink::load("plan-a") else { return };
    let Some(second) = super::test_sink::TestSink::load("plan-b") else { return };
    let names = (first.name().to_string(), second.name().to_string());
    let resolver: Resolver = Arc::new(move |w: &AecWant| {
        std::thread::sleep(Duration::from_millis(if w.voice.as_deref() == Some(names.0.as_str()) { 150 } else { 20 }));
        AecTargets { primary: w.voice.clone(), secondary: None }
    });
    let mut rig = Rig::new();
    let mut aec = EchoReference::with(resolver, test_starter);
    aec.request(want(first.name()), Restart::All, &mut rig.cx());
    aec.request(want(second.name()), Restart::All, &mut rig.cx());
    let deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < deadline {
        aec.tick(Instant::now(), &mut rig.cx());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(aec.targets().0, Some(second.name()), "the second request's plan");
    aec.cancel();
    aec.request(want(first.name()), Restart::All, &mut rig.cx());
    aec.cancel();
    std::thread::sleep(Duration::from_millis(200));
    aec.tick(Instant::now(), &mut rig.cx());
    assert_eq!(aec.targets(), (None, None, false, false), "a cancelled plan is never applied");
}

/// Ticks until `done`, as the pipeline's loop does (every 5 ms).
fn run_until(aec: &mut EchoReference, rig: &mut Rig, limit: Duration, what: &str, mut done: impl FnMut(&EchoReference) -> bool) {
    let deadline = Instant::now() + limit;
    while !done(aec) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        aec.tick(Instant::now(), &mut rig.cx());
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Audit 2, C-5 and C-7: the primary loopback's sink goes away. AEC3's
/// reference goes back to the in-app tap at once (before: the loopback stayed
/// "ready" unless PipeWire reported an error, with the in-app tap switched
/// off), the loopback is tried again (before: never), and once a sink of
/// that name is back the system reference is used again.
#[cfg(target_os = "linux")]
#[test]
fn a_loopback_that_stops_falls_back_and_is_tried_again() {
    let Some(mut sink) = super::test_sink::TestSink::load("c7") else { return };
    let name = sink.name().to_string();
    let resolver: Resolver = Arc::new(|w: &AecWant| AecTargets { primary: w.voice.clone(), secondary: None });
    let mut rig = Rig::new();
    let mut aec = EchoReference::with(resolver, test_starter);
    aec.request(want(&name), Restart::All, &mut rig.cx());
    run_until(&mut aec, &mut rig, Duration::from_secs(3), "the system reference", |a| a.using_system());
    assert!(!rig.pull.aec_active(), "the in-app tap is off while the loopback feeds AEC3");

    sink.unload();
    let gone = Instant::now();
    run_until(&mut aec, &mut rig, Duration::from_secs(3), "the in-app reference", |a| !a.using_system());
    println!("C-5: back on the in-app reference {:?} after the sink went", gone.elapsed());
    assert!(rig.pull.aec_active(), "the in-app tap feeds AEC3 again");
    let helpers = aec.helpers_started;

    // A sink of that name again (a headset plugged back in); the retry finds it.
    let again = super::test_sink::TestSink::load_named(&name).expect("the sink again");
    run_until(&mut aec, &mut rig, Duration::from_secs(8), "the system reference again", |a| a.using_system());
    println!("C-7: tried again {} time(s); the system reference back {:?} after the sink went", aec.helpers_started - helpers, gone.elapsed());
    assert!(aec.helpers_started > helpers, "the loopback was planned again");
    drop(aec);
    drop(again);
}

/// Audit 2, C-6: the second stage follows the OS default output. Driven by
/// the reports the primary loopback's PipeWire connection makes (injected
/// here: the test must not change the desktop's default). Voice plays on A;
/// the default becomes B (a second stage on B starts), then A (it stops:
/// one device), then B again. No lookup is made for a report.
#[cfg(target_os = "linux")]
#[test]
fn the_second_stage_follows_the_os_default_output() {
    let Some(a) = super::test_sink::TestSink::load("c6-a") else { return };
    let Some(b) = super::test_sink::TestSink::load("c6-b") else { return };
    let resolver: Resolver = Arc::new(|w: &AecWant| AecTargets { primary: w.voice.clone(), secondary: None });
    let mut rig = Rig::new();
    let mut aec = EchoReference::with(resolver, test_starter);
    aec.request(want(a.name()), Restart::All, &mut rig.cx());
    run_until(&mut aec, &mut rig, Duration::from_secs(3), "the primary on A", |a| a.using_system());
    let helpers = aec.helpers_started;

    aec.primary_for_test().unwrap().report_default_for_test(Some(b.name()));
    run_until(&mut aec, &mut rig, Duration::from_secs(3), "the second stage on B", |x| x.secondary_active());
    assert_eq!(aec.targets(), (Some(a.name()), Some(b.name()), true, true));
    assert!(rig.chain.secondary_aec_active(), "the cascaded stage runs");

    aec.primary_for_test().unwrap().report_default_for_test(Some(a.name()));
    aec.tick(Instant::now(), &mut rig.cx());
    assert_eq!(aec.targets(), (Some(a.name()), None, true, false), "one device: no second stage");
    assert!(!aec.secondary_active() && !rig.chain.secondary_aec_active());

    aec.primary_for_test().unwrap().report_default_for_test(Some(b.name()));
    run_until(&mut aec, &mut rig, Duration::from_secs(3), "the second stage on B again", |x| x.secondary_active());
    assert_eq!(aec.helpers_started, helpers, "no lookup for a reported default");
    assert!(aec.using_system(), "the primary on A was kept throughout");
}

/// A request keeps a loopback whose device the new plan keeps
/// (`Restart::Changed`), as the stream output's change keeps the primary.
#[cfg(target_os = "linux")]
#[test]
fn a_new_plan_keeps_what_it_does_not_change() {
    let Some(a) = super::test_sink::TestSink::load("keep-a") else { return };
    let Some(b) = super::test_sink::TestSink::load("keep-b") else { return };
    let b_name = b.name().to_string();
    let resolver: Resolver = Arc::new(move |w: &AecWant| AecTargets {
        primary: w.voice.clone(),
        secondary: w.separate.then(|| b_name.clone()),
    });
    let mut rig = Rig::new();
    let mut aec = EchoReference::with(resolver, test_starter);
    aec.request(want(a.name()), Restart::All, &mut rig.cx());
    run_until(&mut aec, &mut rig, Duration::from_secs(3), "the primary", |x| x.using_system());
    aec.request(AecWant { separate: true, ..want(a.name()) }, Restart::Secondary, &mut rig.cx());
    run_until(&mut aec, &mut rig, Duration::from_secs(3), "the second stage", |x| x.secondary_active());
    assert!(aec.using_system(), "the primary was never replaced");
}

/// The calls C-4 took off the voice thread, measured on this machine (run by
/// hand: `cargo test --lib measure_the_blocking_calls -- --ignored
/// --nocapture`): the OS default-output lookup (`pactl get-default-sink`),
/// starting a loopback, and stopping one (its thread joined), which is what
/// each device change, echo-cancellation or Studio Mode switch did inline.
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn measure_the_blocking_calls() {
    let Some(sink) = super::test_sink::TestSink::load("measure") else { return };
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let summary = |mut v: Vec<f64>| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        format!("min {:.2} / median {:.2} / max {:.2} ms", v[0], v[v.len() / 2], v[v.len() - 1])
    };
    let mut lookups = Vec::new();
    for _ in 0..20 {
        let t = Instant::now();
        let _ = super::aec_loopback::resolve_aec_targets(Some(sink.name()), false, None);
        lookups.push(ms(t.elapsed()));
    }
    let (mut starts, mut stops) = (Vec::new(), Vec::new());
    for _ in 0..10 {
        let t = Instant::now();
        let lb = test_starter(Some(sink.name()), false).unwrap();
        starts.push(ms(t.elapsed()));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !lb.is_ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        let t = Instant::now();
        drop(lb);
        stops.push(ms(t.elapsed()));
    }
    println!("the lookup (pactl get-default-sink): {}", summary(lookups));
    println!("a loopback's start: {}", summary(starts));
    println!("a loopback's stop and join: {}", summary(stops));
}
