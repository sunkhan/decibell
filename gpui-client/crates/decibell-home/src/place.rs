//! The profile popup's placement: opens cleanly into the canvas area beside the clicked anchor
//! (`PopupSide::Right` from a left sidebar or chat; `PopupSide::Left` from a right-hand member
//! list or friends rail), optionally flipping to `flip_x` on the opposite side before falling back
//! to clamping 16 px inside the visible window. Measured in the frame it opens so there is no
//! jump.

use decibell_model::stores::overlays::PopupSide;
use decibell_ui::visible_window_bounds;
use gpui::{
    AnyElement, App, Bounds, Display, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId,
    ParentElement, Pixels, Point, Position, Style, Window, point, px,
};

/// The popup's margin from the window's edges.
const EDGE: f32 = 16.;

pub struct Clamped {
    anchor: Point<Pixels>,
    side: PopupSide,
    flip_x: Option<f32>,
    children: Vec<AnyElement>,
}

impl Clamped {
    pub fn new(anchor: Point<Pixels>, side: PopupSide, flip_x: Option<f32>) -> Self {
        Self { anchor, side, flip_x, children: Vec::new() }
    }
}

/// Where a card of `size` opened at `anchor` goes inside `viewport` (window coordinates).
pub fn clamp_popup(
    anchor: Point<Pixels>,
    side: PopupSide,
    flip_x: Option<f32>,
    size: gpui::Size<Pixels>,
    viewport: Bounds<Pixels>,
) -> Point<Pixels> {
    let (x, y) = (f32::from(anchor.x - viewport.origin.x), f32::from(anchor.y - viewport.origin.y));
    let (vw, vh) = (f32::from(viewport.size.width), f32::from(viewport.size.height));
    let (w, h) = (f32::from(size.width), f32::from(size.height));
    let flip = flip_x.map(|fx| fx - f32::from(viewport.origin.x));
    let max_left = (vw - w - EDGE).max(EDGE);

    let raw_left = match side {
        PopupSide::Right => {
            if x + w <= vw - EDGE {
                x
            } else if let Some(fx) = flip
                && fx - w >= EDGE
            {
                fx - w
            } else {
                x
            }
        }
        PopupSide::Left => {
            let preferred = x - w;
            if preferred >= EDGE {
                preferred
            } else if let Some(fx) = flip
                && fx + w <= vw - EDGE
            {
                fx
            } else {
                preferred
            }
        }
    };
    let left = raw_left.clamp(EDGE, max_left);
    let top = EDGE.max(y.min(vh - h - EDGE));
    point(viewport.origin.x + px(left.round()), viewport.origin.y + px(top.round()))
}

impl ParentElement for Clamped {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements)
    }
}

impl Element for Clamped {
    type RequestLayoutState = Vec<LayoutId>;
    type PrepaintState = ();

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
    ) -> (LayoutId, Self::RequestLayoutState) {
        let children: Vec<LayoutId> = self.children.iter_mut().map(|child| child.request_layout(window, cx)).collect();
        let style = Style { position: Position::Absolute, display: Display::Flex, ..Style::default() };
        (window.request_layout(style, children.iter().copied(), cx), children)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        children: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(child) = children.iter().map(|id| window.layout_bounds(*id)).reduce(|a, b| a.union(&b)) else {
            return;
        };
        let origin = clamp_popup(self.anchor, self.side, self.flip_x, child.size, visible_window_bounds(window, cx));
        let offset = origin - child.origin;
        window.with_element_offset(point(offset.x.round(), offset.y.round()), |window| {
            for child in &mut self.children {
                child.prepaint(window, cx);
            }
        });
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        for child in &mut self.children {
            child.paint(window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::size;

    use super::*;

    #[test]
    fn popup_places_in_canvas_beside_sidebars_and_clamps() {
        let viewport = Bounds { origin: point(px(10.), px(10.)), size: size(px(1280.), px(768.)) };
        let card = size(px(300.), px(400.));
        // Left sidebar (voice member): opens to the right of the sidebar into the canvas.
        assert_eq!(clamp_popup(point(px(268.), px(160.)), PopupSide::Right, None, card, viewport), point(px(268.), px(160.)));
        // Right sidebar (member list starting at x=1030, anchor at 1030 - 12 = 1018): opens to
        // the left of the member list so its right edge stays at 1018 (never covering the list).
        assert_eq!(clamp_popup(point(px(1018.), px(160.)), PopupSide::Left, None, card, viewport), point(px(718.), px(160.)));
        // Right-side tile with flip_x: flips to the left of the tile when there isn't room on the right.
        assert_eq!(clamp_popup(point(px(1200.), px(110.)), PopupSide::Right, Some(900.), card, viewport), point(px(600.), px(110.)));
        // Without flip_x near the right edge: pulled left to 16 px inside.
        assert_eq!(clamp_popup(point(px(1200.), px(110.)), PopupSide::Right, None, card, viewport).x, px(10. + 1280. - 300. - 16.));
        // Near the bottom: pulled up so the whole card shows, 16 px inside.
        assert_eq!(clamp_popup(point(px(110.), px(700.)), PopupSide::Right, None, card, viewport).y, px(10. + 768. - 400. - 16.));
        // Taller than the window: pinned 16 px from the top.
        assert_eq!(clamp_popup(point(px(110.), px(700.)), PopupSide::Right, None, size(px(300.), px(900.)), viewport).y, px(26.));
    }
}
