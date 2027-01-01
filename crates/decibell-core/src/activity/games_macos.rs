//! macOS process & visible-window enumeration for automatic game detection and the
//! "Add Game" picker.
//!
//! Uses `libproc` (`proc_listpids` + `proc_pidinfo(PROC_PIDTBSDINFO)`) filtered to
//! `geteuid()` and caches per-PID metadata keyed by `(pid, start_key)` where
//! `start_key = (pbi_start_tvsec << 20) ^ pbi_start_tvusec`. `proc_pidpath` is
//! only called once when a new or recycled PID appears.
//!
//! For Settings → Activity's "Add Game" picker (`scan_with_windows`), combines
//! `NSWorkspace.runningApplications` (`NSApplicationActivationPolicyRegular`, also
//! supplying `localizedName`) with `CGWindowListCopyWindowInfo` (reading only
//! `kCGWindowOwnerPID`, `kCGWindowLayer`, `kCGWindowBounds`, and `kCGWindowAlpha` —
//! NEVER `kCGWindowName`, so zero Screen Recording TCC prompts are triggered).

#![cfg(target_os = "macos")]

use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_void, CStr};
use std::path::Path;

use super::games::ProcessInfo;
use super::games_db::normalize_exe_key;

extern "C" {
    fn decibell_macos_list_user_pids(
        cb: extern "C" fn(ctx: *mut c_void, pid: u32, start_key: u64),
        ctx: *mut c_void,
    );
    fn decibell_macos_pid_path(pid: u32, buf: *mut c_char, cap: usize) -> usize;
    fn decibell_macos_list_visible_apps(
        cb: extern "C" fn(
            ctx: *mut c_void,
            pid: u32,
            localized_name: *const c_char,
            has_visible_window: bool,
        ),
        ctx: *mut c_void,
    );
}

#[derive(Default)]
pub struct ProcessScanner {
    cache: HashMap<u32, (u64 /*start_key*/, ProcessInfo)>,
}

impl ProcessScanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn scan(&mut self) -> Vec<ProcessInfo> {
        let mut live: Vec<(u32, u64)> = Vec::new();
        extern "C" fn collect_pid(ctx: *mut c_void, pid: u32, start_key: u64) {
            let out = unsafe { &mut *(ctx as *mut Vec<(u32, u64)>) };
            out.push((pid, start_key));
        }
        unsafe {
            decibell_macos_list_user_pids(collect_pid, (&mut live as *mut Vec<(u32, u64)>).cast());
        }

        let mut seen = HashSet::with_capacity(live.len());
        for (pid, start_key) in live {
            seen.insert(pid);
            let cached_hit = self
                .cache
                .get(&pid)
                .is_some_and(|(cached_key, _)| *cached_key == start_key);
            if cached_hit {
                continue;
            }
            if let Some(exe_path) = query_pid_path(pid) {
                let exe_key = normalize_exe_key(&exe_path);
                let display_hint = display_hint_from_path(&exe_path);
                self.cache.insert(
                    pid,
                    (
                        start_key,
                        ProcessInfo {
                            pid,
                            exe_key,
                            exe_path,
                            display_hint,
                            steam_app_id: None,
                            has_visible_window: false,
                        },
                    ),
                );
            }
        }

        self.cache.retain(|pid, _| seen.contains(pid));
        self.cache.values().map(|(_, info)| info.clone()).collect()
    }

    /// Scan running processes and mark regular GUI apps / visible layer-0 window owners
    /// (with their `NSRunningApplication.localizedName` when available) for the "Add Game" picker.
    pub fn scan_with_windows(&mut self) -> Vec<ProcessInfo> {
        let visible = list_visible_apps();
        let mut procs = self.scan();
        for p in &mut procs {
            if let Some((has_win, localized)) = visible.get(&p.pid) {
                p.has_visible_window = *has_win;
                if !localized.trim().is_empty() {
                    p.display_hint = localized.trim().to_string();
                }
            } else {
                p.has_visible_window = false;
            }
        }
        procs
    }
}

fn query_pid_path(pid: u32) -> Option<String> {
    let mut buf = [0u8; 4096];
    let len = unsafe {
        decibell_macos_pid_path(pid, buf.as_mut_ptr().cast::<c_char>(), buf.len())
    };
    if len == 0 {
        return None;
    }
    let slice = &buf[..len.min(buf.len())];
    let s = String::from_utf8_lossy(slice).into_owned();
    (!s.is_empty()).then_some(s)
}

fn list_visible_apps() -> HashMap<u32, (bool, String)> {
    let mut map: HashMap<u32, (bool, String)> = HashMap::new();
    extern "C" fn collect_app(
        ctx: *mut c_void,
        pid: u32,
        localized_name: *const c_char,
        has_visible_window: bool,
    ) {
        let out = unsafe { &mut *(ctx as *mut HashMap<u32, (bool, String)>) };
        let name = if localized_name.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(localized_name) }
                .to_string_lossy()
                .into_owned()
        };
        out.entry(pid)
            .and_modify(|(vis, prev)| {
                *vis |= has_visible_window;
                if prev.is_empty() && !name.is_empty() {
                    *prev = name.clone();
                }
            })
            .or_insert((has_visible_window, name));
    }
    unsafe {
        decibell_macos_list_visible_apps(
            collect_app,
            (&mut map as *mut HashMap<u32, (bool, String)>).cast(),
        );
    }
    map
}

fn display_hint_from_path(exe_path: &str) -> String {
    let mut bundle_stem: Option<&str> = None;
    for ancestor in Path::new(exe_path).ancestors() {
        let is_app = ancestor
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"));
        if !is_app {
            continue;
        }
        if let Some(stem) = ancestor
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.trim().is_empty())
        {
            bundle_stem = Some(stem);
        }
    }
    if let Some(stem) = bundle_stem {
        return stem.to_string();
    }
    exe_path
        .rsplit('/')
        .next()
        .unwrap_or(exe_path)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanner_finds_current_process_and_caches_it() {
        let mut scanner = ProcessScanner::new();
        let my_pid = std::process::id();
        let first = scanner.scan();
        let me = first.iter().find(|p| p.pid == my_pid).expect("self pid present");
        assert!(!me.exe_path.is_empty());
        assert!(!me.exe_key.is_empty());

        // Second scan reuses the cached entry cleanly.
        let second = scanner.scan();
        let me2 = second.iter().find(|p| p.pid == my_pid).expect("self pid still present");
        assert_eq!(me.exe_path, me2.exe_path);
        assert_eq!(me.exe_key, me2.exe_key);
    }

    #[test]
    fn derives_display_hint_from_app_bundle_or_basename() {
        assert_eq!(
            display_hint_from_path("/Applications/Baldur's Gate 3.app/Contents/MacOS/Baldur's Gate 3"),
            "Baldur's Gate 3"
        );
        assert_eq!(display_hint_from_path("/usr/local/bin/factorio"), "factorio");
    }
}
