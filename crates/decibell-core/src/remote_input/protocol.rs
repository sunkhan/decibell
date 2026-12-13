//! Compact binary protocol, state-snapshot diffing, and dangerous-shortcut
//! filtering for remote game takeover UDP payloads.
//!
//! Zero heap allocation on the hot path: every frame fits on the stack and
//! stays well within `REMOTE_INPUT_MAX_PAYLOAD` (256 bytes, including the
//! 28-byte MLS envelope on community voice channels).

use crate::media::packet::REMOTE_INPUT_MAX_PAYLOAD;

pub const PROTOCOL_VERSION: u8 = 1;

pub const FLAG_HAS_KB: u8 = 1 << 0;
pub const FLAG_HAS_MOUSE: u8 = 1 << 1;
pub const FLAG_HAS_GAMEPAD: u8 = 1 << 2;
pub const FLAG_MOUSE_RELATIVE: u8 = 1 << 3;

pub const MAX_HELD_KEYS: usize = 16;
pub const MAX_TAP_KEYS: usize = 8;

/// Mouse button bitmask (matches wire layout).
pub const MOUSE_BTN_LEFT: u8 = 1 << 0;
pub const MOUSE_BTN_RIGHT: u8 = 1 << 1;
pub const MOUSE_BTN_MIDDLE: u8 = 1 << 2;
pub const MOUSE_BTN_X1: u8 = 1 << 3;
pub const MOUSE_BTN_X2: u8 = 1 << 4;

/// Canonical evdev codes used by the dangerous-shortcut filter (matches
/// `crates/decibell-core/src/hotkeys/keys.rs`).
pub mod evdev_keys {
    pub const ESCAPE: u16 = 1;
    pub const TAB: u16 = 15;
    pub const CTRL_LEFT: u16 = 29;
    pub const SHIFT_LEFT: u16 = 42;
    pub const SHIFT_RIGHT: u16 = 54;
    pub const ALT_LEFT: u16 = 56;
    pub const F1: u16 = 59;
    pub const F4: u16 = 62;
    pub const F10: u16 = 68;
    pub const F11: u16 = 87;
    pub const F12: u16 = 88;
    pub const CTRL_RIGHT: u16 = 97;
    pub const ALT_RIGHT: u16 = 100;
    pub const DELETE: u16 = 111;
    pub const META_LEFT: u16 = 125;
    pub const META_RIGHT: u16 = 126;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MouseFrame {
    pub relative: bool,
    pub buttons: u8,
    /// Absolute: normalized `0..=32767` within captured frame. Relative: delta `dx`.
    pub x: i16,
    /// Absolute: normalized `0..=32767` within captured frame. Relative: delta `dy`.
    pub y: i16,
    /// Vertical scroll delta in 1/120th detent units.
    pub wheel_y: i16,
    /// Horizontal scroll delta in 1/120th detent units.
    pub wheel_x: i16,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GamepadFrame {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyboardFrame {
    pub held_len: u8,
    pub held: [u16; MAX_HELD_KEYS],
    pub tap_len: u8,
    pub taps: [u16; MAX_TAP_KEYS],
}

impl Default for KeyboardFrame {
    fn default() -> Self {
        Self {
            held_len: 0,
            held: [0; MAX_HELD_KEYS],
            tap_len: 0,
            taps: [0; MAX_TAP_KEYS],
        }
    }
}

impl KeyboardFrame {
    pub fn held_slice(&self) -> &[u16] {
        &self.held[..(self.held_len as usize).min(MAX_HELD_KEYS)]
    }
    pub fn tap_slice(&self) -> &[u16] {
        &self.taps[..(self.tap_len as usize).min(MAX_TAP_KEYS)]
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputFrame {
    pub session_id: u32,
    pub client_ts_ms: u32,
    pub kb: Option<KeyboardFrame>,
    pub mouse: Option<MouseFrame>,
    pub gamepad: Option<GamepadFrame>,
}

impl InputFrame {
    /// Encode into `out` without heap allocation. Returns written byte count.
    pub fn encode_into(&self, out: &mut [u8]) -> Option<usize> {
        let mut flags = 0u8;
        if self.kb.is_some() {
            flags |= FLAG_HAS_KB;
        }
        if let Some(m) = self.mouse {
            flags |= FLAG_HAS_MOUSE;
            if m.relative {
                flags |= FLAG_MOUSE_RELATIVE;
            }
        }
        if self.gamepad.is_some() {
            flags |= FLAG_HAS_GAMEPAD;
        }

        let mut pos = 0usize;
        if out.len() < 10 {
            return None;
        }
        out[pos] = PROTOCOL_VERSION;
        pos += 1;
        out[pos..pos + 4].copy_from_slice(&self.session_id.to_le_bytes());
        pos += 4;
        out[pos] = flags;
        pos += 1;
        out[pos..pos + 4].copy_from_slice(&self.client_ts_ms.to_le_bytes());
        pos += 4;

        if let Some(kb) = self.kb {
            let held = kb.held_slice();
            let taps = kb.tap_slice();
            let need = 1 + held.len() * 2 + 1 + taps.len() * 2;
            if pos + need > out.len() {
                return None;
            }
            out[pos] = held.len() as u8;
            pos += 1;
            for &k in held {
                out[pos..pos + 2].copy_from_slice(&k.to_le_bytes());
                pos += 2;
            }
            out[pos] = taps.len() as u8;
            pos += 1;
            for &k in taps {
                out[pos..pos + 2].copy_from_slice(&k.to_le_bytes());
                pos += 2;
            }
        }

        if let Some(m) = self.mouse {
            if pos + 9 > out.len() {
                return None;
            }
            out[pos] = m.buttons;
            pos += 1;
            out[pos..pos + 2].copy_from_slice(&m.x.to_le_bytes());
            pos += 2;
            out[pos..pos + 2].copy_from_slice(&m.y.to_le_bytes());
            pos += 2;
            out[pos..pos + 2].copy_from_slice(&m.wheel_y.to_le_bytes());
            pos += 2;
            out[pos..pos + 2].copy_from_slice(&m.wheel_x.to_le_bytes());
            pos += 2;
        }

        if let Some(g) = self.gamepad {
            if pos + 16 > out.len() {
                return None;
            }
            out[pos..pos + 2].copy_from_slice(&g.buttons.to_le_bytes());
            pos += 2;
            out[pos] = g.left_trigger;
            pos += 1;
            out[pos] = g.right_trigger;
            pos += 1;
            out[pos..pos + 2].copy_from_slice(&g.lx.to_le_bytes());
            pos += 2;
            out[pos..pos + 2].copy_from_slice(&g.ly.to_le_bytes());
            pos += 2;
            out[pos..pos + 2].copy_from_slice(&g.rx.to_le_bytes());
            pos += 2;
            out[pos..pos + 2].copy_from_slice(&g.ry.to_le_bytes());
            pos += 2;
            out[pos..pos + 4].fill(0);
            pos += 4;
        }

        (pos <= REMOTE_INPUT_MAX_PAYLOAD).then_some(pos)
    }

    /// Decode from a raw payload slice. Rejects malformed or truncated frames.
    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < 10 || buf.len() > REMOTE_INPUT_MAX_PAYLOAD {
            return None;
        }
        if buf[0] != PROTOCOL_VERSION {
            return None;
        }
        let session_id = u32::from_le_bytes(buf[1..5].try_into().ok()?);
        if session_id == 0 {
            return None;
        }
        let flags = buf[5];
        let client_ts_ms = u32::from_le_bytes(buf[6..10].try_into().ok()?);
        let mut pos = 10usize;

        let kb = if flags & FLAG_HAS_KB != 0 {
            if pos >= buf.len() {
                return None;
            }
            let held_count = buf[pos] as usize;
            pos += 1;
            if held_count > MAX_HELD_KEYS || pos + held_count * 2 > buf.len() {
                return None;
            }
            let mut frame = KeyboardFrame {
                held_len: held_count as u8,
                ..Default::default()
            };
            for i in 0..held_count {
                frame.held[i] = u16::from_le_bytes([buf[pos], buf[pos + 1]]);
                pos += 2;
            }
            if pos >= buf.len() {
                return None;
            }
            let tap_count = buf[pos] as usize;
            pos += 1;
            if tap_count > MAX_TAP_KEYS || pos + tap_count * 2 > buf.len() {
                return None;
            }
            frame.tap_len = tap_count as u8;
            for i in 0..tap_count {
                frame.taps[i] = u16::from_le_bytes([buf[pos], buf[pos + 1]]);
                pos += 2;
            }
            Some(frame)
        } else {
            None
        };

        let mouse = if flags & FLAG_HAS_MOUSE != 0 {
            if pos + 9 > buf.len() {
                return None;
            }
            let buttons = buf[pos];
            let x = i16::from_le_bytes([buf[pos + 1], buf[pos + 2]]);
            let y = i16::from_le_bytes([buf[pos + 3], buf[pos + 4]]);
            let wheel_y = i16::from_le_bytes([buf[pos + 5], buf[pos + 6]]);
            let wheel_x = i16::from_le_bytes([buf[pos + 7], buf[pos + 8]]);
            pos += 9;
            let relative = flags & FLAG_MOUSE_RELATIVE != 0;
            Some(MouseFrame {
                relative,
                buttons,
                x: if relative { x } else { x.clamp(0, 32767) },
                y: if relative { y } else { y.clamp(0, 32767) },
                wheel_y,
                wheel_x,
            })
        } else {
            None
        };

        let gamepad = if flags & FLAG_HAS_GAMEPAD != 0 {
            if pos + 16 > buf.len() {
                return None;
            }
            let g = GamepadFrame {
                buttons: u16::from_le_bytes([buf[pos], buf[pos + 1]]),
                left_trigger: buf[pos + 2],
                right_trigger: buf[pos + 3],
                lx: i16::from_le_bytes([buf[pos + 4], buf[pos + 5]]),
                ly: i16::from_le_bytes([buf[pos + 6], buf[pos + 7]]),
                rx: i16::from_le_bytes([buf[pos + 8], buf[pos + 9]]),
                ry: i16::from_le_bytes([buf[pos + 10], buf[pos + 11]]),
            };
            pos += 16;
            Some(g)
        } else {
            None
        };

        if pos != buf.len() {
            return None;
        }
        Some(Self {
            session_id,
            client_ts_ms,
            kb,
            mouse,
            gamepad,
        })
    }
}

/// Returns true when `seq` is strictly newer than `last` in 16-bit wrapping space.
#[inline]
pub fn seq_is_newer(seq: u16, last: u16) -> bool {
    let diff = seq.wrapping_sub(last);
    diff > 0 && diff < 0x8000
}

/// Returns true if pressing `key` while `held` is active would trigger a
/// dangerous OS shortcut (blocked unless `allow_sys_shortcuts` is true).
pub fn is_blocked_shortcut(key: u16, held: &[u16], allow_sys_shortcuts: bool) -> bool {
    if allow_sys_shortcuts {
        return false;
    }
    use evdev_keys::*;
    if key == META_LEFT || key == META_RIGHT {
        return true;
    }
    let has = |k: u16| held.contains(&k);
    let ctrl = has(CTRL_LEFT) || has(CTRL_RIGHT) || key == CTRL_LEFT || key == CTRL_RIGHT;
    let alt = has(ALT_LEFT) || has(ALT_RIGHT) || key == ALT_LEFT || key == ALT_RIGHT;
    let shift = has(SHIFT_LEFT) || has(SHIFT_RIGHT) || key == SHIFT_LEFT || key == SHIFT_RIGHT;

    // Ctrl+Alt+Delete
    if ctrl && alt && (key == DELETE || has(DELETE)) {
        return true;
    }
    // Alt+Tab / Alt+Esc / Alt+F4
    if alt && matches!(key, TAB | ESCAPE | F4) {
        return true;
    }
    if (key == ALT_LEFT || key == ALT_RIGHT) && (has(TAB) || has(ESCAPE) || has(F4)) {
        return true;
    }
    // Ctrl+Shift+Esc (Task Manager)
    if ctrl && shift && (key == ESCAPE || has(ESCAPE)) {
        return true;
    }
    // Ctrl+Alt+F1..F12 (Linux VT switch)
    let is_fn = (F1..=F10).contains(&key) || key == F11 || key == F12;
    if ctrl && alt && is_fn {
        return true;
    }
    false
}

/// Host-side state tracker for one KB+Mouse controller.
/// Diffs incoming state snapshots against what is actually pressed on the host
/// OS, enforcing sequence monotonicity and the dangerous-shortcut filter.
#[derive(Default)]
pub struct KbMouseTracker {
    has_seq: bool,
    last_seq: u16,
    held: [u16; MAX_HELD_KEYS],
    held_len: usize,
    buttons: u8,
    last_abs_pos: Option<(i16, i16)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyTransition {
    Down(u16),
    Up(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButtonTransition {
    Down(u8),
    Up(u8),
}

#[derive(Debug, Default)]
pub struct StateDiff {
    pub keys: Vec<KeyTransition>,
    pub mouse_buttons: Vec<MouseButtonTransition>,
    pub mouse_move: Option<(bool, i16, i16)>,
    pub wheel: Option<(i16, i16)>,
}

impl KbMouseTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn held_keys(&self) -> &[u16] {
        &self.held[..self.held_len]
    }

    pub fn held_buttons(&self) -> u8 {
        self.buttons
    }

    /// Compute the transitions needed to bring the host OS to `frame`.
    /// Returns `None` if `seq` is stale (out-of-order / duplicate).
    pub fn apply(&mut self, seq: u16, frame: &InputFrame, allow_sys_shortcuts: bool) -> Option<StateDiff> {
        if self.has_seq && !seq_is_newer(seq, self.last_seq) {
            return None;
        }
        self.has_seq = true;
        self.last_seq = seq;

        let mut diff = StateDiff::default();

        if let Some(kb) = frame.kb {
            let incoming = kb.held_slice();
            // 1. Release keys that were held but are no longer in incoming.
            let mut next_held = [0u16; MAX_HELD_KEYS];
            let mut next_len = 0usize;
            for &k in &self.held[..self.held_len] {
                if incoming.contains(&k) {
                    next_held[next_len] = k;
                    next_len += 1;
                } else {
                    diff.keys.push(KeyTransition::Up(k));
                }
            }
            // 2. Press new keys from incoming, subject to shortcut filter.
            for &k in incoming {
                if k == 0 || next_held[..next_len].contains(&k) {
                    continue;
                }
                if is_blocked_shortcut(k, &next_held[..next_len], allow_sys_shortcuts) {
                    continue;
                }
                if next_len < MAX_HELD_KEYS {
                    next_held[next_len] = k;
                    next_len += 1;
                    diff.keys.push(KeyTransition::Down(k));
                }
            }
            self.held = next_held;
            self.held_len = next_len;

            // 3. Apply single-tick taps (keys pressed & released within one tick).
            for &k in kb.tap_slice() {
                if k == 0 || self.held[..self.held_len].contains(&k) {
                    continue;
                }
                if is_blocked_shortcut(k, &self.held[..self.held_len], allow_sys_shortcuts) {
                    continue;
                }
                diff.keys.push(KeyTransition::Down(k));
                diff.keys.push(KeyTransition::Up(k));
            }
        }

        if let Some(m) = frame.mouse {
            let changed = self.buttons ^ m.buttons;
            for bit in 0..5u8 {
                let mask = 1u8 << bit;
                if changed & mask != 0 {
                    if m.buttons & mask != 0 {
                        diff.mouse_buttons.push(MouseButtonTransition::Down(mask));
                    } else {
                        diff.mouse_buttons.push(MouseButtonTransition::Up(mask));
                    }
                }
            }
            self.buttons = m.buttons & 0x1f;
            if m.relative {
                self.last_abs_pos = None;
                if m.x != 0 || m.y != 0 {
                    diff.mouse_move = Some((true, m.x, m.y));
                }
            } else {
                let pos = (m.x, m.y);
                let any_button_down = diff
                    .mouse_buttons
                    .iter()
                    .any(|b| matches!(b, MouseButtonTransition::Down(_)));
                if self.last_abs_pos != Some(pos) || any_button_down {
                    diff.mouse_move = Some((false, m.x, m.y));
                    self.last_abs_pos = Some(pos);
                }
            }
            if m.wheel_x != 0 || m.wheel_y != 0 {
                diff.wheel = Some((m.wheel_x, m.wheel_y));
            }
        }

        Some(diff)
    }

    /// Release every currently pressed synthetic key and mouse button (used on
    /// watchdog timeout, focus loss, revoke, or stream end).
    pub fn release_all(&mut self) -> StateDiff {
        let mut diff = StateDiff::default();
        for &k in &self.held[..self.held_len] {
            diff.keys.push(KeyTransition::Up(k));
        }
        self.held_len = 0;
        for bit in 0..5u8 {
            let mask = 1u8 << bit;
            if self.buttons & mask != 0 {
                diff.mouse_buttons.push(MouseButtonTransition::Up(mask));
            }
        }
        self.buttons = 0;
        self.last_abs_pos = None;
        diff
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_full_frame() {
        let mut kb = KeyboardFrame::default();
        kb.held_len = 2;
        kb.held[0] = 17; // W
        kb.held[1] = 32; // D
        kb.tap_len = 1;
        kb.taps[0] = 57; // Space

        let frame = InputFrame {
            session_id: 0xdead_beef,
            client_ts_ms: 42_123,
            kb: Some(kb),
            mouse: Some(MouseFrame {
                relative: false,
                buttons: MOUSE_BTN_LEFT | MOUSE_BTN_RIGHT,
                x: 16384,
                y: 8192,
                wheel_y: 120,
                wheel_x: -60,
            }),
            gamepad: Some(GamepadFrame {
                buttons: 0x1234,
                left_trigger: 200,
                right_trigger: 55,
                lx: -12000,
                ly: 24000,
                rx: 500,
                ry: -500,
            }),
        };

        let mut buf = [0u8; REMOTE_INPUT_MAX_PAYLOAD];
        let n = frame.encode_into(&mut buf).expect("encode");
        assert!(n <= REMOTE_INPUT_MAX_PAYLOAD);
        let decoded = InputFrame::decode(&buf[..n]).expect("decode");
        assert_eq!(decoded, frame);
    }

    #[test]
    fn rejects_bad_frames() {
        assert!(InputFrame::decode(&[]).is_none());
        assert!(InputFrame::decode(&[2, 1, 0, 0, 0, 0, 0, 0, 0, 0]).is_none()); // bad version
        assert!(InputFrame::decode(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_none()); // session_id == 0
        assert!(InputFrame::decode(&[1, 1, 0, 0, 0, FLAG_HAS_MOUSE, 0, 0, 0, 0]).is_none()); // truncated
    }

    #[test]
    fn snapshot_diff_heals_dropped_packet_and_preserves_taps() {
        let mut tr = KbMouseTracker::new();

        // Packet 1: W pressed
        let mut kb1 = KeyboardFrame::default();
        kb1.held_len = 1;
        kb1.held[0] = 17;
        let f1 = InputFrame { session_id: 1, kb: Some(kb1), ..Default::default() };
        let d1 = tr.apply(1, &f1, false).unwrap();
        assert_eq!(d1.keys, vec![KeyTransition::Down(17)]);

        // Packet 2 (W up, D down) dropped! Packet 3 arrives with D held + Space tap.
        let mut kb3 = KeyboardFrame::default();
        kb3.held_len = 1;
        kb3.held[0] = 32;
        kb3.tap_len = 1;
        kb3.taps[0] = 57;
        let f3 = InputFrame { session_id: 1, kb: Some(kb3), ..Default::default() };
        let d3 = tr.apply(3, &f3, false).unwrap();
        assert_eq!(
            d3.keys,
            vec![
                KeyTransition::Up(17),
                KeyTransition::Down(32),
                KeyTransition::Down(57),
                KeyTransition::Up(57),
            ]
        );

        // Late packet 2 arrives out of order → ignored.
        assert!(tr.apply(2, &f1, false).is_none());

        // Release all clears D cleanly.
        let rel = tr.release_all();
        assert_eq!(rel.keys, vec![KeyTransition::Up(32)]);
        assert!(tr.held_keys().is_empty());
    }

    #[test]
    fn blocks_dangerous_shortcuts_unless_allowed() {
        use evdev_keys::*;
        assert!(is_blocked_shortcut(META_LEFT, &[], false));
        assert!(!is_blocked_shortcut(META_LEFT, &[], true));
        assert!(is_blocked_shortcut(TAB, &[ALT_LEFT], false));
        assert!(is_blocked_shortcut(F4, &[ALT_LEFT], false));
        assert!(is_blocked_shortcut(DELETE, &[CTRL_LEFT, ALT_LEFT], false));
        assert!(is_blocked_shortcut(ESCAPE, &[CTRL_LEFT, SHIFT_LEFT], false));
        assert!(is_blocked_shortcut(F1, &[CTRL_LEFT, ALT_LEFT], false));
        // Normal gaming combos stay allowed.
        assert!(!is_blocked_shortcut(17, &[SHIFT_LEFT], false)); // Shift+W
        assert!(!is_blocked_shortcut(57, &[CTRL_LEFT], false)); // Ctrl+Space
    }

    #[test]
    fn simultaneous_key_and_lmb_release_clears_both_without_spurious_move() {
        let mut tr = KbMouseTracker::new();

        // Hold D + LMB at (10000, 10000).
        let mut kb1 = KeyboardFrame::default();
        kb1.held_len = 1;
        kb1.held[0] = 32; // KeyD
        let f1 = InputFrame {
            session_id: 1,
            kb: Some(kb1),
            mouse: Some(MouseFrame {
                relative: false,
                buttons: MOUSE_BTN_LEFT,
                x: 10000,
                y: 10000,
                wheel_x: 0,
                wheel_y: 0,
            }),
            ..Default::default()
        };
        let d1 = tr.apply(1, &f1, false).unwrap();
        assert_eq!(d1.keys, vec![KeyTransition::Down(32)]);
        assert_eq!(d1.mouse_buttons, vec![MouseButtonTransition::Down(MOUSE_BTN_LEFT)]);
        assert_eq!(d1.mouse_move, Some((false, 10000, 10000)));

        // Heartbeat with identical state emits NO move and NO transitions.
        let d2 = tr.apply(2, &f1, false).unwrap();
        assert!(d2.keys.is_empty());
        assert!(d2.mouse_buttons.is_empty());
        assert_eq!(d2.mouse_move, None);

        // Release both D and LMB at same position.
        let f3 = InputFrame {
            session_id: 1,
            kb: Some(KeyboardFrame::default()),
            mouse: Some(MouseFrame {
                relative: false,
                buttons: 0,
                x: 10000,
                y: 10000,
                wheel_x: 0,
                wheel_y: 0,
            }),
            ..Default::default()
        };
        let d3 = tr.apply(3, &f3, false).unwrap();
        assert_eq!(d3.keys, vec![KeyTransition::Up(32)]);
        assert_eq!(d3.mouse_buttons, vec![MouseButtonTransition::Up(MOUSE_BTN_LEFT)]);
        assert_eq!(d3.mouse_move, None);
        assert_eq!(tr.held_buttons(), 0);
        assert!(tr.held_keys().is_empty());
    }
}
