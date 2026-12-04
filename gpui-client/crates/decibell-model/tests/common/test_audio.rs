//! What the stack tests' clients may play on and record from (audit 2, L-5): a null sink the test
//! makes and unloads (`decibell_harness::test_audio::NullSink`), never the desktop's devices, and
//! the self-tests' guard over every stream of this test binary's processes while it runs.
//!
//! A script that starts a voice engine (`voice-join`, `call <user>`, `answer`) gets the step
//! `audio-devices <sink>` before it (its microphone the sink's monitor, its output the sink, the
//! echo canceller's system-wide reference the sink too) and `DECIBELL_CUE_SINK=<sink>`. Without a
//! [`TestAudio`] on the test's thread such a script isn't run at all: the test panics instead of
//! opening the owner's microphone and speakers.

use std::cell::RefCell;
use std::process::Command;

use decibell_harness::test_audio::{NullSink, StreamGuard, guard_available};

thread_local! {
    /// The sink of the test running on this thread (each test runs on a thread of its own).
    static SINK: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// A test's null sink and the guard; [`TestAudio::finish`] says whether every stream stayed on it.
pub struct TestAudio {
    sink: Option<NullSink>,
    guard: Option<StreamGuard>,
}

impl TestAudio {
    /// Refuses (panics) where no sink can be made (no sound server answering `pactl`).
    pub fn start(test: &str) -> TestAudio {
        assert!(
            guard_available(),
            "refusing to start a voice engine: no sound server answers pactl here, so there is no test sink to give it"
        );
        let sink = NullSink::load(&format!("-{test}")).unwrap_or_else(|e| panic!("refusing to start a voice engine without a test sink: {e:#}"));
        SINK.with(|s| *s.borrow_mut() = Some(sink.name().to_string()));
        TestAudio { sink: Some(sink), guard: Some(StreamGuard::for_selftest()) }
    }

    /// Every stream of this binary's processes stayed on a sink one of them made; then the sink
    /// is unloaded (call it after every client exited).
    pub fn finish(mut self) {
        let report = self.guard.take().expect("guarding").finish();
        let verdict = report.verdict().unwrap_or_else(|e| panic!("{e:#}"));
        println!("{verdict}");
        if let Some(sink) = self.sink.take() {
            sink.unload().unwrap_or_else(|e| panic!("unloading the test sink: {e:#}"));
        }
    }
}

impl Drop for TestAudio {
    fn drop(&mut self) {
        SINK.with(|s| *s.borrow_mut() = None);
    }
}

/// Where a script starts a voice engine: its first `voice-join`, `call <user>` (not `wait call` /
/// `dump call`) or `answer` step.
fn engine_starts_at(steps: &[&str]) -> Option<usize> {
    steps.iter().enumerate().position(|(i, s)| match *s {
        "voice-join" | "answer" => true,
        "call" => i == 0 || !matches!(steps[i - 1], "wait" | "dump"),
        _ => false,
    })
}

/// `steps` with the test's sink before the voice engine starts, and the sink in `command`'s
/// environment. Panics for a script that starts an engine without a [`TestAudio`].
pub fn silenced(command: &mut Command, steps: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = steps.iter().map(|s| s.to_string()).collect();
    let Some(at) = engine_starts_at(steps) else { return out };
    let sink = SINK
        .with(|s| s.borrow().clone())
        .unwrap_or_else(|| panic!("this script starts a voice engine ({:?}) but the test has no TestAudio: refusing to open the desktop's devices", steps[at]));
    out.splice(at..at, ["audio-devices".to_string(), sink.clone()]);
    command.env("DECIBELL_CUE_SINK", sink);
    out
}

#[test]
fn engines_start_at_a_join_a_call_or_an_answer() {
    assert_eq!(engine_starts_at(&["login", "x", "wait", "call", "incoming", "dump", "call", "answer"]), Some(7));
    assert_eq!(engine_starts_at(&["login", "x", "deafen", "voice-join", "Lounge"]), Some(3));
    assert_eq!(engine_starts_at(&["login", "x", "wait-file", "go", "call", "perf4", "wait", "call", "idle"]), Some(4));
    assert_eq!(engine_starts_at(&["login", "x", "dump", "call", "logout"]), None);
}
