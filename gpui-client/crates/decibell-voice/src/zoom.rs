//! Focused stream zoom, click-and-drag panning, and animated bottom-right minimap.
//!
//! Shared by both community voice (`FocusView`) and DM calls (`CallStage`).
//! Zero idle CPU: frames are requested only while a zoom tween or the minimap's entrance/exit
//! transition is actively running.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use decibell_ui::motion::{self, CubicBezier, Transition};
use decibell_ui::{ActiveTheme as _, Label, title_tooltip};
use decibell_video::{Fit, VideoView, Viewer};
use gpui::{
    AnyElement, App, Bounds, Corners, DispatchPhase, Edges, Hsla, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollDelta, ScrollEvent, SharedString, Window,
    canvas, div, fill, point, prelude::*, px, quad, size, transparent_black,
};

use crate::scrim::white;

/// Minimum and maximum stream zoom factors (`1.0×` to `5.0×`).
pub const MIN_SCALE: f32 = 1.0;
pub const MAX_SCALE: f32 = 5.0;

/// Threshold above `1.0` where a stream is considered zoomed in.
const ZOOM_EPS: f32 = 0.005;

/// Smooth ease-out curve for discrete scroll wheel zoom steps and reset transitions.
const ZOOM_EASE: CubicBezier = CubicBezier::new(0.16, 1.0, 0.3, 1.0);
const WHEEL_TWEEN: Duration = Duration::from_millis(120);
const RESET_TWEEN: Duration = Duration::from_millis(200);

/// Smooth entrance & exit transitions for the bottom-right minimap.
/// Separate curves prevent a lingering ease-out tail on exit while keeping entrance snappy.
const MINIMAP_ENTER: Transition = Transition::new(220, CubicBezier::new(0.16, 1.0, 0.3, 1.0));
const MINIMAP_EXIT: Transition = Transition::new(190, CubicBezier::new(0.4, 0.0, 0.2, 1.0));

/// Maximum dimensions of the minimap's live stream preview (aspect-matched to the stream).
const MINIMAP_MAX_W: f32 = 184.;
const MINIMAP_MAX_H: f32 = 112.;

#[derive(Clone, Copy, Debug)]
struct ZoomTween {
    from_scale: f32,
    from_cx: f32,
    from_cy: f32,
    to_scale: f32,
    to_cx: f32,
    to_cy: f32,
    started: Instant,
    duration: Duration,
}

#[derive(Clone, Copy, Debug)]
struct PanDrag {
    last: Point<Pixels>,
    moved: bool,
}

#[derive(Clone, Copy, Debug)]
struct MinimapDrag {
    size: (f32, f32),
}

/// Evaluated zoom transform for the current frame.
#[derive(Clone, Copy, Debug)]
pub struct ZoomFrame {
    pub scale: f32,
    pub cx: f32,
    pub cy: f32,
}

impl ZoomFrame {
    pub fn is_zoomed(&self) -> bool {
        self.scale > MIN_SCALE + ZOOM_EPS
    }
}

/// Interactive zoom & pan controller for a focused stream view.
pub struct StreamZoom {
    scale: f32,
    cx: f32,
    cy: f32,
    tween: Option<ZoomTween>,
    pan_drag: Option<PanDrag>,
    minimap_drag: Option<MinimapDrag>,
    minimap_origin: Rc<Cell<Option<Point<Pixels>>>>,
    /// Suppresses the click that fires immediately after finishing a pan drag.
    suppress_next_click: bool,
    /// Cached viewport & picture dimensions from the latest layout/render for window-level drags.
    last_viewport: (f32, f32),
    last_picture: (u32, u32),
}

impl Default for StreamZoom {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamZoom {
    pub fn new() -> Self {
        Self {
            scale: MIN_SCALE,
            cx: 0.5,
            cy: 0.5,
            tween: None,
            pan_drag: None,
            minimap_drag: None,
            minimap_origin: Rc::new(Cell::new(None)),
            suppress_next_click: false,
            last_viewport: (0., 0.),
            last_picture: (16, 9),
        }
    }

    /// Immediately resets zoom and cancels any in-flight drag or tween (e.g., stream change or takeover).
    pub fn reset_immediate(&mut self) {
        self.scale = MIN_SCALE;
        self.cx = 0.5;
        self.cy = 0.5;
        self.tween = None;
        self.pan_drag = None;
        self.minimap_drag = None;
        self.suppress_next_click = false;
    }

    /// Smoothly animates zoom back to `1.0×` (or snaps immediately under reduced motion).
    pub fn reset_animated(&mut self, reduce_motion: bool) -> bool {
        self.pan_drag = None;
        self.minimap_drag = None;
        if !self.is_zoomed() {
            return false;
        }
        let now = Instant::now();
        let cur = self.eval_at(now);
        self.scale = cur.scale;
        self.cx = cur.cx;
        self.cy = cur.cy;
        if reduce_motion {
            self.reset_immediate();
        } else {
            self.tween = Some(ZoomTween {
                from_scale: cur.scale,
                from_cx: cur.cx,
                from_cy: cur.cy,
                to_scale: MIN_SCALE,
                to_cx: 0.5,
                to_cy: 0.5,
                started: now,
                duration: RESET_TWEEN,
            });
        }
        true
    }

    /// Target zoom scale (after any active tween settles).
    pub fn target_scale(&self) -> f32 {
        self.tween.map_or(self.scale, |tw| tw.to_scale)
    }

    /// Whether the stream is currently zoomed (or actively zooming into a zoomed state).
    pub fn is_zoomed(&self) -> bool {
        self.target_scale() > MIN_SCALE + ZOOM_EPS || self.scale > MIN_SCALE + ZOOM_EPS
    }

    /// Whether the minimap wants to be visible (starts animating out the moment target reaches 1.0×).
    pub fn wants_minimap(&self) -> bool {
        self.target_scale() > MIN_SCALE + ZOOM_EPS
    }

    /// Whether the user is actively dragging the zoomed video or the minimap viewport.
    pub fn is_dragging(&self) -> bool {
        self.pan_drag.is_some() || self.minimap_drag.is_some()
    }

    /// Consumes the one-shot click suppression set when releasing a pan drag.
    pub fn take_drag_click_suppressed(&mut self) -> bool {
        std::mem::take(&mut self.suppress_next_click)
    }

    /// Maps a window pointer position into normalized `[0.0, 1.0]` decoded video
    /// frame coordinates `(u, v)`, accounting for letterboxing and active zoom/pan.
    /// Returns `None` when the pointer lies outside the displayed video picture.
    pub fn pointer_to_frame(
        &self,
        pos: Point<Pixels>,
        bounds: Bounds<Pixels>,
        picture: (u32, u32),
    ) -> Option<(f32, f32)> {
        let (u, v) = self.pointer_to_frame_unclamped(pos, bounds, picture)?;
        if (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v) {
            Some((u, v))
        } else {
            None
        }
    }

    /// Like [`Self::pointer_to_frame`], but clamps `(u, v)` to `[0.0, 1.0]` so
    /// active click-and-drag gestures (such as stream annotations) stay smooth
    /// when the cursor reaches or passes the edge of the displayed video frame.
    pub fn pointer_to_frame_clamped(
        &self,
        pos: Point<Pixels>,
        bounds: Bounds<Pixels>,
        picture: (u32, u32),
    ) -> Option<(f32, f32)> {
        let (u, v) = self.pointer_to_frame_unclamped(pos, bounds, picture)?;
        Some((u.clamp(0.0, 1.0), v.clamp(0.0, 1.0)))
    }

    fn pointer_to_frame_unclamped(
        &self,
        pos: Point<Pixels>,
        bounds: Bounds<Pixels>,
        picture: (u32, u32),
    ) -> Option<(f32, f32)> {
        let vw = f32::from(bounds.size.width);
        let vh = f32::from(bounds.size.height);
        if vw <= 1. || vh <= 1. || picture.0 == 0 || picture.1 == 0 {
            return None;
        }
        let frame = self.eval_at(Instant::now());
        let (cx, cy) = clamp_center(frame.scale, frame.cx, frame.cy, (vw, vh), picture);
        let (fw, fh) = fitted_picture((vw, vh), picture);
        let pw = (fw * frame.scale).max(1.);
        let ph = (fh * frame.scale).max(1.);
        let mx = f32::from(pos.x - bounds.origin.x);
        let my = f32::from(pos.y - bounds.origin.y);
        let left = vw * 0.5 - cx * pw;
        let top = vh * 0.5 - cy * ph;
        Some(((mx - left) / pw, (my - top) / ph))
    }

    /// Maps a single normalized `[0.0, 1.0]` video frame point `(u, v)` back into
    /// viewport pixel coordinates `(x, y)` for pinning live stream annotations.
    pub fn frame_point_to_viewport(
        &self,
        u: f32,
        v: f32,
        viewport: (f32, f32),
        picture: (u32, u32),
    ) -> (f32, f32) {
        let (vw, vh) = viewport;
        if vw <= 1. || vh <= 1. || picture.0 == 0 || picture.1 == 0 {
            return (0., 0.);
        }
        let frame = self.eval_at(Instant::now());
        let (cx, cy) = clamp_center(frame.scale, frame.cx, frame.cy, (vw, vh), picture);
        let (fw, fh) = fitted_picture((vw, vh), picture);
        let pw = (fw * frame.scale).max(1.);
        let ph = (fh * frame.scale).max(1.);
        let left = vw * 0.5 - cx * pw;
        let top = vh * 0.5 - cy * ph;
        (left + u * pw, top + v * ph)
    }

    /// Maps a normalized `[0.0, 1.0]` video frame rectangle back into viewport
    /// pixel coordinates `(left, top, width, height)` for anchoring plugin tooltips.
    pub fn frame_rect_to_viewport(
        &self,
        rect: decibell_plugins::NormalizedRect,
        viewport: (f32, f32),
        picture: (u32, u32),
    ) -> (f32, f32, f32, f32) {
        let (vw, vh) = viewport;
        if vw <= 1. || vh <= 1. || picture.0 == 0 || picture.1 == 0 {
            return (0., 0., 0., 0.);
        }
        let frame = self.eval_at(Instant::now());
        let (cx, cy) = clamp_center(frame.scale, frame.cx, frame.cy, (vw, vh), picture);
        let (fw, fh) = fitted_picture((vw, vh), picture);
        let pw = (fw * frame.scale).max(1.);
        let ph = (fh * frame.scale).max(1.);
        let left = vw * 0.5 - cx * pw;
        let top = vh * 0.5 - cy * ph;
        (left + rect.x * pw, top + rect.y * ph, rect.w * pw, rect.h * ph)
    }

    fn eval_at(&self, now: Instant) -> ZoomFrame {
        let Some(tw) = self.tween else {
            return ZoomFrame { scale: self.scale, cx: self.cx, cy: self.cy };
        };
        let raw = if tw.duration.is_zero() {
            1.0
        } else {
            (now.saturating_duration_since(tw.started).as_secs_f32() / tw.duration.as_secs_f32()).clamp(0.0, 1.0)
        };
        let e = ZOOM_EASE.y(raw as f64) as f32;
        ZoomFrame {
            scale: tw.from_scale + (tw.to_scale - tw.from_scale) * e,
            cx: tw.from_cx + (tw.to_cx - tw.from_cx) * e,
            cy: tw.from_cy + (tw.to_cy - tw.from_cy) * e,
        }
    }

    /// Advances any active zoom tween for this frame and records current viewport/picture sizes.
    pub fn sample(&mut self, viewport: (f32, f32), picture: (u32, u32), window: &Window) -> ZoomFrame {
        if viewport.0 > 1. && viewport.1 > 1. {
            self.last_viewport = viewport;
        }
        if picture.0 > 0 && picture.1 > 0 {
            self.last_picture = picture;
        }
        let now = Instant::now();
        let frame = self.eval_at(now);
        if let Some(tw) = self.tween {
            let done = tw.duration.is_zero() || now.saturating_duration_since(tw.started) >= tw.duration;
            if done {
                self.tween = None;
                if tw.to_scale <= MIN_SCALE + ZOOM_EPS {
                    self.scale = MIN_SCALE;
                    self.cx = 0.5;
                    self.cy = 0.5;
                } else {
                    let (cx, cy) = clamp_center(tw.to_scale, tw.to_cx, tw.to_cy, self.last_viewport, self.last_picture);
                    self.scale = tw.to_scale;
                    self.cx = cx;
                    self.cy = cy;
                }
                return ZoomFrame { scale: self.scale, cx: self.cx, cy: self.cy };
            } else {
                window.request_animation_frame();
            }
        } else if self.scale > MIN_SCALE + ZOOM_EPS && self.last_viewport.0 > 1. && self.last_viewport.1 > 1. {
            // Re-clamp on window resize or fullscreen toggle so no dead space appears.
            let (cx, cy) = clamp_center(self.scale, self.cx, self.cy, self.last_viewport, self.last_picture);
            self.cx = cx;
            self.cy = cy;
        }
        let (cx, cy) = clamp_center(frame.scale, frame.cx, frame.cy, self.last_viewport, self.last_picture);
        ZoomFrame { scale: frame.scale, cx, cy }
    }

    /// Handles a scroll wheel event over the focused stream area, zooming toward the cursor.
    /// Returns `true` if the zoom state changed (caller should notify & stop propagation).
    pub fn on_wheel(
        &mut self,
        event: &ScrollEvent,
        bounds: Bounds<Pixels>,
        picture: (u32, u32),
        reduce_motion: bool,
    ) -> bool {
        let dy = match event.delta {
            ScrollDelta::Lines(lines) => -lines.y * 48.,
            ScrollDelta::Pixels(p) => -f32::from(p.y),
        };
        if dy == 0. {
            return false;
        }
        let vw = f32::from(bounds.size.width);
        let vh = f32::from(bounds.size.height);
        if vw <= 1. || vh <= 1. {
            return false;
        }
        self.last_viewport = (vw, vh);
        if picture.0 > 0 && picture.1 > 0 {
            self.last_picture = picture;
        }

        let now = Instant::now();
        let cur = self.eval_at(now);
        // Base wheel zoom off the target scale when chaining rapid wheel notches so consecutive
        // clicks accumulate smoothly instead of fighting the previous tween.
        let (base_scale, base_cx, base_cy) = match self.tween {
            Some(tw) => (tw.to_scale, tw.to_cx, tw.to_cy),
            None => (cur.scale, cur.cx, cur.cy),
        };

        let factor = (-dy * if event.modifiers.control { 0.008 } else { 0.0024 }).exp().clamp(0.55, 1.85);
        let mut next_scale = (base_scale * factor).clamp(MIN_SCALE, MAX_SCALE);
        // Snap cleanly back to 1.0× when zooming out near the floor so users don't get stuck at 1.02×.
        if factor < 1.0 && next_scale < 1.04 {
            next_scale = MIN_SCALE;
        }
        if (next_scale - base_scale).abs() < 0.0005 && (next_scale - cur.scale).abs() < 0.0005 {
            return false;
        }

        let (next_cx, next_cy) = if next_scale <= MIN_SCALE + ZOOM_EPS {
            (0.5, 0.5)
        } else {
            let (fw, fh) = fitted_picture((vw, vh), self.last_picture);
            let old_pw = (fw * base_scale).max(1.);
            let old_ph = (fh * base_scale).max(1.);
            let new_pw = (fw * next_scale).max(1.);
            let new_ph = (fh * next_scale).max(1.);

            let mx = (f32::from(event.position.x - bounds.origin.x)).clamp(0., vw);
            let my = (f32::from(event.position.y - bounds.origin.y)).clamp(0., vh);

            let old_left = vw * 0.5 - base_cx * old_pw;
            let old_top = vh * 0.5 - base_cy * old_ph;
            let u = ((mx - old_left) / old_pw).clamp(0., 1.);
            let v = ((my - old_top) / old_ph).clamp(0., 1.);

            let raw_cx = u + (vw * 0.5 - mx) / new_pw;
            let raw_cy = v + (vh * 0.5 - my) / new_ph;
            clamp_center(next_scale, raw_cx, raw_cy, (vw, vh), self.last_picture)
        };

        let animate = !reduce_motion && dy.abs() >= 32.;
        if animate {
            self.scale = cur.scale;
            self.cx = cur.cx;
            self.cy = cur.cy;
            self.tween = Some(ZoomTween {
                from_scale: cur.scale,
                from_cx: cur.cx,
                from_cy: cur.cy,
                to_scale: next_scale,
                to_cx: next_cx,
                to_cy: next_cy,
                started: now,
                duration: WHEEL_TWEEN,
            });
        } else {
            self.tween = None;
            self.scale = next_scale;
            self.cx = next_cx;
            self.cy = next_cy;
        }
        true
    }

    /// Starts a click-and-drag pan on the zoomed stream video.
    pub fn begin_pan(&mut self, position: Point<Pixels>) -> bool {
        if !self.is_zoomed() {
            return false;
        }
        // Freeze any in-flight zoom tween at its current frame so dragging feels immediate 1:1.
        let cur = self.eval_at(Instant::now());
        self.scale = cur.scale;
        self.cx = cur.cx;
        self.cy = cur.cy;
        self.tween = None;
        self.pan_drag = Some(PanDrag { last: position, moved: false });
        true
    }

    /// Starts clicking/dragging inside the bottom-right minimap to jump/pan the zoomed viewport.
    pub fn begin_minimap(&mut self, position: Point<Pixels>, minimap_size: (f32, f32)) -> bool {
        if !self.is_zoomed() {
            return false;
        }
        let cur = self.eval_at(Instant::now());
        self.scale = cur.scale;
        self.cx = cur.cx;
        self.cy = cur.cy;
        self.tween = None;
        self.minimap_drag = Some(MinimapDrag { size: minimap_size });
        self.move_minimap(position, minimap_size);
        true
    }

    /// Handles window-level pointer motion while dragging the zoomed stream or minimap.
    pub fn on_drag_move(&mut self, position: Point<Pixels>) -> bool {
        if let Some(drag) = &mut self.pan_drag {
            let dx = f32::from(position.x - drag.last.x);
            let dy = f32::from(position.y - drag.last.y);
            if dx == 0. && dy == 0. {
                return false;
            }
            drag.last = position;
            if dx.abs() + dy.abs() > 0.5 {
                drag.moved = true;
            }
            let (fw, fh) = fitted_picture(self.last_viewport, self.last_picture);
            let pw = (fw * self.scale).max(1.);
            let ph = (fh * self.scale).max(1.);
            let (cx, cy) = clamp_center(
                self.scale,
                self.cx - dx / pw,
                self.cy - dy / ph,
                self.last_viewport,
                self.last_picture,
            );
            self.cx = cx;
            self.cy = cy;
            return true;
        }
        if let Some(md) = self.minimap_drag {
            self.move_minimap(position, md.size);
            return true;
        }
        false
    }

    /// Ends any active pan or minimap drag.
    pub fn end_drag(&mut self) -> bool {
        let mut ended = false;
        if let Some(drag) = self.pan_drag.take() {
            if drag.moved {
                self.suppress_next_click = true;
            }
            ended = true;
        }
        if self.minimap_drag.take().is_some() {
            ended = true;
        }
        ended
    }

    fn move_minimap(&mut self, position: Point<Pixels>, (mw, mh): (f32, f32)) {
        let Some(origin) = self.minimap_origin.get() else {
            return;
        };
        let u = (f32::from(position.x - origin.x) / mw.max(1.)).clamp(0., 1.);
        let v = (f32::from(position.y - origin.y) / mh.max(1.)).clamp(0., 1.);
        let (cx, cy) = clamp_center(self.scale, u, v, self.last_viewport, self.last_picture);
        self.cx = cx;
        self.cy = cy;
    }

    /// Computes the video surface rect `(left, top, width, height)` inside the `viewport` box.
    pub fn video_rect(&self, frame: ZoomFrame, viewport: (f32, f32), picture: (u32, u32)) -> (f32, f32, f32, f32) {
        let (vw, vh) = viewport;
        let (fw, fh) = fitted_picture(viewport, picture);
        let pw = fw * frame.scale;
        let ph = fh * frame.scale;
        let left = vw * 0.5 - frame.cx * pw;
        let top = vh * 0.5 - frame.cy * ph;
        (left, top, pw, ph)
    }

    /// Computes normalized visible bounds `[u0, v0, u1, v1]` in `0.0..=1.0` for the minimap reticle.
    pub fn visible_fraction(&self, frame: ZoomFrame, viewport: (f32, f32), picture: (u32, u32)) -> [f32; 4] {
        let (vw, vh) = viewport;
        if vw <= 1. || vh <= 1. {
            return [0., 0., 1., 1.];
        }
        let (fw, fh) = fitted_picture(viewport, picture);
        let pw = (fw * frame.scale).max(1.);
        let ph = (fh * frame.scale).max(1.);
        let vis_w = (vw / pw).min(1.0);
        let vis_h = (vh / ph).min(1.0);
        let u0 = (frame.cx - vis_w * 0.5).clamp(0., 1.);
        let v0 = (frame.cy - vis_h * 0.5).clamp(0., 1.);
        let u1 = (frame.cx + vis_w * 0.5).clamp(0., 1.);
        let v1 = (frame.cy + vis_h * 0.5).clamp(0., 1.);
        [u0, v0, u1, v1]
    }

    /// Builds the video element layer: normal full-box `VideoView` at `1.0×`, or scaled & panned
    /// `VideoView` clipped cleanly by the parent's `.overflow_hidden()` when zoomed in.
    pub fn video_element(
        &self,
        viewer: &Viewer,
        frame: ZoomFrame,
        default_fit: Fit,
        unzoomed_radius: Option<Pixels>,
        viewport: (f32, f32),
        picture: (u32, u32),
    ) -> AnyElement {
        if !frame.is_zoomed() || viewport.0 <= 1. || viewport.1 <= 1. {
            return div()
                .size_full()
                .child(VideoView::new(viewer).fit(default_fit).when_some(unzoomed_radius, |v, r| v.rounded(r)))
                .into_any_element();
        }
        let (left, top, pw, ph) = self.video_rect(frame, viewport, picture);
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(
                div()
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .w(px(pw))
                    .h(px(ph))
                    .child(VideoView::new(viewer).fit(Fit::Fill)),
            )
            .into_any_element()
    }

    /// Invisible 0×0 window-level mouse guard mounted only while actively panning or dragging the
    /// minimap, so pointer releases or motion outside the video box never stick.
    pub fn drag_guard(
        &self,
        on_move: impl Fn(Point<Pixels>, &mut Window, &mut App) + 'static,
        on_up: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Option<AnyElement> {
        self.is_dragging().then(|| {
            let on_move = Rc::new(on_move);
            let on_up = Rc::new(on_up);
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    window.set_window_cursor_style(gpui::CursorStyle::ClosedHand);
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

    /// Animated bottom-right minimap showing the full live stream and the currently zoomed region.
    /// Smoothly fades, slides up, and scales into place when zooming in, and animates out cleanly
    /// when returning to `1.0×`.
    #[allow(clippy::too_many_arguments)]
    pub fn minimap(
        &self,
        id_prefix: &'static str,
        viewer: &Viewer,
        frame: ZoomFrame,
        viewport: (f32, f32),
        picture: (u32, u32),
        bottom_inset: f32,
        right_inset: f32,
        window: &mut Window,
        cx: &mut App,
        on_minimap_down: impl Fn(Point<Pixels>, (f32, f32), &mut Window, &mut App) + 'static,
        on_reset: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Option<AnyElement> {
        let wants = self.wants_minimap();
        let anim_t = motion::transition_flag(
            window,
            cx,
            (id_prefix, 99usize),
            wants,
            if wants { MINIMAP_ENTER } else { MINIMAP_EXIT },
        );
        if anim_t <= 0.01 {
            return None;
        }
        let (pw, ph) = match picture {
            (w, h) if w > 0 && h > 0 => (w as f32, h as f32),
            _ => (16., 9.),
        };
        let k = (MINIMAP_MAX_W / pw).min(MINIMAP_MAX_H / ph);
        let base_w = (pw * k).round().max(64.);
        let base_h = (ph * k).round().max(40.);

        // `VideoView` paints a GPU `PaintSurface` which does not inherit GPUI element opacity.
        // To avoid an opaque video box snapping out at the end of exit, smoothly collapse the
        // entire card toward its bottom-right anchor (0 → full size) while dimming the video
        // surface with a dark curtain quad and fading the chrome/pill out before the frame shrinks.
        let full_pad = 5.;
        let full_w = base_w + full_pad * 2.;
        let full_h = base_h + full_pad * 2.;
        let card_w = (full_w * anim_t).round();
        let card_h = (full_h * anim_t).round();
        if card_w < 2. || card_h < 2. {
            return None;
        }
        let pad = (full_pad * anim_t).round();
        let inner_w = (card_w - pad * 2. - 2.).max(0.);
        let inner_h = (card_h - pad * 2. - 2.).max(0.);
        let card_radius = (9. * anim_t).clamp(2., 9.);
        let inner_radius = (5. * anim_t).clamp(1., 5.);
        let slide_y = 6. * (1. - anim_t);

        let frac = self.visible_fraction(frame, viewport, picture);
        let theme = cx.theme();
        let accent = theme.color_accent;
        let card_bg = gpui::hsla(225. / 360., 0.28, 0.04, 0.90);
        let card_border = white(0.14);
        let pill_bg = gpui::hsla(225. / 360., 0.28, 0.04, 0.86);
        let origin_cell = self.minimap_origin.clone();
        let zoom_label: SharedString = format!("{:.1}×", frame.scale.max(1.0)).into();
        let interactive = wants;
        let pill_alpha = ((anim_t - 0.45) / 0.55).clamp(0., 1.);
        let veil_alpha = (1. - anim_t).powf(1.35) * 0.92;

        let preview = div()
            .id((id_prefix, 1usize))
            .relative()
            .size_full()
            .rounded(px(inner_radius))
            .overflow_hidden()
            .when(interactive, |d| {
                if self.minimap_drag.is_some() { d.cursor_grabbing() } else { d.cursor_grab() }
            })
            .when(inner_w >= 2. && inner_h >= 2., |d| {
                d.child(VideoView::new(viewer).fit(Fit::Fill).rounded(px(inner_radius)))
            })
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        origin_cell.set(Some(bounds.origin));
                        let bw = f32::from(bounds.size.width);
                        let bh = f32::from(bounds.size.height);
                        if bw >= 16. && bh >= 12. {
                            let r = Bounds::new(
                                bounds.origin + point(px(frac[0] * bw), px(frac[1] * bh)),
                                size(
                                    px(((frac[2] - frac[0]) * bw).max(8.).min(bw)),
                                    px(((frac[3] - frac[1]) * bh).max(8.).min(bh)),
                                ),
                            );
                            // Dim everything outside the zoomed viewport region.
                            let dim = Hsla { h: 0., s: 0., l: 0., a: 0.54 * anim_t };
                            for b in [
                                Bounds::from_corners(bounds.origin, point(bounds.right(), r.top())),
                                Bounds::from_corners(point(bounds.left(), r.bottom()), bounds.bottom_right()),
                                Bounds::from_corners(point(bounds.left(), r.top()), point(r.left(), r.bottom())),
                                Bounds::from_corners(point(r.right(), r.top()), point(bounds.right(), r.bottom())),
                            ] {
                                if b.size.width > px(0.) && b.size.height > px(0.) {
                                    window.paint_quad(fill(b, dim));
                                }
                            }
                            // Crisp accent viewport reticle with subtle inner highlight.
                            window.paint_quad(quad(
                                r,
                                Corners::all(px(3.)),
                                transparent_black(),
                                Edges::all(px(1.5)),
                                accent.opacity(anim_t),
                                gpui::BorderStyle::default(),
                            ));
                        }
                        // Dark dissolve curtain over the opaque GPU video surface while entering/exiting.
                        if veil_alpha > 0.005 {
                            window.paint_quad(
                                fill(bounds, Hsla { h: 0., s: 0., l: 0.02, a: veil_alpha })
                                    .corner_radii(Corners::all(px(inner_radius))),
                            );
                        }
                    },
                )
                .absolute()
                .inset_0(),
            )
            .when(interactive, |d| {
                d.on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    on_minimap_down(e.position, (inner_w.max(1.), inner_h.max(1.)), window, cx);
                })
                .on_click(|_, _, cx| cx.stop_propagation())
            });

        // Subtle zoom factor chip (fades out cleanly before the card collapses smaller than the pill).
        let reset_pill = (pill_alpha > 0.01).then(|| {
            div()
                .id((id_prefix, 2usize))
                .absolute()
                .left(px(5.))
                .bottom(px(5.))
                .opacity(pill_alpha)
                .px(px(6.))
                .py(px(2.))
                .rounded(px(5.))
                .border_1()
                .border_color(white(0.14))
                .bg(pill_bg)
                .when(interactive, |d| {
                    d.cursor_pointer()
                        .hover(|s| s.bg(gpui::hsla(225. / 360., 0.24, 0.14, 0.94)))
                        .tooltip(title_tooltip("Reset zoom (double-click stream)"))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_reset(window, cx);
                        })
                })
                .child(Label::new(zoom_label).size(10.5).weight(600.).color(theme.color_text_bright).nowrap())
        });

        let card = div()
            .id((id_prefix, 0usize))
            .absolute()
            .right(px(right_inset))
            .bottom(px(bottom_inset - slide_y))
            .w(px(card_w))
            .h(px(card_h))
            .overflow_hidden()
            .opacity(anim_t.sqrt())
            .p(px(pad))
            .rounded(px(card_radius))
            .border_1()
            .border_color(card_border)
            .bg(card_bg)
            .shadow(theme.shadow_float.clone())
            .when(interactive, |d| {
                d.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
            })
            .child(div().relative().size_full().child(preview).children(reset_pill));

        Some(card.into_any_element())
    }
}

/// Fitted picture dimensions (`Fit::Contain`) inside `viewport`.
pub fn fitted_picture(viewport: (f32, f32), picture: (u32, u32)) -> (f32, f32) {
    let (vw, vh) = viewport;
    if vw <= 0. || vh <= 0. {
        return (1., 1.);
    }
    let (pw, ph) = match picture {
        (w, h) if w > 0 && h > 0 => (w as f32, h as f32),
        _ => (16., 9.),
    };
    let aspect = pw / ph;
    let box_aspect = vw / vh;
    if box_aspect > aspect {
        (vh * aspect, vh)
    } else {
        (vw, vw / aspect)
    }
}

/// Clamps normalized center `(cx, cy)` so the zoomed picture never exposes dead space beyond its edges.
pub fn clamp_center(scale: f32, cx: f32, cy: f32, viewport: (f32, f32), picture: (u32, u32)) -> (f32, f32) {
    let (vw, vh) = viewport;
    if vw <= 1. || vh <= 1. || scale <= MIN_SCALE + ZOOM_EPS {
        return (0.5, 0.5);
    }
    let (fw, fh) = fitted_picture(viewport, picture);
    let pw = (fw * scale).max(1.);
    let ph = (fh * scale).max(1.);
    let vis_w = (vw / pw).min(1.0);
    let vis_h = (vh / ph).min(1.0);
    let half_w = vis_w * 0.5;
    let half_h = vis_h * 0.5;
    (cx.clamp(half_w, 1.0 - half_w), cy.clamp(half_h, 1.0 - half_h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_keeps_picture_inside_edges() {
        // 16:9 picture in 16:9 viewport at 2× zoom: visible fraction is 0.5 on both axes,
        // so center must stay in [0.25, 0.75].
        let (cx, cy) = clamp_center(2.0, 0.0, 1.0, (1280., 720.), (1920, 1080));
        assert!((cx - 0.25).abs() < 1e-4);
        assert!((cy - 0.75).abs() < 1e-4);

        // At 1.0× zoom, center always locks to (0.5, 0.5).
        assert_eq!(clamp_center(1.0, 0.1, 0.9, (1280., 720.), (1920, 1080)), (0.5, 0.5));
    }

    #[test]
    fn visible_fraction_matches_zoom_and_center() {
        let zoom = StreamZoom::new();
        let frame = ZoomFrame { scale: 2.0, cx: 0.75, cy: 0.25 };
        let frac = zoom.visible_fraction(frame, (1280., 720.), (1920, 1080));
        assert!((frac[0] - 0.5).abs() < 1e-4);
        assert!((frac[1] - 0.0).abs() < 1e-4);
        assert!((frac[2] - 1.0).abs() < 1e-4);
        assert!((frac[3] - 0.5).abs() < 1e-4);
    }

    #[test]
    fn pointer_and_frame_rect_round_trip_zoomed_and_letterboxed() {
        let mut zoom = StreamZoom::new();
        let bounds = Bounds::new(point(px(100.), px(50.)), size(px(1280.), px(720.)));
        // 1.0× unzoomed 16:9 picture fills the viewport exactly.
        let center = zoom.pointer_to_frame(point(px(740.), px(410.)), bounds, (1920, 1080)).unwrap();
        assert!((center.0 - 0.5).abs() < 1e-4);
        assert!((center.1 - 0.5).abs() < 1e-4);

        // 21:9 picture inside 16:9 viewport: top/bottom letterbox bars return None.
        assert!(zoom.pointer_to_frame(point(px(740.), px(60.)), bounds, (2560, 1080)).is_none());

        // 2.0× zoom panned to top-left quadrant (cx=0.25, cy=0.25).
        zoom.scale = 2.0;
        zoom.cx = 0.25;
        zoom.cy = 0.25;
        let rect = decibell_plugins::NormalizedRect { x: 0.25, y: 0.25, w: 0.1, h: 0.1 };
        let (x, y, w, h) = zoom.frame_rect_to_viewport(rect, (1280., 720.), (1920, 1080));
        // Frame center (0.25, 0.25) maps to viewport center (640, 360).
        assert!((x - 640.).abs() < 1e-2);
        assert!((y - 360.).abs() < 1e-2);
        assert!((w - 256.).abs() < 1e-2);
        assert!((h - 144.).abs() < 1e-2);
        let back = zoom
            .pointer_to_frame(point(px(100. + x), px(50. + y)), bounds, (1920, 1080))
            .unwrap();
        assert!((back.0 - 0.25).abs() < 1e-4);
        assert!((back.1 - 0.25).abs() < 1e-4);
    }
}
