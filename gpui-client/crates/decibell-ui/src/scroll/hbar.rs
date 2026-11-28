//! Chromium's thin horizontal scrollbar under an element that scrolls sideways with GPUI's own
//! `overflow_x_scroll` (a `<textarea wrap="off">`: the composer's code area). The same bar as
//! [`super::ScrollArea`]'s, turned: `floor(10 × scale)` device px tall, taking layout space while
//! the content overflows, a 6 px square-ended thumb (2 device px clear above and below) in
//! `--t-scrollbar`, 10 × 10 arrow zones at both ends with small triangles, thumb length
//! `max(round(L × visible / content), 20)` over the track `L = width − 20`. A press on an arrow
//! steps 40 px, on the track a page, both repeating while held (250 ms, then every 50 ms); the
//! thumb drags. Nothing is drawn, and no space taken, while the content fits.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    App, Bounds, DispatchPhase, EntityId, HitboxBehavior, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, Point, RenderOnce, Task, Window, canvas, fill, point, prelude::*, px, size,
};

use super::area::{BarGeometry, BarPart, REPEAT_DELAY, REPEAT_EVERY, bar_width};
use super::{LINE_STEP_PX, ScrollAnimator};
use crate::ActiveTheme as _;

#[derive(Default)]
struct BarState {
    /// Where the thumb was grabbed, px from its left edge, while it is dragged.
    drag: Option<f32>,
    repeat: Option<Task<()>>,
    /// The view to notify when the position moves outside a frame.
    view: Option<EntityId>,
    /// Whether the last frame found the content overflowing (the bar then takes its height).
    overflowing: bool,
}

/// The bar under the element that tracks `handle` (draw it right after that element, at the
/// same width).
#[derive(IntoElement)]
pub struct HorizontalScrollbar {
    id: gpui::ElementId,
    handle: gpui::ScrollHandle,
    corner: bool,
}

impl HorizontalScrollbar {
    pub fn new(id: impl Into<gpui::ElementId>, handle: &gpui::ScrollHandle) -> Self {
        Self { id: id.into(), handle: handle.clone(), corner: false }
    }

    /// A vertical bar shows beside it too: the bar stops short of the scroll corner (Chromium's
    /// square where the two meet, left empty).
    pub fn corner(mut self, corner: bool) -> Self {
        self.corner = corner;
        self
    }
}

/// (visible width, content width, scrollLeft) of the scrolled element as last laid out.
fn extent(handle: &gpui::ScrollHandle) -> (f32, f32, f32) {
    let visible = f32::from(handle.bounds().size.width);
    let max = f32::from(handle.max_offset().x);
    (visible, visible + max, -f32::from(handle.offset().x))
}

fn set_position(handle: &gpui::ScrollHandle, position: f32, view: Option<EntityId>, cx: &mut App) {
    let max = f32::from(handle.max_offset().x);
    let mut offset = handle.offset();
    offset.x = px(-position.clamp(0., max));
    if offset != handle.offset() {
        handle.set_offset(offset);
        if let Some(view) = view {
            cx.notify(view);
        }
    }
}

fn step(handle: &gpui::ScrollHandle, part: BarPart, view: Option<EntityId>, cx: &mut App) {
    let (visible, _, position) = extent(handle);
    let delta = match part {
        BarPart::Up => -LINE_STEP_PX,
        BarPart::Down => LINE_STEP_PX,
        BarPart::TrackAbove => -ScrollAnimator::page_step(visible as f64),
        BarPart::TrackBelow => ScrollAnimator::page_step(visible as f64),
        BarPart::Thumb => return,
    };
    set_position(handle, position + delta as f32, view, cx);
}

impl RenderOnce for HorizontalScrollbar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state((self.id.clone(), "hbar"), cx, |_, _| Rc::new(RefCell::new(BarState::default()))).read(cx).clone();
        let scale = window.scale_factor();
        let bar = bar_width(scale);
        let color = cx.theme().t_scrollbar;
        let handle = self.handle;
        let (visible, content, _) = extent(&handle);
        let overflowing = content > visible + 0.5;
        state.borrow_mut().overflowing = overflowing;
        let probe_id = self.id.to_string();
        canvas(
            {
                let (state, handle) = (state.clone(), handle.clone());
                move |bounds, window, _| {
                    // The content's width is known after the scrolled element's layout: a frame
                    // that changes whether it overflows lays the bar out again.
                    let (visible, content, _) = extent(&handle);
                    if (content > visible + 0.5) != state.borrow().overflowing {
                        window.request_animation_frame();
                    }
                    let overflowing = state.borrow().overflowing;
                    if overflowing {
                        decibell_harness::probes::record(format!("hbar:{probe_id}"), bounds);
                    }
                    overflowing.then(|| window.insert_hitbox(bounds, HitboxBehavior::Normal))
                }
            },
            move |bounds, hitbox, window, _| {
                let Some(hitbox) = hitbox else { return };
                state.borrow_mut().view = Some(window.current_view());
                let (visible, content, position) = extent(&handle);
                let width = f32::from(bounds.size.width);
                // The vertical bar's geometry along the bar's own length: the content and the
                // position scaled from the scrolled element's visible width to the bar's.
                let geometry = BarGeometry::new(width, content * width / visible.max(1.), position * width / visible.max(1.), bar);
                let max = (content - visible).max(0.);
                let device = |value: f32| px(value / scale);
                let thickness = (bar * scale).round();
                window.paint_quad(fill(
                    Bounds {
                        origin: point(bounds.left() + px(geometry.thumb_top), bounds.top() + device(2.)),
                        size: size(px(geometry.thumb_len), device(thickness - 4.)),
                    },
                    color,
                ));
                // The arrows: columns of 2, 4, 6 … device px (1, 3, 5 … for an odd bar), centred.
                let columns = ((thickness + 1.) / 4.).floor();
                let first_column = ((thickness - columns + 1.) / 2.).ceil();
                let first_height = if thickness as i32 % 2 == 0 { 2. } else { 1. };
                for column in 0..columns as i32 {
                    let height = first_height + 2. * column as f32;
                    let y = bounds.top() + device((thickness - height) / 2.);
                    let left_x = bounds.left() + device(first_column + column as f32);
                    let right_x = bounds.right() - device(first_column + column as f32 + 1.);
                    for x in [left_x, right_x] {
                        window.paint_quad(fill(Bounds { origin: point(x, y), size: size(device(1.), device(height)) }, color));
                    }
                }

                let part_at = move |position: Point<Pixels>| {
                    let x = f32::from(position.x - bounds.left());
                    if x < geometry.track_top {
                        BarPart::Up
                    } else if x >= geometry.track_top + geometry.track_len {
                        BarPart::Down
                    } else if x < geometry.thumb_top {
                        BarPart::TrackAbove
                    } else if x < geometry.thumb_top + geometry.thumb_len {
                        BarPart::Thumb
                    } else {
                        BarPart::TrackBelow
                    }
                };
                {
                    let (state, handle, hitbox) = (state.clone(), handle.clone(), hitbox.clone());
                    window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                        if phase != DispatchPhase::Bubble || event.button != MouseButton::Left || !hitbox.is_hovered(window) {
                            return;
                        }
                        cx.stop_propagation();
                        window.capture_pointer(hitbox.id);
                        let part = part_at(event.position);
                        if part == BarPart::Thumb {
                            state.borrow_mut().drag = Some(f32::from(event.position.x - bounds.left()) - geometry.thumb_top);
                            return;
                        }
                        let view = state.borrow().view;
                        step(&handle, part, view, cx);
                        let pointer_x = f32::from(event.position.x - bounds.left());
                        let task = window.spawn(cx, {
                            let handle = handle.clone();
                            async move |cx| {
                                cx.background_executor().timer(REPEAT_DELAY).await;
                                loop {
                                    let keep_going = cx
                                        .update(|_, cx| {
                                            // The track repeats until the thumb reaches the pointer.
                                            let (visible, content, position) = extent(&handle);
                                            let now = BarGeometry::new(width, content * width / visible.max(1.), position * width / visible.max(1.), bar);
                                            let reached = match part {
                                                BarPart::TrackAbove => pointer_x >= now.thumb_top,
                                                BarPart::TrackBelow => pointer_x < now.thumb_top + now.thumb_len,
                                                _ => false,
                                            };
                                            let at_end = position <= 0. && matches!(part, BarPart::Up | BarPart::TrackAbove)
                                                || position >= (content - visible).max(0.) && matches!(part, BarPart::Down | BarPart::TrackBelow);
                                            if !reached && !at_end {
                                                step(&handle, part, view, cx);
                                            }
                                            !reached && !at_end
                                        })
                                        .unwrap_or(false);
                                    if !keep_going {
                                        break;
                                    }
                                    cx.background_executor().timer(REPEAT_EVERY).await;
                                }
                            }
                        });
                        state.borrow_mut().repeat = Some(task);
                    });
                }
                {
                    let (state, handle) = (state.clone(), handle.clone());
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                        if phase != DispatchPhase::Bubble {
                            return;
                        }
                        let (grab, view) = {
                            let state = state.borrow();
                            (state.drag, state.view)
                        };
                        let Some(grab) = grab else { return };
                        let thumb_left = f32::from(event.position.x - bounds.left()) - grab;
                        set_position(&handle, geometry.position_for(thumb_left, max), view, cx);
                        cx.stop_propagation();
                    });
                }
                {
                    let state = state.clone();
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, window, _| {
                        if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                            return;
                        }
                        let mut state = state.borrow_mut();
                        if state.drag.take().is_some() || state.repeat.take().is_some() {
                            window.release_pointer();
                        }
                    });
                }
            },
        )
        .w_full()
        .h(px(if overflowing { bar } else { 0. }))
        .flex_none()
        .when(self.corner && overflowing, |this| this.mr(px(bar)))
    }
}
