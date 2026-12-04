//! Icons: the bundled SVGs, rasterised by GPUI at device-pixel size and tinted when drawn.

use std::cell::RefCell;
use std::collections::HashMap;

use gpui::{App, Hsla, IntoElement, Pixels, RenderOnce, SharedString, Window, prelude::*, px, svg};

include!(concat!(env!("OUT_DIR"), "/icon_names.rs"));

/// An icon from `gpui-client/assets/icons`, by name: `Icon::new(IconName::Close)`.
///
/// 16 px and the inherited text colour unless told otherwise (`currentColor` in the SVG). The
/// renderer's glyphs are stroked at the width written in their file (lucide's 2, the Select
/// chevron's 2.5, …); `.stroke_width(w)` redraws one at another width in its 24-unit box
/// (lucide-react's `strokeWidth`, the voice stage's `bold` 2.5).
///
/// ```ignore
/// Icon::new(IconName::StageMic).size(px(18.)).stroke_width(2.5).color(theme.color_text_secondary)
/// ```
#[derive(IntoElement)]
pub struct Icon {
    name: IconName,
    size: Pixels,
    color: Option<Hsla>,
    stroke_width: Option<f32>,
    group_hover: Option<(SharedString, Hsla)>,
}

impl Icon {
    pub fn new(name: IconName) -> Self {
        Self {
            name,
            size: px(16.),
            color: None,
            stroke_width: None,
            group_hover: None,
        }
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    /// The stroke width in the icon's own units (24 for most), replacing the file's.
    pub fn stroke_width(mut self, stroke_width: f32) -> Self {
        self.stroke_width = Some(stroke_width);
        self
    }

    /// The colour while the pointer is over the ancestor that called `.group(group)`.
    pub fn group_hover(mut self, group: impl Into<SharedString>, color: Hsla) -> Self {
        self.group_hover = Some((group.into(), color));
        self
    }
}

thread_local! {
    /// Asset paths with a stroke option, built once per (icon, option) and shared after: an icon
    /// painted every frame (the list's hover actions, a code block's buttons, every kit `Icon` in
    /// the Pure Black themes) costs a map lookup, not a `String` (audit 2, B-11). The options are
    /// a handful of widths and one scale per theme: a few hundred paths at most.
    static PATHS: RefCell<HashMap<(IconName, bool, u32), SharedString>> = RefCell::new(HashMap::new());
}

/// `name`'s path with `#stroke-width=` (`scale` false) or `#stroke-scale=` (true) `value`.
fn stroke_path(name: IconName, scale: bool, value: f32) -> SharedString {
    PATHS.with(|paths| {
        paths
            .borrow_mut()
            .entry((name, scale, value.to_bits()))
            .or_insert_with(|| {
                let option = if scale { "scale" } else { "width" };
                format!("{}#stroke-{option}={value}", name.path()).into()
            })
            .clone()
    })
}

/// The asset path of `name` drawn at `stroke_width` (see [`crate::Assets`]).
pub(crate) fn icon_path(name: IconName, stroke_width: Option<f32>) -> SharedString {
    match stroke_width {
        Some(width) => stroke_path(name, false, width),
        None => SharedString::new_static(name.path()),
    }
}

/// The asset path of `name` with its strokes scaled by `scale` (a theme's `icon_stroke_scale`),
/// or the file as it is.
pub fn scaled_icon_path(name: IconName, scale: Option<f32>) -> SharedString {
    match scale {
        Some(scale) => stroke_path(name, true, scale),
        None => SharedString::new_static(name.path()),
    }
}

/// The path an [`Icon`] without a width of its own paints `name` with in the current theme: for
/// elements that paint icons themselves (`window.paint_svg`).
pub fn themed_icon_path(name: IconName, cx: &App) -> SharedString {
    scaled_icon_path(name, cx.try_global::<crate::Theme>().and_then(|theme| theme.style.icon_stroke_scale))
}

impl RenderOnce for Icon {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // GPUI's svg paints nothing without a colour of its own.
        let color = self.color.unwrap_or_else(|| window.text_style().color);
        let path: SharedString = match self.stroke_width {
            Some(width) => icon_path(self.name, Some(width)),
            None => themed_icon_path(self.name, cx),
        };
        svg()
            .path(path)
            .size(self.size)
            .flex_none()
            .text_color(color)
            .when_some(self.group_hover, |this, (group, color)| {
                this.group_hover(group, move |style| style.text_color(color))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_name_has_its_file() {
        for name in IconName::ALL {
            assert!(
                crate::Assets
                    .load_icon(name.path())
                    .is_some_and(|bytes| bytes.starts_with(b"<")),
                "{name:?}"
            );
        }
        assert_eq!(IconName::WindowClose.path(), "icons/window/close.svg");
    }

    /// Every icon goes through GPUI's own SVG rasteriser and leaves ink (a file usvg can't read,
    /// or that draws nothing, would be an invisible icon).
    #[test]
    fn every_icon_rasterises() {
        let renderer = gpui::SvgRenderer::new(std::sync::Arc::new(crate::Assets));
        let mut failures = Vec::new();
        for name in IconName::ALL {
            let bytes = crate::Assets.load_icon(name.path()).unwrap();
            match renderer.render_single_frame(bytes, 1.) {
                Ok(image) => {
                    let ink = image
                        .as_bytes(0)
                        .is_some_and(|pixels| pixels.as_chunks::<4>().0.iter().any(|bgra| bgra[3] > 0));
                    if !ink {
                        failures.push(format!("{name:?}: no ink"));
                    }
                }
                Err(error) => failures.push(format!("{name:?}: {error}")),
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
