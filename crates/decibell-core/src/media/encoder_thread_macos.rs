//! macOS Apple Silicon screen-share encoder thread:
//! - Receives zero-copy `IOSurface`-backed `420v` `CVPixelBuffer`s from ScreenCaptureKit
//!   (`capture_sck::SckVideoCapture`).
//! - Hardware path: feeds `CVPixelBuffer` directly into `VideoToolboxEncoder`
//!   (`VTCompressionSession` with `EnableLowLatencyRateControl = true`, `RealTime = true`,
//!   `AllowFrameReordering = false`, glitch-free live `VTSessionSetProperty(AverageBitRate)`).
//! - Software fallback: locks unified-memory `420v` `CVPixelBuffer` read-only and feeds
//!   ARM64-SIMD `SoftwareEncoder` (`libsvtav1`) directly with zero staging copies.
//! - Delivers Annex-B / AV1 packets through `FramePacer` -> UDP `VideoSender`, local
//!   self-preview (`events::send_stream_frame`), `clip::recorder()`, and 15 s `ThumbnailWorker`.

#![cfg(target_os = "macos")]

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::bitrate_preset::stream_keyframe_secs;
use super::caps::CodecKind;
use super::capture_sck::{SckCaptureEnd, SckCaptureEndSlot, SckVideoCapture, SckVideoFrame};
use super::encoder_backend::{Backend, Candidate, SOFTWARE_ENCODER};
use super::encoder_software::SoftwareEncoder;
use super::encoder_videotoolbox::{
    K_CV_PIXEL_FORMAT_32_BGRA, K_CV_PIXEL_FORMAT_420_NV12_VIDEO, PixelTransfer,
    RetainedPixelBuffer, VideoToolboxEncoder,
};
use super::thumb_encode::{
    ThumbnailJob, ThumbnailSchedule, ThumbnailWorker, thumbnail_target_size,
};
use super::video_packet::{EncoderWireTag, inject_keyframe_encoder_tag};
use super::video_pipeline::{BitrateController, FramePacer, PacerSubmit, PictureKbps, VideoSender};
use crate::events;

const MAX_CONSECUTIVE_FAILURES: u32 = 60;
const EARLY_FAILURES: u32 = 10;
const STOP_JOIN_TIMEOUT: Duration = Duration::from_secs(3);

pub struct MacReconfigureParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: PictureKbps,
    pub total_kbps: u32,
    pub adaptive_bitrate: bool,
    pub detail: bool,
    pub clippable_gop: bool,
    pub include_cursor: bool,
}

pub enum MacEncoderCmd {
    Reconfigure {
        params: MacReconfigureParams,
        reply: mpsc::SyncSender<Result<(u32, u32, CodecKind, String), String>>,
    },
    SwapSource {
        new_capture: SckVideoCapture,
        new_rx: mpsc::Receiver<SckVideoFrame>,
        new_end: Arc<SckCaptureEndSlot>,
        reconfigure: Option<MacReconfigureParams>,
        reply: mpsc::SyncSender<Result<(u32, u32, CodecKind, String), String>>,
    },
}

pub struct MacEncoderThread {
    stop: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    cmd_tx: mpsc::Sender<MacEncoderCmd>,
    thread: Option<JoinHandle<()>>,
}

pub struct MacEncoderConfig {
    pub candidate: Candidate,
    pub codec: CodecKind,
    pub encoder_label: String,
    pub software_fallback: bool,
    pub codec_wire_byte: u8,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: PictureKbps,
    pub total_kbps: u32,
    pub adaptive_bitrate: bool,
    pub detail: bool,
    pub clippable_gop: bool,
    pub include_cursor: bool,
    pub local_username: Arc<str>,
    pub video_sender: Arc<VideoSender>,
    pub thumbnail_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
}

enum ActiveEncoder {
    VideoToolbox(VideoToolboxEncoder),
    Software(SoftwareEncoder),
}

impl ActiveEncoder {
    fn open(
        backend: Backend,
        codec: CodecKind,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        detail: bool,
        clippable_gop: bool,
    ) -> Result<Self, String> {
        let kf_secs = stream_keyframe_secs(detail, false, clippable_gop);
        match backend {
            Backend::VideoToolbox => Ok(Self::VideoToolbox(VideoToolboxEncoder::open(
                codec,
                width,
                height,
                fps,
                bitrate_kbps,
                kf_secs,
                detail,
            )?)),
            Backend::Software => {
                let gop_frames = (fps.max(1) * kf_secs).max(fps.max(1));
                Ok(Self::Software(SoftwareEncoder::open(
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                    gop_frames,
                    detail,
                )?))
            }
            other => Err(format!("{} is not built on macOS", other.id())),
        }
    }

    fn encoder_name(&self) -> &'static str {
        match self {
            Self::VideoToolbox(vt) => vt.encoder_name(),
            Self::Software(_) => SOFTWARE_ENCODER,
        }
    }
}

impl MacEncoderThread {
    pub fn start(
        capture: SckVideoCapture,
        rx: mpsc::Receiver<SckVideoFrame>,
        end: Arc<SckCaptureEndSlot>,
        cfg: MacEncoderConfig,
    ) -> Result<
        Self,
        (
            String,
            Option<(SckVideoCapture, mpsc::Receiver<SckVideoFrame>, Arc<SckCaptureEndSlot>)>,
        ),
    > {
        let encoder = match ActiveEncoder::open(
            cfg.candidate.backend,
            cfg.codec,
            cfg.width,
            cfg.height,
            cfg.fps,
            cfg.bitrate_kbps.get(),
            cfg.detail,
            cfg.clippable_gop,
        ) {
            Ok(enc) => enc,
            Err(e) => return Err((e, Some((capture, rx, end)))),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let force_keyframe = Arc::new(AtomicBool::new(true));
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let stop_t = Arc::clone(&stop);
        let kf_t = Arc::clone(&force_keyframe);
        let handle = match std::thread::Builder::new()
            .name("decibell-encoder-macos".to_string())
            .spawn(move || {
                super::macos_qos::set_thread_qos_user_initiated();
                let stop_guard = Arc::clone(&stop_t);
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_loop(capture, rx, end, encoder, cfg, stop_t, kf_t, cmd_rx);
                }));
                super::stream_counters::clear_outgoing_bitrate();
                if let Err(payload) = res {
                    let msg = payload
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_string())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "macOS encoder thread panicked".to_string());
                    log::error!("[encoder/macos] thread panicked: {msg}");
                    if !stop_guard.load(Ordering::Relaxed) {
                        events::emit_native_stream_failed(msg);
                    }
                }
            }) {
            Ok(h) => h,
            Err(e) => {
                return Err((format!("Failed to spawn macOS encoder thread: {e}"), None));
            }
        };

        Ok(Self {
            stop,
            force_keyframe,
            cmd_tx,
            thread: Some(handle),
        })
    }

    pub fn force_keyframe_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.force_keyframe)
    }

    pub fn request_keyframe(&self) {
        self.force_keyframe.store(true, Ordering::Relaxed);
    }

    pub fn reconfigure(
        &self,
        params: MacReconfigureParams,
    ) -> Result<(u32, u32, CodecKind, String), String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(MacEncoderCmd::Reconfigure { params, reply: tx })
            .map_err(|_| "Encoder thread is not running".to_string())?;
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| "Timed out waiting for encoder reconfigure".to_string())?
    }

    pub fn swap_source(
        &self,
        new_capture: SckVideoCapture,
        new_rx: mpsc::Receiver<SckVideoFrame>,
        new_end: Arc<SckCaptureEndSlot>,
        reconfigure: Option<MacReconfigureParams>,
    ) -> Result<(u32, u32, CodecKind, String), String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(MacEncoderCmd::SwapSource {
                new_capture,
                new_rx,
                new_end,
                reconfigure,
                reply: tx,
            })
            .map_err(|_| "Encoder thread is not running".to_string())?;
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| "Timed out waiting for source switch".to_string())?
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let started = Instant::now();
            while !handle.is_finished() && started.elapsed() < STOP_JOIN_TIMEOUT {
                std::thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                log::warn!("[encoder/macos] thread did not exit within {STOP_JOIN_TIMEOUT:?}; detaching");
            }
        }
    }
}

impl Drop for MacEncoderThread {
    fn drop(&mut self) {
        self.stop();
    }
}

fn codec_wire_byte(codec: CodecKind) -> u8 {
    match codec {
        CodecKind::H264Hw => super::video_packet::CODEC_H264_HW,
        CodecKind::H265 => super::video_packet::CODEC_H265,
        CodecKind::Av1 => super::video_packet::CODEC_AV1,
        _ => super::video_packet::CODEC_H264_HW,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_loop(
    mut capture: SckVideoCapture,
    mut rx: mpsc::Receiver<SckVideoFrame>,
    mut end: Arc<SckCaptureEndSlot>,
    mut encoder: ActiveEncoder,
    mut cfg: MacEncoderConfig,
    stop: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    cmd_rx: mpsc::Receiver<MacEncoderCmd>,
) {
    let mut current = (cfg.candidate, cfg.codec);
    let mut current_label = cfg.encoder_label.clone();
    let wire_codec = Cell::new(cfg.codec_wire_byte);
    let wire_tag = Cell::new(EncoderWireTag::from_backend(cfg.candidate.backend));
    let active_w = Cell::new(cfg.width);
    let active_h = Cell::new(cfg.height);
    let active_fps = Cell::new(cfg.fps.max(1));
    let proven = Cell::new(false);
    let frames_sent = Cell::new(0u32);

    let own_uid = cfg.local_username.parse::<i64>().unwrap_or(0);
    let mut bitrate_ctrl = BitrateController::new(cfg.bitrate_kbps.get());
    let mut encoder_open_kbps = cfg.bitrate_kbps.get();
    let mut last_bitrate_reopen: Option<Instant> = None;
    let mut last_telemetry = Instant::now();
    let mut last_idr = Instant::now();
    let mut last_frame_time = Instant::now();
    let mut last_frame: Option<RetainedPixelBuffer> = None;
    let mut scaled_nv12: Option<RetainedPixelBuffer> = None;
    let mut thumb_bgra: Option<RetainedPixelBuffer> = None;
    let pixel_transfer = PixelTransfer::new().ok();

    let mut thumb_schedule = ThumbnailSchedule::new();
    let thumb_worker = ThumbnailWorker::spawn(cfg.thumbnail_tx.clone());
    let mut pacer = FramePacer::start(cfg.video_sender.clone());
    let mut tagged_key = Vec::new();
    let local_username = cfg.local_username.clone();
    let stream_start = Instant::now();
    let mut last_pts_90khz: i64 = -1;
    let mut frame_index: i64 = 0;
    let mut consecutive_failures = 0u32;

    super::stream_counters::set_outgoing_bitrate(
        encoder_open_kbps,
        bitrate_ctrl.configured_kbps(),
        cfg.adaptive_bitrate,
        false,
    );

    let mut on_packet = |data: &[u8], is_key: bool, pkt_pts: i64, pts_is_90khz: bool| {
        proven.set(true);
        let codec_byte = wire_codec.get();
        let payload: &[u8] = if is_key
            && inject_keyframe_encoder_tag(codec_byte, false, wire_tag.get(), data, &mut tagged_key)
        {
            &tagged_key
        } else {
            data
        };
        if let PacerSubmit::Shed {
            request_keyframe: true,
        } = pacer.submit(codec_byte, is_key, payload)
        {
            force_keyframe.store(true, Ordering::Relaxed);
        }
        super::clip::recorder().record_own_video(
            codec_byte,
            is_key,
            active_w.get(),
            active_h.get(),
            payload,
            None,
        );
        if events::is_stream_frame_sink(&local_username) {
            let timestamp_us = if pts_is_90khz {
                pkt_pts.saturating_mul(1_000_000) / 90_000
            } else {
                pkt_pts.saturating_mul(1_000_000) / active_fps.get().max(1) as i64
            };
            events::send_stream_frame(events::StreamFrame {
                key: local_username.clone(),
                codec: codec_byte,
                keyframe: is_key,
                timestamp: timestamp_us,
                data: super::frame_pool::take_copy(payload),
                description: None,
                discontinuity: false,
            });
        }
        frames_sent.set(frames_sent.get() + 1);
    };

    let apply_reconfigure = |params: MacReconfigureParams,
                             capture: &mut SckVideoCapture,
                             encoder: &mut ActiveEncoder,
                             current: (Candidate, CodecKind),
                             current_label: &str,
                             cfg: &mut MacEncoderConfig,
                             bitrate_ctrl: &mut BitrateController,
                             encoder_open_kbps: &mut u32,
                             scaled_nv12: &mut Option<RetainedPixelBuffer>,
                             thumb_bgra: &mut Option<RetainedPixelBuffer>|
     -> Result<(u32, u32, CodecKind, String), String> {
        if current.0.backend == Backend::Software {
            if let Some(why) = super::encoder_backend::software_refusal(
                params.width,
                params.height,
                params.fps,
                super::encoder_probe::logical_cpus(),
            ) {
                return Err(why);
            }
        }
        let reopened = ActiveEncoder::open(
            current.0.backend,
            current.1,
            params.width,
            params.height,
            params.fps,
            params.bitrate_kbps.get(),
            params.detail,
            params.clippable_gop,
        )?;
        *encoder = reopened;
        capture.update_config(params.width, params.height, params.fps, params.include_cursor);
        *scaled_nv12 = None;
        *thumb_bgra = None;
        cfg.width = params.width;
        cfg.height = params.height;
        cfg.fps = params.fps.max(1);
        cfg.bitrate_kbps = params.bitrate_kbps;
        cfg.total_kbps = params.total_kbps;
        cfg.adaptive_bitrate = params.adaptive_bitrate;
        cfg.detail = params.detail;
        cfg.clippable_gop = params.clippable_gop;
        cfg.include_cursor = params.include_cursor;
        active_w.set(params.width);
        active_h.set(params.height);
        active_fps.set(cfg.fps);
        cfg.video_sender.set_frame_rate(cfg.fps);
        cfg.video_sender.set_total_bitrate(params.total_kbps);
        *bitrate_ctrl = BitrateController::new(params.bitrate_kbps.get());
        *encoder_open_kbps = params.bitrate_kbps.get();
        force_keyframe.store(true, Ordering::Relaxed);
        super::stream_counters::set_outgoing_bitrate(
            *encoder_open_kbps,
            bitrate_ctrl.configured_kbps(),
            cfg.adaptive_bitrate,
            false,
        );
        if own_uid > 0 {
            super::clip::recorder().start_own_stream(own_uid, params.width, params.height);
        }
        log::info!(
            "[encoder/{}] reconfigured in-place to {}x{}@{} ({} kbps, {})",
            encoder.encoder_name(),
            params.width,
            params.height,
            params.fps,
            params.total_kbps,
            if params.adaptive_bitrate { "auto" } else { "manual" }
        );
        Ok((params.width, params.height, current.1, current_label.to_string()))
    };

    let mut note_proven_sent = false;
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                MacEncoderCmd::Reconfigure { params, reply } => {
                    let res = apply_reconfigure(
                        params,
                        &mut capture,
                        &mut encoder,
                        current,
                        &current_label,
                        &mut cfg,
                        &mut bitrate_ctrl,
                        &mut encoder_open_kbps,
                        &mut scaled_nv12,
                        &mut thumb_bgra,
                    );
                    let _ = reply.try_send(res);
                }
                MacEncoderCmd::SwapSource {
                    mut new_capture,
                    new_rx,
                    new_end,
                    reconfigure,
                    reply,
                } => {
                    // Validate and apply reconfigure against `new_capture` BEFORE replacing
                    // the live capture so a failed reconfigure (e.g. software ceiling refusal)
                    // leaves the existing live stream intact.
                    let res = if let Some(params) = reconfigure {
                        apply_reconfigure(
                            params,
                            &mut new_capture,
                            &mut encoder,
                            current,
                            &current_label,
                            &mut cfg,
                            &mut bitrate_ctrl,
                            &mut encoder_open_kbps,
                            &mut scaled_nv12,
                            &mut thumb_bgra,
                        )
                    } else {
                        force_keyframe.store(true, Ordering::Relaxed);
                        Ok((cfg.width, cfg.height, current.1, current_label.clone()))
                    };
                    if res.is_ok() {
                        capture = new_capture;
                        rx = new_rx;
                        end = new_end;
                        last_frame = None;
                        consecutive_failures = 0;
                        thumb_schedule.force_now();
                    }
                    let _ = reply.try_send(res);
                }
            }
        }

        if let Some(ended) = end.take() {
            if !stop.load(Ordering::Relaxed) {
                match ended {
                    SckCaptureEnd::SourceGone(reason) => {
                        log::info!("[encoder/macos] capture source ended: {reason}");
                        events::emit_stream_capture_ended();
                    }
                    SckCaptureEnd::Failed(reason) => {
                        log::error!("[encoder/macos] capture failed: {reason}");
                        events::emit_native_stream_failed(reason);
                    }
                }
            }
            break;
        }

        let repeat_interval = Duration::from_millis((1000 / cfg.fps.max(1)).max(8) as u64);
        let wait_timeout = repeat_interval.min(Duration::from_millis(25));
        let (pb, is_repeat) = match rx.recv_timeout(wait_timeout) {
            Ok(frame) => {
                // Drain to newest frame if capture got ahead.
                let mut newest = frame;
                while let Ok(newer) = rx.try_recv() {
                    newest = newer;
                }
                last_frame = Some(newest.pixel_buffer.clone());
                last_frame_time = Instant::now();
                (newest.pixel_buffer, false)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(ref prev) = last_frame {
                    if last_frame_time.elapsed() >= repeat_interval
                        || force_keyframe.load(Ordering::Relaxed)
                    {
                        last_frame_time = Instant::now();
                        (prev.clone(), true)
                    } else {
                        continue;
                    }
                } else {
                    continue;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if !stop.load(Ordering::Relaxed) {
                    let msg = end
                        .take()
                        .map(|e| match e {
                            SckCaptureEnd::SourceGone(m) | SckCaptureEnd::Failed(m) => m,
                        })
                        .unwrap_or_else(|| "Screen capture ended".to_string());
                    log::info!("[encoder/macos] capture channel closed: {msg}");
                    events::emit_stream_capture_ended();
                }
                break;
            }
        };

        // Ensure pixel buffer matches encoder dimensions (hardware VTPixelTransferSession if not).
        let encode_pb: &RetainedPixelBuffer =
            if pb.width() == cfg.width && pb.height() == cfg.height {
                &pb
            } else if let Some(ref xfer) = pixel_transfer {
                if scaled_nv12.is_none() {
                    scaled_nv12 = RetainedPixelBuffer::new_iosurface(
                        cfg.width,
                        cfg.height,
                        K_CV_PIXEL_FORMAT_420_NV12_VIDEO,
                    )
                    .ok();
                }
                if let Some(ref dst) = scaled_nv12 {
                    if xfer.transfer(&pb, dst).is_ok() {
                        dst
                    } else {
                        &pb
                    }
                } else {
                    &pb
                }
            } else {
                &pb
            };

        // Schedule periodic thumbnail (first frame, +2 s, then every 15 s).
        // Allocate `thumb_bgra` at the final <=960 px thumbnail size so VTPixelTransferSession
        // downscales + converts NV12->BGRA in hardware in one pass (~2 MB instead of 33 MB at 4K).
        let now = Instant::now();
        if !is_repeat && thumb_schedule.due(now) {
            if let Some(ref xfer) = pixel_transfer {
                if thumb_bgra.is_none() {
                    let (tw, th) = thumbnail_target_size(cfg.width, cfg.height);
                    thumb_bgra = RetainedPixelBuffer::new_iosurface(
                        tw.max(2) & !1,
                        th.max(2) & !1,
                        K_CV_PIXEL_FORMAT_32_BGRA,
                    )
                    .ok();
                }
                if let Some(ref dst) = thumb_bgra {
                    if xfer.transfer(encode_pb, dst).is_ok() {
                        if let Ok((tw, th, bgra)) = dst.copy_bgra_packed() {
                            thumb_worker.submit(ThumbnailJob {
                                pixels: bgra,
                                width: tw as usize,
                                height: th as usize,
                                stride: (tw as usize) * 4,
                                color: jpeg_encoder::ColorType::Bgra,
                            });
                            thumb_schedule.taken(now);
                        }
                    }
                }
            }
        }

        // Periodic IDR (critical because VideoToolbox LLRC defaults to infinite GOP) + PLI trigger.
        let kf_period = Duration::from_secs(stream_keyframe_secs(cfg.detail, false, cfg.clippable_gop) as u64);
        let periodic_idr = last_idr.elapsed() >= kf_period;
        let want_kf = force_keyframe.swap(false, Ordering::Relaxed) || periodic_idr;
        if want_kf {
            last_idr = now;
        }

        let encode_started = Instant::now();
        let encoded_res = match &mut encoder {
            ActiveEncoder::VideoToolbox(vt) => {
                // VideoToolbox requires strictly monotonically increasing presentation timestamps.
                let raw_pts =
                    (stream_start.elapsed().as_micros() as i64).saturating_mul(90) / 1000;
                let pts_90khz = raw_pts.max(last_pts_90khz + 1);
                last_pts_90khz = pts_90khz;
                vt.encode_and_drain(encode_pb, pts_90khz, want_kf, |data, is_key, pts| {
                    on_packet(data, is_key, pts, true)
                })
            }
            ActiveEncoder::Software(sw) => {
                let pts = frame_index;
                frame_index += 1;
                encode_pb
                    .with_nv12_read(|y, y_stride, uv, uv_stride| {
                        sw.send_nv12(y, y_stride, uv, uv_stride, pts, want_kf)
                    })
                    .and_then(|r| r)
                    .and_then(|()| {
                        sw.for_each_packet(|data, is_key, pkt_pts| {
                            on_packet(data, is_key, pkt_pts, false);
                        })
                    })
            }
        };

        let ok = encoded_res.is_ok();
        super::stream_counters::encoded(is_repeat, encode_started.elapsed(), ok);

        if ok {
            consecutive_failures = 0;
            if proven.get() && !note_proven_sent {
                note_proven_sent = true;
                super::encoder_probe::note_working(current.0, current.1);
            }
        } else {
            consecutive_failures += 1;
            let err = encoded_res.unwrap_err();
            if consecutive_failures == 1 || consecutive_failures % 20 == 0 {
                log::warn!("[encoder/{}] encode failed ({consecutive_failures}): {err}", encoder.encoder_name());
            }
            // Trial-period fallthrough from VideoToolbox to software SVT-AV1.
            if !proven.get()
                && consecutive_failures >= EARLY_FAILURES
                && current.0.backend == Backend::VideoToolbox
                && cfg.software_fallback
            {
                super::encoder_probe::note_failed(current.0, current.1, &err);
                log::warn!(
                    "[encoder/macos] VideoToolbox failed before first packet ({err}); falling back to Software (SVT-AV1)"
                );
                let sw_cand = Candidate {
                    backend: Backend::Software,
                    adapter: None,
                };
                match ActiveEncoder::open(
                    Backend::Software,
                    CodecKind::Av1,
                    cfg.width,
                    cfg.height,
                    cfg.fps,
                    cfg.bitrate_kbps.get(),
                    cfg.detail,
                    cfg.clippable_gop,
                ) {
                    Ok(sw) => {
                        encoder = sw;
                        current = (sw_cand, CodecKind::Av1);
                        current_label = "Software (SVT-AV1)".to_string();
                        wire_codec.set(codec_wire_byte(CodecKind::Av1));
                        wire_tag.set(EncoderWireTag::SoftwareSvtAv1);
                        consecutive_failures = 0;
                        force_keyframe.store(true, Ordering::Relaxed);
                        continue;
                    }
                    Err(sw_err) => {
                        if !stop.load(Ordering::Relaxed) {
                            events::emit_native_stream_failed(format!(
                                "VideoToolbox failed ({err}); SVT-AV1 fallback also failed ({sw_err})"
                            ));
                        }
                        break;
                    }
                }
            }
            if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                if !stop.load(Ordering::Relaxed) {
                    events::emit_native_stream_failed(format!(
                        "macOS encoder failed {consecutive_failures} consecutive frames: {err}"
                    ));
                }
                break;
            }
        }

        // 1-second telemetry + AIMD congestion control (glitch-free live VT bitrate update).
        if last_telemetry.elapsed() >= Duration::from_secs(1) {
            last_telemetry = Instant::now();
            let loss = cfg.video_sender.take_loss_window();
            let rtt_ms = cfg.video_sender.take_rtt_window_ms();
            if cfg.adaptive_bitrate {
                let _ = bitrate_ctrl.on_window_with_rtt(loss, rtt_ms);
                cfg.video_sender
                    .set_delta_fec(bitrate_ctrl.delta_fec_active());
                cfg.video_sender
                    .set_tight_pacing(bitrate_ctrl.is_delay_inflated());
                let target_kbps = bitrate_ctrl.effective_picture_kbps();
                let congested = bitrate_ctrl.is_congested();
                cfg.video_sender
                    .set_effective_picture_bitrate(target_kbps, congested);
                if target_kbps != encoder_open_kbps {
                    match &mut encoder {
                        ActiveEncoder::VideoToolbox(vt) => {
                            if vt.set_bitrate_kbps(target_kbps) {
                                encoder_open_kbps = target_kbps;
                            }
                        }
                        ActiveEncoder::Software(_) => {
                            let reopen_target = bitrate_ctrl.current_kbps();
                            let cooled = last_bitrate_reopen
                                .is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
                            if cooled
                                && BitrateController::should_reopen_encoder(
                                    reopen_target,
                                    encoder_open_kbps,
                                    bitrate_ctrl.configured_kbps(),
                                )
                            {
                                if let Ok(reopened) = ActiveEncoder::open(
                                    Backend::Software,
                                    CodecKind::Av1,
                                    cfg.width,
                                    cfg.height,
                                    cfg.fps,
                                    reopen_target,
                                    cfg.detail,
                                    cfg.clippable_gop,
                                ) {
                                    encoder = reopened;
                                    encoder_open_kbps = reopen_target;
                                    last_bitrate_reopen = Some(Instant::now());
                                    force_keyframe.store(true, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                }
                super::stream_counters::set_outgoing_bitrate(
                    encoder_open_kbps,
                    bitrate_ctrl.configured_kbps(),
                    true,
                    congested,
                );
            }
        }
    }

    drop(pacer);
    drop(thumb_worker);
    drop(encoder);
    drop(capture);
}
