//! Isolated Live Stream Rewind bottom-edge hairline scrubber (`Entity<RewindBar>`)
//! rendered flush along the bottom edge of `FocusView`'s video frame.
//!
//! Layout:
//! - Compact right-aligned obsidian micro-controls capsule (`⏸ │ -60s │ ● LIVE`, 26 px tall),
//!   leaving the entire lower-center of the stream completely unobstructed and sharing the
//!   bottom row with `#focus-bottom-left`.
//! - Full-width 3 px hairline timeline rail (expanding to 5 px on hover/drag inside a 16 px hit
//!   strip) hugging the bottom edge.
//!
//! Performance invariant:
//! - While Live and hidden (or once the DVR window is full at Live), `RewindBar` owns **0 timers**
//!   and triggers **0 repaints**.
//! - While Live and visible while the DVR buffer is still filling up, a lightweight 500 ms timer
//!   refreshes the oldest-edge label only when it changes.
//! - While actively rewound, a 100 ms timer repaints ONLY this small entity — never `FocusView`
//!   or the video stage.

use std::rc::Rc;
use std::time::{Duration, Instant};

use decibell_common::BoundsCell;
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, title_tooltip};
use gpui::{
    AnyElement, Bounds, ClickEvent, Context, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, SharedString, Task, Window, canvas, div,
    prelude::*, px,
};

use crate::rewind::{LIVE_SNAP_MS, RewindPhase};
use crate::scrim::{self, black, white};

/// Poll cadence while actively rewound (smooth 10 Hz playhead motion).
const REWOUND_TICK: Duration = Duration::from_millis(100);
/// Poll cadence while Live & visible while the DVR window is still filling up to `max_ms`.
const FILLING_TICK: Duration = Duration::from_millis(500);

/// Commands emitted from `RewindBar` up to `FocusView`.
#[derive(Clone, Debug)]
pub enum RewindAction {
    TogglePause,
    ScrubPreview { offset_from_live_ms: u64 },
    ScrubCommit { offset_from_live_ms: u64 },
    ReturnToLive,
}

/// Snapshot fed into `RewindBar` on state changes (no allocations in steady state).
#[derive(Clone, Debug, PartialEq)]
pub struct RewindBarState {
    /// Total rewindable span currently available (`2_000..=60_000` ms).
    pub window_ms: u64,
    /// Configured server ceiling (`15_000..=60_000` ms).
    pub max_ms: u64,
    /// Current distance behind the live edge (`0` when Live).
    pub behind_live_ms: u64,
    /// True when actively in a rewind session (even at `-0s` paused).
    pub rewound: bool,
    /// True when paused.
    pub paused: bool,
    /// True while switching back to Live (briefly shows "LIVE" accent pulse).
    pub returning_to_live: bool,
    /// True while waiting for initial rewind frame.
    pub loading: bool,
    /// True briefly when pause hit the trailing rolling edge and nudged forward.
    pub edge_nudged: bool,
    /// Cached segment spans as normalized fractions `0.0..=1.0` across `[oldest..live]`.
    pub cached_fracs: Vec<(f32, f32)>,
}

impl Default for RewindBarState {
    fn default() -> Self {
        Self {
            window_ms: 0,
            max_ms: 60_000,
            behind_live_ms: 0,
            rewound: false,
            paused: false,
            returning_to_live: false,
            loading: false,
            edge_nudged: false,
            cached_fracs: Vec::new(),
        }
    }
}

/// Next polling interval for `RewindBar`'s background refresh loop, or `None` when no timer
/// should run (0 wakeups when Live and the DVR buffer has reached its ceiling).
fn timer_interval(state: &RewindBarState) -> Option<Duration> {
    if state.rewound {
        Some(REWOUND_TICK)
    } else if state.window_ms < state.max_ms {
        Some(FILLING_TICK)
    } else {
        None
    }
}

pub type OnRewindAction = Rc<dyn Fn(RewindAction, &mut gpui::App)>;
pub type PollRewindState = Rc<dyn Fn(&gpui::App) -> Option<RewindBarState>>;

pub struct RewindBar {
    state: RewindBarState,
    track_bounds: BoundsCell,
    hovered_controls: bool,
    hovered_track: bool,
    hover_x_frac: Option<f32>,
    dragging: bool,
    drag_frac: f32,
    last_preview_emit: Instant,
    tick_timer: Option<Task<()>>,
    on_action: Option<OnRewindAction>,
    poll_state: Option<PollRewindState>,
}

impl RewindBar {
    pub fn new() -> Self {
        Self {
            state: RewindBarState::default(),
            track_bounds: BoundsCell::new(),
            hovered_controls: false,
            hovered_track: false,
            hover_x_frac: None,
            dragging: false,
            drag_frac: 1.0,
            last_preview_emit: Instant::now() - Duration::from_secs(1),
            tick_timer: None,
            on_action: None,
            poll_state: None,
        }
    }

    pub fn bind(&mut self, on_action: OnRewindAction, poll_state: PollRewindState) {
        self.on_action = Some(on_action);
        self.poll_state = Some(poll_state);
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn is_hovered(&self) -> bool {
        self.hovered_controls || self.hovered_track || self.dragging
    }

    pub fn set_state(&mut self, state: RewindBarState, active_timer: bool, cx: &mut Context<Self>) {
        let changed = self.state != state;
        self.state = state;
        if active_timer && timer_interval(&self.state).is_some() {
            self.ensure_timer(cx);
        } else {
            self.tick_timer = None;
        }
        if changed {
            cx.notify();
        }
    }

    pub fn stop_timer(&mut self) {
        self.tick_timer = None;
        self.dragging = false;
        self.hovered_controls = false;
        self.hovered_track = false;
        self.hover_x_frac = None;
    }

    fn ensure_timer(&mut self, cx: &mut Context<Self>) {
        if self.tick_timer.is_some() {
            return;
        }
        let initial_delay = timer_interval(&self.state).unwrap_or(FILLING_TICK);
        self.tick_timer = Some(cx.spawn(async move |this, cx| {
            let mut delay = initial_delay;
            loop {
                cx.background_executor().timer(delay).await;
                let next_delay = this
                    .update(cx, |this, cx| {
                        if let Some(poll) = this.poll_state.clone() {
                            if let Some(next) = poll(cx) {
                                let interval = timer_interval(&next);
                                if this.state != next {
                                    this.state = next;
                                    cx.notify();
                                }
                                if interval.is_none() {
                                    this.tick_timer = None;
                                }
                                return interval;
                            }
                        }
                        this.tick_timer = None;
                        None
                    })
                    .unwrap_or(None);
                match next_delay {
                    Some(d) => delay = d,
                    None => break,
                }
            }
        }));
    }

    fn frac_from_pos(bounds: Bounds<Pixels>, pos: Point<Pixels>) -> f32 {
        let w = f32::from(bounds.size.width).max(1.0);
        let rel = f32::from(pos.x - bounds.origin.x);
        (rel / w).clamp(0.0, 1.0)
    }

    fn offset_ms_for_frac(&self, frac: f32) -> u64 {
        let win = self.state.window_ms.max(1);
        (((1.0 - frac.clamp(0.0, 1.0)) as f64) * (win as f64)).round() as u64
    }

    fn emit(&self, action: RewindAction, cx: &mut Context<Self>) {
        if let Some(cb) = self.on_action.clone() {
            // Defer so `FocusView::handle_rewind_action` can safely update `RewindBar`
            // after GPUI releases the active mutable borrow on this entity.
            cx.defer(move |cx| cb(action, cx));
        }
    }

    pub fn handle_window_mouse_move(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        if !self.dragging {
            return;
        }
        let frac = Self::frac_from_pos(self.track_bounds.get(), pos);
        self.drag_frac = frac;
        self.hover_x_frac = Some(frac);
        // Debounce keyframe drag previews to ~50 ms so fast drags stay butter-smooth.
        if self.last_preview_emit.elapsed() >= Duration::from_millis(50) {
            self.last_preview_emit = Instant::now();
            let offset_ms = self.offset_ms_for_frac(frac);
            if offset_ms > LIVE_SNAP_MS {
                self.emit(RewindAction::ScrubPreview { offset_from_live_ms: offset_ms }, cx);
            }
        }
        cx.notify();
    }

    pub fn handle_window_mouse_up(&mut self, cx: &mut Context<Self>) {
        if !self.dragging {
            return;
        }
        self.dragging = false;
        let offset_ms = self.offset_ms_for_frac(self.drag_frac);
        if offset_ms <= LIVE_SNAP_MS {
            self.emit(RewindAction::ReturnToLive, cx);
        } else {
            self.emit(RewindAction::ScrubCommit { offset_from_live_ms: offset_ms }, cx);
        }
        cx.notify();
    }

    /// Window-wide drag capture guard so dragging outside the slim track keeps scrubbing smoothly.
    pub fn drag_guard(entity: gpui::WeakEntity<Self>) -> AnyElement {
        let move_ent = entity.clone();
        let up_ent = entity;
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let move_ent = move_ent.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                    if phase != gpui::DispatchPhase::Capture {
                        return;
                    }
                    let _ = move_ent.update(cx, |this, cx| {
                        if this.dragging {
                            this.handle_window_mouse_move(e.position, cx);
                        }
                    });
                });
                let up_ent = up_ent.clone();
                window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                    if phase != gpui::DispatchPhase::Capture || e.button != MouseButton::Left {
                        return;
                    }
                    let _ = up_ent.update(cx, |this, cx| {
                        if this.dragging {
                            this.handle_window_mouse_up(cx);
                        }
                    });
                });
            },
        )
        .size_0()
        .into_any_element()
    }
}

fn format_behind_label(ms: u64, tenths: bool) -> SharedString {
    if ms <= LIVE_SNAP_MS {
        return SharedString::from("LIVE");
    }
    if tenths {
        SharedString::from(format!("-{:.1}s", ms as f64 / 1000.0))
    } else {
        let secs = (ms + 500) / 1000;
        SharedString::from(format!("-{secs}s"))
    }
}

/// Helper to build a [`RewindBarState`] from a live [`crate::rewind::RewindStatus`].
pub fn state_from_status(status: &crate::rewind::RewindStatus, returning_to_live: bool) -> RewindBarState {
    let window_ms = status.window_ms();
    let max_ms = (status.dvr_max_secs as u64) * 1000;
    let behind_live_ms = status.behind_live_ms().min(window_ms);
    let live_us = status.estimated_live_us();
    let start_us = live_us.saturating_sub((window_ms as i64) * 1000);
    let span_f = ((window_ms as f64) * 1000.0).max(1.0);

    let cached_fracs = status
        .cached_ranges_us
        .iter()
        .filter_map(|&(a, b)| {
            let f0 = ((a - start_us) as f64 / span_f).clamp(0.0, 1.0) as f32;
            let f1 = ((b - start_us) as f64 / span_f).clamp(0.0, 1.0) as f32;
            (f1 > f0 + 0.002).then_some((f0, f1))
        })
        .collect();

    RewindBarState {
        window_ms,
        max_ms,
        behind_live_ms,
        rewound: true,
        paused: status.phase == RewindPhase::Paused,
        returning_to_live,
        loading: status.phase == RewindPhase::Loading && !status.has_picture,
        edge_nudged: status.edge_nudged,
        cached_fracs,
    }
}

impl Render for RewindBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !window.is_window_hovered() {
            self.hovered_controls = false;
            self.hovered_track = false;
            if !self.dragging {
                self.hover_x_frac = None;
            }
        }
        let theme = cx.theme();
        let win_ms = self.state.window_ms.max(1);
        let play_frac = if self.dragging {
            self.drag_frac
        } else if !self.state.rewound || self.state.returning_to_live {
            1.0
        } else {
            (1.0 - (self.state.behind_live_ms as f32 / win_ms as f32)).clamp(0.0, 1.0)
        };

        let at_live = !self.state.rewound || self.state.returning_to_live;
        let track_active = self.dragging || self.hovered_track || self.hover_x_frac.is_some();
        let show_thumb = track_active || !at_live;
        let track_h = if track_active { 5.0 } else { 3.0 };
        let thumb_d = if track_active { 11.0 } else { 9.0 };
        let oldest_label = SharedString::from(format!("-{}s", (win_ms + 500) / 1000));

        let live_pill_text: SharedString = if at_live {
            SharedString::from("LIVE")
        } else if self.state.edge_nudged && self.state.paused {
            SharedString::from(format!("{} · Edge", format_behind_label(self.state.behind_live_ms, false)))
        } else {
            SharedString::from(format!("{} · LIVE", format_behind_label(self.state.behind_live_ms, false)))
        };

        let hover_tip = self.hover_x_frac.map(|hf| {
            let off_ms = self.offset_ms_for_frac(hf);
            let txt = format_behind_label(off_ms, true);
            let pct = (hf * 100.0).clamp(4.0, 96.0);
            div()
                .absolute()
                .bottom(px(18.))
                .left(gpui::relative(pct / 100.0))
                .ml(px(-24.))
                .px_1p5()
                .py(px(2.))
                .rounded(px(5.))
                .bg(scrim::hud_bg())
                .border_1()
                .border_color(scrim::hud_border())
                .shadow(theme.shadow_raised.clone())
                .child(
                    Label::new(txt)
                        .font(FontRole::Meta)
                        .size(10.5)
                        .weight(600.)
                        .color(white(0.95))
                        .nowrap(),
                )
        });

        let cached_segments = self.state.cached_fracs.iter().map(|&(f0, f1)| {
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(gpui::relative(f0))
                .w(gpui::relative((f1 - f0).max(0.0)))
                .rounded_full()
                .bg(white(0.26))
        });

        let play_icon = if self.state.paused {
            IconName::ContentPlay
        } else {
            IconName::ContentPause
        };
        let play_tip = if self.state.paused {
            "Resume (Space)"
        } else {
            "Pause stream (Space)"
        };

        let controls_capsule = div()
            .id("rewind-controls-capsule")
            .flex()
            .flex_none()
            .items_center()
            .h(px(26.))
            .px(px(3.))
            .gap(px(3.))
            .rounded(px(6.))
            .border_1()
            .border_color(scrim::hud_border())
            .bg(scrim::hud_bg())
            .shadow(theme.shadow_float.clone())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                let hovered = *hovered && window.is_window_hovered();
                if this.hovered_controls != hovered {
                    this.hovered_controls = hovered;
                    cx.notify();
                }
            }))
            // Play / Pause button
            .child(
                div()
                    .id("rewind-play-pause")
                    .w(px(22.))
                    .h(px(20.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(white(0.12)))
                    .tooltip(title_tooltip(play_tip))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.emit(RewindAction::TogglePause, cx);
                    }))
                    .child(Icon::new(play_icon).size(px(12.)).color(white(0.92))),
            )
            .child(scrim::hud_divider())
            // Oldest edge label (-60s)
            .child(
                div().px(px(3.)).child(
                    Label::new(oldest_label)
                        .font(FontRole::Meta)
                        .size(10.5)
                        .weight(500.)
                        .color(white(0.52))
                        .nowrap(),
                ),
            )
            .child(scrim::hud_divider())
            // LIVE / Back-to-Live pill
            .child(
                div()
                    .id("rewind-live-pill")
                    .flex_none()
                    .h(px(20.))
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px(px(6.))
                    .rounded(px(4.))
                    .bg(if at_live {
                        gpui::Hsla::from(theme.color_error).opacity(0.18)
                    } else {
                        white(0.08)
                    })
                    .when(!at_live, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.bg(white(0.16)))
                            .tooltip(title_tooltip("Jump back to live (End)"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                this.emit(RewindAction::ReturnToLive, cx);
                            }))
                    })
                    .child(
                        div()
                            .w(px(6.))
                            .h(px(6.))
                            .rounded_full()
                            .bg(if at_live { theme.color_error } else { white(0.45) }),
                    )
                    .child(
                        Label::new(live_pill_text)
                            .font(FontRole::Meta)
                            .size(10.5)
                            .weight(600.)
                            .color(if at_live { white(0.95) } else { white(0.82) })
                            .nowrap(),
                    ),
            );

        // Flush bottom-edge hairline scrubber track
        let hairline_track = div()
            .id("rewind-track-hit")
            .relative()
            .w_full()
            .h(px(16.))
            .flex()
            .items_center()
            .cursor_pointer()
            .child(self.track_bounds.probe())
            .on_click(|_, _, cx| cx.stop_propagation())
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                if !this.dragging {
                    let next = Self::frac_from_pos(this.track_bounds.get(), e.position);
                    let changed = this
                        .hover_x_frac
                        .map_or(true, |prev| (prev - next).abs() >= 0.002);
                    if changed {
                        this.hover_x_frac = Some(next);
                        cx.notify();
                    }
                }
            }))
            .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                let hovered = *hovered && window.is_window_hovered();
                let mut changed = this.hovered_track != hovered;
                this.hovered_track = hovered;
                if !hovered && !this.dragging && this.hover_x_frac.take().is_some() {
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, e: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                let frac = Self::frac_from_pos(this.track_bounds.get(), e.position);
                this.dragging = true;
                this.drag_frac = frac;
                this.hover_x_frac = Some(frac);
                this.last_preview_emit = Instant::now();
                let offset_ms = this.offset_ms_for_frac(frac);
                if offset_ms > LIVE_SNAP_MS {
                    this.emit(RewindAction::ScrubPreview { offset_from_live_ms: offset_ms }, cx);
                }
                cx.notify();
            }))
            .children(hover_tip)
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(track_h))
                    .rounded_full()
                    .bg(white(0.20))
                    .children(cached_segments)
                    // Filled progress bar up to playhead
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left_0()
                            .w(gpui::relative(play_frac))
                            .rounded_full()
                            .bg(if at_live { theme.color_error } else { theme.color_accent }),
                    )
                    // Draggable circular thumb
                    .when(show_thumb, |d| {
                        d.child(
                            div()
                                .absolute()
                                .top(px((track_h - thumb_d) / 2.0))
                                .left(gpui::relative(play_frac))
                                .ml(px(-thumb_d / 2.0))
                                .w(px(thumb_d))
                                .h(px(thumb_d))
                                .rounded_full()
                                .bg(white(0.98))
                                .border_1()
                                .border_color(black(0.38))
                                .shadow(theme.shadow_raised.clone()),
                        )
                    }),
            );

        // Transparent wrapper without pointer handlers so the upper-left area stays completely
        // pass-through for `#focus-bottom-left` (username pill + strip toggle).
        div()
            .id("focus-rewind-bar")
            .w_full()
            .px_3()
            .pb(px(3.))
            .flex()
            .flex_col()
            .items_end()
            .gap(px(5.))
            .child(Self::drag_guard(cx.entity().downgrade()))
            .child(controls_capsule)
            .child(hairline_track)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_interval_stops_at_live_when_buffer_is_full() {
        let live_full = RewindBarState {
            window_ms: 60_000,
            max_ms: 60_000,
            rewound: false,
            ..Default::default()
        };
        assert_eq!(timer_interval(&live_full), None);

        let live_filling = RewindBarState {
            window_ms: 12_000,
            max_ms: 60_000,
            rewound: false,
            ..Default::default()
        };
        assert_eq!(timer_interval(&live_filling), Some(FILLING_TICK));

        let rewound = RewindBarState {
            window_ms: 60_000,
            max_ms: 60_000,
            behind_live_ms: 14_000,
            rewound: true,
            ..Default::default()
        };
        assert_eq!(timer_interval(&rewound), Some(REWOUND_TICK));
    }

    #[test]
    fn format_behind_label_snaps_near_live() {
        assert_eq!(format_behind_label(0, false).as_ref(), "LIVE");
        assert_eq!(format_behind_label(LIVE_SNAP_MS, true).as_ref(), "LIVE");
        assert_eq!(format_behind_label(14_400, false).as_ref(), "-14s");
        assert_eq!(format_behind_label(14_400, true).as_ref(), "-14.4s");
    }
}
