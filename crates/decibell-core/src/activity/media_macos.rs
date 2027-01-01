//! macOS event-driven Now Playing / Media watcher (`NSDistributedNotificationCenter` +
//! `NSWorkspace`).
//!
//! Observes public distributed notifications for Spotify (`com.spotify.client.PlaybackStateChanged`)
//! and Apple Music / iTunes (`com.apple.Music.playerInfo`, `com.apple.iTunes.playerInfo`) plus
//! `NSWorkspaceDidTerminateApplicationNotification` to clear presence when a player quits.
//! Zero private APIs, zero AppleScript, and zero polling timers at rest.
//!
//! Teardown safety: `StopOnDrop` calls `decibell_macos_media_watcher_stop` — which invalidates
//! the callback pointer under `os_unfair_lock`, removes all observers, and drains the private
//! serial `NSOperationQueue` (`waitUntilAllOperationsAreFinished`) — BEFORE freeing the boxed
//! Rust sender context, making use-after-free impossible.

#![cfg(target_os = "macos")]

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::pin::Pin;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;

use super::media::{supported_music_player, MediaSnapshot};
use super::now_unix_secs;

#[repr(C)]
struct DecibellMediaEvent {
    source_id: *const c_char,
    player_name: *const c_char,
    title: *const c_char,
    artist: *const c_char,
    album: *const c_char,
    is_playing: bool,
    duration_ms: f64,
    position_secs: f64,
}

extern "C" {
    fn decibell_macos_media_watcher_start(
        cb: extern "C" fn(ctx: *mut c_void, event: *const DecibellMediaEvent),
        ctx: *mut c_void,
    ) -> *mut c_void;
    fn decibell_macos_media_watcher_stop(handle: *mut c_void);
}

#[derive(Debug, Clone)]
struct PlayerUpdate {
    source_id: String,
    player_name: String,
    title: String,
    artist: String,
    album: String,
    is_playing: bool,
    duration_ms: f64,
    position_secs: f64,
}

/// Per-player state table so pausing or quitting one player never clears another
/// supported player that is still actively playing.
#[derive(Default)]
struct PlayerTable {
    seq: u64,
    active: HashMap<String, (u64, MediaSnapshot)>,
}

impl PlayerTable {
    fn apply(&mut self, update: PlayerUpdate, now_secs: i64) -> Option<MediaSnapshot> {
        let Some(canonical_player) =
            supported_music_player(&update.source_id, &update.player_name)
        else {
            return self.current();
        };

        if !update.is_playing || update.title.trim().is_empty() {
            self.active.remove(&update.source_id);
            return self.current();
        }

        let (started_at, ends_at) = compute_timeline(update.duration_ms, update.position_secs, now_secs);
        self.seq = self.seq.wrapping_add(1);
        self.active.insert(
            update.source_id.clone(),
            (
                self.seq,
                MediaSnapshot {
                    source_id: update.source_id,
                    player_name: canonical_player.to_string(),
                    title: update.title,
                    artist: update.artist,
                    album: update.album,
                    is_playing: true,
                    started_at,
                    ends_at,
                },
            ),
        );
        self.current()
    }

    fn current(&self) -> Option<MediaSnapshot> {
        self.active
            .values()
            .max_by_key(|(seq, _)| *seq)
            .map(|(_, snap)| snap.clone())
    }
}

fn compute_timeline(duration_ms: f64, position_secs: f64, now_secs: i64) -> (i64, i64) {
    if duration_ms <= 0.0 || !duration_ms.is_finite() || position_secs < 0.0 || !position_secs.is_finite() {
        return (0, 0);
    }
    let total_secs = (duration_ms / 1000.0).round() as i64;
    if !(1..=86_400).contains(&total_secs) {
        return (0, 0);
    }
    let pos_secs = (position_secs.round() as i64).clamp(0, total_secs);
    let started_at = now_secs - pos_secs;
    (started_at, started_at + total_secs)
}

struct StopOnDrop {
    handle: *mut c_void,
    ctx_ptr: *mut UnboundedSender<PlayerUpdate>,
}

// SAFETY: `handle` is an opaque ARC-retained ObjC watcher whose stop function is thread-safe,
// and `ctx_ptr` owns an `UnboundedSender<PlayerUpdate>` which is `Send`.
unsafe impl Send for StopOnDrop {}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        // 1. Stop observer and drain the private serial NSOperationQueue first so no callback
        //    can touch `ctx_ptr` afterward.
        unsafe {
            decibell_macos_media_watcher_stop(self.handle);
        }
        // 2. Now safe to free the boxed sender.
        unsafe {
            drop(Box::from_raw(self.ctx_ptr));
        }
    }
}

extern "C" fn on_media_event(ctx: *mut c_void, event: *const DecibellMediaEvent) {
    if ctx.is_null() || event.is_null() {
        return;
    }
    let tx = unsafe { &*(ctx as *const UnboundedSender<PlayerUpdate>) };
    let ev = unsafe { &*event };
    let _ = tx.send(PlayerUpdate {
        source_id: cstr_to_string(ev.source_id),
        player_name: cstr_to_string(ev.player_name),
        title: cstr_to_string(ev.title),
        artist: cstr_to_string(ev.artist),
        album: cstr_to_string(ev.album),
        is_playing: ev.is_playing,
        duration_ms: ev.duration_ms,
        position_secs: ev.position_secs,
    });
}

fn cstr_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
}

/// Spawn an async task owning the macOS distributed-notification watcher with a 500 ms
/// debounce (zero timers armed when idle). Aborting the `JoinHandle` triggers `StopOnDrop`.
pub fn spawn(out_tx: UnboundedSender<Option<MediaSnapshot>>) -> tokio::task::JoinHandle<()> {
    let (raw_tx, mut raw_rx) = tokio::sync::mpsc::unbounded_channel::<PlayerUpdate>();
    let ctx_ptr = Box::into_raw(Box::new(raw_tx));
    let handle = unsafe { decibell_macos_media_watcher_start(on_media_event, ctx_ptr.cast()) };
    if handle.is_null() {
        unsafe {
            drop(Box::from_raw(ctx_ptr));
        }
        return crate::rt::spawn(async {});
    }

    let stop_guard = StopOnDrop { handle, ctx_ptr };

    crate::rt::spawn(async move {
        let _guard = stop_guard;
        let mut table = PlayerTable::default();
        let mut last_sent: Option<MediaSnapshot> = None;
        let mut pending: Option<Option<MediaSnapshot>> = None;
        let mut debounce: Option<Pin<Box<tokio::time::Sleep>>> = None;

        loop {
            tokio::select! {
                maybe = raw_rx.recv() => {
                    match maybe {
                        Some(update) => {
                            let snap = table.apply(update, now_unix_secs());
                            pending = Some(snap);
                            debounce = Some(Box::pin(tokio::time::sleep(Duration::from_millis(500))));
                        }
                        None => break,
                    }
                }
                _ = async {
                    if let Some(d) = debounce.as_mut() {
                        d.await;
                    }
                }, if debounce.is_some() => {
                    debounce = None;
                    if let Some(snap) = pending.take().filter(|snap| *snap != last_sent) {
                        last_sent = snap.clone();
                        if out_tx.send(snap).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upd(
        source_id: &str,
        player_name: &str,
        title: &str,
        artist: &str,
        is_playing: bool,
        duration_ms: f64,
        position_secs: f64,
    ) -> PlayerUpdate {
        PlayerUpdate {
            source_id: source_id.into(),
            player_name: player_name.into(),
            title: title.into(),
            artist: artist.into(),
            album: String::new(),
            is_playing,
            duration_ms,
            position_secs,
        }
    }

    #[test]
    fn per_player_table_tracks_spotify_and_apple_music_independently() {
        let mut table = PlayerTable::default();

        // Spotify starts playing.
        let s1 = table
            .apply(
                upd("com.spotify.client", "Spotify", "Time", "Pink Floyd", true, 413_000.0, 13.0),
                2000,
            )
            .expect("spotify active");
        assert_eq!(s1.player_name, "Spotify");
        assert_eq!(s1.title, "Time");
        assert_eq!(s1.started_at, 1987);
        assert_eq!(s1.ends_at, 2400);

        // Pausing Apple Music does not clobber Spotify.
        let s2 = table
            .apply(
                upd("com.apple.Music", "Apple Music", "Song", "Artist", false, 0.0, -1.0),
                2001,
            )
            .expect("spotify still active");
        assert_eq!(s2.player_name, "Spotify");

        // Starting Apple Music makes it the most recently active player.
        let s3 = table
            .apply(
                upd("com.apple.Music", "Apple Music", "Money", "Pink Floyd", true, 382_000.0, -1.0),
                2002,
            )
            .expect("apple music active");
        assert_eq!(s3.player_name, "Apple Music");
        assert_eq!(s3.started_at, 0);
        assert_eq!(s3.ends_at, 0);

        // Quitting Apple Music falls back to Spotify.
        let s4 = table
            .apply(
                upd("com.apple.Music", "Apple Music", "", "", false, 0.0, -1.0),
                2003,
            )
            .expect("falls back to spotify");
        assert_eq!(s4.player_name, "Spotify");

        // Quitting Spotify clears presence.
        assert!(table
            .apply(
                upd("com.spotify.client", "Spotify", "", "", false, 0.0, -1.0),
                2004,
            )
            .is_none());
    }
}
