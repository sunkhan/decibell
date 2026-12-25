//! Live stream annotations: interactive controller, frame-pinned GPUI canvas
//! renderer (laser pointer + comet trail, smooth pen strokes, arrows, highlight
//! boxes, and inline text callouts), and the floating obsidian tool palette.
//!
//! Zero idle cost: when no laser trail or non-pinned fading item exists on the
//! active board, zero animation frames are requested.

use std::rc::Rc;
use std::time::{Duration, Instant};

use decibell_common::{display_name, user_name};
use decibell_model::live::voice::annotations::{
    AnnotationMsg, AnnotationShape, AnnotationTool, LASER_HOLD_TIMEOUT, LASER_TTL,
    MAX_STROKE_POINTS, MAX_TEXT_BYTES, PALETTE_LEN, StrokeKind,
};
use decibell_model::{Model, Uid, actions};
use decibell_ui::motion::{self, CubicBezier, Transition};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, title_tooltip};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, ClickEvent, Corners, DispatchPhase, Edges, Hsla,
    KeyDownEvent, MouseButton, MouseMoveEvent, MouseUpEvent, PathBuilder, Pixels, Point,
    SharedString, Window, canvas, div, hsla, point, prelude::*, px, quad, size, transparent_black,
};

use crate::scrim::{self, black, white};
use crate::zoom::StreamZoom;

/// Smooth entrance / exit curve for the floating annotation toolbar (matches `Dock`'s spring).
const TOOLBAR_TRANSITION: Transition =
    Transition::new(200, CubicBezier::new(0.22, 1.0, 0.36, 1.0));
/// Outbound throttling interval (~30 Hz) for laser moves and live stroke updates.
const SEND_INTERVAL: Duration = Duration::from_millis(33);
/// Local laser sampling interval (~80 Hz) so 1000 Hz gaming mice don't overflow the trail buffer.
const LOCAL_LASER_INTERVAL: Duration = Duration::from_millis(12);
/// Local stroke store-update interval (~80 Hz) so 1000 Hz mice don't wake every observer at 1 kHz.
const LOCAL_STROKE_INTERVAL: Duration = Duration::from_millis(12);
/// Minimum normalized frame distance between consecutive local laser samples.
const MIN_LASER_STEP_SQ: f32 = 0.0025 * 0.0025;
/// Minimum normalized frame distance between consecutive freehand pen samples.
const MIN_PEN_STEP_SQ: f32 = 0.003 * 0.003;
/// Ramer-Douglas-Peucker simplification tolerance on pen finalize (normalized `[0, 1]` space).
const PEN_RDP_EPSILON: f32 = 0.0018;

/// Minimum normalized travel for a Pen/Arrow/Box stroke to count as a real drag rather
/// than an accidental stationary click.
const MIN_STROKE_TRAVEL_SQ: f32 = 0.002 * 0.002;

fn stroke_is_degenerate(points: &[(f32, f32)]) -> bool {
    let Some(&(u0, v0)) = points.first() else {
        return true;
    };
    if points.len() < 2 {
        return true;
    }
    !points.iter().skip(1).any(|&(u, v)| {
        let dx = u - u0;
        let dy = v - v0;
        dx * dx + dy * dy >= MIN_STROKE_TRAVEL_SQ
    })
}

/// Simplify a freehand polyline using Ramer-Douglas-Peucker so finalized pen strokes use
/// far fewer wire bytes and GPU tessellation vertices without visible loss of fidelity.
fn simplify_rdp(points: &[(f32, f32)], epsilon: f32) -> Vec<(f32, f32)> {
    if points.len() <= 2 {
        return points.to_vec();
    }
    let eps_sq = epsilon * epsilon;
    let mut keep = vec![false; points.len()];
    keep[0] = true;
    keep[points.len() - 1] = true;
    let mut stack = vec![(0usize, points.len() - 1)];

    while let Some((start, end)) = stack.pop() {
        if end <= start + 1 {
            continue;
        }
        let (x0, y0) = points[start];
        let (x1, y1) = points[end];
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len_sq = dx * dx + dy * dy;

        let mut max_dist_sq = -1.0f32;
        let mut max_idx = start;
        for (i, &(px, py)) in points.iter().enumerate().take(end).skip(start + 1) {
            let dist_sq = if len_sq <= 1e-12 {
                (px - x0) * (px - x0) + (py - y0) * (py - y0)
            } else {
                let t = (((px - x0) * dx + (py - y0) * dy) / len_sq).clamp(0.0, 1.0);
                let proj_x = x0 + t * dx;
                let proj_y = y0 + t * dy;
                (px - proj_x) * (px - proj_x) + (py - proj_y) * (py - proj_y)
            };
            if dist_sq > max_dist_sq {
                max_dist_sq = dist_sq;
                max_idx = i;
            }
        }
        if max_dist_sq > eps_sq && max_idx > start && max_idx < end {
            keep[max_idx] = true;
            stack.push((start, max_idx));
            stack.push((max_idx, end));
        }
    }

    points
        .iter()
        .zip(keep.iter())
        .filter_map(|(&pt, &k)| k.then_some(pt))
        .collect()
}

/// 5 vivid high-contrast swatch colors (Cyan, Coral, Amber, Emerald, Violet)
/// tuned to pop cleanly over both dark IDEs and light documents.
pub fn palette_color(index: u8) -> Hsla {
    match index % PALETTE_LEN as u8 {
        0 => hsla(199. / 360., 0.92, 0.60, 1.0), // Cyan (#38BDF8)
        1 => hsla(351. / 360., 0.95, 0.71, 1.0), // Coral (#FB7185)
        2 => hsla(43. / 360., 0.96, 0.56, 1.0),  // Amber (#FBBF24)
        3 => hsla(158. / 360., 0.64, 0.52, 1.0), // Emerald (#34D399)
        _ => hsla(270. / 360., 0.95, 0.75, 1.0), // Violet (#C084FC)
    }
}

/// Whether the local user currently has permission to annotate `focused`'s stream.
/// Used by both `Dock` and `CallStage` to smoothly animate the Annotate button in/out.
pub fn can_annotate_focused(focused: Option<Uid>, cx: &App) -> bool {
    let Some(uid) = focused else {
        return false;
    };
    let model = Model::global(cx);
    let me = model.auth.read(cx).uid;
    if me <= 0 {
        return false;
    }
    let (connected, in_call) = {
        let s = model.live.voice.session.read(cx);
        (s.connected(), s.call_peer.is_some())
    };
    let Some(info) = model
        .live
        .voice
        .streams
        .read(cx)
        .session(connected.as_ref(), in_call)
        .into_iter()
        .find(|s| s.owner_uid == uid)
    else {
        return false;
    };
    let is_friend = model.live.friends.read(cx).is_friend(uid);
    model
        .live
        .voice
        .annotations
        .read(cx)
        .can_annotate(&info, me, is_friend)
}

#[derive(Clone, Debug)]
struct ActiveStroke {
    id: u32,
    kind: StrokeKind,
    color: u8,
    pinned: bool,
    points: Vec<(f32, f32)>,
    local_point_count: usize,
    sent_point_count: usize,
    last_local: Instant,
    last_sent: Instant,
}

#[derive(Clone, Debug)]
pub struct TextDraft {
    pub id: u32,
    pub u: f32,
    pub v: f32,
    pub color: u8,
    pub pinned: bool,
    pub text: String,
}

/// Per-video-view interactive annotation state (local drag & inline text draft).
#[derive(Default)]
pub struct AnnotationController {
    laser_down: bool,
    last_laser_sent: Option<Instant>,
    last_laser_local: Option<(f32, f32, Instant)>,
    stroke: Option<ActiveStroke>,
    text_draft: Option<TextDraft>,
    space_held: bool,
    /// Suppresses the video click that fires immediately after completing a drag/placement.
    suppress_next_click: bool,
}

impl AnnotationController {
    pub fn is_editing_text(&self) -> bool {
        self.text_draft.is_some()
    }

    pub fn is_dragging(&self) -> bool {
        self.laser_down || self.stroke.is_some()
    }

    pub fn space_held(&self) -> bool {
        self.space_held
    }

    pub fn set_space_held(&mut self, held: bool) {
        self.space_held = held;
    }

    pub fn take_click_suppressed(&mut self) -> bool {
        std::mem::take(&mut self.suppress_next_click)
    }

    pub fn text_draft(&self) -> Option<&TextDraft> {
        self.text_draft.as_ref()
    }

    /// Invisible 0×0 window-level capture guard mounted while Annotate mode is
    /// active (`active == true`). Captures `MouseMoveEvent` and `MouseUpEvent`
    /// at `DispatchPhase::Capture` across the whole window as soon as LMB is
    /// pressed (zero first-frame lag before the next repaint), so holding LMB
    /// stays continuous over HUD overlays or past the video edges and never
    /// sticks on release.
    pub fn drag_guard(
        &self,
        active: bool,
        on_move: impl Fn(Point<Pixels>, &mut Window, &mut App) + 'static,
        on_up: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Option<AnyElement> {
        let dragging = self.is_dragging();
        (active || dragging).then(|| {
            let on_move = Rc::new(on_move);
            let on_up = Rc::new(on_up);
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    if dragging {
                        window.set_window_cursor_style(gpui::CursorStyle::Crosshair);
                    }
                    let on_move = on_move.clone();
                    window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture {
                            on_move(e.position, window, cx);
                        }
                    });
                    let on_up = on_up.clone();
                    window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture && e.button == MouseButton::Left {
                            on_up(window, cx);
                        }
                    });
                },
            )
            .absolute()
            .size_0()
            .into_any_element()
        })
    }

    /// Synchronously clear local drag/laser/text/space state and return `(had_laser, stroke_id)`
    /// so callers inside `Render::render` can defer any store cleanup via `window.defer`
    /// without mutating observed entities mid-render or broadcasting after revocation.
    pub fn take_discard_state(&mut self) -> (bool, Option<u32>) {
        self.space_held = false;
        let had_laser = std::mem::take(&mut self.laser_down);
        self.last_laser_local = None;
        let stroke_id = self.stroke.take().map(|s| s.id);
        self.text_draft = None;
        (had_laser, stroke_id)
    }

    /// Apply local-only cleanup for a discarded in-progress laser/stroke (never broadcasts
    /// a finalized stroke after permission revocation or stage teardown).
    pub fn apply_discard_locally(
        stream_owner: Uid,
        had_laser: bool,
        stroke_id: Option<u32>,
        cx: &mut App,
    ) {
        if !had_laser && stroke_id.is_none() {
            return;
        }
        let model = Model::global(cx).clone();
        let me = model.auth.read(cx).uid;
        let focused = model.live.voice.watching.read(cx).focused;
        let now = Instant::now();
        model.live.voice.annotations.update(cx, |a, cx| {
            if had_laser {
                a.apply(stream_owner, me, &AnnotationMsg::LaserEnd, now, focused, cx);
            }
            if let Some(id) = stroke_id {
                a.apply(stream_owner, me, &AnnotationMsg::RemoveItem { id }, now, focused, cx);
            }
        });
    }

    /// Discard any in-progress laser, drag, or text draft locally (without broadcasting
    /// a finalized stroke — used when permission is revoked or the call/stage tears down).
    pub fn discard_active(&mut self, stream_owner: Option<Uid>, cx: &mut App) {
        let (had_laser, stroke_id) = self.take_discard_state();
        if let Some(owner) = stream_owner {
            Self::apply_discard_locally(owner, had_laser, stroke_id, cx);
        }
    }

    /// Cleanly finish or abort any in-progress laser, drag, or text callout (e.g., on
    /// user-initiated Escape, stream switch, or closing annotation mode).
    pub fn cancel_active(&mut self, stream_owner: Option<Uid>, cx: &mut App) {
        self.space_held = false;
        if self.laser_down {
            self.laser_down = false;
            self.last_laser_local = None;
            if let Some(owner) = stream_owner {
                self.finish_laser(owner, cx);
            }
        }
        if let Some(stroke) = self.stroke.take()
            && let Some(owner) = stream_owner
        {
            let model = Model::global(cx).clone();
            let me = model.auth.read(cx).uid;
            let focused = model.live.voice.watching.read(cx).focused;
            let msg = if !stroke_is_degenerate(&stroke.points) {
                let points = if stroke.kind == StrokeKind::Pen {
                    simplify_rdp(&stroke.points, PEN_RDP_EPSILON)
                } else {
                    stroke.points
                };
                AnnotationMsg::StrokeUpdate {
                    id: stroke.id,
                    kind: stroke.kind,
                    pinned: stroke.pinned,
                    finished: true,
                    color: stroke.color,
                    points,
                }
            } else {
                AnnotationMsg::RemoveItem { id: stroke.id }
            };
            model.live.voice.annotations.update(cx, |a, cx| {
                a.apply(owner, me, &msg, Instant::now(), focused, cx);
            });
            actions::annotations::send_annotation(owner, &msg, cx);
        }
        self.text_draft = None;
    }

    fn finish_laser(&mut self, stream_owner: Uid, cx: &mut App) {
        let model = Model::global(cx).clone();
        let me = model.auth.read(cx).uid;
        let focused = model.live.voice.watching.read(cx).focused;
        let msg = AnnotationMsg::LaserEnd;
        model.live.voice.annotations.update(cx, |a, cx| {
            a.apply(stream_owner, me, &msg, Instant::now(), focused, cx);
        });
        actions::annotations::send_annotation(stream_owner, &msg, cx);
    }

    /// Handle left mouse press on the video surface while Annotate mode is ON.
    /// Returns `true` if handled (caller should stop propagation).
    pub fn on_mouse_down(
        &mut self,
        stream_owner: Uid,
        pos: Point<Pixels>,
        bounds: Bounds<Pixels>,
        picture: (u32, u32),
        zoom: &StreamZoom,
        cx: &mut App,
    ) -> bool {
        if self.space_held {
            return false;
        }
        let Some((u, v)) = zoom.pointer_to_frame(pos, bounds, picture) else {
            return false;
        };
        let model = Model::global(cx).clone();
        let me = model.auth.read(cx).uid;
        let (tool, pinned, color, id) = model.live.voice.annotations.update(cx, |a, _| {
            let color = a.active_color(me);
            let id = a.alloc_id();
            (a.tool, a.pinned, color, id)
        });
        self.suppress_next_click = true;
        // Commit any open text draft before starting a new mark.
        if self.text_draft.is_some() {
            self.commit_text_draft(stream_owner, cx);
        }
        let now = Instant::now();
        let focused = model.live.voice.watching.read(cx).focused;
        match tool {
            AnnotationTool::Laser => {
                self.laser_down = true;
                self.last_laser_sent = Some(now);
                self.last_laser_local = Some((u, v, now));
                let msg = AnnotationMsg::LaserMove { u, v, color };
                model.live.voice.annotations.update(cx, |a, cx| {
                    a.apply(stream_owner, me, &msg, now, focused, cx);
                });
                actions::annotations::send_annotation(stream_owner, &msg, cx);
            }
            AnnotationTool::Pen | AnnotationTool::Arrow | AnnotationTool::Box => {
                let kind = match tool {
                    AnnotationTool::Pen => StrokeKind::Pen,
                    AnnotationTool::Arrow => StrokeKind::Arrow,
                    _ => StrokeKind::Box,
                };
                let points = vec![(u, v), (u, v)];
                let msg = AnnotationMsg::StrokeUpdate {
                    id,
                    kind,
                    pinned,
                    finished: false,
                    color,
                    points: points.clone(),
                };
                model.live.voice.annotations.update(cx, |a, cx| {
                    a.apply(stream_owner, me, &msg, now, focused, cx);
                });
                actions::annotations::send_annotation(stream_owner, &msg, cx);
                self.stroke = Some(ActiveStroke {
                    id,
                    kind,
                    color,
                    pinned,
                    local_point_count: points.len(),
                    sent_point_count: points.len(),
                    points,
                    last_local: now,
                    last_sent: now,
                });
            }
            AnnotationTool::Text => {
                self.text_draft = Some(TextDraft {
                    id,
                    u,
                    v,
                    color,
                    pinned,
                    text: String::new(),
                });
            }
        }
        true
    }

    /// Handle pointer movement while dragging an active tool.
    pub fn on_mouse_move(
        &mut self,
        stream_owner: Uid,
        pos: Point<Pixels>,
        bounds: Bounds<Pixels>,
        picture: (u32, u32),
        zoom: &StreamZoom,
        cx: &mut App,
    ) -> bool {
        if !self.laser_down && self.stroke.is_none() {
            return false;
        }
        let Some((u, v)) = zoom.pointer_to_frame_clamped(pos, bounds, picture) else {
            return true;
        };
        let now = Instant::now();
        let model = Model::global(cx).clone();
        let me = model.auth.read(cx).uid;
        let focused = model.live.voice.watching.read(cx).focused;

        if self.laser_down {
            let color = model.live.voice.annotations.read(cx).active_color(me);
            let local_due = self.last_laser_local.is_none_or(|(lu, lv, lt)| {
                let dx = u - lu;
                let dy = v - lv;
                dx * dx + dy * dy >= MIN_LASER_STEP_SQ
                    && now.saturating_duration_since(lt) >= LOCAL_LASER_INTERVAL
            });
            let msg = AnnotationMsg::LaserMove { u, v, color };
            if local_due {
                self.last_laser_local = Some((u, v, now));
                model.live.voice.annotations.update(cx, |a, cx| {
                    a.apply(stream_owner, me, &msg, now, focused, cx);
                });
            }
            let due = self
                .last_laser_sent
                .is_none_or(|t| now.saturating_duration_since(t) >= SEND_INTERVAL);
            if due {
                self.last_laser_sent = Some(now);
                actions::annotations::send_annotation(stream_owner, &msg, cx);
            }
            return local_due;
        }

        if let Some(stroke) = self.stroke.as_mut() {
            let mut rolled_over = false;
            let changed = match stroke.kind {
                StrokeKind::Pen => {
                    let last = stroke.points.last().copied().unwrap_or((u, v));
                    let dx = u - last.0;
                    let dy = v - last.1;
                    if dx * dx + dy * dy >= MIN_PEN_STEP_SQ {
                        if stroke.points.len() >= MAX_STROKE_POINTS {
                            // Seamlessly finalize the current 256-point segment (RDP-simplified)
                            // and continue into a fresh connected segment so continuous
                            // freehand strokes never hit a hard length cap.
                            let simplified = simplify_rdp(&stroke.points, PEN_RDP_EPSILON);
                            let done_msg = AnnotationMsg::StrokeUpdate {
                                id: stroke.id,
                                kind: stroke.kind,
                                pinned: stroke.pinned,
                                finished: true,
                                color: stroke.color,
                                points: simplified,
                            };
                            let next_id = model.live.voice.annotations.update(cx, |a, cx| {
                                a.apply(stream_owner, me, &done_msg, now, focused, cx);
                                a.alloc_id()
                            });
                            actions::annotations::send_annotation(stream_owner, &done_msg, cx);
                            stroke.id = next_id;
                            stroke.points = vec![last, (u, v)];
                            stroke.local_point_count = 0;
                            stroke.sent_point_count = 0;
                            stroke.last_local = now;
                            stroke.last_sent = now;
                            rolled_over = true;
                        } else {
                            stroke.points.push((u, v));
                        }
                        true
                    } else {
                        false
                    }
                }
                StrokeKind::Arrow | StrokeKind::Box => {
                    if stroke.points.len() >= 2 {
                        stroke.points[1] = (u, v);
                    } else {
                        stroke.points.push((u, v));
                    }
                    true
                }
            };
            if changed {
                let local_due =
                    rolled_over || now.saturating_duration_since(stroke.last_local) >= LOCAL_STROKE_INTERVAL;
                let send_due =
                    rolled_over || now.saturating_duration_since(stroke.last_sent) >= SEND_INTERVAL;
                if stroke.kind == StrokeKind::Pen && !rolled_over {
                    if local_due && stroke.points.len() > stroke.local_point_count {
                        let delta = AnnotationMsg::StrokeAppend {
                            id: stroke.id,
                            points: stroke.points[stroke.local_point_count..].to_vec(),
                        };
                        stroke.local_point_count = stroke.points.len();
                        stroke.last_local = now;
                        model.live.voice.annotations.update(cx, |a, cx| {
                            a.apply(stream_owner, me, &delta, now, focused, cx);
                        });
                    }
                    if send_due && stroke.points.len() > stroke.sent_point_count {
                        let delta = AnnotationMsg::StrokeAppend {
                            id: stroke.id,
                            points: stroke.points[stroke.sent_point_count..].to_vec(),
                        };
                        stroke.sent_point_count = stroke.points.len();
                        stroke.last_sent = now;
                        actions::annotations::send_annotation(stream_owner, &delta, cx);
                    }
                } else if local_due || send_due {
                    let msg = AnnotationMsg::StrokeUpdate {
                        id: stroke.id,
                        kind: stroke.kind,
                        pinned: stroke.pinned,
                        finished: false,
                        color: stroke.color,
                        points: stroke.points.clone(),
                    };
                    if local_due {
                        stroke.local_point_count = stroke.points.len();
                        stroke.last_local = now;
                        model.live.voice.annotations.update(cx, |a, cx| {
                            a.apply(stream_owner, me, &msg, now, focused, cx);
                        });
                    }
                    if send_due {
                        stroke.sent_point_count = stroke.points.len();
                        stroke.last_sent = now;
                        actions::annotations::send_annotation(stream_owner, &msg, cx);
                    }
                }
                return local_due;
            }
            return false;
        }
        false
    }

    /// Finish an active laser or stroke drag on mouse release.
    pub fn on_mouse_up(&mut self, stream_owner: Uid, cx: &mut App) -> bool {
        if self.laser_down {
            self.laser_down = false;
            self.last_laser_local = None;
            self.finish_laser(stream_owner, cx);
            return true;
        }
        if let Some(stroke) = self.stroke.take() {
            let now = Instant::now();
            let model = Model::global(cx).clone();
            let me = model.auth.read(cx).uid;
            let focused = model.live.voice.watching.read(cx).focused;
            let msg = if stroke_is_degenerate(&stroke.points) {
                AnnotationMsg::RemoveItem { id: stroke.id }
            } else {
                let points = if stroke.kind == StrokeKind::Pen {
                    simplify_rdp(&stroke.points, PEN_RDP_EPSILON)
                } else {
                    stroke.points
                };
                AnnotationMsg::StrokeUpdate {
                    id: stroke.id,
                    kind: stroke.kind,
                    pinned: stroke.pinned,
                    finished: true,
                    color: stroke.color,
                    points,
                }
            };
            model.live.voice.annotations.update(cx, |a, cx| {
                a.apply(stream_owner, me, &msg, now, focused, cx);
            });
            actions::annotations::send_annotation(stream_owner, &msg, cx);
            return true;
        }
        false
    }

    pub fn commit_text_draft(&mut self, stream_owner: Uid, cx: &mut App) {
        let Some(draft) = self.text_draft.take() else {
            return;
        };
        let trimmed = draft.text.trim();
        if trimmed.is_empty() {
            return;
        }
        let now = Instant::now();
        let model = Model::global(cx).clone();
        let me = model.auth.read(cx).uid;
        let focused = model.live.voice.watching.read(cx).focused;
        let msg = AnnotationMsg::TextNote {
            id: draft.id,
            pinned: draft.pinned,
            color: draft.color,
            u: draft.u,
            v: draft.v,
            text: trimmed.to_string(),
        };
        model.live.voice.annotations.update(cx, |a, cx| {
            a.apply(stream_owner, me, &msg, now, focused, cx);
        });
        actions::annotations::send_annotation(stream_owner, &msg, cx);
    }

    /// Keyboard handling while Annotate mode is ON (inline text input + tool hotkeys + Ctrl+Z + Esc).
    /// Returns `true` if the event was consumed.
    pub fn on_key_down(&mut self, stream_owner: Uid, e: &KeyDownEvent, cx: &mut App) -> bool {
        let ks = &e.keystroke;
        if self.text_draft.is_some() {
            match ks.key.as_str() {
                "enter" => {
                    self.commit_text_draft(stream_owner, cx);
                    return true;
                }
                "escape" => {
                    self.text_draft = None;
                    return true;
                }
                "backspace" => {
                    if let Some(draft) = self.text_draft.as_mut() {
                        draft.text.pop();
                    }
                    return true;
                }
                _ => {
                    if !ks.modifiers.control && !ks.modifiers.platform && !ks.modifiers.alt
                        && let Some(ch) = ks.key_char.as_deref()
                        && !ch.is_empty()
                        && ch.chars().all(|c| !c.is_control())
                        && let Some(draft) = self.text_draft.as_mut()
                        && draft.text.len() + ch.len() <= MAX_TEXT_BYTES
                    {
                        draft.text.push_str(ch);
                    }
                    return true;
                }
            }
        }

        if ks.key == "space" {
            self.space_held = true;
            return true;
        }

        let model = Model::global(cx).clone();
        if (ks.modifiers.control || ks.modifiers.platform) && ks.key.eq_ignore_ascii_case("z") {
            let me = model.auth.read(cx).uid;
            let removed = model
                .live
                .voice
                .annotations
                .update(cx, |a, cx| a.undo_last_by(stream_owner, me, cx));
            if let Some(id) = removed {
                actions::annotations::send_annotation(stream_owner, &AnnotationMsg::RemoveItem { id }, cx);
            }
            return true;
        }

        if ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt {
            return false;
        }

        match ks.key.as_str() {
            "1" => {
                model.live.voice.annotations.update(cx, |a, cx| a.set_tool(AnnotationTool::Laser, cx));
                true
            }
            "2" => {
                model.live.voice.annotations.update(cx, |a, cx| a.set_tool(AnnotationTool::Pen, cx));
                true
            }
            "3" => {
                model.live.voice.annotations.update(cx, |a, cx| a.set_tool(AnnotationTool::Arrow, cx));
                true
            }
            "4" => {
                model.live.voice.annotations.update(cx, |a, cx| a.set_tool(AnnotationTool::Box, cx));
                true
            }
            "5" => {
                model.live.voice.annotations.update(cx, |a, cx| a.set_tool(AnnotationTool::Text, cx));
                true
            }
            "p" => {
                model.live.voice.annotations.update(cx, |a, cx| a.toggle_pinned(cx));
                true
            }
            "escape" => {
                self.cancel_active(Some(stream_owner), cx);
                model.live.voice.annotations.update(cx, |a, cx| a.set_active(false, cx));
                true
            }
            _ => false,
        }
    }
}

#[derive(Clone)]
struct PaintedLaser {
    color: Hsla,
    name: SharedString,
    /// `(viewport_x, viewport_y, alpha)` oldest → newest.
    points: Vec<(f32, f32, f32)>,
}

/// Outcome of rendering the streamer's full-frame desktop annotation canvas.
pub struct DesktopAnnotationFrame {
    /// Rendered transparent overlay element (`None` when hidden or empty).
    pub element: Option<AnyElement>,
    /// `true` when pruning expired lasers/strokes on this frame just emptied the
    /// stream board, signaling the desktop overlay to notify `OverlayManager`
    /// (via `window.defer`) for immediate zero-idle teardown.
    pub became_empty: bool,
}

/// Frame-pinned GPUI overlay rendering all annotations (pen, arrows, boxes,
/// laser comet trails + name chips, text callouts, and any active text draft)
/// aligned pixel-accurately through `StreamZoom`.
#[allow(clippy::too_many_arguments)]
pub fn render_annotation_layer(
    stream_owner: Uid,
    viewport: (f32, f32),
    picture: (u32, u32),
    zoom: &StreamZoom,
    draft: Option<&TextDraft>,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let frame = render_annotation_canvas(
        stream_owner,
        viewport,
        |u, v| zoom.frame_point_to_viewport(u, v, viewport, picture),
        draft,
        cx,
    );
    if frame.became_empty {
        let annotations = Model::global(cx).live.voice.annotations.clone();
        window.defer(cx, move |_, cx| {
            annotations.update(cx, |_, cx| cx.notify());
        });
    }
    frame.element
}

/// Full-frame transparent desktop annotation canvas for the streamer's native
/// click-through overlay (`decibell-overlay`). Normalized `[0, 1]` stream
/// coordinates map directly across `viewport` (`(width, height)` in logical px).
pub fn render_desktop_annotation_layer(
    stream_owner: Uid,
    viewport: (f32, f32),
    cx: &mut App,
) -> DesktopAnnotationFrame {
    let (vw, vh) = viewport;
    render_annotation_canvas(
        stream_owner,
        viewport,
        move |u, v| (u * vw, v * vh),
        None,
        cx,
    )
}

fn render_annotation_canvas(
    stream_owner: Uid,
    viewport: (f32, f32),
    map_point: impl Fn(f32, f32) -> (f32, f32),
    draft: Option<&TextDraft>,
    cx: &mut App,
) -> DesktopAnnotationFrame {
    let model = Model::global(cx).clone();
    let now = Instant::now();
    let was_non_empty = model
        .live
        .voice
        .annotations
        .read(cx)
        .board(stream_owner)
        .is_some_and(|b| !b.is_empty());
    // Prune any expired items/trails before reading snapshot.
    let pruned = model
        .live
        .voice
        .annotations
        .update(cx, |a, _| a.prune(stream_owner, now));
    let is_now_empty = model
        .live
        .voice
        .annotations
        .read(cx)
        .board(stream_owner)
        .is_none_or(|b| b.is_empty());
    let became_empty = was_non_empty && pruned && is_now_empty;

    let hidden = model
        .live
        .voice
        .annotations
        .read(cx)
        .is_hidden_locally(stream_owner);
    if hidden && draft.is_none() {
        return DesktopAnnotationFrame {
            element: None,
            became_empty,
        };
    }

    let mut canvas_strokes: Vec<(Hsla, f32, StrokeKind, Vec<(f32, f32)>)> = Vec::new();
    let mut text_pills: Vec<(f32, f32, Hsla, f32, String)> = Vec::new();
    let (lasers, animating) = {
        let ann = model.live.voice.annotations.read(cx);
        match ann.board(stream_owner) {
            Some(board) if !hidden => {
                let server = model.live.voice.session.read(cx).server;
                // Map directly from `board.items` without cloning an intermediate `Vec<PaintedItem>`.
                for it in &board.items {
                    let op = it.opacity(now);
                    if op <= 0.001 {
                        continue;
                    }
                    let color = palette_color(it.color);
                    match &it.shape {
                        AnnotationShape::Stroke { kind, points } => {
                            let mapped: Vec<(f32, f32)> =
                                points.iter().map(|&(u, v)| map_point(u, v)).collect();
                            canvas_strokes.push((color, op, *kind, mapped));
                        }
                        AnnotationShape::Text { u, v, text } => {
                            let (x, y) = map_point(*u, *v);
                            text_pills.push((x, y, color, op, text.clone()));
                        }
                    }
                }
                let lasers: Vec<PaintedLaser> = board
                    .lasers
                    .iter()
                    .filter_map(|(&uid, trail)| {
                        let holding = trail.ended_at.is_none();
                        let last_idx = trail.points.len().saturating_sub(1);
                        let pts: Vec<(f32, f32, f32)> = trail
                            .points
                            .iter()
                            .enumerate()
                            .filter_map(|(idx, &(u, v, ts))| {
                                let elapsed = now.saturating_duration_since(ts);
                                let age = elapsed.as_secs_f32();
                                let ttl = LASER_TTL.as_secs_f32();
                                if holding && idx == last_idx && elapsed < LASER_HOLD_TIMEOUT {
                                    let (x, y) = map_point(u, v);
                                    return Some((x, y, 1.0));
                                }
                                if age >= ttl {
                                    return None;
                                }
                                let (x, y) = map_point(u, v);
                                Some((x, y, (1.0 - age / ttl).clamp(0.0, 1.0)))
                            })
                            .collect();
                        if pts.is_empty() {
                            return None;
                        }
                        let raw_name = user_name(uid, &"Viewer".into(), cx);
                        let shown = display_name(server, uid, &raw_name, cx);
                        Some(PaintedLaser {
                            color: palette_color(trail.color),
                            name: shown,
                            points: pts,
                        })
                    })
                    .collect();
                (lasers, board.needs_vsync(now))
            }
            _ => (Vec::new(), false),
        }
    };

    if canvas_strokes.is_empty() && text_pills.is_empty() && lasers.is_empty() && draft.is_none() {
        return DesktopAnnotationFrame {
            element: None,
            became_empty,
        };
    }

    let laser_pills: Vec<(f32, f32, Hsla, f32, SharedString)> = lasers
        .iter()
        .filter_map(|l| {
            let &(x, y, a) = l.points.last()?;
            Some((x, y, l.color, a, l.name.clone()))
        })
        .collect();

    let draft_pill = draft.map(|d| {
        let (x, y) = map_point(d.u, d.v);
        (x, y, palette_color(d.color), d.text.clone())
    });

    let vector_canvas = canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let origin = bounds.origin;
            let at = |x: f32, y: f32| point(origin.x + px(x), origin.y + px(y));

            for (color, opacity, kind, pts) in &canvas_strokes {
                let ink = color.opacity(*opacity);
                let halo = black(0.55 * *opacity);
                match kind {
                    StrokeKind::Pen => {
                        if pts.len() < 2 {
                            continue;
                        }
                        for (w, col) in [(5.0, halo), (2.8, ink)] {
                            let mut pb = PathBuilder::stroke(px(w));
                            pb.move_to(at(pts[0].0, pts[0].1));
                            for &(x, y) in &pts[1..] {
                                pb.line_to(at(x, y));
                            }
                            if let Ok(path) = pb.build() {
                                window.paint_path(path, col);
                            }
                        }
                    }
                    StrokeKind::Arrow => {
                        if pts.len() < 2 {
                            continue;
                        }
                        let (x0, y0) = pts[0];
                        let (x1, y1) = pts[pts.len() - 1];
                        let dx = x1 - x0;
                        let dy = y1 - y0;
                        let len = (dx * dx + dy * dy).sqrt();
                        if len < 3.0 {
                            continue;
                        }
                        let ux = dx / len;
                        let uy = dy / len;
                        let head = 13.0_f32.min(len * 0.45);
                        let wing = head * 0.55;
                        let bx = x1 - ux * head;
                        let by = y1 - uy * head;
                        let px_v = -uy * wing;
                        let py_v = ux * wing;

                        for (w, col) in [(5.0, halo), (2.8, ink)] {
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
                        if pts.len() < 2 {
                            continue;
                        }
                        let (x0, y0) = pts[0];
                        let (x1, y1) = pts[pts.len() - 1];
                        let left = x0.min(x1);
                        let top = y0.min(y1);
                        let w = (x1 - x0).abs();
                        let h = (y1 - y0).abs();
                        if w < 2.0 || h < 2.0 {
                            continue;
                        }
                        let rect = Bounds::new(at(left, top), size(px(w), px(h)));
                        // Soft translucent fill + crisp colored border.
                        window.paint_quad(quad(
                            rect,
                            Corners::all(px(5.)),
                            color.opacity(0.12 * *opacity),
                            Edges::all(px(2.5)),
                            ink,
                            BorderStyle::Solid,
                        ));
                    }
                }
            }

            // Laser comet trails (batched into at most 6 tapered opacity/width buckets
            // instead of 119 separate PathBuilder draw calls per laser) + glowing dot.
            const LASER_BUCKETS: usize = 6;
            for laser in &lasers {
                if laser.points.len() >= 2 {
                    let mut i = 0usize;
                    while i + 1 < laser.points.len() {
                        let a_mid = (laser.points[i].2 + laser.points[i + 1].2) * 0.5;
                        let bucket = ((a_mid * LASER_BUCKETS as f32).floor() as usize)
                            .min(LASER_BUCKETS - 1);
                        let bucket_alpha = (bucket as f32 + 0.5) / LASER_BUCKETS as f32;
                        let width = 1.5 + 3.5 * bucket_alpha;
                        let mut pb = PathBuilder::stroke(px(width));
                        pb.move_to(at(laser.points[i].0, laser.points[i].1));
                        while i + 1 < laser.points.len() {
                            let seg_a = (laser.points[i].2 + laser.points[i + 1].2) * 0.5;
                            let seg_b = ((seg_a * LASER_BUCKETS as f32).floor() as usize)
                                .min(LASER_BUCKETS - 1);
                            if seg_b != bucket {
                                break;
                            }
                            pb.line_to(at(laser.points[i + 1].0, laser.points[i + 1].1));
                            i += 1;
                        }
                        if let Ok(path) = pb.build() {
                            window.paint_path(path, laser.color.opacity(bucket_alpha * 0.85));
                        }
                    }
                }
                if let Some(&(x, y, alpha)) = laser.points.last() {
                    let outer_r = 9.0;
                    window.paint_quad(quad(
                        Bounds::new(at(x - outer_r, y - outer_r), size(px(outer_r * 2.), px(outer_r * 2.))),
                        Corners::all(px(outer_r)),
                        laser.color.opacity(0.32 * alpha),
                        Edges::default(),
                        transparent_black(),
                        BorderStyle::Solid,
                    ));
                    let inner_r = 4.5;
                    window.paint_quad(quad(
                        Bounds::new(at(x - inner_r, y - inner_r), size(px(inner_r * 2.), px(inner_r * 2.))),
                        Corners::all(px(inner_r)),
                        white(alpha),
                        Edges::all(px(2.)),
                        laser.color.opacity(alpha),
                        BorderStyle::Solid,
                    ));
                }
            }

            if animating {
                window.request_animation_frame();
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full();

    let (vw, vh) = viewport;
    let element = div()
        .absolute()
        .inset_0()
        .size_full()
        .overflow_hidden()
        .child(vector_canvas)
        .children(text_pills.into_iter().map(|(x, y, color, opacity, text)| {
            let left = x.clamp(8., (vw - 140.).max(8.));
            let top = y.clamp(8., (vh - 34.).max(8.));
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .max_w(px(240.))
                .rounded(px(6.))
                .border_1()
                .border_color(color.opacity(0.85))
                .bg(scrim::hud_bg())
                .px_2()
                .py_1()
                .opacity(opacity)
                .child(
                    Label::new(SharedString::from(text))
                        .font(FontRole::Meta)
                        .size(12.)
                        .weight(500.)
                        .color(white(0.96)),
                )
        }))
        .children(laser_pills.into_iter().map(|(x, y, color, alpha, name)| {
            let left = (x + 12.).clamp(6., (vw - 90.).max(6.));
            let top = (y + 10.).clamp(6., (vh - 24.).max(6.));
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .rounded(px(4.))
                .border_1()
                .border_color(color.opacity(0.7))
                .bg(black(0.75))
                .px_1p5()
                .py(px(1.))
                .opacity(alpha)
                .child(
                    Label::new(name)
                        .font(FontRole::Meta)
                        .size(10.)
                        .weight(600.)
                        .color(color),
                )
        }))
        .when_some(draft_pill, |this, (x, y, color, text)| {
            let left = x.clamp(8., (vw - 180.).max(8.));
            let top = y.clamp(8., (vh - 36.).max(8.));
            let empty = text.is_empty();
            let shown: SharedString = if empty {
                "Type a note… (Enter)".into()
            } else {
                format!("{text}▏").into()
            };
            this.child(
                div()
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .min_w(px(120.))
                    .max_w(px(260.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(color)
                    .bg(black(0.88))
                    .px_2()
                    .py_1()
                    .child(
                        Label::new(shown)
                            .font(FontRole::Meta)
                            .size(12.)
                            .weight(500.)
                            .color(if empty { white(0.5) } else { white(0.98) }),
                    ),
            )
        })
        .into_any_element();

    DesktopAnnotationFrame {
        element: Some(element),
        became_empty,
    }
}

/// Floating obsidian annotation toolbar (smoothly slides/fades above the bottom
/// dock while Annotate mode is ON and permitted for `stream_owner`).
pub fn render_annotation_toolbar(
    id_prefix: &'static str,
    stream_owner: Uid,
    own_stream: bool,
    bottom_inset: f32,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let model = Model::global(cx).clone();
    let me = model.auth.read(cx).uid;
    let permitted = can_annotate_focused(Some(stream_owner), cx);
    let (active, tool, pinned, color, hidden) = {
        let a = model.live.voice.annotations.read(cx);
        (
            a.active && permitted,
            a.tool,
            a.pinned,
            a.active_color(me),
            a.is_hidden_locally(stream_owner),
        )
    };
    let allow_viewers = model.settings.read(cx).get().allow_stream_annotations;

    let anim_key = format!("{id_prefix}-annotation-toolbar-anim");
    let t = motion::transition_flag(window, cx, anim_key, active, TOOLBAR_TRANSITION);
    if t <= 0.001 {
        return None;
    }

    let theme = cx.theme();
    let accent = theme.color_accent;
    let on_accent = theme.color_on_accent;
    let hover_bg = white(0.12);

    let tool_btn = |suffix: &'static str,
                    tip: &'static str,
                    icon: IconName,
                    selected: bool,
                    on_click: Box<dyn Fn(&mut App)>| {
        let id = SharedString::from(format!("{id_prefix}-ann-{suffix}"));
        div()
            .id(id)
            .flex()
            .flex_none()
            .size(px(28.))
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .bg(if selected { accent } else { transparent_black() })
            .when(!selected, |d| d.hover(move |s| s.bg(hover_bg)))
            .cursor_pointer()
            .tooltip(title_tooltip(tip))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_: &ClickEvent, _, cx| {
                cx.stop_propagation();
                on_click(cx);
            })
            .child(
                Icon::new(icon)
                    .size(px(15.))
                    .color(if selected { on_accent } else { white(0.88) }),
            )
    };

    let sep = || div().mx_0p5().h(px(18.)).w(px(1.)).flex_none().bg(white(0.14));

    let swatches = (0..PALETTE_LEN as u8).map(|idx| {
        let selected = idx == color;
        let sw_color = palette_color(idx);
        let id = SharedString::from(format!("{id_prefix}-ann-color-{idx}"));
        div()
            .id(id)
            .flex()
            .flex_none()
            .size(px(20.))
            .items_center()
            .justify_center()
            .rounded_full()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_: &ClickEvent, _, cx| {
                cx.stop_propagation();
                let ann = Model::global(cx).live.voice.annotations.clone();
                ann.update(cx, |a, cx| a.set_color(idx, cx));
            })
            .child(
                div()
                    .size(px(if selected { 14. } else { 11. }))
                    .rounded_full()
                    .bg(sw_color)
                    .when(selected, |d| d.border_2().border_color(white(0.96))),
            )
    });

    let y_offset = (1.0 - t) * 10.0;
    Some(
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(bottom_inset + 8. - y_offset))
            .flex()
            .justify_center()
            .opacity(t)
            .child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-annotation-toolbar")))
                    .occlude()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded(px(9.))
                    .border_1()
                    .border_color(scrim::hud_border())
                    .bg(scrim::hud_bg())
                    .px_2()
                    .py_1()
                    .shadow(theme.shadow_float.clone())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(tool_btn(
                        "laser",
                        "Laser pointer (1)",
                        IconName::SettingsPointer,
                        tool == AnnotationTool::Laser,
                        Box::new(|cx| {
                            let ann = Model::global(cx).live.voice.annotations.clone();
                            ann.update(cx, |a, cx| a.set_tool(AnnotationTool::Laser, cx));
                        }),
                    ))
                    .child(tool_btn(
                        "pen",
                        "Pen (2)",
                        IconName::SettingsPencil,
                        tool == AnnotationTool::Pen,
                        Box::new(|cx| {
                            let ann = Model::global(cx).live.voice.annotations.clone();
                            ann.update(cx, |a, cx| a.set_tool(AnnotationTool::Pen, cx));
                        }),
                    ))
                    .child(tool_btn(
                        "arrow",
                        "Arrow (3)",
                        IconName::StageArrowUpRight,
                        tool == AnnotationTool::Arrow,
                        Box::new(|cx| {
                            let ann = Model::global(cx).live.voice.annotations.clone();
                            ann.update(cx, |a, cx| a.set_tool(AnnotationTool::Arrow, cx));
                        }),
                    ))
                    .child(tool_btn(
                        "box",
                        "Highlight box (4)",
                        IconName::StageSquare,
                        tool == AnnotationTool::Box,
                        Box::new(|cx| {
                            let ann = Model::global(cx).live.voice.annotations.clone();
                            ann.update(cx, |a, cx| a.set_tool(AnnotationTool::Box, cx));
                        }),
                    ))
                    .child(tool_btn(
                        "text",
                        "Text callout (5)",
                        IconName::SettingsText,
                        tool == AnnotationTool::Text,
                        Box::new(|cx| {
                            let ann = Model::global(cx).live.voice.annotations.clone();
                            ann.update(cx, |a, cx| a.set_tool(AnnotationTool::Text, cx));
                        }),
                    ))
                    .child(sep())
                    .child(tool_btn(
                        "pin",
                        if pinned {
                            "Pinned — stays until cleared (P)"
                        } else {
                            "Auto-fade after 6s — click to pin (P)"
                        },
                        IconName::ChatPin,
                        pinned,
                        Box::new(|cx| {
                            let ann = Model::global(cx).live.voice.annotations.clone();
                            ann.update(cx, |a, cx| a.toggle_pinned(cx));
                        }),
                    ))
                    .child(div().flex().items_center().gap_0p5().px_0p5().children(swatches))
                    .child(sep())
                    .child(tool_btn(
                        "undo",
                        "Undo (Ctrl+Z)",
                        IconName::StageUndo,
                        false,
                        Box::new(move |cx| {
                            let model = Model::global(cx).clone();
                            let me = model.auth.read(cx).uid;
                            let removed = model
                                .live
                                .voice
                                .annotations
                                .update(cx, |a, cx| a.undo_last_by(stream_owner, me, cx));
                            if let Some(id) = removed {
                                actions::annotations::send_annotation(
                                    stream_owner,
                                    &AnnotationMsg::RemoveItem { id },
                                    cx,
                                );
                            }
                        }),
                    ))
                    .child(tool_btn(
                        "clear",
                        if own_stream {
                            "Clear all annotations"
                        } else {
                            "Clear my annotations"
                        },
                        IconName::SettingsTrash,
                        false,
                        Box::new(move |cx| {
                            let model = Model::global(cx).clone();
                            let me = model.auth.read(cx).uid;
                            let focused = model.live.voice.watching.read(cx).focused;
                            let msg = if own_stream {
                                AnnotationMsg::ClearAll
                            } else {
                                AnnotationMsg::ClearUser { target_uid: me }
                            };
                            model.live.voice.annotations.update(cx, |a, cx| {
                                a.apply(stream_owner, me, &msg, Instant::now(), focused, cx);
                            });
                            actions::annotations::send_annotation(stream_owner, &msg, cx);
                        }),
                    ))
                    .child(tool_btn(
                        "hide",
                        if hidden {
                            "Show annotations"
                        } else {
                            "Hide annotations locally"
                        },
                        if hidden { IconName::StageEyeOff } else { IconName::StageEye },
                        hidden,
                        Box::new(move |cx| {
                            let ann = Model::global(cx).live.voice.annotations.clone();
                            ann.update(cx, |a, cx| a.toggle_hidden(stream_owner, cx));
                        }),
                    ))
                    .when(own_stream, |this| {
                        this.child(sep()).child(tool_btn(
                            "host-policy",
                            if allow_viewers {
                                "Viewer annotations allowed — click to pause viewers"
                            } else {
                                "Viewer annotations paused — click to allow viewers"
                            },
                            if allow_viewers {
                                IconName::SettingsLockOpen
                            } else {
                                IconName::SettingsLock
                            },
                            !allow_viewers,
                            Box::new(move |cx| {
                                actions::annotations::set_allow_annotations(!allow_viewers, cx);
                            }),
                        ))
                    }),
            )
            .into_any_element(),
    )
}
