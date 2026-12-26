//! Platform-independent HID gamepad report parsers for native plug-and-play
//! viewer controller support (zero external dependencies, zero per-frame heap
//! allocations).
//!
//! Normalizes raw USB/Bluetooth HID reports into our canonical XInput-layout
//! [`GamepadFrame`] wire format:
//! - Sony DualShock 4 (PS4: USB `0x01`, BT `0x01`, BT extended `0x11`)
//! - Sony DualSense / DualSense Edge (PS5: USB `0x01`, BT simple `0x01`, BT extended `0x31`)
//! - Nintendo Switch Pro Controller (standard `0x30`/`0x21`, simple BT `0x3F`)
//! - Valve Steam Controller (2026 "Triton": USB `0x1302`, BLE `0x1303`,
//!   Proteus/Nereid wireless dongles `0x1304`/`0x1305`; reports `0x42`/`0x45`/`0x47`)
//!
//! All parsers are strictly read-only on incoming buffers. Optional volatile
//! RAM-only session init packets (Switch Pro USB handshake, Steam Controller
//! Triton lizard-mode keepalive) never touch controller flash/EEPROM/firmware.

use super::protocol::GamepadFrame;

// ── Shared XInput button bitmask constants ───────────────────────────────────

pub const BIT_DPAD_UP: u16 = 0x0001;
pub const BIT_DPAD_DOWN: u16 = 0x0002;
pub const BIT_DPAD_LEFT: u16 = 0x0004;
pub const BIT_DPAD_RIGHT: u16 = 0x0008;
pub const BIT_START: u16 = 0x0010;
pub const BIT_BACK: u16 = 0x0020;
pub const BIT_LS: u16 = 0x0040;
pub const BIT_RS: u16 = 0x0080;
pub const BIT_LB: u16 = 0x0100;
pub const BIT_RB: u16 = 0x0200;
pub const BIT_GUIDE: u16 = 0x0400;
pub const BIT_A: u16 = 0x1000;
pub const BIT_B: u16 = 0x2000;
pub const BIT_X: u16 = 0x4000;
pub const BIT_Y: u16 = 0x8000;

// ── Vendor / Product IDs ─────────────────────────────────────────────────────

pub const VID_SONY: u16 = 0x054C;
pub const PID_DS4_V1: u16 = 0x05C4;
pub const PID_DS4_V2: u16 = 0x09CC;
pub const PID_DS4_DONGLE: u16 = 0x0BA0;
pub const PID_DUALSENSE: u16 = 0x0CE6;
pub const PID_DUALSENSE_EDGE: u16 = 0x0DF2;

pub const VID_NINTENDO: u16 = 0x057E;
pub const PID_SWITCH_PRO: u16 = 0x2009;

pub const VID_VALVE: u16 = 0x28DE;
pub const PID_STEAM_TRITON_USB: u16 = 0x1302;
pub const PID_STEAM_TRITON_BLE: u16 = 0x1303;
pub const PID_STEAM_PROTEUS_DONGLE: u16 = 0x1304;
pub const PID_STEAM_NEREID_DONGLE: u16 = 0x1305;

/// Recognized native HID gamepad protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidControllerKind {
    DualShock4,
    DualSense,
    SwitchPro,
    SteamTriton { is_dongle: bool },
    GenericHid,
}

/// Classify a HID device by USB/Bluetooth `(vendor_id, product_id)`.
/// Returns `None` for unrecognized devices (callers may then fall back to
/// `HidControllerKind::GenericHid` if the HID usage is Gamepad/Joystick).
pub const fn classify_vid_pid(vid: u16, pid: u16) -> Option<HidControllerKind> {
    match (vid, pid) {
        (VID_SONY, PID_DS4_V1 | PID_DS4_V2 | PID_DS4_DONGLE) => Some(HidControllerKind::DualShock4),
        (VID_SONY, PID_DUALSENSE | PID_DUALSENSE_EDGE) => Some(HidControllerKind::DualSense),
        (VID_NINTENDO, PID_SWITCH_PRO) => Some(HidControllerKind::SwitchPro),
        (VID_VALVE, PID_STEAM_TRITON_USB | PID_STEAM_TRITON_BLE) => {
            Some(HidControllerKind::SteamTriton { is_dongle: false })
        }
        (VID_VALVE, PID_STEAM_PROTEUS_DONGLE | PID_STEAM_NEREID_DONGLE) => {
            Some(HidControllerKind::SteamTriton { is_dongle: true })
        }
        _ => None,
    }
}

/// Map a standard 8-way HID hat switch value (`0..=7`, `>= 8` neutral) into
/// XInput D-pad bits.
#[inline]
pub const fn hat_to_dpad(hat: u8) -> u16 {
    match hat {
        0 => BIT_DPAD_UP,
        1 => BIT_DPAD_UP | BIT_DPAD_RIGHT,
        2 => BIT_DPAD_RIGHT,
        3 => BIT_DPAD_DOWN | BIT_DPAD_RIGHT,
        4 => BIT_DPAD_DOWN,
        5 => BIT_DPAD_DOWN | BIT_DPAD_LEFT,
        6 => BIT_DPAD_LEFT,
        7 => BIT_DPAD_UP | BIT_DPAD_LEFT,
        _ => 0,
    }
}

/// Normalize an unsigned 8-bit axis (`0..=255`, center `128`) into signed
/// XInput `i16` (`-32768..=32767`). Set `invert = true` for HID Y axes where
/// `0` is up and `255` is down (XInput up is positive).
#[inline]
pub fn u8_axis_to_i16(v: u8, invert: bool) -> i16 {
    let centered = if v == 255 {
        32767i32
    } else {
        (v as i32 - 128) * 256
    };
    let signed = if invert { -centered } else { centered };
    signed.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Normalize an unsigned 16-bit axis (`0..=65535`, center `32768`) into signed
/// XInput `i16` (`-32768..=32767`).
#[inline]
pub fn u16_axis_to_i16(v: u16, invert: bool) -> i16 {
    let centered = v as i32 - 32768;
    let signed = if invert { -centered } else { centered };
    signed.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Normalize an arbitrary integer axis range `[min, max]` to `-32768..=32767`.
#[inline]
pub fn range_to_i16(val: i32, min: i32, max: i32, invert: bool) -> i16 {
    let span = (max as i64) - (min as i64);
    if span <= 0 {
        return 0;
    }
    let norm = ((val as i64 - min as i64) as f64 / span as f64) * 2.0 - 1.0;
    let signed = if invert { -norm } else { norm };
    (signed.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

/// Normalize an arbitrary integer trigger range `[min, max]` to `0..=255`.
#[inline]
pub fn range_to_u8(val: i32, min: i32, max: i32) -> u8 {
    let span = (max as i64) - (min as i64);
    if span <= 0 {
        return 0;
    }
    let norm = ((val as i64 - min as i64) as f64 / span as f64).clamp(0.0, 1.0);
    (norm * 255.0).round() as u8
}

// ── PlayStation DualShock 4 & DualSense ──────────────────────────────────────

#[inline]
fn parse_ps_buttons(b0: u8, b1: u8, b2: u8) -> u16 {
    let mut out = hat_to_dpad(b0 & 0x0F);
    if b0 & 0x10 != 0 {
        out |= BIT_X; // Square
    }
    if b0 & 0x20 != 0 {
        out |= BIT_A; // Cross
    }
    if b0 & 0x40 != 0 {
        out |= BIT_B; // Circle
    }
    if b0 & 0x80 != 0 {
        out |= BIT_Y; // Triangle
    }
    if b1 & 0x01 != 0 {
        out |= BIT_LB; // L1
    }
    if b1 & 0x02 != 0 {
        out |= BIT_RB; // R1
    }
    if b1 & 0x10 != 0 {
        out |= BIT_BACK; // Share / Create
    }
    if b1 & 0x20 != 0 {
        out |= BIT_START; // Options
    }
    if b1 & 0x40 != 0 {
        out |= BIT_LS; // L3
    }
    if b1 & 0x80 != 0 {
        out |= BIT_RS; // R3
    }
    if b2 & 0x01 != 0 {
        out |= BIT_GUIDE; // PS button
    }
    out
}

/// Parse a Sony DualShock 4 input report (USB `0x01`, BT basic `0x01`, or BT
/// extended `0x11`). Expects `buf[0]` to be the HID Report ID.
pub fn parse_ds4_report(buf: &[u8]) -> Option<GamepadFrame> {
    let p = match *buf.first()? {
        0x01 if buf.len() >= 10 => &buf[1..],
        0x11 if buf.len() >= 12 => &buf[3..],
        _ => return None,
    };
    Some(GamepadFrame {
        buttons: parse_ps_buttons(p[4], p[5], p[6]),
        left_trigger: p[7],
        right_trigger: p[8],
        lx: u8_axis_to_i16(p[0], false),
        ly: u8_axis_to_i16(p[1], true),
        rx: u8_axis_to_i16(p[2], false),
        ry: u8_axis_to_i16(p[3], true),
    })
}

/// Parse a Sony DualSense / DualSense Edge input report:
/// - USB `0x01` (64 bytes): triggers at `p[4..6]`, buttons at `p[7..10]`
/// - BT simple `0x01` (10 bytes): buttons at `p[4..7]`, triggers at `p[7..9]`
/// - BT extended `0x31` (78 bytes): `[0]=0x31, [1]=seq`, then USB `0x01` layout
pub fn parse_dualsense_report(buf: &[u8]) -> Option<GamepadFrame> {
    match *buf.first()? {
        // Bluetooth simple fallback report (DS5SimpleStatePacket: 1 + 9 = 10 bytes)
        0x01 if buf.len() == 10 => {
            let p = &buf[1..];
            Some(GamepadFrame {
                buttons: parse_ps_buttons(p[4], p[5], p[6]),
                left_trigger: p[7],
                right_trigger: p[8],
                lx: u8_axis_to_i16(p[0], false),
                ly: u8_axis_to_i16(p[1], true),
                rx: u8_axis_to_i16(p[2], false),
                ry: u8_axis_to_i16(p[3], true),
            })
        }
        // USB full report (64 bytes)
        0x01 if buf.len() >= 11 => {
            let p = &buf[1..];
            Some(GamepadFrame {
                buttons: parse_ps_buttons(p[7], p[8], p[9]),
                left_trigger: p[4],
                right_trigger: p[5],
                lx: u8_axis_to_i16(p[0], false),
                ly: u8_axis_to_i16(p[1], true),
                rx: u8_axis_to_i16(p[2], false),
                ry: u8_axis_to_i16(p[3], true),
            })
        }
        // Bluetooth extended report (78 bytes)
        0x31 if buf.len() >= 12 => {
            let p = &buf[2..];
            Some(GamepadFrame {
                buttons: parse_ps_buttons(p[7], p[8], p[9]),
                left_trigger: p[4],
                right_trigger: p[5],
                lx: u8_axis_to_i16(p[0], false),
                ly: u8_axis_to_i16(p[1], true),
                rx: u8_axis_to_i16(p[2], false),
                ry: u8_axis_to_i16(p[3], true),
            })
        }
        _ => None,
    }
}

// ── Nintendo Switch Pro Controller ───────────────────────────────────────────

/// Volatile USB-only handshake packets that ask a wired Switch Pro Controller
/// to start streaming standard `0x30` HID input reports (never writes flash).
pub const SWITCH_PRO_USB_HANDSHAKE: &[&[u8]] = &[
    &[0x80, 0x02], // Handshake
    &[0x80, 0x04], // Disable USB timeout / start HID report streaming
];

/// Decode a 12-bit Switch Pro stick axis (`0..=4095`, centered near `2048`,
/// physical deflection ~`±1450`, Y up = positive) into `-32768..=32767`.
#[inline]
fn switch_stick_to_i16(raw_12bit: u16) -> i16 {
    let delta = raw_12bit as i32 - 2048;
    // Small deadzone for uncalibrated hardware center jitter (~±48 counts ≈ 3%).
    if delta.abs() <= 48 {
        return 0;
    }
    ((delta * 32767) / 1450).clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Parse a Nintendo Switch Pro Controller report (`0x30` standard, `0x21`
/// subcommand reply with embedded input state, or `0x3F` simple BT report).
///
/// Face buttons use **positional** Xbox layout (South/B → A, East/A → B,
/// West/Y → X, North/X → Y) so FIFA/action games match Xbox & PlayStation.
pub fn parse_switch_pro_report(buf: &[u8]) -> Option<GamepadFrame> {
    match *buf.first()? {
        0x30 | 0x21 if buf.len() >= 12 => {
            let b3 = buf[3];
            let b4 = buf[4];
            let b5 = buf[5];
            let mut buttons = 0u16;
            // Right cluster (positional: Y=West, X=North, B=South, A=East)
            if b3 & 0x01 != 0 {
                buttons |= BIT_X;
            }
            if b3 & 0x02 != 0 {
                buttons |= BIT_Y;
            }
            if b3 & 0x04 != 0 {
                buttons |= BIT_A;
            }
            if b3 & 0x08 != 0 {
                buttons |= BIT_B;
            }
            if b3 & 0x40 != 0 {
                buttons |= BIT_RB;
            }
            let right_trigger = if b3 & 0x80 != 0 { 255 } else { 0 };
            // Center cluster
            if b4 & 0x01 != 0 {
                buttons |= BIT_BACK; // Minus
            }
            if b4 & 0x02 != 0 {
                buttons |= BIT_START; // Plus
            }
            if b4 & 0x04 != 0 {
                buttons |= BIT_RS;
            }
            if b4 & 0x08 != 0 {
                buttons |= BIT_LS;
            }
            if b4 & 0x10 != 0 {
                buttons |= BIT_GUIDE; // Home
            }
            // Left cluster
            if b5 & 0x01 != 0 {
                buttons |= BIT_DPAD_DOWN;
            }
            if b5 & 0x02 != 0 {
                buttons |= BIT_DPAD_UP;
            }
            if b5 & 0x04 != 0 {
                buttons |= BIT_DPAD_RIGHT;
            }
            if b5 & 0x08 != 0 {
                buttons |= BIT_DPAD_LEFT;
            }
            if b5 & 0x40 != 0 {
                buttons |= BIT_LB;
            }
            let left_trigger = if b5 & 0x80 != 0 { 255 } else { 0 };

            let lx_raw = (buf[6] as u16) | (((buf[7] & 0x0F) as u16) << 8);
            let ly_raw = ((buf[7] >> 4) as u16) | ((buf[8] as u16) << 4);
            let rx_raw = (buf[9] as u16) | (((buf[10] & 0x0F) as u16) << 8);
            let ry_raw = ((buf[10] >> 4) as u16) | ((buf[11] as u16) << 4);

            Some(GamepadFrame {
                buttons,
                left_trigger,
                right_trigger,
                lx: switch_stick_to_i16(lx_raw),
                ly: switch_stick_to_i16(ly_raw),
                rx: switch_stick_to_i16(rx_raw),
                ry: switch_stick_to_i16(ry_raw),
            })
        }
        0x3F if buf.len() >= 12 => {
            let b1 = buf[1];
            let b2 = buf[2];
            let mut buttons = hat_to_dpad(buf[3]);
            // Simple report uses positional bit order: B=0x01, A=0x02, Y=0x04, X=0x08
            if b1 & 0x01 != 0 {
                buttons |= BIT_A;
            }
            if b1 & 0x02 != 0 {
                buttons |= BIT_B;
            }
            if b1 & 0x04 != 0 {
                buttons |= BIT_X;
            }
            if b1 & 0x08 != 0 {
                buttons |= BIT_Y;
            }
            if b1 & 0x10 != 0 {
                buttons |= BIT_LB;
            }
            if b1 & 0x20 != 0 {
                buttons |= BIT_RB;
            }
            let left_trigger = if b1 & 0x40 != 0 { 255 } else { 0 };
            let right_trigger = if b1 & 0x80 != 0 { 255 } else { 0 };
            if b2 & 0x01 != 0 {
                buttons |= BIT_BACK;
            }
            if b2 & 0x02 != 0 {
                buttons |= BIT_START;
            }
            if b2 & 0x04 != 0 {
                buttons |= BIT_LS;
            }
            if b2 & 0x08 != 0 {
                buttons |= BIT_RS;
            }
            if b2 & 0x10 != 0 {
                buttons |= BIT_GUIDE;
            }

            let lx = u16_axis_to_i16(u16::from_le_bytes([buf[4], buf[5]]), false);
            let ly = u16_axis_to_i16(u16::from_le_bytes([buf[6], buf[7]]), true);
            let rx = u16_axis_to_i16(u16::from_le_bytes([buf[8], buf[9]]), false);
            let ry = u16_axis_to_i16(u16::from_le_bytes([buf[10], buf[11]]), true);

            Some(GamepadFrame {
                buttons,
                left_trigger,
                right_trigger,
                lx,
                ly,
                rx,
                ry,
            })
        }
        _ => None,
    }
}

// ── Valve Steam Controller 2 ("Triton" / "Ibex") ─────────────────────────────

const TRITON_ID_STATE: u8 = 0x42;
const TRITON_ID_STATE_BLE: u8 = 0x45;
const TRITON_ID_WIRELESS_STATUS_X: u8 = 0x46;
const TRITON_ID_STATE_TIMESTAMP: u8 = 0x47;
const TRITON_ID_WIRELESS_STATUS: u8 = 0x79;

const TRITON_WIRELESS_DISCONNECT: u8 = 1;
const TRITON_WIRELESS_CONNECT: u8 = 2;

const TRITON_BTN_A: u32 = 0x0000_0001;
const TRITON_BTN_B: u32 = 0x0000_0002;
const TRITON_BTN_X: u32 = 0x0000_0004;
const TRITON_BTN_Y: u32 = 0x0000_0008;
const TRITON_BTN_R3: u32 = 0x0000_0020;
const TRITON_BTN_VIEW: u32 = 0x0000_0040; // SDL maps VIEW -> START
const TRITON_BTN_R: u32 = 0x0000_0200;
const TRITON_BTN_DPAD_DOWN: u32 = 0x0000_0400;
const TRITON_BTN_DPAD_RIGHT: u32 = 0x0000_0800;
const TRITON_BTN_DPAD_LEFT: u32 = 0x0000_1000;
const TRITON_BTN_DPAD_UP: u32 = 0x0000_2000;
const TRITON_BTN_MENU: u32 = 0x0000_4000; // SDL maps MENU -> BACK
const TRITON_BTN_L3: u32 = 0x0000_8000;
const TRITON_BTN_STEAM: u32 = 0x0001_0000;
const TRITON_BTN_L: u32 = 0x0008_0000;

/// Result of parsing a Steam Controller Triton HID packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TritonEvent {
    State(GamepadFrame),
    Connected,
    Disconnected,
    Ignore,
}

/// Populate a volatile RAM-only feature report (`ID_SET_SETTINGS_VALUES = 0x87`,
/// `SETTING_LIZARD_MODE = 9`, `LIZARD_MODE_OFF = 0`) that tells the Steam
/// Controller Triton to stream gamepad reports instead of desktop lizard mode.
/// The controller's own hardware watchdog restores lizard mode automatically
/// after ~3 s of silence when Decibell stops polling.
pub fn fill_triton_lizard_off_feature(buf: &mut [u8]) {
    buf.fill(0);
    if buf.len() >= 6 {
        buf[0] = 0x01; // HID Feature Report ID
        buf[1] = 0x87; // ID_SET_SETTINGS_VALUES
        buf[2] = 3; // 1 * sizeof(ControllerSetting) = 1 + 2 bytes
        buf[3] = 9; // SETTING_LIZARD_MODE
        buf[4] = 0; // LIZARD_MODE_OFF (u16 LE low)
        buf[5] = 0; // LIZARD_MODE_OFF (u16 LE high)
    }
}

/// Parse a Valve Steam Controller (2026 Triton) HID input packet (`0x42`,
/// `0x45`, `0x47`, or wireless dongle status `0x46`/`0x79`).
pub fn parse_steam_triton_report(buf: &[u8]) -> TritonEvent {
    let Some(&report_id) = buf.first() else {
        return TritonEvent::Ignore;
    };
    match report_id {
        TRITON_ID_STATE | TRITON_ID_STATE_BLE | TRITON_ID_STATE_TIMESTAMP if buf.len() >= 18 => {
            // Layout (after report_id at buf[0]):
            //   [1]      seq_num (u8)
            //   [2..6]   buttons (u32 LE)
            //   [6..8]   sTriggerLeft (i16 LE, 0..=32767)
            //   [8..10]  sTriggerRight (i16 LE, 0..=32767)
            //   [10..12] sLeftStickX (i16 LE)
            //   [12..14] sLeftStickY (i16 LE, up = positive)
            //   [14..16] sRightStickX (i16 LE)
            //   [16..18] sRightStickY (i16 LE, up = positive)
            let raw_btn = u32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]);
            let mut buttons = 0u16;
            if raw_btn & TRITON_BTN_A != 0 {
                buttons |= BIT_A;
            }
            if raw_btn & TRITON_BTN_B != 0 {
                buttons |= BIT_B;
            }
            if raw_btn & TRITON_BTN_X != 0 {
                buttons |= BIT_X;
            }
            if raw_btn & TRITON_BTN_Y != 0 {
                buttons |= BIT_Y;
            }
            if raw_btn & TRITON_BTN_L != 0 {
                buttons |= BIT_LB;
            }
            if raw_btn & TRITON_BTN_R != 0 {
                buttons |= BIT_RB;
            }
            if raw_btn & TRITON_BTN_MENU != 0 {
                buttons |= BIT_BACK;
            }
            if raw_btn & TRITON_BTN_VIEW != 0 {
                buttons |= BIT_START;
            }
            if raw_btn & TRITON_BTN_STEAM != 0 {
                buttons |= BIT_GUIDE;
            }
            if raw_btn & TRITON_BTN_L3 != 0 {
                buttons |= BIT_LS;
            }
            if raw_btn & TRITON_BTN_R3 != 0 {
                buttons |= BIT_RS;
            }
            if raw_btn & TRITON_BTN_DPAD_UP != 0 {
                buttons |= BIT_DPAD_UP;
            }
            if raw_btn & TRITON_BTN_DPAD_DOWN != 0 {
                buttons |= BIT_DPAD_DOWN;
            }
            if raw_btn & TRITON_BTN_DPAD_LEFT != 0 {
                buttons |= BIT_DPAD_LEFT;
            }
            if raw_btn & TRITON_BTN_DPAD_RIGHT != 0 {
                buttons |= BIT_DPAD_RIGHT;
            }

            let lt_raw = i16::from_le_bytes([buf[6], buf[7]]).clamp(0, 32767) as u32;
            let rt_raw = i16::from_le_bytes([buf[8], buf[9]]).clamp(0, 32767) as u32;
            let lx = i16::from_le_bytes([buf[10], buf[11]]);
            let ly = i16::from_le_bytes([buf[12], buf[13]]);
            let rx = i16::from_le_bytes([buf[14], buf[15]]);
            let ry = i16::from_le_bytes([buf[16], buf[17]]);

            TritonEvent::State(GamepadFrame {
                buttons,
                left_trigger: (lt_raw >> 7).min(255) as u8,
                right_trigger: (rt_raw >> 7).min(255) as u8,
                lx,
                ly,
                rx,
                ry,
            })
        }
        TRITON_ID_WIRELESS_STATUS | TRITON_ID_WIRELESS_STATUS_X if buf.len() >= 2 => {
            match buf[1] {
                TRITON_WIRELESS_DISCONNECT => TritonEvent::Disconnected,
                TRITON_WIRELESS_CONNECT => TritonEvent::Connected,
                _ => TritonEvent::Ignore,
            }
        }
        _ => TritonEvent::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_major_controllers() {
        assert_eq!(classify_vid_pid(VID_SONY, PID_DS4_V1), Some(HidControllerKind::DualShock4));
        assert_eq!(classify_vid_pid(VID_SONY, PID_DS4_V2), Some(HidControllerKind::DualShock4));
        assert_eq!(classify_vid_pid(VID_SONY, PID_DUALSENSE), Some(HidControllerKind::DualSense));
        assert_eq!(
            classify_vid_pid(VID_SONY, PID_DUALSENSE_EDGE),
            Some(HidControllerKind::DualSense)
        );
        assert_eq!(
            classify_vid_pid(VID_NINTENDO, PID_SWITCH_PRO),
            Some(HidControllerKind::SwitchPro)
        );
        assert_eq!(
            classify_vid_pid(VID_VALVE, PID_STEAM_TRITON_USB),
            Some(HidControllerKind::SteamTriton { is_dongle: false })
        );
        assert_eq!(
            classify_vid_pid(VID_VALVE, PID_STEAM_TRITON_BLE),
            Some(HidControllerKind::SteamTriton { is_dongle: false })
        );
        assert_eq!(
            classify_vid_pid(VID_VALVE, PID_STEAM_PROTEUS_DONGLE),
            Some(HidControllerKind::SteamTriton { is_dongle: true })
        );
        assert_eq!(classify_vid_pid(0x1234, 0x5678), None);
    }

    #[test]
    fn parses_ds4_usb_and_bt_extended() {
        // USB 0x01: LX=0 (left), LY=0 (up -> +32767), RX=255 (right), RY=255 (down -> -32767),
        // D-pad NE (1) + Cross (0x20) + L1 (0x01) + Options (0x20) + PS (0x01), L2=200, R2=50.
        let mut usb = [0u8; 64];
        usb[0] = 0x01;
        usb[1] = 0x00;
        usb[2] = 0x00;
        usb[3] = 0xFF;
        usb[4] = 0xFF;
        usb[5] = 0x01 | 0x20;
        usb[6] = 0x01 | 0x20;
        usb[7] = 0x01;
        usb[8] = 200;
        usb[9] = 50;
        let f = parse_ds4_report(&usb).unwrap();
        assert_eq!(
            f.buttons,
            BIT_DPAD_UP | BIT_DPAD_RIGHT | BIT_A | BIT_LB | BIT_START | BIT_GUIDE
        );
        assert_eq!(f.left_trigger, 200);
        assert_eq!(f.right_trigger, 50);
        assert_eq!(f.lx, -32768);
        assert_eq!(f.ly, 32767);
        assert_eq!(f.rx, 32767);
        assert_eq!(f.ry, -32767);

        // BT extended 0x11: payload shifted by +2 (starts at byte 3).
        let mut bt = [0u8; 78];
        bt[0] = 0x11;
        bt[1] = 0xC0;
        bt[2] = 0x00;
        bt[3..12].copy_from_slice(&usb[1..10]);
        assert_eq!(parse_ds4_report(&bt).unwrap(), f);
    }

    #[test]
    fn parses_dualsense_usb_bt_simple_and_bt_extended() {
        // USB 0x01 (64 bytes): center sticks (0x80), L2=255, R2=128, Square+Triangle+R1+L3.
        let mut usb = [0u8; 64];
        usb[0] = 0x01;
        usb[1..5].fill(0x80);
        usb[5] = 255;
        usb[6] = 128;
        usb[8] = 0x08 | 0x10 | 0x80; // hat neutral (8) + Square + Triangle
        usb[9] = 0x02 | 0x40; // R1 + L3
        usb[10] = 0x00;
        let f = parse_dualsense_report(&usb).unwrap();
        assert_eq!(f.buttons, BIT_X | BIT_Y | BIT_RB | BIT_LS);
        assert_eq!(f.left_trigger, 255);
        assert_eq!(f.right_trigger, 128);
        assert_eq!((f.lx, f.ly, f.rx, f.ry), (0, 0, 0, 0));

        // BT extended 0x31 (78 bytes): same payload starting at byte 2.
        let mut bt_ext = [0u8; 78];
        bt_ext[0] = 0x31;
        bt_ext[1] = 0x02;
        bt_ext[2..12].copy_from_slice(&usb[1..11]);
        assert_eq!(parse_dualsense_report(&bt_ext).unwrap(), f);

        // BT simple 0x01 (10 bytes): buttons at [5..8], triggers at [8..10].
        let bt_simple = [0x01, 0x80, 0x80, 0x80, 0x80, 0x08 | 0x10 | 0x80, 0x02 | 0x40, 0x00, 255, 128];
        assert_eq!(parse_dualsense_report(&bt_simple).unwrap(), f);
    }

    #[test]
    fn parses_switch_pro_standard_and_simple() {
        // Standard 0x30: B (South -> BIT_A) + ZR (RT=255) + Plus (Start) + D-pad Left + ZL (LT=255),
        // Left stick center (2048, 2048), Right stick full right/up (3500, 3500).
        let mut rep = [0u8; 49];
        rep[0] = 0x30;
        rep[3] = 0x04 | 0x80; // B + ZR
        rep[4] = 0x02; // Plus
        rep[5] = 0x08 | 0x80; // D-pad Left + ZL
        // Left stick: x=2048 (0x800), y=2048 (0x800)
        rep[6] = 0x00;
        rep[7] = 0x08;
        rep[8] = 0x80;
        // Right stick: x=3500 (0xDAC), y=3500 (0xDAC)
        rep[9] = 0xAC;
        rep[10] = 0xCD;
        rep[11] = 0xDA;

        let f = parse_switch_pro_report(&rep).unwrap();
        assert_eq!(f.buttons, BIT_A | BIT_START | BIT_DPAD_LEFT);
        assert_eq!(f.left_trigger, 255);
        assert_eq!(f.right_trigger, 255);
        assert_eq!((f.lx, f.ly), (0, 0));
        assert_eq!((f.rx, f.ry), (32767, 32767));

        // Simple 0x3F report
        let mut simple = [0u8; 12];
        simple[0] = 0x3F;
        simple[1] = 0x01 | 0x20 | 0x40; // B (A) + R (RB) + ZL (LT)
        simple[2] = 0x01 | 0x04; // Minus (Back) + L3
        simple[3] = 4; // D-pad Down
        simple[4..6].copy_from_slice(&32768u16.to_le_bytes());
        simple[6..8].copy_from_slice(&0u16.to_le_bytes()); // Up -> +32767
        simple[8..10].copy_from_slice(&65535u16.to_le_bytes()); // Right -> +32767
        simple[10..12].copy_from_slice(&32768u16.to_le_bytes());
        let sf = parse_switch_pro_report(&simple).unwrap();
        assert_eq!(sf.buttons, BIT_A | BIT_RB | BIT_BACK | BIT_LS | BIT_DPAD_DOWN);
        assert_eq!(sf.left_trigger, 255);
        assert_eq!(sf.right_trigger, 0);
        assert_eq!((sf.lx, sf.ly, sf.rx, sf.ry), (0, 32767, 32767, 0));
    }

    #[test]
    fn parses_steam_triton_reports_and_wireless_events() {
        let mut rep = [0u8; 64];
        rep[0] = 0x42; // USB / Proteus state
        rep[1] = 7; // seq
        let btns = TRITON_BTN_A | TRITON_BTN_R | TRITON_BTN_VIEW | TRITON_BTN_DPAD_UP | TRITON_BTN_L3;
        rep[2..6].copy_from_slice(&btns.to_le_bytes());
        rep[6..8].copy_from_slice(&32767i16.to_le_bytes()); // LT full -> 255
        rep[8..10].copy_from_slice(&16384i16.to_le_bytes()); // RT half -> 128
        rep[10..12].copy_from_slice(&(-12345i16).to_le_bytes());
        rep[12..14].copy_from_slice(&23456i16.to_le_bytes());
        rep[14..16].copy_from_slice(&1000i16.to_le_bytes());
        rep[16..18].copy_from_slice(&(-2000i16).to_le_bytes());

        let expected = GamepadFrame {
            buttons: BIT_A | BIT_RB | BIT_START | BIT_DPAD_UP | BIT_LS,
            left_trigger: 255,
            right_trigger: 128,
            lx: -12345,
            ly: 23456,
            rx: 1000,
            ry: -2000,
        };
        assert_eq!(parse_steam_triton_report(&rep), TritonEvent::State(expected));

        // BLE (0x45) and Timestamped (0x47) share the exact same first 18 bytes.
        rep[0] = 0x45;
        assert_eq!(parse_steam_triton_report(&rep), TritonEvent::State(expected));
        rep[0] = 0x47;
        assert_eq!(parse_steam_triton_report(&rep), TritonEvent::State(expected));

        // Wireless dongle connect / disconnect
        assert_eq!(parse_steam_triton_report(&[0x46, 1]), TritonEvent::Disconnected);
        assert_eq!(parse_steam_triton_report(&[0x79, 2]), TritonEvent::Connected);

        // Volatile lizard-mode disable feature packet
        let mut feat = [0xFFu8; 64];
        fill_triton_lizard_off_feature(&mut feat);
        assert_eq!(&feat[..6], &[0x01, 0x87, 3, 9, 0, 0]);
        assert!(feat[6..].iter().all(|&b| b == 0));
    }
}
