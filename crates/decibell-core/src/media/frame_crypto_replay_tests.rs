//! The anti-replay window's edges (audit 2, C-18), each decision checked
//! against a reference model written here from the window's contract:
//!
//! - the first counter is accepted and becomes the highest;
//! - a counter ahead of the highest (by 1 ..< 2^63, modulo 2^64) is accepted
//!   and becomes the highest;
//! - any other counter is behind (by `highest - counter`, modulo 2^64): it is
//!   accepted once if it is fewer than 2,048 behind and was never accepted,
//!   else refused.
//!
//! The model keeps every accepted counter in a set (no bitmap, no shifting),
//! so a word-shift or a wrap mistake in the window shows as a disagreement.

use super::ReplayWindow;
use std::collections::HashSet;

const WINDOW: u64 = 2048;

struct Model {
    highest: Option<u64>,
    seen: HashSet<u64>,
}

impl Model {
    fn new() -> Self {
        Model { highest: None, seen: HashSet::new() }
    }

    fn would_accept(&self, c: u64) -> bool {
        let Some(h) = self.highest else { return true };
        let ahead = c.wrapping_sub(h);
        if ahead != 0 && ahead < 1 << 63 {
            return true;
        }
        h.wrapping_sub(c) < WINDOW && !self.seen.contains(&c)
    }

    fn accept(&mut self, c: u64) -> bool {
        if !self.would_accept(c) {
            return false;
        }
        let ahead = self.highest.map(|h| c.wrapping_sub(h));
        if self.highest.is_none() || ahead.is_some_and(|a| a != 0 && a < 1 << 63) {
            self.highest = Some(c);
        }
        self.seen.insert(c);
        true
    }
}

/// The window and the model side by side; every call checks they agree.
struct Both {
    w: ReplayWindow,
    m: Model,
}

impl Both {
    fn new() -> Self {
        Both { w: ReplayWindow::new(), m: Model::new() }
    }

    #[track_caller]
    fn accept(&mut self, c: u64) -> bool {
        let pre_w = self.w.would_accept(c);
        let pre_m = self.m.would_accept(c);
        assert_eq!(pre_w, pre_m, "would_accept({c}) disagrees (window {pre_w}, model {pre_m})");
        let w = self.w.accept(c);
        let m = self.m.accept(c);
        assert_eq!(w, m, "accept({c}) disagrees (window {w}, model {m})");
        // `would_accept` is only a pre-check: whatever it says, `accept` decides the same.
        assert_eq!(w, pre_w, "would_accept({c}) = {pre_w} but accept = {w}");
        w
    }

    /// Every counter from `highest - span` to `highest + 2` against the model,
    /// without accepting anything (the read-only pre-check).
    #[track_caller]
    fn agree_around_highest(&self, span: u64) {
        let h = self.m.highest.expect("something accepted");
        for back in 0..=span {
            let c = h.wrapping_sub(back);
            assert_eq!(self.w.would_accept(c), self.m.would_accept(c), "{back} behind {h}");
        }
        for ahead in 1..=2 {
            let c = h.wrapping_add(ahead);
            assert!(self.w.would_accept(c) && self.m.would_accept(c));
        }
    }
}

#[test]
fn a_counter_2047_behind_opens_once_and_2048_behind_never() {
    for top in [5_000u64, 2_047, 1 << 40, u64::MAX] {
        let mut b = Both::new();
        assert!(b.accept(top));
        let edge = top.wrapping_sub(WINDOW - 1);
        assert!(b.accept(edge), "2047 behind {top}: inside the window");
        assert!(!b.accept(edge), "2047 behind {top}: a replay");
        assert!(!b.accept(top.wrapping_sub(WINDOW)), "2048 behind {top}: outside");
        assert!(!b.accept(top.wrapping_sub(WINDOW + 1)), "2049 behind {top}: outside");
        // One step forward and the counter that was 2047 behind is 2048 behind.
        assert!(b.accept(top.wrapping_add(1)));
        assert!(!b.accept(top.wrapping_sub(WINDOW - 2).wrapping_sub(1)), "now 2048 behind");
        assert!(b.accept(top.wrapping_sub(WINDOW - 2)), "2047 behind the new highest, never seen");
        b.agree_around_highest(WINDOW + 4);
    }
}

#[test]
fn every_bit_survives_a_shift_across_64_bit_words() {
    for n in [1u64, 2, 31, 63, 64, 65, 127, 128, 129, 191, 192, 193, 1_000, 1_023, 1_024, 1_025, 2_045, 2_046, 2_047] {
        let mut b = Both::new();
        let base = 1u64 << 33;
        // A window full of a pattern no shift preserves by accident: every
        // counter whose index mod 7 is 0, 2 or 3, from 2047 behind to the top.
        assert!(b.accept(base));
        for back in 1..WINDOW {
            if matches!(back % 7, 0 | 2 | 3) {
                assert!(b.accept(base - back));
            }
        }
        b.agree_around_highest(WINDOW + 2);
        // The shift: one counter `n` ahead.
        assert!(b.accept(base + n), "shift by {n}");
        b.agree_around_highest(WINDOW + 2);
        // Now accept everything still in the window that was never seen
        // (each once), and refuse every replay.
        for back in 0..WINDOW + 2 {
            let c = (base + n).wrapping_sub(back);
            b.accept(c);
            assert!(!b.accept(c), "{back} behind after a shift by {n}: second time");
        }
    }
}

#[test]
fn a_jump_of_2048_or_more_clears_the_window() {
    for n in [WINDOW, WINDOW + 1, WINDOW + 63, 2 * WINDOW, 1 << 20, 1 << 62] {
        let mut b = Both::new();
        let base = 77_000u64;
        for back in 0..WINDOW {
            assert!(b.accept(base - back));
        }
        assert!(b.accept(base + n), "jump by {n}");
        b.agree_around_highest(WINDOW + 2);
        // Every old counter is too old now (all were seen; none may open
        // again), and every counter of the new window was never sent: each
        // opens once. The window must have dropped the old bits, not shifted
        // them into the new window.
        for back in 0..WINDOW {
            assert!(!b.accept(base - back), "old counter {back} behind the old top, after a jump by {n}");
        }
        for back in 1..WINDOW {
            assert!(b.accept(base + n - back), "{back} behind after a jump by {n}");
        }
    }
    // Half the 64-bit space or more is not ahead: it reads as far behind.
    let mut b = Both::new();
    assert!(b.accept(10));
    assert!(!b.accept(10u64.wrapping_add(1 << 63)));
    assert!(b.accept(10u64.wrapping_add((1 << 63) - 1)));
}

#[test]
fn the_window_wraps_at_2_to_the_64() {
    let mut b = Both::new();
    let start = u64::MAX - 1_000;
    // Every other counter up to the wrap and past it.
    let mut c = start;
    for _ in 0..1_100 {
        assert!(b.accept(c));
        c = c.wrapping_add(2);
    }
    assert!(b.m.highest.unwrap() < 1_200, "highest wrapped past 0");
    b.agree_around_highest(WINDOW + 2);
    // The skipped counters on both sides of the wrap open once.
    for back in (1..WINDOW).step_by(2) {
        let c = b.m.highest.unwrap().wrapping_sub(back);
        assert!(b.accept(c), "{back} behind across the wrap");
        assert!(!b.accept(c));
    }
    // u64::MAX itself, then 0, as a pair straddling the wrap.
    let mut b = Both::new();
    assert!(b.accept(5));
    assert!(b.accept(u64::MAX - 10), "16 behind 5, across the wrap");
    assert!(!b.accept(u64::MAX - 10));
    assert!(b.accept(u64::MAX));
    assert!(b.accept(0));
    assert!(!b.accept(u64::MAX));
    assert!(!b.accept(5));
    assert!(!b.accept(5u64.wrapping_sub(WINDOW)), "2048 behind 5, across the wrap");
    assert!(b.accept(5u64.wrapping_sub(WINDOW - 1)), "2047 behind 5, across the wrap");
}

/// 300,000 counters near a moving top: steps forward of every size, packets
/// late by up to 3,000, replays, jumps; at three starting points (one that
/// wraps). The window and the model never disagree.
#[test]
fn random_traffic_agrees_with_the_model() {
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    for start in [0u64, 0x1234_5678_9abc_def0, u64::MAX - 40_000] {
        let mut b = Both::new();
        let mut top = start;
        let mut sent: Vec<u64> = Vec::with_capacity(100_000);
        for _ in 0..100_000 {
            let r = rnd();
            let c = match r % 100 {
                0..=59 => {
                    top = top.wrapping_add(1 + (r >> 8) % 3);
                    top
                }
                60..=79 => top.wrapping_sub((r >> 8) % 3_000),
                80..=94 if !sent.is_empty() => sent[(r >> 8) as usize % sent.len()],
                95..=97 => {
                    top = top.wrapping_add(60 + (r >> 8) % 140);
                    top
                }
                _ => {
                    top = top.wrapping_add(1_900 + (r >> 8) % 400);
                    top
                }
            };
            if b.accept(c) {
                sent.push(c);
            }
        }
        b.agree_around_highest(WINDOW + 8);
    }
}
