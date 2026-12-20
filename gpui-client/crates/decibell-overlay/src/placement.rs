//! Placement math, Wayland layer-shell anchor mapping, and outer-limit drag clamping for
//! independent overlay zones.

use std::rc::Rc;

use decibell_core::config::{OverlayAnchor, OverlayPlacement};
use gpui::{App, Bounds, Pixels, PlatformDisplay, Point, Size, point, px};

/// Fixed outer margin (logical px) that overlay elements cannot leave on any monitor edge.
pub const OVERLAY_EDGE_INSET_PX: f32 = 16.0;

/// Whether the given anchor sits on the right side of the monitor.
pub fn is_right_aligned(anchor: OverlayAnchor) -> bool {
    matches!(
        anchor,
        OverlayAnchor::TopRight | OverlayAnchor::MiddleRight | OverlayAnchor::BottomRight
    )
}

/// Whether the given anchor sits on the bottom edge of the monitor.
pub fn is_bottom_aligned(anchor: OverlayAnchor) -> bool {
    matches!(
        anchor,
        OverlayAnchor::BottomLeft | OverlayAnchor::BottomCenter | OverlayAnchor::BottomRight
    )
}

/// Computes exact screen-space bounds inside `display_bounds` for an overlay widget of
/// `widget_size` placed at `placement`, clamping strictly inside [`OVERLAY_EDGE_INSET_PX`].
pub fn compute_window_bounds(
    display_bounds: Bounds<Pixels>,
    widget_size: Size<Pixels>,
    placement: &OverlayPlacement,
) -> Bounds<Pixels> {
    let p = placement.clamped();
    let dx = f32::from(display_bounds.origin.x);
    let dy = f32::from(display_bounds.origin.y);
    let dw = f32::from(display_bounds.size.width).max(1.0);
    let dh = f32::from(display_bounds.size.height).max(1.0);
    let ww = f32::from(widget_size.width).max(1.0).min(dw);
    let wh = f32::from(widget_size.height).max(1.0).min(dh);

    let inset_x = OVERLAY_EDGE_INSET_PX.min((dw - ww).max(0.0) * 0.5);
    let inset_y = OVERLAY_EDGE_INSET_PX.min((dh - wh).max(0.0) * 0.5);

    let raw_x = match p.anchor {
        OverlayAnchor::TopLeft | OverlayAnchor::MiddleLeft | OverlayAnchor::BottomLeft => {
            dx + p.offset_x
        }
        OverlayAnchor::TopCenter | OverlayAnchor::Center | OverlayAnchor::BottomCenter => {
            dx + (dw - ww) * 0.5 + p.offset_x
        }
        OverlayAnchor::TopRight | OverlayAnchor::MiddleRight | OverlayAnchor::BottomRight => {
            dx + dw - ww - p.offset_x
        }
    };

    let raw_y = match p.anchor {
        OverlayAnchor::TopLeft | OverlayAnchor::TopCenter | OverlayAnchor::TopRight => {
            dy + p.offset_y
        }
        OverlayAnchor::MiddleLeft | OverlayAnchor::Center | OverlayAnchor::MiddleRight => {
            dy + (dh - wh) * 0.5 + p.offset_y
        }
        OverlayAnchor::BottomLeft | OverlayAnchor::BottomCenter | OverlayAnchor::BottomRight => {
            dy + dh - wh - p.offset_y
        }
    };

    let min_x = dx + inset_x;
    let max_x = (dx + dw - ww - inset_x).max(min_x);
    let min_y = dy + inset_y;
    let max_y = (dy + dh - wh - inset_y).max(min_y);

    let x = raw_x.clamp(min_x, max_x);
    let y = raw_y.clamp(min_y, max_y);
    Bounds::new(point(px(x.round()), px(y.round())), widget_size)
}

/// Maps an [`OverlayPlacement`] to Wayland `zwlr_layer_shell_v1` anchor edges and
/// CSS-order `(top, right, bottom, left)` margins so top anchors grow downward and bottom
/// anchors grow upward naturally.
#[cfg(target_os = "linux")]
pub fn layer_shell_anchor_and_margin(
    placement: &OverlayPlacement,
) -> (gpui::layer_shell::Anchor, (Pixels, Pixels, Pixels, Pixels)) {
    use gpui::layer_shell::Anchor;

    let p = placement.clamped();
    let ox = px(p.offset_x.round());
    let oy = px(p.offset_y.round());
    let zero = px(0.0);

    match p.anchor {
        OverlayAnchor::TopLeft => (Anchor::TOP | Anchor::LEFT, (oy, zero, zero, ox)),
        OverlayAnchor::TopCenter => (Anchor::TOP, (oy, zero, zero, zero)),
        OverlayAnchor::TopRight => (Anchor::TOP | Anchor::RIGHT, (oy, ox, zero, zero)),
        OverlayAnchor::MiddleLeft => (Anchor::LEFT, (zero, zero, zero, ox)),
        OverlayAnchor::Center => (Anchor::empty(), (zero, zero, zero, zero)),
        OverlayAnchor::MiddleRight => (Anchor::RIGHT, (zero, ox, zero, zero)),
        OverlayAnchor::BottomLeft => (Anchor::BOTTOM | Anchor::LEFT, (zero, zero, oy, ox)),
        OverlayAnchor::BottomCenter => (Anchor::BOTTOM, (zero, zero, oy, zero)),
        OverlayAnchor::BottomRight => (Anchor::BOTTOM | Anchor::RIGHT, (zero, ox, oy, zero)),
    }
}

/// Result of clamping a dragged overlay rectangle strictly inside the monitor's outer limits.
#[derive(Debug, Clone, PartialEq)]
pub struct ClampResult {
    /// Nearest corner placement preserving the exact clamped pixel position.
    pub placement: OverlayPlacement,
    /// Clamped top-left origin in display-local logical pixels.
    pub origin: Point<Pixels>,
}

/// Clamps a dragged widget's top-left corner strictly inside `edge_inset` of `display_size`
/// with zero snapping, returning both the visual origin and the matching [`OverlayPlacement`].
pub fn clamp_drag_position(
    display_size: Size<Pixels>,
    widget_size: Size<Pixels>,
    top_left: Point<Pixels>,
    edge_inset: f32,
) -> ClampResult {
    let dw = f32::from(display_size.width).max(1.0);
    let dh = f32::from(display_size.height).max(1.0);
    let ww = f32::from(widget_size.width).max(1.0).min(dw);
    let wh = f32::from(widget_size.height).max(1.0).min(dh);

    let inset_x = edge_inset.max(0.0).min((dw - ww).max(0.0) * 0.5);
    let inset_y = edge_inset.max(0.0).min((dh - wh).max(0.0) * 0.5);
    let min_x = inset_x;
    let max_x = (dw - ww - inset_x).max(min_x);
    let min_y = inset_y;
    let max_y = (dh - wh - inset_y).max(min_y);

    let x = f32::from(top_left.x).clamp(min_x, max_x).round();
    let y = f32::from(top_left.y).clamp(min_y, max_y).round();

    let right = x + ww * 0.5 >= dw * 0.5;
    let bottom = y + wh * 0.5 >= dh * 0.5;

    let anchor = match (bottom, right) {
        (false, false) => OverlayAnchor::TopLeft,
        (false, true) => OverlayAnchor::TopRight,
        (true, false) => OverlayAnchor::BottomLeft,
        (true, true) => OverlayAnchor::BottomRight,
    };

    let offset_x = if right {
        (dw - ww - x).max(0.0).round()
    } else {
        x.max(0.0).round()
    };
    let offset_y = if bottom {
        (dh - wh - y).max(0.0).round()
    } else {
        y.max(0.0).round()
    };

    ClampResult {
        placement: OverlayPlacement {
            anchor,
            offset_x,
            offset_y,
        }
        .clamped(),
        origin: point(px(x), px(y)),
    }
}

/// Resolves the target monitor by saved UUID, falling back to the primary display (or first).
pub fn resolve_display(monitor_uuid: Option<&str>, cx: &App) -> Option<Rc<dyn PlatformDisplay>> {
    let displays = cx.displays();
    if let Some(target) = monitor_uuid.filter(|s| !s.is_empty())
        && let Some(found) = displays
            .iter()
            .find(|d| d.uuid().ok().is_some_and(|u| u.to_string() == target))
    {
        return Some(Rc::clone(found));
    }
    cx.primary_display().or_else(|| displays.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;

    fn bounds_xywh(b: Bounds<Pixels>) -> (f32, f32, f32, f32) {
        (
            f32::from(b.origin.x),
            f32::from(b.origin.y),
            f32::from(b.size.width),
            f32::from(b.size.height),
        )
    }

    #[test]
    fn compute_bounds_covers_all_nine_anchors_and_clamps() {
        let display = Bounds::new(point(px(1920.0), px(0.0)), size(px(1920.0), px(1080.0)));
        let widget = size(px(300.0), px(200.0));

        let cases = [
            (OverlayAnchor::TopLeft, 1936.0, 16.0),
            (OverlayAnchor::TopCenter, 1920.0 + 810.0 + 16.0, 16.0),
            (OverlayAnchor::TopRight, 1920.0 + 1920.0 - 300.0 - 16.0, 16.0),
            (OverlayAnchor::MiddleLeft, 1936.0, 440.0 + 16.0),
            (OverlayAnchor::Center, 1920.0 + 810.0 + 16.0, 440.0 + 16.0),
            (
                OverlayAnchor::MiddleRight,
                1920.0 + 1920.0 - 300.0 - 16.0,
                440.0 + 16.0,
            ),
            (OverlayAnchor::BottomLeft, 1936.0, 1080.0 - 200.0 - 16.0),
            (
                OverlayAnchor::BottomCenter,
                1920.0 + 810.0 + 16.0,
                1080.0 - 200.0 - 16.0,
            ),
            (
                OverlayAnchor::BottomRight,
                1920.0 + 1920.0 - 300.0 - 16.0,
                1080.0 - 200.0 - 16.0,
            ),
        ];

        for (anchor, want_x, want_y) in cases {
            let p = OverlayPlacement {
                anchor,
                offset_x: 16.0,
                offset_y: 16.0,
            };
            let got = bounds_xywh(compute_window_bounds(display, widget, &p));
            assert_eq!(got, (want_x, want_y, 300.0, 200.0), "anchor {anchor:?}");
        }

        // Extreme offsets clamp strictly inside OVERLAY_EDGE_INSET_PX.
        let extreme_max = OverlayPlacement {
            anchor: OverlayAnchor::TopLeft,
            offset_x: 5000.0,
            offset_y: 5000.0,
        };
        assert_eq!(
            bounds_xywh(compute_window_bounds(display, widget, &extreme_max)),
            (
                1920.0 + 1920.0 - 300.0 - OVERLAY_EDGE_INSET_PX,
                1080.0 - 200.0 - OVERLAY_EDGE_INSET_PX,
                300.0,
                200.0
            )
        );

        let extreme_zero = OverlayPlacement {
            anchor: OverlayAnchor::TopLeft,
            offset_x: 0.0,
            offset_y: 0.0,
        };
        assert_eq!(
            bounds_xywh(compute_window_bounds(display, widget, &extreme_zero)),
            (
                1920.0 + OVERLAY_EDGE_INSET_PX,
                OVERLAY_EDGE_INSET_PX,
                300.0,
                200.0
            )
        );
    }

    #[test]
    fn clamp_drag_enforces_outer_limits_without_snapping() {
        let display_size = size(px(1920.0), px(1080.0));
        let display_bounds = Bounds::new(Point::default(), display_size);
        let widget = size(px(300.0), px(200.0));

        // Past top-left clamps to (16, 16).
        let tl = clamp_drag_position(
            display_size,
            widget,
            point(px(-40.0), px(-20.0)),
            OVERLAY_EDGE_INSET_PX,
        );
        assert_eq!(tl.origin, point(px(16.0), px(16.0)));
        assert_eq!(tl.placement.anchor, OverlayAnchor::TopLeft);
        assert_eq!(tl.placement.offset_x, 16.0);
        assert_eq!(tl.placement.offset_y, 16.0);

        // Past bottom-right clamps to (1920 - 300 - 16, 1080 - 200 - 16).
        let br = clamp_drag_position(
            display_size,
            widget,
            point(px(2000.0), px(1200.0)),
            OVERLAY_EDGE_INSET_PX,
        );
        assert_eq!(br.origin, point(px(1604.0), px(864.0)));
        assert_eq!(br.placement.anchor, OverlayAnchor::BottomRight);
        assert_eq!(br.placement.offset_x, 16.0);
        assert_eq!(br.placement.offset_y, 16.0);

        // Near center stays exact without snapping.
        let free = clamp_drag_position(
            display_size,
            widget,
            point(px(806.0), px(520.0)),
            OVERLAY_EDGE_INSET_PX,
        );
        assert_eq!(free.origin, point(px(806.0), px(520.0)));
        assert_eq!(
            compute_window_bounds(display_bounds, widget, &free.placement).origin,
            free.origin
        );
    }

    #[test]
    fn alignment_helpers_match_sides() {
        assert!(is_right_aligned(OverlayAnchor::TopRight));
        assert!(is_right_aligned(OverlayAnchor::MiddleRight));
        assert!(is_right_aligned(OverlayAnchor::BottomRight));
        assert!(!is_right_aligned(OverlayAnchor::TopLeft));
        assert!(!is_right_aligned(OverlayAnchor::Center));

        assert!(is_bottom_aligned(OverlayAnchor::BottomLeft));
        assert!(is_bottom_aligned(OverlayAnchor::BottomCenter));
        assert!(is_bottom_aligned(OverlayAnchor::BottomRight));
        assert!(!is_bottom_aligned(OverlayAnchor::TopRight));
        assert!(!is_bottom_aligned(OverlayAnchor::MiddleLeft));
    }
}
