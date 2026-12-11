//! Linux `/proc` process enumeration for automatic game detection and the "Add Game" picker.
//!
//! Filters `/proc/<pid>` to the current UID (`geteuid()`), caches per-PID info so
//! `/proc/<pid>/exe`, `/proc/<pid>/cmdline`, and `/proc/<pid>/environ` are only read
//! when a new PID appears, and inspects `SteamAppId` / `STEAM_COMPAT_APP_ID` plus
//! Wine/Proton `.exe` arguments for native Steam, Proton, Lutris, and Heroic games.

#![cfg(target_os = "linux")]

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::games::{extract_steam_app_id_from_environ, extract_wine_exe_from_cmdline, ProcessInfo};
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
        let my_uid = unsafe { libc::geteuid() };
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };

        let mut seen = HashSet::new();
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(pid_str) = file_name.to_str() else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };
            let path = entry.path();
            // Only inspect processes owned by our own user.
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if meta.uid() != my_uid {
                continue;
            }

            seen.insert(pid);
            if self.cache.contains_key(&pid) {
                continue;
            }

            if let Some(info) = inspect_linux_pid(pid, &path) {
                self.cache.insert(pid, info);
            }
        }

        self.cache.retain(|pid, _| seen.contains(pid));
        self.cache.values().cloned().collect()
    }

    pub fn scan_with_windows(&mut self) -> Vec<ProcessInfo> {
        self.scan()
    }
}

fn inspect_linux_pid(pid: u32, proc_dir: &Path) -> Option<ProcessInfo> {
    let exe_path = std::fs::read_link(proc_dir.join("exe"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cmdline_bytes = std::fs::read(proc_dir.join("cmdline")).unwrap_or_default();
    let environ_bytes = std::fs::read(proc_dir.join("environ")).unwrap_or_default();

    let steam_app_id = extract_steam_app_id_from_environ(&environ_bytes);
    let wine_exe = extract_wine_exe_from_cmdline(&cmdline_bytes);

    let effective_path = wine_exe.clone().unwrap_or_else(|| {
        if !exe_path.is_empty() {
            exe_path.clone()
        } else {
            std::fs::read_to_string(proc_dir.join("comm"))
                .unwrap_or_default()
                .trim()
                .to_string()
        }
    });

    if effective_path.is_empty() {
        return None;
    }

    let base_name = effective_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&effective_path);
    let display_hint = base_name
        .strip_suffix(".exe")
        .or_else(|| base_name.strip_suffix(".EXE"))
        .unwrap_or(base_name)
        .to_string();
    let exe_key = normalize_exe_key(&effective_path);

    let has_display = environ_bytes.split(|&b| b == 0).any(|entry| {
        entry.starts_with(b"DISPLAY=") || entry.starts_with(b"WAYLAND_DISPLAY=")
    });
    let is_system_helper_path = exe_path.starts_with("/usr/libexec/")
        || exe_path.starts_with("/usr/lib/systemd/")
        || exe_path.starts_with("/lib/systemd/")
        || exe_path.starts_with("/usr/lib/xdg-")
        || exe_path.starts_with("/usr/lib/gvfs")
        || exe_path.starts_with("/usr/lib/at-spi");

    Some(ProcessInfo {
        pid,
        exe_key,
        exe_path: effective_path,
        display_hint,
        steam_app_id,
        has_visible_window: has_display && !is_system_helper_path,
    })
}
