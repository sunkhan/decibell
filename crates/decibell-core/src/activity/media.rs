//! Music & media presence ("Listening to {player}") across Windows SMTC and Linux MPRIS2.
//!
//! Purely event-driven: no polling loops. Rapid track changes (e.g. skipping songs)
//! are debounced by 500 ms before emitting a `UserActivity`. Browsers are skipped by
//! default unless `allow_browsers` is enabled in Settings → Activity.

use crate::net::proto::{ActivityType, UserActivity};

/// Normalized snapshot of the active system media player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSnapshot {
    /// Raw app identifier (Windows AUMID or MPRIS bus name suffix), used for browser filtering.
    pub source_id: String,
    /// Human-friendly player name (e.g. `"Spotify"`, `"Apple Music"`, `"VLC"`).
    pub player_name: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub is_playing: bool,
    /// Unix seconds when the current track started (computed from wall clock - playback position), or 0.
    pub started_at: i64,
    /// Unix seconds when the current track ends (`started_at + duration`), or 0.
    pub ends_at: i64,
}

impl MediaSnapshot {
    pub fn to_activity(&self, allow_browsers: bool) -> Option<UserActivity> {
        if !self.is_playing {
            return None;
        }
        if !allow_browsers && is_browser_source(&self.source_id) {
            return None;
        }
        let title = self.title.trim();
        let player = prettify_player_name(&self.player_name);
        if title.is_empty() && player.is_empty() {
            return None;
        }
        let name = if player.is_empty() {
            "Music".to_string()
        } else {
            player
        };
        let (started_at, ends_at) = if self.started_at > 0 && self.ends_at > self.started_at {
            (self.started_at, self.ends_at)
        } else {
            (0, 0)
        };
        Some(UserActivity {
            r#type: ActivityType::ActivityListening as i32,
            name,
            details: title.to_string(),
            state: self.artist.trim().to_string(),
            started_at,
            ends_at,
            large_text: self.album.trim().to_string(),
            app_id: format!("media:{}", self.source_id.to_lowercase()),
            icon: Vec::new(),
        })
    }
}

/// Returns `true` when the media source belongs to a web browser (skipped by default).
pub fn is_browser_source(source_id: &str) -> bool {
    let lower = source_id.to_lowercase();
    const BROWSERS: &[&str] = &[
        "chrome",
        "chromium",
        "msedge",
        "edge",
        "firefox",
        "brave",
        "opera",
        "vivaldi",
        "arc.exe",
        "zen",
        "librewolf",
        "waterfox",
        "floorp",
        "safari",
        "plasma-browser-integration",
        "org.mozilla.firefox",
        "google.chrome",
        "microsoft.microsoftedge",
    ];
    BROWSERS.iter().any(|b| lower.contains(b))
}

/// Normalize OS player identifiers (Windows AUMIDs / exe names / MPRIS bus names) into clean display names.
pub fn prettify_player_name(raw: &str) -> String {
    let lower = raw.trim().to_lowercase();
    if lower.is_empty() {
        return String::new();
    }
    const KNOWN: &[(&str, &str)] = &[
        ("spotify", "Spotify"),
        ("applemusic", "Apple Music"),
        ("apple music", "Apple Music"),
        ("itunes", "Apple Music"),
        ("tidal", "TIDAL"),
        ("qobuz", "Qobuz"),
        ("deezer", "Deezer"),
        ("amazonmusic", "Amazon Music"),
        ("youtube-music", "YouTube Music"),
        ("youtubemusic", "YouTube Music"),
        ("ytmdesktop", "YouTube Music"),
        ("pear-desktop", "YouTube Music"),
        ("foobar2000", "foobar2000"),
        ("musicbee", "MusicBee"),
        ("aimp", "AIMP"),
        ("winamp", "Winamp"),
        ("vlc", "VLC"),
        ("mpv", "mpv"),
        ("rhythmbox", "Rhythmbox"),
        ("elisa", "Elisa"),
        ("amberol", "Amberol"),
        ("lollypop", "Lollypop"),
        ("strawberry", "Strawberry"),
        ("clementine", "Clementine"),
        ("audacious", "Audacious"),
        ("cmus", "cmus"),
        ("mpd", "MPD"),
        ("feishin", "Feishin"),
        ("plexamp", "Plexamp"),
        ("roon", "Roon"),
        ("firefox", "Firefox"),
        ("msedge", "Microsoft Edge"),
        ("chrome", "Chrome"),
        ("chromium", "Chromium"),
        ("brave", "Brave"),
        ("vivaldi", "Vivaldi"),
        ("opera", "Opera"),
        ("zen", "Zen"),
    ];
    for (needle, label) in KNOWN {
        if lower.contains(needle) {
            return (*label).to_string();
        }
    }
    // Strip path / `.exe` / UWP package suffix (`Vendor.AppName_hash!App`).
    let stripped = raw
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .split('!')
        .next()
        .unwrap_or(raw)
        .split('_')
        .next()
        .unwrap_or(raw);
    let stripped = stripped
        .strip_suffix(".exe")
        .or_else(|| stripped.strip_suffix(".EXE"))
        .unwrap_or(stripped)
        .rsplit('.')
        .next()
        .unwrap_or(stripped);
    let mut chars = stripped.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
        _ => stripped.to_string(),
    }
}

/// Spawn the platform media watcher task, sending debounced `Option<MediaSnapshot>` updates to `tx`.
/// Drops cleanly when the returned `JoinHandle` is aborted or `stop_rx` closes.
pub fn spawn_media_watcher(
    tx: tokio::sync::mpsc::UnboundedSender<Option<MediaSnapshot>>,
) -> tokio::task::JoinHandle<()> {
    #[cfg(target_os = "windows")]
    {
        super::media_win::spawn(tx)
    }
    #[cfg(target_os = "linux")]
    {
        super::media_linux::spawn(tx)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = tx;
        crate::rt::spawn(async {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_browsers_by_default_and_allows_when_opted_in() {
        let chrome = MediaSnapshot {
            source_id: "chrome.exe".into(),
            player_name: "chrome.exe".into(),
            title: "Lo-Fi Beats".into(),
            artist: "ChilledCow".into(),
            album: String::new(),
            is_playing: true,
            started_at: 1000,
            ends_at: 1200,
        };
        assert!(chrome.to_activity(false).is_none());
        let act = chrome.to_activity(true).expect("allowed with toggle");
        assert_eq!(act.name, "Chrome");
        assert_eq!(act.details, "Lo-Fi Beats");
        assert_eq!(act.state, "ChilledCow");
        assert_eq!(act.r#type, ActivityType::ActivityListening as i32);
    }

    #[test]
    fn prettifies_aumid_and_mpris_names_and_ignores_paused() {
        assert_eq!(prettify_player_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"), "Spotify");
        assert_eq!(prettify_player_name("org.mpris.MediaPlayer2.spotify"), "Spotify");
        assert_eq!(prettify_player_name("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App"), "Apple Music");
        assert_eq!(prettify_player_name("vlc.exe"), "VLC");

        let paused = MediaSnapshot {
            source_id: "Spotify.exe".into(),
            player_name: "Spotify.exe".into(),
            title: "Time".into(),
            artist: "Pink Floyd".into(),
            album: "The Dark Side of the Moon".into(),
            is_playing: false,
            started_at: 1000,
            ends_at: 1413,
        };
        assert!(paused.to_activity(false).is_none());
    }
}
