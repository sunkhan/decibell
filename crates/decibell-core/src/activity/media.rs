//! Music presence ("Listening to Spotify" / "Listening to Apple Music") across Windows SMTC,
//! Linux MPRIS2, and macOS `NSDistributedNotificationCenter`.
//!
//! Purely event-driven: no polling loops. Rapid track changes (e.g. skipping songs)
//! are debounced by 500 ms before emitting a `UserActivity`. Strictly allowlisted to
//! Spotify and Apple Music so web browsers (including opaque AUMID hashes such as
//! Firefox's) and video players never appear as music presence.

use crate::net::proto::{ActivityType, UserActivity};

/// Normalized snapshot of an active supported music player (Spotify or Apple Music).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSnapshot {
    /// Raw app identifier (Windows AUMID or MPRIS bus name suffix).
    pub source_id: String,
    /// Human-friendly player name (`"Spotify"` or `"Apple Music"`).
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
    pub fn to_activity(&self) -> Option<UserActivity> {
        if !self.is_playing {
            return None;
        }
        let player = supported_music_player(&self.source_id, &self.player_name)?;
        let title = self.title.trim();
        if title.is_empty() {
            return None;
        }
        let (started_at, ends_at) = if self.started_at > 0 && self.ends_at > self.started_at {
            (self.started_at, self.ends_at)
        } else {
            (0, 0)
        };
        Some(UserActivity {
            r#type: ActivityType::ActivityListening as i32,
            name: player.to_string(),
            details: title.to_string(),
            state: self.artist.trim().to_string(),
            started_at,
            ends_at,
            large_text: self.album.trim().to_string(),
            app_id: format!("media:{}", player.to_ascii_lowercase().replace(' ', "")),
            icon: Vec::new(),
        })
    }
}

/// Strict allowlist for music presence: returns `"Spotify"` or `"Apple Music"` when
/// `source_id` (Windows AUMID / exe / MPRIS bus suffix) or `player_name` (MPRIS Identity)
/// belongs to Spotify or Apple Music, and `None` for every other app (browsers, video players, etc.).
pub fn supported_music_player(source_id: &str, player_name: &str) -> Option<&'static str> {
    for raw in [source_id, player_name] {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        if lower.contains("spotify") || lower == "ncspot" {
            return Some("Spotify");
        }
        if lower.contains("applemusic")
            || lower.contains("apple music")
            || lower.contains("appleinc.applemusic")
            || lower == "com.apple.music"
            || lower.contains("itunes")
            || lower == "cider"
            || lower.contains(".cider")
        {
            return Some("Apple Music");
        }
    }
    None
}

/// Spawn the platform media watcher task, sending debounced `Option<MediaSnapshot>` updates to `tx`.
/// Drops cleanly when the returned `JoinHandle` is aborted.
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
    #[cfg(target_os = "macos")]
    {
        super::media_macos::spawn(tx)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        let _ = tx;
        crate::rt::spawn(async {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_only_spotify_and_apple_music() {
        assert_eq!(
            supported_music_player("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify", ""),
            Some("Spotify")
        );
        assert_eq!(supported_music_player("Spotify.exe", ""), Some("Spotify"));
        assert_eq!(
            supported_music_player("org.mpris.MediaPlayer2.spotify", "Spotify"),
            Some("Spotify")
        );
        assert_eq!(
            supported_music_player("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App", ""),
            Some("Apple Music")
        );
        assert_eq!(supported_music_player("iTunes.exe", ""), Some("Apple Music"));
        assert_eq!(supported_music_player("com.apple.Music", ""), Some("Apple Music"));
        assert_eq!(supported_music_player("com.spotify.client", "Spotify"), Some("Spotify"));
        assert_eq!(supported_music_player("cider", "Cider"), Some("Apple Music"));

        // Browsers (including opaque Windows AUMID hashes like Firefox's) and other players are ignored.
        assert_eq!(supported_music_player("308046B0AF4A39CB", "308046B0AF4A39CB"), None);
        assert_eq!(supported_music_player("chrome.exe", "Chrome"), None);
        assert_eq!(supported_music_player("msedge.exe", "Microsoft Edge"), None);
        assert_eq!(supported_music_player("firefox.exe", "Firefox"), None);
        assert_eq!(supported_music_player("vlc.exe", "VLC"), None);
    }

    #[test]
    fn snapshot_converts_spotify_and_rejects_browsers_and_paused() {
        let firefox_youtube = MediaSnapshot {
            source_id: "308046B0AF4A39CB".into(),
            player_name: "308046B0AF4A39CB".into(),
            title: "IT'S HERE! | A Speedrunner's...".into(),
            artist: "BlueSR".into(),
            album: String::new(),
            is_playing: true,
            started_at: 1000,
            ends_at: 1200,
        };
        assert!(firefox_youtube.to_activity().is_none());

        let spotify = MediaSnapshot {
            source_id: "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify".into(),
            player_name: "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify".into(),
            title: "Time".into(),
            artist: "Pink Floyd".into(),
            album: "The Dark Side of the Moon".into(),
            is_playing: true,
            started_at: 1000,
            ends_at: 1413,
        };
        let act = spotify.to_activity().expect("Spotify allowed");
        assert_eq!(act.name, "Spotify");
        assert_eq!(act.details, "Time");
        assert_eq!(act.state, "Pink Floyd");
        assert_eq!(act.r#type, ActivityType::ActivityListening as i32);

        let mut paused = spotify;
        paused.is_playing = false;
        assert!(paused.to_activity().is_none());
    }
}
