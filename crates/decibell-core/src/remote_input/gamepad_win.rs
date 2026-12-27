//! Windows gamepad support for remote game takeover (Phase 2):
//! - Host: optional ViGEmBus dynamic probe + up to 4 virtual Xbox 360 controllers
//!   via direct Win32 `SetupDi` + `DeviceIoControl` (zero extra crate dependencies).
//! - Viewer: Win32 XInput (`XInputGetState`) + non-blocking overlapped Win32 HID
//!   reader (DualSense, DualShock 4, Switch Pro, Steam Controller Triton, and
//!   generic HID gamepads), spawned only while the viewer holds a `CAP_GAMEPAD` grant.

#![cfg(target_os = "windows")]

use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetHidGuid, HidD_GetPreparsedData,
    HidD_SetFeature, HidP_GetCaps, HidP_GetUsageValue, HidP_GetUsages, HidP_GetValueCaps,
    HidP_Input, HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_VALUE_CAPS, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING,
    FILE_FLAG_OVERLAPPED, FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::UI::Input::XboxController::{XInputGetState, XINPUT_STATE};
use windows_core::{GUID, PCWSTR};

use super::gamepad_hid::{
    classify_vid_pid, fill_triton_lizard_off_feature, hat_to_dpad, parse_ds4_report,
    parse_dualsense_report, parse_steam_triton_report, parse_switch_pro_report, range_to_i16,
    range_to_u8, HidControllerKind, TritonEvent, BIT_A, BIT_B, BIT_BACK, BIT_GUIDE, BIT_LB,
    BIT_LS, BIT_RB, BIT_RS, BIT_START, BIT_X, BIT_Y, SWITCH_PRO_USB_HANDSHAKE,
};
use super::protocol::GamepadFrame;
use super::GamepadBackendStatus;

/// `{96E42B22-F5E9-42F8-B043-ED0F932F014F}` — ViGEmBus device interface GUID.
const GUID_DEVINTERFACE_BUSENUM_VIGEM: GUID =
    GUID::from_u128(0x96E42B22_F5E9_42F8_B043_ED0F932F014F);

const FILE_DEVICE_BUSENUM: u32 = 0x0000_002A;
const METHOD_BUFFERED: u32 = 0;
const FILE_WRITE_ACCESS: u32 = 2;

const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

// ViGEmBus `BusShared.h` (IOCTL_VIGEM_BASE = 0x801):
//   + 0x000 (0x801) = IOCTL_VIGEM_PLUGIN_TARGET
//   + 0x001 (0x802) = IOCTL_VIGEM_UNPLUG_TARGET
//   + 0x002 (0x803) = IOCTL_VIGEM_CHECK_VERSION
//   + 0x003 (0x804) = IOCTL_VIGEM_WAIT_DEVICE_READY
//   + 0x200 (0xA01) = IOCTL_XUSB_REQUEST_NOTIFICATION
//   + 0x201 (0xA02) = IOCTL_XUSB_SUBMIT_REPORT
const IOCTL_VIGEM_PLUGIN_TARGET: u32 =
    ctl_code(FILE_DEVICE_BUSENUM, 0x801, METHOD_BUFFERED, FILE_WRITE_ACCESS);
const IOCTL_VIGEM_UNPLUG_TARGET: u32 =
    ctl_code(FILE_DEVICE_BUSENUM, 0x802, METHOD_BUFFERED, FILE_WRITE_ACCESS);
const IOCTL_VIGEM_CHECK_VERSION: u32 =
    ctl_code(FILE_DEVICE_BUSENUM, 0x803, METHOD_BUFFERED, FILE_WRITE_ACCESS);
const IOCTL_VIGEM_WAIT_DEVICE_READY: u32 =
    ctl_code(FILE_DEVICE_BUSENUM, 0x804, METHOD_BUFFERED, FILE_WRITE_ACCESS);
const IOCTL_XUSB_SUBMIT_REPORT: u32 =
    ctl_code(FILE_DEVICE_BUSENUM, 0xA02, METHOD_BUFFERED, FILE_WRITE_ACCESS);

const VIGEM_COMMON_VERSION: u32 = 0x0001;
const VIGEM_TARGET_XBOX360_WIRED: u32 = 0;
const XBOX360_VID: u16 = 0x045E;
const XBOX360_PID: u16 = 0x028E;

#[repr(C)]
struct VigemCheckVersion {
    size: u32,
    version: u32,
}

#[repr(C)]
struct VigemPluginTarget {
    size: u32,
    serial_no: u32,
    target_type: u32,
    vendor_id: u16,
    product_id: u16,
}

#[repr(C)]
struct VigemUnplugTarget {
    size: u32,
    serial_no: u32,
}

#[repr(C)]
struct VigemWaitDeviceReady {
    size: u32,
    serial_no: u32,
}

#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
struct XusbReport {
    w_buttons: u16,
    b_left_trigger: u8,
    b_right_trigger: u8,
    s_thumb_lx: i16,
    s_thumb_ly: i16,
    s_thumb_rx: i16,
    s_thumb_ry: i16,
}

#[repr(C)]
struct XusbSubmitReport {
    size: u32,
    serial_no: u32,
    report: XusbReport,
}

fn find_vigem_device_path() -> Option<Vec<u16>> {
    unsafe {
        let info_set = SetupDiGetClassDevsW(
            Some(&GUID_DEVINTERFACE_BUSENUM_VIGEM),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
        .ok()?;
        if info_set.is_invalid() {
            return None;
        }

        let mut iface = SP_DEVICE_INTERFACE_DATA {
            cbSize: core::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        let found = SetupDiEnumDeviceInterfaces(
            info_set,
            None,
            &GUID_DEVINTERFACE_BUSENUM_VIGEM,
            0,
            &mut iface,
        )
        .is_ok();

        let result = if found {
            let mut required: u32 = 0;
            let _ = SetupDiGetDeviceInterfaceDetailW(
                info_set,
                &iface,
                None,
                0,
                Some(&mut required),
                None,
            );
            if required as usize > core::mem::size_of::<u32>() {
                let mut buf = vec![0u8; required as usize];
                let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
                (*detail).cbSize = core::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
                if SetupDiGetDeviceInterfaceDetailW(
                    info_set,
                    &iface,
                    Some(detail),
                    required,
                    None,
                    None,
                )
                .is_ok()
                {
                    let path_ptr = core::ptr::addr_of!((*detail).DevicePath) as *const u16;
                    let max_u16 = (required as usize
                        - core::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath))
                        / 2;
                    let slice = core::slice::from_raw_parts(path_ptr, max_u16);
                    let len = slice.iter().position(|&c| c == 0).unwrap_or(max_u16);
                    let mut wide = Vec::with_capacity(len + 1);
                    wide.extend_from_slice(&slice[..len]);
                    wide.push(0);
                    Some(wide)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let _ = SetupDiDestroyDeviceInfoList(info_set);
        result
    }
}

const VIGEM_MAX_SERIAL_PROBE: u32 = 16;

fn vigem_ioctl<T>(
    bus: HANDLE,
    event: HANDLE,
    code: u32,
    payload: &T,
) -> windows_core::Result<()> {
    let mut ov = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    let mut returned: u32 = 0;
    let res = unsafe {
        DeviceIoControl(
            bus,
            code,
            Some(payload as *const T as *const c_void),
            core::mem::size_of::<T>() as u32,
            None,
            0,
            Some(&mut returned),
            Some(&mut ov),
        )
    };
    match res {
        Ok(()) => Ok(()),
        Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => unsafe {
            GetOverlappedResult(bus, &ov, &mut returned, true)
        },
        Err(e) => Err(e),
    }
}

fn open_vigem_bus() -> Result<(HANDLE, HANDLE), String> {
    let path = find_vigem_device_path().ok_or_else(|| {
        "ViGEmBus driver is not installed. Install ViGEmBus to allow virtual controllers on Windows."
            .to_string()
    })?;
    // ViGEmBus requires an overlapped handle (matches official ViGEmClient.cpp);
    // without FILE_FLAG_OVERLAPPED, WAIT_DEVICE_READY and XUSB_SUBMIT_REPORT fail
    // with ERROR_DEVICE_HARDWARE_ERROR (483) / ERROR_BUSY (170).
    let handle = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL
                | FILE_FLAG_NO_BUFFERING
                | FILE_FLAG_WRITE_THROUGH
                | FILE_FLAG_OVERLAPPED,
            None,
        )
        .map_err(|e| format!("Failed to open ViGEmBus device: {e}"))?
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err("Failed to open ViGEmBus device handle".into());
    }
    let event = unsafe {
        CreateEventW(None, false, false, PCWSTR::null()).map_err(|e| {
            let _ = CloseHandle(handle);
            format!("Failed to create ViGEmBus event handle: {e}")
        })?
    };

    let check = VigemCheckVersion {
        size: core::mem::size_of::<VigemCheckVersion>() as u32,
        version: VIGEM_COMMON_VERSION,
    };
    if vigem_ioctl(handle, event, IOCTL_VIGEM_CHECK_VERSION, &check).is_err() {
        unsafe {
            let _ = CloseHandle(event);
            let _ = CloseHandle(handle);
        }
        return Err(
            "Installed ViGEmBus driver version is incompatible. Please update ViGEmBus.".into(),
        );
    }
    Ok((handle, event))
}

/// Probe whether ViGEmBus is installed and compatible on this Windows machine.
pub fn probe_backend() -> GamepadBackendStatus {
    match open_vigem_bus() {
        Ok((h, ev)) => {
            unsafe {
                let _ = CloseHandle(ev);
                let _ = CloseHandle(h);
            }
            GamepadBackendStatus::Available
        }
        Err(detail) => GamepadBackendStatus::Missing { detail },
    }
}

/// Manages up to 4 virtual Xbox 360 controllers on ViGEmBus (slots `1..=4`).
pub struct VirtualGamepads {
    bus: HANDLE,
    event: HANDLE,
    /// Assigned ViGEmBus serial number per Decibell slot (`0` = not plugged).
    serial_nos: [u32; 5],
    warned_submit: [bool; 5],
}

// `HANDLE` is a kernel file/event handle safe to move into the dedicated injector thread.
unsafe impl Send for VirtualGamepads {}

impl VirtualGamepads {
    pub fn open() -> Result<Self, String> {
        let (bus, event) = open_vigem_bus()?;
        Ok(Self {
            bus,
            event,
            serial_nos: [0; 5],
            warned_submit: [false; 5],
        })
    }

    pub fn ensure_slot(&mut self, slot: u8) -> Result<(), String> {
        if !(1..=4).contains(&slot) {
            return Err(format!("Invalid gamepad slot {slot}"));
        }
        if self.serial_nos[slot as usize] != 0 {
            return Ok(());
        }
        // Probe serial numbers 1..=16 (matching ViGEmClient::vigem_target_add)
        // so we don't collide if another app already owns serial 1 on ViGEmBus.
        let mut last_err = None;
        let mut assigned = 0u32;
        for serial_no in 1..=VIGEM_MAX_SERIAL_PROBE {
            if self.serial_nos.contains(&serial_no) {
                continue;
            }
            let plugin = VigemPluginTarget {
                size: core::mem::size_of::<VigemPluginTarget>() as u32,
                serial_no,
                target_type: VIGEM_TARGET_XBOX360_WIRED,
                vendor_id: XBOX360_VID,
                product_id: XBOX360_PID,
            };
            match vigem_ioctl(self.bus, self.event, IOCTL_VIGEM_PLUGIN_TARGET, &plugin) {
                Ok(()) => {
                    assigned = serial_no;
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        if assigned == 0 {
            return Err(match last_err {
                Some(e) => format!("ViGEmBus plug-in failed for slot {slot}: {e}"),
                None => format!("No free ViGEmBus serial slot available for slot {slot}"),
            });
        }

        let wait = VigemWaitDeviceReady {
            size: core::mem::size_of::<VigemWaitDeviceReady>() as u32,
            serial_no: assigned,
        };
        if let Err(e) = vigem_ioctl(self.bus, self.event, IOCTL_VIGEM_WAIT_DEVICE_READY, &wait) {
            log::warn!(
                "[remote-input] ViGEmBus WAIT_DEVICE_READY warning for slot {slot} (serial {assigned}): {e}"
            );
        }
        self.serial_nos[slot as usize] = assigned;
        log::info!(
            "[remote-input] plugged ViGEmBus virtual Xbox 360 controller (slot {slot}, serial {assigned})"
        );
        Ok(())
    }

    pub fn submit(&mut self, slot: u8, frame: &GamepadFrame) {
        if !(1..=4).contains(&slot) {
            return;
        }
        if self.serial_nos[slot as usize] == 0 && self.ensure_slot(slot).is_err() {
            return;
        }
        let serial_no = self.serial_nos[slot as usize];
        let report = XusbSubmitReport {
            size: core::mem::size_of::<XusbSubmitReport>() as u32,
            serial_no,
            report: XusbReport {
                w_buttons: frame.buttons,
                b_left_trigger: frame.left_trigger,
                b_right_trigger: frame.right_trigger,
                s_thumb_lx: frame.lx,
                s_thumb_ly: frame.ly,
                s_thumb_rx: frame.rx,
                s_thumb_ry: frame.ry,
            },
        };
        match vigem_ioctl(self.bus, self.event, IOCTL_XUSB_SUBMIT_REPORT, &report) {
            Ok(()) => self.warned_submit[slot as usize] = false,
            Err(e) if !self.warned_submit[slot as usize] => {
                self.warned_submit[slot as usize] = true;
                log::warn!(
                    "[remote-input] ViGEmBus submit report failed for slot {slot} (serial {serial_no}): {e}"
                );
            }
            Err(_) => {}
        }
    }

    pub fn neutralize(&mut self, slot: u8) {
        if (1..=4).contains(&slot) && self.serial_nos[slot as usize] != 0 {
            self.submit(slot, &GamepadFrame::default());
        }
    }

    pub fn unplug_slot(&mut self, slot: u8) {
        if !(1..=4).contains(&slot) || self.serial_nos[slot as usize] == 0 {
            return;
        }
        let serial_no = self.serial_nos[slot as usize];
        self.neutralize(slot);
        let unplug = VigemUnplugTarget {
            size: core::mem::size_of::<VigemUnplugTarget>() as u32,
            serial_no,
        };
        let _ = vigem_ioctl(self.bus, self.event, IOCTL_VIGEM_UNPLUG_TARGET, &unplug);
        self.serial_nos[slot as usize] = 0;
        self.warned_submit[slot as usize] = false;
    }
}

impl Drop for VirtualGamepads {
    fn drop(&mut self) {
        for slot in 1..=4 {
            self.unplug_slot(slot);
        }
        unsafe {
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.bus);
        }
    }
}

// ── Viewer-side non-blocking Win32 HID gamepad reader ────────────────────────

const HID_BUF_LEN: usize = 128;
const HID_USAGE_PAGE_GENERIC_DESKTOP: u16 = 0x01;
const HID_USAGE_PAGE_BUTTON: u16 = 0x09;
const HID_USAGE_JOYSTICK: u16 = 0x04;
const HID_USAGE_GAMEPAD: u16 = 0x05;
const HID_USAGE_MOUSE: u16 = 0x02;
const HID_USAGE_KEYBOARD: u16 = 0x06;
const HID_MAX_DRAIN_PER_POLL: usize = 16;
const HID_RESCAN_TICKS: u32 = 125; // ~1 s at 125 Hz when idle / scanning for hot-plug
const TRITON_MAINTAIN_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Default)]
struct GenericAxisCap {
    present: bool,
    min: i32,
    max: i32,
    bit_size: u16,
}

#[derive(Default)]
struct GenericHidMap {
    x: GenericAxisCap,
    y: GenericAxisCap,
    z: GenericAxisCap,
    rx: GenericAxisCap,
    ry: GenericAxisCap,
    rz: GenericAxisCap,
    hat: GenericAxisCap,
    has_buttons: bool,
}

impl GenericHidMap {
    fn from_preparsed(preparsed: PHIDP_PREPARSED_DATA, caps: &HIDP_CAPS) -> Self {
        let mut map = Self {
            has_buttons: caps.NumberInputButtonCaps > 0,
            ..Default::default()
        };
        let mut count = caps.NumberInputValueCaps;
        if count == 0 {
            return map;
        }
        let mut vcaps = vec![HIDP_VALUE_CAPS::default(); count as usize];
        let ok = unsafe {
            HidP_GetValueCaps(HidP_Input, vcaps.as_mut_ptr(), &mut count, preparsed).is_ok()
        };
        if !ok {
            return map;
        }
        for vc in &vcaps[..count as usize] {
            if vc.UsagePage != HID_USAGE_PAGE_GENERIC_DESKTOP {
                continue;
            }
            let cap = GenericAxisCap {
                present: true,
                min: vc.LogicalMin,
                max: vc.LogicalMax,
                bit_size: vc.BitSize,
            };
            let (u_min, u_max) = unsafe {
                if vc.IsRange {
                    (vc.Anonymous.Range.UsageMin, vc.Anonymous.Range.UsageMax)
                } else {
                    let u = vc.Anonymous.NotRange.Usage;
                    (u, u)
                }
            };
            for usage in u_min..=u_max {
                match usage {
                    0x30 => map.x = cap,
                    0x31 => map.y = cap,
                    0x32 => map.z = cap,
                    0x33 => map.rx = cap,
                    0x34 => map.ry = cap,
                    0x35 => map.rz = cap,
                    0x39 => map.hat = cap,
                    _ => {}
                }
            }
        }
        map
    }

    fn decode_axis(raw: u32, cap: GenericAxisCap) -> i32 {
        if cap.min < 0 && cap.bit_size > 0 && cap.bit_size < 32 {
            let sign_bit = 1u32 << (cap.bit_size - 1);
            if raw & sign_bit != 0 {
                let mask = !((1u32 << cap.bit_size) - 1);
                return (raw | mask) as i32;
            }
        }
        raw as i32
    }

    fn parse(&self, preparsed: PHIDP_PREPARSED_DATA, report: &mut [u8]) -> GamepadFrame {
        let mut frame = GamepadFrame::default();
        let read_val = |usage: u16, cap: GenericAxisCap| -> Option<i32> {
            if !cap.present {
                return None;
            }
            let mut raw = 0u32;
            let status = unsafe {
                HidP_GetUsageValue(
                    HidP_Input,
                    HID_USAGE_PAGE_GENERIC_DESKTOP,
                    None,
                    usage,
                    &mut raw,
                    preparsed,
                    report,
                )
            };
            status.is_ok().then(|| Self::decode_axis(raw, cap))
        };

        if let Some(v) = read_val(0x30, self.x) {
            frame.lx = range_to_i16(v, self.x.min, self.x.max, false);
        }
        if let Some(v) = read_val(0x31, self.y) {
            frame.ly = range_to_i16(v, self.y.min, self.y.max, true);
        }
        // Standard HID gamepads put right stick on (Z, Rz) when Rx/Ry are absent
        // or used as triggers, or on (Rx, Ry) when Z/Rz are triggers.
        let mut has_analog_triggers = false;
        if self.z.present && self.rz.present && !self.rx.present && !self.ry.present {
            if let Some(v) = read_val(0x32, self.z) {
                frame.rx = range_to_i16(v, self.z.min, self.z.max, false);
            }
            if let Some(v) = read_val(0x35, self.rz) {
                frame.ry = range_to_i16(v, self.rz.min, self.rz.max, true);
            }
        } else {
            if let Some(v) = read_val(0x33, self.rx) {
                frame.rx = range_to_i16(v, self.rx.min, self.rx.max, false);
            } else if let Some(v) = read_val(0x32, self.z) {
                frame.rx = range_to_i16(v, self.z.min, self.z.max, false);
            }
            if let Some(v) = read_val(0x34, self.ry) {
                frame.ry = range_to_i16(v, self.ry.min, self.ry.max, true);
            } else if let Some(v) = read_val(0x35, self.rz) {
                frame.ry = range_to_i16(v, self.rz.min, self.rz.max, true);
            }
            if self.rx.present && self.ry.present {
                if let Some(v) = read_val(0x32, self.z) {
                    frame.left_trigger = range_to_u8(v, self.z.min, self.z.max);
                    has_analog_triggers = true;
                }
                if let Some(v) = read_val(0x35, self.rz) {
                    frame.right_trigger = range_to_u8(v, self.rz.min, self.rz.max);
                    has_analog_triggers = true;
                }
            }
        }

        if let Some(v) = read_val(0x39, self.hat) {
            // Normalize hat switch relative to LogicalMin (usually 0 or 1).
            let hat = (v - self.hat.min).clamp(0, 15) as u8;
            frame.buttons |= hat_to_dpad(hat);
        }

        if self.has_buttons {
            let mut usages = [0u16; 32];
            let mut usage_len = usages.len() as u32;
            let status = unsafe {
                HidP_GetUsages(
                    HidP_Input,
                    HID_USAGE_PAGE_BUTTON,
                    None,
                    usages.as_mut_ptr(),
                    &mut usage_len,
                    preparsed,
                    report,
                )
            };
            if status.is_ok() {
                for &u in &usages[..(usage_len as usize).min(usages.len())] {
                    match u {
                        1 => frame.buttons |= BIT_A,
                        2 => frame.buttons |= BIT_B,
                        3 => frame.buttons |= BIT_X,
                        4 => frame.buttons |= BIT_Y,
                        5 => frame.buttons |= BIT_LB,
                        6 => frame.buttons |= BIT_RB,
                        7 if !has_analog_triggers => frame.left_trigger = 255,
                        8 if !has_analog_triggers => frame.right_trigger = 255,
                        9 => frame.buttons |= BIT_BACK,
                        10 => frame.buttons |= BIT_START,
                        11 => frame.buttons |= BIT_LS,
                        12 => frame.buttons |= BIT_RS,
                        13 => frame.buttons |= BIT_GUIDE,
                        _ => {}
                    }
                }
            }
        }

        frame
    }
}

struct WinHidDevice {
    path_lower: String,
    kind: HidControllerKind,
    handle: HANDLE,
    event: HANDLE,
    preparsed: PHIDP_PREPARSED_DATA,
    input_len: usize,
    feature_len: usize,
    buf: Box<[u8; HID_BUF_LEN]>,
    overlapped: Box<OVERLAPPED>,
    pending: bool,
    connected: bool,
    frame: GamepadFrame,
    generic: Option<GenericHidMap>,
    last_triton_maintain: Option<Instant>,
}

impl WinHidDevice {
    fn try_open(wide_path: &[u16], path_lower: String) -> Option<Self> {
        // Never double-open XInput controllers (Windows marks them with `ig_`).
        if path_lower.contains("ig_") {
            return None;
        }
        // Valve Proteus/Nereid wireless dongles expose controller slots on MI_02..MI_05.
        let is_valve_dongle_path = path_lower.contains("vid_28de&pid_1304")
            || path_lower.contains("vid_28de&pid_1305");
        if is_valve_dongle_path
            && !(path_lower.contains("mi_02")
                || path_lower.contains("mi_03")
                || path_lower.contains("mi_04")
                || path_lower.contains("mi_05"))
        {
            return None;
        }

        let access_rw = GENERIC_READ.0 | GENERIC_WRITE.0;
        let access_ro = GENERIC_READ.0;
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide_path.as_ptr()),
                access_rw,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
            .or_else(|_| {
                CreateFileW(
                    PCWSTR(wide_path.as_ptr()),
                    access_ro,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            })
            .ok()?
        };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }

        let mut attrs = HIDD_ATTRIBUTES {
            Size: core::mem::size_of::<HIDD_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        let got_attrs = unsafe { HidD_GetAttributes(handle, &mut attrs) };
        if !got_attrs {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return None;
        }

        let mut preparsed = PHIDP_PREPARSED_DATA::default();
        if !unsafe { HidD_GetPreparsedData(handle, &mut preparsed) } {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return None;
        }

        let mut caps = HIDP_CAPS::default();
        if !unsafe { HidP_GetCaps(preparsed, &mut caps).is_ok() } {
            unsafe {
                let _ = HidD_FreePreparsedData(preparsed);
                let _ = CloseHandle(handle);
            }
            return None;
        }

        let input_len = caps.InputReportByteLength as usize;
        if input_len == 0 || input_len > HID_BUF_LEN {
            unsafe {
                let _ = HidD_FreePreparsedData(preparsed);
                let _ = CloseHandle(handle);
            }
            return None;
        }

        let is_gamepad_usage = caps.UsagePage == HID_USAGE_PAGE_GENERIC_DESKTOP
            && (caps.Usage == HID_USAGE_GAMEPAD || caps.Usage == HID_USAGE_JOYSTICK);
        let is_kb_or_mouse = caps.UsagePage == HID_USAGE_PAGE_GENERIC_DESKTOP
            && (caps.Usage == HID_USAGE_KEYBOARD || caps.Usage == HID_USAGE_MOUSE);

        let kind = match classify_vid_pid(attrs.VendorID, attrs.ProductID) {
            Some(HidControllerKind::SteamTriton { is_dongle }) => {
                // Skip lizard-mode keyboard/mouse HID collections; keep vendor/gamepad stream.
                if is_kb_or_mouse || input_len < 18 {
                    unsafe {
                        let _ = HidD_FreePreparsedData(preparsed);
                        let _ = CloseHandle(handle);
                    }
                    return None;
                }
                HidControllerKind::SteamTriton { is_dongle }
            }
            Some(known) => {
                if !is_gamepad_usage {
                    unsafe {
                        let _ = HidD_FreePreparsedData(preparsed);
                        let _ = CloseHandle(handle);
                    }
                    return None;
                }
                known
            }
            None => {
                // Generic HID gamepad fallback: must advertise Gamepad/Joystick with buttons.
                if !is_gamepad_usage || caps.NumberInputButtonCaps == 0 {
                    unsafe {
                        let _ = HidD_FreePreparsedData(preparsed);
                        let _ = CloseHandle(handle);
                    }
                    return None;
                }
                HidControllerKind::GenericHid
            }
        };

        let Ok(event) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
            unsafe {
                let _ = HidD_FreePreparsedData(preparsed);
                let _ = CloseHandle(handle);
            }
            return None;
        };

        let generic = (kind == HidControllerKind::GenericHid)
            .then(|| GenericHidMap::from_preparsed(preparsed, &caps));

        let output_len = caps.OutputReportByteLength as usize;
        let feature_len = caps.FeatureReportByteLength as usize;

        // Volatile RAM-only USB handshake for wired Switch Pro (starts 0x30 reports).
        if kind == HidControllerKind::SwitchPro
            && !path_lower.contains("bth")
            && !path_lower.contains("00001124")
            && (2..=HID_BUF_LEN).contains(&output_len)
        {
            Self::send_switch_usb_handshake(handle, output_len);
        }

        let connected = !matches!(kind, HidControllerKind::SteamTriton { is_dongle: true });
        let mut dev = Self {
            path_lower,
            kind,
            handle,
            event,
            preparsed,
            input_len,
            feature_len,
            buf: Box::new([0u8; HID_BUF_LEN]),
            overlapped: Box::new(OVERLAPPED {
                hEvent: event,
                ..Default::default()
            }),
            pending: false,
            connected,
            frame: GamepadFrame::default(),
            generic,
            last_triton_maintain: None,
        };

        if matches!(kind, HidControllerKind::SteamTriton { .. }) {
            // Send once on open so an already-connected dongle controller exits
            // lizard mode immediately (harmlessly fails on empty dongle slots).
            dev.maintain_triton();
            if matches!(kind, HidControllerKind::SteamTriton { is_dongle: true }) {
                dev.last_triton_maintain = None;
            }
        }
        if dev.start_read().is_err() {
            return None;
        }
        Some(dev)
    }

    fn send_switch_usb_handshake(handle: HANDLE, output_len: usize) {
        let Ok(ev) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
            return;
        };
        let mut out = [0u8; HID_BUF_LEN];
        for pkt in SWITCH_PRO_USB_HANDSHAKE {
            out[..output_len].fill(0);
            out[..pkt.len()].copy_from_slice(pkt);
            let mut ov = OVERLAPPED {
                hEvent: ev,
                ..Default::default()
            };
            let res = unsafe { WriteFile(handle, Some(&out[..output_len]), None, Some(&mut ov)) };
            if let Err(e) = res {
                if e.code() == ERROR_IO_PENDING.to_hresult() {
                    let mut written = 0u32;
                    let _ = unsafe { GetOverlappedResult(handle, &ov, &mut written, true) };
                }
            }
        }
        unsafe {
            let _ = CloseHandle(ev);
        }
    }

    fn maintain_triton(&mut self) {
        let len = self.feature_len.clamp(64, HID_BUF_LEN);
        let mut feat = [0u8; HID_BUF_LEN];
        fill_triton_lizard_off_feature(&mut feat[..len]);
        let _ = unsafe {
            HidD_SetFeature(self.handle, feat.as_ptr() as *const c_void, len as u32)
        };
        self.last_triton_maintain = Some(Instant::now());
    }

    fn start_read(&mut self) -> Result<bool, ()> {
        // Reset overlapped status fields while preserving the event handle.
        *self.overlapped = OVERLAPPED {
            hEvent: self.event,
            ..Default::default()
        };
        let res = unsafe {
            ReadFile(
                self.handle,
                Some(&mut self.buf[..self.input_len]),
                None,
                Some(&mut *self.overlapped),
            )
        };
        match res {
            Ok(()) => {
                self.pending = true;
                Ok(true)
            }
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                self.pending = true;
                Ok(false)
            }
            Err(_) => {
                self.pending = false;
                Err(())
            }
        }
    }

    fn apply_report(&mut self, n: usize) -> bool {
        if n == 0 {
            return false;
        }
        let prev = self.frame;
        match self.kind {
            HidControllerKind::DualShock4 => {
                if let Some(f) = parse_ds4_report(&self.buf[..n]) {
                    self.frame = f;
                    self.connected = true;
                }
            }
            HidControllerKind::DualSense => {
                if let Some(f) = parse_dualsense_report(&self.buf[..n]) {
                    self.frame = f;
                    self.connected = true;
                }
            }
            HidControllerKind::SwitchPro => {
                if let Some(f) = parse_switch_pro_report(&self.buf[..n]) {
                    self.frame = f;
                    self.connected = true;
                }
            }
            HidControllerKind::SteamTriton { .. } => {
                match parse_steam_triton_report(&self.buf[..n]) {
                    TritonEvent::State(f) => {
                        let was_connected = self.connected;
                        self.frame = f;
                        self.connected = true;
                        if !was_connected || self.last_triton_maintain.is_none() {
                            self.maintain_triton();
                        }
                    }
                    TritonEvent::Connected => {
                        self.connected = true;
                        self.maintain_triton();
                    }
                    TritonEvent::Disconnected => {
                        self.connected = false;
                        self.last_triton_maintain = None;
                        self.frame = GamepadFrame::default();
                        return true;
                    }
                    TritonEvent::Ignore => {}
                }
            }
            HidControllerKind::GenericHid => {
                if let Some(map) = &self.generic {
                    self.frame = map.parse(self.preparsed, &mut self.buf[..n]);
                    self.connected = true;
                }
            }
        }
        self.frame != prev
    }

    /// Non-blocking drain of all ready HID packets. Returns `Ok(changed)` or
    /// `Err(())` if the device was unplugged / errored.
    fn poll(&mut self) -> Result<bool, ()> {
        if matches!(self.kind, HidControllerKind::SteamTriton { .. }) && self.connected {
            let due = self
                .last_triton_maintain
                .is_none_or(|t| t.elapsed() >= TRITON_MAINTAIN_INTERVAL);
            if due {
                self.maintain_triton();
            }
        }

        let mut changed = false;
        for _ in 0..HID_MAX_DRAIN_PER_POLL {
            if !self.pending {
                let _ = self.start_read()?;
            }
            let mut transferred = 0u32;
            let res = unsafe {
                GetOverlappedResult(self.handle, &*self.overlapped, &mut transferred, false)
            };
            match res {
                Ok(()) => {
                    self.pending = false;
                    let n = (transferred as usize).min(self.input_len);
                    if self.apply_report(n) {
                        changed = true;
                    }
                    let immediate = self.start_read()?;
                    if !immediate {
                        break;
                    }
                }
                Err(e)
                    if e.code() == ERROR_IO_INCOMPLETE.to_hresult()
                        || e.code() == ERROR_IO_PENDING.to_hresult() =>
                {
                    break;
                }
                Err(_) => {
                    self.pending = false;
                    return Err(());
                }
            }
        }
        Ok(changed)
    }
}

impl Drop for WinHidDevice {
    fn drop(&mut self) {
        if self.pending {
            let _ = unsafe { CancelIoEx(self.handle, Some(&*self.overlapped)) };
            let mut transferred = 0u32;
            let _ = unsafe {
                GetOverlappedResult(self.handle, &*self.overlapped, &mut transferred, true)
            };
            self.pending = false;
        }
        unsafe {
            let _ = HidD_FreePreparsedData(self.preparsed);
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.handle);
        }
    }
}

fn enumerate_hid_paths() -> Vec<(Vec<u16>, String)> {
    let mut out = Vec::new();
    unsafe {
        let hid_guid = HidD_GetHidGuid();
        let Ok(info_set) = SetupDiGetClassDevsW(
            Some(&hid_guid),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        ) else {
            return out;
        };
        if info_set.is_invalid() {
            return out;
        }

        let mut index = 0u32;
        loop {
            let mut iface = SP_DEVICE_INTERFACE_DATA {
                cbSize: core::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(info_set, None, &hid_guid, index, &mut iface).is_err() {
                break;
            }
            index += 1;

            let mut required = 0u32;
            let _ = SetupDiGetDeviceInterfaceDetailW(
                info_set,
                &iface,
                None,
                0,
                Some(&mut required),
                None,
            );
            if required as usize <= core::mem::size_of::<u32>() {
                continue;
            }
            let mut buf = vec![0u8; required as usize];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = core::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(
                info_set,
                &iface,
                Some(detail),
                required,
                None,
                None,
            )
            .is_err()
            {
                continue;
            }
            let path_ptr = core::ptr::addr_of!((*detail).DevicePath) as *const u16;
            let max_u16 = (required as usize
                - core::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath))
                / 2;
            let slice = core::slice::from_raw_parts(path_ptr, max_u16);
            let len = slice.iter().position(|&c| c == 0).unwrap_or(max_u16);
            let mut wide = Vec::with_capacity(len + 1);
            wide.extend_from_slice(&slice[..len]);
            wide.push(0);
            let lower = String::from_utf16_lossy(&slice[..len]).to_ascii_lowercase();
            out.push((wide, lower));
        }

        let _ = SetupDiDestroyDeviceInfoList(info_set);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveSource {
    XInput(u32),
    Hid(usize),
}

/// Viewer-side hybrid gamepad poller: reads XInput controllers (Xbox / XInput
/// mode) AND native non-blocking HID controllers (PS4 DualShock 4, PS5 DualSense,
/// Nintendo Switch Pro, Steam Controller Triton, and generic HID gamepads).
/// Whichever controller is last used automatically takes focus.
pub struct ViewerGamepadReader {
    active: Option<ActiveSource>,
    last_packet: [u32; 4],
    hid_devices: Vec<WinHidDevice>,
    rescan_ticks: u32,
}

impl ViewerGamepadReader {
    pub fn new() -> Self {
        Self {
            active: None,
            last_packet: [0; 4],
            hid_devices: Vec::new(),
            rescan_ticks: 0,
        }
    }

    fn scan_hid_devices(&mut self) {
        for (wide, lower) in enumerate_hid_paths() {
            if self.hid_devices.iter().any(|d| d.path_lower == lower) {
                continue;
            }
            if let Some(dev) = WinHidDevice::try_open(&wide, lower) {
                log::info!(
                    "[remote-input] opened native Windows HID gamepad ({:?})",
                    dev.kind
                );
                self.hid_devices.push(dev);
            }
        }
    }

    /// Poll XInput + native HID controllers. Returns `Some(frame)` whenever
    /// state is available from an active connected controller.
    pub fn poll(&mut self) -> Option<GamepadFrame> {
        let mut xstates: [Option<XINPUT_STATE>; 4] = [None, None, None, None];
        for i in 0..4u32 {
            let mut st = XINPUT_STATE::default();
            let err = unsafe { XInputGetState(i, &mut st) };
            if err == 0 {
                if st.dwPacketNumber != self.last_packet[i as usize] {
                    self.last_packet[i as usize] = st.dwPacketNumber;
                    self.active = Some(ActiveSource::XInput(i));
                }
                xstates[i as usize] = Some(st);
            } else if self.active == Some(ActiveSource::XInput(i)) {
                self.active = None;
            }
        }

        // Periodically scan for newly connected non-XInput HID controllers (~1/sec).
        if self.rescan_ticks == 0 {
            self.rescan_ticks = HID_RESCAN_TICKS;
            self.scan_hid_devices();
        } else {
            self.rescan_ticks -= 1;
        }

        // Poll open HID devices (non-blocking) and prune disconnected ones.
        let mut idx = 0usize;
        while idx < self.hid_devices.len() {
            match self.hid_devices[idx].poll() {
                Ok(changed) => {
                    if changed && self.hid_devices[idx].connected {
                        self.active = Some(ActiveSource::Hid(idx));
                    } else if !self.hid_devices[idx].connected
                        && self.active == Some(ActiveSource::Hid(idx))
                    {
                        self.active = None;
                    }
                    idx += 1;
                }
                Err(()) => {
                    self.hid_devices.remove(idx);
                    self.rescan_ticks = 0;
                    match self.active {
                        Some(ActiveSource::Hid(a)) if a == idx => self.active = None,
                        Some(ActiveSource::Hid(a)) if a > idx => {
                            self.active = Some(ActiveSource::Hid(a - 1));
                        }
                        _ => {}
                    }
                }
            }
        }

        // Return the active controller's frame if still connected.
        match self.active {
            Some(ActiveSource::XInput(i)) => {
                if let Some(st) = xstates[i as usize] {
                    return Some(Self::from_xinput(st));
                }
            }
            Some(ActiveSource::Hid(i)) => {
                if let Some(dev) = self.hid_devices.get(i).filter(|d| d.connected) {
                    return Some(dev.frame);
                }
            }
            None => {}
        }

        // Otherwise pick the first connected XInput pad, then the first connected HID pad.
        for (i, st) in xstates.iter().enumerate() {
            if let Some(s) = st {
                self.active = Some(ActiveSource::XInput(i as u32));
                return Some(Self::from_xinput(*s));
            }
        }
        for (i, dev) in self.hid_devices.iter().enumerate() {
            if dev.connected {
                self.active = Some(ActiveSource::Hid(i));
                return Some(dev.frame);
            }
        }
        None
    }

    #[inline]
    fn from_xinput(st: XINPUT_STATE) -> GamepadFrame {
        let g = st.Gamepad;
        GamepadFrame {
            buttons: g.wButtons.0,
            left_trigger: g.bLeftTrigger,
            right_trigger: g.bRightTrigger,
            lx: g.sThumbLX,
            ly: g.sThumbLY,
            rx: g.sThumbRX,
            ry: g.sThumbRY,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vigem_ioctl_and_struct_sizes_match_driver_abi() {
        assert_eq!(IOCTL_VIGEM_PLUGIN_TARGET, 0x002A_A004);
        assert_eq!(IOCTL_VIGEM_UNPLUG_TARGET, 0x002A_A008);
        assert_eq!(IOCTL_VIGEM_CHECK_VERSION, 0x002A_A00C);
        assert_eq!(IOCTL_VIGEM_WAIT_DEVICE_READY, 0x002A_A010);
        assert_eq!(IOCTL_XUSB_SUBMIT_REPORT, 0x002A_A808);
        assert_eq!(core::mem::size_of::<VigemCheckVersion>(), 8);
        assert_eq!(core::mem::size_of::<VigemPluginTarget>(), 16);
        assert_eq!(core::mem::size_of::<VigemUnplugTarget>(), 8);
        assert_eq!(core::mem::size_of::<VigemWaitDeviceReady>(), 8);
        assert_eq!(core::mem::size_of::<XusbReport>(), 12);
        assert_eq!(core::mem::size_of::<XusbSubmitReport>(), 20);
    }

    /// Live hardware verification against an installed ViGEmBus driver on Windows:
    /// plugs in a virtual Xbox 360 controller, submits a non-neutral state, and
    /// confirms XInput observes the exact buttons/trigger/stick before unplugging.
    #[test]
    #[ignore]
    fn vigem_live_roundtrip_via_xinput() {
        let mut gp = VirtualGamepads::open().expect("ViGEmBus must be installed");
        gp.ensure_slot(1).expect("plug slot 1");
        let sent = GamepadFrame {
            buttons: BIT_A | BIT_RB,
            left_trigger: 180,
            right_trigger: 90,
            lx: 20_000,
            ly: -15_000,
            rx: 5_000,
            ry: -5_000,
        };
        gp.submit(1, &sent);
        std::thread::sleep(Duration::from_millis(60));

        let mut matched = false;
        for i in 0..4u32 {
            let mut st = XINPUT_STATE::default();
            if unsafe { XInputGetState(i, &mut st) } == 0 {
                let g = st.Gamepad;
                if g.wButtons.0 == sent.buttons
                    && g.bLeftTrigger == sent.left_trigger
                    && g.bRightTrigger == sent.right_trigger
                    && g.sThumbLX == sent.lx
                    && g.sThumbLY == sent.ly
                {
                    matched = true;
                    break;
                }
            }
        }
        gp.unplug_slot(1);
        assert!(matched, "XInput did not observe submitted ViGEmBus gamepad frame");
    }

    /// Live hardware diagnostic for viewer-side controller polling: runs for 5 s
    /// and prints opened HID devices + every distinct `GamepadFrame` observed.
    #[test]
    #[ignore]
    fn viewer_live_poll_smoke() {
        let mut reader = ViewerGamepadReader::new();
        let start = Instant::now();
        let mut last = None;
        let mut saw_any = false;
        while start.elapsed() < Duration::from_secs(5) {
            if let Some(frame) = reader.poll() {
                if !saw_any {
                    eprintln!(
                        "detected controller (hid_devices={}), initial frame={:?}",
                        reader.hid_devices.len(),
                        frame
                    );
                    saw_any = true;
                }
                if last != Some(frame) {
                    eprintln!("frame: {:?}", frame);
                    last = Some(frame);
                }
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        eprintln!(
            "done: saw_any={saw_any}, hid_devices={:?}",
            reader
                .hid_devices
                .iter()
                .map(|d| (d.kind, d.connected, &d.path_lower))
                .collect::<Vec<_>>()
        );
    }
}
