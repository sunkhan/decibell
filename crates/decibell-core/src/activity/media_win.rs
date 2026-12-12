//! Windows SMTC (System Media Transport Controls) event-driven media watcher.
//!
//! Uses `windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager`
//! on a dedicated lightweight MTA worker thread. Subscribes to `CurrentSessionChanged`
//! plus the active session's `PlaybackInfoChanged`, `MediaPropertiesChanged`, and
//! `TimelinePropertiesChanged` events — zero polling at rest.

#![cfg(target_os = "windows")]

use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    CurrentSessionChangedEventArgs, GlobalSystemMediaTransportControlsSession,
    GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus, MediaPropertiesChangedEventArgs,
    PlaybackInfoChangedEventArgs, SessionsChangedEventArgs, TimelinePropertiesChangedEventArgs,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use super::media::{supported_music_player, MediaSnapshot};
use super::now_unix_secs;

enum Signal {
    Refresh,
    SessionChanged,
    Stop,
}

/// Spawn an async wrapper task that owns the SMTC event thread and applies a 500 ms debounce
/// on rapid track changes. Aborting the returned `JoinHandle` signals the worker thread to exit.
pub fn spawn(out_tx: UnboundedSender<Option<MediaSnapshot>>) -> tokio::task::JoinHandle<()> {
    let (sig_tx, sig_rx) = std_mpsc::channel::<Signal>();
    let (raw_tx, mut raw_rx) = tokio::sync::mpsc::unbounded_channel::<Option<MediaSnapshot>>();

    let sig_tx_thread = sig_tx.clone();
    let _worker = std::thread::Builder::new()
        .name("decibell-smtc".into())
        .spawn(move || {
            run_smtc_thread(sig_tx_thread, sig_rx, raw_tx);
        });

    struct StopOnDrop(std_mpsc::Sender<Signal>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            let _ = self.0.send(Signal::Stop);
        }
    }
    let stop_guard = StopOnDrop(sig_tx);

    crate::rt::spawn(async move {
        let _guard = stop_guard;
        let mut last_sent: Option<MediaSnapshot> = None;
        let mut pending: Option<Option<MediaSnapshot>> = None;
        let debounce = tokio::time::sleep(Duration::from_secs(3600));
        tokio::pin!(debounce);
        let mut debounce_armed = false;

        loop {
            tokio::select! {
                maybe = raw_rx.recv() => {
                    match maybe {
                        Some(snap) => {
                            pending = Some(snap);
                            debounce.as_mut().reset(tokio::time::Instant::now() + Duration::from_millis(500));
                            debounce_armed = true;
                        }
                        None => break,
                    }
                }
                _ = &mut debounce, if debounce_armed => {
                    debounce_armed = false;
                    if let Some(snap) = pending.take() {
                        if snap != last_sent {
                            last_sent = snap.clone();
                            if out_tx.send(snap).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    })
}

fn run_smtc_thread(
    sig_tx: std_mpsc::Sender<Signal>,
    sig_rx: std_mpsc::Receiver<Signal>,
    raw_tx: UnboundedSender<Option<MediaSnapshot>>,
) {
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let _com = ComGuard(com_hr.is_ok());

    let manager = match GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
        .and_then(|op| op.get())
    {
        Ok(m) => m,
        Err(e) => {
            log::debug!("[activity/smtc] SMTC unavailable: {e}");
            return;
        }
    };

    let tx_cur = sig_tx.clone();
    let cur_token = manager
        .CurrentSessionChanged(&TypedEventHandler::<
            GlobalSystemMediaTransportControlsSessionManager,
            CurrentSessionChangedEventArgs,
        >::new(move |_, _| {
            let _ = tx_cur.send(Signal::SessionChanged);
            Ok(())
        }))
        .ok();
    let tx_sess = sig_tx.clone();
    let sess_token = manager
        .SessionsChanged(&TypedEventHandler::<
            GlobalSystemMediaTransportControlsSessionManager,
            SessionsChangedEventArgs,
        >::new(move |_, _| {
            let _ = tx_sess.send(Signal::SessionChanged);
            Ok(())
        }))
        .ok();

    let mut bound: Vec<BoundSession> = Vec::new();
    rebind_sessions(&manager, &sig_tx, &mut bound);
    let _ = raw_tx.send(read_current_snapshot(&manager));

    while let Ok(sig) = sig_rx.recv() {
        match sig {
            Signal::Stop => break,
            Signal::SessionChanged => {
                rebind_sessions(&manager, &sig_tx, &mut bound);
                if raw_tx.send(read_current_snapshot(&manager)).is_err() {
                    break;
                }
            }
            Signal::Refresh => {
                if raw_tx.send(read_current_snapshot(&manager)).is_err() {
                    break;
                }
            }
        }
    }

    drop(bound);
    if let Some(tok) = cur_token {
        let _ = manager.RemoveCurrentSessionChanged(tok);
    }
    if let Some(tok) = sess_token {
        let _ = manager.RemoveSessionsChanged(tok);
    }
}

struct BoundSession {
    session: GlobalSystemMediaTransportControlsSession,
    playback_tok: Option<i64>,
    media_tok: Option<i64>,
    timeline_tok: Option<i64>,
}

impl Drop for BoundSession {
    fn drop(&mut self) {
        if let Some(tok) = self.playback_tok {
            let _ = self.session.RemovePlaybackInfoChanged(tok);
        }
        if let Some(tok) = self.media_tok {
            let _ = self.session.RemoveMediaPropertiesChanged(tok);
        }
        if let Some(tok) = self.timeline_tok {
            let _ = self.session.RemoveTimelinePropertiesChanged(tok);
        }
    }
}

fn rebind_sessions(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    sig_tx: &std_mpsc::Sender<Signal>,
    bound: &mut Vec<BoundSession>,
) {
    bound.clear();
    let Ok(sessions) = manager.GetSessions() else {
        return;
    };
    let count = sessions.Size().unwrap_or(0);
    for idx in 0..count {
        let Ok(session) = sessions.GetAt(idx) else {
            continue;
        };
        let source_id = session
            .SourceAppUserModelId()
            .map(|h| h.to_string_lossy())
            .unwrap_or_default();
        if supported_music_player(&source_id, "").is_none() {
            continue;
        }
        let tx1 = sig_tx.clone();
        let playback_tok = session
            .PlaybackInfoChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession,
                PlaybackInfoChangedEventArgs,
            >::new(move |_, _| {
                let _ = tx1.send(Signal::Refresh);
                Ok(())
            }))
            .ok();
        let tx2 = sig_tx.clone();
        let media_tok = session
            .MediaPropertiesChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession,
                MediaPropertiesChangedEventArgs,
            >::new(move |_, _| {
                let _ = tx2.send(Signal::Refresh);
                Ok(())
            }))
            .ok();
        let tx3 = sig_tx.clone();
        let timeline_tok = session
            .TimelinePropertiesChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession,
                TimelinePropertiesChangedEventArgs,
            >::new(move |_, _| {
                let _ = tx3.send(Signal::Refresh);
                Ok(())
            }))
            .ok();
        bound.push(BoundSession {
            session,
            playback_tok,
            media_tok,
            timeline_tok,
        });
    }
}

fn read_session_snapshot(
    session: &GlobalSystemMediaTransportControlsSession,
) -> Option<MediaSnapshot> {
    let source_id = session
        .SourceAppUserModelId()
        .map(|h| h.to_string_lossy())
        .unwrap_or_default();
    let player_name = supported_music_player(&source_id, "")?;
    let playback = session.GetPlaybackInfo().ok()?;
    let status = playback.PlaybackStatus().ok()?;
    if status != GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing {
        return None;
    }

    let props = session.TryGetMediaPropertiesAsync().ok()?.get().ok()?;
    let title = props.Title().map(|h| h.to_string_lossy()).unwrap_or_default();
    let artist = props.Artist().map(|h| h.to_string_lossy()).unwrap_or_default();
    let album = props.AlbumTitle().map(|h| h.to_string_lossy()).unwrap_or_default();

    let (started_at, ends_at) = read_timeline(session).unwrap_or((0, 0));

    Some(MediaSnapshot {
        player_name: player_name.to_string(),
        source_id,
        title,
        artist,
        album,
        is_playing: true,
        started_at,
        ends_at,
    })
}

fn read_current_snapshot(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
) -> Option<MediaSnapshot> {
    // Prefer the system's current session when it is Spotify or Apple Music, otherwise scan all
    // active SMTC sessions so a browser tab never shadows a playing music app.
    if let Ok(cur) = manager.GetCurrentSession() {
        if let Some(snap) = read_session_snapshot(&cur) {
            return Some(snap);
        }
    }
    let sessions = manager.GetSessions().ok()?;
    let count = sessions.Size().unwrap_or(0);
    for idx in 0..count {
        if let Ok(session) = sessions.GetAt(idx) {
            if let Some(snap) = read_session_snapshot(&session) {
                return Some(snap);
            }
        }
    }
    None
}

fn read_timeline(session: &GlobalSystemMediaTransportControlsSession) -> Option<(i64, i64)> {
    let timeline = session.GetTimelineProperties().ok()?;
    // WinRT TimeSpan.Duration is in 100-nanosecond ticks (10_000_000 ticks = 1 second).
    let start_ticks = timeline.StartTime().ok()?.Duration;
    let end_ticks = timeline.EndTime().ok()?.Duration;
    let pos_ticks = timeline.Position().ok()?.Duration;
    let total_secs = (end_ticks - start_ticks) / 10_000_000;
    if total_secs <= 0 || total_secs > 86_400 {
        return None;
    }
    let pos_secs = ((pos_ticks - start_ticks) / 10_000_000).clamp(0, total_secs);
    let now = now_unix_secs();
    let started_at = now - pos_secs;
    let ends_at = started_at + total_secs;
    Some((started_at, ends_at))
}
