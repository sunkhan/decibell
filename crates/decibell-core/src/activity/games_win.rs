//! Windows process enumeration for automatic game detection and the "Add Game" picker.
//!
//! Uses `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)` + a PID cache so
//! `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `QueryFullProcessImageNameW`
//! is only called once per newly spawned PID (zero repeated handle opens for steady processes).
//! Never reads window titles, UI Automation trees, or keyboard input.

#![cfg(target_os = "windows")]

use std::collections::{HashMap, HashSet};

use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowThreadProcessId, IsWindowVisible, GWL_EXSTYLE, GW_OWNER, WS_EX_TOOLWINDOW,
};

use super::games::ProcessInfo;
use super::games_db::normalize_exe_key;

#[derive(Default)]
pub struct ProcessScanner {
    cache: HashMap<u32, ProcessInfo>,
}

impl ProcessScanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn scan(&mut self) -> Vec<ProcessInfo> {
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        let Ok(snap) = snap else {
            return Vec::new();
        };
        struct HandleGuard(HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let _guard = HandleGuard(snap);

        let mut seen = HashSet::new();
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        let mut ok = unsafe { Process32FirstW(snap, &mut entry).is_ok() };
        while ok {
            let pid = entry.th32ProcessID;
            if pid > 4 {
                seen.insert(pid);
                let exe_name = utf16_nul_to_string(&entry.szExeFile);
                let exe_key = normalize_exe_key(&exe_name);
                // Re-query only if PID is unseen or recycled under a different image name.
                let needs_query = match self.cache.get(&pid) {
                    Some(prev) => prev.exe_key != exe_key,
                    None => true,
                };
                if needs_query {
                    let exe_path = query_full_image_path(pid).unwrap_or_else(|| exe_name.clone());
                    let display_hint = exe_name
                        .strip_suffix(".exe")
                        .or_else(|| exe_name.strip_suffix(".EXE"))
                        .unwrap_or(&exe_name)
                        .to_string();
                    self.cache.insert(
                        pid,
                        ProcessInfo {
                            pid,
                            exe_key,
                            exe_path,
                            display_hint,
                            steam_app_id: None,
                            has_visible_window: false,
                        },
                    );
                }
            }
            ok = unsafe { Process32NextW(snap, &mut entry).is_ok() };
        }

        self.cache.retain(|pid, _| seen.contains(pid));
        self.cache.values().cloned().collect()
    }

    /// Scan running processes and mark which PIDs currently own a visible top-level
    /// desktop window (used by Settings → Activity's "Add Game" picker so background
    /// services and OS daemons are excluded).
    pub fn scan_with_windows(&mut self) -> Vec<ProcessInfo> {
        let visible_pids = visible_window_pids();
        let mut procs = self.scan();
        for p in &mut procs {
            p.has_visible_window = visible_pids.contains(&p.pid);
        }
        procs
    }
}

/// Collect PIDs that own at least one visible, unowned, non-toolwindow, non-empty
/// top-level window. Only checks `GetWindowTextLengthW > 0` — never reads title text.
fn visible_window_pids() -> HashSet<u32> {
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        if let Ok(owner) = unsafe { GetWindow(hwnd, GW_OWNER) } {
            if !owner.is_invalid() {
                return BOOL(1);
            }
        }
        let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) };
        if (ex_style & WS_EX_TOOLWINDOW.0 as i32) != 0 {
            return BOOL(1);
        }
        if unsafe { GetWindowTextLengthW(hwnd) } <= 0 {
            return BOOL(1);
        }
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err()
            || rect.right <= rect.left
            || rect.bottom <= rect.top
        {
            return BOOL(1);
        }
        let mut pid: u32 = 0;
        let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid > 4 {
            let set = unsafe { &mut *(lparam.0 as *mut HashSet<u32>) };
            set.insert(pid);
        }
        BOOL(1)
    }

    let mut pids = HashSet::new();
    let _ = unsafe { EnumWindows(Some(enum_cb), LPARAM(&mut pids as *mut HashSet<u32> as isize)) };
    pids
}

fn utf16_nul_to_string(slice: &[u16]) -> String {
    let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..len])
}

fn query_full_image_path(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    struct Guard(HANDLE);
    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let _g = Guard(handle);

    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_FORMAT(0), PWSTR(buf.as_mut_ptr()), &mut len)
            .is_ok()
    };
    if !ok || len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}
