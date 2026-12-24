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

use crate::Model;
use crate::live::voice::streams::OwnStreamPhase;
use crate::stores::toasts::{Severity, ToastAction};

fn model(cx: &App) -> Option<Model> {
    cx.try_global::<Model>().cloned()
}

/// Pure routing rule for the global `SaveClip` hotkey:
/// - Clip the **watched focused stream** if we aren't streaming, OR if Decibell is focused
///   and a watched stream is focused.
/// - Clip **our own stream** if we are streaming and Decibell is unfocused/minimized (e.g.
///   playing the streamed game) or no watched stream is focused.
pub fn resolve_hotkey_target(
    is_streaming: bool,
    has_watched_focused: bool,
    decibell_focused: bool,
) -> Option<ClipSourceKind> {
    if !is_streaming {
        has_watched_focused.then_some(ClipSourceKind::WatchedStream)
    } else if decibell_focused && has_watched_focused {
        Some(ClipSourceKind::WatchedStream)
    } else {
        Some(ClipSourceKind::OwnStream)
    }
}

/// Install model observers that keep `decibell-core`'s clip recorder synchronized with
/// settings, own UID, and the currently focused watched stream.
pub(crate) fn install(m: &Model, cx: &mut App) {
    // Initial sync.
    core_clips::configure(m.settings.read(cx).get().clips.clone());
    let uid = m.auth.read(cx).uid;
    if uid > 0 {
        core_clips::set_own_uid(uid);
    }

    // Settings → core clip config (enable/disable, duration, privacy flag, etc.).
    cx.observe(&m.settings, |settings, cx| {
        core_clips::configure(settings.read(cx).get().clips.clone());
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

    // Watching focused stream → core focused-stream ring buffer (at most 1 watched stream).
    let auth_for_watch = m.auth.clone();
    let streams_for_watch = m.live.voice.streams.clone();
    let users_for_watch = m.users.clone();
    cx.observe(&m.live.voice.watching, move |watching, cx| {
        let focused = watching.read(cx).focused;
        let own_uid = auth_for_watch.read(cx).uid;
        // Only treat another user's stream as the watched-focused buffer; our own stream
        // always uses the dedicated own-stream buffer.
        let target = focused.filter(|&u| u != own_uid);
        match target {
            Some(uid) => {
                let (width, height, fallback_name) = {
                    let sp = streams_for_watch.read(cx);
                    if let Some(loc) = sp.of_user(uid) {
                        (loc.info.width, loc.info.height, loc.info.owner_name.to_string())
                    } else if let Some(call_info) = sp.session(None, true).into_iter().find(|s| s.owner_uid == uid) {
                        (call_info.width, call_info.height, call_info.owner_name.to_string())
                    } else {
                        (1920, 1080, String::new())
                    }
                };
                let fallback = SharedString::from(if fallback_name.is_empty() {
                    format!("user_{uid}")
                } else {
                    fallback_name
                });
                let label = users_for_watch.read(cx).name_of(uid, &fallback).to_string();
                core_clips::set_focused_watched_stream(Some(uid.to_string()), uid, label, width, height);
            }
            None => {
                core_clips::set_focused_watched_stream(None, 0, String::new(), 0, 0);
            }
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
    let watched_focused = m.live.voice.watching.read(cx).focused.filter(|&u| u != own_uid);
    let decibell_focused = cx.active_window().is_some();

    let Some(target) = resolve_hotkey_target(is_streaming, watched_focused.is_some(), decibell_focused) else {
        m.toasts.update(cx, |t, cx| {
            t.info(
                "Nothing to clip",
                Some(SharedString::from("Start streaming or focus a watched stream first.")),
                cx,
            );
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
    fn hotkey_routing_matches_focus_and_streaming_rules() {
        // Not streaming: clips watched focused stream regardless of Decibell window focus.
        assert_eq!(resolve_hotkey_target(false, true, true), Some(ClipSourceKind::WatchedStream));
        assert_eq!(resolve_hotkey_target(false, true, false), Some(ClipSourceKind::WatchedStream));
        assert_eq!(resolve_hotkey_target(false, false, true), None);
        assert_eq!(resolve_hotkey_target(false, false, false), None);

        // Streaming + Decibell focused + watched stream focused -> watched stream.
        assert_eq!(resolve_hotkey_target(true, true, true), Some(ClipSourceKind::WatchedStream));

        // Streaming + Decibell unfocused/minimized (e.g. game focused) -> own stream,
        // even if a watched stream is also focused behind the scenes.
        assert_eq!(resolve_hotkey_target(true, true, false), Some(ClipSourceKind::OwnStream));

        // Streaming + no watched stream focused -> own stream whether Decibell is focused or not.
        assert_eq!(resolve_hotkey_target(true, false, true), Some(ClipSourceKind::OwnStream));
        assert_eq!(resolve_hotkey_target(true, false, false), Some(ClipSourceKind::OwnStream));
    }
}
