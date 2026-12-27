//! In-session whisper target list (`Voice::whisper_list`).
//!
//! Cleared when we leave voice (or switch channels), and preserved when a listed
//! peer leaves and later rejoins the channel while we remain in voice.
//!
//! Emits a keyed [`WhisperTargetChanged`] event per uid so toggling one peer
//! repaints only their sidebar row, stage tile, and open context menu.

use std::collections::HashSet;

use gpui::{Context, EventEmitter};

use crate::ids::Uid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WhisperTargetChanged {
    pub uid: Uid,
    pub listed: bool,
}

#[derive(Default)]
pub struct WhisperList {
    targets: HashSet<Uid>,
}

impl EventEmitter<WhisperTargetChanged> for WhisperList {}

impl WhisperList {
    pub fn contains(&self, uid: Uid) -> bool {
        self.targets.contains(&uid)
    }

    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    pub fn len(&self) -> usize {
        self.targets.len()
    }

    pub fn targets(&self) -> Vec<Uid> {
        let mut out: Vec<Uid> = self.targets.iter().copied().collect();
        out.sort_unstable();
        out
    }

    /// Toggle `uid` in the whisper list and return whether they are now listed.
    pub fn toggle(&mut self, uid: Uid, cx: &mut Context<Self>) -> bool {
        let listed = if self.targets.remove(&uid) {
            false
        } else {
            self.targets.insert(uid);
            true
        };
        cx.emit(WhisperTargetChanged { uid, listed });
        cx.notify();
        listed
    }

    /// Wipe the entire whisper list (called when we leave voice).
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if self.targets.is_empty() {
            return;
        }
        let removed: Vec<Uid> = self.targets.drain().collect();
        for uid in removed {
            cx.emit(WhisperTargetChanged { uid, listed: false });
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{AppContext as _, TestAppContext};

    use super::*;

    #[gpui::test]
    fn toggle_and_clear_emit_keyed_events(cx: &mut TestAppContext) {
        let wl = cx.new(|_| WhisperList::default());
        let seen = Rc::new(RefCell::new(Vec::new()));
        let _sub = cx.update(|cx| {
            let seen = seen.clone();
            cx.subscribe(&wl, move |_, e: &WhisperTargetChanged, _| seen.borrow_mut().push(*e))
        });
        wl.update(cx, |w, cx| {
            assert!(w.toggle(10, cx));
            assert!(w.toggle(20, cx));
            assert!(!w.toggle(10, cx));
            assert_eq!(w.targets(), vec![20]);
            w.clear(cx);
            assert!(w.is_empty());
        });
        cx.run_until_parked();
        assert_eq!(
            *seen.borrow(),
            vec![
                WhisperTargetChanged { uid: 10, listed: true },
                WhisperTargetChanged { uid: 20, listed: true },
                WhisperTargetChanged { uid: 10, listed: false },
                WhisperTargetChanged { uid: 20, listed: false },
            ]
        );
    }
}
