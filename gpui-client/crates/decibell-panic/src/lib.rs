//! Which panics this client survives.
//!
//! The release profile unwinds (`gpui-client/Cargo.toml`), as the Electron addon's does, so the
//! core's own recovery works: its guarded workers catch a panic, log it, tell the UI (a toast) and
//! end that piece of work cleanly, and the app carries on (the decoder, the encoder, the capture
//! threads, the voice and video receive loops, the encoder probe's test encodes). Every other
//! panic must still end the process, as it did when the profile aborted: a thread that died
//! silently would leave a half-alive app (a window that looks connected with nothing behind it).
//!
//! The panic hook ([`install_hook`]) cannot see who will catch a panic, so this crate
//! says it: [`here`] answers for the panicking thread, from
//! - a section of our own code run through [`catch`] (a `catch_unwind` that marks the thread while
//!   it runs: decibell-media's FFmpeg read / seek callbacks);
//! - a core thread whose whole body is guarded ([`CORE_GUARDED_THREADS`], by name: the core can't
//!   mark its own sections without a change to `crates/decibell-core`);
//! - the core's runtime's **blocking pool** ([`RUNTIME_BLOCKING`]): where the encoder probe's
//!   guarded test encodes run, and whose other panics tokio hands to the waiting core code as an error
//!   (every `rt::spawn_blocking` result is mapped to one).
//!
//! Anything else is fatal: the hook logs the usual panic message to stderr and aborts. That
//! includes the runtime's
//! **async workers** ([`RUNTIME_WORKER`]): tokio would catch a task's panic there too, but a task
//! nobody awaits would vanish leaving the app half alive, and one that `decibell_core::rt::run`
//! awaits resumes the panic on the UI thread, and unwinding GPUI's stack from there crashed the
//! process (a SIGSEGV, seen in the release tests). So, as with the aborting profile: the
//! UI thread, GPUI's workers, our own threads, the core's unguarded threads and its async tasks, the
//! sound libraries' callback threads.

use std::cell::Cell;
use std::panic::AssertUnwindSafe;

/// Threads of `crates/decibell-core` whose body runs inside a `catch_unwind` that recovers (logs,
/// reports to the UI, ends the work): `media/mod.rs` (`decibell-audio`), `media/pipeline.rs`
/// (`decibell-voice-recv`), `media/video_recv_host.rs` (`decibell-video-recv`),
/// `media/encoder_thread.rs` (`decibell-encoder`, Windows), `media/encoder_thread_linux.rs`
/// (`decibell-encoder-linux`), `media/capture_wgc.rs` / `capture_dxgi.rs` (Windows capture).
/// Checked against the core by `core_threads_are_guarded` (a test that reads the sources).
pub const CORE_GUARDED_THREADS: &[&str] = &[
    "decibell-audio",
    "decibell-voice-recv",
    "decibell-video-recv",
    "decibell-encoder",
    "decibell-encoder-linux",
    "decibell-encoder-macos",
    "decibell-wgc-capture",
    "decibell-dxgi-capture",
];

/// The core's tokio runtime's async workers (`decibell_model::core::build_runtime`): a panic
/// there is fatal.
pub const RUNTIME_WORKER: &str = "decibell-rt";
/// The core's tokio runtime's blocking pool: a panic there is caught (by the encoder probe's own
/// `catch_unwind`, else by tokio, whose error the waiting code handles).
pub const RUNTIME_BLOCKING: &str = "decibell-rt-blocking";

/// Who catches a panic on this thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Catcher {
    /// A section of ours run through [`catch`].
    Guarded,
    /// A guarded core thread ([`CORE_GUARDED_THREADS`]).
    CoreThread(&'static str),
    /// The core's runtime's blocking pool ([`RUNTIME_BLOCKING`]).
    Runtime,
}

impl Catcher {
    /// Short label for log output.
    pub fn as_str(self) -> &'static str {
        match self {
            Catcher::Guarded => "guarded",
            Catcher::CoreThread(_) => "core-thread",
            Catcher::Runtime => "runtime",
        }
    }
}

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// `catch_unwind`, telling the panic hook that a panic inside `f` is caught here (so the process
/// carries on).
pub fn catch<R>(f: impl FnOnce() -> R) -> std::thread::Result<R> {
    struct Leave;
    impl Drop for Leave {
        fn drop(&mut self) {
            DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    DEPTH.with(|d| d.set(d.get() + 1));
    let _leave = Leave;
    std::panic::catch_unwind(AssertUnwindSafe(f))
}

/// Who catches a panic raised on the current thread now (`None`: nothing does; the process ends).
pub fn here() -> Option<Catcher> {
    if DEPTH.with(Cell::get) > 0 {
        return Some(Catcher::Guarded);
    }
    let thread = std::thread::current();
    let name = thread.name()?;
    if name == RUNTIME_BLOCKING {
        return Some(Catcher::Runtime);
    }
    CORE_GUARDED_THREADS.iter().find(|t| **t == name).map(|t| Catcher::CoreThread(t))
}

/// Installs the panic hook (idempotent): prints the usual message on stderr, then either logs a
/// warning and lets a guarded catcher unwind ([`here`] decides) or aborts the process so no
/// unguarded thread dies silently.
pub fn install_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            previous(info);
            match here() {
                Some(catcher) => {
                    let thread = std::thread::current();
                    let name = thread.name().unwrap_or("<unnamed>");
                    log::warn!("[panic] a panic on {name} is caught there ({}); the app carries on", catcher.as_str());
                }
                None => std::process::abort(),
            }
        }));
    });
}

/// Ends the process when a panic unwinds the UI thread to the bottom of its stack (e.g. a panic
/// resumed via `resume_unwind`, which skips the panic hook). Held by `boot::run` for its whole run.
pub struct AbortOnUnwind;

impl Drop for AbortOnUnwind {
    fn drop(&mut self) {
        if std::thread::panicking() {
            std::process::abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on_thread<R: Send + 'static>(name: &str, f: impl FnOnce() -> R + Send + 'static) -> R {
        std::thread::Builder::new().name(name.into()).spawn(f).unwrap().join().unwrap()
    }

    #[test]
    fn threads_and_sections() {
        assert_eq!(on_thread("decibell-video-recv", here), Some(Catcher::CoreThread("decibell-video-recv")));
        assert_eq!(on_thread("decibell-rt-blocking", here), Some(Catcher::Runtime));
        assert_eq!(on_thread("decibell-rt", here), None, "the async workers: fatal");
        assert_eq!(on_thread("decibell-media", here), None);
        assert_eq!(on_thread("decibell-media", || catch(here).unwrap()), Some(Catcher::Guarded));
        assert_eq!(on_thread("decibell-media", || catch(|| catch(here).unwrap()).unwrap()), Some(Catcher::Guarded));
        // Out of the section again, also after a caught panic.
        assert_eq!(on_thread("decibell-media", || { let _ = catch(|| panic!("caught")); here() }), None);
    }

    /// Every name in [`CORE_GUARDED_THREADS`] is spawned by the core inside a `catch_unwind`, and
    /// every core thread spawned around a `catch_unwind` is in the list.
    #[test]
    fn core_threads_are_guarded() {
        let media = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../crates/decibell-core/src/media");
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&media).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            // A thread name, then its body's first statements: a guarded body opens with the catch.
            for (at, _) in text.match_indices(".name(\"") {
                let name: String = text[at + 7..].chars().take_while(|c| *c != '"').collect();
                let mut end = (at + 1600).min(text.len());
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                let body = &text[at..end];
                let guarded = body.find("catch_unwind").is_some_and(|c| body[..c].matches(".spawn(").count() == 1);
                if guarded {
                    found.push(name);
                }
            }
        }
        found.sort();
        let mut listed: Vec<String> = CORE_GUARDED_THREADS.iter().map(|s| s.to_string()).collect();
        listed.sort();
        assert_eq!(found, listed, "the core's guarded threads changed: update CORE_GUARDED_THREADS");
    }

    /// Runs the panic hook in a child process (it aborts on an unguarded panic): panics on guarded
    /// core threads, the runtime's blocking pool, and inside `catch` unwind cleanly while the
    /// process carries on; a panic on any other thread aborts the process.
    #[test]
    fn caught_panics_carry_on_and_the_rest_end_the_process() {
        const TEST: &str = "tests::caught_panics_carry_on_and_the_rest_end_the_process";
        if let Some(mode) = std::env::var_os("DECIBELL_PANIC_TEST_CHILD") {
            install_hook();
            let on = |name: &str, f: fn()| std::thread::Builder::new().name(name.into()).spawn(f).unwrap().join();
            if mode == "caught" {
                let core = on("decibell-video-recv", || {
                    assert!(std::panic::catch_unwind(|| panic!("core worker")).is_err());
                });
                let runtime = on("decibell-rt-blocking", || {
                    assert!(std::panic::catch_unwind(|| panic!("runtime task")).is_err());
                });
                let ours = on("decibell-media", || {
                    assert!(catch(|| panic!("guarded section")).is_err());
                });
                assert!(core.is_ok() && runtime.is_ok() && ours.is_ok());
                println!("ALIVE");
                std::process::exit(0);
            }
            let _ = on("decibell-media", || panic!("unguarded"));
            println!("STILL RUNNING");
            std::process::exit(0);
        }
        let run = |mode: &str| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                .env("DECIBELL_PANIC_TEST_CHILD", mode)
                .output()
                .unwrap()
        };
        let out = run("caught");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && stdout.contains("ALIVE"), "the process carried on: {} {stdout}", out.status);

        let out = run("fatal");
        assert!(!out.status.success(), "an unguarded panic ends the process: {}", out.status);
        assert!(!String::from_utf8_lossy(&out.stdout).contains("STILL RUNNING"));
    }
}
