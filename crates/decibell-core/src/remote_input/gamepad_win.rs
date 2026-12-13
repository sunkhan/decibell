//! Windows gamepad support for remote game takeover (Phase 2):
//! - Host: optional ViGEmBus dynamic probe + up to 4 virtual Xbox 360 controllers
//!   via direct Win32 `SetupDi` + `DeviceIoControl` (zero extra crate dependencies).
//! - Viewer: Win32 XInput (`XInputGetState`) reader spawned only while the viewer
//!   holds a `CAP_GAMEPAD` grant.

#![cfg(target_os = "windows")]

use std::ffi::c_void;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::UI::Input::XboxController::{XInputGetState, XINPUT_STATE};
use windows_core::{GUID, PCWSTR};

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

const IOCTL_VIGEM_PLUGIN_TARGET: u32 =
    ctl_code(FILE_DEVICE_BUSENUM, 0x801, METHOD_BUFFERED, FILE_WRITE_ACCESS);
const IOCTL_VIGEM_UNPLUG_TARGET: u32 =
    ctl_code(FILE_DEVICE_BUSENUM, 0x802, METHOD_BUFFERED, FILE_WRITE_ACCESS);
const IOCTL_VIGEM_CHECK_VERSION: u32 =
    ctl_code(FILE_DEVICE_BUSENUM, 0x803, METHOD_BUFFERED, FILE_WRITE_ACCESS);
const IOCTL_VIGEM_WAIT_DEVICE_READY: u32 =
    ctl_code(FILE_DEVICE_BUSENUM, 0x804, METHOD_BUFFERED, FILE_WRITE_ACCESS);
const IOCTL_XUSB_SUBMIT_REPORT: u32 =
    ctl_code(FILE_DEVICE_BUSENUM, 0xA03, METHOD_BUFFERED, FILE_WRITE_ACCESS);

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

fn open_vigem_bus() -> Result<HANDLE, String> {
    let path = find_vigem_device_path().ok_or_else(|| {
        "ViGEmBus driver is not installed. Install ViGEmBus to allow virtual controllers on Windows."
            .to_string()
    })?;
    let handle = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .map_err(|e| format!("Failed to open ViGEmBus device: {e}"))?
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err("Failed to open ViGEmBus device handle".into());
    }

    let check = VigemCheckVersion {
        size: core::mem::size_of::<VigemCheckVersion>() as u32,
        version: VIGEM_COMMON_VERSION,
    };
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_VIGEM_CHECK_VERSION,
            Some(&check as *const _ as *const c_void),
            check.size,
            None,
            0,
            Some(&mut returned),
            None,
        )
        .is_ok()
    };
    if !ok {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(
            "Installed ViGEmBus driver version is incompatible. Please update ViGEmBus.".into(),
        );
    }
    Ok(handle)
}

/// Probe whether ViGEmBus is installed and compatible on this Windows machine.
pub fn probe_backend() -> GamepadBackendStatus {
    match open_vigem_bus() {
        Ok(h) => {
            unsafe {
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
    plugged: [bool; 5],
}

// `HANDLE` is a kernel file handle safe to move into the dedicated injector thread.
unsafe impl Send for VirtualGamepads {}

impl VirtualGamepads {
    pub fn open() -> Result<Self, String> {
        let bus = open_vigem_bus()?;
        Ok(Self {
            bus,
            plugged: [false; 5],
        })
    }

    pub fn ensure_slot(&mut self, slot: u8) -> Result<(), String> {
        if !(1..=4).contains(&slot) {
            return Err(format!("Invalid gamepad slot {slot}"));
        }
        if self.plugged[slot as usize] {
            return Ok(());
        }
        let plugin = VigemPluginTarget {
            size: core::mem::size_of::<VigemPluginTarget>() as u32,
            serial_no: slot as u32,
            target_type: VIGEM_TARGET_XBOX360_WIRED,
            vendor_id: XBOX360_VID,
            product_id: XBOX360_PID,
        };
        let mut returned: u32 = 0;
        unsafe {
            DeviceIoControl(
                self.bus,
                IOCTL_VIGEM_PLUGIN_TARGET,
                Some(&plugin as *const _ as *const c_void),
                plugin.size,
                None,
                0,
                Some(&mut returned),
                None,
            )
            .map_err(|e| format!("ViGEmBus plug-in failed for slot {slot}: {e}"))?;
        }

        let wait = VigemWaitDeviceReady {
            size: core::mem::size_of::<VigemWaitDeviceReady>() as u32,
            serial_no: slot as u32,
        };
        unsafe {
            let _ = DeviceIoControl(
                self.bus,
                IOCTL_VIGEM_WAIT_DEVICE_READY,
                Some(&wait as *const _ as *const c_void),
                wait.size,
                None,
                0,
                Some(&mut returned),
                None,
            );
        }
        self.plugged[slot as usize] = true;
        Ok(())
    }

    pub fn submit(&mut self, slot: u8, frame: &GamepadFrame) {
        if !(1..=4).contains(&slot) {
            return;
        }
        if !self.plugged[slot as usize] && self.ensure_slot(slot).is_err() {
            return;
        }
        let report = XusbSubmitReport {
            size: core::mem::size_of::<XusbSubmitReport>() as u32,
            serial_no: slot as u32,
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
        let mut returned: u32 = 0;
        unsafe {
            let _ = DeviceIoControl(
                self.bus,
                IOCTL_XUSB_SUBMIT_REPORT,
                Some(&report as *const _ as *const c_void),
                report.size,
                None,
                0,
                Some(&mut returned),
                None,
            );
        }
    }

    pub fn neutralize(&mut self, slot: u8) {
        if (1..=4).contains(&slot) && self.plugged[slot as usize] {
            self.submit(slot, &GamepadFrame::default());
        }
    }

    pub fn unplug_slot(&mut self, slot: u8) {
        if !(1..=4).contains(&slot) || !self.plugged[slot as usize] {
            return;
        }
        self.neutralize(slot);
        let unplug = VigemUnplugTarget {
            size: core::mem::size_of::<VigemUnplugTarget>() as u32,
            serial_no: slot as u32,
        };
        let mut returned: u32 = 0;
        unsafe {
            let _ = DeviceIoControl(
                self.bus,
                IOCTL_VIGEM_UNPLUG_TARGET,
                Some(&unplug as *const _ as *const c_void),
                unplug.size,
                None,
                0,
                Some(&mut returned),
                None,
            );
        }
        self.plugged[slot as usize] = false;
    }
}

impl Drop for VirtualGamepads {
    fn drop(&mut self) {
        for slot in 1..=4 {
            self.unplug_slot(slot);
        }
        unsafe {
            let _ = CloseHandle(self.bus);
        }
    }
}

/// Viewer-side XInput poller: reads the first connected/active XInput controller
/// (0..4) and returns its normalized `GamepadFrame`.
pub struct ViewerGamepadReader {
    active_index: Option<u32>,
    last_packet: [u32; 4],
}

impl ViewerGamepadReader {
    pub fn new() -> Self {
        Self {
            active_index: None,
            last_packet: [0; 4],
        }
    }

    /// Poll XInput controllers. Returns `Some(frame)` whenever state is available
    /// from an active controller.
    pub fn poll(&mut self) -> Option<GamepadFrame> {
        let mut states: [Option<XINPUT_STATE>; 4] = [None, None, None, None];
        for i in 0..4u32 {
            let mut st = XINPUT_STATE::default();
            let err = unsafe { XInputGetState(i, &mut st) };
            if err == 0 {
                if st.dwPacketNumber != self.last_packet[i as usize] {
                    self.last_packet[i as usize] = st.dwPacketNumber;
                    self.active_index = Some(i);
                }
                states[i as usize] = Some(st);
            } else if self.active_index == Some(i) {
                self.active_index = None;
            }
        }
        let chosen = self
            .active_index
            .and_then(|i| states[i as usize])
            .or_else(|| {
                for (i, st) in states.iter().enumerate() {
                    if let Some(s) = st {
                        self.active_index = Some(i as u32);
                        return Some(*s);
                    }
                }
                None
            })?;
        let g = chosen.Gamepad;
        Some(GamepadFrame {
            buttons: g.wButtons.0,
            left_trigger: g.bLeftTrigger,
            right_trigger: g.bRightTrigger,
            lx: g.sThumbLX,
            ly: g.sThumbLY,
            rx: g.sThumbRX,
            ry: g.sThumbRY,
        })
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
        assert_eq!(IOCTL_XUSB_SUBMIT_REPORT, 0x002A_A80C);
        assert_eq!(core::mem::size_of::<VigemCheckVersion>(), 8);
        assert_eq!(core::mem::size_of::<VigemPluginTarget>(), 16);
        assert_eq!(core::mem::size_of::<VigemUnplugTarget>(), 8);
        assert_eq!(core::mem::size_of::<VigemWaitDeviceReady>(), 8);
        assert_eq!(core::mem::size_of::<XusbReport>(), 12);
        assert_eq!(core::mem::size_of::<XusbSubmitReport>(), 20);
    }
}
