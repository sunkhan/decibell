//! Streaming commands (PR8 — post-FFmpeg-removal shape).
//!
//! Capture + encode live in the renderer (Chromium's `getDisplayMedia`
//! + `WebCodecs.VideoEncoder`). Native side handles:
//!  - Wire signalling: StartStreamReq, StopStreamReq, WatchStreamReq,
//!    StopWatchingReq, StreamThumbnailUpdate.
//!  - Packetisation: `send_video_frame` accepts encoded chunks from
//!    the renderer and emits them onto the media UDP socket via
//!    `VideoEngine`.
//!  - Caps storage: encode + decode caps come from the renderer's
//!    WebCodecs probes (`set_encoder_caps`, `set_decoder_caps`); they
//!    live on AppState and feed JoinVoiceRequest's ClientCapabilities.

use crate::api::CoreError;
use crate::media::caps::{CodecCap, CodecKind};
use crate::media::VideoEngine;
use crate::net::connection::build_packet;
use crate::net::proto::{packet, *};
use crate::state;

#[cfg(target_os = "windows")]
use crate::media::capture_audio_wasapi;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use crate::media::AudioStreamEngine;

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct StartScreenShareArgs {
    /// Community + channel to announce in. Both absent during a DM call —
    /// the renderer announces over central with CALL_SIGNAL STREAM_START
    /// instead, and the peer is the only receiver.
    pub server_id: Option<String>,
    pub channel_id: Option<String>,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub video_bitrate_kbps: u32,
    pub share_audio: bool,
    pub audio_bitrate_kbps: u32,
    /// VideoCodec byte: 1=H264_HW, 2=H264_SW, 3=H265, 4=AV1.
    /// 0 means "no enforcement, LCD picker chooses initial codec".
    pub initial_codec: u8,
    /// 0 = no enforcement, otherwise locks the stream to this codec.
    pub enforced_codec: u8,
    /// Chromium desktopCapturer source id ("screen:N:0" or "window:HWND:0").
    /// Required on Windows where native opens the source via WGC.
    /// Optional on Linux/macOS where the renderer's getDisplayMedia
    /// handles the picker via xdg-desktop-portal / ScreenCaptureKit.
    pub source_id: Option<String>,
    /// Linux-only opt-in: when true, native PipeWire/portal capture +
    /// FFmpeg (NVENC/VAAPI) encoding runs instead of the renderer's
    /// WebCodecs path (the renderer skips getDisplayMedia + VideoEncoder
    /// and does not pump `send_video_frame`). The renderer sets this when
    /// a hardware encoder was probed and the user hasn't opted out.
    /// Ignored on Windows (always native) and macOS (always renderer).
    pub native_encode: Option<bool>,
    /// Embed the mouse cursor in the captured video. Honoured by the
    /// native capture paths (XDG portal cursor_mode / wlr overlay_cursor /
    /// Windows WGC SetIsCursorCaptureEnabled). Defaults to true (show).
    pub include_cursor: Option<bool>,
    /// A 5 fps stream (5 fps under Advanced): tune the native encoder for
    /// detail over motion (quality preset, a keyframe a minute, a 4K ceiling
    /// for H.264; see bitrate_preset::detail_opts). Absent = false.
    pub detail: Option<bool>,
    /// Unsubsampled 4:4:4 chroma mode (`Crisp 4:4:4`, HEVC Range Extensions)
    /// for crisp colored text, code, and art/design. Absent = false.
    pub chroma_444: Option<bool>,
    /// Share-audio application filter: mode (`selected` | `all_except` |
    /// `all`) and the ticked app identities. Both absent → the filter last
    /// stored on AppState (`set_stream_audio_filter`) applies; otherwise
    /// this pair replaces it. Unknown mode → `all`.
    pub audio_mode: Option<String>,
    pub audio_apps: Option<Vec<String>>,
    /// Allow viewers to request remote game takeover during this stream.
    /// Absent = false; ignored on platforms that cannot host (e.g. Linux X11).
    pub takeover_enabled: Option<bool>,
    /// When true (and `takeover_enabled` is true), only accepted friends can
    /// send remote control requests. Absent = false.
    pub takeover_friends_only: Option<bool>,
    /// Allow viewers to draw live annotations on this stream. Absent = true.
    pub annotations_enabled: Option<bool>,
    /// When true, only accepted friends may annotate this stream. Absent = false.
    pub annotations_friends_only: Option<bool>,
    /// Optional in-memory list of globally blocked annotator UIDs (avoids reading
    /// config from disk when starting/moving a stream). Absent = fall back to disk.
    pub blocked_annotators: Option<Vec<i64>>,
    /// Auto bitrate mode: when true (default when absent), uses the perceptual
    /// sweet-spot ceiling for `(resolution, fps, codec)` and enables AIMD
    /// adaptive congestion control underneath it. When false (Manual mode),
    /// locks the encoder to `video_bitrate_kbps` with AIMD disabled.
    pub auto_bitrate: Option<bool>,
    /// Allow the community server to buffer this stream for server-side clipping.
    /// Defaults to true when absent.
    pub allow_clipping: Option<bool>,
    /// Use shorter 4 s periodic IDR cadence for high-FPS streams when community
    /// server DVR clipping / Live Rewind is active. Absent = false.
    pub clippable_gop: Option<bool>,
    /// Captured window/game name when streaming a single window directly; None/empty for screenshares.
    pub source_app: Option<String>,
}

/// What `start_screen_share` encodes at: the requested size, or for
/// "Source" (0×0 on the native paths) the captured source's own size within
/// the encoder's ceiling. The renderer announces these to a DM-call peer.
#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct StartScreenShareResult {
    pub width: u32,
    pub height: u32,
    /// The VideoCodec byte the stream is encoded in. The requested one,
    /// except when a native start fell through to the software encoder
    /// (AV1), which it only does when `enforced_codec` is 0. The renderer
    /// path echoes `initial_codec`.
    pub codec: u8,
    /// The native encoder in use, for the UI: "NVENC (NVIDIA)",
    /// "VAAPI (AMD)", "Quick Sync (Intel)", "AMF (AMD)",
    /// "Software (SVT-AV1)". Empty on the renderer (WebCodecs) path.
    pub encoder: String,
}

/// Snapshot the local user's persistent blocked-annotator UIDs (capped at 256) so the
/// community server can drop blocked watchers before their very first packet.
fn initial_blocked_annotators() -> Vec<i64> {
    crate::config::load()
        .ok()
        .map(|c| {
            c.settings
                .annotation_blocked_uids
                .into_iter()
                .filter(|&u| u > 0)
                .take(256)
                .collect()
        })
        .unwrap_or_default()
}

fn resolve_blocked_annotators(passed: Option<&[i64]>) -> Vec<i64> {
    match passed {
        Some(uids) => uids.iter().copied().filter(|&u| u > 0).take(256).collect(),
        None => initial_blocked_annotators(),
    }
}

/// Build a `StartStreamReq` packet from the live engine's stored metadata
/// (used for mid-stream resolution/FPS/source/audio updates).
fn announced_meta_packet(
    meta: &crate::media::AnnouncedStreamMeta,
    channel_id: String,
) -> Vec<u8> {
    let (annotations_enabled, annotations_friends_only) = crate::annotations::host_policy();
    build_packet(
        packet::Type::StartStreamReq,
        packet::Payload::StartStreamReq(StartStreamRequest {
            channel_id,
            target_fps: meta.fps as i32,
            target_bitrate_kbps: meta.video_bitrate_kbps as i32,
            has_audio: meta.has_audio,
            resolution_width: meta.width,
            resolution_height: meta.height,
            chosen_codec: meta.chosen_codec as i32,
            enforced_codec: meta.enforced_codec as i32,
            takeover_enabled: meta.takeover_enabled
                && matches!(
                    crate::remote_input::host_support(),
                    crate::remote_input::HostSupport::Supported
                ),
            takeover_friends_only: meta.takeover_friends_only,
            annotations_enabled,
            annotations_friends_only,
            blocked_annotators: meta.blocked_annotators.clone(),
            allow_clipping: meta.allow_clipping,
            source_app: meta.source_app.clone(),
        }),
        None,
    )
}

/// The StartStreamReq announcing this stream, with the size it encodes at
/// and the codec it is encoded in.
fn start_stream_packet(
    args: &StartScreenShareArgs,
    channel_id: String,
    width: u32,
    height: u32,
    chosen_codec: u8,
    target_bitrate_kbps: u32,
) -> Vec<u8> {
    let annotations_enabled = args.annotations_enabled.unwrap_or(true);
    let annotations_friends_only = args.annotations_friends_only.unwrap_or(false);
    crate::annotations::set_host_policy(annotations_enabled, annotations_friends_only);
    build_packet(
        packet::Type::StartStreamReq,
        packet::Payload::StartStreamReq(StartStreamRequest {
            channel_id,
            target_fps: args.fps as i32,
            target_bitrate_kbps: target_bitrate_kbps as i32,
            has_audio: args.share_audio,
            resolution_width: width,
            resolution_height: height,
            chosen_codec: chosen_codec as i32,
            enforced_codec: args.enforced_codec as i32,
            takeover_enabled: args.takeover_enabled.unwrap_or(false)
                && matches!(crate::remote_input::host_support(), crate::remote_input::HostSupport::Supported),
            takeover_friends_only: args.takeover_friends_only.unwrap_or(false),
            annotations_enabled,
            annotations_friends_only,
            blocked_annotators: resolve_blocked_annotators(args.blocked_annotators.as_deref()),
            allow_clipping: args.allow_clipping.unwrap_or(true),
            source_app: args.source_app.clone().unwrap_or_default(),
        }),
        None,
    )
}

pub async fn start_screen_share(args: StartScreenShareArgs) -> Result<StartScreenShareResult, CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        // Linux / macOS native encode: defer engine storage so blocking capture
        // startup (XDG portal on Linux, ScreenCaptureKit on macOS) runs off the
        // AppState lock and off the Tokio async worker thread.
        let native_linux = cfg!(target_os = "linux") && args.native_encode.unwrap_or(false);
        let native_macos = cfg!(target_os = "macos") && args.native_encode.unwrap_or(true);
        // Native encode: resolve what to open BEFORE taking the AppState
        // lock (and, on Linux, before the portal dialog). The probe
        // test-encodes on real hardware (hundreds of ms); its result is
        // cached for the process and on disk, so this only probes (off the
        // runtime) the first time on a machine, or after a driver change.
        let chroma_444 = args.chroma_444.unwrap_or(false);
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        let native_plan = if native_linux
            || (cfg!(any(target_os = "windows", target_os = "macos"))
                && args.native_encode.unwrap_or(true))
        {
            let probed = crate::rt::spawn_blocking(crate::media::encoder_probe::cached)
                .await
                .map_err(|e| CoreError::other(format!("encoder probe failed: {e}")))?;
            // A plan that could not be made (nothing encodes the codec) is
            // reported where the encoder used to be picked: after the
            // session checks below, so their errors still come first.
            Some(native_start_plan(&probed, args.initial_codec, args.enforced_codec, chroma_444))
        } else {
            None
        };
        // What the stream is announced as. The native paths overwrite it
        // with what they started on.
        #[allow(unused_mut)]
        let mut started_codec = args.initial_codec;
        #[allow(unused_mut)]
        let mut started_encoder = String::new();
        #[allow(unused_mut)]
        let mut announced_bitrate_kbps = args.video_bitrate_kbps;
        #[allow(unused_variables)]
        let auto_bitrate = args.auto_bitrate.unwrap_or(true);
        let (announce, deferred_engine, session_id, size) = {
            let mut s = state_arc.lock().await;
            if s.video_engine.is_some() {
                return Err(CoreError::other("Already sharing screen"));
            }
            // Resolve the share-audio app filter before anything else so the
            // capture starts with the right rule instead of correcting itself
            // a moment later. Stored back so the live popover and the next
            // stream see the same value.
            if args.audio_mode.is_some() || args.audio_apps.is_some() {
                s.stream_audio_filter = crate::media::stream_audio_filter::StreamAudioFilter::from_args(
                    args.audio_mode.as_deref(),
                    args.audio_apps.as_deref(),
                );
            }
            let in_call = s.active_call.is_some();
            let voice = s.voice_engine.as_ref().ok_or_else(|| {
                CoreError::other("Must be in a voice channel or call to share screen")
            })?;
            let media_socket = voice.media_socket();
            // Our watchers' keyframe requests come in on the session's video
            // receive thread, which runs while this demand is held.
            let recv_demand = voice.video_recv_demand();
            // Stream audio rides the voice UDP socket — receivers demux by
            // packet type (STREAM_AUDIO = 6) in the main voice pipeline.
            // Grabbed alongside media_socket so we don't have to re-borrow
            // `voice` after `s.video_engine = ...` consumes the mutable
            // state. Sender ID gets a second clone because VideoEngine::start
            // takes ownership of the first.
            #[cfg(target_os = "windows")]
            let voice_socket = voice.voice_socket();
            let sender_id = voice.sender_id().to_string();
            #[cfg(target_os = "windows")]
            let audio_sender_id = sender_id.clone();
            // Our media key (the uid, as the relay stamps it): it names our own
            // frames for the self-preview, like everyone else's.
            if s.uid <= 0 {
                return Err(CoreError::other("Not authenticated"));
            }
            let self_key = s.uid.to_string();
            // Community channel: the MLS epoch keys seal every frame; a DM call
            // has no group (its socket is sealed instead).
            let mls_ring = s.voice_mls.as_ref().map(|h| h.ring.clone());

            // Community announcement (StartStreamReq). Skipped in a DM call:
            // the P2P peer learns about the stream via CALL_SIGNAL from the
            // renderer, and there is no community session to tell. The packet
            // itself is built once the encoded size is known (a "Source"
            // stream's size comes from the capture).
            let announce: Option<(tokio::sync::mpsc::Sender<Vec<u8>>, String)> = if in_call {
                None
            } else {
                let server_id = args.server_id.as_deref().ok_or_else(|| {
                    CoreError::invalid("server_id required outside a call")
                })?;
                let channel_id = args.channel_id.clone().ok_or_else(|| {
                    CoreError::invalid("channel_id required outside a call")
                })?;
                let client = s.communities.get(server_id).ok_or_else(|| {
                    CoreError::other(format!("Not connected to community {}", server_id))
                })?;
                let tx = client.connection_write_tx().ok_or_else(|| {
                    CoreError::other("Community connection lost")
                })?;
                Some((tx, channel_id))
            };
            // Overwritten by the native Windows start below; the Linux native
            // start resolves its own after the lock.
            #[allow(unused_mut)]
            let mut size = (args.width, args.height);

            let mut engine =
                VideoEngine::start(media_socket, sender_id, self_key, mls_ring.clone(), Some(recv_demand));
            engine.set_frame_rate(args.fps);
            engine.set_total_bitrate(args.video_bitrate_kbps);
            let session_id = engine.session_id();
            // Remember where the stream is announced so a later stop without
            // ids (main process, after a renderer reload/crash) can still tell
            // the community. A DM call has no community target.
            if !in_call {
                if let (Some(server_id), Some(channel_id)) = (&args.server_id, &args.channel_id) {
                    engine.set_announce_target(Some((server_id.clone(), channel_id.clone())));
                }
            }

            // Windows: spin up the native capture + encoder pipeline. The
            // renderer never calls send_video_frame on Windows — capture
            // and encode happen here. On Linux/macOS the renderer keeps
            // owning capture (getDisplayMedia) and encode (WebCodecs) and
            // pumps frames via send_video_frame; nothing native-side to do
            // beyond constructing VideoEngine.
            //
            // native_encode=false is now honoured on Windows too: the
            // renderer's WebCodecs fallback (native start failed, or the
            // `decibell.win_native_encode` opt-out) drives capture + encode
            // itself and only needs the announcement + VideoEngine sender.
            // Stream audio currently only exists on the native path, so the
            // fallback streams without audio — degradation, not a blocker.
            // None defaults to true so older callers keep the native path.
            #[cfg(target_os = "windows")]
            if let Some(plan) = &native_plan {
                let source_id = args.source_id.as_deref().ok_or_else(|| {
                    CoreError::invalid("source_id required on Windows")
                })?;
                let plan = plan.as_ref().map_err(|e| e.clone())?;
                // The plan is the probe's answer for the requested codec
                // (initial_codec 0 = the first codec with a working
                // encoder), in fallthrough order; start_windows opens the
                // first that works.
                let detail = args.detail.unwrap_or(false);
                let choices: Vec<crate::media::encoder_thread::EncoderChoice> = plan
                    .iter()
                    .map(|c| crate::media::encoder_thread::EncoderChoice {
                        candidate: c.candidate,
                        encoder_name: c.encoder_name.clone(),
                        codec: c.codec,
                        label: c.label.clone(),
                        ceiling: if detail && c.hardware {
                            crate::media::encode_util::DETAIL_CEILING
                        } else {
                            c.ceiling
                        },
                    })
                    .collect();
                // Arm the own-stream clip buffer BEFORE starting the encoder so Frame #0
                // IDR is never dropped or wiped when the encoder emits immediately.
                crate::media::clip::recorder().start_own_stream(s.uid, args.width, args.height);
                let (w, h, started, eff_total_kbps) = match engine.start_windows(
                    source_id,
                    &choices,
                    args.width,
                    args.height,
                    args.fps,
                    args.video_bitrate_kbps,
                    auto_bitrate,
                    detail,
                    chroma_444,
                    args.clippable_gop.unwrap_or(false),
                    args.include_cursor.unwrap_or(true),
                ) {
                    Ok(res) => res,
                    Err(e) => {
                        crate::media::clip::recorder().stop_own_stream();
                        return Err(CoreError::other(e));
                    }
                };
                size = (w, h);
                started_codec = started.codec as u8;
                started_encoder = started.label;
                announced_bitrate_kbps = eff_total_kbps;

                // Stream audio: the process-loopback mixer captures whatever the
                // user's app filter allows (AppState::stream_audio_filter — set
                // from this call's audio_mode/audio_apps or the live popover),
                // always excluding our own process tree so participants don't
                // hear themselves echoed back. The picked window no longer
                // scopes the audio by itself; the picker flags its owner and
                // the user decides.
                //
                // Audio failures here are non-fatal: video keeps streaming,
                // the warning logs and the user gets a stream with no
                // audio. Better than the whole start failing because of an
                // audio device hiccup.
                if args.share_audio {
                    let filter = s.stream_audio_filter.clone();
                    match capture_audio_wasapi::ProcessLoopbackMixer::start(filter) {
                        Ok((frame_rx, mixer)) => {
                            log::info!("[stream-audio] process-loopback mixer started");
                            s.audio_stream_engine = Some(AudioStreamEngine::start(
                                frame_rx,
                                voice_socket,
                                audio_sender_id,
                                args.audio_bitrate_kbps,
                                Some(Box::new(mixer)),
                                mls_ring.clone(),
                            ));
                        }
                        Err(e) => {
                            log::warn!("[stream-audio] mixer start failed: {}", e);
                        }
                    }
                }
            }
            #[cfg(not(any(target_os = "windows", target_os = "macos")))]
            {
                // source_id is ignored on the renderer (WebCodecs) path;
                // getDisplayMedia handles the picker there.
                let _ = args.source_id;
            }

            // Linux and macOS native encode are attached AFTER the lock (below)
            // because portal / ScreenCaptureKit startup blocks — so defer storing
            // the engine. Every other path stores it here under the lock.
            if native_linux || native_macos {
                (announce, Some(engine), session_id, size)
            } else {
                let own_uid = s.uid;
                crate::media::clip::recorder().start_own_stream(own_uid, size.0, size.1);
                engine.set_announced_meta(crate::media::AnnouncedStreamMeta {
                    fps: args.fps,
                    width: size.0,
                    height: size.1,
                    video_bitrate_kbps: announced_bitrate_kbps,
                    has_audio: args.share_audio && s.audio_stream_engine.is_some(),
                    chosen_codec: started_codec,
                    enforced_codec: args.enforced_codec,
                    takeover_enabled: args.takeover_enabled.unwrap_or(false),
                    takeover_friends_only: args.takeover_friends_only.unwrap_or(false),
                    blocked_annotators: resolve_blocked_annotators(args.blocked_annotators.as_deref()),
                    allow_clipping: args.allow_clipping.unwrap_or(true),
                    source_app: args.source_app.clone().unwrap_or_default(),
                    auto_bitrate,
                    detail: args.detail.unwrap_or(false),
                    chroma_444,
                    clippable_gop: args.clippable_gop.unwrap_or(false),
                    requested_size: (args.width, args.height),
                });
                s.video_engine = Some(engine);
                (announce, None, session_id, size)
            }
        };

        // Linux native: bring up the portal + capture pipeline FIRST, then
        // announce. We must not hold the AppState lock across the portal
        // dialog (it blocks on the user for seconds), and we must not announce
        // before the pipeline is live — otherwise watchers (and the streamer's
        // own UI) see a "streaming" presence with no frames, and a portal
        // cancel would leave a dangling StartStreamReq. On start_linux failure
        // the owned `engine` drops here → Drop clears the frame sink.
        #[cfg(target_os = "linux")]
        if let Some(mut engine) = deferred_engine {
            let plan = native_plan.transpose()?.unwrap_or_default();
            // A "Source" stream is kept within the first choice's ceiling
            // (hardware: 4K; software: what the CPU is allowed).
            let ceiling = plan.first().map_or((3840, 2160), |c| c.ceiling);
            let adapters = crate::media::encoder_probe::adapters();
            let choices: Vec<crate::media::encoder_thread_linux::EncoderChoice> = plan
                .iter()
                .map(|c| crate::media::encoder_thread_linux::EncoderChoice {
                    candidate: c.candidate,
                    target: crate::media::encoder_probe::target_for(c.candidate, &adapters),
                    codec: c.codec,
                    label: c.label.clone(),
                })
                .collect();
            let own_uid_linux = state_arc.lock().await.uid;
            crate::media::clip::recorder().start_own_stream(own_uid_linux, args.width, args.height);
            let (width, height, started, eff_total_kbps) = match engine
                .start_linux(
                    args.source_id.as_deref().unwrap_or(""),
                    choices,
                    args.width,
                    args.height,
                    ceiling,
                    args.fps,
                    args.video_bitrate_kbps,
                    auto_bitrate,
                    args.detail.unwrap_or(false),
                    chroma_444,
                    args.clippable_gop.unwrap_or(false),
                    args.include_cursor.unwrap_or(true),
                    args.takeover_enabled.unwrap_or(false),
                )
                .await
            {
                Ok(res) => res,
                Err(e) => {
                    crate::media::clip::recorder().stop_own_stream();
                    return Err(CoreError::other(e));
                }
            };

            // Stream audio (Linux): PipeWire tap of the applications the user's
            // filter allows, always minus Decibell's own output so watchers
            // don't hear themselves. The filter is the only audio rule for BOTH
            // window and monitor captures — the XDG portal hands us an opaque
            // video node with no window/PID/app identity, so the picked window
            // can't be mapped to its app here (Windows can). Non-fatal: a
            // capture failure logs and the video stream keeps running without
            // audio.
            let audio_engine = if args.share_audio {
                // Grab the voice socket + sender id + filter under a brief lock,
                // then release it before the (~100 ms) PipeWire capture +
                // null-sink setup so we don't stall other commands.
                let voice_ctx = {
                    let s = state_arc.lock().await;
                    let filter = s.stream_audio_filter.clone();
                    let mls_ring = s.voice_mls.as_ref().map(|h| h.ring.clone());
                    s.voice_engine
                        .as_ref()
                        .map(|v| (v.voice_socket(), v.sender_id().to_string(), filter, mls_ring))
                };
                match voice_ctx {
                    Some((voice_socket, audio_sender_id, filter, mls_ring)) => {
                        match crate::media::capture_audio_pipewire::start_system_audio_capture(filter) {
                            Ok((frame_rx, tap)) => {
                                log::info!("[video-linux] sharing app audio (PipeWire tap minus self)");
                                Some(crate::media::AudioStreamEngine::start(
                                    frame_rx,
                                    voice_socket,
                                    audio_sender_id,
                                    args.audio_bitrate_kbps,
                                    Some(Box::new(tap)),
                                    mls_ring,
                                ))
                            }
                            Err(e) => {
                                log::warn!(
                                    "[video-linux] system audio capture failed ({e}); video continues without audio"
                                );
                                None
                            }
                        }
                    }
                    None => None,
                }
            } else {
                None
            };

            // Announced as requested ("auto" stays 0, as before), unless
            // the start fell through to another codec (software AV1).
            let announced_codec = if args.initial_codec == 0 { 0 } else { started.codec as u8 };
            if let Some((write_tx, channel_id)) = announce {
                let data = start_stream_packet(&args, channel_id, width, height, announced_codec, eff_total_kbps);
                match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => {
                        crate::media::clip::recorder().stop_own_stream();
                        return Err(CoreError::other("Connection closed"));
                    }
                    Err(_) => {
                        crate::media::clip::recorder().stop_own_stream();
                        return Err(CoreError::other("Send timed out"));
                    }
                }
            }
            let mut s = state_arc.lock().await;
            let own_uid = s.uid;
            crate::media::clip::recorder().start_own_stream(own_uid, width, height);
            engine.set_announced_meta(crate::media::AnnouncedStreamMeta {
                fps: args.fps,
                width,
                height,
                video_bitrate_kbps: eff_total_kbps,
                has_audio: audio_engine.is_some(),
                chosen_codec: started.codec as u8,
                enforced_codec: args.enforced_codec,
                takeover_enabled: args.takeover_enabled.unwrap_or(false),
                takeover_friends_only: args.takeover_friends_only.unwrap_or(false),
                blocked_annotators: resolve_blocked_annotators(args.blocked_annotators.as_deref()),
                allow_clipping: args.allow_clipping.unwrap_or(true),
                source_app: args.source_app.clone().unwrap_or_default(),
                auto_bitrate,
                detail: args.detail.unwrap_or(false),
                chroma_444,
                clippable_gop: args.clippable_gop.unwrap_or(false),
                requested_size: (args.width, args.height),
            });
            s.video_engine = Some(engine);
            if let Some(a) = audio_engine {
                s.audio_stream_engine = Some(a);
            }
            let target = args
                .source_id
                .as_deref()
                .and_then(|id| crate::media::source_id::parse(id).ok());
            crate::remote_input::set_host_streaming(
                true,
                target,
                args.takeover_enabled.unwrap_or(false),
                args.takeover_friends_only.unwrap_or(false),
            );
            return Ok(StartScreenShareResult {
                width,
                height,
                codec: started.codec as u8,
                encoder: started.label,
            });
        }
        #[cfg(target_os = "macos")]
        if let Some(mut engine) = deferred_engine {
            let source_id = args
                .source_id
                .clone()
                .ok_or_else(|| CoreError::invalid("source_id required on macOS"))?;
            let plan = native_plan.transpose()?.unwrap_or_default();
            let detail = args.detail.unwrap_or(false);
            let choices: Vec<_> = plan
                .iter()
                .map(|c| {
                    let ceiling = if detail && c.hardware {
                        crate::media::encode_util::DETAIL_CEILING
                    } else {
                        c.ceiling
                    };
                    (c.candidate, c.codec, c.label.clone(), ceiling)
                })
                .collect();
            let own_uid_mac = state_arc.lock().await.uid;
            crate::media::clip::recorder().start_own_stream(own_uid_mac, args.width, args.height);

            let orig_w = args.width;
            let orig_h = args.height;
            let fps = args.fps;
            let req_kbps = args.video_bitrate_kbps;
            let clippable_gop = args.clippable_gop.unwrap_or(false);
            let include_cursor = args.include_cursor.unwrap_or(true);
            let (mut engine, start_res) = crate::rt::spawn_blocking(move || {
                let res = engine.start_macos(
                    &source_id,
                    &choices,
                    orig_w,
                    orig_h,
                    fps,
                    req_kbps,
                    auto_bitrate,
                    detail,
                    clippable_gop,
                    include_cursor,
                );
                (engine, res)
            })
            .await
            .map_err(|e| {
                crate::media::clip::recorder().stop_own_stream();
                CoreError::other(format!("macOS screen share task failed: {e}"))
            })?;
            let (width, height, codec_kind, label, eff_total_kbps) = match start_res {
                Ok(res) => res,
                Err(e) => {
                    crate::media::clip::recorder().stop_own_stream();
                    return Err(CoreError::other(e));
                }
            };

            let audio_engine = if args.share_audio {
                let voice_ctx = {
                    let s = state_arc.lock().await;
                    let filter = s.stream_audio_filter.clone();
                    let mls_ring = s.voice_mls.as_ref().map(|h| h.ring.clone());
                    s.voice_engine
                        .as_ref()
                        .map(|v| (v.voice_socket(), v.sender_id().to_string(), filter, mls_ring))
                };
                match voice_ctx {
                    Some((voice_socket, audio_sender_id, filter, mls_ring)) => {
                        let audio_res = crate::rt::spawn_blocking(move || {
                            crate::media::capture_sck::SckAudioCapture::start(&filter)
                        })
                        .await
                        .map_err(|e| format!("ScreenCaptureKit audio task failed: {e}"))
                        .and_then(|r| r);
                        match audio_res {
                            Ok((cap, frame_rx)) => {
                                log::info!("[stream-audio] ScreenCaptureKit audio capture started");
                                Some(AudioStreamEngine::start(
                                    frame_rx,
                                    voice_socket,
                                    audio_sender_id,
                                    args.audio_bitrate_kbps,
                                    Some(Box::new(cap)),
                                    mls_ring,
                                ))
                            }
                            Err(e) => {
                                log::warn!(
                                    "[stream-audio] ScreenCaptureKit audio start failed: {e}"
                                );
                                None
                            }
                        }
                    }
                    None => None,
                }
            } else {
                None
            };

            let announced_codec = if args.initial_codec == 0 {
                0
            } else {
                codec_kind as u8
            };
            if let Some((write_tx, channel_id)) = announce {
                let data = start_stream_packet(
                    &args,
                    channel_id,
                    width,
                    height,
                    announced_codec,
                    eff_total_kbps,
                );
                match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data))
                    .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => {
                        crate::media::clip::recorder().stop_own_stream();
                        return Err(CoreError::other("Connection closed"));
                    }
                    Err(_) => {
                        crate::media::clip::recorder().stop_own_stream();
                        return Err(CoreError::other("Send timed out"));
                    }
                }
            }
            let mut s = state_arc.lock().await;
            if s.video_engine.is_some() {
                crate::media::clip::recorder().stop_own_stream();
                return Err(CoreError::other("Already sharing screen"));
            }
            let own_uid = s.uid;
            crate::media::clip::recorder().start_own_stream(own_uid, width, height);
            engine.set_announced_meta(crate::media::AnnouncedStreamMeta {
                fps: args.fps,
                width,
                height,
                video_bitrate_kbps: eff_total_kbps,
                has_audio: audio_engine.is_some(),
                chosen_codec: codec_kind as u8,
                enforced_codec: args.enforced_codec,
                takeover_enabled: args.takeover_enabled.unwrap_or(false),
                takeover_friends_only: args.takeover_friends_only.unwrap_or(false),
                blocked_annotators: resolve_blocked_annotators(args.blocked_annotators.as_deref()),
                allow_clipping: args.allow_clipping.unwrap_or(true),
                source_app: args.source_app.clone().unwrap_or_default(),
                auto_bitrate,
                detail,
                chroma_444,
                clippable_gop,
                requested_size: (args.width, args.height),
            });
            s.video_engine = Some(engine);
            if let Some(a) = audio_engine {
                s.audio_stream_engine = Some(a);
            }
            return Ok(StartScreenShareResult {
                width,
                height,
                codec: codec_kind as u8,
                encoder: label,
            });
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = deferred_engine;

        // Renderer-WebCodecs path (Linux without native, macOS) and Windows
        // native (engine already stored under the lock): announce now.
        let (width, height) = size;
        let result = StartScreenShareResult {
            width,
            height,
            // What the stream is encoded in: the native start's codec, or
            // the renderer's request echoed.
            codec: started_codec,
            encoder: started_encoder,
        };
        let Some((write_tx, channel_id)) = announce else {
            let target = args
                .source_id
                .as_deref()
                .and_then(|id| crate::media::source_id::parse(id).ok());
            crate::remote_input::set_host_streaming(
                true,
                target,
                args.takeover_enabled.unwrap_or(false),
                args.takeover_friends_only.unwrap_or(false),
            );
            return Ok(result);
        };
        // Announced as requested ("auto" stays 0, as before), unless the
        // start fell through to another codec.
        let announced_codec = if args.initial_codec == 0 { 0 } else { started_codec };
        let data = start_stream_packet(&args, channel_id, width, height, announced_codec, announced_bitrate_kbps);
        let announce_err = match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
            Ok(Ok(())) => {
                let target = args
                    .source_id
                    .as_deref()
                    .and_then(|id| crate::media::source_id::parse(id).ok());
                crate::remote_input::set_host_streaming(
                    true,
                    target,
                    args.takeover_enabled.unwrap_or(false),
                    args.takeover_friends_only.unwrap_or(false),
                );
                return Ok(result);
            }
            Ok(Err(_)) => "Connection closed",
            Err(_) => "Send timed out",
        };
        // The announce failed after the engines were stored: the caller sees an
        // error (and may fall back to the renderer path), so take this
        // session's engines back out — otherwise the retry hits "Already
        // sharing screen" while a live native capture keeps running unseen.
        discard_session_engines(session_id).await;
        Err(CoreError::other(announce_err))
    })
    .await
}

/// Remove the video engine (and the stream-audio engine started with it)
/// from AppState if it still belongs to `session_id`, and drop them off the
/// async runtime — dropping joins the native capture/encode threads.
async fn discard_session_engines(session_id: u64) {
    let (video, audio) = {
        let state_arc = state::shared();
        let mut s = state_arc.lock().await;
        if s.video_engine.as_ref().map(|v| v.session_id()) == Some(session_id) {
            crate::media::clip::recorder().stop_own_stream();
            (s.video_engine.take(), s.audio_stream_engine.take())
        } else {
            (None, None)
        }
    };
    if video.is_some() || audio.is_some() {
        // Detached: the error goes back to the renderer now, not after the
        // (bounded) thread joins.
        crate::rt::spawn_blocking(move || {
            drop(video);
            drop(audio);
        });
    }
}

/// One encoder a native start may open, with what the platform's start
/// needs to know about it.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
#[derive(Clone, Debug)]
struct PlannedEncoder {
    candidate: crate::media::encoder_backend::Candidate,
    codec: CodecKind,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    encoder_name: String,
    label: String,
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    hardware: bool,
    /// The largest size a "Source" stream is encoded at with it.
    ceiling: (u32, u32),
}

/// What a native start opens, in order, for the renderer's request:
/// `initial` is the VideoCodec byte (0 = "auto": the first codec with a
/// working encoder, H.264 before HEVC before AV1), `enforced` non-zero pins
/// the codec (the stream may then not fall through to software AV1 unless
/// AV1 is what was asked for). An empty plan is an error: nothing on this
/// machine encodes the codec.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn native_start_plan(
    probed: &crate::media::encoder_probe::Probed,
    initial: u8,
    enforced: u8,
    chroma_444: bool,
) -> Result<Vec<PlannedEncoder>, CoreError> {
    use crate::media::encoder_backend::{backend_label, hardware_ceiling, software_limits, Backend, Os};
    let os = Os::current().unwrap_or(Os::Linux);
    let plan = if chroma_444 {
        crate::media::encoder_probe::plan_444(probed)
    } else {
        let codec = match initial {
            0 => crate::media::encoder_probe::auto_codec(&probed.report),
            1 => CodecKind::H264Hw,
            2 => CodecKind::H264Sw,
            3 => CodecKind::H265,
            4 => CodecKind::Av1,
            other => return Err(CoreError::invalid(format!("unknown codec {other}"))),
        };
        crate::media::encoder_probe::plan(probed, codec, enforced != 0)
    };
    if plan.is_empty() {
        return Err(CoreError::other(if chroma_444 {
            "Hardware HEVC 4:4:4 encoding is not supported on this GPU".to_string()
        } else if probed.report.caps.is_empty() {
            "No hardware encoder available — install your GPU's video drivers".to_string()
        } else {
            format!("Codec {initial} not available on this hardware")
        }));
    }
    let limits = software_limits(crate::media::encoder_probe::logical_cpus());
    Ok(plan
        .into_iter()
        .map(|c| {
            let vendor_id = c.candidate.adapter.and_then(|i| probed.adapters.get(i)).map_or(0, |a| a.vendor_id);
            let hardware = c.candidate.backend != Backend::Software;
            let ceiling = if hardware {
                let (w, h, _) = hardware_ceiling(os, c.codec);
                (w, h)
            } else {
                (limits.max_width, limits.max_height)
            };
            PlannedEncoder {
                candidate: c.candidate,
                codec: c.codec,
                encoder_name: c.encoder_name.to_string(),
                label: backend_label(c.candidate.backend, vendor_id),
                hardware,
                ceiling,
            }
        })
        .collect())
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct StopScreenShareArgs {
    /// Absent during a DM call (no community to notify).
    pub server_id: Option<String>,
    pub channel_id: Option<String>,
}

pub async fn stop_screen_share(args: StopScreenShareArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        // Take the engines under the lock but DON'T drop them here: VideoEngine::
        // Drop → stop_linux()/stop_windows() joins the native encode/capture
        // threads, and joining under the AppState mutex stalls every other
        // command for the flush duration. Idempotent: StreamCapture.stop() and
        // external stop callers may both invoke this; the StopStreamReq is
        // best-effort so a dead community connection still tears down locally.
        let (video, audio, send) = {
            let mut s = state_arc.lock().await;
            let was_streaming = s.video_engine.is_some();
            if was_streaming {
                crate::remote_input::set_host_streaming(false, None, false, false);
                crate::plugin_sideband::clear_snapshots();
                crate::media::clip::recorder().stop_own_stream();
            }
            let video = s.video_engine.take();
            let audio = s.audio_stream_engine.take();
            // The channel the stream is announced in wins: it follows the
            // stream across move_stream_to_channel, while a caller's ids can be
            // the channel it started in (the picker's capture-ended callback
            // stopped the old channel and left the new one showing a ghost LIVE
            // stream). Explicit ids only fill in for an engine with no target;
            // the main process stopping an orphaned share after a renderer
            // reload/crash passes none. A DM-call stream has no target and no
            // community to notify.
            let target: Option<(String, String)> = video
                .as_ref()
                .and_then(|v| v.announce_target())
                .or_else(|| {
                    args.server_id
                        .clone()
                        .map(|server_id| (server_id, args.channel_id.clone().unwrap_or_default()))
                });
            let send = if was_streaming && s.active_call.is_none() {
                target.and_then(|(server_id, channel_id)| {
                    s.communities.get(&server_id).and_then(|client| {
                        client.connection_write_tx().map(|tx| {
                            let pkt = build_packet(
                                packet::Type::StopStreamReq,
                                packet::Payload::StopStreamReq(StopStreamRequest { channel_id }),
                                None,
                            );
                            (tx, pkt)
                        })
                    })
                })
            } else {
                None
            };
            (video, audio, send)
        };

        // Drop (→ join native threads + clear_frame_sink) off the async runtime.
        // A wedged capture / encoder join would otherwise hang silently on a
        // blocking thread (and the next capture session may never get frames),
        // so time the teardown and shout if it overruns.
        if video.is_some() || audio.is_some() {
            let handle = crate::rt::spawn_blocking(move || {
                let t0 = std::time::Instant::now();
                drop(video);
                drop(audio);
                log::info!("[stream] engine teardown took {:?}", t0.elapsed());
            });
            crate::rt::spawn(async move {
                if tokio::time::timeout(std::time::Duration::from_secs(5), handle).await.is_err() {
                    log::warn!("[stream] engine teardown still running after 5 s — capture/encoder thread wedged?");
                }
            });
        }

        if let Some((write_tx, data)) = send {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await;
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct MoveStreamToChannelArgs {
    pub server_id: String,
    pub channel_id: String,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub video_bitrate_kbps: u32,
    pub share_audio: bool,
    pub initial_codec: u8,
    pub enforced_codec: u8,
    /// Optional in-memory list of globally blocked annotator UIDs (avoids disk read).
    pub blocked_annotators: Option<Vec<i64>>,
    /// Allow the community server to buffer this stream for server-side clipping (default true).
    pub allow_clipping: Option<bool>,
    /// Captured window/game name when streaming a single window directly; None/empty for screenshares.
    pub source_app: Option<String>,
}

/// Carry an already-running stream into a new voice channel WITHOUT restarting
/// capture/encode. The caller has already joined the new voice channel, so a
/// fresh VoiceEngine with new UDP sockets exists, and a new MLS group whose
/// keys are the only ones the new channel can open; here we re-point the
/// video (and stream-audio) senders at those sockets and that key ring, and
/// re-announce the stream in the new channel. Because capture keeps running
/// there is no portal/WGC re-prompt — the whole reason this exists instead of
/// stop+start.
pub async fn move_stream_to_channel(args: MoveStreamToChannelArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let blocked_annotators = resolve_blocked_annotators(args.blocked_annotators.as_deref());
        let state_arc = state::shared();
        let send = {
            let mut s = state_arc.lock().await;

            if s.video_engine.is_none() {
                return Err(CoreError::other("Not currently streaming"));
            }
            let voice = s
                .voice_engine
                .as_ref()
                .ok_or_else(|| CoreError::other("Not in a voice channel"))?;
            let media_socket = voice.media_socket();
            let voice_socket = voice.voice_socket();
            let recv_demand = voice.video_recv_demand();
            // The new channel's group: its epoch keys seal the stream from here
            // on (nothing is sent until its first epoch lands). Never fall back
            // to the old group's keys, or to plaintext.
            let ring = match s.voice_mls.as_ref() {
                Some(h) if h.server_id == args.server_id && h.channel_id == args.channel_id => {
                    h.ring.clone()
                }
                _ => {
                    return Err(CoreError::other(
                        "The new voice channel has no encryption group yet",
                    ))
                }
            };

            // Validate the community connection BEFORE mutating the live
            // video/audio engines so a disconnected community cannot leave
            // the active stream half-retargeted.
            let write_tx = s
                .communities
                .get(&args.server_id)
                .and_then(|client| client.connection_write_tx())
                .ok_or_else(|| {
                    CoreError::other(format!("Not connected to community {}", args.server_id))
                })?;

            // Re-point the video sender at the new media socket and keys, and
            // force a keyframe so the new channel's watchers get an IDR
            // immediately.
            if let Some(video) = s.video_engine.as_ref() {
                video.retarget(media_socket, Some(ring.clone()), recv_demand);
                // Native-encode paths force their own keyframe; the renderer forces
                // one for the WebCodecs path.
                #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
                video.request_keyframe();
            }
            // Re-point stream audio too (present only when sharing audio).
            if let Some(audio) = s.audio_stream_engine.as_ref() {
                audio.retarget(voice_socket, Some(ring));
            }
            // A later stop, and the native thumbnails, follow to the NEW channel.
            if let Some(video) = s.video_engine.as_mut() {
                video.set_announce_target(Some((args.server_id.clone(), args.channel_id.clone())));
                let meta = video.announced_meta_mut();
                meta.fps = args.fps;
                meta.width = args.width;
                meta.height = args.height;
                meta.video_bitrate_kbps = args.video_bitrate_kbps;
                meta.has_audio = args.share_audio;
                meta.chosen_codec = args.initial_codec;
                meta.enforced_codec = args.enforced_codec;
                meta.blocked_annotators = blocked_annotators.clone();
                meta.allow_clipping = args.allow_clipping.unwrap_or(true);
                meta.source_app = args.source_app.clone().unwrap_or_default();
            }

            // Announce the stream in the new channel — the old channel's stream was
            // stopped server-side when we left it.
            let (annotations_enabled, annotations_friends_only) = crate::annotations::host_policy();
            let pkt = build_packet(
                packet::Type::StartStreamReq,
                packet::Payload::StartStreamReq(StartStreamRequest {
                    channel_id: args.channel_id.clone(),
                    target_fps: args.fps as i32,
                    target_bitrate_kbps: args.video_bitrate_kbps as i32,
                    has_audio: args.share_audio,
                    resolution_width: args.width,
                    resolution_height: args.height,
                    chosen_codec: args.initial_codec as i32,
                    enforced_codec: args.enforced_codec as i32,
                    takeover_enabled: crate::remote_input::snapshot().host_enabled,
                    takeover_friends_only: crate::remote_input::snapshot().host_friends_only,
                    annotations_enabled,
                    annotations_friends_only,
                    blocked_annotators,
                    allow_clipping: args.allow_clipping.unwrap_or(true),
                    source_app: args.source_app.clone().unwrap_or_default(),
                }),
                None,
            );
            Some((write_tx, pkt))
        };

        match send {
            Some((write_tx, data)) => {
                match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await
                {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(_)) => Err(CoreError::other("Connection closed")),
                    Err(_) => Err(CoreError::other("Send timed out")),
                }
            }
            None => Err(CoreError::other(format!(
                "Not connected to community {}",
                args.server_id
            ))),
        }
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct UpdateStreamParamsArgs {
    /// Requested output size; `(0, 0)` means "Source" (capture's own size).
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_bitrate_kbps: u32,
    pub auto_bitrate: Option<bool>,
    pub detail: Option<bool>,
    pub chroma_444: Option<bool>,
    pub clippable_gop: Option<bool>,
}

/// Update resolution, FPS, and bitrate on an already-live native stream in-place
/// (keeps capture, audio, watchers, and the Linux portal session alive).
pub async fn update_stream_params(
    args: UpdateStreamParamsArgs,
) -> Result<StartScreenShareResult, CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let (result, announce) = {
            let mut s = state_arc.lock().await;
            let in_call = s.active_call.is_some();
            let video = s
                .video_engine
                .as_mut()
                .ok_or_else(|| CoreError::other("Not currently streaming"))?;
            let prev = video.announced_meta().clone();
            let auto_bitrate = args.auto_bitrate.unwrap_or(prev.auto_bitrate);
            let detail = args.detail.unwrap_or(args.fps == 5);
            let chroma_444 = args.chroma_444.unwrap_or(prev.chroma_444);
            let clippable_gop = args.clippable_gop.unwrap_or(prev.clippable_gop);

            #[cfg(target_os = "windows")]
            let (width, height, codec, encoder, eff_kbps) = video
                .reconfigure_windows(
                    args.width,
                    args.height,
                    args.fps,
                    args.video_bitrate_kbps,
                    auto_bitrate,
                    detail,
                    chroma_444,
                    clippable_gop,
                )
                .map_err(CoreError::other)?;

            #[cfg(target_os = "linux")]
            let (width, height, codec, encoder, eff_kbps) = video
                .reconfigure_linux(
                    args.width,
                    args.height,
                    args.fps,
                    args.video_bitrate_kbps,
                    auto_bitrate,
                    detail,
                    chroma_444,
                    clippable_gop,
                )
                .map_err(CoreError::other)?;

            #[cfg(target_os = "macos")]
            let (width, height, codec, encoder, eff_kbps) = video
                .reconfigure_macos(
                    args.width,
                    args.height,
                    args.fps,
                    args.video_bitrate_kbps,
                    auto_bitrate,
                    detail,
                    clippable_gop,
                )
                .map_err(CoreError::other)?;

            #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
            let (width, height, codec, encoder, eff_kbps) = {
                return Err(CoreError::other(
                    "Live parameter updates are not supported on this platform",
                ));
            };

            let meta = video.announced_meta_mut();
            meta.fps = args.fps;
            meta.width = width;
            meta.height = height;
            meta.video_bitrate_kbps = eff_kbps;
            meta.chosen_codec = codec;
            meta.auto_bitrate = auto_bitrate;
            meta.detail = detail;
            meta.chroma_444 = chroma_444;
            meta.clippable_gop = clippable_gop;
            meta.requested_size = (args.width, args.height);

            let announce = if !in_call {
                let target = video.announce_target();
                let meta_snap = video.announced_meta().clone();
                target.and_then(|(server_id, channel_id)| {
                    s.communities
                        .get(&server_id)
                        .and_then(|c| c.connection_write_tx())
                        .map(|tx| (tx, announced_meta_packet(&meta_snap, channel_id)))
                })
            } else {
                None
            };

            (
                StartScreenShareResult {
                    width,
                    height,
                    codec,
                    encoder,
                },
                announce,
            )
        };

        if let Some((tx, pkt)) = announce {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(pkt)).await;
        }
        Ok(result)
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SwitchStreamSourceArgs {
    /// Windows: `"screen:N:0"` or `"window:HWND:0"`. Linux: `None` opens the
    /// XDG ScreenCast portal picker; `"wlr:..."` picks a wlroots output.
    pub source_id: Option<String>,
    /// Window/game title when streaming a specific window; `None` / empty for screens.
    pub source_app: Option<String>,
}

/// Swap the capture source of an already-live native stream without dropping
/// viewers, restarting stream audio, or tearing down `VideoEngine`. Starts the
/// replacement capture *before* touching the active pipeline so a failure or
/// cancelled Linux portal dialog leaves the live stream untouched.
pub async fn switch_stream_source(
    args: SwitchStreamSourceArgs,
) -> Result<StartScreenShareResult, CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();

        #[cfg(target_os = "windows")]
        {
            let source_id = args
                .source_id
                .as_deref()
                .ok_or_else(|| CoreError::invalid("source_id required on Windows"))?
                .to_string();
            let target = crate::media::source_id::parse(&source_id)
                .map_err(|e| CoreError::invalid(format!("source id '{source_id}': {e:?}")))?;

            let (session_id, gpu, include_cursor, fps) = {
                let s = state_arc.lock().await;
                let video = s
                    .video_engine
                    .as_ref()
                    .ok_or_else(|| CoreError::other("Not currently streaming"))?;
                let (gpu, include_cursor, fps, _) =
                    video.windows_switch_context().map_err(CoreError::other)?;
                (video.session_id(), gpu, include_cursor, fps)
            };

            let (tx, new_rx) = std::sync::mpsc::sync_channel(2);
            let new_capture = crate::rt::spawn_blocking(move || {
                crate::media::WinCapture::start_for_target(&gpu, target, tx, include_cursor, fps)
            })
            .await
            .map_err(|e| CoreError::other(format!("capture switch join failed: {e}")))?
            .map_err(CoreError::other)?;

            let (old_capture, result, announce) = {
                let mut s = state_arc.lock().await;
                let in_call = s.active_call.is_some();
                let Some(video) = s
                    .video_engine
                    .as_mut()
                    .filter(|v| v.session_id() == session_id)
                else {
                    drop(s);
                    crate::rt::spawn_blocking(move || new_capture.stop());
                    return Err(CoreError::other("Stream ended while switching source"));
                };
                match video.commit_windows_source_switch(new_capture, new_rx) {
                    Ok((old_cap, width, height, codec, encoder, eff_kbps)) => {
                        let meta = video.announced_meta_mut();
                        meta.width = width;
                        meta.height = height;
                        meta.video_bitrate_kbps = eff_kbps;
                        meta.chosen_codec = codec;
                        meta.source_app = args.source_app.clone().unwrap_or_default();
                        let takeover_en = meta.takeover_enabled;
                        let takeover_fo = meta.takeover_friends_only;
                        let announce = if !in_call {
                            let target_ch = video.announce_target();
                            let meta_snap = video.announced_meta().clone();
                            target_ch.and_then(|(server_id, channel_id)| {
                                s.communities
                                    .get(&server_id)
                                    .and_then(|c| c.connection_write_tx())
                                    .map(|tx| (tx, announced_meta_packet(&meta_snap, channel_id)))
                            })
                        } else {
                            None
                        };
                        crate::remote_input::set_host_streaming(
                            true,
                            Some(target),
                            takeover_en,
                            takeover_fo,
                        );
                        (
                            old_cap,
                            StartScreenShareResult {
                                width,
                                height,
                                codec,
                                encoder,
                            },
                            announce,
                        )
                    }
                    Err((new_cap, err)) => {
                        drop(s);
                        crate::rt::spawn_blocking(move || new_cap.stop());
                        return Err(CoreError::other(err));
                    }
                }
            };

            if let Some(old) = old_capture {
                crate::rt::spawn_blocking(move || old.stop());
            }
            if let Some((tx, pkt)) = announce {
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(pkt)).await;
            }
            return Ok(result);
        }

        #[cfg(target_os = "linux")]
        {
            let (session_id, config) = {
                let s = state_arc.lock().await;
                let video = s
                    .video_engine
                    .as_ref()
                    .ok_or_else(|| CoreError::other("Not currently streaming"))?;
                (video.session_id(), video.linux_switch_config())
            };

            let src_id = args.source_id.as_deref().unwrap_or("");
            let new_capture = if crate::media::capture_wlr_screencopy::is_available()
                && crate::media::capture_wlr_screencopy::owns_source(src_id)
            {
                let cap = crate::media::capture_wlr_screencopy::start_capture(src_id, &config)
                    .await
                    .map_err(CoreError::other)?;
                crate::remote_input::set_wayland_portal_session(None);
                crate::remote_input::set_wayland_fallback_size(Some((cap.width, cap.height)));
                cap
            } else {
                crate::media::capture_pipewire::start_capture(src_id, &config)
                    .await
                    .map_err(CoreError::other)?
            };

            let (result, announce) = {
                let mut s = state_arc.lock().await;
                let in_call = s.active_call.is_some();
                let Some(video) = s
                    .video_engine
                    .as_mut()
                    .filter(|v| v.session_id() == session_id)
                else {
                    if let Some(stopper) = new_capture.stopper {
                        stopper.stop();
                    }
                    return Err(CoreError::other("Stream ended while switching source"));
                };
                let (width, height, codec, encoder, eff_kbps) = video
                    .commit_linux_source_switch(new_capture)
                    .map_err(CoreError::other)?;
                let meta = video.announced_meta_mut();
                meta.width = width;
                meta.height = height;
                meta.video_bitrate_kbps = eff_kbps;
                meta.chosen_codec = codec;
                meta.source_app = args.source_app.clone().unwrap_or_default();
                let announce = if !in_call {
                    let target_ch = video.announce_target();
                    let meta_snap = video.announced_meta().clone();
                    target_ch.and_then(|(server_id, channel_id)| {
                        s.communities
                            .get(&server_id)
                            .and_then(|c| c.connection_write_tx())
                            .map(|tx| (tx, announced_meta_packet(&meta_snap, channel_id)))
                    })
                } else {
                    None
                };
                (
                    StartScreenShareResult {
                        width,
                        height,
                        codec,
                        encoder,
                    },
                    announce,
                )
            };

            if let Some((tx, pkt)) = announce {
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(pkt)).await;
            }
            return Ok(result);
        }

        #[cfg(target_os = "macos")]
        {
            let source_id = args
                .source_id
                .as_deref()
                .ok_or_else(|| CoreError::invalid("source_id required on macOS"))?
                .to_string();
            let (session_id, cur_w, cur_h, fps, include_cursor) = {
                let s = state_arc.lock().await;
                let video = s
                    .video_engine
                    .as_ref()
                    .ok_or_else(|| CoreError::other("Not currently streaming"))?;
                let (w, h, fps, cursor) =
                    video.macos_switch_context().map_err(CoreError::other)?;
                (video.session_id(), w, h, fps, cursor)
            };
            let (new_capture, new_rx, new_end) = crate::rt::spawn_blocking(move || {
                crate::media::capture_sck::SckVideoCapture::start(
                    &source_id,
                    cur_w,
                    cur_h,
                    fps,
                    include_cursor,
                )
            })
            .await
            .map_err(|e| CoreError::other(format!("capture switch join failed: {e}")))?
            .map_err(CoreError::other)?;

            let (result, announce) = {
                let mut s = state_arc.lock().await;
                let in_call = s.active_call.is_some();
                let Some(video) = s
                    .video_engine
                    .as_mut()
                    .filter(|v| v.session_id() == session_id)
                else {
                    drop(s);
                    crate::rt::spawn_blocking(move || drop(new_capture));
                    return Err(CoreError::other("Stream ended while switching source"));
                };
                let (width, height, codec, encoder, eff_kbps) = video
                    .commit_macos_source_switch(new_capture, new_rx, new_end)
                    .map_err(CoreError::other)?;
                let meta = video.announced_meta_mut();
                meta.width = width;
                meta.height = height;
                meta.video_bitrate_kbps = eff_kbps;
                meta.chosen_codec = codec;
                meta.source_app = args.source_app.clone().unwrap_or_default();
                let announce = if !in_call {
                    let target_ch = video.announce_target();
                    let meta_snap = video.announced_meta().clone();
                    target_ch.and_then(|(server_id, channel_id)| {
                        s.communities
                            .get(&server_id)
                            .and_then(|c| c.connection_write_tx())
                            .map(|tx| (tx, announced_meta_packet(&meta_snap, channel_id)))
                    })
                } else {
                    None
                };
                (
                    StartScreenShareResult {
                        width,
                        height,
                        codec,
                        encoder,
                    },
                    announce,
                )
            };
            if let Some((tx, pkt)) = announce {
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(pkt)).await;
            }
            return Ok(result);
        }

        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        {
            let _ = args;
            Err(CoreError::other(
                "Live source switching is not supported on this platform",
            ))
        }
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetStreamAudioEnabledArgs {
    pub enabled: bool,
    pub audio_bitrate_kbps: u32,
    pub audio_mode: Option<String>,
    pub audio_apps: Option<Vec<String>>,
}

/// Start or stop stream audio capture (`AudioStreamEngine`) mid-stream without
/// touching the live video capture or encoder. Returns whether stream audio is
/// now active.
pub async fn set_stream_audio_enabled(
    args: SetStreamAudioEnabledArgs,
) -> Result<bool, CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        if !args.enabled {
            let (old_audio, announce) = {
                let mut s = state_arc.lock().await;
                let in_call = s.active_call.is_some();
                if s.video_engine.is_none() {
                    return Err(CoreError::other("Not currently streaming"));
                }
                let old_audio = s.audio_stream_engine.take();
                let (target, meta_snap) = {
                    let video = s.video_engine.as_mut().unwrap();
                    video.announced_meta_mut().has_audio = false;
                    (video.announce_target(), video.announced_meta().clone())
                };
                let announce = if !in_call {
                    target.and_then(|(server_id, channel_id)| {
                        s.communities
                            .get(&server_id)
                            .and_then(|c| c.connection_write_tx())
                            .map(|tx| (tx, announced_meta_packet(&meta_snap, channel_id)))
                    })
                } else {
                    None
                };
                (old_audio, announce)
            };
            if let Some(a) = old_audio {
                crate::rt::spawn_blocking(move || drop(a));
            }
            if let Some((tx, pkt)) = announce {
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(pkt)).await;
            }
            return Ok(false);
        }

        // Turning audio ON: snapshot voice/filter context under lock, open the
        // platform capture off-lock, then attach to AppState if still streaming.
        let ctx = {
            let mut s = state_arc.lock().await;
            if args.audio_mode.is_some() || args.audio_apps.is_some() {
                s.stream_audio_filter =
                    crate::media::stream_audio_filter::StreamAudioFilter::from_args(
                        args.audio_mode.as_deref(),
                        args.audio_apps.as_deref(),
                    );
            }
            let session_id = s
                .video_engine
                .as_ref()
                .ok_or_else(|| CoreError::other("Not currently streaming"))?
                .session_id();
            if s.audio_stream_engine.is_some() {
                return Ok(true);
            }
            let voice = s
                .voice_engine
                .as_ref()
                .ok_or_else(|| CoreError::other("Not in a voice session"))?;
            let voice_socket = voice.voice_socket();
            let audio_sender_id = voice.sender_id().to_string();
            let filter = s.stream_audio_filter.clone();
            let mls_ring = s.voice_mls.as_ref().map(|h| h.ring.clone());
            (session_id, voice_socket, audio_sender_id, filter, mls_ring)
        };
        let (session_id, voice_socket, audio_sender_id, filter, mls_ring) = ctx;

        #[cfg(target_os = "windows")]
        let audio_engine = {
            let bitrate = args.audio_bitrate_kbps;
            crate::rt::spawn_blocking(move || {
                capture_audio_wasapi::ProcessLoopbackMixer::start(filter).map(|(frame_rx, mixer)| {
                    log::info!("[stream-audio] process-loopback mixer started mid-stream");
                    AudioStreamEngine::start(
                        frame_rx,
                        voice_socket,
                        audio_sender_id,
                        bitrate,
                        Some(Box::new(mixer)),
                        mls_ring,
                    )
                })
            })
            .await
            .map_err(|e| CoreError::other(format!("audio start join failed: {e}")))?
            .map_err(CoreError::other)?
        };

        #[cfg(target_os = "linux")]
        let audio_engine = {
            let bitrate = args.audio_bitrate_kbps;
            crate::rt::spawn_blocking(move || {
                crate::media::capture_audio_pipewire::start_system_audio_capture(filter).map(
                    |(frame_rx, tap)| {
                        log::info!("[stream-audio] PipeWire app audio tap started mid-stream");
                        crate::media::AudioStreamEngine::start(
                            frame_rx,
                            voice_socket,
                            audio_sender_id,
                            bitrate,
                            Some(Box::new(tap)),
                            mls_ring,
                        )
                    },
                )
            })
            .await
            .map_err(|e| CoreError::other(format!("audio start join failed: {e}")))?
            .map_err(CoreError::other)?
        };

        #[cfg(target_os = "macos")]
        let audio_engine = {
            let bitrate = args.audio_bitrate_kbps;
            crate::rt::spawn_blocking(move || {
                crate::media::capture_sck::SckAudioCapture::start(&filter).map(|(cap, frame_rx)| {
                    log::info!("[stream-audio] ScreenCaptureKit audio capture started mid-stream");
                    AudioStreamEngine::start(
                        frame_rx,
                        voice_socket,
                        audio_sender_id,
                        bitrate,
                        Some(Box::new(cap)),
                        mls_ring,
                    )
                })
            })
            .await
            .map_err(|e| CoreError::other(format!("audio start join failed: {e}")))?
            .map_err(CoreError::other)?
        };

        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        {
            let _ = (session_id, voice_socket, audio_sender_id, filter, mls_ring);
            return Err(CoreError::other(
                "Stream audio capture is not supported on this platform",
            ));
        }

        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        {
            let announce = {
                let mut s = state_arc.lock().await;
                let in_call = s.active_call.is_some();
                let still_same = s
                    .video_engine
                    .as_ref()
                    .is_some_and(|v| v.session_id() == session_id);
                if !still_same {
                    drop(s);
                    crate::rt::spawn_blocking(move || drop(audio_engine));
                    return Err(CoreError::other("Stream ended while enabling audio"));
                }
                s.audio_stream_engine = Some(audio_engine);
                let (target, meta_snap) = {
                    let video = s.video_engine.as_mut().unwrap();
                    video.announced_meta_mut().has_audio = true;
                    (video.announce_target(), video.announced_meta().clone())
                };
                if !in_call {
                    target.and_then(|(server_id, channel_id)| {
                        s.communities
                            .get(&server_id)
                            .and_then(|c| c.connection_write_tx())
                            .map(|tx| (tx, announced_meta_packet(&meta_snap, channel_id)))
                    })
                } else {
                    None
                }
            };
            if let Some((tx, pkt)) = announce {
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(pkt)).await;
            }
            Ok(true)
        }
    })
    .await
}

/// PR8 hot path: renderer's WebCodecs.VideoEncoder produces encoded
/// chunks; we packetise + UDP. Called once per encoded frame at the
/// configured FPS — needs to be cheap. `codec`: 1=H264_HW, 2=H264_SW,
/// 3=H265, 4=AV1. `data`: the encoded chunk (borrowed: the addon passes its
/// JS Buffer's bytes, copied once below). `description`: hvcC / av1C / avcC
/// bytes for keyframes when the encoder produces them out-of-band
/// (WebCodecs `metadata.decoderConfig.description`); receivers use this
/// directly to configure WebCodecs.VideoDecoder. Optional — for H.264 in
/// Annex B with inline SPS/PPS, the decoder reads from the bitstream itself.
pub fn send_video_frame(
    codec: u8,
    keyframe: bool,
    data: &[u8],
    description: Option<&[u8]>,
) -> Result<(), CoreError> {
    use crate::media::video_packet::WIRE_DESCRIPTION_MAGIC;
    use crate::media::video_pipeline;

    // Runs on the Electron MAIN thread (sync napi fn behind ipcMain.handle),
    // once per encoded frame. It only copies the bytes (applying the
    // HEVC/AV1 description prefix while it's at it) and enqueues them;
    // sealing, packetising and the per-chunk sendto() happen on the sink's
    // `decibell-video-send` thread (see video_pipeline::submit_renderer_frame).
    //
    // No `state_arc.lock()` here — the dedicated frame-sink slot is read
    // under its own short-held mutex. Sync rather than async — no .await,
    // so napi-rs doesn't spawn a task per frame.
    //
    // A cleared sink is a benign race, not an error: stop_screen_share
    // clears the slot while the renderer's encoder is still draining its
    // last chunks. A full queue sheds the frame and asks the encoder for a
    // keyframe — also not an error for the caller.
    //
    // Every platform: Windows takes this path too when it falls back to the
    // renderer's WebCodecs encoder (native start failed, or the
    // `decibell.win_native_encode` opt-out); its native pipeline never
    // calls this.
    crate::media::clip::recorder().record_own_video(codec, keyframe, 0, 0, data, description);
    let _ = video_pipeline::submit_renderer_frame(codec, keyframe, || {
        // For HEVC/AV1 keyframes with a description, prepend the magic-tag
        // length-prefix so receivers strip it back out and surface the
        // description as a separate field. H.264 keyframes carry SPS/PPS
        // inline in Annex B and don't need this.
        match description {
            Some(desc) if keyframe && (codec == 3 || codec == 4) => {
                let mut wire = Vec::with_capacity(
                    WIRE_DESCRIPTION_MAGIC.len() + 4 + desc.len() + data.len(),
                );
                wire.extend_from_slice(&WIRE_DESCRIPTION_MAGIC);
                wire.extend_from_slice(&(desc.len() as u32).to_be_bytes());
                wire.extend_from_slice(desc);
                wire.extend_from_slice(data);
                wire
            }
            _ => data.to_vec(),
        }
    });
    Ok(())
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetStreamFrameSinkArgs {
    /// Media key (the streamer's uid, decimal) whose encoded frames the
    /// renderer now (no longer) displays.
    pub key: String,
    pub enabled: bool,
}

/// Renderer-side stream-frame subscriptions, mirrored natively. The preload
/// bridge calls this when the first subscriber for a media key appears
/// (enabled) and when the last one goes (disabled); frames for keys
/// without a sink are dropped before the TSFN — and own-stream self-preview
/// isn't even copied. Sync, and sent over the same `decibell:invoke`
/// channel as the player's follow-up keyframe request, so the sink is in
/// place before that keyframe can arrive. NOT the watch filter
/// (media::WATCHED_STREAMS) — that one gates the server-side watch.
pub fn set_stream_frame_sink(args: SetStreamFrameSinkArgs) {
    if args.enabled {
        // Re-enabling a stream (e.g. restoring a hidden window or refocusing
        // own preview) needs an immediate IDR keyframe without being throttled
        // by a pre-pause PLI.
        if let Some(map) = KEYFRAME_REQ_LAST.get() {
            if let Ok(mut guard) = map.lock() {
                guard.remove(&args.key);
            }
        }
    }
    crate::events::set_stream_frame_sink(&args.key, args.enabled);
}

/// Drop every stream-frame sink. The preload calls this when it loads (a
/// renderer reload leaves no subscribers behind).
pub fn clear_stream_frame_sinks() {
    crate::events::clear_stream_frame_sinks();
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct WatchStreamArgs {
    pub server_id: String,
    pub channel_id: String,
    /// The streamer's uid: the media plane names streamers by uid.
    pub target_uid: i64,
    /// Their name, for the server's logs only.
    pub target_username: Option<String>,
}

pub async fn watch_stream(args: WatchStreamArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let uid_key = args.target_uid.to_string();
        // Record the watch so the video receive thread forwards this streamer's
        // frames (it drops frames for un-watched senders). The session's first
        // watch starts that thread, which pings the relay at once.
        crate::media::watch_stream_add(&uid_key);
        let state_arc = state::shared();
        let setup: Result<_, CoreError> = {
            let s = state_arc.lock().await;
            let bound = s.voice_engine.as_ref().and_then(|v| v.video_path_bound());
            match s.communities.get(&args.server_id) {
                None => Err(CoreError::other(format!(
                    "Not connected to community {}",
                    args.server_id
                ))),
                Some(client) => match client.connection_write_tx() {
                    None => Err(CoreError::other("Community connection lost")),
                    Some(tx) => {
                        let pkt = build_packet(
                            packet::Type::WatchStreamReq,
                            packet::Payload::WatchStreamReq(WatchStreamRequest {
                                channel_id: args.channel_id,
                                target_username: args.target_username.unwrap_or_default(),
                                target_uid: args.target_uid,
                            }),
                            None,
                        );
                        Ok((tx, pkt, bound))
                    }
                },
            }
        };
        let (write_tx, data, bound) = match setup {
            Ok(v) => v,
            Err(e) => {
                crate::media::watch_stream_remove(&uid_key);
                return Err(e);
            }
        };

        // Ask for the stream once the relay has bound our media endpoint
        // (its echo of the thread's first PING; immediate when the thread
        // already ran), so the keyframe the server requests for us isn't
        // relayed to an endpoint it hasn't bound. Bounded: a lost round trip
        // costs at most this, then the request goes anyway.
        if let Some(mut bound) = bound {
            let _ = tokio::time::timeout(WATCH_BIND_WAIT, bound.wait_for(|b| *b)).await;
        }

        match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => {
                crate::media::watch_stream_remove(&uid_key);
                Err(CoreError::other("Connection closed"))
            }
            Err(_) => {
                crate::media::watch_stream_remove(&uid_key);
                Err(CoreError::other("Send timed out"))
            }
        }
    })
    .await
}

/// How long `watch_stream` waits for the relay to bind our media endpoint.
const WATCH_BIND_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct StopWatchingArgs {
    pub server_id: String,
    pub channel_id: String,
    /// See WatchStreamArgs.
    pub target_uid: i64,
    pub target_username: Option<String>,
}

pub async fn stop_watching(args: StopWatchingArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        crate::media::watch_stream_remove(&args.target_uid.to_string());
        let state_arc = state::shared();
        let (write_tx, data) = {
            let s = state_arc.lock().await;
            let client = s.communities.get(&args.server_id).ok_or_else(|| {
                CoreError::other(format!(
                    "Not connected to community {}",
                    args.server_id
                ))
            })?;
            let tx = client.connection_write_tx().ok_or_else(|| {
                CoreError::other("Community connection lost")
            })?;
            let pkt = build_packet(
                packet::Type::StopWatchingReq,
                packet::Payload::StopWatchingReq(StopWatchingRequest {
                    channel_id: args.channel_id,
                    target_username: args.target_username.unwrap_or_default(),
                    target_uid: args.target_uid,
                }),
                None,
            );
            (tx, pkt)
        };

        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await;
        Ok(())
    })
    .await
}

// ─── On-demand stream-thumbnail fetch (for UserPopup live preview) ──

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct FetchStreamThumbnailArgs {
    pub server_id: String,
    /// The streamer's uid.
    pub uid: i64,
}

/// The addon's `FetchStreamThumbnailResult` carries `jpeg` as a JS Buffer
/// (made from this Vec without a copy); hence no napi derive here.
pub struct FetchStreamThumbnailResult {
    pub uid: i64,
    /// Empty when the server has no cached thumbnail yet
    /// (stream just started, or fetch arrived between frames).
    pub jpeg: Vec<u8>,
}

/// On-demand fetch of the latest thumbnail for a streaming user.
/// Called by the renderer when UserProfilePopup opens for a user
/// known to be streaming. Returns empty bytes when no frame is
/// cached yet — caller renders the gradient placeholder.
///
/// Same shape as `fetch_avatar` in api/auth.rs: single-slot
/// oneshot per streamer (by uid), 5-second timeout, slot cleanup on timeout.
pub async fn fetch_stream_thumbnail(
    args: FetchStreamThumbnailArgs,
) -> Result<FetchStreamThumbnailResult, CoreError> {
    crate::rt::run(async move {
        use tokio::sync::oneshot;

        let FetchStreamThumbnailArgs { server_id, uid } = args;
        let slot = uid.to_string();
        let state_arc = state::shared();

        let (write_tx, data, rx) = {
            let mut s = state_arc.lock().await;
            let client = s.communities.get(&server_id).ok_or_else(|| {
                CoreError::other(format!(
                    "Not connected to community {}",
                    server_id
                ))
            })?;
            let tx = client.connection_write_tx().ok_or_else(|| {
                CoreError::other("Community connection lost")
            })?;
            let pkt = build_packet(
                packet::Type::FetchStreamThumbnailReq,
                packet::Payload::FetchStreamThumbnailReq(FetchStreamThumbnailReq {
                    owner_username: String::new(),
                    owner_uid: uid,
                }),
                None,
            );
            let (otx, orx) = oneshot::channel();
            // Last-request-wins per streamer — supersedes any earlier
            // in-flight fetch (its .await will time out, harmless).
            s.pending_thumbnail_fetches.insert(slot.clone(), otx);
            (tx, pkt, orx)
        };

        if tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data))
            .await
            .is_err()
        {
            state_arc.lock().await.pending_thumbnail_fetches.remove(&slot);
            return Err(CoreError::other("Failed to send thumbnail fetch"));
        }

        match tokio::time::timeout(std::time::Duration::from_secs(5), rx).await {
            Ok(Ok(resp)) => Ok(FetchStreamThumbnailResult {
                uid: resp.owner_uid,
                jpeg: resp.thumbnail_data,
            }),
            Ok(Err(_)) => Err(CoreError::other(
                "Community connection closed before thumbnail response",
            )),
            Err(_) => {
                state_arc
                    .lock()
                    .await
                    .pending_thumbnail_fetches
                    .remove(&slot);
                Err(CoreError::other("Thumbnail fetch timed out"))
            }
        }
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct CodecCapValue {
    /// 1=H264_HW, 2=H264_SW, 3=H265, 4=AV1.
    pub codec: u8,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct CapsResponse {
    pub encode: Vec<CodecCapValue>,
    pub decode: Vec<CodecCapValue>,
}

fn cap_to_value(c: &CodecCap) -> CodecCapValue {
    CodecCapValue {
        codec: c.codec as u8,
        max_width: c.max_width,
        max_height: c.max_height,
        max_fps: c.max_fps,
    }
}

fn value_to_cap(v: &CodecCapValue) -> Option<CodecCap> {
    let kind = match v.codec {
        1 => CodecKind::H264Hw,
        2 => CodecKind::H264Sw,
        3 => CodecKind::H265,
        4 => CodecKind::Av1,
        _ => return None,
    };
    Some(CodecCap {
        codec: kind,
        max_width: v.max_width,
        max_height: v.max_height,
        max_fps: v.max_fps,
    })
}

pub async fn get_caps() -> Result<CapsResponse, CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let s = state_arc.lock().await;
        Ok(CapsResponse {
            encode: s.encoder_caps.iter().map(cap_to_value).collect(),
            decode: s.decoder_caps.iter().map(cap_to_value).collect(),
        })
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetEncoderCapsArgs {
    pub encoder_caps: Vec<CodecCapValue>,
}

pub async fn set_encoder_caps(args: SetEncoderCapsArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let mut s = state_arc.lock().await;
        s.encoder_caps = args.encoder_caps.iter().filter_map(value_to_cap).collect();
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetDecoderCapsArgs {
    pub decoder_caps: Vec<CodecCapValue>,
}

pub async fn set_decoder_caps(args: SetDecoderCapsArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let mut s = state_arc.lock().await;
        s.decoder_caps = args.decoder_caps.iter().filter_map(value_to_cap).collect();
        Ok(())
    })
    .await
}

/// Codec preference toggles persisted in the on-disk config. The
/// streaming UI reads these to gray out codecs the user has opted out
/// of. They also feed the toggle filter applied to encoder caps before
/// they ship in JoinVoiceRequest.
#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct CodecSettingsValue {
    pub use_av1: bool,
    pub use_h265: bool,
}

pub async fn get_codec_settings() -> Result<CodecSettingsValue, CoreError> {
    crate::rt::run(async move {
        let settings = crate::config::load()
            .map_err(CoreError::other)?
            .settings;
        Ok(CodecSettingsValue {
            use_av1: settings.use_av1,
            use_h265: settings.use_h265,
        })
    })
    .await
}

pub async fn set_codec_settings(args: CodecSettingsValue) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let mut current = crate::config::load()
            .map_err(CoreError::other)?
            .settings;
        current.use_av1 = args.use_av1;
        current.use_h265 = args.use_h265;
        crate::config::save(None, &current).map_err(CoreError::other)?;
        Ok(())
    })
    .await
}

/// Our stream's thumbnail to the community. `jpeg_data`: JPEG bytes in any
/// owned container (the addon passes its JS Buffer as is: no copy before the
/// packet is built).
pub async fn send_stream_thumbnail<B>(server_id: String, channel_id: String, jpeg_data: B) -> Result<(), CoreError>
where
    B: AsRef<[u8]> + Send + 'static,
{
    crate::rt::run(async move {
        let state_arc = state::shared();
        // Clone the write channel + build the packet under the lock, then
        // release it before awaiting the send.
        let parts = {
            let s = state_arc.lock().await;
            let client = s.communities.get(&server_id).ok_or_else(|| {
                CoreError::other(format!(
                    "Not connected to community {}",
                    server_id
                ))
            })?;
            client.thumbnail_send_parts(&channel_id, jpeg_data.as_ref())
        };
        let (write_tx, data) =
            parts.ok_or_else(|| CoreError::other("Community connection lost"))?;
        match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(CoreError::other("Connection closed")),
            Err(_) => Err(CoreError::other("Send timed out")),
        }
    })
    .await
}

// ─── Windows native FFmpeg encoder commands (PR after PR8) ─────────
//
// Replaces Chromium's WebCodecs path on Windows because Chromium's
// MFT encoder factory caps at 30 fps. See the design spec at
// docs/superpowers/specs/2026-05-12-windows-native-ffmpeg-encoder-design.md
// for the full motivation. Linux/macOS continue to use the WebCodecs
// path and these commands are stubbed out (or absent) there.

/// Native encoder capability returned by `probe_native_encoders`: one per
/// codec that has a working encoder, hardware first (software, AV1 only,
/// is listed only when no hardware encoder works at all).
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct NativeEncoderCap {
    /// VideoCodec wire id (1=H264_HW, 3=H265, 4=AV1).
    pub codec: i32,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    pub hardware: bool,
    /// FFmpeg encoder name that actually encodes (e.g. "h264_nvenc").
    pub encoder_name: String,
    /// The backend: "nvenc", "amf", "qsv", "vaapi" or "software".
    pub backend: String,
    /// What to show: "NVENC (NVIDIA)", "VAAPI (AMD)", "Quick Sync (Intel)",
    /// "AMF (AMD)", "Software (SVT-AV1)".
    pub label: String,
    /// Software only: the most pixels a second (width × height × fps) the
    /// CPU is allowed, within `max_*`; a stream above it is refused, so the
    /// Go Live UI greys those combinations out. 0 for hardware (no limit
    /// beyond `max_*`).
    pub max_pixel_rate: u32,
    /// Whether this encoder passed the hardware HEVC 4:4:4 (`rext`) probe.
    pub chroma_444: bool,
    /// Label of the hardware backend that passed HEVC 4:4:4 (may differ from
    /// `label` on hybrid GPUs, e.g. AMF for 4:2:0 and NVENC for 4:4:4).
    pub chroma_444_label: Option<String>,
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn native_caps(report: &crate::media::encoder_probe::ProbeReport) -> Vec<NativeEncoderCap> {
    report
        .caps
        .iter()
        .map(|c| NativeEncoderCap {
            codec: c.codec as i32,
            max_width: c.max_width,
            max_height: c.max_height,
            max_fps: c.max_fps,
            hardware: c.hardware,
            encoder_name: c.encoder_name.clone(),
            backend: c.backend.id().to_string(),
            label: c.label.clone(),
            max_pixel_rate: c.max_pixel_rate.min(u32::MAX as u64) as u32,
            chroma_444: c.chroma_444,
            chroma_444_label: c.chroma_444_label.clone(),
        })
        .collect()
}

/// Run the native encoder probe now and return what works: each backend
/// in this machine's order is opened as a stream would open it and encodes
/// a few small frames (`media::encoder_probe`). The result replaces the
/// cached one.
///
/// Async + spawn_blocking: the probe opens real hardware encoder sessions,
/// which takes hundreds of ms — as a sync napi fn it ran on the Electron
/// main thread and froze every window for the duration.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub async fn probe_native_encoders() -> Result<Vec<NativeEncoderCap>, CoreError> {
    crate::rt::run(async move {
        let probed = crate::rt::spawn_blocking(crate::media::encoder_probe::probe)
            .await
            .map_err(|e| CoreError::other(format!("encoder probe failed: {}", e)))?;
        Ok(native_caps(&probed.report))
    })
    .await
}

/// The native encoders as last probed on this machine: the process's
/// result, else the one saved for these GPUs and drivers
/// (`<user data>/encoder_probe.json`), else a probe now. What a client
/// without its own cache (the GPUI client) calls when it needs the list,
/// e.g. on opening Go Live; never on the startup path.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub async fn cached_native_encoders() -> Result<Vec<NativeEncoderCap>, CoreError> {
    crate::rt::run(async move {
        let probed = crate::rt::spawn_blocking(crate::media::encoder_probe::cached)
            .await
            .map_err(|e| CoreError::other(format!("encoder probe failed: {}", e)))?;
        Ok(native_caps(&probed.report))
    })
    .await
}

/// Force the next encoded frame on the active stream (if any) to be a
/// keyframe. Wired from the renderer's `keyframe_requested` event.
/// On Linux/macOS this is a no-op stub — the renderer's WebCodecs
/// encoder handles keyframe forcing in JS via VideoEncoder.encode's
/// `keyFrame: true` option.
pub async fn force_keyframe() -> Result<(), CoreError> {
    crate::rt::run(async move {
        // Native pipelines (Windows always; Linux when native_encode is on)
        // own keyframe forcing. On macOS / the Linux renderer-fallback path
        // this is a no-op — WebCodecs forces keyframes JS-side.
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        {
            let state_arc = state::shared();
            let guard = state_arc.lock().await;
            if let Some(engine) = &guard.video_engine {
                engine.request_keyframe();
            }
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct RequestStreamKeyframeArgs {
    /// Uid of the streamer whose next frame should be an IDR.
    pub uid: i64,
}

/// Watcher-side keyframe request: send a UdpKeyframeRequest (PLI) to
/// the named streamer over the media socket. The receive thread fires
/// these automatically on reassembly gaps, but the *renderer* also
/// drops frames (decoder-queue backpressure, decoder errors) that
/// native can't see — this command lets it re-request a keyframe
/// instead of freezing until the next natural IDR. Callers throttle.
/// Per-streamer throttle for renderer-driven PLIs. The renderer already gates
/// to 1/s, but don't trust it: a buggy or looping renderer must not be able to
/// flood a streamer (and the relay) with keyframe requests.
static KEYFRAME_REQ_LAST: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::OnceLock::new();

pub async fn request_stream_keyframe(args: RequestStreamKeyframeArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        use crate::media::video_packet::UdpKeyframeRequest;
        {
            let map = KEYFRAME_REQ_LAST
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
            let mut guard = map.lock().unwrap();
            let now = std::time::Instant::now();
            let key = args.uid.to_string();
            if let Some(&last) = guard.get(&key) {
                if now.duration_since(last) < std::time::Duration::from_millis(500) {
                    return Ok(()); // throttled — a PLI for this streamer went out recently
                }
            }
            guard.insert(key, now);
        }
        let (socket, sender_id) = {
            let state_arc = state::shared();
            let guard = state_arc.lock().await;
            match guard.voice_engine.as_ref() {
                Some(v) => (v.media_socket(), v.sender_id().to_string()),
                // Not in voice — nothing to request from; benign no-op.
                None => return Ok(()),
            }
        };
        let pli = UdpKeyframeRequest::new(&sender_id, &args.uid.to_string());
        let _ = socket.send(&pli.to_bytes());
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_caps_map_by_wire_byte_and_drop_unknown_ones() {
        for codec in 1u8..=4 {
            let v = CodecCapValue { codec, max_width: 1920, max_height: 1080, max_fps: 60 };
            let back = cap_to_value(&value_to_cap(&v).expect("a known codec"));
            assert_eq!((back.codec, back.max_width, back.max_height, back.max_fps), (codec, 1920, 1080, 60));
        }
        for codec in [0u8, 5, 255] {
            assert!(value_to_cap(&CodecCapValue { codec, max_width: 1, max_height: 1, max_fps: 1 }).is_none());
        }
    }
}
