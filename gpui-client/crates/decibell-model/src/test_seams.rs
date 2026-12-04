//! Seams the self-tests use to reach a rule the local stack can't produce on its own, compiled
//! only with the `fixtures` feature (never in a shipped build). Each changes one thing, in this
//! process, while a check inside the app sets it; the product code reads it through one function
//! that is the product's constant when nothing is set.
//!
//! - [`set_echo_timeout`]: the DM echo watchdog's wait (30 s), shortened so a check doesn't sleep
//!   it out (audit 2, A-10).
//! - [`withhold_dm_echo`]: central's echo of one DM we send never reaches the conversation (the
//!   send goes out and is stored; only the echo is lost).
//! - [`swallow_dm_send`]: one DM we send is never handed to the core (it "went out", nothing
//!   arrives anywhere: no echo, nothing in the history).
//! - [`set_roster_pages`]: smaller roster pages than the product's 500 / 200, so paging past the
//!   first page runs on the stack's communities (audit 2, A-17).

use std::cell::{Cell, RefCell};
use std::time::Duration;

thread_local! {
    static ECHO_TIMEOUT: Cell<Option<Duration>> = const { Cell::new(None) };
    static WITHHELD_ECHOES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static SWALLOWED_SENDS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static ROSTER_PAGES: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
}

/// The DM echo watchdog waits `wait` instead of its 30 s (`None`: the product's again).
pub fn set_echo_timeout(wait: Option<Duration>) {
    ECHO_TIMEOUT.with(|t| t.set(wait));
}

pub(crate) fn echo_timeout(product: Duration) -> Duration {
    ECHO_TIMEOUT.with(|t| t.get()).unwrap_or(product)
}

/// Our own echo of the next DM whose text is `text` is dropped on arrival (once).
pub fn withhold_dm_echo(text: &str) {
    WITHHELD_ECHOES.with(|w| w.borrow_mut().push(text.to_string()));
}

/// Whether this echo of ours is one to drop (and forget it).
pub(crate) fn take_withheld_echo(text: &str) -> bool {
    take(&WITHHELD_ECHOES, text)
}

/// The next DM we send whose text is `text` is not handed to the core; the send reports success.
pub fn swallow_dm_send(text: &str) {
    SWALLOWED_SENDS.with(|w| w.borrow_mut().push(text.to_string()));
}

pub(crate) fn take_swallowed_send(text: &str) -> bool {
    take(&SWALLOWED_SENDS, text)
}

/// Roster pages of `first` then `next` members (`None`: the product's sizes again).
pub fn set_roster_pages(pages: Option<(i32, i32)>) {
    ROSTER_PAGES.with(|p| p.set(pages));
}

pub(crate) fn roster_pages(product: (i32, i32)) -> (i32, i32) {
    ROSTER_PAGES.with(|p| p.get()).unwrap_or(product)
}

fn take(list: &'static std::thread::LocalKey<RefCell<Vec<String>>>, text: &str) -> bool {
    list.with(|l| {
        let mut l = l.borrow_mut();
        match l.iter().position(|t| t == text) {
            Some(at) => {
                l.remove(at);
                true
            }
            None => false,
        }
    })
}
