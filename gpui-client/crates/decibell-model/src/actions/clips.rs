//! Instant-replay stream clipping actions: settings sync, focused-stream buffer tracking,
//! smart hotkey target resolution, saving clips to disk with toast + "Edit / Share", and
//! opening the Clip Trimmer modal.

use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use decibell_attachments::clips::{PublishClipMeta, PublishedClipResponse};
use decibell_core::api::clips as core_clips;
use decibell_core::config::{ClipExportTracks, ClipSettings};
use decibell_core::events::{CommunityClipConfigPayload, CommunityClipInfoPayload};
use decibell_core::media::clip::{
    ClipSourceKind, ExportEditedClipRequest, ExportEditedClipResult, SavedClipInfo,
};
use gpui::{App, SharedString};

use crate::chat::composer::CoreAttachmentService;
use crate::live::voice::streams::OwnStreamPhase;
use crate::stores::navigation::{ActiveView, ClipsTab};
use crate::stores::overlays::ClipTrimmerContext;
use crate::stores::permissions::perm;
use crate::stores::toasts::{Severity, ToastAction};
use crate::{ChannelId, Model, ServerId, Uid};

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

/// Check whether server-side clipping is currently available for `kind` in our
/// connected community voice channel. Returns `Some((server, channel, streamer_uid))`
/// when the server has DVR enabled, the target stream is `clippable`, and we hold
/// `PERM_CREATE_CLIP` in that voice channel.
pub fn server_clip_target(kind: ClipSourceKind, cx: &App) -> Option<(ServerId, ChannelId, Uid)> {
    let m = model(cx)?;
    let (server, channel) = m.live.voice.session.read(cx).connected()?;
    let comm = m.community(server, cx)?;
    let cfg = &comm.clips.read(cx).config;
    if cfg.dvr_mode == 0 {
        return None;
    }
    let is_owner = comm.meta.read(cx).owner == m.auth.read(cx).uid && m.auth.read(cx).uid > 0;
    if !comm.channels.read(cx).permits(&channel, perm::CREATE_CLIP, is_owner) {
        return None;
    }
    let own_uid = m.auth.read(cx).uid;
    let streamer_uid = match kind {
        ClipSourceKind::OwnStream => {
            if matches!(m.live.voice.own_stream.read(cx).phase, OwnStreamPhase::Live(_)) && own_uid > 0 {
                own_uid
            } else {
                return None;
            }
        }
        ClipSourceKind::WatchedStream => {
            let w = m.live.voice.watching.read(cx);
            effective_watched_stream(w.focused, w.pip, w.list(), own_uid)?
        }
    };
    let sp = m.live.voice.streams.read(cx);
    let loc = sp.of_user(streamer_uid)?;
    if loc.server == server && loc.channel == channel && loc.info.clippable {
        Some((server, channel, streamer_uid))
    } else {
        None
    }
}

/// True when either server-side clipping (for any active clippable stream in the
/// connected voice channel) OR local clipping is available.
pub fn can_clip_stream(kind: ClipSourceKind, cx: &App) -> bool {
    if server_clip_target(kind, cx).is_some() {
        return true;
    }
    model(cx).is_some_and(|m| m.settings.read(cx).get().clips.enabled) && core_clips::has_buffer(kind)
}

/// Invoked when the global `Action::SaveClip` hotkey fires.
pub fn trigger_hotkey_clip(cx: &mut App) {
    let Some(m) = model(cx) else { return };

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

/// Save a clip from `kind` (`OwnStream` or `WatchedStream`).
/// Automatically uses **Server Clipping** when in a community voice channel whose
/// target stream is `clippable` (zero client RAM, zero gameplay upload), falling
/// back to **Local Clipping** (if enabled) for DM calls or non-DVR servers.
pub fn save_clip_for(kind: ClipSourceKind, cx: &mut App) {
    let Some(m) = model(cx) else { return };

    if let Some((server, channel, streamer_uid)) = server_clip_target(kind, cx) {
        let dur_secs = m.settings.read(cx).get().clips.duration_secs as i32;
        let toasts = m.toasts.clone();
        cx.spawn(async move |cx| {
            let res = core_clips::create_server_clip(
                server.wire(),
                channel.to_string(),
                streamer_uid,
                dur_secs,
                String::new(),
            )
            .await;
            if let Err(e) = res {
                let _ = cx.update(|cx| {
                    toasts.update(cx, |t, cx| {
                        t.error("Couldn't create server clip", Some(SharedString::from(e.to_string())), cx);
                    });
                });
            }
        })
        .detach();
        return;
    }

    if !m.settings.read(cx).get().clips.enabled {
        m.toasts.update(cx, |t, cx| {
            t.info(
                "Clipping unavailable for this stream",
                Some(SharedString::from(
                    "Server clipping isn't active on this stream, and Local Clipping is off in Settings → Local Clipping.",
                )),
                cx,
            );
        });
        return;
    }

    let voice_ctx = m.live.voice.session.read(cx).connected();
    let local_source_app = match kind {
        ClipSourceKind::OwnStream => m.live.voice.own_stream.read(cx).source_app.clone(),
        ClipSourceKind::WatchedStream => {
            let own_uid = m.auth.read(cx).uid;
            let w = m.live.voice.watching.read(cx);
            effective_watched_stream(w.focused, w.pip, w.list(), own_uid)
                .and_then(|uid| m.live.voice.streams.read(cx).of_user(uid).map(|l| l.info.source_app.to_string()))
                .filter(|s| !s.is_empty())
        }
    };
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
                let ctx_voice = voice_ctx.clone();
                let ctx_app = local_source_app.clone().map(SharedString::from);
                let action = ToastAction {
                    label: SharedString::from("Edit / Share"),
                    run: Rc::new(move |cx| {
                        overlays_for_action.update(cx, |o, cx| {
                            o.open_clip_trimmer_with_ctx(
                                ClipTrimmerContext {
                                    clip_id,
                                    server: ctx_voice.as_ref().map(|(s, _)| *s),
                                    channel_id: ctx_voice.as_ref().map(|(_, c)| c.clone()),
                                    initial_title: None,
                                    source_app: ctx_app.clone(),
                                    from_server_private: false,
                                },
                                cx,
                            );
                        });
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

// ── Community Server Clips Gallery & Management Actions ──────────────────────────────────────

pub fn open_server_clips_view(server: ServerId, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    m.nav.update(cx, |n, cx| {
        n.set_active_server(Some(server), cx);
        n.set_active_view(ActiveView::Clips, cx);
    });
    fetch_server_clips(server, cx);
}

pub fn open_server_clips_tab(server: ServerId, tab: ClipsTab, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    m.nav.update(cx, |n, cx| {
        n.set_active_server(Some(server), cx);
        n.set_clips_tab(tab, cx);
        n.set_active_view(ActiveView::Clips, cx);
    });
    fetch_server_clips(server, cx);
}

pub fn fetch_server_clips(server: ServerId, cx: &mut App) {
    crate::call::call(cx, core_clips::fetch_server_clips(server.wire()), |res, _| {
        if let Err(e) = res {
            log::warn!("fetch_server_clips: {e}");
        }
    });
}

pub fn delete_server_clip(server: ServerId, clip_id: i64, cx: &mut App) {
    crate::call::call(cx, core_clips::delete_server_clip(server.wire(), clip_id), |res, _| {
        if let Err(e) = res {
            log::warn!("delete_server_clip: {e}");
        }
    });
}

pub fn update_server_clip_config(server: ServerId, config: CommunityClipConfigPayload, cx: &mut App) {
    crate::call::call(cx, core_clips::update_server_clip_config(server.wire(), config), |res, _| {
        if let Err(e) = res {
            log::warn!("update_server_clip_config: {e}");
        }
    });
}

/// Fetch a clip's JPEG thumbnail (`GET /clips/<id>/thumbnail`) via the pinned attachment client.
pub fn fetch_server_clip_thumbnail(
    server: ServerId,
    clip_id: i64,
    on_done: impl FnOnce(Result<Vec<u8>, String>, &mut App) + 'static,
    cx: &mut App,
) {
    let Some(svc) = CoreAttachmentService::attachments() else {
        on_done(Err("Attachment service not ready.".into()), cx);
        return;
    };
    let server_wire = server.wire();
    let (tx, rx) = futures::channel::oneshot::channel();
    crate::core::spawn_detached(async move {
        let res = svc
            .fetch_clip_thumbnail(&server_wire, clip_id)
            .await
            .map(|b| b.to_vec())
            .map_err(|e| e.to_string());
        let _ = tx.send(res);
    });
    cx.spawn(async move |cx| {
        let res = rx.await.unwrap_or_else(|_| Err("Thumbnail fetch cancelled.".into()));
        let _ = cx.update(move |cx| on_done(res, cx));
    })
    .detach();
}

/// Lazy-download a private encrypted `.dcdvr` clip from the server, unseal its
/// `sealed_keys` using our local E2EE `KeyStore`, decrypt & mux locally into a playable
/// MP4 + separated per-speaker tracks, and open the Clip Trimmer & Audio Mixer.
pub fn download_and_open_server_private_clip(
    server: ServerId,
    clip: CommunityClipInfoPayload,
    on_finished: impl FnOnce(Result<(), String>, &mut App) + 'static,
    cx: &mut App,
) {
    let Some(m) = model(cx) else {
        on_finished(Err("Model unavailable.".into()), cx);
        return;
    };
    let Some(svc) = CoreAttachmentService::attachments() else {
        on_finished(Err("Attachment service not ready.".into()), cx);
        return;
    };
    let server_wire = server.wire();
    let fallback: SharedString = if clip.streamer_name.is_empty() {
        format!("user_{}", clip.streamer_uid).into()
    } else {
        clip.streamer_name.clone().into()
    };
    let source_label = m.users.read(cx).name_of(clip.streamer_uid, &fallback).to_string();
    let dvr_dir = std::env::temp_dir().join("decibell-server-clips");
    let dvr_path = dvr_dir.join(format!("priv_{}_{}.dcdvr", server_wire, clip.id));
    let clip_id = clip.id;
    let sealed_keys = clip.sealed_keys.clone();
    let streamer_uid = clip.streamer_uid;
    let width = clip.width;
    let height = clip.height;
    let codec_wire = (clip.codec as u8).max(1);
    let channel_id: Option<ChannelId> = if clip.channel_id.is_empty() {
        None
    } else {
        Some(clip.channel_id.clone().into())
    };
    let initial_title: Option<SharedString> = if clip.title.is_empty() {
        None
    } else {
        Some(clip.title.clone().into())
    };
    let source_app: Option<SharedString> = if clip.source_app.trim().is_empty() {
        None
    } else {
        Some(clip.source_app.trim().to_string().into())
    };

    let (tx, rx) = futures::channel::oneshot::channel::<Result<SavedClipInfo, String>>();
    crate::core::spawn_detached(async move {
        if !dvr_path.exists() {
            if let Err(e) = svc.download_clip_to_file(&server_wire, clip_id, &dvr_path).await {
                let _ = tx.send(Err(e.to_string()));
                return;
            }
        }
        let res = core_clips::open_server_private_clip(
            dvr_path,
            sealed_keys,
            clip_id,
            streamer_uid,
            source_label,
            width,
            height,
            codec_wire,
        )
        .await
        .map_err(|e| e.to_string());
        let _ = tx.send(res);
    });

    let overlays = m.overlays.clone();
    let toasts = m.toasts.clone();
    cx.spawn(async move |cx| {
        let res = rx.await.unwrap_or_else(|_| Err("Download cancelled.".into()));
        let _ = cx.update(move |cx| match res {
            Ok(saved) => {
                overlays.update(cx, |o, cx| {
                    o.open_clip_trimmer_with_ctx(
                        ClipTrimmerContext {
                            clip_id: saved.clip_id,
                            server: Some(server),
                            channel_id,
                            initial_title,
                            source_app,
                            from_server_private: true,
                        },
                        cx,
                    );
                });
                on_finished(Ok(()), cx);
            }
            Err(err) => {
                toasts.update(cx, |t, cx| {
                    t.error("Couldn't open server clip", Some(SharedString::from(err.clone())), cx);
                });
                on_finished(Err(err), cx);
            }
        });
    })
    .detach();
}

/// Download a published gallery MP4 clip to `dest_path` (either cache for inline playback
/// or user's chosen download path on disk).
pub fn download_server_gallery_clip(
    server: ServerId,
    clip_id: i64,
    dest_path: PathBuf,
    on_done: impl FnOnce(Result<PathBuf, String>, &mut App) + 'static,
    cx: &mut App,
) {
    let Some(svc) = CoreAttachmentService::attachments() else {
        on_done(Err("Attachment service not ready.".into()), cx);
        return;
    };
    let server_wire = server.wire();
    let (tx, rx) = futures::channel::oneshot::channel();
    crate::core::spawn_detached(async move {
        let res = if dest_path.exists() {
            Ok(dest_path)
        } else {
            svc.download_clip_to_file(&server_wire, clip_id, &dest_path)
                .await
                .map(|_| dest_path)
                .map_err(|e| e.to_string())
        };
        let _ = tx.send(res);
    });
    cx.spawn(async move |cx| {
        let res = rx.await.unwrap_or_else(|_| Err("Download cancelled.".into()));
        let _ = cx.update(move |cx| on_done(res, cx));
    })
    .detach();
}

/// Extracts a JPEG poster thumbnail (preferring 640 px long edge, capped at 512 KiB)
/// from a finalized clip MP4 using FFmpeg (`decibell-attachments`'s `FfmpegProbe`).
pub fn generate_clip_thumbnail_jpeg(mp4_path: &std::path::Path) -> Option<Vec<u8>> {
    use decibell_attachments::thumbs::{MediaProbe as _, ProbeSource, poster_facts};

    let probed = decibell_attachments::media_probe::FfmpegProbe.probe(
        ProbeSource::Path(mp4_path),
        decibell_attachments::AttachmentKind::Video,
    )?;
    let poster = probed.poster?;
    let w = if probed.width > 0 { probed.width } else { poster.width() };
    let h = if probed.height > 0 { probed.height } else { poster.height() };
    let facts = poster_facts(poster, w, h);
    // Prefer 640 px (crisp on gallery cards), else largest thumbnail within the 512 KiB server cap.
    const MAX_THUMB_BYTES: usize = 512 * 1024;
    if let Some((_, bytes)) = facts
        .thumbnails
        .iter()
        .find(|(sz, b)| *sz == 640 && !b.is_empty() && b.len() <= MAX_THUMB_BYTES)
    {
        return Some(bytes.clone());
    }
    facts
        .thumbnails
        .into_iter()
        .rev()
        .find(|(_, b)| !b.is_empty() && b.len() <= MAX_THUMB_BYTES)
        .map(|(_, b)| b)
}

/// Publish a finalized single-track MP4 clip to the community's Server Clips gallery.
#[allow(clippy::too_many_arguments)]
pub fn publish_clip_to_server_gallery(
    server: ServerId,
    channel_id: String,
    streamer_uid: i64,
    title: String,
    source_app: String,
    mp4_path: PathBuf,
    duration_ms: i32,
    width: u32,
    height: u32,
    codec: i32,
    thumbnail_jpeg: Option<Vec<u8>>,
    on_done: impl FnOnce(Result<PublishedClipResponse, String>, &mut App) + 'static,
    cx: &mut App,
) {
    let Some(svc) = CoreAttachmentService::attachments() else {
        on_done(Err("Attachment service not ready.".into()), cx);
        return;
    };
    let server_wire = server.wire();
    let meta = PublishClipMeta {
        title,
        channel_id,
        stream_id: format!("{streamer_uid}_screen"),
        streamer_uid,
        duration_ms,
        width,
        height,
        codec,
        source_app,
    };
    let (tx, rx) = futures::channel::oneshot::channel();
    crate::core::spawn_detached(async move {
        let thumb = match thumbnail_jpeg {
            Some(bytes) => Some(bytes),
            None => {
                let path = mp4_path.clone();
                tokio::task::spawn_blocking(move || generate_clip_thumbnail_jpeg(&path))
                    .await
                    .ok()
                    .flatten()
            }
        };
        let res = svc
            .publish_clip(&server_wire, meta, &mp4_path, thumb)
            .await
            .map_err(|e| e.to_string());
        let _ = tx.send(res);
    });
    cx.spawn(async move |cx| {
        let res = rx.await.unwrap_or_else(|_| Err("Publish cancelled.".into()));
        let _ = cx.update(move |cx| on_done(res, cx));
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

pub fn recent_clip_annotations(
    clip_id: u64,
) -> Vec<decibell_core::media::clip_annotations::ClipAnnotationEvent> {
    core_clips::recent_clip_annotations(clip_id)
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
    excluded_frequencies: Vec<u8>,
) -> Result<std::path::PathBuf, decibell_core::api::CoreError> {
    core_clips::render_preview_audio_wav(
        clip_id,
        include_stream_audio,
        include_voice,
        muted_speaker_uids,
        excluded_frequencies,
    )
    .await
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
    // Sync immediately to connected communities so toggling opt-out mid-session purges
    // this user's voice from active server DVR buffers without waiting for a mute click.
    crate::call::call(cx, decibell_core::api::voice::sync_clip_opt_out(), |res, _| {
        if let Err(e) = res {
            log::warn!("sync_clip_opt_out: {e}");
        }
    });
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
