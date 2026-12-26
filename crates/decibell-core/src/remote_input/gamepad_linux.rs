//! Linux gamepad support for remote game takeover (Phase 2):
//! - Host (Wayland-only): virtual Xbox 360 gamepads via `/dev/uinput` (up to 4 slots),
//!   implemented directly over `libc::ioctl` (zero external crates).
//! - Viewer (Wayland + X11): reads local gamepads directly from `/dev/input/event*`
//!   using `libc` (`EVIOCGBIT` / `EVIOCGABS` + non-blocking reads).

#![cfg(target_os = "linux")]

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

use super::gamepad_hid::{
    classify_vid_pid, fill_triton_lizard_off_feature, parse_steam_triton_report,
    HidControllerKind, TritonEvent, BIT_A, BIT_B, BIT_BACK, BIT_DPAD_DOWN, BIT_DPAD_LEFT,
    BIT_DPAD_RIGHT, BIT_DPAD_UP, BIT_GUIDE, BIT_LB, BIT_LS, BIT_RB, BIT_RS, BIT_START, BIT_X,
    BIT_Y, VID_NINTENDO, VID_SONY,
};
use super::protocol::GamepadFrame;
use super::GamepadBackendStatus;

// ── Linux input / uinput constants (linux/input-event-codes.h, linux/uinput.h) ──

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0x00;

const BTN_SOUTH: u16 = 0x130; // A
const BTN_EAST: u16 = 0x131; // B
const BTN_NORTH: u16 = 0x133; // Y (North) / xpad X
const BTN_WEST: u16 = 0x134; // X (West) / xpad Y
const BTN_TL: u16 = 0x136; // LB
const BTN_TR: u16 = 0x137; // RB
const BTN_TL2: u16 = 0x138; // Digital LT (e.g. Switch Pro ZL)
const BTN_TR2: u16 = 0x139; // Digital RT (e.g. Switch Pro ZR)
const BTN_SELECT: u16 = 0x13a; // Back
const BTN_START: u16 = 0x13b; // Start
const BTN_MODE: u16 = 0x13c; // Guide
const BTN_THUMBL: u16 = 0x13d; // LS
const BTN_THUMBR: u16 = 0x13e; // RS
const BTN_DPAD_UP: u16 = 0x220;
const BTN_DPAD_DOWN: u16 = 0x221;
const BTN_DPAD_LEFT: u16 = 0x222;
const BTN_DPAD_RIGHT: u16 = 0x223;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02; // LT
const ABS_RX: u16 = 0x03;
const ABS_RY: u16 = 0x04;
const ABS_RZ: u16 = 0x05; // RT
const ABS_HAT0X: u16 = 0x10;
const ABS_HAT0Y: u16 = 0x11;

const BUS_USB: u16 = 0x03;

// ioctl request numbers on Linux x86_64 / aarch64 (asm-generic/ioctl.h)
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503; // _IOW('U', 3, struct uinput_setup) = 92 bytes
const UI_ABS_SETUP: libc::c_ulong = 0x401c_5504; // _IOW('U', 4, struct uinput_abs_setup) = 28 bytes

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
struct UinputAbsSetup {
    code: u16,
    _pad: u16,
    absinfo: InputAbsInfo,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    r#type: u16,
    code: u16,
    value: i32,
}

/// Probe whether this Linux session can create virtual `/dev/uinput` gamepads.
pub fn probe_backend() -> GamepadBackendStatus {
    if !super::inject_linux::is_wayland_session() {
        return GamepadBackendStatus::Missing {
            detail: "Hosting remote control on Linux requires a Wayland session.".to_string(),
        };
    }
    match OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/uinput")
    {
        Ok(_) => GamepadBackendStatus::Available,
        Err(e) => GamepadBackendStatus::Missing {
            detail: format!(
                "Cannot open /dev/uinput ({e}). Grant write access via udev or: sudo usermod -aG input $USER"
            ),
        },
    }
}

struct UinputSlot {
    file: File,
    prev: GamepadFrame,
}

impl UinputSlot {
    fn create(slot: u8) -> Result<Self, String> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uinput")
            .map_err(|e| format!("Failed to open /dev/uinput: {e}"))?;
        let fd = file.as_raw_fd();

        unsafe {
            let ioctl_check = |req: libc::c_ulong, arg: libc::c_int| -> Result<(), String> {
                if libc::ioctl(fd, req, arg) < 0 {
                    Err(format!(
                        "uinput ioctl {req:#x} failed: {}",
                        std::io::Error::last_os_error()
                    ))
                } else {
                    Ok(())
                }
            };
            ioctl_check(UI_SET_EVBIT, EV_KEY as i32)?;
            ioctl_check(UI_SET_EVBIT, EV_ABS as i32)?;
            ioctl_check(UI_SET_EVBIT, EV_SYN as i32)?;

            for btn in [
                BTN_SOUTH, BTN_EAST, BTN_NORTH, BTN_WEST, BTN_TL, BTN_TR, BTN_SELECT, BTN_START,
                BTN_MODE, BTN_THUMBL, BTN_THUMBR,
            ] {
                ioctl_check(UI_SET_KEYBIT, btn as i32)?;
            }

            let abs_specs = [
                (ABS_X, -32768, 32767, 16, 128),
                (ABS_Y, -32768, 32767, 16, 128),
                (ABS_RX, -32768, 32767, 16, 128),
                (ABS_RY, -32768, 32767, 16, 128),
                (ABS_Z, 0, 255, 0, 0),
                (ABS_RZ, 0, 255, 0, 0),
                (ABS_HAT0X, -1, 1, 0, 0),
                (ABS_HAT0Y, -1, 1, 0, 0),
            ];
            for (code, minimum, maximum, fuzz, flat) in abs_specs {
                ioctl_check(UI_SET_ABSBIT, code as i32)?;
                let setup = UinputAbsSetup {
                    code,
                    _pad: 0,
                    absinfo: InputAbsInfo {
                        value: 0,
                        minimum,
                        maximum,
                        fuzz,
                        flat,
                        resolution: 0,
                    },
                };
                if libc::ioctl(fd, UI_ABS_SETUP, &setup) < 0 {
                    return Err(format!(
                        "UI_ABS_SETUP failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }

            let mut name = [0u8; 80];
            let label = format!("Decibell Virtual Gamepad P{slot}");
            let bytes = label.as_bytes();
            let n = bytes.len().min(name.len() - 1);
            name[..n].copy_from_slice(&bytes[..n]);
            let dev_setup = UinputSetup {
                id: InputId {
                    bustype: BUS_USB,
                    vendor: 0x045e,
                    product: 0x028e,
                    version: 0x0110,
                },
                name,
                ff_effects_max: 0,
            };
            if libc::ioctl(fd, UI_DEV_SETUP, &dev_setup) < 0 {
                return Err(format!(
                    "UI_DEV_SETUP failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            if libc::ioctl(fd, UI_DEV_CREATE) < 0 {
                return Err(format!(
                    "UI_DEV_CREATE failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }

        Ok(Self {
            file,
            prev: GamepadFrame::default(),
        })
    }

    fn submit(&mut self, frame: &GamepadFrame) {
        let mut events: [InputEvent; 24] = [InputEvent::default(); 24];
        let mut count = 0usize;
        let mut push = |ty: u16, code: u16, value: i32| {
            if count < events.len() {
                events[count] = InputEvent {
                    tv_sec: 0,
                    tv_usec: 0,
                    r#type: ty,
                    code,
                    value,
                };
                count += 1;
            }
        };

        let btn_map = [
            (BIT_A, BTN_SOUTH),
            (BIT_B, BTN_EAST),
            (BIT_X, BTN_WEST),
            (BIT_Y, BTN_NORTH),
            (BIT_LB, BTN_TL),
            (BIT_RB, BTN_TR),
            (BIT_BACK, BTN_SELECT),
            (BIT_START, BTN_START),
            (BIT_GUIDE, BTN_MODE),
            (BIT_LS, BTN_THUMBL),
            (BIT_RS, BTN_THUMBR),
        ];
        let changed = self.prev.buttons ^ frame.buttons;
        for (bit, code) in btn_map {
            if changed & bit != 0 {
                push(EV_KEY, code, if frame.buttons & bit != 0 { 1 } else { 0 });
            }
        }

        let hat_x = |b: u16| -> i32 {
            (if b & BIT_DPAD_RIGHT != 0 { 1 } else { 0 })
                - (if b & BIT_DPAD_LEFT != 0 { 1 } else { 0 })
        };
        let hat_y = |b: u16| -> i32 {
            (if b & BIT_DPAD_DOWN != 0 { 1 } else { 0 })
                - (if b & BIT_DPAD_UP != 0 { 1 } else { 0 })
        };
        if hat_x(self.prev.buttons) != hat_x(frame.buttons) {
            push(EV_ABS, ABS_HAT0X, hat_x(frame.buttons));
        }
        if hat_y(self.prev.buttons) != hat_y(frame.buttons) {
            push(EV_ABS, ABS_HAT0Y, hat_y(frame.buttons));
        }
        if self.prev.left_trigger != frame.left_trigger {
            push(EV_ABS, ABS_Z, frame.left_trigger as i32);
        }
        if self.prev.right_trigger != frame.right_trigger {
            push(EV_ABS, ABS_RZ, frame.right_trigger as i32);
        }
        if self.prev.lx != frame.lx {
            push(EV_ABS, ABS_X, frame.lx as i32);
        }
        // XInput up is positive; Linux evdev up is negative.
        let invert = |v: i16| -> i32 { -(v as i32).clamp(-32767, 32767) };
        if self.prev.ly != frame.ly {
            push(EV_ABS, ABS_Y, invert(frame.ly));
        }
        if self.prev.rx != frame.rx {
            push(EV_ABS, ABS_RX, frame.rx as i32);
        }
        if self.prev.ry != frame.ry {
            push(EV_ABS, ABS_RY, invert(frame.ry));
        }

        drop(push);

        if count > 0 {
            if count < events.len() {
                events[count] = InputEvent {
                    tv_sec: 0,
                    tv_usec: 0,
                    r#type: EV_SYN,
                    code: SYN_REPORT,
                    value: 0,
                };
                count += 1;
            }
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    events.as_ptr() as *const u8,
                    count * std::mem::size_of::<InputEvent>(),
                )
            };
            let _ = unsafe {
                libc::write(
                    self.file.as_raw_fd(),
                    bytes.as_ptr() as *const libc::c_void,
                    bytes.len(),
                )
            };
            self.prev = *frame;
        }
    }
}

impl Drop for UinputSlot {
    fn drop(&mut self) {
        self.submit(&GamepadFrame::default());
        unsafe {
            let _ = libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY);
        }
    }
}

/// Manages up to 4 virtual Linux `/dev/uinput` gamepads (slots `1..=4`).
pub struct VirtualGamepads {
    slots: [Option<UinputSlot>; 5],
}

impl VirtualGamepads {
    pub fn open() -> Result<Self, String> {
        match probe_backend() {
            GamepadBackendStatus::Available => Ok(Self {
                slots: [None, None, None, None, None],
            }),
            GamepadBackendStatus::Missing { detail } => Err(detail),
        }
    }

    pub fn ensure_slot(&mut self, slot: u8) -> Result<(), String> {
        if !(1..=4).contains(&slot) {
            return Err(format!("Invalid gamepad slot {slot}"));
        }
        if self.slots[slot as usize].is_none() {
            self.slots[slot as usize] = Some(UinputSlot::create(slot)?);
        }
        Ok(())
    }

    pub fn submit(&mut self, slot: u8, frame: &GamepadFrame) {
        if !(1..=4).contains(&slot) {
            return;
        }
        if self.slots[slot as usize].is_none() && self.ensure_slot(slot).is_err() {
            return;
        }
        if let Some(dev) = &mut self.slots[slot as usize] {
            dev.submit(frame);
        }
    }

    pub fn neutralize(&mut self, slot: u8) {
        if (1..=4).contains(&slot) {
            if let Some(dev) = &mut self.slots[slot as usize] {
                dev.submit(&GamepadFrame::default());
            }
        }
    }

    pub fn unplug_slot(&mut self, slot: u8) {
        if (1..=4).contains(&slot) {
            self.slots[slot as usize] = None;
        }
    }
}

// ── Viewer-side `/dev/input/event*` + `/dev/hidraw*` gamepad reader (Wayland + X11) ──

const fn ior(ty: u32, nr: u32, size: u32) -> libc::c_ulong {
    ((2u32 << 30) | (size << 16) | (ty << 8) | nr) as libc::c_ulong
}

const fn iowr(ty: u32, nr: u32, size: u32) -> libc::c_ulong {
    ((3u32 << 30) | (size << 16) | (ty << 8) | nr) as libc::c_ulong
}

fn eviocgid() -> libc::c_ulong {
    ior(b'E' as u32, 0x02, std::mem::size_of::<InputId>() as u32)
}

fn eviocgbit(ev: u32, len: u32) -> libc::c_ulong {
    ior(b'E' as u32, 0x20 + ev, len)
}

fn eviocgabs(abs: u32) -> libc::c_ulong {
    ior(b'E' as u32, 0x40 + abs, std::mem::size_of::<InputAbsInfo>() as u32)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct HidrawDevInfo {
    bustype: u32,
    vendor: i16,
    product: i16,
}

const HIDIOCGRDESCSIZE: libc::c_ulong = ior(b'H' as u32, 0x01, std::mem::size_of::<libc::c_int>() as u32);
const HIDIOCGRDESC: libc::c_ulong =
    ior(b'H' as u32, 0x02, std::mem::size_of::<HidrawReportDescriptor>() as u32);
const HIDIOCGRAWINFO: libc::c_ulong =
    ior(b'H' as u32, 0x03, std::mem::size_of::<HidrawDevInfo>() as u32);
const HIDIOCSFEATURE_64: libc::c_ulong = iowr(b'H' as u32, 0x06, 64);
const TRITON_MAINTAIN_INTERVAL: Duration = Duration::from_secs(3);

#[repr(C)]
struct HidrawReportDescriptor {
    size: u32,
    value: [u8; 4096],
}

fn hidraw_usb_interface_number(hidraw_name: &str) -> Option<u8> {
    let sys_path = format!("/sys/class/hidraw/{hidraw_name}/device/../bInterfaceNumber");
    let raw = std::fs::read_to_string(sys_path).ok()?;
    u8::from_str_radix(raw.trim(), 16).ok()
}

fn hidraw_is_kb_or_mouse(fd: libc::c_int) -> bool {
    let mut rsize: libc::c_int = 0;
    if unsafe { libc::ioctl(fd, HIDIOCGRDESCSIZE, &mut rsize as *mut libc::c_int) } < 0 || rsize < 4
    {
        return false;
    }
    let mut desc = HidrawReportDescriptor {
        size: (rsize as u32).min(4096),
        value: [0u8; 4096],
    };
    if unsafe { libc::ioctl(fd, HIDIOCGRDESC, &mut desc as *mut HidrawReportDescriptor) } < 0 {
        return false;
    }
    // Generic Desktop (0x05, 0x01) + Mouse (0x09, 0x02) or Keyboard (0x09, 0x06)
    desc.value[0] == 0x05 && desc.value[1] == 0x01 && matches!(desc.value[3], 0x02 | 0x06)
}

struct EvdevPad {
    file: File,
    abs: [InputAbsInfo; 64],
    has_analog_triggers: bool,
    /// Linux `xpad` maps `0x133` (`BTN_X`/`BTN_NORTH`) to X and `0x134`
    /// (`BTN_Y`/`BTN_WEST`) to Y, whereas `hid-playstation` / `hid-nintendo`
    /// use positional `BTN_NORTH` (Y) and `BTN_WEST` (X).
    xpad_xy_order: bool,
    frame: GamepadFrame,
}

impl EvdevPad {
    fn try_open(path: &std::path::Path) -> Option<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let fd = file.as_raw_fd();
        let mut key_bits = [0u8; 96]; // covers up to key 767 (BTN_SOUTH = 304, BTN_DPAD_* = 544..547)
        let rc = unsafe { libc::ioctl(fd, eviocgbit(EV_KEY as u32, key_bits.len() as u32), key_bits.as_mut_ptr()) };
        if rc < 0 {
            return None;
        }
        let has_btn = |code: u16| -> bool {
            let idx = (code / 8) as usize;
            idx < key_bits.len() && (key_bits[idx] & (1 << (code % 8))) != 0
        };
        if !has_btn(BTN_SOUTH) {
            return None;
        }

        let mut id = InputId {
            bustype: 0,
            vendor: 0,
            product: 0,
            version: 0,
        };
        let _ = unsafe { libc::ioctl(fd, eviocgid(), &mut id as *mut InputId) };
        let xpad_xy_order = id.vendor != VID_SONY && id.vendor != VID_NINTENDO;

        let mut abs = [InputAbsInfo::default(); 64];
        for (i, info) in abs.iter_mut().enumerate() {
            let _ = unsafe { libc::ioctl(fd, eviocgabs(i as u32), info as *mut InputAbsInfo) };
        }
        let has_analog_triggers =
            abs[ABS_Z as usize].maximum > abs[ABS_Z as usize].minimum
                || abs[ABS_RZ as usize].maximum > abs[ABS_RZ as usize].minimum;
        Some(Self {
            file,
            abs,
            has_analog_triggers,
            xpad_xy_order,
            frame: GamepadFrame::default(),
        })
    }

    fn norm_i16(&self, code: u16, val: i32, invert: bool) -> i16 {
        let info = self.abs[code as usize];
        let span = (info.maximum - info.minimum) as f64;
        if span <= 0.0 {
            return 0;
        }
        let norm = ((val - info.minimum) as f64 / span) * 2.0 - 1.0;
        let signed = if invert { -norm } else { norm };
        (signed.clamp(-1.0, 1.0) * 32767.0).round() as i16
    }

    fn norm_u8(&self, code: u16, val: i32) -> u8 {
        let info = self.abs[code as usize];
        let span = (info.maximum - info.minimum) as f64;
        if span <= 0.0 {
            return 0;
        }
        let norm = ((val - info.minimum) as f64 / span).clamp(0.0, 1.0);
        (norm * 255.0).round() as u8
    }

    /// Drain pending non-blocking events. Returns `Err(())` if device disconnected.
    fn drain(&mut self) -> Result<bool, ()> {
        let mut changed = false;
        let ev_size = std::mem::size_of::<InputEvent>();
        let mut buf = [0u8; std::mem::size_of::<InputEvent>() * 16];
        loop {
            match self.file.read(&mut buf) {
                Ok(0) => return Err(()),
                Ok(n) => {
                    for chunk in buf[..n].chunks_exact(ev_size) {
                        let ev: InputEvent =
                            unsafe { std::ptr::read_unaligned(chunk.as_ptr() as *const InputEvent) };
                        match ev.r#type {
                            EV_KEY => {
                                if !self.has_analog_triggers && ev.code == BTN_TL2 {
                                    self.frame.left_trigger = if ev.value != 0 { 255 } else { 0 };
                                    changed = true;
                                    continue;
                                }
                                if !self.has_analog_triggers && ev.code == BTN_TR2 {
                                    self.frame.right_trigger = if ev.value != 0 { 255 } else { 0 };
                                    changed = true;
                                    continue;
                                }
                                let bit = match ev.code {
                                    BTN_SOUTH => BIT_A,
                                    BTN_EAST => BIT_B,
                                    BTN_NORTH => {
                                        if self.xpad_xy_order {
                                            BIT_X
                                        } else {
                                            BIT_Y
                                        }
                                    }
                                    BTN_WEST => {
                                        if self.xpad_xy_order {
                                            BIT_Y
                                        } else {
                                            BIT_X
                                        }
                                    }
                                    BTN_TL => BIT_LB,
                                    BTN_TR => BIT_RB,
                                    BTN_SELECT => BIT_BACK,
                                    BTN_START => BIT_START,
                                    BTN_MODE => BIT_GUIDE,
                                    BTN_THUMBL => BIT_LS,
                                    BTN_THUMBR => BIT_RS,
                                    BTN_DPAD_UP => BIT_DPAD_UP,
                                    BTN_DPAD_DOWN => BIT_DPAD_DOWN,
                                    BTN_DPAD_LEFT => BIT_DPAD_LEFT,
                                    BTN_DPAD_RIGHT => BIT_DPAD_RIGHT,
                                    _ => 0,
                                };
                                if bit != 0 {
                                    if ev.value != 0 {
                                        self.frame.buttons |= bit;
                                    } else {
                                        self.frame.buttons &= !bit;
                                    }
                                    changed = true;
                                }
                            }
                            EV_ABS => {
                                match ev.code {
                                    ABS_X => self.frame.lx = self.norm_i16(ABS_X, ev.value, false),
                                    ABS_Y => self.frame.ly = self.norm_i16(ABS_Y, ev.value, true),
                                    ABS_RX => self.frame.rx = self.norm_i16(ABS_RX, ev.value, false),
                                    ABS_RY => self.frame.ry = self.norm_i16(ABS_RY, ev.value, true),
                                    ABS_Z => self.frame.left_trigger = self.norm_u8(ABS_Z, ev.value),
                                    ABS_RZ => self.frame.right_trigger = self.norm_u8(ABS_RZ, ev.value),
                                    ABS_HAT0X => {
                                        self.frame.buttons &= !(BIT_DPAD_LEFT | BIT_DPAD_RIGHT);
                                        if ev.value < 0 {
                                            self.frame.buttons |= BIT_DPAD_LEFT;
                                        } else if ev.value > 0 {
                                            self.frame.buttons |= BIT_DPAD_RIGHT;
                                        }
                                    }
                                    ABS_HAT0Y => {
                                        self.frame.buttons &= !(BIT_DPAD_UP | BIT_DPAD_DOWN);
                                        if ev.value < 0 {
                                            self.frame.buttons |= BIT_DPAD_UP;
                                        } else if ev.value > 0 {
                                            self.frame.buttons |= BIT_DPAD_DOWN;
                                        }
                                    }
                                    _ => continue,
                                }
                                changed = true;
                            }
                            _ => {}
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => return Err(()),
            }
        }
        Ok(changed)
    }
}

/// Direct `/dev/hidraw*` reader for Valve Steam Controller (2026 Triton) when
/// not already exposed as an `evdev` gamepad by the kernel.
struct HidrawTritonPad {
    name: String,
    file: File,
    connected: bool,
    frame: GamepadFrame,
    last_maintain: Option<Instant>,
}

impl HidrawTritonPad {
    fn try_open(path: &std::path::Path, name: String) -> Option<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .or_else(|_| {
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(path)
            })
            .ok()?;
        let mut info = HidrawDevInfo::default();
        if unsafe { libc::ioctl(file.as_raw_fd(), HIDIOCGRAWINFO, &mut info as *mut HidrawDevInfo) }
            < 0
        {
            return None;
        }
        let Some(HidControllerKind::SteamTriton { is_dongle }) =
            classify_vid_pid(info.vendor as u16, info.product as u16)
        else {
            return None;
        };
        if is_dongle {
            let iface = hidraw_usb_interface_number(&name)?;
            if !(2..=5).contains(&iface) {
                return None;
            }
        } else if hidraw_is_kb_or_mouse(file.as_raw_fd()) {
            return None;
        }
        let mut pad = Self {
            name,
            file,
            connected: !is_dongle,
            frame: GamepadFrame::default(),
            last_maintain: None,
        };
        if !is_dongle {
            pad.maintain();
        }
        Some(pad)
    }

    fn maintain(&mut self) {
        let mut feat = [0u8; 64];
        fill_triton_lizard_off_feature(&mut feat);
        let _ = unsafe { libc::ioctl(self.file.as_raw_fd(), HIDIOCSFEATURE_64, feat.as_mut_ptr()) };
        self.last_maintain = Some(Instant::now());
    }

    fn drain(&mut self) -> Result<bool, ()> {
        if self.connected {
            let due = self
                .last_maintain
                .is_none_or(|t| t.elapsed() >= TRITON_MAINTAIN_INTERVAL);
            if due {
                self.maintain();
            }
        }
        let mut changed = false;
        let mut buf = [0u8; 64];
        for _ in 0..16 {
            match self.file.read(&mut buf) {
                Ok(0) => return Err(()),
                Ok(n) => match parse_steam_triton_report(&buf[..n]) {
                    TritonEvent::State(f) => {
                        if f != self.frame {
                            self.frame = f;
                            changed = true;
                        }
                        self.connected = true;
                    }
                    TritonEvent::Connected => {
                        self.connected = true;
                        self.last_maintain = None;
                    }
                    TritonEvent::Disconnected => {
                        self.connected = false;
                        self.frame = GamepadFrame::default();
                        changed = true;
                    }
                    TritonEvent::Ignore => {}
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => return Err(()),
            }
        }
        Ok(changed)
    }
}

pub struct ViewerGamepadReader {
    evdev_pad: Option<EvdevPad>,
    hidraw_pads: Vec<HidrawTritonPad>,
    active_hidraw: Option<usize>,
    rescan_ticks: u32,
}

impl ViewerGamepadReader {
    pub fn new() -> Self {
        Self {
            evdev_pad: None,
            hidraw_pads: Vec::new(),
            active_hidraw: None,
            rescan_ticks: 0,
        }
    }

    fn scan(&mut self) {
        if self.evdev_pad.is_none() {
            if let Ok(entries) = std::fs::read_dir("/dev/input") {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("event"))
                    {
                        if let Some(pad) = EvdevPad::try_open(&path) {
                            self.evdev_pad = Some(pad);
                            break;
                        }
                    }
                }
            }
        }
        if let Ok(entries) = std::fs::read_dir("/dev") {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with("hidraw")
                        && !self.hidraw_pads.iter().any(|p| p.name == name)
                    {
                        if let Some(pad) = HidrawTritonPad::try_open(&path, name.to_string()) {
                            self.hidraw_pads.push(pad);
                        }
                    }
                }
            }
        }
    }

    pub fn poll(&mut self) -> Option<GamepadFrame> {
        if self.rescan_ticks == 0 {
            self.rescan_ticks = 125; // rescan ~once/sec for hot-plugged controllers
            self.scan();
        } else {
            self.rescan_ticks -= 1;
        }

        let mut evdev_changed = false;
        if let Some(pad) = &mut self.evdev_pad {
            match pad.drain() {
                Ok(changed) => evdev_changed = changed,
                Err(()) => {
                    self.evdev_pad = None;
                    self.rescan_ticks = 0;
                }
            }
        }

        let mut idx = 0usize;
        while idx < self.hidraw_pads.len() {
            match self.hidraw_pads[idx].drain() {
                Ok(changed) => {
                    if changed && self.hidraw_pads[idx].connected {
                        self.active_hidraw = Some(idx);
                    } else if !self.hidraw_pads[idx].connected && self.active_hidraw == Some(idx) {
                        self.active_hidraw = None;
                    }
                    idx += 1;
                }
                Err(()) => {
                    self.hidraw_pads.remove(idx);
                    self.rescan_ticks = 0;
                    match self.active_hidraw {
                        Some(a) if a == idx => self.active_hidraw = None,
                        Some(a) if a > idx => self.active_hidraw = Some(a - 1),
                        _ => {}
                    }
                }
            }
        }

        if evdev_changed {
            self.active_hidraw = None;
        }
        if let Some(i) = self.active_hidraw {
            if let Some(pad) = self.hidraw_pads.get(i).filter(|p| p.connected) {
                return Some(pad.frame);
            }
        }
        if let Some(pad) = &self.evdev_pad {
            return Some(pad.frame);
        }
        for (i, pad) in self.hidraw_pads.iter().enumerate() {
            if pad.connected {
                self.active_hidraw = Some(i);
                return Some(pad.frame);
            }
        }
        None
    }
}
