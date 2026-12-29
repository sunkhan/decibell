//! The floating pop-out player (`MiniStreamPlayer.tsx`): while a stream is loaded (`pip`), enabled
//! in Settings, and the person is in any view outside the voice view (or a DM call's own
//! conversation), the stream floats in a corner of the workspace.
//!
//! - Drag anywhere to move; a quick flick throws cleanly to any corner using time-based velocity
//!   (polling-rate independent) and momentum projection with a `dt`-integrated damped spring.
//! - Holding a drag briefly (~260 ms) fades in a subtle corner landing outline so deliberate drops
//!   are predictable while fast throws stay distraction-free.
//! - Resize from the sleek inward corner grip (16:9, 240–640 px wide); click to return to the
//!   stream; quick mute toggles stream audio; `×` dismisses the mini player until returning to and
//!   leaving the stream again.
//! - Positioned via `Placed(Placement::At)` (no `anchored()` `SwitchAnchor` edge-flip glitches),
//!   and frames are scheduled only while actively animating.

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use decibell_common::{NicknameWatch, UserAvatar, Watch, display_name, user_name};
use decibell_model::stores::layout::{PIP_WIDTH_MAX, PIP_WIDTH_MIN, PipCorner};
use decibell_model::stores::navigation::ActiveView;
use decibell_model::{Model, Uid, actions};
use decibell_ui::motion::{self, CubicBezier, Transition};
use decibell_ui::{
    ActiveTheme as _, ContextMenu, DismissEvent, Icon, IconName, Label, MenuEntry, MenuItem, Placed, Placement, Toast,
    Toasts, title_tooltip,
};
use decibell_video::{Fit, VideoView, Viewer};
use gpui::{
    AnyElement, Bounds, ClickEvent, Context, CursorStyle, DispatchPhase, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, SharedString, Task,
    Window, canvas, div, point, prelude::*, px, size,
};

use crate::scrim::{black, white};
use crate::state::VoiceUi;

const MARGIN: f32 = 16.;
const EDGE_CUSHION: f32 = 4.;
const ASPECT: f32 = 9. / 16.;
const CARD_RADIUS: f32 = 10.;

/// How far the pointer must move before a press counts as a drag (vs a click).
const DRAG_THRESHOLD: f32 = 4.;
/// Window of recent pointer samples used to compute true px/s throw velocity (immune to mouse
/// polling rate differences between 125 Hz, 500 Hz, and 1000 Hz mice).
const VELOCITY_WINDOW: Duration = Duration::from_millis(85);
/// If the pointer stopped moving for this long before release, treat release velocity as zero.
const VELOCITY_STALE: Duration = Duration::from_millis(65);
const MAX_THROW_SPEED: f32 = 3600.;
/// Momentum projection lookahead (seconds) when choosing the landing corner.
const THROW_LOOKAHEAD_SECS: f32 = 0.22;
/// Minimum throw speed (px/s) for a crisp directional flick to decisively override quadrant center.
const FLICK_SPEED_PX_S: f32 = 420.;
const FLICK_AXIS_SHARE: f32 = 0.35;

/// Frame-rate-independent damped harmonic spring (crisp settle with subtle organic overshoot).
const SPRING_STIFFNESS: f32 = 240.;
const SPRING_DAMPING: f32 = 23.;

/// Hold delay before revealing the subtle corner landing preview outline while dragging.
const GHOST_HOLD_DELAY: Duration = Duration::from_millis(260);
const GHOST_FADE: Transition = Transition::new(160, CubicBezier::new(0.16, 1.0, 0.3, 1.0));

const ENTRANCE: Duration = Duration::from_millis(340);
/// `cubic-bezier(0.34, 1.32, 0.64, 1)`: overshoots softly as the mini player shrinks in.
const ENTRANCE_EASE: CubicBezier = CubicBezier::new(0.34, 1.32, 0.64, 1.);

fn pill_bg() -> gpui::Hsla {
    gpui::hsla(225. / 360., 0.28, 0.04, 0.84)
}

fn pill_border() -> gpui::Hsla {
    white(0.13)
}

fn height_for(w: f32) -> f32 {
    (w * ASPECT).round()
}

/// The resting top-left of a corner (`cornerTopLeft`): `MARGIN` inside the workspace panel,
/// clamped so a small window can't push the box off screen.
fn corner_top_left(corner: PipCorner, w: f32, h: f32, panel: Bounds<Pixels>, window: Bounds<Pixels>) -> Point<f32> {
    let (top, left, right, bottom) =
        (f32::from(panel.top()), f32::from(panel.left()), f32::from(panel.right()), f32::from(panel.bottom()));
    let is_top = matches!(corner, PipCorner::TopLeft | PipCorner::TopRight);
    let is_left = matches!(corner, PipCorner::TopLeft | PipCorner::BottomLeft);
    let x = if is_left { left + MARGIN } else { right - w - MARGIN };
    let y = if is_top { top + MARGIN } else { bottom - h - MARGIN };
    let (wl, wt) = (f32::from(window.left()), f32::from(window.top()));
    let (ww, wh) = (f32::from(window.size.width), f32::from(window.size.height));
    point(x.min(wl + ww - w - MARGIN).max(wl + MARGIN), y.min(wt + wh - h - MARGIN).max(wt + MARGIN))
}

/// Keeps the mini player cushioned cleanly inside the visible window during drags and spring bounces.
fn clamp_to_window(pos: Point<f32>, w: f32, h: f32, window: Bounds<Pixels>) -> Point<f32> {
    let (wl, wt) = (f32::from(window.left()), f32::from(window.top()));
    let (ww, wh) = (f32::from(window.size.width), f32::from(window.size.height));
    let max_x = (wl + ww - w - EDGE_CUSHION).max(wl + EDGE_CUSHION);
    let max_y = (wt + wh - h - EDGE_CUSHION).max(wt + EDGE_CUSHION);
    point(pos.x.clamp(wl + EDGE_CUSHION, max_x), pos.y.clamp(wt + EDGE_CUSHION, max_y))
}

/// Chooses the destination corner from current box position, release velocity (px/s), and panel bounds.
fn pick_target_corner(pos: Point<f32>, w: f32, h: f32, vel: Point<f32>, panel: Bounds<Pixels>) -> PipCorner {
    let mid_x = f32::from(panel.left()) + f32::from(panel.size.width) * 0.5;
    let mid_y = f32::from(panel.top()) + f32::from(panel.size.height) * 0.5;
    let cx = pos.x + w * 0.5;
    let cy = pos.y + h * 0.5;

    let proj_x = cx + vel.x * THROW_LOOKAHEAD_SECS;
    let proj_y = cy + vel.y * THROW_LOOKAHEAD_SECS;

    let speed = vel.x.hypot(vel.y);
    let mut right = proj_x > mid_x;
    let mut bottom = proj_y > mid_y;
    if speed > FLICK_SPEED_PX_S {
        if vel.x.abs() > speed * FLICK_AXIS_SHARE {
            right = vel.x > 0.;
        }
        if vel.y.abs() > speed * FLICK_AXIS_SHARE {
            bottom = vel.y > 0.;
        }
    }
    match (bottom, right) {
        (false, false) => PipCorner::TopLeft,
        (false, true) => PipCorner::TopRight,
        (true, false) => PipCorner::BottomLeft,
        (true, true) => PipCorner::BottomRight,
    }
}

struct Drag {
    grab: Point<f32>,
    start: Point<f32>,
    pos: Point<f32>,
    samples: VecDeque<(Instant, Point<f32>)>,
    moved: bool,
    ghost_shown: bool,
}

impl Drag {
    fn new(grab: Point<f32>, start: Point<f32>, pos: Point<f32>) -> Self {
        let mut samples = VecDeque::with_capacity(20);
        samples.push_back((Instant::now(), pos));
        Self { grab, start, pos, samples, moved: false, ghost_shown: false }
    }

    fn record(&mut self, next: Point<f32>) {
        let now = Instant::now();
        self.pos = next;
        self.samples.push_back((now, next));
        while self.samples.len() > 2
            && let Some((t, _)) = self.samples.front()
            && now.saturating_duration_since(*t) > VELOCITY_WINDOW
        {
            self.samples.pop_front();
        }
        if self.samples.len() > 24 {
            self.samples.pop_front();
        }
    }

    /// Computes true release velocity in pixels/second over the recent `VELOCITY_WINDOW`.
    fn velocity(&self, now: Instant) -> Point<f32> {
        let Some(&(last_t, last_p)) = self.samples.back() else {
            return point(0., 0.);
        };
        if now.saturating_duration_since(last_t) > VELOCITY_STALE {
            return point(0., 0.);
        }
        let first = self
            .samples
            .iter()
            .find(|(t, _)| now.saturating_duration_since(*t) <= VELOCITY_WINDOW)
            .copied()
            .unwrap_or((last_t, last_p));
        let dt = last_t.saturating_duration_since(first.0).as_secs_f32();
        if dt < 0.004 {
            return point(0., 0.);
        }
        point(
            ((last_p.x - first.1.x) / dt).clamp(-MAX_THROW_SPEED, MAX_THROW_SPEED),
            ((last_p.y - first.1.y) / dt).clamp(-MAX_THROW_SPEED, MAX_THROW_SPEED),
        )
    }
}

struct Spring {
    pos: Point<f32>,
    /// Velocity in pixels/second.
    v: Point<f32>,
    target: PipCorner,
    last_tick: Instant,
}

struct Resize {
    width: f32,
}

pub struct MiniPlayer {
    viewer: Option<(Uid, Viewer)>,
    visible: bool,
    /// The main view's bounds (window coordinates), as last laid out.
    main: Rc<Cell<Bounds<Pixels>>>,
    drag: Option<Drag>,
    ghost_timer: Option<Task<()>>,
    spring: Option<Spring>,
    resize: Option<Resize>,
    entrance: Option<(Instant, Bounds<Pixels>)>,
    /// Right-click context menu anchor (window coordinates), when open.
    context_menu: Option<Point<Pixels>>,
    /// The streamer's nickname in the voice session's community (the label).
    nickname: NicknameWatch,
    _subs: Vec<gpui::Subscription>,
    _watch: Watch,
}

impl MiniPlayer {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let voice = model.live.voice.clone();
        let ui = VoiceUi::global(cx);
        let mut last_vol = ui.read(cx).stream_gain.volume;
        let mut last_dismissed = ui.read(cx).mini_dismissed;
        let subs = vec![
            cx.observe(&voice.watching, |this, _, cx| this.follow_now(cx)),
            cx.observe(&voice.streams, |this, _, cx| this.follow_now(cx)),
            cx.observe(&voice.session, |this, _, cx| this.follow_now(cx)),
            cx.observe(&model.nav, |this, _, cx| this.follow_now(cx)),
            cx.observe(&model.dm.list, |this, _, cx| this.follow_now(cx)),
            cx.observe(&model.settings, |this, _, cx| this.follow_now(cx)),
            cx.observe(&ui, move |this, ui, cx| {
                let (vol, dismissed) = {
                    let u = ui.read(cx);
                    (u.stream_gain.volume, u.mini_dismissed)
                };
                if dismissed != last_dismissed {
                    last_dismissed = dismissed;
                    this.follow_now(cx);
                }
                if vol != last_vol {
                    last_vol = vol;
                    if this.visible {
                        cx.notify();
                    }
                }
            }),
        ];
        let mut watch = Watch::new();
        watch
            // The panel's top edge (banners) and the corner / width.
            .store(&model.connections, cx)
            .event(&model.layout, cx, |_, _: &decibell_model::stores::layout::LayoutEvent| true)
            .people(cx, |this: &Self, uid| this.viewer.as_ref().is_some_and(|(u, _)| *u == uid))
            .event(&crate::video_events::StreamStates::global(cx), cx, |this: &mut Self, e: &crate::video_events::StreamStateChanged| {
                this.viewer.as_ref().is_some_and(|(u, _)| *u == e.0)
            });
        let mut this = Self {
            viewer: None,
            visible: false,
            main: Rc::new(Cell::new(Bounds::default())),
            drag: None,
            ghost_timer: None,
            spring: None,
            resize: None,
            entrance: None,
            context_menu: None,
            nickname: NicknameWatch::default(),
            _subs: subs,
            _watch: watch,
        };
        this.follow_now(cx);
        this
    }

    /// Whether the mini shows, and the viewer it holds: enabled in Settings, loaded stream live and
    /// watched, outside the voice view and the call's own conversation, and not dismissed.
    fn follow_now(&mut self, cx: &mut Context<Self>) {
        let model = Model::global(cx).clone();
        let voice = &model.live.voice;
        let enabled = model.settings.read(cx).get().mini_player_enabled;
        let (connected, call_peer) = {
            let s = voice.session.read(cx);
            (s.connected(), s.call_peer)
        };
        let live: Vec<Uid> =
            voice.streams.read(cx).session(connected.as_ref(), call_peer.is_some()).iter().map(|s| s.owner_uid).collect();
        let (pip, watched) = {
            let w = voice.watching.read(cx);
            (w.pip, w.list().to_vec())
        };
        let view = model.nav.read(cx).active_view;
        let dm_peer = model.dm.list.read(cx).active_peer;
        let stream = pip.filter(|u| watched.contains(u) && live.contains(u));
        let dm_shows_stream = call_peer.is_some() && view == ActiveView::Dm && dm_peer == call_peer;
        let away_from_stream = view != ActiveView::Voice && !dm_shows_stream;

        let dismissed = VoiceUi::global(cx).update(cx, |u, cx| u.sync_mini_dismiss(stream, away_from_stream, cx));

        let visible = enabled && stream.is_some() && away_from_stream && !dismissed;
        let uid = stream.filter(|_| visible);
        self.nickname.follow(voice.session.read(cx).server, uid.unwrap_or(0), cx);
        let changed = uid != self.viewer.as_ref().map(|(u, _)| *u) || visible != self.visible;
        if uid != self.viewer.as_ref().map(|(u, _)| *u) {
            self.viewer = uid.map(|u| (u, crate::players::viewer(u, cx)));
        }
        if visible && !self.visible {
            // Shrink in from where the full view's video was.
            let from = VoiceUi::try_global(cx).and_then(|ui| ui.read(cx).full_rect);
            self.entrance = from.filter(|_| !cx.reduce_motion()).map(|r| (Instant::now(), r));
        }
        if !visible {
            self.drag = None;
            self.ghost_timer = None;
            self.spring = None;
            self.resize = None;
            self.entrance = None;
            self.context_menu = None;
            if self.visible && !away_from_stream {
                // Only arm the grow-out transition when returning to the stream view, not when dismissed.
                if let Some(ui) = VoiceUi::try_global(cx) {
                    ui.update(cx, |u, _| u.mini_left());
                }
            }
        }
        if changed {
            cx.notify();
        }
        self.visible = visible;
    }

    fn panel(&self, cx: &gpui::App) -> Bounds<Pixels> {
        // The workspace panel (`[data-pip-content-row]`): below the banners and the server bar,
        // inside the 8 px chrome gutter.
        let model = Model::global(cx);
        let main = self.main.get();
        let reconnecting =
            model.connections.read(cx).central == decibell_model::stores::connections::CentralStatus::Reconnecting;
        let top = (if reconnecting { 32. } else { 0. }) + decibell_shell::BAR_HEIGHT;
        Bounds::new(
            point(main.left() + px(8.), main.top() + px(top)),
            size(main.size.width - px(16.), main.size.height - px(top + 8.)),
        )
    }

    fn expand(cx: &mut gpui::App) {
        let model = Model::global(cx).clone();
        let voice = model.live.voice.clone();
        let (pip, call_peer, connected) = {
            let w = voice.watching.read(cx);
            let s = voice.session.read(cx);
            (w.pip, s.call_peer, s.connected())
        };
        if let Some(pip) = pip {
            voice.watching.update(cx, |w, cx| w.set_focused(Some(pip), cx));
        }
        if let Some(peer) = call_peer {
            model.dm.list.update(cx, |l, cx| l.set_active(Some(peer), cx));
            model.nav.update(cx, |n, cx| n.set_active_view(ActiveView::Dm, cx));
        } else {
            if let Some((server, _)) = connected
                && model.nav.read(cx).active_server != Some(server)
            {
                actions::servers::open_server(server, cx);
            }
            model.nav.update(cx, |n, cx| n.set_active_view(ActiveView::Voice, cx));
        }
    }

    /// Dismisses the mini player without stopping the watched stream. Returning to the stream
    /// view and navigating away again brings it back.
    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.context_menu = None;
        VoiceUi::global(cx).update(cx, |u, cx| u.dismiss_mini(cx));
        self.follow_now(cx);
    }

    /// Permanently turns off the mini player setting (same toggle as Settings → Codecs).
    fn disable_permanently(&mut self, cx: &mut Context<Self>) {
        self.context_menu = None;
        let settings = Model::global(cx).settings.clone();
        settings.update(cx, |s, cx| s.change(|v| v.mini_player_enabled = false, cx));
        Toasts::push(
            cx,
            Toast::info("Mini player turned off")
                .body("Re-enable it anytime in Settings → Codecs.")
                .action("Undo", |_, cx| {
                    let settings = Model::global(cx).settings.clone();
                    settings.update(cx, |s, cx| s.change(|v| v.mini_player_enabled = true, cx));
                }),
        );
        self.follow_now(cx);
    }

    fn arm_ghost_timer(&mut self, cx: &mut Context<Self>) {
        self.ghost_timer = Some(cx.spawn(async |this, cx| {
            cx.background_executor().timer(GHOST_HOLD_DELAY).await;
            let _ = this.update(cx, |mini, cx| {
                if let Some(drag) = &mut mini.drag {
                    drag.ghost_shown = true;
                    cx.notify();
                }
            });
        }));
    }

    fn release(&mut self, w: f32, h: f32, cx: &mut Context<Self>) {
        self.ghost_timer = None;
        let Some(drag) = self.drag.take() else { return };
        if !drag.moved {
            Self::expand(cx);
            return;
        }
        let now = Instant::now();
        let vel = drag.velocity(now);
        let panel = self.panel(cx);
        let target = pick_target_corner(drag.pos, w, h, vel, panel);
        if cx.reduce_motion() {
            let model = Model::global(cx).clone();
            model.layout.update(cx, |l, cx| l.set_pip_corner(target, cx));
        } else {
            self.spring = Some(Spring { pos: drag.pos, v: vel, target, last_tick: now });
        }
        cx.notify();
    }
}

impl Render for MiniPlayer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("MiniPlayer");
        let main = self.main.clone();
        let measure = canvas(
            move |bounds, _, _| {
                main.set(bounds);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let root = div().absolute().top_0().left_0().size_full().child(measure);
        decibell_shell::probes::flag("mini-player", self.visible && self.viewer.is_some());
        let Some((uid, viewer)) = self.viewer.clone() else { return root };
        if !self.visible {
            return root;
        }
        let model = Model::global(cx).clone();
        let me = model.auth.read(cx).uid;
        let own = uid == me && me > 0;
        let prefs = model.layout.read(cx).prefs().clone();
        let corner = prefs.pip_corner;
        let width = self.resize.as_ref().map(|r| r.width).unwrap_or(prefs.pip_width as f32);
        let height = height_for(width);
        let window_bounds = decibell_ui::visible_window_bounds(window, cx);
        let panel = self.panel(cx);
        if self.main.get().size.width <= px(0.) {
            // Not laid out yet: wake next frame to place it cleanly.
            cx.on_next_frame(window, |_, _, cx| cx.notify());
            return root;
        }
        let rest = corner_top_left(corner, width, height, panel, window_bounds);

        // Where it is this frame.
        let mut pos = rest;
        let mut box_size = (width, height);
        let mut needs_next_frame = false;
        if let Some(drag) = &self.drag {
            pos = drag.pos;
        } else if let Some(spring) = &mut self.spring {
            let now = Instant::now();
            let dt = now.saturating_duration_since(spring.last_tick).as_secs_f32().clamp(0.001, 0.032);
            spring.last_tick = now;
            let target = corner_top_left(spring.target, width, height, panel, window_bounds);
            let ax = (target.x - spring.pos.x) * SPRING_STIFFNESS - spring.v.x * SPRING_DAMPING;
            let ay = (target.y - spring.pos.y) * SPRING_STIFFNESS - spring.v.y * SPRING_DAMPING;
            spring.v.x += ax * dt;
            spring.v.y += ay * dt;
            spring.pos.x += spring.v.x * dt;
            spring.pos.y += spring.v.y * dt;
            spring.pos = clamp_to_window(spring.pos, width, height, window_bounds);

            let settled = (target.x - spring.pos.x).abs() < 0.5
                && (target.y - spring.pos.y).abs() < 0.5
                && spring.v.x.abs() < 8.
                && spring.v.y.abs() < 8.;
            if settled {
                let target_corner = spring.target;
                pos = target;
                self.spring = None;
                model.layout.update(cx, |l, cx| l.set_pip_corner(target_corner, cx));
            } else {
                pos = spring.pos;
                needs_next_frame = true;
            }
        } else if let Some((started, from)) = self.entrance {
            let t = (started.elapsed().as_secs_f32() / ENTRANCE.as_secs_f32()).min(1.);
            if t >= 1. {
                self.entrance = None;
            } else {
                let e = ENTRANCE_EASE.y(t as f64) as f32;
                let lerp = |a: f32, b: f32| a + (b - a) * e;
                pos = clamp_to_window(
                    point(lerp(f32::from(from.left()), rest.x), lerp(f32::from(from.top()), rest.y)),
                    lerp(f32::from(from.size.width), width),
                    lerp(f32::from(from.size.height), height),
                    window_bounds,
                );
                box_size = (lerp(f32::from(from.size.width), width), lerp(f32::from(from.size.height), height));
                needs_next_frame = true;
            }
        }
        if needs_next_frame {
            // `MiniPlayer` lives inside `CachedOverlay`, so explicitly invalidate on the next
            // vsync frame while actively springing or entering (0 frames at rest).
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }

        let snapped_pos = point(pos.x.round(), pos.y.round());
        let snapped_size = (box_size.0.round(), box_size.1.round());
        if let Some(ui) = VoiceUi::try_global(cx) {
            let rect = Bounds::new(point(px(snapped_pos.x), px(snapped_pos.y)), size(px(snapped_size.0), px(snapped_size.1)));
            ui.update(cx, |u, _| u.record_mini_rect(rect));
        }

        // Delayed corner landing ghost: only appears after holding a drag for `GHOST_HOLD_DELAY`
        // so quick throws never flash a distracting box.
        let (want_ghost, ghost_corner) = match &self.drag {
            Some(drag) if drag.moved && drag.ghost_shown => {
                let vel = drag.velocity(Instant::now());
                (true, pick_target_corner(drag.pos, width, height, vel, panel))
            }
            _ => (false, corner),
        };
        let ghost_t = motion::transition_flag(window, cx, "mini-corner-ghost", want_ghost, GHOST_FADE);
        if ghost_t > 0.0 && ghost_t < 1.0 && !needs_next_frame {
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }
        let ghost_layer: Option<AnyElement> = (ghost_t > 0.005).then(|| {
            let theme = cx.theme();
            let gpos = corner_top_left(ghost_corner, width, height, panel, window_bounds);
            let ghost_box = div()
                .w(px(width.round()))
                .h(px(height.round()))
                .rounded(px(CARD_RADIUS))
                .border_1()
                .border_color(theme.color_accent.opacity(0.55 * ghost_t))
                .bg(theme.color_accent.opacity(0.07 * ghost_t));
            decibell_ui::layer(4, Placed::new(Placement::At(point(px(gpos.x.round()), px(gpos.y.round())))).child(ghost_box))
                .into_any_element()
        });

        let server = model.live.voice.session.read(cx).server;
        let account_name = user_name(uid, &SharedString::default(), cx);
        let name = display_name(server, uid, &account_name, cx);
        decibell_shell::probes::text("mini-name", &name);
        let state = crate::video_events::StreamStates::global(cx).read(cx).get(uid);
        let preview_paused = own && (state.paused || !decibell_harness::focus::window_focused(window, cx));
        let (has_picture, stalled) = (state.picture.is_some(), state.stalled && viewer.stream().is_stalled());
        let muted = !own && VoiceUi::try_global(cx).is_some_and(|ui| ui.read(cx).stream_gain.volume == 0);
        let dragging = self.drag.is_some();
        let active_corner = self.spring.as_ref().map(|s| s.target).unwrap_or(corner);
        let is_bottom = matches!(active_corner, PipCorner::BottomLeft | PipCorner::BottomRight);
        let is_right = matches!(active_corner, PipCorner::TopRight | PipCorner::BottomRight);
        // The grip always sits on the inward corner facing the workspace interior.
        let grip_right = !is_right;
        let grip_bottom = !is_bottom;
        let theme = cx.theme();

        // While dragging or resizing, window-level pointer events steer it cleanly.
        let this = cx.entity().downgrade();
        let tracking = self.drag.is_some() || self.resize.is_some();
        let track = tracking.then(|| {
            let this = this.clone();
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    let this_move = this.clone();
                    window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                        if phase != DispatchPhase::Bubble {
                            return;
                        }
                        let window_bounds = decibell_ui::visible_window_bounds(window, cx);
                        let _ = this_move.update(cx, |mini, cx| {
                            let p = point(f32::from(e.position.x), f32::from(e.position.y));
                            if let Some(drag) = &mut mini.drag {
                                let w = Model::global(cx).layout.read(cx).prefs().pip_width as f32;
                                let h = height_for(w);
                                let raw = point(p.x - drag.grab.x, p.y - drag.grab.y);
                                let next = clamp_to_window(raw, w, h, window_bounds);
                                drag.record(next);
                                if (p.x - drag.start.x).abs() > DRAG_THRESHOLD || (p.y - drag.start.y).abs() > DRAG_THRESHOLD {
                                    drag.moved = true;
                                }
                                cx.notify();
                            } else if mini.resize.is_some() {
                                let model = Model::global(cx).clone();
                                let corner = model.layout.read(cx).prefs().pip_corner;
                                let panel = mini.panel(cx);
                                let is_right = matches!(corner, PipCorner::TopRight | PipCorner::BottomRight);
                                let is_bottom = matches!(corner, PipCorner::BottomLeft | PipCorner::BottomRight);
                                let anchor_x = if is_right { f32::from(panel.right()) - MARGIN } else { f32::from(panel.left()) + MARGIN };
                                let anchor_y = if is_bottom { f32::from(panel.bottom()) - MARGIN } else { f32::from(panel.top()) + MARGIN };
                                let avail_w = if is_right {
                                    anchor_x - (f32::from(panel.left()) + MARGIN)
                                } else {
                                    f32::from(panel.right()) - MARGIN - anchor_x
                                };
                                let avail_h = if is_bottom {
                                    anchor_y - (f32::from(panel.top()) + MARGIN)
                                } else {
                                    f32::from(panel.bottom()) - MARGIN - anchor_y
                                };
                                let hi = (PIP_WIDTH_MIN as f32).max((PIP_WIDTH_MAX as f32).min(avail_w).min(avail_h / ASPECT));
                                let from_x = if is_right { anchor_x - p.x } else { p.x - anchor_x };
                                let from_y = (if is_bottom { anchor_y - p.y } else { p.y - anchor_y }) / ASPECT;
                                let w = from_x.max(from_y).max(PIP_WIDTH_MIN as f32).min(hi).round();
                                if let Some(r) = &mut mini.resize
                                    && r.width != w
                                {
                                    r.width = w;
                                    cx.notify();
                                }
                            }
                        });
                    });
                    let this_up = this.clone();
                    window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                        if phase != DispatchPhase::Bubble || e.button != MouseButton::Left {
                            return;
                        }
                        let _ = this_up.update(cx, |mini, cx| {
                            if let Some(resize) = mini.resize.take() {
                                let model = Model::global(cx).clone();
                                model.layout.update(cx, |l, cx| l.set_pip_width(resize.width, cx));
                                cx.notify();
                            } else if mini.drag.is_some() {
                                let width = Model::global(cx).layout.read(cx).prefs().pip_width as f32;
                                mini.release(width, height_for(width), cx);
                            }
                        });
                    });
                },
            )
            .absolute()
            .size_0()
        });

        let pill_btn = |id: &'static str, icon: IconName, title: &'static str, color: gpui::Hsla, danger: bool| {
            let hover_bg = if danger { theme.color_error.opacity(0.22) } else { white(0.11) };
            let hover_fg = if danger { theme.color_error } else { theme.color_text_bright };
            div()
                .id(id)
                .group(id)
                .size(px(24.))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .rounded(px(5.))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .tooltip(title_tooltip(title))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .relative()
                .children(decibell_shell::probes::probe(id))
                .child(Icon::new(icon).size(px(13.)).color(color).group_hover(id, hover_fg))
        };

        // Proposal A Floating Cinema PiP:
        // - Pills always sit on the vertical edge opposite the inward resize grip (zero overlap in all 4 corners).
        // - At rest: whisper-clean identity pill (live dot + name).
        // - On hover: translucent identity pill (avatar + name + dot) + compact action pill (Mute, Return, Close).
        let rest_pill = (!dragging).then(|| {
            div()
                .absolute()
                .left(px(8.))
                .when(is_bottom, |d| d.bottom(px(8.)))
                .when(!is_bottom, |d| d.top(px(8.)))
                .max_w(px((snapped_size.0 - 24.).max(64.)))
                .flex()
                .items_center()
                .gap(px(5.))
                .px(px(7.))
                .py(px(3.))
                .rounded(px(6.))
                .border_1()
                .border_color(pill_border())
                .bg(pill_bg())
                .opacity(0.92)
                .group_hover("mini-player", |s| s.opacity(0.))
                .child(div().size(px(6.)).flex_none().rounded_full().bg(theme.color_error))
                .child(div().min_w_0().child(Label::new(name.clone()).size(11.).weight(500.).color(theme.color_text_primary).truncate()))
        });

        let hover_bar = (!dragging).then(|| {
            let mut actions_pill = div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(2.))
                .p(px(2.))
                .rounded(px(7.))
                .border_1()
                .border_color(pill_border())
                .bg(pill_bg());
            if !own {
                actions_pill = actions_pill.child(
                    pill_btn(
                        "mini-mute",
                        if muted { IconName::ContentVolumeMuted } else { IconName::ContentVolume },
                        if muted { "Unmute stream" } else { "Mute stream" },
                        if muted { theme.color_error } else { theme.color_text_primary },
                        false,
                    )
                    .on_click(|_: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        VoiceUi::global(cx).update(cx, |ui, cx| ui.toggle_stream_mute(cx));
                    }),
                );
            }
            actions_pill = actions_pill
                .child(
                    pill_btn("mini-expand", IconName::StageExpand, "Return to stream", theme.color_text_primary, false).on_click(
                        |_: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            MiniPlayer::expand(cx);
                        },
                    ),
                )
                .child(
                    pill_btn("mini-close", IconName::StageClose, "Hide mini player", theme.color_text_secondary, true).on_click(
                        cx.listener(|mini, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            mini.dismiss(cx);
                        }),
                    ),
                );

            div()
                .absolute()
                .left(px(8.))
                .right(px(8.))
                .when(is_bottom, |d| d.bottom(px(8.)))
                .when(!is_bottom, |d| d.top(px(8.)))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .opacity(0.)
                .group_hover("mini-player", |s| s.opacity(1.))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(7.))
                        .py(px(4.))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(pill_border())
                        .bg(pill_bg())
                        .child(UserAvatar::new(uid, account_name.clone(), 16.))
                        .child(div().min_w_0().child(Label::new(name.clone()).size(11.).weight(500.).color(theme.color_text_bright).truncate()))
                        .child(div().size(px(6.)).flex_none().rounded_full().bg(theme.color_error)),
                )
                .child(actions_pill)
        });

        // Minimal inward-corner L-handle grip (appears cleanly on hover, never touches pills).
        let l_indicator = div()
            .size(px(10.))
            .when(!grip_bottom, |d| d.border_t_2())
            .when(grip_bottom, |d| d.border_b_2())
            .when(!grip_right, |d| d.border_l_2())
            .when(grip_right, |d| d.border_r_2())
            .when(!grip_bottom && !grip_right, |d| d.rounded_tl(px(3.)))
            .when(!grip_bottom && grip_right, |d| d.rounded_tr(px(3.)))
            .when(grip_bottom && !grip_right, |d| d.rounded_bl(px(3.)))
            .when(grip_bottom && grip_right, |d| d.rounded_br(px(3.)))
            .border_color(white(0.55))
            .group_hover("mini-grip", |s| s.border_color(white(0.95)));

        let grip = div()
            .id("mini-grip")
            .group("mini-grip")
            .absolute()
            .children(decibell_shell::probes::probe("mini-grip"))
            .when(grip_right, |d| d.right_0())
            .when(!grip_right, |d| d.left_0())
            .when(grip_bottom, |d| d.bottom_0())
            .when(!grip_bottom, |d| d.top_0())
            .size(px(22.))
            .flex()
            .items_center()
            .justify_center()
            .opacity(0.)
            .group_hover("mini-player", |s| s.opacity(1.))
            .cursor(if grip_right == grip_bottom {
                CursorStyle::ResizeUpLeftDownRight
            } else {
                CursorStyle::ResizeUpRightDownLeft
            })
            .tooltip(title_tooltip("Drag to resize"))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |mini, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    mini.spring = None;
                    mini.entrance = None;
                    mini.ghost_timer = None;
                    mini.context_menu = None;
                    mini.resize = Some(Resize { width });
                    cx.notify();
                }),
            )
            .child(l_indicator);

        let context_menu = self.context_menu.map(|at| {
            let mut menu = ContextMenu::new("mini-player-menu", at)
                .on_dismiss(cx.listener(|mini, _: &DismissEvent, _, cx| {
                    if mini.context_menu.take().is_some() {
                        cx.notify();
                    }
                }))
                .entry(
                    MenuItem::new("Return to stream")
                        .icon(IconName::StageExpand)
                        .on_click(|_: &ClickEvent, _, cx| MiniPlayer::expand(cx)),
                );
            if !own {
                menu = menu.entry(
                    MenuItem::new(if muted { "Unmute stream" } else { "Mute stream" })
                        .icon(if muted { IconName::ContentVolume } else { IconName::ContentVolumeMuted })
                        .on_click(|_: &ClickEvent, _, cx| {
                            VoiceUi::global(cx).update(cx, |ui, cx| ui.toggle_stream_mute(cx));
                        }),
                );
            }
            menu.entry(
                MenuItem::new("Hide for now")
                    .icon(IconName::StageEyeOff)
                    .on_click(cx.listener(|mini, _: &ClickEvent, _, cx| mini.dismiss(cx))),
            )
            .entry(MenuEntry::Separator)
            .entry(
                MenuItem::new("Turn off mini player")
                    .icon(IconName::SettingsSlash)
                    .danger()
                    .on_click(cx.listener(|mini, _: &ClickEvent, _, cx| mini.disable_permanently(cx))),
            )
        });

        let border_color = if dragging { theme.color_accent.opacity(0.55) } else { white(0.13) };
        let mini = div()
            .id("mini-player")
            .group("mini-player")
            .occlude()
            .relative()
            .w(px(snapped_size.0))
            .h(px(snapped_size.1))
            .overflow_hidden()
            .rounded(px(CARD_RADIUS))
            .border_1()
            .border_color(border_color)
            .bg(black(1.))
            .shadow(theme.shadow_modal.clone())
            .cursor(CursorStyle::PointingHand)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |mini, e: &MouseDownEvent, _, cx| {
                    let p = point(f32::from(e.position.x), f32::from(e.position.y));
                    mini.spring = None;
                    mini.entrance = None;
                    mini.context_menu = None;
                    mini.drag = Some(Drag::new(point(p.x - snapped_pos.x, p.y - snapped_pos.y), p, snapped_pos));
                    mini.arm_ghost_timer(cx);
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|mini, e: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    mini.drag = None;
                    mini.ghost_timer = None;
                    mini.resize = None;
                    mini.context_menu = Some(e.position);
                    cx.notify();
                }),
            )
            .children(decibell_shell::probes::probe("mini-player"))
            .child(div().absolute().inset_0().child(VideoView::new(&viewer).fit(Fit::Contain).rounded(px(CARD_RADIUS - 1.))))
            .when(preview_paused, |this| {
                this.child(crate::scrim::preview_paused(true, cx).rounded(px(CARD_RADIUS - 1.)))
            })
            .when(!preview_paused && !has_picture, |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(decibell_ui::Spinner::new().size(px(28.)).color(theme.color_accent)),
                )
            })
            .when(!preview_paused && has_picture && stalled, |this| {
                this.child(crate::scrim::reconnecting(cx).rounded(px(CARD_RADIUS - 1.)))
            })
            .children(rest_pill)
            .children(hover_bar)
            .child(grip)
            .children(track)
            .children(context_menu);

        let mini_layer = decibell_ui::layer(
            5,
            Placed::new(Placement::At(point(px(snapped_pos.x), px(snapped_pos.y)))).child(mini),
        );
        root.children(ghost_layer).child(mini_layer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel() -> Bounds<Pixels> {
        Bounds::new(point(px(240.), px(40.)), size(px(1000.), px(700.)))
    }

    #[test]
    fn fast_flick_overrides_starting_quadrant() {
        // Starting in BottomRight, a quick 800 px/s flick left lands in BottomLeft.
        let p = panel();
        let target = pick_target_corner(point(px_f(1000.), px_f(560.)), 280., 158., point(-800., 20.), p);
        assert_eq!(target, PipCorner::BottomLeft);

        // Diagonal flick toward TopLeft lands in TopLeft even while still in the right half.
        let target = pick_target_corner(point(px_f(950.), px_f(520.)), 280., 158., point(-700., -650.), p);
        assert_eq!(target, PipCorner::TopLeft);

        // Gentle drop with zero velocity snaps to the quadrant the card center rests in.
        let target = pick_target_corner(point(px_f(950.), px_f(520.)), 280., 158., point(0., 0.), p);
        assert_eq!(target, PipCorner::BottomRight);
    }

    fn px_f(v: f32) -> f32 {
        v
    }
}
