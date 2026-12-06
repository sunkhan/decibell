//! Where interactive parts are, for the self-tests: they click and scroll the real window at the
//! places these record (the shell's and the features' views, the kit's `Button`, `NavItem`). Off
//! unless the process was started with `DECIBELL_TEST_PROBES=1` (the self-tests that run the app
//! as a child set it): then each
//! probed element carries an invisible canvas that records its bounds when laid out, and a few
//! views record a flag when they render. Off, nothing is added to any element; in the shipped
//! build (feature `ship`) they are always off and compiled out.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::OnceLock;

use gpui::{Bounds, IntoElement, Pixels, SharedString, Styled as _, canvas};

pub fn enabled() -> bool {
    // The shipped build has no self-tests: every probe is compiled out with it.
    if cfg!(feature = "ship") {
        return false;
    }
    static ENABLED: OnceLock<bool> = OnceLock::new();
    FORCED.load(std::sync::atomic::Ordering::Relaxed)
        || *ENABLED.get_or_init(|| std::env::var_os("DECIBELL_TEST_PROBES").is_some_and(|v| v == "1"))
}

static FORCED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turns the probes on in this process from now on: a self-test that drives a window it opens
/// itself (no `--check` child to start with `DECIBELL_TEST_PROBES=1`). What renders after this
/// carries them.
pub fn enable_for_selftest() {
    FORCED.store(true, std::sync::atomic::Ordering::Relaxed);
}

thread_local! {
    static CENSUS: RefCell<Vec<(SharedString, Bounds<Pixels>, u64)>> = const { RefCell::new(Vec::new()) };
    static BOUNDS: RefCell<HashMap<SharedString, Bounds<Pixels>>> = RefCell::new(HashMap::new());
    /// While a census runs: when each probe last recorded, on the census's clock ([`all_bounds_ordered`]).
    static ORDER: RefCell<HashMap<SharedString, u64>> = RefCell::new(HashMap::new());
    static CLOCK: Cell<u64> = const { Cell::new(0) };
    static FLAGS: RefCell<HashMap<&'static str, bool>> = RefCell::new(HashMap::new());
    static TEXTS: RefCell<HashMap<SharedString, SharedString>> = RefCell::new(HashMap::new());
    static HISTORY: RefCell<HashMap<SharedString, Vec<SharedString>>> = RefCell::new(HashMap::new());
}

/// A child for an element (positioned `relative()`) whose bounds a test needs, when probes are on.
///
/// Pinned to the element's top-left corner: an absolute child with no insets sits at its static
/// position, which in a block box (GPUI's default display) comes after its in-flow siblings
/// before it. A probe placed after a child recorded bounds that far below the element (the
/// device menu's list read one list-height under the card it is drawn in).
pub fn probe(key: impl Into<SharedString>) -> Option<impl IntoElement> {
    if !enabled() {
        return None;
    }
    let key = key.into();
    Some(
        canvas(
            move |bounds, _, _| {
                BOUNDS.with(|b| b.borrow_mut().insert(key.clone(), bounds));
                note_order(&key);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full(),
    )
}

/// The census's clock: one tick per record, so records compare by when they were laid out.
fn tick() -> u64 {
    CLOCK.with(|c| {
        let t = c.get() + 1;
        c.set(t);
        t
    })
}

/// While a census runs, when `key` recorded (nothing otherwise: a self-test pays nothing for it).
fn note_order(key: &SharedString) {
    if CENSUS_ON.load(std::sync::atomic::Ordering::Relaxed) {
        let t = tick();
        ORDER.with(|o| o.borrow_mut().insert(key.clone(), t));
    }
}

/// Records bounds under `key` directly: for a probe that decides for itself whether a paint
/// counts (one drawn in two windows, of which a test drives one).
pub fn record(key: impl Into<SharedString>, bounds: Bounds<Pixels>) {
    if enabled() {
        let key = key.into();
        note_order(&key);
        BOUNDS.with(|b| b.borrow_mut().insert(key, bounds));
    }
}

/// Record a view's state as of its last render.
pub fn flag(key: &'static str, on: bool) {
    if enabled() {
        FLAGS.with(|f| f.borrow_mut().insert(key, on));
    }
}

/// Forgets what `key` recorded: a test that needs to know whether an element is drawn *now*
/// forgets it, lets the window draw, and reads [`bounds`] again (a probe keeps its last bounds
/// after its element is gone).
pub fn forget(key: &str) {
    BOUNDS.with(|b| b.borrow_mut().remove(key));
    ORDER.with(|o| o.borrow_mut().remove(key));
}

/// Forgets every probe's bounds (a measurement that reads what one frame lays out).
pub fn forget_all() {
    BOUNDS.with(|b| b.borrow_mut().clear());
    ORDER.with(|o| o.borrow_mut().clear());
}

/// Every probe's last bounds: (key, bounds).
pub fn all_bounds() -> Vec<(SharedString, Bounds<Pixels>)> {
    BOUNDS.with(|b| b.borrow().iter().map(|(k, v)| (k.clone(), *v)).collect())
}

/// [`all_bounds`] with when each was recorded on the census's clock (`None`: recorded while no
/// census ran): what is laid out later is drawn above (a dialog's content after the page behind it).
pub fn all_bounds_ordered() -> Vec<(SharedString, Bounds<Pixels>, Option<u64>)> {
    BOUNDS.with(|b| {
        ORDER.with(|o| {
            let o = o.borrow();
            b.borrow().iter().map(|(k, v)| (k.clone(), *v, o.get(k).copied())).collect()
        })
    })
}

/// Forgets the text `key` recorded (as [`forget`] does bounds).
pub fn forget_text(key: &str) {
    TEXTS.with(|t| t.borrow_mut().remove(key));
}

/// The bounds `key` was last laid out at.
pub fn bounds(key: &str) -> Option<Bounds<Pixels>> {
    BOUNDS.with(|b| b.borrow().get(key).copied())
}

/// Record the text a view last drew under `key` (a label a test reads back). A key made per item
/// (`format!`) is built only when [`enabled`] says so.
pub fn text(key: impl Into<SharedString>, text: &SharedString) {
    if enabled() {
        TEXTS.with(|t| t.borrow_mut().insert(key.into(), text.clone()));
    }
}

/// What [`text`] recorded under `key`.
pub fn text_of(key: &str) -> Option<SharedString> {
    TEXTS.with(|t| t.borrow().get(key).cloned())
}

/// Texts kept per key in [`history`] (the oldest go).
const HISTORY_CAP: usize = 64;

/// Record `text` under `key` as [`text`] does, and also append it to the key's history: every
/// render's value in order, which a test reads with [`take_history`] when it needs each one (a
/// sample after each frame misses a render when two frames come between two samples).
pub fn text_each(key: impl Into<SharedString>, text: &SharedString) {
    if enabled() {
        let key = key.into();
        HISTORY.with(|h| {
            let mut h = h.borrow_mut();
            let list = h.entry(key.clone()).or_default();
            if list.len() == HISTORY_CAP {
                list.remove(0);
            }
            list.push(text.clone());
        });
        TEXTS.with(|t| t.borrow_mut().insert(key, text.clone()));
    }
}

/// Every text [`text_each`] recorded under `key` since the last call, in order.
pub fn take_history(key: &str) -> Vec<SharedString> {
    HISTORY.with(|h| h.borrow_mut().remove(key).unwrap_or_default())
}

pub fn flag_set(key: &str) -> bool {
    FLAGS.with(|f| f.borrow().get(key).copied().unwrap_or(false))
}

static CENSUS_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A census of the kit's controls (`decibell-ui`'s buttons, links, switches, checkboxes, selects,
/// fields, sliders, settings tabs): off unless a measurement turns it on ([`start_census`]); then
/// each control laid out records what it is and where ([`census`]). For measurements of what
/// covers what (the toasts over dialogs, audit 2 D-21), never for clicking (that's [`probe`]).
pub fn start_census() {
    if !cfg!(feature = "ship") {
        CENSUS_ON.store(true, std::sync::atomic::Ordering::Relaxed);
        CENSUS.with(|c| c.borrow_mut().clear());
    }
}

/// Forgets what was recorded (a measurement redraws the window after it).
pub fn clear_census() {
    CENSUS.with(|c| c.borrow_mut().clear());
}

/// The controls laid out since the census started or was cleared: (what, bounds).
pub fn census() -> Vec<(SharedString, Bounds<Pixels>)> {
    CENSUS.with(|c| c.borrow().iter().map(|(what, b, _)| (what.clone(), *b)).collect())
}

/// [`census`] with when each control was laid out, on the same clock as [`all_bounds_ordered`].
pub fn census_ordered() -> Vec<(SharedString, Bounds<Pixels>, u64)> {
    CENSUS.with(|c| c.borrow().clone())
}

/// A child for a control (positioned `relative()`) that records it in the census while one runs;
/// `what` is called only then.
pub fn control(what: impl FnOnce() -> String) -> Option<gpui::AnyElement> {
    if cfg!(feature = "ship") || !CENSUS_ON.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let what = SharedString::from(what());
    Some(
        canvas(
            move |bounds, _, _| {
                let t = tick();
                CENSUS.with(|c| c.borrow_mut().push((what.clone(), bounds, t)));
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .into_any_element(),
    )
}
