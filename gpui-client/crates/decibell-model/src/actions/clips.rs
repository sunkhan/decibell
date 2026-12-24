//! Instant-replay stream clipping actions: settings sync, focused-stream buffer tracking,
//! smart hotkey target resolution, saving clips to disk with toast + "Edit / Share", and
//! opening the Clip Trimmer modal.

use std::rc::Rc;
use std::time::Duration;

use decibell_core::api::clips as core_clips;
use decibell_core::config::{ClipExportTracks, ClipSettings};
use decibell_core::media::clip::{
    ClipSourceKind, ExportEditedClipRequest, ExportEditedClipResult, SavedClipInfo,
};
use gpui::{App, SharedString};

use crate::live::voice::streams::OwnStreamPhase;
use crate::stores::toasts::{Severity, ToastAction};
use crate::{Model, Uid};

fn model(cx: &App) -> Option<Model> {
    cx.try_global::<Model>().cloned()
}

/// Choose which single remote watched stream (at most 1 alongside our own stream) should be
/// buffered and targeted when clipping:
/// 1. Explicitly focused remote stream (`watching.focused`).
/// 2. Remote stream playing in the mini-player (`watching.pip`).
/// 3. The sole remote stream in `watching.list()` (watching one stream in the grid without
///    maximizing/focusing it over the whole stage).
/// 4. `None` if 0 remote streams are watched, or 2+ remote streams are watched with none focused
///    or in the mini-player.
pub fn effective_watched_stream(
    focused: Option<Uid>,
    pip: Option<Uid>,
    watched: &[Uid],
    own_uid: Uid,
) -> Option<Uid> {
    if let Some(u) = focused.filter(|&u| u != own_uid) {
        return Some(u);
    }
    if let Some(u) = pip.filter(|&u| u != own_uid) {
        return Some(u);
    }
    let mut remote = watched.iter().copied().filter(|&u| u != own_uid);
    let first = remote.next()?;
    if remote.next().is_some() {
        None
    } else {
        Some(first)
    }
}

/// Active watched stream target currently eligible for buffering/clipping.
pub fn watched_clip_target(cx: &App) -> Option<Uid> {
    let m = model(cx)?;
    let own_uid = m.auth.read(cx).uid;
    let w = m.live.voice.watching.read(cx);
    effective_watched_stream(w.focused, w.pip, w.list(), own_uid)
}

/// Pure routing rule for the global `SaveClip` hotkey:
/// - If **not streaming**: clip the watched stream target whenever one exists (focused, in
///   mini-player, or the single watched stream in the grid).
/// - If **streaming**: clip the explicitly focused watched stream when Decibell is focused;
///   otherwise clip our own stream (while gaming, minimized, or when no watched stream is
///   explicitly focused).
pub fn resolve_hotkey_target(
    is_streaming: bool,
    has_explicit_watched_focus: bool,
    has_any_watched_target: bool,
    decibell_focused: bool,
) -> Option<ClipSourceKind> {
    if !is_streaming {
        has_any_watched_target.then_some(ClipSourceKind::WatchedStream)
    } else if decibell_focused && has_explicit_watched_focus {
        Some(ClipSourceKind::WatchedStream)
    } else {
        Some(ClipSourceKind::OwnStream)
    }
}

fn watched_stream_meta(m: &Model, cx: &App) -> Option<(Uid, u32, u32, String)> {
    let own_uid = m.auth.read(cx).uid;
    let target = {
        let w = m.live.voice.watching.read(cx);
        effective_watched_stream(w.focused, w.pip, w.list(), own_uid)
    }?;
    let (width, height, fallback_name) = {
        let sp = m.live.voice.streams.read(cx);
        if let Some(loc) = sp.of_user(target) {
            (loc.info.width, loc.info.height, loc.info.owner_name.to_string())
        } else if let Some(call_info) = sp.session(None, true).into_iter().find(|s| s.owner_uid == target) {
            (call_info.width, call_info.height, call_info.owner_name.to_string())
        } else {
            (1920, 1080, String::new())
        }
    };
    let fallback = SharedString::from(if fallback_name.is_empty() {
        format!("user_{target}")
    } else {
        fallback_name
    });
    let label = m.users.read(cx).name_of(target, &fallback).to_string();
    Some((target, width, height, label))
}

fn sync_watched_stream(m: &Model, cx: &App) {
    match watched_stream_meta(m, cx) {
        Some((uid, width, height, label)) => {
            core_clips::set_focused_watched_stream(Some(uid.to_string()), uid, label, width, height);
        }
        None => {
            core_clips::set_focused_watched_stream(None, 0, String::new(), 0, 0);
        }
    }
}

/// Install model observers that keep `decibell-core`'s clip recorder synchronized with
/// settings, own UID, and the active watched stream target.
pub(crate) fn install(m: &Model, cx: &mut App) {
    // Initial sync + one-time background sweep of stale (> 24 h) preview/share temp files.
    let initial_clips = m.settings.read(cx).get().clips.clone();
    core_clips::configure(initial_clips.clone());
    let uid = m.auth.read(cx).uid;
    if uid > 0 {
        core_clips::set_own_uid(uid);
    }
    sync_watched_stream(m, cx);
    cx.background_executor()
        .spawn(async {
            core_clips::cleanup_stale_temp_files();
        })
        .detach();

    // Settings → core clip config (enable/disable, duration, privacy flag, etc.).
    // Cache the last `ClipSettings` so unrelated `AppSettings` mutations never lock `ClipRecorder`.
    let m_for_settings = m.clone();
    let mut last_clips = initial_clips;
    cx.observe(&m.settings, move |settings, cx| {
        let next = &settings.read(cx).get().clips;
        if *next == last_clips {
            return;
        }
        let next_cloned = next.clone();
        last_clips = next_cloned.clone();
        core_clips::configure(next_cloned);
        sync_watched_stream(&m_for_settings, cx);
    })
    .detach();

    // Auth → own UID for tagging own-voice clip buffers.
    cx.observe(&m.auth, |auth, cx| {
        let uid = auth.read(cx).uid;
        if uid > 0 {
            core_clips::set_own_uid(uid);
        }
    })
    .detach();

    // Watched stream changes → core watched-stream ring buffer (at most 1 watched stream).
    let m_for_watch = m.clone();
    cx.observe(&m.live.voice.watching, move |_, cx| {
        sync_watched_stream(&m_for_watch, cx);
    })
    .detach();

    // Stream metadata updates (dimensions / streamer label arriving after watch starts).
    let m_for_streams = m.clone();
    let mut last_watched_meta = watched_stream_meta(m, cx);
    cx.observe(&m.live.voice.streams, move |_, cx| {
        let next_meta = watched_stream_meta(&m_for_streams, cx);
        if next_meta != last_watched_meta {
            last_watched_meta = next_meta;
            sync_watched_stream(&m_for_streams, cx);
        }
    })
    .detach();
}

/// Invoked when the global `Action::SaveClip` hotkey fires.
pub fn trigger_hotkey_clip(cx: &mut App) {
    let Some(m) = model(cx) else { return };
    if !m.settings.read(cx).get().clips.enabled {
        m.toasts.update(cx, |t, cx| {
            t.info(
                "Stream clipping is off",
                Some(SharedString::from("Enable Instant Replay Clips in Settings → Clips.")),
                cx,
            );
        });
        return;
    }

    let own_uid = m.auth.read(cx).uid;
    let is_streaming = matches!(m.live.voice.own_stream.read(cx).phase, OwnStreamPhase::Live(_));
    let (explicit_focus, effective_target, remote_watch_count) = {
        let w = m.live.voice.watching.read(cx);
        let explicit = w.focused.filter(|&u| u != own_uid);
        let effective = effective_watched_stream(w.focused, w.pip, w.list(), own_uid);
        let count = w.list().iter().filter(|&&u| u != own_uid).count();
        (explicit, effective, count)
    };
    let decibell_focused = cx.active_window().is_some();

    let Some(target) = resolve_hotkey_target(
        is_streaming,
        explicit_focus.is_some(),
        effective_target.is_some(),
        decibell_focused,
    ) else {
        let body = if remote_watch_count > 1 {
            "Multiple streams are open — click one to focus it before clipping."
        } else {
            "Start streaming or watch a stream first."
        };
        m.toasts.update(cx, |t, cx| {
            t.info("Nothing to clip", Some(SharedString::from(body)), cx);
        });
        return;
    };

    save_clip_for(target, cx);
}

/// Save a clip from the explicit stream source (`OwnStream` or `WatchedStream`) to disk, then
/// show a non-intrusive toast with an "Edit / Share" button that opens the Clip Trimmer.
pub fn save_clip_for(kind: ClipSourceKind, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    if !m.settings.read(cx).get().clips.enabled {
        m.toasts.update(cx, |t, cx| {
            t.info(
                "Stream clipping is off",
                Some(SharedString::from("Enable Instant Replay Clips in Settings → Clips.")),
                cx,
            );
        });
        return;
    }

    let toasts = m.toasts.clone();
    let overlays = m.overlays.clone();
    cx.spawn(async move |cx| {
        let result = core_clips::save_clip(kind).await;
        let _ = cx.update(|cx| match result {
            Ok(info) => {
                let clip_id = info.clip_id;
                let dur = format_clip_duration(info.duration_ms);
                let size = format_clip_size(info.file_size_bytes);
                let body = SharedString::from(format!("{} · {} · {}", info.source_label, dur, size));
                let overlays_for_action = overlays.clone();
                let action = ToastAction {
                    label: SharedString::from("Edit / Share"),
                    run: Rc::new(move |cx| {
                        overlays_for_action.update(cx, |o, cx| o.open_clip_trimmer(clip_id, cx));
                    }),
                };
                toasts.update(cx, |t, cx| {
                    t.push(
                        Severity::Success,
                        "Clip saved",
                        Some(body),
                        Some(Duration::from_secs(8)),
                        Some(action),
                        cx,
                    );
                });
            }
            Err(e) => {
                toasts.update(cx, |t, cx| {
                    t.error("Couldn't save clip", Some(SharedString::from(e.to_string())), cx);
                });
            }
        });
    })
    .detach();
}

pub fn open_clip_trimmer(clip_id: u64, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    m.overlays.update(cx, |o, cx| o.open_clip_trimmer(clip_id, cx));
}

pub fn close_clip_trimmer(cx: &mut App) {
    let Some(m) = model(cx) else { return };
    m.overlays.update(cx, |o, cx| o.close_clip_trimmer(cx));
}

pub fn recent_clip(clip_id: u64) -> Option<SavedClipInfo> {
    core_clips::recent_clip(clip_id)
}

pub fn list_recent_clips() -> Vec<SavedClipInfo> {
    core_clips::list_recent_clips()
}

pub async fn export_edited_clip(
    req: ExportEditedClipRequest,
) -> Result<ExportEditedClipResult, decibell_core::api::CoreError> {
    core_clips::export_edited_clip(req).await
}

pub async fn render_preview_audio_wav(
    clip_id: u64,
    include_stream_audio: bool,
    include_voice: bool,
    muted_speaker_uids: Vec<i64>,
) -> Result<std::path::PathBuf, decibell_core::api::CoreError> {
    core_clips::render_preview_audio_wav(clip_id, include_stream_audio, include_voice, muted_speaker_uids).await
}

// ── Settings mutators ────────────────────────────────────────────────────────────────────────

pub fn update_clip_settings(f: impl FnOnce(&mut ClipSettings), cx: &mut App) {
    let Some(m) = model(cx) else { return };
    m.settings.update(cx, |s, cx| s.change(|v| f(&mut v.clips), cx));
}

pub fn set_clips_enabled(enabled: bool, cx: &mut App) {
    update_clip_settings(|c| c.enabled = enabled, cx);
}

pub fn set_clip_duration(duration_secs: u32, cx: &mut App) {
    update_clip_settings(|c| c.duration_secs = duration_secs.clamp(15, 60), cx);
}

pub fn set_clip_include_voice(include_voice: bool, cx: &mut App) {
    update_clip_settings(|c| c.include_voice = include_voice, cx);
}

pub fn set_clip_allow_my_voice(allow_my_voice: bool, cx: &mut App) {
    update_clip_settings(|c| c.allow_my_voice = allow_my_voice, cx);
}

pub fn set_clip_export_tracks(tracks: ClipExportTracks, cx: &mut App) {
    update_clip_settings(|c| c.export_tracks = tracks, cx);
}

pub fn set_clips_folder(folder: String, cx: &mut App) {
    update_clip_settings(|c| c.clips_folder = folder, cx);
}

pub fn default_clips_dir() -> String {
    core_clips::default_clips_dir().display().to_string()
}

pub fn format_clip_duration(ms: u64) -> String {
    let total_secs = ms / 1000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    let tenths = (ms % 1000) / 100;
    if mins > 0 {
        format!("{mins}:{secs:02}.{tenths}s")
    } else {
        format!("{secs}.{tenths}s")
    }
}

pub fn format_clip_size(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_watched_stream_falls_back_to_pip_and_single_unfocused_stream() {
        let me = 1;
        // Explicitly focused remote stream always wins (even with multiple watched).
        assert_eq!(effective_watched_stream(Some(2), Some(3), &[2, 3], me), Some(2));
        // Focused own preview falls through to PiP / sole remote stream.
        assert_eq!(effective_watched_stream(Some(me), None, &[me, 2], me), Some(2));
        // Mini-player stream wins over unfocused grid.
        assert_eq!(effective_watched_stream(None, Some(3), &[2, 3], me), Some(3));
        // Single watched remote stream in the grid (unfocused!) is selected automatically.
        assert_eq!(effective_watched_stream(None, None, &[2], me), Some(2));
        // Multiple unfocused remote streams remain ambiguous -> None until one is focused.
        assert_eq!(effective_watched_stream(None, None, &[2, 3], me), None);
        // No watched streams -> None.
        assert_eq!(effective_watched_stream(None, None, &[], me), None);
    }

    #[test]
    fn hotkey_routing_matches_focus_and_streaming_rules() {
        // Not streaming: clips single unfocused watched stream or focused watched stream.
        assert_eq!(resolve_hotkey_target(false, false, true, true), Some(ClipSourceKind::WatchedStream));
        assert_eq!(resolve_hotkey_target(false, false, true, false), Some(ClipSourceKind::WatchedStream));
        assert_eq!(resolve_hotkey_target(false, true, true, true), Some(ClipSourceKind::WatchedStream));
        assert_eq!(resolve_hotkey_target(false, false, false, true), None);
        assert_eq!(resolve_hotkey_target(false, false, false, false), None);

        // Streaming + Decibell focused + explicitly focused watched stream -> watched stream.
        assert_eq!(resolve_hotkey_target(true, true, true, true), Some(ClipSourceKind::WatchedStream));

        // Streaming + Decibell focused + unfocused watched stream in grid -> own stream.
        assert_eq!(resolve_hotkey_target(true, false, true, true), Some(ClipSourceKind::OwnStream));

        // Streaming + Decibell unfocused/minimized (e.g. game focused) -> own stream,
        // even if a watched stream is also focused behind the scenes.
        assert_eq!(resolve_hotkey_target(true, true, true, false), Some(ClipSourceKind::OwnStream));

        // Streaming + no watched stream -> own stream whether Decibell is focused or not.
        assert_eq!(resolve_hotkey_target(true, false, false, true), Some(ClipSourceKind::OwnStream));
        assert_eq!(resolve_hotkey_target(true, false, false, false), Some(ClipSourceKind::OwnStream));
    }
}
