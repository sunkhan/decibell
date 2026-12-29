//! Modern Clip Trimmer & Per-Speaker Audio Mixer modal.
//!
//! Opened from the "Edit / Share" toast action after saving a clip or from Settings → Clips.
//! Features:
//! - Live hardware-decoded video preview via `decibell-media::Player` + `decibell-video::VideoView`.
//! - Interactive dual-handle timeline with keyframe ticks, dimmed trim curtains, playhead scrubbing,
//!   and per-speaker speech-activity lanes.
//! - Per-speaker audio toggles (click any speaker chip to remove their voice from the clip) with
//!   fast background audio remixing for live preview, plus transparent `FLAG_NO_CLIP` opt-out badges.
//! - Local Save Over / Save Copy with Single / Dual / 3-Track selector, and one-click Share to Chat
//!   (always single mixed track) with target channel selector and server attachment-cap feedback.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use decibell_attachments::upload::UploadSource;
use decibell_common::{BoundsCell, UserAvatar, display_name};
use decibell_core::annotations::StrokeKind;
use decibell_core::config::ClipExportTracks;
use decibell_core::media::clip::{ExportEditedClipRequest, SavedClipInfo};
use decibell_core::media::clip_annotations::AnnotationTimeline;
use decibell_media::{Open, Phase, Player};
use decibell_model::actions::clips as clip_actions;
use decibell_model::stores::community::ChannelKind;
use decibell_model::stores::overlays::modal;
use decibell_model::stores::permissions::perm;
use decibell_model::{ChannelId, Model, ServerId, actions};
use decibell_text::input::{InputEvent, InputState, TextInput};
use decibell_ui::{
    ActiveTheme as _, Button, ButtonSize, ButtonVariant, CloseRequest, FontRole, Icon, IconName,
    Label, Modal, Segment, SegmentedControl, Select, SelectOption, SelectSize, TextField,
    title_tooltip,
};
use decibell_video::{Fit, VideoHub, VideoView};
use futures::StreamExt as _;
use gpui::{
    AnyElement, App, BorderStyle, Bounds, ClickEvent, Context, Corners, Edges, Entity,
    Focusable as _, Hsla, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PathBuilder, Render, SharedString, Subscription, Task, Window, canvas, div, point, prelude::*,
    px, quad, size, transparent_black,
};

use crate::annotations::palette_color;
use crate::scrim::{self, black, white};

/// Minimum trim selection length (500 ms).
const MIN_SELECTION_MS: u64 = 500;
/// Width of each draggable trim handle pill.
const HANDLE_W: f32 = 12.;

/// Isolated 10 Hz timecode display so 30 Hz playhead ticks never re-render the full modal.
struct PlayheadTimecode {
    playhead_ms: u64,
    duration_ms: u64,
    last_tenth: u64,
}

impl PlayheadTimecode {
    fn set(&mut self, playhead_ms: u64, duration_ms: u64, cx: &mut Context<Self>) {
        let tenth = playhead_ms / 100;
        let changed = tenth != self.last_tenth || duration_ms != self.duration_ms;
        self.playhead_ms = playhead_ms;
        self.duration_ms = duration_ms;
        self.last_tenth = tenth;
        if changed {
            cx.notify();
        }
    }
}

impl Render for PlayheadTimecode {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        Label::new(SharedString::from(format!(
            "{} / {}",
            clip_actions::format_clip_duration(self.playhead_ms),
            clip_actions::format_clip_duration(self.duration_ms.max(1)),
        )))
        .font(FontRole::Meta)
        .size(12.)
        .weight(500.)
        .color(theme.color_text_primary)
    }
}

/// Isolated 30 Hz playhead needle overlay inside `#trimmer-timeline`.
struct PlayheadNeedle {
    playhead_ms: u64,
    duration_ms: u64,
}

impl PlayheadNeedle {
    fn set(&mut self, playhead_ms: u64, duration_ms: u64, cx: &mut Context<Self>) {
        if self.playhead_ms != playhead_ms || self.duration_ms != duration_ms {
            self.playhead_ms = playhead_ms;
            self.duration_ms = duration_ms;
            cx.notify();
        }
    }
}

impl Render for PlayheadNeedle {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let dur_ms = self.duration_ms.max(1);
        let play_pct = (self.playhead_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);
        div()
            .absolute()
            .inset_0()
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left(gpui::relative(play_pct))
                    .ml(px(-4.))
                    .w(px(10.))
                    .h(px(6.))
                    .rounded_b(px(2.))
                    .bg(gpui::white()),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(gpui::relative(play_pct))
                    .w(px(2.))
                    .bg(gpui::white())
                    .shadow_sm(),
            )
    }
}

/// Isolated 30 Hz live vector annotation overlay rendered on top of `VideoView`
/// inside `#trimmer-video-stage`. Shares `AnnotationTimeline::evaluate_at` with
/// the MP4 burn-in exporter so preview and export match 1:1.
struct ClipAnnotationPreviewLayer {
    timeline: AnnotationTimeline,
    video_w: u32,
    video_h: u32,
    playhead_ms: u64,
    enabled: bool,
    hidden_uids: HashSet<i64>,
    stage_bounds: BoundsCell,
}

impl ClipAnnotationPreviewLayer {
    fn set_clip(&mut self, timeline: AnnotationTimeline, video_w: u32, video_h: u32, enabled: bool, cx: &mut Context<Self>) {
        self.timeline = timeline;
        self.video_w = video_w.max(1);
        self.video_h = video_h.max(1);
        self.enabled = enabled;
        self.hidden_uids.clear();
        cx.notify();
    }

    fn set_playhead(&mut self, playhead_ms: u64, cx: &mut Context<Self>) {
        if self.playhead_ms != playhead_ms {
            self.playhead_ms = playhead_ms;
            if self.enabled && !self.timeline.is_empty() {
                cx.notify();
            }
        }
    }

    fn set_visibility(&mut self, enabled: bool, hidden_uids: HashSet<i64>, cx: &mut Context<Self>) {
        self.enabled = enabled;
        self.hidden_uids = hidden_uids;
        cx.notify();
    }

    fn contain_rect(&self, stage_w: f32, stage_h: f32) -> (f32, f32, f32, f32) {
        if stage_w <= 0.0 || stage_h <= 0.0 {
            return (0.0, 0.0, stage_w, stage_h);
        }
        let video_aspect = (self.video_w.max(1) as f32) / (self.video_h.max(1) as f32);
        let stage_aspect = stage_w / stage_h;
        if stage_aspect > video_aspect {
            let h = stage_h;
            let w = h * video_aspect;
            ((stage_w - w) * 0.5, 0.0, w, h)
        } else {
            let w = stage_w;
            let h = w / video_aspect;
            (0.0, (stage_h - h) * 0.5, w, h)
        }
    }
}

impl Render for ClipAnnotationPreviewLayer {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        if !self.enabled || self.timeline.is_empty() {
            return div().into_any_element();
        }
        let eval = self
            .timeline
            .evaluate_at((self.playhead_ms as i64) * 1000, &self.hidden_uids);
        if eval.is_empty() {
            return div().into_any_element();
        }

        let video_w = self.video_w;
        let video_h = self.video_h;
        let strokes = eval.strokes;
        let lasers = eval.lasers;
        let texts = eval.texts;

        // Compute text-pill coordinates from the last measured stage bounds (or 840x360 fallback).
        let measured = self.stage_bounds.get();
        let (sw, sh) = {
            let mw = f32::from(measured.size.width);
            let mh = f32::from(measured.size.height);
            if mw > 1.0 && mh > 1.0 { (mw, mh) } else { (840.0, 360.0) }
        };
        let (rx, ry, rw, rh) = self.contain_rect(sw, sh);

        let vector_canvas = canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let bw = f32::from(bounds.size.width);
                let bh = f32::from(bounds.size.height);
                if bw <= 1.0 || bh <= 1.0 {
                    return;
                }
                let video_aspect = (video_w.max(1) as f32) / (video_h.max(1) as f32);
                let (vx, vy, vw, vh) = if (bw / bh) > video_aspect {
                    let h = bh;
                    let w = h * video_aspect;
                    ((bw - w) * 0.5, 0.0, w, h)
                } else {
                    let w = bw;
                    let h = w / video_aspect;
                    (0.0, (bh - h) * 0.5, w, h)
                };
                let origin = bounds.origin;
                let at_uv = |u: f32, v: f32| point(origin.x + px(vx + u * vw), origin.y + px(vy + v * vh));
                let scale = (vh / 720.0).clamp(0.55, 2.0);

                for st in &strokes {
                    let color = palette_color(st.color);
                    let ink = color.opacity(st.opacity);
                    let halo = black(0.55 * st.opacity);
                    match st.kind {
                        StrokeKind::Pen => {
                            if st.points.len() < 2 {
                                continue;
                            }
                            for (w, col) in [(5.0 * scale, halo), (2.8 * scale, ink)] {
                                let mut pb = PathBuilder::stroke(px(w));
                                pb.move_to(at_uv(st.points[0].0, st.points[0].1));
                                for &(u, v) in &st.points[1..] {
                                    pb.line_to(at_uv(u, v));
                                }
                                if let Ok(path) = pb.build() {
                                    window.paint_path(path, col);
                                }
                            }
                        }
                        StrokeKind::Arrow => {
                            if st.points.len() < 2 {
                                continue;
                            }
                            let (x0, y0) = (vx + st.points[0].0 * vw, vy + st.points[0].1 * vh);
                            let last = st.points[st.points.len() - 1];
                            let (x1, y1) = (vx + last.0 * vw, vy + last.1 * vh);
                            let dx = x1 - x0;
                            let dy = y1 - y0;
                            let len = (dx * dx + dy * dy).sqrt();
                            if len < 3.0 {
                                continue;
                            }
                            let ux = dx / len;
                            let uy = dy / len;
                            let head = (13.0 * scale).min(len * 0.45);
                            let wing = head * 0.55;
                            let bx = x1 - ux * head;
                            let by = y1 - uy * head;
                            let px_v = -uy * wing;
                            let py_v = ux * wing;
                            let at = |x: f32, y: f32| point(origin.x + px(x), origin.y + px(y));
                            for (w, col) in [(5.0 * scale, halo), (2.8 * scale, ink)] {
                                let mut shaft = PathBuilder::stroke(px(w));
                                shaft.move_to(at(x0, y0));
                                shaft.line_to(at(bx, by));
                                if let Ok(path) = shaft.build() {
                                    window.paint_path(path, col);
                                }
                            }
                            let mut head_path = PathBuilder::fill();
                            head_path.move_to(at(x1, y1));
                            head_path.line_to(at(bx + px_v, by + py_v));
                            head_path.line_to(at(bx - px_v, by - py_v));
                            head_path.close();
                            if let Ok(path) = head_path.build() {
                                window.paint_path(path, ink);
                            }
                        }
                        StrokeKind::Box => {
                            if st.points.len() < 2 {
                                continue;
                            }
                            let (x0, y0) = (vx + st.points[0].0 * vw, vy + st.points[0].1 * vh);
                            let last = st.points[st.points.len() - 1];
                            let (x1, y1) = (vx + last.0 * vw, vy + last.1 * vh);
                            let left = x0.min(x1);
                            let top = y0.min(y1);
                            let w = (x1 - x0).abs();
                            let h = (y1 - y0).abs();
                            if w < 2.0 || h < 2.0 {
                                continue;
                            }
                            window.paint_quad(quad(
                                Bounds::new(point(origin.x + px(left), origin.y + px(top)), size(px(w), px(h))),
                                Corners::all(px(5. * scale)),
                                color.opacity(0.12 * st.opacity),
                                Edges::all(px((2.5 * scale).max(1.5))),
                                ink,
                                BorderStyle::Solid,
                            ));
                        }
                    }
                }

                const LASER_BUCKETS: usize = 6;
                for laser in &lasers {
                    let color = palette_color(laser.color);
                    if laser.points.len() >= 2 {
                        let mut i = 0usize;
                        while i + 1 < laser.points.len() {
                            let a_mid = (laser.points[i].2 + laser.points[i + 1].2) * 0.5;
                            let bucket = ((a_mid * LASER_BUCKETS as f32).floor() as usize)
                                .min(LASER_BUCKETS - 1);
                            let bucket_alpha = (bucket as f32 + 0.5) / LASER_BUCKETS as f32;
                            let width = (1.5 + 3.5 * bucket_alpha) * scale;
                            let mut pb = PathBuilder::stroke(px(width));
                            pb.move_to(at_uv(laser.points[i].0, laser.points[i].1));
                            while i + 1 < laser.points.len() {
                                let seg_a = (laser.points[i].2 + laser.points[i + 1].2) * 0.5;
                                let seg_b = ((seg_a * LASER_BUCKETS as f32).floor() as usize)
                                    .min(LASER_BUCKETS - 1);
                                if seg_b != bucket {
                                    break;
                                }
                                pb.line_to(at_uv(laser.points[i + 1].0, laser.points[i + 1].1));
                                i += 1;
                            }
                            if let Ok(path) = pb.build() {
                                window.paint_path(path, color.opacity(bucket_alpha * 0.85));
                            }
                        }
                    }
                    if let Some(&(u, v, alpha)) = laser.points.last() {
                        let cx = vx + u * vw;
                        let cy = vy + v * vh;
                        let outer_r = 9.0 * scale;
                        window.paint_quad(quad(
                            Bounds::new(
                                point(origin.x + px(cx - outer_r), origin.y + px(cy - outer_r)),
                                size(px(outer_r * 2.), px(outer_r * 2.)),
                            ),
                            Corners::all(px(outer_r)),
                            color.opacity(0.32 * alpha),
                            Edges::default(),
                            transparent_black(),
                            BorderStyle::Solid,
                        ));
                        let inner_r = 4.5 * scale;
                        window.paint_quad(quad(
                            Bounds::new(
                                point(origin.x + px(cx - inner_r), origin.y + px(cy - inner_r)),
                                size(px(inner_r * 2.), px(inner_r * 2.)),
                            ),
                            Corners::all(px(inner_r)),
                            white(alpha),
                            Edges::all(px((2.0 * scale).max(1.2))),
                            color.opacity(alpha),
                            BorderStyle::Solid,
                        ));
                    }
                }
            },
        )
        .absolute()
        .inset_0()
        .size_full();

        div()
            .absolute()
            .inset_0()
            .size_full()
            .overflow_hidden()
            .child(self.stage_bounds.probe())
            .child(vector_canvas)
            .children(texts.into_iter().map(|note| {
                let color = palette_color(note.color);
                let x = rx + note.u * rw;
                let y = ry + note.v * rh;
                let left = x.clamp(rx + 6., (rx + rw - 110.).max(rx + 6.));
                let top = y.clamp(ry + 6., (ry + rh - 28.).max(ry + 6.));
                div()
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .max_w(px(220.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(color.opacity(0.85))
                    .bg(scrim::hud_bg())
                    .px_2()
                    .py_0p5()
                    .opacity(note.opacity)
                    .child(
                        Label::new(SharedString::from(note.text))
                            .font(FontRole::Meta)
                            .size(11.)
                            .weight(500.)
                            .color(white(0.96)),
                    )
            }))
            .into_any_element()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    Start,
    End,
    Playhead,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportDest {
    Publish,
    Chat,
    Local,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ShareChannelOption {
    server: ServerId,
    channel: ChannelId,
    label: String,
    max_attachment_bytes: i64,
}

/// Overlay host mounted once by `decibell_voice::init`: draws the Clip Trimmer whenever
/// `model.overlays.clip_trimmer_id` is set.
pub struct ClipTrimmerOverlay {
    active_clip_id: Option<u64>,
    clip: Option<SavedClipInfo>,
    /// Main video (+ default audio) player reading the saved MP4 from disk.
    player: Option<Player>,
    /// Optional custom-mixed audio player (temporary WAV) active whenever the user toggles
    /// Stream Audio, Voice Chat, or an individual speaker chip.
    preview_audio: Option<Player>,
    preview_wav_path: Option<PathBuf>,
    preview_mix_dirty: bool,
    preview_mix_all_muted: bool,
    preview_mix_rendering: bool,
    /// Shared generation counter checked by detached WAV renders so superseded/closed
    /// renders always clean up their temporary WAV file immediately.
    latest_preview_gen: Arc<AtomicU64>,
    /// Incremented on close / clip switch so detached `run_export` tasks never mutate a
    /// closed or different clip modal.
    export_gen: u64,

    // Trim & transport state (ms)
    start_ms: u64,
    end_ms: u64,
    playhead_ms: u64,
    playhead_time: Entity<PlayheadTimecode>,
    playhead_needle: Entity<PlayheadNeedle>,
    loop_range: bool,
    volume: f32,
    preview_muted: bool,
    dragging: Option<DragTarget>,
    was_playing_before_drag: bool,
    /// When `seek_all` runs with `preview_audio` active, hold WAV playback paused at this
    /// target position until `self.player` finishes decoding to the seek target so WAV audio
    /// never runs 100–500 ms ahead of video after seeks/loops.
    preview_audio_hold_seek_us: Option<i64>,
    last_preview_resync: Option<std::time::Instant>,
    timeline_bounds: BoundsCell,

    // Audio & annotation mixer state
    include_stream_audio: bool,
    include_voice: bool,
    muted_speakers: HashSet<i64>,
    excluded_frequencies: HashSet<u8>,
    include_annotations: bool,
    hidden_annotators: HashSet<i64>,
    annotation_preview: Entity<ClipAnnotationPreviewLayer>,

    // Export / Share state
    export_dest: ExportDest,
    title_input: Option<Entity<InputState>>,
    title_pending: Option<String>,
    _title_sub: Option<Subscription>,
    export_tracks: ClipExportTracks,
    share_channels: Vec<ShareChannelOption>,
    selected_share_idx: usize,
    busy: bool,
    status_note: Option<SharedString>,
    error_note: Option<SharedString>,

    _player_wake: Option<Task<()>>,
    _playhead_poll: Option<Task<()>>,
    _overlay_sub: Subscription,
}

impl Drop for ClipTrimmerOverlay {
    fn drop(&mut self) {
        self.teardown_players();
    }
}

impl ClipTrimmerOverlay {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let overlay_sub = cx.observe(&model.overlays, |this, _, cx| {
            this.sync_open_state(cx);
            cx.notify();
        });
        let playhead_time = cx.new(|_| PlayheadTimecode {
            playhead_ms: 0,
            duration_ms: 1,
            last_tenth: 0,
        });
        let playhead_needle = cx.new(|_| PlayheadNeedle {
            playhead_ms: 0,
            duration_ms: 1,
        });
        let annotation_preview = cx.new(|_| ClipAnnotationPreviewLayer {
            timeline: AnnotationTimeline::default(),
            video_w: 16,
            video_h: 9,
            playhead_ms: 0,
            enabled: false,
            hidden_uids: HashSet::new(),
            stage_bounds: BoundsCell::default(),
        });
        let mut this = Self {
            active_clip_id: None,
            clip: None,
            player: None,
            preview_audio: None,
            preview_wav_path: None,
            preview_mix_dirty: false,
            preview_mix_all_muted: false,
            preview_mix_rendering: false,
            latest_preview_gen: Arc::new(AtomicU64::new(0)),
            export_gen: 0,
            start_ms: 0,
            end_ms: 0,
            playhead_ms: 0,
            playhead_time,
            playhead_needle,
            loop_range: true,
            volume: 1.0,
            preview_muted: false,
            dragging: None,
            was_playing_before_drag: false,
            preview_audio_hold_seek_us: None,
            last_preview_resync: None,
            timeline_bounds: BoundsCell::default(),
            include_stream_audio: true,
            include_voice: true,
            muted_speakers: HashSet::new(),
            excluded_frequencies: HashSet::new(),
            include_annotations: false,
            hidden_annotators: HashSet::new(),
            annotation_preview,
            export_dest: ExportDest::Publish,
            title_input: None,
            title_pending: None,
            _title_sub: None,
            export_tracks: ClipExportTracks::Single,
            share_channels: Vec::new(),
            selected_share_idx: 0,
            busy: false,
            status_note: None,
            error_note: None,
            _player_wake: None,
            _playhead_poll: None,
            _overlay_sub: overlay_sub,
        };
        this.sync_open_state(cx);
        this
    }

    fn sync_open_state(&mut self, cx: &mut Context<Self>) {
        let model = Model::global(cx).clone();
        let requested = {
            let ov = model.overlays.read(cx);
            if ov.is_open(modal::CLIP_TRIMMER) {
                ov.clip_trimmer_id
            } else {
                None
            }
        };

        if requested == self.active_clip_id {
            return;
        }

        self.teardown_players();
        self.active_clip_id = requested;
        self.clip = None;
        self.busy = false;
        self.status_note = None;
        self.error_note = None;
        self.dragging = None;
        self.was_playing_before_drag = false;
        self.preview_audio_hold_seek_us = None;
        self.last_preview_resync = None;

        let Some(clip_id) = requested else {
            return;
        };

        let Some(info) = clip_actions::recent_clip(clip_id) else {
            self.error_note = Some("This clip is no longer in the recent session cache.".into());
            return;
        };

        self.start_ms = 0;
        self.end_ms = info.duration_ms;
        self.playhead_ms = 0;
        self.sync_playhead_views(0, info.duration_ms, cx);
        self.include_stream_audio = info.has_stream_audio;
        self.include_voice = info.include_voice_default;
        self.muted_speakers.clear();
        self.excluded_frequencies.clear();
        let raw_annotations = clip_actions::recent_clip_annotations(clip_id);
        let ann_timeline = AnnotationTimeline::from_events(&raw_annotations);
        self.include_annotations = !info.annotators.is_empty() && !ann_timeline.is_empty();
        self.hidden_annotators.clear();
        self.annotation_preview.update(cx, |layer, cx| {
            layer.set_clip(ann_timeline, info.width, info.height, self.include_annotations, cx);
            layer.set_playhead(0, cx);
        });
        self.preview_mix_dirty = false;
        self.preview_mix_all_muted = false;
        self.preview_mix_rendering = false;
        let default_title = model
            .overlays
            .read(cx)
            .clip_trimmer_ctx
            .as_ref()
            .and_then(|c| c.initial_title.as_ref())
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("{}'s stream", info.source_label));
        if let Some(input) = self.title_input.clone() {
            input.update(cx, |s, cx| s.set_value(&default_title, cx));
            self.title_pending = None;
        } else {
            self.title_pending = Some(default_title);
        }
        self.export_tracks = model.settings.read(cx).get().clips.export_tracks;
        self.refresh_share_channels(cx);
        self.export_dest = if self.publish_target(cx).is_some() {
            ExportDest::Publish
        } else if !self.share_channels.is_empty() {
            ExportDest::Chat
        } else {
            ExportDest::Local
        };
        let needs_dual_preview = info.export_tracks == ClipExportTracks::Dual
            && info.has_stream_audio
            && info.include_voice_default
            && info.speakers.iter().any(|s| !s.opted_out);
        self.open_video_player(&info, cx);
        self.clip = Some(info);
        if needs_dual_preview {
            self.rebuild_custom_audio_preview(cx);
        }
    }

    fn sync_playhead_views(&self, playhead_ms: u64, duration_ms: u64, cx: &mut App) {
        self.playhead_time
            .update(cx, |v, cx| v.set(playhead_ms, duration_ms, cx));
        self.playhead_needle
            .update(cx, |v, cx| v.set(playhead_ms, duration_ms, cx));
        self.annotation_preview
            .update(cx, |v, cx| v.set_playhead(playhead_ms, cx));
    }

    fn sync_annotation_preview_visibility(&self, cx: &mut App) {
        let on = self.include_annotations;
        let hidden = self.hidden_annotators.clone();
        self.annotation_preview
            .update(cx, |v, cx| v.set_visibility(on, hidden, cx));
    }

    fn remove_file_with_retry_bg(path: PathBuf, cx: &App) {
        let bg = cx.background_executor().clone();
        cx.background_executor()
            .spawn(async move {
                // Cover Player/Control::close's 2 s worst-case handle-release settle window.
                for attempt in 0..25u32 {
                    match std::fs::remove_file(&path) {
                        Ok(()) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                        Err(_) if attempt < 24 => {
                            bg.timer(Duration::from_millis(100)).await;
                        }
                        Err(_) => break,
                    }
                }
            })
            .detach();
    }

    fn teardown_players(&mut self) {
        self.export_gen = self.export_gen.wrapping_add(1);
        self.latest_preview_gen.fetch_add(1, Ordering::AcqRel);
        self._player_wake = None;
        self._playhead_poll = None;
        self.player = None;
        self.preview_audio = None;
        self.preview_mix_all_muted = false;
        self.preview_mix_rendering = false;
        self.was_playing_before_drag = false;
        self.preview_audio_hold_seek_us = None;
        self.last_preview_resync = None;
        if let Some(wav) = self.preview_wav_path.take() {
            if std::fs::remove_file(&wav).is_err() {
                let _ = std::thread::Builder::new()
                    .name("clip-wav-rm".into())
                    .spawn(move || {
                        for _ in 0..25 {
                            std::thread::sleep(Duration::from_millis(100));
                            if std::fs::remove_file(&wav).is_ok() {
                                break;
                            }
                        }
                    });
            }
        }
    }

    fn output_device_name(cx: &App) -> Option<String> {
        let s = Model::global(cx).settings.read(cx).get();
        if s.separate_stream_output {
            s.stream_output_device.clone()
        } else {
            s.output_device.clone()
        }
    }

    fn open_video_player(&mut self, info: &SavedClipInfo, cx: &mut Context<Self>) {
        let Ok(file) = std::fs::File::open(&info.path) else {
            self.error_note = Some("Saved clip file could not be opened for preview.".into());
            return;
        };
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<()>();
        let output = decibell_media::device_output(Self::output_device_name(cx));
        let player = Player::open(Open {
            source: Box::new(file),
            video: Some(VideoHub::global(cx)),
            key: format!("clip-trimmer:{}", info.clip_id),
            output,
            start_at: 0,
            play: true,
            volume: self.volume,
            muted: self.preview_muted,
            on_change: Box::new(move || {
                let _ = tx.unbounded_send(());
            }),
        });
        self.player = Some(player);

        self._player_wake = Some(cx.spawn(async move |this, cx| {
            while rx.next().await.is_some() {
                let _ = this.update(cx, |this, cx| {
                    // Surface async decoder/demux failures instead of showing a blank stage.
                    let phase = this.player.as_ref().map(|p| p.status().phase);
                    if let Some(Phase::Failed(err)) = phase {
                        this.error_note = Some(SharedString::from(format!(
                            "Preview playback failed: {err}"
                        )));
                        if let Some(a) = this.preview_audio.as_ref() {
                            a.pause();
                        }
                    } else if matches!(phase, Some(Phase::Ended)) {
                        // When the underlying media player reaches natural EOF (e.g. end_ms == duration_ms
                        // and Loop: On), restart cleanly from start_ms.
                        if this.loop_range && this.end_ms > this.start_ms && this.dragging.is_none() {
                            this.seek_all(this.start_ms, cx);
                            if let Some(p) = this.player.as_ref() {
                                p.play();
                            }
                            // `preview_audio` stays held at `start_ms` until video starts advancing.
                        } else if !this.loop_range {
                            if let Some(a) = this.preview_audio.as_ref() {
                                a.pause();
                            }
                        }
                    }
                    this.sync_playhead_poll(cx);
                    cx.notify();
                });
            }
        }));
        self.sync_playhead_poll(cx);
    }

    fn sync_playhead_poll(&mut self, cx: &mut Context<Self>) {
        let playing = self.player.as_ref().is_some_and(Player::is_playing);
        if playing && self._playhead_poll.is_none() {
            self._playhead_poll = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(33)).await;
                    let keep = this
                        .update(cx, |this, cx| {
                            let Some((pos_us, playing, ended)) = this.player.as_ref().map(|p| {
                                (
                                    p.position().max(0),
                                    p.is_playing(),
                                    matches!(p.status().phase, Phase::Ended),
                                )
                            }) else {
                                return false;
                            };
                            let pos_ms = (pos_us as u64) / 1000;
                            let dur_ms = this.clip.as_ref().map_or(1, |c| c.duration_ms);
                            if this.dragging.is_none() {
                                this.playhead_ms = pos_ms;
                                this.sync_playhead_views(pos_ms, dur_ms, cx);
                                // Keep `preview_audio` locked to `self.player`'s video clock across
                                // keyframe-decode seek stalls and initial WAV device open latency.
                                if playing && !ended {
                                    if let Some(a) = this.preview_audio.as_ref() {
                                        if let Some(hold_us) = this.preview_audio_hold_seek_us {
                                            if pos_us != hold_us {
                                                this.preview_audio_hold_seek_us = None;
                                                a.seek(pos_us);
                                                a.play();
                                                this.last_preview_resync = Some(std::time::Instant::now());
                                            }
                                        } else if !a.is_playing()
                                            && !matches!(a.status().phase, Phase::Ended)
                                        {
                                            a.seek(pos_us);
                                            a.play();
                                            this.last_preview_resync = Some(std::time::Instant::now());
                                        } else {
                                            let a_pos_us = a.position().max(0);
                                            let drift = (a_pos_us - pos_us).abs();
                                            let can_resync = this.last_preview_resync.is_none_or(|t| {
                                                t.elapsed() >= Duration::from_millis(500)
                                            });
                                            if drift > 80_000 && can_resync {
                                                a.seek(pos_us);
                                                this.last_preview_resync = Some(std::time::Instant::now());
                                            }
                                        }
                                    }
                                }
                            }
                            let mut state_changed = false;
                            if (playing && pos_ms >= this.end_ms || ended)
                                && this.end_ms > this.start_ms
                                && this.dragging.is_none()
                            {
                                if this.loop_range {
                                    this.seek_all(this.start_ms, cx);
                                    if let Some(p) = this.player.as_ref() {
                                        p.play();
                                    }
                                    // `preview_audio` stays held at `start_ms` until video starts
                                    // advancing past keyframe decode so WAV never leads video.
                                } else {
                                    if let Some(p) = this.player.as_ref() {
                                        p.pause();
                                    }
                                    if let Some(a) = this.preview_audio.as_ref() {
                                        a.pause();
                                    }
                                    state_changed = true;
                                }
                            }
                            if state_changed {
                                cx.notify();
                            }
                            this.player.as_ref().is_some_and(Player::is_playing)
                        })
                        .unwrap_or(false);
                    if !keep {
                        let _ = this.update(cx, |this, _| {
                            this._playhead_poll = None;
                        });
                        break;
                    }
                }
            }));
        } else if !playing {
            self._playhead_poll = None;
        }
    }

    fn seek_all(&mut self, ms: u64, cx: &mut App) {
        let dur = self.clip.as_ref().map_or(0, |c| c.duration_ms);
        let clamped = ms.min(dur);
        self.playhead_ms = clamped;
        self.sync_playhead_views(clamped, dur, cx);
        let us = (clamped as i64).saturating_mul(1000);
        if let Some(p) = self.player.as_ref() {
            p.seek(us);
        }
        if let Some(a) = self.preview_audio.as_ref() {
            // Pause WAV at the seek target until `self.player` finishes decoding forward from
            // the preceding keyframe; `_playhead_poll` un-pauses it as soon as video advances.
            a.pause();
            a.seek(us);
            self.preview_audio_hold_seek_us = Some(us);
            self.last_preview_resync = None;
        }
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        let Some(player) = self.player.as_ref() else { return };
        if player.is_playing() {
            player.pause();
            if let Some(a) = self.preview_audio.as_ref() {
                a.pause();
            }
        } else {
            let ended = matches!(player.status().phase, Phase::Ended);
            let did_seek = ended || self.playhead_ms >= self.end_ms || self.playhead_ms < self.start_ms;
            if did_seek {
                self.seek_all(self.start_ms, cx);
            }
            if let Some(p) = self.player.as_ref() {
                p.play();
            }
            if !did_seek && self.preview_audio_hold_seek_us.is_none() {
                if let Some(a) = self.preview_audio.as_ref() {
                    let pos_us = self
                        .player
                        .as_ref()
                        .map(|p| p.position().max(0))
                        .unwrap_or((self.playhead_ms as i64) * 1000);
                    a.seek(pos_us);
                    a.play();
                    self.last_preview_resync = None;
                }
            }
        }
        self.sync_playhead_poll(cx);
        cx.notify();
    }

    fn toggle_preview_mute(&mut self, cx: &mut Context<Self>) {
        self.preview_muted = !self.preview_muted;
        self.apply_audio_routing();
        cx.notify();
    }

    fn apply_audio_routing(&self) {
        let using_custom = self.preview_audio.is_some();
        if let Some(p) = self.player.as_ref() {
            // Mute the video file's original audio whenever a custom preview WAV is active
            // or all audio sources are muted in the mixer.
            p.set_volume(
                self.volume,
                self.preview_muted || using_custom || self.preview_mix_all_muted,
            );
        }
        if let Some(a) = self.preview_audio.as_ref() {
            a.set_volume(self.volume, self.preview_muted);
        }
    }

    /// Rebuild the lightweight temporary preview WAV whenever the user toggles Stream Audio,
    /// Voice Chat, or an individual speaker chip so they hear the exact mix immediately.
    fn rebuild_custom_audio_preview(&mut self, cx: &mut Context<Self>) {
        self.rebuild_custom_audio_preview_inner(true, cx);
    }

    fn rebuild_custom_audio_preview_inner(&mut self, clear_error: bool, cx: &mut Context<Self>) {
        let Some(clip) = self.clip.as_ref() else { return };
        let clip_id = clip.clip_id;
        let include_stream = self.include_stream_audio && clip.has_stream_audio;
        let has_unmuted_voice = self.include_voice
            && clip.speakers.iter().any(|s| {
                !s.opted_out
                    && !self.muted_speakers.contains(&s.uid)
                    && (s.frequencies.is_empty()
                        || s.frequencies.iter().any(|f| !self.excluded_frequencies.contains(f)))
            });

        // Fast path 1: all audio sources muted — silence player directly, no WAV needed.
        if !include_stream && !has_unmuted_voice {
            self.latest_preview_gen.fetch_add(1, Ordering::AcqRel);
            self.preview_audio = None;
            if let Some(old) = self.preview_wav_path.take() {
                Self::remove_file_with_retry_bg(old, cx);
            }
            self.preview_mix_dirty = true;
            self.preview_mix_all_muted = true;
            self.preview_mix_rendering = false;
            self.apply_audio_routing();
            cx.notify();
            return;
        }

        // Fast path 2: mixer matches the MP4's native Track 1 mix — skip redundant WAV render!
        // Covers toggling Voice Chat when zero opted-in speakers exist, and Dual-track clips
        // where only one audio source is present (Track 1 already carries that sole track).
        let clip_has_voice =
            clip.include_voice_default && clip.speakers.iter().any(|s| !s.opted_out);
        let dual_needs_custom_preview =
            clip.export_tracks == ClipExportTracks::Dual && clip.has_stream_audio && clip_has_voice;
        let matches_native = !dual_needs_custom_preview
            && include_stream == clip.has_stream_audio
            && has_unmuted_voice == clip_has_voice
            && (!has_unmuted_voice || (self.muted_speakers.is_empty() && self.excluded_frequencies.is_empty()));
        if matches_native {
            self.latest_preview_gen.fetch_add(1, Ordering::AcqRel);
            self.preview_audio = None;
            if let Some(old) = self.preview_wav_path.take() {
                Self::remove_file_with_retry_bg(old, cx);
            }
            self.preview_mix_dirty = false;
            self.preview_mix_all_muted = false;
            self.preview_mix_rendering = false;
            self.apply_audio_routing();
            cx.notify();
            return;
        }

        let include_voice = self.include_voice;
        let muted: Vec<i64> = self.muted_speakers.iter().copied().collect();
        let excluded_freqs: Vec<u8> = self.excluded_frequencies.iter().copied().collect();
        self.preview_mix_dirty = true;
        self.preview_mix_all_muted = false;
        self.preview_mix_rendering = true;
        let mix_gen = self.latest_preview_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let latest_gen = Arc::clone(&self.latest_preview_gen);

        // Detach so superseded or closed-modal renders ALWAYS clean up their generated WAV
        // instead of leaking temp files when a Task handle is dropped mid-flight.
        cx.spawn(async move |this, cx| {
            let res = clip_actions::render_preview_audio_wav(
                clip_id,
                include_stream,
                include_voice,
                muted,
                excluded_freqs,
            )
            .await;
            if latest_gen.load(Ordering::Acquire) != mix_gen {
                if let Ok(stale) = res {
                    let _ = std::fs::remove_file(stale);
                }
                return;
            }
            let orphan_wav = res.as_ref().ok().cloned();
            let updated = this.update(cx, |this, cx| {
                if this.latest_preview_gen.load(Ordering::Acquire) != mix_gen
                    || this.active_clip_id != Some(clip_id)
                {
                    if let Ok(stale) = res {
                        Self::remove_file_with_retry_bg(stale, cx);
                    }
                    return;
                }
                this.preview_mix_rendering = false;
                match res {
                    Ok(wav_path) => {
                        // Drop the previous audio player before deleting its WAV so Windows releases
                        // the open file handle first.
                        this.preview_audio = None;
                        if let Some(old) = this.preview_wav_path.replace(wav_path.clone()) {
                            Self::remove_file_with_retry_bg(old, cx);
                        }
                        match std::fs::File::open(&wav_path) {
                            Ok(file) => {
                                let pos_us = this
                                    .player
                                    .as_ref()
                                    .map(|p| p.position().max(0))
                                    .unwrap_or((this.playhead_ms as i64) * 1000);
                                let is_playing = this.player.as_ref().is_some_and(Player::is_playing);
                                let output = decibell_media::device_output(Self::output_device_name(cx));
                                let audio_player = Player::open(Open {
                                    source: Box::new(file),
                                    video: None,
                                    key: format!("clip-trimmer-audio:{clip_id}:{mix_gen}"),
                                    output,
                                    start_at: pos_us,
                                    play: is_playing,
                                    volume: this.volume,
                                    muted: this.preview_muted,
                                    on_change: Box::new(|| {}),
                                });
                                this.preview_audio = Some(audio_player);
                                this.preview_audio_hold_seek_us = None;
                                this.last_preview_resync = None;
                                if clear_error {
                                    this.error_note = None;
                                }
                                this.apply_audio_routing();
                            }
                            Err(e) => {
                                this.preview_mix_dirty = false;
                                this.error_note = Some(SharedString::from(format!(
                                    "Could not open preview audio mix: {e}"
                                )));
                                this.apply_audio_routing();
                            }
                        }
                    }
                    Err(e) => {
                        this.preview_audio = None;
                        this.preview_mix_dirty = false;
                        this.error_note = Some(SharedString::from(format!(
                            "Audio preview remix failed: {e}"
                        )));
                        this.apply_audio_routing();
                    }
                }
                cx.notify();
            });
            if updated.is_err() {
                if let Some(stale) = orphan_wav {
                    let _ = std::fs::remove_file(stale);
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn refresh_share_channels(&mut self, cx: &App) {
        let model = Model::global(cx);
        let active_target = {
            let nav = model.nav.read(cx);
            nav.active_server.zip(nav.active_channel.clone())
        };

        let mut list = Vec::new();
        let servers = model.servers.read(cx).servers().to_vec();
        for srv in servers {
            let Some(comm) = model.community(srv.id, cx) else { continue };
            let max_bytes = comm.meta.read(cx).max_attachment_bytes;
            let channels = comm.channels.read(cx).list().to_vec();
            for ch in channels {
                if ch.kind != ChannelKind::Text {
                    continue;
                }
                let can_send = model.channel_permission(srv.id, &ch.id, perm::SEND_MESSAGES, cx);
                let can_attach = model.channel_permission(srv.id, &ch.id, perm::ATTACH_FILES, cx);
                if can_send && can_attach {
                    list.push(ShareChannelOption {
                        server: srv.id,
                        channel: ch.id.clone(),
                        label: format!("{} / #{}", srv.name, ch.name),
                        max_attachment_bytes: max_bytes,
                    });
                }
            }
        }

        let selected = active_target
            .and_then(|(s, c)| list.iter().position(|opt| opt.server == s && opt.channel == c))
            .unwrap_or(0);
        self.share_channels = list;
        self.selected_share_idx = selected;
    }

    fn estimated_output_bytes(&self) -> u64 {
        let Some(clip) = self.clip.as_ref() else { return 0 };
        if clip.duration_ms == 0 {
            return clip.file_size_bytes;
        }
        let min_span = MIN_SELECTION_MS.min(clip.duration_ms);
        let span = self.end_ms.saturating_sub(self.start_ms).max(min_span);
        let ratio = (span as f64 / clip.duration_ms as f64).clamp(0.02, 1.0);
        (clip.file_size_bytes as f64 * ratio).round() as u64
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.teardown_players();
        self.active_clip_id = None;
        self.clip = None;
        clip_actions::close_clip_trimmer(cx);
    }

    fn pointer_to_ms(&self, x: f32) -> u64 {
        let Some(clip) = self.clip.as_ref() else { return 0 };
        let bounds = self.timeline_bounds.get();
        let left = f32::from(bounds.origin.x);
        let width = f32::from(bounds.size.width).max(1.0);
        let frac = ((x - left) / width).clamp(0.0, 1.0);
        (frac as f64 * clip.duration_ms as f64).round() as u64
    }

    fn handle_timeline_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let Some(clip) = self.clip.as_ref() else { return };
        let dur = clip.duration_ms.max(1);
        let bounds = self.timeline_bounds.get();
        let width = f32::from(bounds.size.width).max(1.0);
        let rel_x = f32::from(event.position.x - bounds.origin.x);

        let start_x = (self.start_ms as f32 / dur as f32) * width;
        let end_x = (self.end_ms as f32 / dur as f32) * width;
        let start_center = start_x + HANDLE_W * 0.5;
        let end_center = end_x - HANDLE_W * 0.5;
        let d_start = (rel_x - start_center).abs();
        let d_end = (rel_x - end_center).abs();
        let hit_radius = HANDLE_W * 0.5 + 8.;

        let target = if d_start <= hit_radius && (d_end > hit_radius || d_start <= d_end) {
            DragTarget::Start
        } else if d_end <= hit_radius {
            DragTarget::End
        } else {
            DragTarget::Playhead
        };

        let was_playing = self.player.as_ref().is_some_and(Player::is_playing);
        self.was_playing_before_drag = was_playing;
        if was_playing {
            if let Some(p) = self.player.as_ref() {
                p.pause();
            }
            if let Some(a) = self.preview_audio.as_ref() {
                a.pause();
            }
            self.sync_playhead_poll(cx);
        }
        self.dragging = Some(target);
        self.apply_drag_x(f32::from(event.position.x), cx);
        cx.notify();
    }

    fn finish_drag(&mut self, cx: &mut Context<Self>) {
        if self.dragging.take().is_none() {
            return;
        }
        if std::mem::take(&mut self.was_playing_before_drag) {
            if self.playhead_ms >= self.end_ms || self.playhead_ms < self.start_ms {
                self.seek_all(self.start_ms, cx);
            }
            if let Some(p) = self.player.as_ref() {
                p.play();
            }
            if self.preview_audio_hold_seek_us.is_none() {
                if let Some(a) = self.preview_audio.as_ref() {
                    let pos_us = self
                        .player
                        .as_ref()
                        .map(|p| p.position().max(0))
                        .unwrap_or((self.playhead_ms as i64) * 1000);
                    a.seek(pos_us);
                    a.play();
                    self.last_preview_resync = None;
                }
            }
            self.sync_playhead_poll(cx);
        }
        cx.notify();
    }

    fn apply_drag_x(&mut self, x: f32, cx: &mut App) {
        let Some(target) = self.dragging else { return };
        let Some(clip) = self.clip.as_ref() else { return };
        let dur = clip.duration_ms;
        let min_span = MIN_SELECTION_MS.min(dur);
        let ms = self.pointer_to_ms(x);
        match target {
            DragTarget::Start => {
                let max_start = self.end_ms.saturating_sub(min_span);
                self.start_ms = ms.min(max_start);
                self.seek_all(self.start_ms, cx);
            }
            DragTarget::End => {
                let min_end = (self.start_ms + min_span).min(dur);
                self.end_ms = ms.clamp(min_end, dur);
                if self.playhead_ms > self.end_ms {
                    self.seek_all(self.end_ms.saturating_sub(100), cx);
                }
            }
            DragTarget::Playhead => {
                let clamped = ms.clamp(self.start_ms, self.end_ms);
                self.seek_all(clamped, cx);
            }
        }
    }

    fn run_export(&mut self, overwrite: bool, for_share: bool, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(clip) = self.clip.clone() else { return };
        let share_target = if for_share {
            let Some(opt) = self.share_channels.get(self.selected_share_idx).cloned() else {
                self.error_note = Some("Join a server with an attachable text channel to share clips.".into());
                cx.notify();
                return;
            };
            Some(opt)
        } else {
            None
        };

        // Release our open read handle on the MP4 (and stop preview audio) before overwriting
        // in place so Windows releases the file lock and audio doesn't keep playing orphaned.
        if overwrite {
            self.player = None;
            self.preview_audio = None;
            self.preview_mix_rendering = false;
            self.preview_audio_hold_seek_us = None;
            self.last_preview_resync = None;
            self.latest_preview_gen.fetch_add(1, Ordering::AcqRel);
            if let Some(old_wav) = self.preview_wav_path.take() {
                Self::remove_file_with_retry_bg(old_wav, cx);
            }
            self._player_wake = None;
            self._playhead_poll = None;
        }

        let req_start_ms = self.start_ms;
        let expected_clip_id = clip.clip_id;
        let export_gen = self.export_gen;
        let req = ExportEditedClipRequest {
            clip_id: clip.clip_id,
            start_ms: self.start_ms,
            end_ms: self.end_ms,
            include_stream_audio: self.include_stream_audio,
            include_voice: self.include_voice,
            muted_speaker_uids: self.muted_speakers.iter().copied().collect(),
            excluded_frequencies: self.excluded_frequencies.iter().copied().collect(),
            include_annotations: self.include_annotations,
            hidden_annotator_uids: self.hidden_annotators.iter().copied().collect(),
            export_tracks: if for_share {
                ClipExportTracks::Single
            } else {
                self.export_tracks
            },
            dest_path: None,
            overwrite,
            for_share,
        };

        let will_burn_annotations = self.include_annotations
            && clip.annotators.iter().any(|a| !self.hidden_annotators.contains(&a.uid));
        self.busy = true;
        self.error_note = None;
        self.status_note = Some(if will_burn_annotations {
            "Rendering annotations onto video…".into()
        } else if for_share {
            "Preparing single-track clip for chat…".into()
        } else {
            "Exporting clip…".into()
        });
        cx.notify();

        let toasts = Model::global(cx).toasts.clone();
        cx.spawn(async move |this, cx| {
            let result = clip_actions::export_edited_clip(req).await;
            let orphan_share_path = for_share
                .then(|| result.as_ref().ok().map(|e| PathBuf::from(&e.path)))
                .flatten();
            let updated = this.update(cx, |this, cx| {
                // Modal was closed or switched to another clip while exporting: never mutate
                // the new/closed modal, and clean up any unwanted share temp file.
                if this.active_clip_id != Some(expected_clip_id) || this.export_gen != export_gen {
                    if for_share {
                        if let Ok(exported) = result {
                            Self::remove_file_with_retry_bg(PathBuf::from(exported.path), cx);
                        }
                    }
                    return;
                }
                this.busy = false;
                match result {
                    Ok(exported) => {
                        if let Some(target) = share_target {
                            if target.max_attachment_bytes > 0
                                && exported.file_size_bytes > target.max_attachment_bytes as u64
                            {
                                Self::remove_file_with_retry_bg(PathBuf::from(&exported.path), cx);
                                this.error_note = Some(SharedString::from(format!(
                                    "Exported clip ({}) exceeds this server's {} limit — trim it slightly shorter.",
                                    clip_actions::format_clip_size(exported.file_size_bytes),
                                    clip_actions::format_clip_size(target.max_attachment_bytes as u64),
                                )));
                                this.status_note = None;
                                cx.notify();
                                return;
                            }
                            let path = PathBuf::from(&exported.path);
                            actions::chat::open_channel(target.server, target.channel.clone(), cx);
                            actions::chat::attach_file(
                                target.server,
                                target.channel.clone(),
                                UploadSource::Path(path),
                                cx,
                            );
                            toasts.update(cx, |t, cx| {
                                t.success(
                                    "Clip attached to chat",
                                    Some(SharedString::from(format!(
                                        "{} ready to send in {}",
                                        exported.filename, target.label
                                    ))),
                                    cx,
                                );
                            });
                            this.close(cx);
                        } else {
                            let snap_note = if exported.actual_start_ms.saturating_add(250) < req_start_ms {
                                format!(
                                    " · start snapped to keyframe at {}",
                                    clip_actions::format_clip_duration(exported.actual_start_ms)
                                )
                            } else {
                                String::new()
                            };
                            this.status_note = Some(SharedString::from(format!(
                                "Saved {} ({}, {}){}",
                                exported.filename,
                                clip_actions::format_clip_duration(exported.duration_ms),
                                clip_actions::format_clip_size(exported.file_size_bytes),
                                snap_note,
                            )));
                            if overwrite {
                                // Clear any stale custom audio preview and refresh modal state from
                                // the newly overwritten clip metadata.
                                this.latest_preview_gen.fetch_add(1, Ordering::AcqRel);
                                this.preview_audio = None;
                                this.preview_mix_dirty = false;
                                this.preview_mix_all_muted = false;
                                this.preview_mix_rendering = false;
                                if let Some(old_wav) = this.preview_wav_path.take() {
                                    Self::remove_file_with_retry_bg(old_wav, cx);
                                }
                                if let Some(updated) = exported.updated_clip {
                                    this.start_ms = 0;
                                    this.end_ms = updated.duration_ms;
                                    this.playhead_ms = 0;
                                    this.sync_playhead_views(0, updated.duration_ms, cx);
                                    this.include_stream_audio = updated.has_stream_audio;
                                    this.include_voice = updated.include_voice_default;
                                    this.muted_speakers.clear();
                                    let raw_ann = clip_actions::recent_clip_annotations(updated.clip_id);
                                    let tl = AnnotationTimeline::from_events(&raw_ann);
                                    this.include_annotations = !updated.annotators.is_empty() && !tl.is_empty();
                                    this.hidden_annotators.clear();
                                    this.annotation_preview.update(cx, |layer, cx| {
                                        layer.set_clip(tl, updated.width, updated.height, this.include_annotations, cx);
                                        layer.set_playhead(0, cx);
                                    });
                                    let needs_dual = updated.export_tracks == ClipExportTracks::Dual
                                        && updated.has_stream_audio
                                        && updated.include_voice_default
                                        && updated.speakers.iter().any(|s| !s.opted_out);
                                    this.open_video_player(&updated, cx);
                                    this.clip = Some(updated);
                                    this.apply_audio_routing();
                                    if needs_dual {
                                        this.rebuild_custom_audio_preview(cx);
                                    }
                                } else if let Some(ref info) = this.clip.clone() {
                                    this.open_video_player(info, cx);
                                    this.apply_audio_routing();
                                }
                            }
                            toasts.update(cx, |t, cx| {
                                t.success(
                                    "Clip exported",
                                    Some(SharedString::from(exported.filename)),
                                    cx,
                                );
                            });
                            cx.notify();
                        }
                    }
                    Err(e) => {
                        this.status_note = None;
                        this.error_note = Some(SharedString::from(e.to_string()));
                        if overwrite {
                            if let Some(ref info) = this.clip.clone() {
                                this.open_video_player(info, cx);
                                this.apply_audio_routing();
                                if this.preview_mix_dirty && !this.preview_mix_all_muted {
                                    this.rebuild_custom_audio_preview_inner(false, cx);
                                }
                            }
                        }
                        cx.notify();
                    }
                }
            });
            if updated.is_err() {
                if let Some(orphan) = orphan_share_path {
                    let _ = std::fs::remove_file(orphan);
                }
            }
        })
        .detach();
    }

    fn publish_target(&self, cx: &App) -> Option<(ServerId, String)> {
        let model = Model::global(cx);
        let ctx = model.overlays.read(cx).clip_trimmer_ctx.clone();
        let server = ctx
            .as_ref()
            .and_then(|c| c.server)
            .or_else(|| model.live.voice.session.read(cx).connected().map(|(s, _)| s))
            .or_else(|| model.nav.read(cx).active_server)?;
        let channel = ctx
            .and_then(|c| c.channel_id)
            .or_else(|| model.live.voice.session.read(cx).connected().map(|(_, ch)| ch))
            .map(|c| c.to_string())
            .unwrap_or_default();
        let comm = model.community(server, cx)?;
        let uid = model.auth.read(cx).uid;
        let is_owner = uid > 0 && comm.meta.read(cx).owner == uid;
        let allowed = if !channel.is_empty() {
            comm.channels.read(cx).permits(&channel, perm::CREATE_CLIP, is_owner)
        } else {
            model.has_permission(server, perm::CREATE_CLIP, cx)
        };
        if allowed {
            Some((server, channel))
        } else {
            None
        }
    }

    fn run_publish_to_gallery(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(clip) = self.clip.clone() else { return };
        let Some((server, channel_id)) = self.publish_target(cx) else {
            self.error_note = Some("You don't have permission to publish to Server Clips here.".into());
            cx.notify();
            return;
        };
        let title = self
            .title_input
            .as_ref()
            .map(|e| e.read(cx).value().trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                Model::global(cx)
                    .overlays
                    .read(cx)
                    .clip_trimmer_ctx
                    .as_ref()
                    .and_then(|c| c.initial_title.as_ref())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| format!("{}'s stream", clip.source_label));

        let expected_clip_id = clip.clip_id;
        let export_gen = self.export_gen;
        let req = ExportEditedClipRequest {
            clip_id: clip.clip_id,
            start_ms: self.start_ms,
            end_ms: self.end_ms,
            include_stream_audio: self.include_stream_audio,
            include_voice: self.include_voice,
            muted_speaker_uids: self.muted_speakers.iter().copied().collect(),
            excluded_frequencies: self.excluded_frequencies.iter().copied().collect(),
            include_annotations: self.include_annotations,
            hidden_annotator_uids: self.hidden_annotators.iter().copied().collect(),
            export_tracks: ClipExportTracks::Single,
            dest_path: None,
            overwrite: false,
            for_share: true,
        };

        let will_burn_annotations = self.include_annotations
            && clip.annotators.iter().any(|a| !self.hidden_annotators.contains(&a.uid));
        self.busy = true;
        self.error_note = None;
        self.status_note = Some(if will_burn_annotations {
            "Rendering annotations onto video for Server Clips…".into()
        } else {
            "Preparing single-track MP4 for Server Clips…".into()
        });
        cx.notify();

        let streamer_uid = if clip.streamer_uid > 0 {
            clip.streamer_uid
        } else {
            Model::global(cx).auth.read(cx).uid
        };
        let source_app = Model::global(cx)
            .overlays
            .read(cx)
            .clip_trimmer_ctx
            .as_ref()
            .and_then(|c| c.source_app.as_ref())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let width = clip.width;
        let height = clip.height;

        cx.spawn(async move |this, cx| {
            let exported = match clip_actions::export_edited_clip(req).await {
                Ok(e) => e,
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        if this.active_clip_id == Some(expected_clip_id) && this.export_gen == export_gen {
                            this.busy = false;
                            this.status_note = None;
                            this.error_note = Some(SharedString::from(e.to_string()));
                            cx.notify();
                        }
                    });
                    return;
                }
            };
            let mp4_path = PathBuf::from(&exported.path);
            let dur_ms = exported.duration_ms.min(i32::MAX as u64) as i32;
            let _ = this.update(cx, |this, cx| {
                if this.active_clip_id != Some(expected_clip_id) || this.export_gen != export_gen {
                    Self::remove_file_with_retry_bg(mp4_path, cx);
                    return;
                }
                this.status_note = Some("Uploading clip to Server Clips gallery…".into());
                cx.notify();

                let weak = cx.entity().downgrade();
                let cleanup_path = mp4_path.clone();
                clip_actions::publish_clip_to_server_gallery(
                    server,
                    channel_id,
                    streamer_uid,
                    title,
                    source_app,
                    mp4_path,
                    dur_ms,
                    width,
                    height,
                    1,
                    None,
                    move |res, cx| {
                        Self::remove_file_with_retry_bg(cleanup_path, cx);
                        let _ = weak.update(cx, |this, cx| {
                            if this.active_clip_id != Some(expected_clip_id) || this.export_gen != export_gen {
                                return;
                            }
                            this.busy = false;
                            match res {
                                Ok(_) => {
                                    let toasts = Model::global(cx).toasts.clone();
                                    let action = decibell_model::stores::toasts::ToastAction {
                                        label: SharedString::from("Open Clips"),
                                        run: std::rc::Rc::new(move |cx| {
                                            clip_actions::open_server_clips_view(server, cx);
                                        }),
                                    };
                                    toasts.update(cx, |t, cx| {
                                        t.push(
                                            decibell_model::stores::toasts::Severity::Success,
                                            "Published to Server Clips",
                                            Some(SharedString::from("Everyone with gallery access can now watch it.")),
                                            Some(Duration::from_secs(8)),
                                            Some(action),
                                            cx,
                                        );
                                    });
                                    this.close(cx);
                                }
                                Err(err) => {
                                    this.status_note = None;
                                    this.error_note = Some(SharedString::from(err));
                                    cx.notify();
                                }
                            }
                        });
                    },
                    cx,
                );
            });
        })
        .detach();
    }

    fn open_clip_folder(&self) {
        let Some(clip) = self.clip.as_ref() else { return };
        let p = PathBuf::from(&clip.path);
        let dir = p.parent().unwrap_or_else(|| std::path::Path::new("."));
        #[cfg(target_os = "windows")]
        {
            let _ = std::process::Command::new("explorer")
                .arg(format!("/select,{}", p.display()))
                .spawn();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg("-R").arg(&p).spawn();
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
        }
        let _ = dir;
    }
}

/// Deterministic pleasant speaker color from account UID for timeline lanes & chips.
fn speaker_color(uid: i64) -> Hsla {
    let hue = (((uid.unsigned_abs().wrapping_mul(2_654_435_761)) % 360) as f32) / 360.0;
    gpui::hsla(hue, 0.68, 0.58, 1.0)
}

impl Render for ClipTrimmerOverlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.active_clip_id.is_some();
        if !open {
            return Modal::new("clip-trimmer-modal", false).into_any_element();
        }

        if self.title_input.is_none() {
            let initial = self.title_pending.take();
            let input = cx.new(|cx| {
                let mut s = InputState::single_line(window, cx)
                    .placeholder("Name this clip…")
                    .max_length(120);
                if let Some(val) = initial.as_deref() {
                    s.set_value(val, cx);
                }
                s
            });
            let sub = cx.subscribe(&input, |_, _, e: &InputEvent, cx| {
                if *e == InputEvent::Change {
                    cx.notify();
                }
            });
            self.title_input = Some(input);
            self._title_sub = Some(sub);
        }

        let title_style = TextField::input_style(FontRole::Sans, 12.5, 1.35, cx);
        let title_input = self.title_input.clone();
        let title_focused = title_input
            .as_ref()
            .is_some_and(|e| e.read(cx).focus_handle(cx).is_focused(window));
        let title_has_text = title_input
            .as_ref()
            .is_some_and(|e| !e.read(cx).value().is_empty());

        let theme = cx.theme();
        let model = Model::global(cx).clone();

        let card: AnyElement = if let Some(clip) = self.clip.clone() {
            let trimmer_ctx = model.overlays.read(cx).clip_trimmer_ctx.clone();
            let from_server_private = trimmer_ctx.as_ref().is_some_and(|c| c.from_server_private);
            let ctx_server = trimmer_ctx.as_ref().and_then(|c| c.server);
            let ctx_source_app = trimmer_ctx
                .as_ref()
                .and_then(|c| c.source_app.as_ref())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            let dur_ms = clip.duration_ms.max(1);
            let sel_ms = self.end_ms.saturating_sub(self.start_ms);
            let est_bytes = self.estimated_output_bytes();
            let playing = self.player.as_ref().is_some_and(Player::is_playing);
            let loading = self
                .player
                .as_ref()
                .is_some_and(|p| matches!(p.status().phase, Phase::Loading));

            let active_server_cap = self
                .share_channels
                .get(self.selected_share_idx)
                .map(|c| c.max_attachment_bytes)
                .unwrap_or(0);
            let over_cap = active_server_cap > 0 && est_bytes > active_server_cap as u64;

            let res_label = if clip.width > 0 && clip.height > 0 {
                scrim::format_resolution(clip.width, clip.height)
            } else {
                String::new()
            };
            let mut meta_parts: Vec<String> = Vec::new();
            if let Some(app) = ctx_source_app {
                meta_parts.push(app);
            }
            if !res_label.is_empty() {
                meta_parts.push(res_label);
            }
            meta_parts.push(clip_actions::format_clip_duration(clip.duration_ms));
            meta_parts.push(clip_actions::format_clip_size(clip.file_size_bytes));
            let header_meta = meta_parts.join(" · ");

            // ── Decluttered Header ───────────────────────────────────────────────────────────
            let header = div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .px_5()
                .py_3()
                .border_b_1()
                .border_color(theme.color_border_divider)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .size_8()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_md)
                                .bg(theme.color_accent.opacity(0.16))
                                .child(
                                    Icon::new(IconName::SettingsFilm)
                                        .size(px(16.))
                                        .color(theme.color_accent),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Label::new("Clip Studio")
                                                .font(FontRole::Display)
                                                .size(14.5)
                                                .weight(600.)
                                                .color(theme.color_text_bright),
                                        )
                                        .child(
                                            div()
                                                .rounded(theme.radius_sm)
                                                .bg(theme.color_bg_lighter)
                                                .px_2()
                                                .py_0p5()
                                                .child(
                                                    Label::new(SharedString::from(clip.source_label.clone()))
                                                        .font(FontRole::Meta)
                                                        .size(11.)
                                                        .weight(600.)
                                                        .color(theme.color_text_secondary),
                                                ),
                                        )
                                        .when(from_server_private, |d| {
                                            d.child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .rounded(theme.radius_sm)
                                                    .bg(theme.color_accent_soft)
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .child(
                                                        Icon::new(IconName::ChatLock)
                                                            .size(px(10.))
                                                            .color(theme.color_accent),
                                                    )
                                                    .child(
                                                        Label::new("Private E2EE Draft")
                                                            .font(FontRole::Meta)
                                                            .size(11.)
                                                            .weight(500.)
                                                            .color(theme.color_accent),
                                                    ),
                                            )
                                        }),
                                )
                                .child(
                                    Label::new(SharedString::from(header_meta))
                                        .font(FontRole::Meta)
                                        .size(11.5)
                                        .color(theme.color_text_muted)
                                        .truncate(),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_2()
                        .when(!from_server_private, |d| {
                            d.child(
                                Button::new("trimmer-open-folder", "Show in folder")
                                    .variant(ButtonVariant::Ghost)
                                    .size(ButtonSize::Sm)
                                    .on_click(cx.listener(|this, _, _, _| this.open_clip_folder())),
                            )
                        })
                        .child(
                            div()
                                .id("trimmer-close")
                                .flex()
                                .size_8()
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_md)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.color_surface_hover))
                                .tooltip(title_tooltip("Close"))
                                .on_click(cx.listener(|this, _, _, cx| this.close(cx)))
                                .child(
                                    Icon::new(IconName::Close)
                                        .size(px(16.))
                                        .color(theme.color_text_secondary),
                                ),
                        ),
                );

            // ── Video Preview Stage ──────────────────────────────────────────────────────────
            let video_stage = div()
                .id("trimmer-video-stage")
                .relative()
                .w_full()
                .h(px(360.))
                .rounded(theme.radius_lg)
                .overflow_hidden()
                .border_1()
                .border_color(theme.color_border_divider)
                .bg(gpui::rgb(0x050507))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx)))
                .children(self.player.as_ref().and_then(Player::viewer).map(|viewer| {
                    VideoView::new(viewer)
                        .fit(Fit::Contain)
                        .backdrop(gpui::rgb(0x050507))
                }))
                .child(self.annotation_preview.clone())
                .when(loading, |d| {
                    d.child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Label::new("Loading preview…")
                                    .size(13.)
                                    .color(theme.color_text_muted),
                            ),
                    )
                })
                .when(self.preview_mix_dirty, |d| {
                    d.child(
                        div()
                            .absolute()
                            .top_2p5()
                            .right_2p5()
                            .rounded(theme.radius_sm)
                            .bg(gpui::black().opacity(0.72))
                            .border_1()
                            .border_color(theme.color_accent.opacity(0.45))
                            .px_2()
                            .py_1()
                            .child(
                                Label::new(if self.preview_mix_rendering {
                                    "Updating audio preview…"
                                } else {
                                    "Custom audio mix preview"
                                })
                                .size(11.)
                                .weight(500.)
                                .color(theme.color_text_bright),
                            ),
                    )
                });

            // ── Transport Bar ────────────────────────────────────────────────────────────────
            let transport_bar = div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("trimmer-play-toggle")
                                .flex()
                                .size_8()
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_md)
                                .bg(theme.color_accent)
                                .hover(|s| s.bg(theme.color_accent_hover))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx)))
                                .child(
                                    Icon::new(if playing {
                                        IconName::ContentPause
                                    } else {
                                        IconName::ContentPlay
                                    })
                                    .size(px(15.))
                                    .color(theme.color_on_accent),
                                ),
                        )
                        .child(
                            div()
                                .id("trimmer-mute-toggle")
                                .flex()
                                .size_8()
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_md)
                                .bg(theme.color_bg_lighter)
                                .hover(|s| s.bg(theme.color_surface_hover))
                                .cursor_pointer()
                                .tooltip(title_tooltip(if self.preview_muted {
                                    "Unmute preview"
                                } else {
                                    "Mute preview"
                                }))
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_preview_mute(cx)))
                                .child(
                                    Icon::new(if self.preview_muted {
                                        IconName::ContentVolumeMuted
                                    } else {
                                        IconName::ContentVolume
                                    })
                                    .size(px(15.))
                                    .color(theme.color_text_secondary),
                                ),
                        )
                        .child(self.playhead_time.clone()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .rounded(theme.radius_sm)
                                .bg(theme.color_bg_lighter)
                                .px_2()
                                .py_1()
                                .child(
                                    Label::new(SharedString::from(format!(
                                        "Selection: {} ({} – {})",
                                        clip_actions::format_clip_duration(sel_ms),
                                        clip_actions::format_clip_duration(self.start_ms),
                                        clip_actions::format_clip_duration(self.end_ms),
                                    )))
                                    .font(FontRole::Meta)
                                    .size(11.)
                                    .color(theme.color_text_secondary),
                                ),
                        )
                        .child(
                            div()
                                .rounded(theme.radius_sm)
                                .bg(if over_cap {
                                    theme.color_error.opacity(0.16)
                                } else {
                                    theme.color_bg_lighter
                                })
                                .border_1()
                                .border_color(if over_cap {
                                    theme.color_error.opacity(0.45)
                                } else {
                                    gpui::transparent_black()
                                })
                                .px_2()
                                .py_1()
                                .child(
                                    Label::new(SharedString::from(if over_cap {
                                        format!(
                                            "~{} (over {} cap)",
                                            clip_actions::format_clip_size(est_bytes),
                                            clip_actions::format_clip_size(active_server_cap as u64),
                                        )
                                    } else {
                                        format!("~{}", clip_actions::format_clip_size(est_bytes))
                                    }))
                                    .font(FontRole::Meta)
                                    .size(11.)
                                    .weight(if over_cap { 600. } else { 500. })
                                    .color(if over_cap {
                                        theme.color_error
                                    } else {
                                        theme.color_text_secondary
                                    }),
                                ),
                        )
                        .child(
                            Button::new("trimmer-loop", if self.loop_range { "Loop: On" } else { "Loop: Off" })
                                .variant(if self.loop_range {
                                    ButtonVariant::Secondary
                                } else {
                                    ButtonVariant::Ghost
                                })
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.loop_range = !this.loop_range;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("trimmer-reset", "Reset")
                                .variant(ButtonVariant::Ghost)
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.start_ms = 0;
                                    this.end_ms = clip.duration_ms;
                                    this.seek_all(0, cx);
                                    cx.notify();
                                })),
                        ),
                );

            // ── Interactive Dual-Handle Timeline ─────────────────────────────────────────────
            let start_pct = (self.start_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);
            let end_pct = (self.end_ms as f32 / dur_ms as f32).clamp(start_pct, 1.0);

            // Keyframe tick markers
            let keyframe_ticks = clip.keyframe_ms.iter().enumerate().map(|(i, &kf_ms)| {
                let left_pct = (kf_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);
                div()
                    .id(("trimmer-kf", i))
                    .absolute()
                    .top_0()
                    .left(gpui::relative(left_pct))
                    .w(px(2.))
                    .h(px(6.))
                    .bg(theme.color_text_faint.opacity(0.6))
            });

            // Per-speaker speech activity lanes inside the timeline track
            let active_speakers: Vec<_> = clip
                .speakers
                .iter()
                .filter(|s| !s.opted_out && self.include_voice && !self.muted_speakers.contains(&s.uid))
                .collect();
            let lane_count = active_speakers.len().clamp(1, 5);
            let lane_h = (34.0 / lane_count as f32).clamp(5.0, 10.0);
            let mut speech_bars: Vec<AnyElement> = Vec::new();
            for (lane_idx, sp) in active_speakers.iter().take(5).enumerate() {
                let col = speaker_color(sp.uid);
                let top_px = 11.0 + lane_idx as f32 * (lane_h + 2.0);
                for (span_idx, span) in sp.spans.iter().enumerate() {
                    let s = (span.start_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);
                    let e = (span.end_ms as f32 / dur_ms as f32).clamp(s, 1.0);
                    let w = (e - s).max(0.004);
                    speech_bars.push(
                        div()
                            .id(("trimmer-speech", (lane_idx * 1000) + span_idx))
                            .absolute()
                            .top(px(top_px))
                            .left(gpui::relative(s))
                            .w(gpui::relative(w))
                            .h(px(lane_h))
                            .rounded(px(3.))
                            .bg(col.opacity(0.62))
                            .into_any_element(),
                    );
                }
            }

            let ruler_ticks = (0..=4).map(|i| {
                let t_secs = ((dur_ms as f64 * (i as f64 / 4.0)) / 1000.0).round() as u64;
                Label::new(SharedString::from(format!("{}:{:02}", t_secs / 60, t_secs % 60)))
                    .font(FontRole::Meta)
                    .size(10.5)
                    .color(theme.color_text_faint)
            });

            let timeline_track = div()
                .id("trimmer-timeline")
                .relative()
                .w_full()
                .h(px(62.))
                .rounded(theme.radius_md)
                .border_1()
                .border_color(theme.color_border)
                .bg(theme.color_bg_primary)
                .overflow_hidden()
                .cursor_pointer()
                .child(self.timeline_bounds.probe())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| this.handle_timeline_down(ev, cx)),
                )
                .children(keyframe_ticks)
                .children(speech_bars)
                // Left dimmed curtain (outside trim range)
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(gpui::relative(start_pct))
                        .bg(gpui::black().opacity(0.66)),
                )
                // Right dimmed curtain (outside trim range)
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(gpui::relative(end_pct))
                        .right_0()
                        .bg(gpui::black().opacity(0.66)),
                )
                // Active trim highlight frame
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(gpui::relative(start_pct))
                        .w(gpui::relative((end_pct - start_pct).max(0.005)))
                        .border_t_2()
                        .border_b_2()
                        .border_color(theme.color_accent)
                        .bg(theme.color_accent.opacity(0.08)),
                )
                // Left drag handle pill
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(gpui::relative(start_pct))
                        .w(px(HANDLE_W))
                        .rounded_l(theme.radius_sm)
                        .bg(theme.color_accent)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().w(px(2.)).h(px(18.)).rounded_full().bg(theme.color_on_accent)),
                )
                // Right drag handle pill
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(gpui::relative(end_pct))
                        .ml(px(-HANDLE_W))
                        .w(px(HANDLE_W))
                        .rounded_r(theme.radius_sm)
                        .bg(theme.color_accent)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().w(px(2.)).h(px(18.)).rounded_full().bg(theme.color_on_accent)),
                )
                // Isolated 30 Hz playhead needle
                .child(self.playhead_needle.clone());

            let timeline = div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_1()
                        .children(ruler_ticks),
                )
                .child(timeline_track);

            // ── Per-Speaker Audio Mixer Panel ────────────────────────────────────────────────
            let mut speaker_chips: Vec<AnyElement> = Vec::new();
            for sp in &clip.speakers {
                let uid = sp.uid;
                let fallback = SharedString::from(if sp.is_self {
                    "You".to_string()
                } else {
                    format!("User {uid}")
                });
                let base_name: SharedString = match ctx_server {
                    Some(srv) => display_name(Some(srv), uid, &fallback, cx),
                    None => model.users.read(cx).name_of(uid, &fallback),
                };
                let label_text = if sp.is_self {
                    format!("{base_name} (You)")
                } else {
                    base_name.to_string()
                };

                if sp.opted_out {
                    speaker_chips.push(
                        div()
                            .id(("trimmer-sp-optout", uid as usize))
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded(theme.radius_md)
                            .border_1()
                            .border_color(theme.color_border_divider)
                            .bg(theme.color_bg_secondary)
                            .px_2p5()
                            .py_1()
                            .opacity(0.6)
                            .tooltip(title_tooltip("Opted out of clips (privacy setting)"))
                            .child(UserAvatar::new(uid, base_name, 16.))
                            .child(
                                Icon::new(IconName::StageLock)
                                    .size(px(11.))
                                    .color(theme.color_text_muted),
                            )
                            .child(
                                Label::new(SharedString::from(format!("{label_text} · Opted out")))
                                    .size(12.)
                                    .color(theme.color_text_muted),
                            )
                            .into_any_element(),
                    );
                } else {
                    let freq_excluded = !sp.frequencies.is_empty()
                        && sp.frequencies.iter().all(|f| self.excluded_frequencies.contains(f));
                    let muted = !self.include_voice || self.muted_speakers.contains(&uid) || freq_excluded;
                    let col = speaker_color(uid);
                    let freq_tag = (clip.frequencies.len() > 1 || sp.frequencies.iter().any(|&f| f > 0))
                        .then(|| {
                            sp.frequencies
                                .iter()
                                .map(|f| format!("F{f}"))
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .filter(|s| !s.is_empty());
                    speaker_chips.push(
                        div()
                            .id(("trimmer-sp", uid as usize))
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded(theme.radius_md)
                            .border_1()
                            .border_color(if muted {
                                theme.color_border_divider
                            } else {
                                col.opacity(0.55)
                            })
                            .bg(if muted {
                                theme.color_bg_secondary
                            } else {
                                col.opacity(0.14)
                            })
                            .hover(|s| s.bg(theme.color_surface_hover))
                            .px_2p5()
                            .py_1()
                            .cursor_pointer()
                            .tooltip(title_tooltip(if muted {
                                "Click to include this speaker in the clip"
                            } else {
                                "Click to remove this speaker from the clip"
                            }))
                            .on_click(cx.listener({
                                let sp_freqs = sp.frequencies.clone();
                                move |this, _, _, cx| {
                                    if this.busy {
                                        return;
                                    }
                                    if !this.include_voice {
                                        this.include_voice = true;
                                        this.muted_speakers.clear();
                                        for &f in &sp_freqs {
                                            this.excluded_frequencies.remove(&f);
                                        }
                                        if let Some(clip) = this.clip.as_ref() {
                                            for sp in &clip.speakers {
                                                if !sp.opted_out && sp.uid != uid {
                                                    this.muted_speakers.insert(sp.uid);
                                                }
                                            }
                                        }
                                    } else if !sp_freqs.is_empty()
                                        && sp_freqs.iter().all(|f| this.excluded_frequencies.contains(f))
                                    {
                                        for &f in &sp_freqs {
                                            this.excluded_frequencies.remove(&f);
                                        }
                                        this.muted_speakers.remove(&uid);
                                    } else if !this.muted_speakers.remove(&uid) {
                                        this.muted_speakers.insert(uid);
                                    }
                                    this.rebuild_custom_audio_preview(cx);
                                }
                            }))
                            .child(
                                div()
                                    .when(muted, |d| d.opacity(0.45))
                                    .child(UserAvatar::new(uid, base_name, 16.)),
                            )
                            .child(
                                Label::new(SharedString::from(label_text))
                                    .size(12.)
                                    .weight(500.)
                                    .color(if muted {
                                        theme.color_text_muted
                                    } else {
                                        theme.color_text_primary
                                    }),
                            )
                            .when_some(freq_tag, |this, tag| {
                                this.child(
                                    Label::new(SharedString::from(tag))
                                        .font(FontRole::Meta)
                                        .size(10.)
                                        .weight(600.)
                                        .color(theme.color_text_muted),
                                )
                            })
                            .child(
                                Icon::new(if muted {
                                    IconName::StageMicOff
                                } else {
                                    IconName::StageMic
                                })
                                .size(px(11.5))
                                .color(if muted {
                                    theme.color_error
                                } else {
                                    col
                                }),
                            )
                            .into_any_element(),
                    );
                }
            }

            let audio_panel = div()
                .rounded(theme.radius_md)
                .border_1()
                .border_color(theme.color_border_divider)
                .bg(theme.color_bg_light)
                .px_3p5()
                .py_3()
                .flex()
                .flex_col()
                .gap_2p5()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            Label::new("AUDIO TRACKS & SPEAKERS")
                                .size(11.)
                                .weight(600.)
                                .tracking(0.07)
                                .color(theme.color_text_muted),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .when(clip.has_stream_audio, |d| {
                                    let on = self.include_stream_audio;
                                    d.child(
                                        div()
                                            .id("trimmer-toggle-stream-audio")
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .rounded(theme.radius_sm)
                                            .border_1()
                                            .border_color(if on {
                                                theme.color_accent.opacity(0.5)
                                            } else {
                                                theme.color_border_divider
                                            })
                                            .bg(if on {
                                                theme.color_accent.opacity(0.14)
                                            } else {
                                                theme.color_bg_tertiary
                                            })
                                            .px_2p5()
                                            .py_1()
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.busy {
                                                    return;
                                                }
                                                this.include_stream_audio = !this.include_stream_audio;
                                                this.rebuild_custom_audio_preview(cx);
                                            }))
                                            .child(
                                                Icon::new(if on {
                                                    IconName::ContentVolume
                                                } else {
                                                    IconName::ContentVolumeMuted
                                                })
                                                .size(px(13.))
                                                .color(if on {
                                                    theme.color_accent
                                                } else {
                                                    theme.color_text_muted
                                                }),
                                            )
                                            .child(
                                                Label::new("Stream audio")
                                                    .size(12.)
                                                    .weight(500.)
                                                    .color(if on {
                                                        theme.color_text_primary
                                                    } else {
                                                        theme.color_text_muted
                                                    }),
                                            ),
                                    )
                                })
                                .child({
                                    let on = self.include_voice;
                                    div()
                                        .id("trimmer-toggle-voice-audio")
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .rounded(theme.radius_sm)
                                        .border_1()
                                        .border_color(if on {
                                            theme.color_accent.opacity(0.5)
                                        } else {
                                            theme.color_border_divider
                                        })
                                        .bg(if on {
                                            theme.color_accent.opacity(0.14)
                                        } else {
                                            theme.color_bg_tertiary
                                        })
                                        .px_2p5()
                                        .py_1()
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if this.busy {
                                                return;
                                            }
                                            this.include_voice = !this.include_voice;
                                            this.rebuild_custom_audio_preview(cx);
                                        }))
                                        .child(
                                            Icon::new(if on {
                                                IconName::StageMic
                                            } else {
                                                IconName::StageMicOff
                                            })
                                            .size(px(13.))
                                            .color(if on {
                                                theme.color_accent
                                            } else {
                                                theme.color_text_muted
                                            }),
                                        )
                                        .child(
                                            Label::new("Voice chat")
                                                .size(12.)
                                                .weight(500.)
                                                .color(if on {
                                                    theme.color_text_primary
                                                } else {
                                                    theme.color_text_muted
                                                }),
                                        )
                                }),
                        ),
                )
                .when(
                    !clip.frequencies.is_empty()
                        && (self.publish_target(cx).is_some()
                            || clip.frequencies.len() > 1
                            || clip.frequencies.iter().any(|&f| f > 0)),
                    |panel| {
                        let all_on = self.excluded_frequencies.is_empty();
                        let mut freq_chips: Vec<AnyElement> = Vec::with_capacity(clip.frequencies.len() + 1);
                        freq_chips.push(
                            div()
                                .id("trimmer-freq-all")
                                .flex()
                                .items_center()
                                .rounded(theme.radius_sm)
                                .border_1()
                                .border_color(if all_on {
                                    theme.color_accent.opacity(0.55)
                                } else {
                                    theme.color_border_divider
                                })
                                .bg(if all_on {
                                    theme.color_accent.opacity(0.14)
                                } else {
                                    theme.color_bg_secondary
                                })
                                .hover(|s| s.bg(theme.color_surface_hover))
                                .px_2()
                                .py_0p5()
                                .cursor_pointer()
                                .tooltip(title_tooltip("Include voice audio from all frequencies"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if this.busy || this.excluded_frequencies.is_empty() {
                                        return;
                                    }
                                    this.excluded_frequencies.clear();
                                    this.rebuild_custom_audio_preview(cx);
                                }))
                                .child(
                                    Label::new("All")
                                        .font(FontRole::Meta)
                                        .size(11.)
                                        .weight(600.)
                                        .color(if all_on {
                                            theme.color_accent_bright
                                        } else {
                                            theme.color_text_muted
                                        }),
                                )
                                .into_any_element(),
                        );
                        for &freq in &clip.frequencies {
                            let included = self.include_voice && !self.excluded_frequencies.contains(&freq);
                            freq_chips.push(
                                div()
                                    .id(("trimmer-freq", freq as usize))
                                    .flex()
                                    .items_center()
                                    .rounded(theme.radius_sm)
                                    .border_1()
                                    .border_color(if included {
                                        theme.color_accent.opacity(0.55)
                                    } else {
                                        theme.color_border_divider
                                    })
                                    .bg(if included {
                                        theme.color_accent.opacity(0.14)
                                    } else {
                                        theme.color_bg_secondary
                                    })
                                    .hover(|s| s.bg(theme.color_surface_hover))
                                    .px_2()
                                    .py_0p5()
                                    .cursor_pointer()
                                    .tooltip(title_tooltip(SharedString::from(if included {
                                        format!("Click to exclude Frequency {freq} voices")
                                    } else {
                                        format!("Click to include Frequency {freq} voices")
                                    })))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.busy {
                                            return;
                                        }
                                        if !this.include_voice {
                                            this.include_voice = true;
                                            this.excluded_frequencies.clear();
                                            if let Some(clip) = this.clip.as_ref() {
                                                for &f in &clip.frequencies {
                                                    if f != freq {
                                                        this.excluded_frequencies.insert(f);
                                                    }
                                                }
                                            }
                                        } else if !this.excluded_frequencies.remove(&freq) {
                                            this.excluded_frequencies.insert(freq);
                                        }
                                        this.rebuild_custom_audio_preview(cx);
                                    }))
                                    .child(
                                        Label::new(SharedString::from(format!("Freq {freq}")))
                                            .font(FontRole::Meta)
                                            .size(11.)
                                            .weight(600.)
                                            .color(if included {
                                                theme.color_text_primary
                                            } else {
                                                theme.color_text_muted
                                            }),
                                    )
                                    .into_any_element(),
                            );
                        }
                        panel.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    Label::new("FREQUENCIES")
                                        .size(10.)
                                        .weight(600.)
                                        .tracking(0.06)
                                        .color(theme.color_text_muted),
                                )
                                .children(freq_chips),
                        )
                    },
                )
                .child(if speaker_chips.is_empty() {
                    Label::new("No voice chat speakers detected during this clip.")
                        .size(12.)
                        .color(theme.color_text_faint)
                        .into_any_element()
                } else {
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5()
                        .children(speaker_chips)
                        .into_any_element()
                })
                .when(!clip.annotators.is_empty(), |panel| {
                    let ann_on = self.include_annotations;
                    let mut annotator_chips: Vec<AnyElement> = Vec::with_capacity(clip.annotators.len());
                    for ann in &clip.annotators {
                        let uid = ann.uid;
                        let fallback = SharedString::from(if ann.is_self {
                            "You".to_string()
                        } else {
                            format!("User {uid}")
                        });
                        let base_name = model.users.read(cx).name_of(uid, &fallback).to_string();
                        let label_text = if ann.is_self {
                            format!("{base_name} (You)")
                        } else {
                            base_name
                        };
                        let hidden = !self.include_annotations || self.hidden_annotators.contains(&uid);
                        let col = palette_color((uid.unsigned_abs() % 5) as u8);
                        annotator_chips.push(
                            div()
                                .id(("trimmer-ann", uid as usize))
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .rounded(theme.radius_md)
                                .border_1()
                                .border_color(if hidden {
                                    theme.color_border_divider
                                } else {
                                    col.opacity(0.55)
                                })
                                .bg(if hidden {
                                    theme.color_bg_tertiary
                                } else {
                                    col.opacity(0.14)
                                })
                                .hover(|s| s.bg(theme.color_surface_hover))
                                .px_2p5()
                                .py_1()
                                .cursor_pointer()
                                .tooltip(title_tooltip(if hidden {
                                    "Click to show this user's annotations in preview & export"
                                } else {
                                    "Click to hide this user's annotations from preview & export"
                                }))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.busy {
                                        return;
                                    }
                                    if !this.include_annotations {
                                        this.include_annotations = true;
                                        this.hidden_annotators.clear();
                                        if let Some(clip) = this.clip.as_ref() {
                                            for a in &clip.annotators {
                                                if a.uid != uid {
                                                    this.hidden_annotators.insert(a.uid);
                                                }
                                            }
                                        }
                                    } else if !this.hidden_annotators.remove(&uid) {
                                        this.hidden_annotators.insert(uid);
                                    }
                                    this.sync_annotation_preview_visibility(cx);
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .size_2()
                                        .rounded_full()
                                        .bg(if hidden { theme.color_text_faint } else { col }),
                                )
                                .child(
                                    Icon::new(if hidden {
                                        IconName::StageEyeOff
                                    } else {
                                        IconName::SettingsPencil
                                    })
                                    .size(px(12.))
                                    .color(if hidden {
                                        theme.color_error
                                    } else {
                                        theme.color_text_primary
                                    }),
                                )
                                .child(
                                    Label::new(SharedString::from(label_text))
                                        .size(12.)
                                        .weight(500.)
                                        .color(if hidden {
                                            theme.color_text_muted
                                        } else {
                                            theme.color_text_primary
                                        }),
                                )
                                .into_any_element(),
                        );
                    }
                    panel.child(
                        div()
                            .pt_2p5()
                            .border_t_1()
                            .border_color(theme.color_border_divider)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        Label::new("STREAM ANNOTATIONS (BURNED IN ON EXPORT)")
                                            .size(11.)
                                            .weight(600.)
                                            .tracking(0.07)
                                            .color(theme.color_text_muted),
                                    )
                                    .child(
                                        div()
                                            .id("trimmer-toggle-annotations")
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .rounded(theme.radius_sm)
                                            .border_1()
                                            .border_color(if ann_on {
                                                theme.color_accent.opacity(0.5)
                                            } else {
                                                theme.color_border_divider
                                            })
                                            .bg(if ann_on {
                                                theme.color_accent.opacity(0.14)
                                            } else {
                                                theme.color_bg_tertiary
                                            })
                                            .px_2p5()
                                            .py_1()
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.busy {
                                                    return;
                                                }
                                                this.include_annotations = !this.include_annotations;
                                                this.sync_annotation_preview_visibility(cx);
                                                cx.notify();
                                            }))
                                            .child(
                                                Icon::new(if ann_on {
                                                    IconName::SettingsPencil
                                                } else {
                                                    IconName::StageEyeOff
                                                })
                                                .size(px(13.))
                                                .color(if ann_on {
                                                    theme.color_accent
                                                } else {
                                                    theme.color_text_muted
                                                }),
                                            )
                                            .child(
                                                Label::new(if ann_on { "Annotations: On" } else { "Annotations: Off" })
                                                    .size(12.)
                                                    .weight(500.)
                                                    .color(if ann_on {
                                                        theme.color_text_primary
                                                    } else {
                                                        theme.color_text_muted
                                                    }),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_1p5()
                                    .children(annotator_chips),
                            ),
                    )
                });

            // ── Destination-Tabbed Footer (Publish / Share to Channel / Save to PC) ─────────
            let can_publish_gallery = self.publish_target(cx).is_some();
            if self.export_dest == ExportDest::Publish && !can_publish_gallery {
                self.export_dest = if !self.share_channels.is_empty() {
                    ExportDest::Chat
                } else {
                    ExportDest::Local
                };
            }

            let mut dest_segments: Vec<Segment<ExportDest>> = Vec::new();
            if can_publish_gallery {
                dest_segments.push(Segment::new(ExportDest::Publish, "Publish to Server Clips"));
            }
            if !self.share_channels.is_empty() {
                dest_segments.push(Segment::new(ExportDest::Chat, "Share to Channel"));
            }
            dest_segments.push(Segment::new(ExportDest::Local, "Save to PC"));

            let dest_switcher = SegmentedControl::new("trimmer-dest-mode", dest_segments, self.export_dest)
                .on_change(cx.listener(|this, &val: &ExportDest, _, cx| {
                    this.export_dest = val;
                    cx.notify();
                }));

            let dest_controls: AnyElement = match self.export_dest {
                ExportDest::Publish => div()
                    .flex()
                    .flex_1()
                    .min_w(px(260.))
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .when_some(title_input.clone(), |d, input| {
                        let clear_input = input.clone();
                        d.child(
                            div()
                                .id("trimmer-title-field")
                                .flex()
                                .flex_1()
                                .min_w(px(180.))
                                .max_w(px(320.))
                                .h_8()
                                .items_center()
                                .gap_2()
                                .rounded(theme.radius_md)
                                .border_1()
                                .border_color(if title_focused {
                                    theme.color_accent
                                } else {
                                    theme.color_border
                                })
                                .bg(theme.color_bg_primary)
                                .px_2p5()
                                .when(title_focused, |el| el.shadow(theme.shadow_ring.clone()))
                                .tooltip(title_tooltip("Clip title shown in Server Clips gallery"))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(TextInput::new(&input, title_style.clone())),
                                )
                                .when(title_has_text, |el| {
                                    el.child(
                                        div()
                                            .id("trimmer-title-clear")
                                            .flex()
                                            .flex_none()
                                            .size_4()
                                            .items_center()
                                            .justify_center()
                                            .rounded(theme.radius_sm)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.color_surface_hover))
                                            .tooltip(title_tooltip("Clear title"))
                                            .on_click(move |_, _, cx| {
                                                clear_input.update(cx, |s, cx| s.clear(cx));
                                            })
                                            .child(
                                                Icon::new(IconName::ComposerX)
                                                    .size(px(11.))
                                                    .stroke_width(2.2)
                                                    .color(theme.color_text_muted),
                                            ),
                                    )
                                }),
                        )
                    })
                    .child(
                        Button::new("trimmer-publish-gallery", "Publish Clip")
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Sm)
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.run_publish_to_gallery(cx))),
                    )
                    .into_any_element(),
                ExportDest::Chat => {
                    let options: Vec<SelectOption<usize>> = self
                        .share_channels
                        .iter()
                        .enumerate()
                        .map(|(i, c)| SelectOption::new(i, c.label.clone()))
                        .collect();
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(
                            div().w(px(220.)).child(
                                Select::options("trimmer-share-channel", Some(self.selected_share_idx), options)
                                    .size(SelectSize::Sm)
                                    .on_change(cx.listener(|this, &idx: &usize, _, cx| {
                                        this.selected_share_idx = idx;
                                        cx.notify();
                                    })),
                            ),
                        )
                        .child(
                            Button::new("trimmer-share-chat", "Send to Channel")
                                .variant(ButtonVariant::Primary)
                                .size(ButtonSize::Sm)
                                .disabled(self.busy || self.share_channels.is_empty())
                                .on_click(cx.listener(|this, _, _, cx| this.run_export(false, true, cx))),
                        )
                        .into_any_element()
                }
                ExportDest::Local => {
                    let tracks_seg = SegmentedControl::new(
                        "trimmer-tracks",
                        vec![
                            Segment::new(ClipExportTracks::Single, "Single"),
                            Segment::new(ClipExportTracks::Dual, "Dual"),
                            Segment::new(ClipExportTracks::Triple, "3-Track"),
                        ],
                        self.export_tracks,
                    )
                    .on_change(cx.listener(|this, &val: &ClipExportTracks, _, cx| {
                        this.export_tracks = val;
                        cx.notify();
                    }));
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(tracks_seg)
                        .when(!from_server_private, |d| {
                            d.child(
                                Button::new("trimmer-save-over", "Overwrite")
                                    .variant(ButtonVariant::Ghost)
                                    .size(ButtonSize::Sm)
                                    .disabled(self.busy)
                                    .on_click(cx.listener(|this, _, _, cx| this.run_export(true, false, cx))),
                            )
                        })
                        .child(
                            Button::new(
                                "trimmer-save-copy",
                                if from_server_private { "Save MP4" } else { "Save Copy" },
                            )
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Sm)
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.run_export(false, false, cx))),
                        )
                        .into_any_element()
                }
            };

            let footer = div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_3()
                .px_5()
                .py_3p5()
                .border_t_1()
                .border_color(theme.color_border_divider)
                .bg(theme.color_bg_light)
                .child(dest_switcher)
                .child(dest_controls);

            div()
                .occlude()
                .w(px(880.))
                .max_w_full()
                .rounded(theme.radius_xl)
                .border_1()
                .border_color(theme.color_border)
                .bg(theme.color_bg_secondary)
                .shadow(theme.shadow_modal.clone())
                .overflow_hidden()
                .flex()
                .flex_col()
                .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                    if this.dragging.is_some() {
                        if ev.pressed_button != Some(MouseButton::Left) {
                            this.finish_drag(cx);
                            return;
                        }
                        this.apply_drag_x(f32::from(ev.position.x), cx);
                        cx.notify();
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseUpEvent, _, cx| {
                        this.finish_drag(cx);
                    }),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseUpEvent, _, cx| {
                        this.finish_drag(cx);
                    }),
                )
                .child(header)
                .child(
                    div()
                        .p_5()
                        .flex()
                        .flex_col()
                        .gap_3p5()
                        .child(video_stage)
                        .child(transport_bar)
                        .child(timeline)
                        .child(audio_panel)
                        .when_some(self.status_note.clone(), |d, msg| {
                            d.child(
                                Label::new(msg)
                                    .size(12.)
                                    .color(theme.color_success),
                            )
                        })
                        .when_some(self.error_note.clone(), |d, err| {
                            d.child(
                                Label::new(err)
                                    .size(12.)
                                    .color(theme.color_error),
                            )
                        }),
                )
                .child(footer)
                .into_any_element()
        } else {
            div()
                .occlude()
                .w(px(420.))
                .rounded(theme.radius_xl)
                .border_1()
                .border_color(theme.color_border)
                .bg(theme.color_bg_secondary)
                .p_6()
                .shadow(theme.shadow_modal.clone())
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    Label::new("Clip unavailable")
                        .font(FontRole::Display)
                        .size(16.)
                        .weight(600.)
                        .color(theme.color_text_bright),
                )
                .child(
                    Label::new(
                        self.error_note
                            .clone()
                            .unwrap_or_else(|| "This clip is no longer cached in this session.".into()),
                    )
                    .size(13.)
                    .color(theme.color_text_secondary),
                )
                .child(
                    div().flex().justify_end().child(
                        Button::new("trimmer-missing-close", "Close")
                            .variant(ButtonVariant::Secondary)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.close(cx))),
                    ),
                )
                .into_any_element()
        };

        Modal::new("clip-trimmer-modal", true)
            .padding(24., 24.)
            .on_close(cx.listener(|this, _: &CloseRequest, _, cx| this.close(cx)))
            .child(card)
            .into_any_element()
    }
}
