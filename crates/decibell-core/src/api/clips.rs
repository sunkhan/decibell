//! Stream clipping commands: configure buffers, track focused watched stream, save replay
//! clips to disk, and trim / re-export clips with per-speaker audio toggles.

use std::path::PathBuf;

use crate::api::CoreError;
use crate::config::ClipSettings;
use crate::media::clip::{
    self, ClipSourceKind, ExportEditedClipRequest, ExportEditedClipResult, SavedClipInfo,
};

/// Sync the clipping configuration immediately into the media recorder (called on boot and on
/// every settings change). Disabling frees all rolling buffers immediately.
pub fn configure(settings: ClipSettings) {
    clip::recorder().apply_settings(settings);
}

/// Record the signed-in account UID so own-voice clip buffers are tagged accurately.
pub fn set_own_uid(uid: i64) {
    clip::recorder().set_own_uid(uid);
}

/// Inform the recorder which watched stream is currently focused (at most one watched stream
/// is buffered at a time, alongside our own outgoing stream). Passing `None` frees the watched
/// stream buffer immediately.
pub fn set_focused_watched_stream(
    stream_key: Option<String>,
    streamer_uid: i64,
    source_label: String,
    width: u32,
    height: u32,
) {
    clip::recorder().set_focused_watched_stream(stream_key, streamer_uid, source_label, width, height);
}

/// Whether the given stream source currently has buffered video frames ready to clip.
pub fn has_buffer(kind: ClipSourceKind) -> bool {
    clip::recorder().has_buffer(kind)
}

/// Default OS directory for saved clips (`Videos/Decibell Clips` or `<user_data>/clips`).
pub fn default_clips_dir() -> PathBuf {
    clip::default_clips_dir()
}

/// Resolve the active clips folder (configured path or default).
pub fn resolve_clips_dir(configured: &str) -> PathBuf {
    clip::resolve_clips_dir(configured)
}

/// Save a replay clip for `kind` directly to the configured clips folder on a blocking worker.
pub async fn save_clip(kind: ClipSourceKind) -> Result<SavedClipInfo, CoreError> {
    crate::rt::run(async move {
        crate::rt::spawn_blocking(move || clip::recorder().save_clip(kind))
            .await
            .map_err(|e| CoreError::other(format!("Clip save worker panicked: {e}")))?
            .map_err(CoreError::other)
    })
    .await
}

/// Look up a recently saved clip in the session LRU (for opening the Trimmer).
pub fn recent_clip(clip_id: u64) -> Option<SavedClipInfo> {
    clip::recorder().recent_clip(clip_id)
}

/// List recently saved clips (newest first).
pub fn list_recent_clips() -> Vec<SavedClipInfo> {
    clip::recorder().list_recent_clips()
}

/// Trim and/or re-mix audio (excluding muted speakers) for a recent clip on a blocking worker.
pub async fn export_edited_clip(
    req: ExportEditedClipRequest,
) -> Result<ExportEditedClipResult, CoreError> {
    crate::rt::run(async move {
        crate::rt::spawn_blocking(move || clip::recorder().export_edited_clip(&req))
            .await
            .map_err(|e| CoreError::other(format!("Clip export worker panicked: {e}")))?
            .map_err(CoreError::other)
    })
    .await
}

/// Render a lightweight temporary WAV audio mix for live Trimmer preview when the user toggles
/// stream audio or individual voice speakers.
pub async fn render_preview_audio_wav(
    clip_id: u64,
    include_stream_audio: bool,
    include_voice: bool,
    muted_speaker_uids: Vec<i64>,
) -> Result<PathBuf, CoreError> {
    crate::rt::run(async move {
        crate::rt::spawn_blocking(move || {
            clip::recorder().render_preview_audio_wav(
                clip_id,
                include_stream_audio,
                include_voice,
                &muted_speaker_uids,
            )
        })
        .await
        .map_err(|e| CoreError::other(format!("Clip preview worker panicked: {e}")))?
        .map_err(CoreError::other)
    })
    .await
}

/// Sweep stale temporary clip preview WAVs and share MP4s (> 24 h old).
/// Synchronous filesystem sweep — call from a background worker.
pub fn cleanup_stale_temp_files() {
    clip::cleanup_stale_temp_files();
}
