//! Windows host input injector (`SendInput`, WGC focus guard, host mouse yield).
//!
//! Uses hardware set-1 scancodes (`KEYEVENTF_SCANCODE`) from `hotkeys::keys` so
//! physical WASD positions work regardless of keyboard layout.

#![cfg(target_os = "windows")]

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HWND, POINT, RECT,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, DISPLAY_DEVICEW,
    DISPLAY_DEVICE_ACTIVE, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClientRect, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
    GetWindowThreadProcessId, IsWindow, GA_ROOTOWNER, SM_CXSCREEN, SM_CXVIRTUALSCREEN,
    SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, XBUTTON1, XBUTTON2,
};
use windows_core::{BOOL, PCWSTR};

use super::protocol::{
    KeyTransition, MouseButtonTransition, StateDiff, MOUSE_BTN_LEFT, MOUSE_BTN_MIDDLE,
    MOUSE_BTN_RIGHT, MOUSE_BTN_X1, MOUSE_BTN_X2,
};
use crate::hotkeys::keys::evdev_to_win_scancode;
use crate::media::source_id::{wide_name_eq, CaptureTarget};

/// How long remote mouse movement yields after the host moves their physical mouse.
const HOST_MOUSE_YIELD: Duration = Duration::from_millis(500);
/// Cursor drift threshold (pixels) indicating the host physically moved the mouse.
const HOST_MOUSE_DRIFT_PX: i32 = 24;
/// Minimum settle time after an async `SendInput` before checking `GetCursorPos()`
/// for host mouse movement (avoids false triggers on jitter bursts or fast sweeps).
const SEND_INPUT_SETTLE: Duration = Duration::from_millis(25);

pub struct PlatformInjector {
    target: Option<CaptureTarget>,
    prev_cursor_before_inject: Option<(i32, i32)>,
    last_injected_cursor: Option<(i32, i32)>,
    last_inject_at: Option<Instant>,
    host_mouse_yield_until: Option<Instant>,
    last_uipi_warn: Option<Instant>,
    last_uipi_hwnd: Option<isize>,
    last_uipi_blocked: bool,
}

impl PlatformInjector {
    pub fn new(target: Option<CaptureTarget>) -> Result<Self, String> {
        Ok(Self {
            target,
            prev_cursor_before_inject: None,
            last_injected_cursor: None,
            last_inject_at: None,
            host_mouse_yield_until: None,
            last_uipi_warn: None,
            last_uipi_hwnd: None,
            last_uipi_blocked: false,
        })
    }

    pub fn set_target(&mut self, target: Option<CaptureTarget>) {
        self.target = target;
        self.prev_cursor_before_inject = None;
        self.last_injected_cursor = None;
        self.last_inject_at = None;
        self.last_uipi_hwnd = None;
        self.last_uipi_blocked = false;
    }

    /// Returns `true` when the current foreground window belongs to a higher-integrity
    /// (Administrator / elevated) process than Decibell, meaning Windows UIPI will silently
    /// drop `SendInput` events. Cached per foreground `HWND` so steady-state checks cost a
    /// single `GetForegroundWindow()` call.
    pub fn is_uipi_blocked(&mut self) -> bool {
        let fg = unsafe { GetForegroundWindow() };
        if fg.0.is_null() {
            self.last_uipi_hwnd = None;
            self.last_uipi_blocked = false;
            return false;
        }
        let key = fg.0 as isize;
        if self.last_uipi_hwnd == Some(key) {
            return self.last_uipi_blocked;
        }
        match probe_hwnd_uipi_blocked(fg) {
            Some(blocked) => {
                self.last_uipi_hwnd = Some(key);
                self.last_uipi_blocked = blocked;
                if blocked {
                    log::warn!(
                        "[remote-input] foreground window is elevated (higher integrity level than Decibell); Windows UIPI blocks SendInput"
                    );
                }
                blocked
            }
            None => {
                self.last_uipi_hwnd = None;
                self.last_uipi_blocked = false;
                false
            }
        }
    }

    /// Returns `true` when KB+mouse injection is allowed by the window-focus guard.
    /// Full-monitor captures are always allowed; window captures require the captured
    /// window (or a popup owned by it) to be the foreground window.
    pub fn is_focus_allowed(&self) -> bool {
        let Some(CaptureTarget::Window(raw_hwnd)) = self.target else {
            return true;
        };
        let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return false;
            }
            let fg = GetForegroundWindow();
            if fg.0.is_null() {
                return false;
            }
            if fg == hwnd {
                return true;
            }
            GetAncestor(fg, GA_ROOTOWNER) == hwnd
        }
    }

    /// Apply a computed diff of keyboard/mouse transitions via `SendInput`.
    pub fn apply_diff(&mut self, diff: &StateDiff) {
        let mut inputs: Vec<INPUT> = Vec::with_capacity(
            diff.keys.len() + diff.mouse_buttons.len() + 3,
        );

        for &tr in &diff.keys {
            let (evdev, down) = match tr {
                KeyTransition::Down(k) => (k, true),
                KeyTransition::Up(k) => (k, false),
            };
            if let Some(sc) = evdev_to_win_scancode(evdev) {
                let mut flags = KEYEVENTF_SCANCODE;
                if sc >= 0xe000 {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if !down {
                    flags |= KEYEVENTF_KEYUP;
                }
                inputs.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: sc & 0x00ff,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
        }

        if let Some((relative, x, y)) = diff.mouse_move {
            let now = Instant::now();
            if relative {
                // Never run position-drift yield in 3D relative mode: games
                // constantly re-center the cursor while pointer-locked.
                self.prev_cursor_before_inject = None;
                self.last_injected_cursor = None;
                self.last_inject_at = None;
                if x != 0 || y != 0 {
                    inputs.push(mouse_input(MOUSEEVENTF_MOVE, x as i32, y as i32, 0));
                }
            } else if self.check_host_mouse_yield(now) {
                if let Some((px, py)) = self.map_normalized_to_screen(x, y) {
                    let (vx, vy) = screen_to_virtual_desktop(px, py);
                    self.prev_cursor_before_inject = current_cursor_pos();
                    inputs.push(mouse_input(
                        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        vx,
                        vy,
                        0,
                    ));
                    self.last_injected_cursor = Some((px, py));
                    self.last_inject_at = Some(now);
                }
            }
        }

        for &mb in &diff.mouse_buttons {
            let (mask, down) = match mb {
                MouseButtonTransition::Down(m) => (m, true),
                MouseButtonTransition::Up(m) => (m, false),
            };
            let (flags, data) = match (mask, down) {
                (MOUSE_BTN_LEFT, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                (MOUSE_BTN_LEFT, false) => (MOUSEEVENTF_LEFTUP, 0),
                (MOUSE_BTN_RIGHT, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                (MOUSE_BTN_RIGHT, false) => (MOUSEEVENTF_RIGHTUP, 0),
                (MOUSE_BTN_MIDDLE, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                (MOUSE_BTN_MIDDLE, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                (MOUSE_BTN_X1, true) => (MOUSEEVENTF_XDOWN, XBUTTON1 as u32),
                (MOUSE_BTN_X1, false) => (MOUSEEVENTF_XUP, XBUTTON1 as u32),
                (MOUSE_BTN_X2, true) => (MOUSEEVENTF_XDOWN, XBUTTON2 as u32),
                (MOUSE_BTN_X2, false) => (MOUSEEVENTF_XUP, XBUTTON2 as u32),
                _ => continue,
            };
            inputs.push(mouse_input(flags, 0, 0, data));
        }

        if let Some((wx, wy)) = diff.wheel {
            if wy != 0 {
                inputs.push(mouse_input(MOUSEEVENTF_WHEEL, 0, 0, wy as i32 as u32));
            }
            if wx != 0 {
                inputs.push(mouse_input(MOUSEEVENTF_HWHEEL, 0, 0, wx as i32 as u32));
            }
        }

        if !inputs.is_empty() {
            let sent = unsafe {
                SendInput(&inputs, core::mem::size_of::<INPUT>() as i32)
            };
            if sent == 0 {
                let fg = unsafe { GetForegroundWindow() };
                if !fg.0.is_null() {
                    self.last_uipi_hwnd = Some(fg.0 as isize);
                    self.last_uipi_blocked = true;
                }
                let now = Instant::now();
                let should_log = self
                    .last_uipi_warn
                    .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(5));
                if should_log {
                    self.last_uipi_warn = Some(now);
                    log::warn!(
                        "[remote-input] SendInput returned 0 (blocked by UIPI / elevated target window?)"
                    );
                }
            }
        }
    }

    /// Returns `true` if remote mouse movement is allowed, or `false` if the
    /// host physically moved their own mouse within the last `HOST_MOUSE_YIELD`.
    fn check_host_mouse_yield(&mut self, now: Instant) -> bool {
        if let Some(until) = self.host_mouse_yield_until {
            if now < until {
                self.prev_cursor_before_inject = current_cursor_pos();
                self.last_injected_cursor = self.prev_cursor_before_inject;
                self.last_inject_at = None;
                return false;
            }
            self.host_mouse_yield_until = None;
        }
        // Only check cursor drift after the previous asynchronous `SendInput`
        // has had time to settle, and ignore positions still near the pre-inject
        // cursor so back-to-back jitter bursts never false-trigger a 500 ms freeze.
        if let (Some(last_at), Some((lx, ly)), Some((cx, cy))) = (
            self.last_inject_at,
            self.last_injected_cursor,
            current_cursor_pos(),
        ) {
            if now.duration_since(last_at) >= SEND_INPUT_SETTLE {
                let far_from_target =
                    (cx - lx).abs() > HOST_MOUSE_DRIFT_PX || (cy - ly).abs() > HOST_MOUSE_DRIFT_PX;
                let far_from_prev = self.prev_cursor_before_inject.is_none_or(|(px, py)| {
                    (cx - px).abs() > HOST_MOUSE_DRIFT_PX || (cy - py).abs() > HOST_MOUSE_DRIFT_PX
                });
                if far_from_target && far_from_prev {
                    self.host_mouse_yield_until = Some(now + HOST_MOUSE_YIELD);
                    self.prev_cursor_before_inject = Some((cx, cy));
                    self.last_injected_cursor = Some((cx, cy));
                    self.last_inject_at = None;
                    return false;
                }
            }
        }
        true
    }

    fn map_normalized_to_screen(&self, norm_x: i16, norm_y: i16) -> Option<(i32, i32)> {
        let rect = target_screen_rect(self.target)?;
        let w = (rect.right - rect.left).max(1) as f64;
        let h = (rect.bottom - rect.top).max(1) as f64;
        let fx = (norm_x.clamp(0, 32767) as f64) / 32767.0;
        let fy = (norm_y.clamp(0, 32767) as f64) / 32767.0;
        let px = rect.left + (fx * (w - 1.0)).round() as i32;
        let py = rect.top + (fy * (h - 1.0)).round() as i32;
        Some((px, py))
    }
}

fn mouse_input(
    flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
    dx: i32,
    dy: i32,
    mouse_data: u32,
) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn current_cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt).ok()? };
    Some((pt.x, pt.y))
}

fn screen_to_virtual_desktop(px: i32, py: i32) -> (i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        let nx = (((px - vx) as f64) * 65535.0 / ((vw - 1).max(1) as f64)).round() as i32;
        let ny = (((py - vy) as f64) * 65535.0 / ((vh - 1).max(1) as f64)).round() as i32;
        (nx.clamp(0, 65535), ny.clamp(0, 65535))
    }
}

fn target_screen_rect(target: Option<CaptureTarget>) -> Option<RECT> {
    unsafe {
        match target {
            Some(CaptureTarget::Window(raw_hwnd)) => {
                let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
                if !IsWindow(Some(hwnd)).as_bool() {
                    return None;
                }
                let mut rc = RECT::default();
                GetClientRect(hwnd, &mut rc).ok()?;
                let mut tl = POINT { x: rc.left, y: rc.top };
                let mut br = POINT { x: rc.right, y: rc.bottom };
                if !ClientToScreen(hwnd, &mut tl).as_bool() || !ClientToScreen(hwnd, &mut br).as_bool() {
                    return None;
                }
                Some(RECT {
                    left: tl.x,
                    top: tl.y,
                    right: br.x,
                    bottom: br.y,
                })
            }
            Some(CaptureTarget::Monitor(idx)) => monitor_rect_by_device_index(idx).or_else(primary_rect),
            None => primary_rect(),
        }
    }
}

fn primary_rect() -> Option<RECT> {
    unsafe {
        let w = GetSystemMetrics(SM_CXSCREEN);
        let h = GetSystemMetrics(SM_CYSCREEN);
        if w > 0 && h > 0 {
            Some(RECT { left: 0, top: 0, right: w, bottom: h })
        } else {
            None
        }
    }
}

fn monitor_rect_by_device_index(device_index: u32) -> Option<RECT> {
    unsafe {
        let mut dev = DISPLAY_DEVICEW {
            cb: core::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if !EnumDisplayDevicesW(PCWSTR::null(), device_index, &mut dev, 0).as_bool() {
            return None;
        }
        if (dev.StateFlags & DISPLAY_DEVICE_ACTIVE).0 == 0 {
            return None;
        }

        struct Search {
            want: [u16; 32],
            found: Option<RECT>,
        }
        unsafe extern "system" fn cb(
            hmon: HMONITOR,
            _: HDC,
            _: *mut RECT,
            lparam: windows::Win32::Foundation::LPARAM,
        ) -> BOOL {
            let state = &mut *(lparam.0 as *mut Search);
            let mut info = MONITORINFOEXW {
                monitorInfo: MONITORINFO {
                    cbSize: core::mem::size_of::<MONITORINFOEXW>() as u32,
                    ..Default::default()
                },
                szDevice: [0; 32],
            };
            if GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut MONITORINFO).as_bool()
                && wide_name_eq(&info.szDevice, &state.want)
            {
                state.found = Some(info.monitorInfo.rcMonitor);
                return BOOL(0);
            }
            BOOL(1)
        }

        let mut search = Search {
            want: dev.DeviceName,
            found: None,
        };
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(cb),
            windows::Win32::Foundation::LPARAM(&mut search as *mut Search as isize),
        );
        search.found
    }
}

const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

unsafe fn token_integrity_rid(token: HANDLE) -> Option<u32> {
    let mut needed: u32 = 0;
    let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed);
    if needed == 0 || needed > 4096 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    GetTokenInformation(
        token,
        TokenIntegrityLevel,
        Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
        needed,
        &mut needed,
    )
    .ok()?;
    let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
    if label.Label.Sid.0.is_null() {
        return None;
    }
    let count_ptr = GetSidSubAuthorityCount(label.Label.Sid);
    if count_ptr.is_null() || *count_ptr == 0 {
        return None;
    }
    let last_idx = (*count_ptr - 1) as u32;
    let rid_ptr = GetSidSubAuthority(label.Label.Sid, last_idx);
    if rid_ptr.is_null() {
        return None;
    }
    Some(*rid_ptr)
}

fn own_integrity_rid() -> u32 {
    static OWN_RID: OnceLock<u32> = OnceLock::new();
    *OWN_RID.get_or_init(|| unsafe {
        let mut raw_token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).is_err() {
            return SECURITY_MANDATORY_MEDIUM_RID;
        }
        let token = OwnedHandle(raw_token);
        token_integrity_rid(token.0).unwrap_or(SECURITY_MANDATORY_MEDIUM_RID)
    })
}

fn probe_hwnd_uipi_blocked(hwnd: HWND) -> Option<bool> {
    let mut pid: u32 = 0;
    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if tid == 0 || pid == 0 {
        return None;
    }
    if pid == std::process::id() {
        return Some(false);
    }
    let proc_handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => OwnedHandle(h),
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => return Some(true),
        Err(_) => return None,
    };
    let mut raw_token = HANDLE::default();
    if let Err(e) = unsafe { OpenProcessToken(proc_handle.0, TOKEN_QUERY, &mut raw_token) } {
        if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
            return Some(true);
        }
        return Some(false);
    }
    let token = OwnedHandle(raw_token);
    let fg_rid = unsafe { token_integrity_rid(token.0) }?;
    Some(fg_rid > own_integrity_rid())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_integrity_level_is_at_least_medium() {
        assert!(own_integrity_rid() >= SECURITY_MANDATORY_MEDIUM_RID);
    }
}
