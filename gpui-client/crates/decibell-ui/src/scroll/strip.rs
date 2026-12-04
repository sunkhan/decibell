//! A row of items that scrolls sideways (the server bar's tiles, audit 2 A-15): no scrollbar, an
//! edge fade into the row's ground where items continue past it, the wheel in either axis animated
//! as [`super::ScrollArea`]'s ([`ScrollAnimator`]), touchpad deltas applied directly, and
//! [`StripHandle::reveal`] to keep an item in view (the active one, the focused one). Frames only
//! while a wheel animation runs; at rest it costs nothing.
//!
//! The row is laid out at its own width and clipped to the strip's width only (what its items
//! draw above and below, a glow, stays visible); at an end the row rests on, the clip reaches
//! `bleed` further out, so an item's glow there overlaps the neighbours as it would unclipped.
//!
//! ```ignore
//! ScrollStrip::new("server-bar-strip").track_scroll(&self.strip).h_full().flex_shrink()
//!     .item_gap(px(8.)).item_padding(px(8.)).fade(bar_ground).bleed(px(38.))
//!     .children(tiles)
//! self.strip.reveal(active_index); // after the active item changed
//! ```

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    AlignItems, AnyElement, App, Bounds, ContentMask, DispatchPhase, Display, Div, Element, ElementId, EntityId,
    FlexDirection, GlobalElementId, HitboxBehavior, Hsla, InspectorElementId, IntoElement, LayoutId, ParentElement, Pixels,
    RenderOnce, ScrollDelta, ScrollEvent, Stateful, Style, StyleRefinement, Styled, Window, canvas, div, fill, linear_color_stop,
    linear_gradient, point, prelude::*, px, relative, size,
};

use super::{ScrollAnimator, ScrollKind};

/// How wide the fade is where the row continues past an edge, and the room a revealed item gets
/// from an edge (so the fade never covers it).
pub const STRIP_FADE: f32 = 24.;
/// How far above and below the strip its items may draw (the clip is the strip's width only).
const TALL: f32 = 10_000.;

#[derive(Default)]
struct StripState {
    animator: ScrollAnimator,
    /// The strip's bounds in the last frame (window coordinates).
    viewport: Bounds<Pixels>,
    content_width: Pixels,
    /// The position the last frame drew (scrollLeft, on whole device pixels).
    drawn: f64,
    /// An item to bring into view at the next frame (its index among the strip's children).
    reveal: Option<usize>,
    /// The view to notify when the position changes outside a frame.
    view: Option<EntityId>,
}

/// The position of a [`ScrollStrip`], shared with the view that owns it (cheap to clone).
#[derive(Clone, Default)]
pub struct StripHandle(Rc<RefCell<StripState>>);

impl StripHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// scrollLeft as last drawn.
    pub fn offset(&self) -> Pixels {
        px(self.0.borrow().drawn as f32)
    }

    /// How far it can scroll (the row's width less the strip's), as last laid out.
    pub fn max_offset(&self) -> Pixels {
        px(self.0.borrow().animator.max_offset() as f32)
    }

    /// The strip in window coordinates, as last laid out.
    pub fn viewport_bounds(&self) -> Bounds<Pixels> {
        self.0.borrow().viewport
    }

    /// The row's width, as last laid out.
    pub fn content_width(&self) -> Pixels {
        self.0.borrow().content_width
    }

    /// At the next frame, scroll as little as possible so that child `index` shows whole, with
    /// [`STRIP_FADE`] of room from either edge (`scrollIntoView({ inline: "nearest" })`, no
    /// animation). Notify the view that draws the strip.
    pub fn reveal(&self, index: usize) {
        self.0.borrow_mut().reveal = Some(index);
    }

    /// Jumps to `offset` (no animation).
    pub fn scroll_to(&self, offset: Pixels) {
        self.0.borrow_mut().animator.jump_to(f32::from(offset) as f64);
    }
}

/// Where a reveal moves the position: the least move from `current` that shows `left..left +
/// width` (row px) with `margin` on each side of it, within `0..=max`.
pub(crate) fn reveal_position(current: f64, visible: f64, max: f64, left: f64, width: f64, margin: f64) -> f64 {
    let (start, end) = (left - margin, left + width + margin);
    let to = if start < current {
        start
    } else if end > current + visible {
        end - visible
    } else {
        current
    };
    to.clamp(0., max.max(0.))
}

/// Which edges fade at `position` (the row continues past them): (left, right).
pub(crate) fn fades(position: f64, max: f64) -> (bool, bool) {
    (position > 0.5, position < max - 0.5)
}

/// A wheel or touchpad event as a move along the row (+ = towards its end) and whether it is
/// precise: the horizontal axis when it has one, else the vertical (a plain wheel scrolls the row).
pub(crate) fn wheel_delta(delta: ScrollDelta) -> (f64, bool) {
    match delta {
        ScrollDelta::Lines(lines) => (ScrollAnimator::lines_to_px(if lines.x != 0. { lines.x } else { lines.y }), false),
        ScrollDelta::Pixels(pixels) => {
            let along = if pixels.x.abs() > pixels.y.abs() { pixels.x } else { pixels.y };
            (-(f32::from(along) as f64), true)
        }
    }
}

/// The horizontal scroller. Style it like a div (its width comes from the parent: `flex_1`,
/// `flex_shrink`; its height too); the items' spacing is [`Self::item_gap`] /
/// [`Self::item_padding`], not the div's.
#[derive(IntoElement)]
pub struct ScrollStrip {
    id: ElementId,
    handle: Option<StripHandle>,
    viewport: Stateful<Div>,
    children: Vec<AnyElement>,
    gap: Pixels,
    padding: Pixels,
    fade: Option<Hsla>,
    bleed: Pixels,
    probe: Option<gpui::SharedString>,
}

impl ScrollStrip {
    pub fn new(id: impl Into<ElementId>) -> Self {
        let id = id.into();
        Self {
            viewport: div().id(id.clone()),
            id,
            handle: None,
            children: Vec::new(),
            gap: px(0.),
            padding: px(0.),
            fade: None,
            bleed: px(0.),
            probe: None,
        }
    }

    /// Where the strip is, for the self-tests (`decibell_harness::probes`; nothing unless probes
    /// are on): its bounds, as items are clipped to them.
    pub fn probe(mut self, key: impl Into<gpui::SharedString>) -> Self {
        self.probe = decibell_harness::probes::enabled().then(|| key.into());
        self
    }

    /// Share the position with the owner (else it is kept in the strip's element state).
    pub fn track_scroll(mut self, handle: &StripHandle) -> Self {
        self.handle = Some(handle.clone());
        self
    }

    /// The space between two items.
    pub fn item_gap(mut self, gap: Pixels) -> Self {
        self.gap = gap;
        self
    }

    /// The space before the first item and after the last.
    pub fn item_padding(mut self, padding: Pixels) -> Self {
        self.padding = padding;
        self
    }

    /// The edges fade into `ground` (the colour behind the strip) where the row continues.
    pub fn fade(mut self, ground: Hsla) -> Self {
        self.fade = Some(ground);
        self
    }

    /// How far past an edge the row rests on its items may still draw (a glow).
    pub fn bleed(mut self, bleed: Pixels) -> Self {
        self.bleed = bleed;
        self
    }
}

impl Styled for ScrollStrip {
    fn style(&mut self) -> &mut StyleRefinement {
        self.viewport.style()
    }
}

impl ParentElement for ScrollStrip {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements)
    }
}

impl RenderOnce for ScrollStrip {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let handle = match self.handle {
            Some(handle) => handle,
            None => window.use_keyed_state((self.id.clone(), "strip"), cx, |_, _| StripHandle::new()).read(cx).clone(),
        };
        let state = handle.0.clone();
        let scale = window.scale_factor();
        let probe = self.probe;
        self.viewport
            .relative()
            .flex()
            // Narrower than its row: the row overflows it (clipped by the content below).
            .min_w_0()
            // First child: records the strip's bounds and listens for the wheel.
            .child({
                let state = state.clone();
                canvas(
                    {
                        let state = state.clone();
                        move |bounds, window, _| {
                            state.borrow_mut().viewport = bounds;
                            if let Some(key) = &probe {
                                decibell_harness::probes::record(key.clone(), bounds);
                            }
                            window.insert_hitbox(bounds, HitboxBehavior::Normal)
                        }
                    },
                    move |_, hitbox, window, _| {
                        state.borrow_mut().view = Some(window.current_view());
                        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                            if phase != DispatchPhase::Bubble || !hitbox.should_handle_scroll(window) {
                                return;
                            }
                            let (delta, precise) = wheel_delta(event.delta);
                            let mut state = state.borrow_mut();
                            let target = state.animator.target();
                            let can_move = (delta > 0. && target < state.animator.max_offset() - 0.5) || (delta < 0. && target > 0.5);
                            if !can_move {
                                return;
                            }
                            let now = cx.background_executor().now();
                            if precise {
                                state.animator.precise(now, delta);
                            } else {
                                state.animator.input(now, delta, ScrollKind::Wheel);
                            }
                            let view = state.view;
                            drop(state);
                            cx.stop_propagation();
                            if let Some(view) = view {
                                cx.notify(view);
                            }
                        });
                    },
                )
                .absolute()
                .inset_0()
            })
            .child(StripContent {
                children: self.children,
                state,
                gap: self.gap,
                padding: self.padding,
                fade: self.fade,
                bleed: self.bleed,
                scale,
            })
    }
}

/// The row: laid out at its own width and the strip's height, moved left by the position, clipped
/// to the strip's width.
struct StripContent {
    children: Vec<AnyElement>,
    state: Rc<RefCell<StripState>>,
    gap: Pixels,
    padding: Pixels,
    fade: Option<Hsla>,
    bleed: Pixels,
    scale: f32,
}

impl Element for StripContent {
    type RequestLayoutState = Vec<LayoutId>;
    type PrepaintState = ContentMask<Pixels>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Vec<LayoutId>) {
        let children: Vec<LayoutId> = self.children.iter_mut().map(|child| child.request_layout(window, cx)).collect();
        let mut style = Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: Some(AlignItems::Center),
            flex_shrink: 0.,
            ..Style::default()
        };
        style.size.height = relative(1.).into();
        style.gap.width = self.gap.into();
        style.padding.left = self.padding.into();
        style.padding.right = self.padding.into();
        (window.request_layout(style, children.iter().copied(), cx), children)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        children: &mut Vec<LayoutId>,
        window: &mut Window,
        cx: &mut App,
    ) -> ContentMask<Pixels> {
        let (position, mask) = {
            let mut state = self.state.borrow_mut();
            let viewport = state.viewport;
            let visible = f32::from(viewport.size.width) as f64;
            let content = f32::from(bounds.size.width) as f64;
            state.animator.set_max_offset((content - visible).max(0.));
            state.content_width = bounds.size.width;
            if let Some(index) = state.reveal.take()
                && let Some(id) = children.get(index)
            {
                let item = window.layout_bounds(*id);
                let left = f32::from(item.left() - bounds.left()) as f64;
                let to = reveal_position(
                    state.animator.target(),
                    visible,
                    state.animator.max_offset(),
                    left,
                    f32::from(item.size.width) as f64,
                    STRIP_FADE as f64,
                );
                state.animator.jump_to(to);
            }
            let now = cx.background_executor().now();
            let exact = state.animator.position(now);
            // Drawn on whole device pixels, as the compositor does.
            let position = (exact * self.scale as f64).round() / self.scale as f64;
            state.drawn = position;
            if state.animator.is_animating() {
                window.request_animation_frame();
            }
            let max = state.animator.max_offset();
            let (left_fades, right_fades) = fades(position, max);
            let left = if left_fades { px(0.) } else { self.bleed };
            let right = if right_fades { px(0.) } else { self.bleed };
            let mask = ContentMask {
                bounds: Bounds::from_corners(
                    point(viewport.left() - left, viewport.top() - px(TALL)),
                    point(viewport.right() + right, viewport.bottom() + px(TALL)),
                ),
            };
            (position, mask)
        };
        window.with_content_mask(Some(mask), |window| {
            window.with_element_offset(point(px(-position as f32), px(0.)), |window| {
                for child in &mut self.children {
                    child.prepaint(window, cx);
                }
            })
        });
        mask
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Vec<LayoutId>,
        mask: &mut ContentMask<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_content_mask(Some(*mask), |window| {
            for child in &mut self.children {
                child.paint(window, cx);
            }
        });
        let Some(ground) = self.fade else { return };
        let (viewport, position, max) = {
            let state = self.state.borrow();
            (state.viewport, state.drawn, state.animator.max_offset())
        };
        let (left, right) = fades(position, max);
        let width = px(STRIP_FADE).min(viewport.size.width / 2.);
        let clear = Hsla { a: 0., ..ground };
        if left {
            window.paint_quad(fill(
                Bounds { origin: viewport.origin, size: size(width, viewport.size.height) },
                linear_gradient(90., linear_color_stop(ground, 0.), linear_color_stop(clear, 1.)),
            ));
        }
        if right {
            window.paint_quad(fill(
                Bounds { origin: point(viewport.right() - width, viewport.top()), size: size(width, viewport.size.height) },
                linear_gradient(90., linear_color_stop(clear, 0.), linear_color_stop(ground, 1.)),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reveal_moves_as_little_as_it_can() {
        // A 400 px strip over a 1000 px row, at 0: an item at 500..628 comes in at the right
        // edge with the fade's room after it.
        assert_eq!(reveal_position(0., 400., 600., 500., 128., 24.), 500. + 128. + 24. - 400.);
        // Already in view: no move.
        assert_eq!(reveal_position(300., 400., 600., 400., 128., 24.), 300.);
        // Left of the view: its left edge (less the room) at the strip's left.
        assert_eq!(reveal_position(300., 400., 600., 200., 128., 24.), 176.);
        // Near an end: clamped (the first item, the last item).
        assert_eq!(reveal_position(300., 400., 600., 8., 128., 24.), 0.);
        assert_eq!(reveal_position(0., 400., 600., 864., 128., 24.), 600.);
        // A row that fits never moves.
        assert_eq!(reveal_position(0., 400., 0., 200., 128., 24.), 0.);
    }

    #[test]
    fn edges_fade_only_where_the_row_continues() {
        assert_eq!(fades(0., 0.), (false, false));
        assert_eq!(fades(0., 300.), (false, true));
        assert_eq!(fades(150., 300.), (true, true));
        assert_eq!(fades(300., 300.), (true, false));
    }

    #[test]
    fn the_wheel_scrolls_the_row_in_either_axis() {
        // A notch down (GPUI: -3 lines, + is up) moves towards the end; a notch up back.
        let (down, precise) = wheel_delta(ScrollDelta::Lines(point(0., -3.)));
        assert!(down > 0. && !precise);
        assert!(wheel_delta(ScrollDelta::Lines(point(0., 3.))).0 < 0.);
        // A horizontal notch wins over the vertical axis.
        assert!(wheel_delta(ScrollDelta::Lines(point(-3., 3.))).0 > 0.);
        // A touchpad swipe: its larger axis, applied directly.
        let (swipe, precise) = wheel_delta(ScrollDelta::Pixels(point(px(-40.), px(5.))));
        assert_eq!((swipe, precise), (40., true));
        assert_eq!(wheel_delta(ScrollDelta::Pixels(point(px(2.), px(-30.)))).0, 30.);
    }
}
