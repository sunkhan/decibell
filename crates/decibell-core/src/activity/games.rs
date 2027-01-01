//! Automatic game detector combining:
//!   1. User `registered_games` overrides (custom Add / Rename / Hide)
//!   2. Steam `libraryfolders.vdf` + `appmanifest_*.acf` (cached by mtime)
//!   3. Bundled popular PC games database (`games_db`)
//!
//! Runs a lightweight 5-second PID-cached scan ONLY while enabled and visible.

use std::collections::HashMap;

use crate::config::RegisteredGame;
use crate::net::proto::{ActivityType, UserActivity};

use super::games_db::{is_ignored_helper_exe, is_ignored_picker_app, lookup_known_game, normalize_exe_key};
use super::steam::SteamIndex;
use super::{now_unix_secs, RunningApp};

#[cfg(target_os = "windows")]
use super::games_win::ProcessScanner;
#[cfg(target_os = "linux")]
use super::games_linux::ProcessScanner;
#[cfg(target_os = "macos")]
use super::games_macos::ProcessScanner;

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
#[derive(Default)]
struct ProcessScanner;
#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
impl ProcessScanner {
    fn new() -> Self {
        Self
    }
    fn scan(&mut self) -> Vec<ProcessInfo> {
        Vec::new()
    }
    fn scan_with_windows(&mut self) -> Vec<ProcessInfo> {
        Vec::new()
    }
}

/// Snapshot of one running process owned by the current user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub exe_key: String,
    pub exe_path: String,
    pub display_hint: String,
    pub steam_app_id: Option<u32>,
    /// True when this PID owns a visible top-level desktop window (Windows) or runs
    /// inside a graphical session outside system helper paths (Linux).
    pub has_visible_window: bool,
}

/// Result of matching a single process against overrides, Steam, and the curated DB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedGame {
    pub exe_key: String,
    pub exe_path: String,
    pub name: String,
    pub app_id: String,
    pub steam_app_id: Option<u32>,
}

/// Stateful detector that preserves `started_at` across scans for the same running game
/// and caches extracted game icons so each game's icon is read at most once.
pub struct GameDetector {
    scanner: ProcessScanner,
    steam: SteamIndex,
    current: Option<(DetectedGame, i64)>,
    icon_cache: HashMap<String, Option<Vec<u8>>>,
}

impl Default for GameDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl GameDetector {
    pub fn new() -> Self {
        Self {
            scanner: ProcessScanner::new(),
            steam: SteamIndex::new(),
            current: None,
            icon_cache: HashMap::new(),
        }
    }

    /// Scan running processes and return the highest-priority detected game as a `UserActivity`.
    pub fn poll(&mut self, registered: &[RegisteredGame]) -> Option<UserActivity> {
        self.steam.refresh_if_needed();
        let procs = self.scanner.scan();
        let detected = pick_best_game(&procs, registered, &self.steam);
        match detected {
            Some(game) => {
                let started_at = match &self.current {
                    Some((prev, started)) if prev.exe_key == game.exe_key && prev.name == game.name => {
                        *started
                    }
                    _ => now_unix_secs(),
                };
                let icon = self.cached_icon(&game);
                self.current = Some((game.clone(), started_at));
                Some(UserActivity {
                    r#type: ActivityType::ActivityPlaying as i32,
                    name: game.name,
                    details: String::new(),
                    state: String::new(),
                    started_at,
                    ends_at: 0,
                    large_text: String::new(),
                    app_id: game.app_id,
                    icon,
                })
            }
            None => {
                self.current = None;
                None
            }
        }
    }

    fn cached_icon(&mut self, game: &DetectedGame) -> Vec<u8> {
        let cache_key = if !game.exe_path.is_empty() {
            game.exe_path.clone()
        } else {
            game.app_id.clone()
        };
        if let Some(cached) = self.icon_cache.get(&cache_key) {
            return cached.clone().unwrap_or_default();
        }
        let extracted = super::icon::extract_game_icon(
            &game.exe_path,
            &game.exe_key,
            game.steam_app_id,
            self.steam.roots(),
        );
        if self.icon_cache.len() >= 32 {
            self.icon_cache.clear();
        }
        let out = extracted.clone().unwrap_or_default();
        self.icon_cache.insert(cache_key, extracted);
        out
    }

    pub fn clear(&mut self) {
        self.current = None;
    }
}

/// One-shot list of user-facing running applications for Settings → Activity's "Add Game" picker.
/// Only includes processes that own a visible top-level desktop window or are already
/// auto-detected as a game, excluding OS shell/system chrome and background services.
pub fn list_running_apps(registered: &[RegisteredGame]) -> Vec<RunningApp> {
    let mut scanner = ProcessScanner::new();
    let mut steam = SteamIndex::new();
    steam.refresh_if_needed();
    let procs = scanner.scan_with_windows();
    filter_running_apps(&procs, registered, &steam)
}

/// Pure aggregation + filtering for the "Add Game" picker: merges multi-process apps
/// (like Chromium/Electron/games with helper processes) by `exe_key`, keeping an app
/// only if at least one of its PIDs owns a visible window or matches a known/Steam game.
pub fn filter_running_apps(
    procs: &[ProcessInfo],
    registered: &[RegisteredGame],
    steam: &SteamIndex,
) -> Vec<RunningApp> {
    struct Entry<'a> {
        proc: &'a ProcessInfo,
        has_window: bool,
        detected: Option<DetectedGame>,
    }

    let mut by_key: HashMap<&str, Entry<'_>> = HashMap::new();
    for p in procs {
        if p.exe_key.is_empty() || is_ignored_picker_app(&p.exe_key) {
            continue;
        }
        let detected = match_process(p, registered, steam);
        by_key
            .entry(p.exe_key.as_str())
            .and_modify(|e| {
                e.has_window |= p.has_visible_window;
                if e.detected.is_none() && detected.is_some() {
                    e.detected = detected.clone();
                }
                if p.has_visible_window && !e.proc.has_visible_window {
                    e.proc = p;
                }
            })
            .or_insert(Entry {
                proc: p,
                has_window: p.has_visible_window,
                detected,
            });
    }

    let mut apps: Vec<RunningApp> = by_key
        .into_values()
        .filter(|e| e.has_window || e.detected.is_some())
        .map(|e| {
            let display_name = e
                .detected
                .as_ref()
                .map(|d| d.name.clone())
                .or_else(|| lookup_known_game(&e.proc.exe_key).map(str::to_string))
                .unwrap_or_else(|| prettify_exe_hint(&e.proc.display_hint));
            RunningApp {
                exe_key: e.proc.exe_key.clone(),
                display_name,
                exe_path: e.proc.exe_path.clone(),
                already_detected: e.detected.is_some(),
            }
        })
        .collect();

    apps.sort_by(|a, b| {
        b.already_detected
            .cmp(&a.already_detected)
            .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
    });
    apps
}

fn prettify_exe_hint(hint: &str) -> String {
    let trimmed = hint.trim();
    if trimmed.is_empty() {
        return "Application".to_string();
    }
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {
            format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
        }
        _ => trimmed.to_string(),
    }
}

/// Match a single process against:
///   1. `registered_games` (custom Add / Rename / Hide)
///   2. Steam library (`SteamAppId` env or installdir path prefix)
///   3. Bundled `games_db`
pub fn match_process(
    p: &ProcessInfo,
    registered: &[RegisteredGame],
    steam: &SteamIndex,
) -> Option<DetectedGame> {
    if p.exe_key.is_empty() || is_ignored_helper_exe(&p.exe_key) {
        return None;
    }

    let steam_game = p
        .steam_app_id
        .and_then(|id| steam.find_by_app_id(id))
        .or_else(|| steam.find_by_exe_path(&p.exe_path));
    let steam_app_id = steam_game.map(|sg| sg.app_id).or(p.steam_app_id);

    // 1. User override (hidden suppresses everything; visible wins with user's display name).
    if let Some(reg) = registered
        .iter()
        .find(|g| normalize_exe_key(&g.exe_key) == p.exe_key)
    {
        if reg.hidden {
            return None;
        }
        let name = reg.display_name.trim();
        if !name.is_empty() {
            let base_id = format!("custom:{}", p.exe_key);
            return Some(DetectedGame {
                exe_key: p.exe_key.clone(),
                exe_path: p.exe_path.clone(),
                name: name.to_string(),
                app_id: encode_icon_tag(&base_id, &reg.icon),
                steam_app_id,
            });
        }
    }

    // 2. Steam game by env var (`SteamAppId` / `STEAM_COMPAT_APP_ID`) or install path.
    if let Some(sg) = steam_game {
        return Some(DetectedGame {
            exe_key: p.exe_key.clone(),
            exe_path: p.exe_path.clone(),
            name: sg.name.clone(),
            app_id: format!("steam:{}", sg.app_id),
            steam_app_id: Some(sg.app_id),
        });
    }

    // 3. Curated static games database.
    if let Some(known) = lookup_known_game(&p.exe_key) {
        return Some(DetectedGame {
            exe_key: p.exe_key.clone(),
            exe_path: p.exe_path.clone(),
            name: known.to_string(),
            app_id: format!("db:{}", p.exe_key),
            steam_app_id,
        });
    }

    None
}

/// Append a compact `|icon=<kind>` tag to `base_id` (capped at 64 chars to fit Central's `app_id` limit)
/// when the user picked a non-default glyph for a registered app.
pub fn encode_icon_tag(base_id: &str, icon: &str) -> String {
    let tag = match icon.trim().to_ascii_lowercase().as_str() {
        "app" => "app",
        "code" => "code",
        "creative" => "creative",
        "music" => "music",
        _ => return base_id.chars().take(64).collect(),
    };
    let suffix = format!("|icon={tag}");
    let max_base = 64usize.saturating_sub(suffix.len());
    let truncated: String = base_id.chars().take(max_base).collect();
    format!("{truncated}{suffix}")
}

/// Pick the best detected game across all running processes (user-registered > Steam > DB).
pub fn pick_best_game(
    procs: &[ProcessInfo],
    registered: &[RegisteredGame],
    steam: &SteamIndex,
) -> Option<DetectedGame> {
    let mut best: Option<(u8, DetectedGame)> = None;
    for p in procs {
        let Some(hit) = match_process(p, registered, steam) else {
            continue;
        };
        let rank = if hit.app_id.starts_with("custom:") {
            3
        } else if hit.app_id.starts_with("steam:") {
            2
        } else {
            1
        };
        if best.as_ref().is_none_or(|(r, _)| rank > *r) {
            best = Some((rank, hit));
        }
    }
    best.map(|(_, g)| g)
}

/// Parse NUL-separated `/proc/<pid>/environ` bytes for `SteamAppId=` or `STEAM_COMPAT_APP_ID=`.
pub fn extract_steam_app_id_from_environ(environ: &[u8]) -> Option<u32> {
    for entry in environ.split(|&b| b == 0) {
        let Ok(s) = std::str::from_utf8(entry) else {
            continue;
        };
        for prefix in ["SteamAppId=", "STEAM_COMPAT_APP_ID=", "SteamGameId="] {
            if let Some(val) = s.strip_prefix(prefix) {
                if let Ok(id) = val.trim().parse::<u32>() {
                    if id > 0 {
                        return Some(id);
                    }
                }
            }
        }
    }
    None
}

/// Parse NUL-separated `/proc/<pid>/cmdline` bytes to extract a Windows `.exe` path
/// executed under Wine / Proton (e.g. `Z:\home\user\.local\share\Steam\...\eldenring.exe`).
pub fn extract_wine_exe_from_cmdline(cmdline: &[u8]) -> Option<String> {
    for arg in cmdline.split(|&b| b == 0) {
        let Ok(s) = std::str::from_utf8(arg) else {
            continue;
        };
        let trimmed = s.trim().trim_matches('"');
        if trimmed.to_ascii_lowercase().ends_with(".exe") {
            let key = normalize_exe_key(trimmed);
            if !is_ignored_helper_exe(&key) {
                // Convert Wine `Z:\...` drive paths back to Linux `/...` so Steam prefix matching works!
                if let Some(rest) = trimmed
                    .strip_prefix("Z:\\")
                    .or_else(|| trimmed.strip_prefix("z:\\"))
                    .or_else(|| trimmed.strip_prefix("Z:/"))
                    .or_else(|| trimmed.strip_prefix("z:/"))
                {
                    return Some(format!("/{}", rest.replace('\\', "/")));
                }
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_info(exe: &str, path: &str, steam_app_id: Option<u32>) -> ProcessInfo {
        ProcessInfo {
            pid: 100,
            exe_key: normalize_exe_key(exe),
            exe_path: path.to_string(),
            display_hint: exe.to_string(),
            steam_app_id,
            has_visible_window: false,
        }
    }

    #[test]
    fn picker_keeps_only_visible_desktop_apps_and_detected_games() {
        let steam = SteamIndex::new();
        let mut chrome_bg = proc_info("chrome.exe", r"C:\Program Files\Google\Chrome\chrome.exe", None);
        chrome_bg.pid = 10;
        chrome_bg.has_visible_window = false;
        let mut chrome_ui = proc_info("chrome.exe", r"C:\Program Files\Google\Chrome\chrome.exe", None);
        chrome_ui.pid = 11;
        chrome_ui.has_visible_window = true;

        let mut daemon = proc_info("some_service.exe", r"C:\Windows\System32\some_service.exe", None);
        daemon.pid = 12;
        daemon.has_visible_window = false;

        let mut shell_ui = proc_info("SystemSettings.exe", r"C:\Windows\ImmersiveControlPanel\SystemSettings.exe", None);
        shell_ui.pid = 13;
        shell_ui.has_visible_window = true;

        let mut game = proc_info("dota2.exe", r"C:\Games\dota2.exe", None);
        game.pid = 14;
        game.has_visible_window = false;

        let apps = filter_running_apps(&[chrome_bg, chrome_ui, daemon, shell_ui, game], &[], &steam);
        let keys: Vec<&str> = apps.iter().map(|a| a.exe_key.as_str()).collect();
        assert_eq!(keys, vec!["dota2", "chrome"]);
        assert!(apps[0].already_detected);
        assert!(!apps[1].already_detected);
    }

    #[test]
    fn registered_override_renames_and_hides_games() {
        let steam = SteamIndex::new();
        let p = proc_info("eldenring.exe", r"D:\Games\eldenring.exe", None);

        // Without overrides, bundled DB detects it.
        let hit = match_process(&p, &[], &steam).expect("detected from DB");
        assert_eq!(hit.name, "ELDEN RING");

        // Renamed via RegisteredGame with a custom software icon.
        let renamed = vec![RegisteredGame {
            exe_key: "eldenring".into(),
            display_name: "Shadow of the Erdtree".into(),
            hidden: false,
            icon: "code".into(),
        }];
        let hit = match_process(&p, &renamed, &steam).expect("detected with custom name");
        assert_eq!(hit.name, "Shadow of the Erdtree");
        assert_eq!(hit.app_id, "custom:eldenring|icon=code");

        // Hidden via RegisteredGame suppresses detection completely.
        let hidden = vec![RegisteredGame {
            exe_key: "eldenring".into(),
            display_name: "ELDEN RING".into(),
            hidden: true,
            icon: String::new(),
        }];
        assert!(match_process(&p, &hidden, &steam).is_none());
    }

    #[test]
    fn extracts_steam_app_id_and_wine_exe_from_linux_proc() {
        let env = b"HOME=/home/user\0STEAM_COMPAT_APP_ID=1245620\0PATH=/usr/bin\0";
        assert_eq!(extract_steam_app_id_from_environ(env), Some(1245620));

        let cmd = b"Z:\\home\\user\\.local\\share\\Steam\\steamapps\\common\\ELDEN RING\\Game\\eldenring.exe\0-fullscreen\0";
        assert_eq!(
            extract_wine_exe_from_cmdline(cmd).as_deref(),
            Some("/home/user/.local/share/Steam/steamapps/common/ELDEN RING/Game/eldenring.exe")
        );
    }
}
