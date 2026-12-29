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

/// Fetch recorded stream annotations for a recent clip (for Trimmer live vector preview).
pub fn recent_clip_annotations(
    clip_id: u64,
) -> Vec<crate::media::clip_annotations::ClipAnnotationEvent> {
    clip::recorder().recent_clip_annotations(clip_id)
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
    excluded_frequencies: Vec<u8>,
) -> Result<PathBuf, CoreError> {
    crate::rt::run(async move {
        crate::rt::spawn_blocking(move || {
            clip::recorder().render_preview_audio_wav(
                clip_id,
                include_stream_audio,
                include_voice,
                &muted_speaker_uids,
                &excluded_frequencies,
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

// ── Community Server-Side Clipping & Clips Gallery ──────────────────────────

async fn send_community_packet(
    server_id: &str,
    pkt_type: crate::net::proto::packet::Type,
    payload: crate::net::proto::packet::Payload,
) -> Result<(), CoreError> {
    let state_arc = crate::state::shared();
    let (write_tx, data) = {
        let s = state_arc.lock().await;
        let client = s.communities.get(server_id).ok_or_else(|| {
            CoreError::other(format!("Not connected to community {}", server_id))
        })?;
        let tx = client
            .connection_write_tx()
            .ok_or_else(|| CoreError::other("Community connection lost"))?;
        let pkt = crate::net::connection::build_packet(pkt_type, payload, None);
        (tx, pkt)
    };
    match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(CoreError::other("Connection closed")),
        Err(_) => Err(CoreError::other("Send timed out")),
    }
}

/// Ask the community server to freeze the rolling DVR buffer for `streamer_uid`
/// in `channel_id` into a private encrypted `.dcdvr` clip owned by us.
/// Automatically snapshots the rolling MLS `ClipEpochArchive` and seals it to
/// our own long-term X25519 identity key (zero-knowledge server escrow).
pub async fn create_server_clip(
    server_id: String,
    channel_id: String,
    streamer_uid: i64,
    duration_secs: i32,
    title: String,
) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let epochs = crate::media::frame_crypto::snapshot_clip_epochs();
        if epochs.is_empty() {
            return Err(CoreError::other(
                "No MLS voice encryption keys available yet. Wait a moment and try again.",
            ));
        }
        let sealed_keys = {
            let state_arc = crate::state::shared();
            let s = state_arc.lock().await;
            let identity = s
                .e2ee
                .store
                .as_ref()
                .and_then(|st| st.current())
                .ok_or_else(|| {
                    CoreError::other("Encryption keys are locked. Unlock E2EE to create server clips.")
                })?;
            crate::e2ee::clip_keys::seal_clip_keys(identity, &epochs).map_err(CoreError::other)?
        };
        send_community_packet(
            &server_id,
            crate::net::proto::packet::Type::ClipCreateReq,
            crate::net::proto::packet::Payload::ClipCreateReq(
                crate::net::proto::ClipCreateRequest {
                    channel_id,
                    streamer_uid,
                    duration_secs,
                    sealed_keys,
                    title,
                    thumbnail_jpeg: Vec::new(),
                },
            ),
        )
        .await
    })
    .await
}

/// Request `my_clips`, `gallery_clips`, and (for `PERM_MANAGE_CLIPS`) metadata-only
/// `unshared_clips` from a community server.
pub async fn fetch_server_clips(server_id: String) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_community_packet(
            &server_id,
            crate::net::proto::packet::Type::ClipListReq,
            crate::net::proto::packet::Payload::ClipListReq(crate::net::proto::ClipListRequest {}),
        )
        .await
    })
    .await
}

/// Delete a clip (owner or `PERM_MANAGE_CLIPS`) on a community server.
pub async fn delete_server_clip(server_id: String, clip_id: i64) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_community_packet(
            &server_id,
            crate::net::proto::packet::Type::ClipDeleteReq,
            crate::net::proto::packet::Payload::ClipDeleteReq(
                crate::net::proto::ClipDeleteRequest { clip_id },
            ),
        )
        .await
    })
    .await
}

/// Update server-side clipping configuration (`MANAGE_SERVER`).
pub async fn update_server_clip_config(
    server_id: String,
    config: crate::events::CommunityClipConfigPayload,
) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_community_packet(
            &server_id,
            crate::net::proto::packet::Type::ClipConfigUpdateReq,
            crate::net::proto::packet::Payload::ClipConfigUpdateReq(
                crate::net::proto::ClipConfigUpdateRequest {
                    config: Some(crate::net::proto::CommunityClipConfig {
                        dvr_mode: config.dvr_mode,
                        max_clippable_streams: config.max_clippable_streams,
                        max_duration_secs: config.max_duration_secs,
                        dvr_buffer_cap_mb: config.dvr_buffer_cap_mb,
                        clip_storage_cap_mb: config.clip_storage_cap_mb,
                        private_retention_days: config.private_retention_days,
                        gallery_retention_days: config.gallery_retention_days,
                    }),
                },
            ),
        )
        .await
    })
    .await
}

/// Unseal `sealed_keys` with our local E2EE `KeyStore`, decrypt the downloaded `.dcdvr`
/// file on a blocking worker, and import it into the local `RecentClip` cache so the
/// Clip Trimmer & Per-Speaker Audio Mixer opens it identically to a local clip.
pub async fn open_server_private_clip(
    dvr_path: PathBuf,
    sealed_keys: Vec<u8>,
    server_clip_id: i64,
    streamer_uid: i64,
    source_label: String,
    width: u32,
    height: u32,
    codec_wire: u8,
) -> Result<SavedClipInfo, CoreError> {
    crate::rt::run(async move {
        let (own_uid, epochs) = {
            let state_arc = crate::state::shared();
            let s = state_arc.lock().await;
            let store = s.e2ee.store.as_ref().ok_or_else(|| {
                CoreError::other("Encryption keys are locked. Unlock E2EE to open private clips.")
            })?;
            let opened = crate::e2ee::clip_keys::open_clip_keys(store, &sealed_keys)
                .map_err(CoreError::other)?;
            let plain_epochs: Vec<(u32, [u8; 32])> = opened.into_iter().map(|(e, k)| (e, *k)).collect();
            (s.uid, plain_epochs)
        };
        let meta = clip::ServerDvrClipMeta {
            server_clip_id,
            streamer_uid,
            source_label,
            width,
            height,
            codec_wire,
            own_uid,
        };
        crate::rt::spawn_blocking(move || clip::recorder().import_server_dvr_clip(&dvr_path, &epochs, &meta))
            .await
            .map_err(|e| CoreError::other(format!("Server clip decrypt worker panicked: {e}")))?
            .map_err(CoreError::other)
    })
    .await
}
