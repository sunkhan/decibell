//! Steam library discovery (`libraryfolders.vdf` + `appmanifest_<appid>.acf`).
//!
//! Pure-Rust VDF/ACF parser with zero external crates. Refreshes its cached
//! game table only when `libraryfolders.vdf` or a `steamapps/` directory mtime
//! changes, so steady-state process matching does zero filesystem reads.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// One installed Steam game discovered from `appmanifest_<appid>.acf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamGame {
    pub app_id: u32,
    pub name: String,
    /// Full canonical-ish lowercase path prefix of `<library>/steamapps/common/<installdir>/`
    /// with forward slashes, for fast prefix matching on both Windows and Linux.
    pub install_prefix: String,
    /// Original-case filesystem path to `<library>/steamapps/common/<installdir>`,
    /// or empty if `install_dir` is empty. Needed on case-sensitive filesystems (Linux).
    pub install_path: PathBuf,
    pub install_dir: String,
}

/// Cached index of installed Steam games across all Steam libraries.
#[derive(Default)]
pub struct SteamIndex {
    roots: Vec<PathBuf>,
    mtimes: HashMap<PathBuf, Option<SystemTime>>,
    by_app_id: HashMap<u32, SteamGame>,
    games: Vec<SteamGame>,
    initialized: bool,
}

impl SteamIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Refresh the index if not initialized yet or if any watched file/dir mtime changed.
    pub fn refresh_if_needed(&mut self) {
        if !self.initialized {
            self.roots = discover_steam_roots();
            self.initialized = true;
            self.rebuild();
            return;
        }
        let changed = self.mtimes.iter().any(|(path, prev)| file_mtime(path) != *prev);
        if changed {
            self.rebuild();
        }
    }

    /// Discovered Steam installation roots (for local `appcache/librarycache` icon lookup).
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Lookup a Steam game by `SteamAppId` / `STEAM_COMPAT_APP_ID`.
    pub fn find_by_app_id(&self, app_id: u32) -> Option<&SteamGame> {
        self.by_app_id.get(&app_id)
    }

    /// Lookup a Steam game whose install directory contains `exe_path`.
    pub fn find_by_exe_path(&self, exe_path: &str) -> Option<&SteamGame> {
        if exe_path.is_empty() || self.games.is_empty() {
            return None;
        }
        let norm = normalize_path_for_prefix(exe_path);
        self.games
            .iter()
            .filter(|g| !g.install_prefix.is_empty() && norm.starts_with(&g.install_prefix))
            // Longest prefix wins if one installdir is somehow nested.
            .max_by_key(|g| g.install_prefix.len())
    }

    fn rebuild(&mut self) {
        self.mtimes.clear();
        self.by_app_id.clear();
        self.games.clear();

        let mut libraries: Vec<PathBuf> = Vec::new();
        for root in &self.roots {
            if !root.exists() {
                continue;
            }
            push_unique_path(&mut libraries, root.clone());
            let vdf_path = root.join("steamapps").join("libraryfolders.vdf");
            self.mtimes.insert(vdf_path.clone(), file_mtime(&vdf_path));
            if let Ok(content) = std::fs::read_to_string(&vdf_path) {
                for lib in parse_library_folders(&content) {
                    push_unique_path(&mut libraries, lib);
                }
            }
        }

        for lib in libraries {
            let steamapps = lib.join("steamapps");
            self.mtimes.insert(steamapps.clone(), file_mtime(&steamapps));
            let Ok(entries) = std::fs::read_dir(&steamapps) else {
                continue;
            };
            let common_dir = steamapps.join("common");
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if !name_str.starts_with("appmanifest_") || !name_str.ends_with(".acf") {
                    continue;
                }
                let Ok(content) = std::fs::read_to_string(entry.path()) else {
                    continue;
                };
                if let Some(game) = parse_app_manifest(&content, &common_dir) {
                    if !is_steam_tool_or_runtime(game.app_id, &game.name) {
                        self.by_app_id.insert(game.app_id, game.clone());
                        self.games.push(game);
                    }
                }
            }
        }
    }
}

fn push_unique_path(list: &mut Vec<PathBuf>, p: PathBuf) {
    let key = normalize_path_for_prefix(&p.to_string_lossy());
    if !list.iter().any(|existing| normalize_path_for_prefix(&existing.to_string_lossy()) == key) {
        list.push(p);
    }
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

pub fn normalize_path_for_prefix(path: &str) -> String {
    let mut s = path.replace('\\', "/").to_lowercase();
    if let Some(stripped) = s.strip_prefix("//?/") {
        s = stripped.to_string();
    }
    s
}

/// Steam redistributables, Proton runtimes, SteamVR/Steamworks tools that are NOT games.
fn is_steam_tool_or_runtime(app_id: u32, name: &str) -> bool {
    // Steamworks Common Redistributables, Steam Linux Runtimes, Proton versions.
    if matches!(app_id, 228980 | 1070560 | 1391110 | 1628350 | 1493710 | 1887720 | 2348590 | 2805730) {
        return true;
    }
    let lower = name.to_lowercase();
    lower.starts_with("proton ")
        || lower.starts_with("steam linux runtime")
        || lower == "steamworks common redistributables"
        || lower == "steamvr"
        || lower == "wallpaper engine"
        || lower.starts_with("lossless scaling")
}

/// Discover default Steam installation roots on Windows, Linux, and macOS.
fn discover_steam_roots() -> Vec<PathBuf> {
    #[cfg_attr(
        not(any(target_os = "windows", target_os = "linux", target_os = "macos")),
        allow(unused_mut)
    )]
    let mut roots = Vec::new();
    #[cfg(target_os = "windows")]
    {
        if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
            roots.push(PathBuf::from(pf86).join("Steam"));
        }
        if let Ok(pf) = std::env::var("ProgramFiles") {
            roots.push(PathBuf::from(pf).join("Steam"));
        }
        roots.push(PathBuf::from(r"C:\Steam"));
        roots.push(PathBuf::from(r"D:\Steam"));
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(xdg_home) = std::env::var("XDG_DATA_HOME") {
            if !xdg_home.trim().is_empty() {
                roots.push(PathBuf::from(xdg_home).join("Steam"));
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let home = PathBuf::from(home);
            roots.push(home.join(".local/share/Steam"));
            roots.push(home.join(".steam/steam"));
            roots.push(home.join(".steam/root"));
            roots.push(home.join(".steam/debian-installation"));
            // Flatpak Steam
            roots.push(home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"));
            // Snap Steam
            roots.push(home.join("snap/steam/common/.local/share/Steam"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            roots.push(PathBuf::from(home).join("Library/Application Support/Steam"));
        }
    }
    roots
}

/// Parse Valve KeyValues (`libraryfolders.vdf`) to extract every library folder path.
/// Handles both modern `"path" "..."` entries and legacy `"1" "D:\\SteamLibrary"` entries.
pub fn parse_library_folders(vdf: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in vdf.lines() {
        let Some((key, val)) = parse_kv_line(line) else {
            continue;
        };
        let is_modern = key.eq_ignore_ascii_case("path");
        let is_legacy = key.chars().all(|c| c.is_ascii_digit())
            && !key.is_empty()
            && (val.contains('/') || val.contains('\\'));
        if is_modern || is_legacy {
            let unescaped = unescape_vdf(&val);
            if !unescaped.is_empty() {
                push_unique_path(&mut paths, PathBuf::from(unescaped));
            }
        }
    }
    paths
}

/// Parse an `appmanifest_<appid>.acf` file into a [`SteamGame`].
pub fn parse_app_manifest(acf: &str, common_dir: &Path) -> Option<SteamGame> {
    let mut app_id: Option<u32> = None;
    let mut name: Option<String> = None;
    let mut install_dir: Option<String> = None;

    for line in acf.lines() {
        let Some((key, val)) = parse_kv_line(line) else {
            continue;
        };
        if key.eq_ignore_ascii_case("appid") {
            app_id = val.parse::<u32>().ok();
        } else if key.eq_ignore_ascii_case("name") {
            let s = unescape_vdf(&val);
            if !s.is_empty() {
                name = Some(s);
            }
        } else if key.eq_ignore_ascii_case("installdir") {
            let s = unescape_vdf(&val);
            if !s.is_empty() {
                install_dir = Some(s);
            }
        }
    }

    let app_id = app_id?;
    let name = name?;
    let install_dir = install_dir.unwrap_or_default();
    let install_path = if install_dir.is_empty() {
        PathBuf::new()
    } else {
        common_dir.join(&install_dir)
    };
    let install_prefix = if install_dir.is_empty() {
        String::new()
    } else {
        let mut p = normalize_path_for_prefix(&install_path.to_string_lossy());
        if !p.ends_with('/') {
            p.push('/');
        }
        p
    };

    Some(SteamGame {
        app_id,
        name,
        install_prefix,
        install_path,
        install_dir,
    })
}

/// Extract two quoted tokens `"key"  "value"` from a single VDF/ACF line.
fn parse_kv_line(line: &str) -> Option<(String, String)> {
    let mut chars = line.chars().peekable();
    let mut tokens = Vec::with_capacity(2);
    while let Some(c) = chars.next() {
        if c == '"' {
            let mut tok = String::new();
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    if let Some(esc) = chars.next() {
                        tok.push('\\');
                        tok.push(esc);
                    }
                } else if ch == '"' {
                    break;
                } else {
                    tok.push(ch);
                }
            }
            tokens.push(tok);
            if tokens.len() == 2 {
                return Some((tokens.remove(0), tokens.remove(0)));
            }
        } else if c == '/' && chars.peek() == Some(&'/') {
            break;
        }
    }
    None
}

fn unescape_vdf(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push(' '),
                Some('t') => out.push(' '),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modern_and_legacy_libraryfolders_vdf() {
        let vdf = r#"
"libraryfolders"
{
    "0"
    {
        "path"      "C:\\Program Files (x86)\\Steam"
        "label"     ""
    }
    "1"
    {
        "path"      "D:\\Games\\SteamLibrary"
    }
    "2"     "/mnt/ssd/SteamLibrary"
}
"#;
        let libs = parse_library_folders(vdf);
        assert_eq!(libs.len(), 3);
        assert_eq!(libs[0], PathBuf::from(r"C:\Program Files (x86)\Steam"));
        assert_eq!(libs[1], PathBuf::from(r"D:\Games\SteamLibrary"));
        assert_eq!(libs[2], PathBuf::from("/mnt/ssd/SteamLibrary"));
    }

    #[test]
    fn parses_appmanifest_acf_and_matches_prefix() {
        let acf = r#"
"AppState"
{
    "appid"         "1245620"
    "Universe"      "1"
    "name"          "ELDEN RING"
    "installdir"    "ELDEN RING"
}
"#;
        let game = parse_app_manifest(acf, Path::new(r"D:\SteamLibrary\steamapps\common")).unwrap();
        assert_eq!(game.app_id, 1245620);
        assert_eq!(game.name, "ELDEN RING");
        assert_eq!(game.install_prefix, "d:/steamlibrary/steamapps/common/elden ring/");
        assert_eq!(
            game.install_path,
            Path::new(r"D:\SteamLibrary\steamapps\common").join("ELDEN RING")
        );

        let mut idx = SteamIndex {
            initialized: true,
            ..Default::default()
        };
        idx.by_app_id.insert(game.app_id, game.clone());
        idx.games.push(game);

        assert_eq!(
            idx.find_by_exe_path(r"D:\SteamLibrary\steamapps\common\ELDEN RING\Game\eldenring.exe")
                .map(|g| g.name.as_str()),
            Some("ELDEN RING")
        );
        assert_eq!(idx.find_by_app_id(1245620).map(|g| g.name.as_str()), Some("ELDEN RING"));
        assert!(idx.find_by_exe_path(r"C:\Windows\System32\notepad.exe").is_none());
    }
}
