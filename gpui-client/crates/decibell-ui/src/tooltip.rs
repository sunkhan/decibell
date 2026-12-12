//! Tooltips.
//!
//! Both the settings rail's anchored [`Tooltip`] and the app-wide hover [`TitleTooltip`]
//! ([`title_tooltip`]) share the **Deep Ink** design: a deep lifted ink surface with a crisp
//! translucent hairline border, `radius_lg` corners, `FontRole::Channel` medium typography,
//! automatic mono keycap badges for trailing shortcuts like `Close (Esc)` or `Downloads (Ctrl+J)`,
//! automatic title/subtitle hierarchy for ` — ` / multi-line tips, and a snappy `115 ms` entrance
//! transition (disabled under `reduce_motion`).

use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, AnyElement, AnyView, App, AppContext as _, Bounds, Context,
    ElementId, Hsla, IntoElement, PathBuilder, Pixels, Render, RenderOnce, SharedString,
    TooltipPlacement, TooltipSide, Window, canvas, div, point, prelude::*, px,
};

use crate::motion::{self, Transition};
use crate::popover::{Placed, Placement};
use crate::{ActiveTheme as _, FontRole, Label, Theme};

/// Deep Ink surface tokens derived from the active theme so tooltips remain crisp across both
/// dark and light themes while standing cleanly off `bg_darkest` and `bg_mid`.
struct TooltipPalette {
    bg: Hsla,
    border: Hsla,
    kbd_bg: Hsla,
    kbd_border: Hsla,
}

fn palette(theme: &Theme) -> TooltipPalette {
    TooltipPalette {
        bg: motion::mix(theme.color_bg_darkest, theme.color_bg_dark, 0.35),
        border: motion::mix(theme.color_border, theme.color_text_primary, 0.14),
        kbd_bg: Hsla { a: 0.07, ..theme.color_text_primary },
        kbd_border: Hsla { a: 0.13, ..theme.color_text_primary },
    }
}

/// Entrance duration for [`TitleTooltip`].
const ENTER_DURATION: Duration = Duration::from_millis(95);

/// Seamless Discord-style rounded-tip triangular beak protruding from whichever edge of `card`
/// faces the anchor element. Overlaps the card's 1 px border so the interior joins cleanly with
/// no seam and a continuous 1 px hairline outline around the tip.
fn paint_beak(card: Bounds<Pixels>, placement: TooltipPlacement, bg: Hsla, border: Hsla, window: &mut Window) {
    const HALF: f32 = 6.0;
    const BEAK_H: f32 = 5.8;
    const TIP_R: f32 = 1.6;
    const CORNER_SAFE: f32 = 13.0;

    let w = f32::from(card.size.width);
    let h = f32::from(card.size.height);

    let pt = |along: f32, out: f32| match placement.side {
        TooltipSide::Top => {
            let safe = CORNER_SAFE.min(w / 2.);
            let cx = card.left() + px(f32::from(placement.beak_offset).clamp(safe, (w - safe).max(safe)));
            point(cx + px(along), card.bottom() + px(out))
        }
        TooltipSide::Bottom => {
            let safe = CORNER_SAFE.min(w / 2.);
            let cx = card.left() + px(f32::from(placement.beak_offset).clamp(safe, (w - safe).max(safe)));
            point(cx + px(along), card.top() - px(out))
        }
        TooltipSide::Right => {
            let safe = CORNER_SAFE.min(h / 2.);
            let cy = card.top() + px(f32::from(placement.beak_offset).clamp(safe, (h - safe).max(safe)));
            point(card.left() - px(out), cy + px(along))
        }
        TooltipSide::Left => {
            let safe = CORNER_SAFE.min(h / 2.);
            let cy = card.top() + px(f32::from(placement.beak_offset).clamp(safe, (h - safe).max(safe)));
            point(card.right() + px(out), cy + px(along))
        }
    };

    let mut outer = PathBuilder::fill();
    outer.move_to(pt(-HALF, -0.5));
    outer.line_to(pt(HALF, -0.5));
    outer.line_to(pt(TIP_R, BEAK_H - TIP_R));
    outer.curve_to(pt(-TIP_R, BEAK_H - TIP_R), pt(0., BEAK_H));
    outer.close();
    if let Ok(path) = outer.build() {
        window.paint_path(path, border);
    }

    let inner_half = HALF - 1.25;
    let inner_h = BEAK_H - 1.25;
    let inner_r = TIP_R * 0.72;
    let mut inner = PathBuilder::fill();
    inner.move_to(pt(-inner_half, -1.5));
    inner.line_to(pt(inner_half, -1.5));
    inner.line_to(pt(inner_half, -0.2));
    inner.line_to(pt(inner_r, inner_h - inner_r));
    inner.curve_to(pt(-inner_r, inner_h - inner_r), pt(0., inner_h));
    inner.line_to(pt(-inner_half, -0.2));
    inner.close();
    if let Ok(path) = inner.build() {
        window.paint_path(path, bg);
    }
}

/// A label beside an anchored element (e.g. settings rail items), 16 px to the right of `anchor`
/// and vertically centred on it, fading and gliding in smoothly. Render it every frame with
/// `shown` (draws nothing once faded out).
///
/// ```ignore
/// Tooltip::new(("rail-label", index), label, item_bounds).shown(hovered || focus_visible)
/// ```
#[derive(IntoElement)]
pub struct Tooltip {
    id: ElementId,
    label: SharedString,
    anchor: Bounds<Pixels>,
    shown: bool,
}

/// The label's height: `py-[6px]` (12) + `17 px` line + `2 px` border.
const HEIGHT: f32 = 12. + 17. + 2.;

impl Tooltip {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>, anchor: Bounds<Pixels>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            anchor,
            shown: false,
        }
    }

    pub fn shown(mut self, shown: bool) -> Self {
        self.shown = shown;
        self
    }
}

impl RenderOnce for Tooltip {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = motion::transition_flag(window, cx, (self.id.clone(), "shown"), self.shown, Transition::TAILWIND);
        if t <= 0. {
            return div().into_any_element();
        }
        let theme = cx.theme();
        let colors = palette(theme);
        let glide = if cx.reduce_motion() { 0. } else { -3. * (1. - t) };
        let origin = point(
            self.anchor.right() + px(12. + glide),
            (self.anchor.center().y - px(HEIGHT / 2.)).round(),
        );
        let bg = colors.bg;
        let border = colors.border;
        crate::layer::layer(
            5,
            Placed::new(Placement::At(origin)).child(
                div()
                    .relative()
                    .flex_none()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(border)
                    .bg(bg)
                    .px(px(11.))
                    .py(px(6.))
                    .shadow(theme.shadow_float.clone())
                    .opacity(t)
                    .child(
                        Label::new(self.label)
                            .font(FontRole::Channel)
                            .size(13.)
                            .weight(500.)
                            .line_height(17.)
                            .color(theme.color_text_bright)
                            .nowrap(),
                    )
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds, _, window, _| {
                                paint_beak(
                                    bounds,
                                    TooltipPlacement {
                                        side: TooltipSide::Right,
                                        beak_offset: bounds.size.height / 2.,
                                    },
                                    bg,
                                    border,
                                    window,
                                );
                            },
                        )
                        .absolute()
                        .inset_0(),
                    ),
            ),
        )
        .into_any_element()
    }
}

/// Maximum inner text width of a [`TitleTooltip`] before long text wraps.
const MAX_TEXT_WIDTH: f32 = 340.;

/// Gap between title text and an inline shortcut keycap badge.
const KBD_GAP: f32 = 7.;

/// The probe text key under which a drawn [`TitleTooltip`] records its text (self-tests only).
pub const TITLE_TOOLTIP_PROBE: &str = "title-tooltip";

/// Structured parts parsed out of a plain tooltip string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedTooltip<'a> {
    title: &'a str,
    shortcut: Option<&'a str>,
    subtitle: Option<&'a str>,
}

/// Returns true when `token` looks like a keyboard shortcut (e.g. `Esc`, `Enter`, `1`, `←`,
/// `Ctrl+J`, `Alt+↑/↓`) rather than prose like `AFK` or `2.4 MB`.
fn is_shortcut_token(token: &str) -> bool {
    if token.is_empty() || token.len() > 20 || token.contains(char::is_whitespace) {
        return false;
    }
    if let Some((prefix, rest)) = token.split_once('+') {
        let valid_mod = matches!(
            prefix,
            "Ctrl" | "Alt" | "Shift" | "Cmd" | "Super" | "Meta" | "Win" | "⌘" | "⌃" | "⌥" | "⇧"
        );
        return valid_mod && !rest.is_empty();
    }
    matches!(
        token,
        "Esc"
            | "Enter"
            | "Return"
            | "Tab"
            | "Space"
            | "Del"
            | "Delete"
            | "Backspace"
            | "Home"
            | "End"
            | "PgUp"
            | "PgDn"
            | "F1"
            | "F2"
            | "F3"
            | "F4"
            | "F5"
            | "F6"
            | "F7"
            | "F8"
            | "F9"
            | "F10"
            | "F11"
            | "F12"
            | "←"
            | "→"
            | "↑"
            | "↓"
            | "←/→"
            | "↑/↓"
            | "+"
            | "-"
            | "?"
    ) || (token.len() == 1 && token.as_bytes()[0].is_ascii_digit())
}

/// Splits a trailing ` (Shortcut)` suffix from `line` if it holds a genuine keyboard shortcut.
fn split_shortcut(line: &str) -> (&str, Option<&str>) {
    if let Some(without_close) = line.strip_suffix(')')
        && let Some((head, kbd)) = without_close.rsplit_once(" (")
        && !head.trim().is_empty()
        && is_shortcut_token(kbd)
    {
        return (head, Some(kbd));
    }
    (line, None)
}

/// Parses a plain tooltip string into title, optional trailing keycap shortcut, and optional
/// secondary subtitle (split on `\n` or `" — "`).
fn parse_tooltip(raw: &str) -> ParsedTooltip<'_> {
    if let Some((first, rest)) = raw.split_once('\n') {
        let first_trimmed = first.trim();
        let rest_trimmed = rest.trim();
        if !first_trimmed.is_empty() && !rest_trimmed.is_empty() && first_trimmed.len() <= 64 {
            let (title, shortcut) = split_shortcut(first_trimmed);
            return ParsedTooltip {
                title,
                shortcut,
                subtitle: Some(rest_trimmed),
            };
        }
    }
    if let Some((head, tail)) = raw.split_once(" — ") {
        let head_trimmed = head.trim();
        let tail_trimmed = tail.trim();
        if !head_trimmed.is_empty() && !tail_trimmed.is_empty() && head_trimmed.len() <= 64 {
            let (title, shortcut) = split_shortcut(head_trimmed);
            return ParsedTooltip {
                title,
                shortcut,
                subtitle: Some(tail_trimmed),
            };
        }
    }
    let (title, shortcut) = split_shortcut(raw);
    ParsedTooltip {
        title,
        shortcut,
        subtitle: None,
    }
}

/// The view behind [`title_tooltip`].
pub struct TitleTooltip {
    text: SharedString,
}

impl Render for TitleTooltip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The text of the `title=` tooltip drawn last, for the self-tests (a test clears it, points
        // at an element and reads what its tooltip says; nothing unless probes are on).
        decibell_harness::probes::text(TITLE_TOOLTIP_PROBE, &self.text);

        let parsed = parse_tooltip(&self.text);
        let theme = cx.theme();
        let colors = palette(theme);
        let text_bright = theme.color_text_bright;
        let text_secondary = theme.color_text_secondary;
        let radius = theme.radius_lg;
        let shadow = theme.shadow_float.clone();
        let has_subtitle = parsed.subtitle.is_some();

        let title_label = Label::new(SharedString::from(parsed.title.to_string()))
            .font(FontRole::Channel)
            .size(12.5)
            .weight(500.)
            .line_height(16.5)
            .tracking(-0.005)
            .color(text_bright);

        let title_natural = title_label.measure_unwrapped_width(window, cx);

        let kbd_info = parsed.shortcut.map(|kbd| {
            let lbl = Label::new(SharedString::from(kbd.to_string()))
                .font(FontRole::Mono)
                .size(10.5)
                .weight(500.)
                .line_height(11.)
                .color(text_secondary)
                .nowrap();
            let w = lbl.measure_unwrapped_width(window, cx) + 12.; // 5px px * 2 + 2px border
            (lbl, w)
        });

        let sub_info = parsed.subtitle.map(|sub| {
            let lbl = Label::new(SharedString::from(sub.to_string()))
                .font(FontRole::Sans)
                .size(11.5)
                .weight(400.)
                .line_height(16.)
                .color(text_secondary);
            let w = lbl.measure_unwrapped_width(window, cx);
            (lbl, w, sub.contains('\n'))
        });

        let kbd_total = kbd_info.as_ref().map_or(0., |(_, w)| KBD_GAP + w);
        let title_row_natural = title_natural + kbd_total;
        let sub_natural = sub_info.as_ref().map_or(0., |(_, w, _)| *w);
        let max_natural = title_row_natural.max(sub_natural);
        let needs_wrap = parsed.title.contains('\n')
            || sub_info.as_ref().is_some_and(|(_, _, ml)| *ml)
            || max_natural > MAX_TEXT_WIDTH;

        let build_kbd = |lbl: Label| {
            div()
                .flex_none()
                .rounded(px(4.))
                .border_1()
                .border_color(colors.kbd_border)
                .bg(colors.kbd_bg)
                .px(px(5.))
                .py(px(2.5))
                .child(lbl)
        };

        // GPUI lays out tooltips with `AvailableSpace::min_size()` (MinContent), which would
        // collapse wrapping text to a single word per line. Keep normal tooltips unwrapped with
        // `.nowrap()`, and give genuinely wide / multi-line tooltips an explicit clamped width.
        let content: AnyElement = if !needs_wrap {
            let title_row: AnyElement = match kbd_info {
                Some((kbd_lbl, _)) => div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(KBD_GAP))
                    .child(title_label.nowrap())
                    .child(build_kbd(kbd_lbl))
                    .into_any_element(),
                None => title_label.nowrap().into_any_element(),
            };
            match sub_info {
                Some((sub_lbl, _, _)) => div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(title_row)
                    .child(sub_lbl.nowrap())
                    .into_any_element(),
                None => title_row,
            }
        } else {
            let box_width = max_natural.ceil().clamp(1., MAX_TEXT_WIDTH);
            let title_row: AnyElement = match kbd_info {
                Some((kbd_lbl, kbd_w)) => {
                    let text_w = (box_width - KBD_GAP - kbd_w).max(60.);
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(KBD_GAP))
                        .child(div().w(px(text_w)).child(title_label.pre_wrap()))
                        .child(build_kbd(kbd_lbl))
                        .into_any_element()
                }
                None => div().w(px(box_width)).child(title_label.pre_wrap()).into_any_element(),
            };
            match sub_info {
                Some((sub_lbl, _, _)) => div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .w(px(box_width))
                    .child(title_row)
                    .child(sub_lbl.pre_wrap())
                    .into_any_element(),
                None => title_row,
            }
        };

        let bg = colors.bg;
        let border = colors.border;
        let card = div()
            .relative()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .bg(bg)
            .px(px(11.))
            .py(px(if has_subtitle { 7. } else { 6. }))
            .shadow(shadow)
            .child(content)
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        if let Some(placement) = window.tooltip_placement() {
                            paint_beak(bounds, placement, bg, border, window);
                        }
                    },
                )
                .absolute()
                .inset_0(),
            );

        if cx.reduce_motion() {
            card.into_any_element()
        } else {
            card.with_animation(
                ("title-tooltip-in", cx.entity_id()),
                Animation::new(ENTER_DURATION).with_easing(motion::POP.easing()),
                |el, t| el.opacity(t).top(px(2. * (1. - t))),
            )
            .into_any_element()
        }
    }
}

/// A `title=` tooltip for GPUI's `.tooltip(…)` on an element with an id (shown after 500 ms at
/// the pointer, one at a time).
///
/// ```ignore
/// div().id("mute").tooltip(title_tooltip("Mute"))
/// ```
pub fn title_tooltip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |_, cx| cx.new(|_| TitleTooltip { text: text.clone() }).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shortcuts_without_false_positives() {
        assert_eq!(
            parse_tooltip("Close (Esc)"),
            ParsedTooltip { title: "Close", shortcut: Some("Esc"), subtitle: None }
        );
        assert_eq!(
            parse_tooltip("Downloads (Ctrl+J)"),
            ParsedTooltip { title: "Downloads", shortcut: Some("Ctrl+J"), subtitle: None }
        );
        assert_eq!(
            parse_tooltip("Drag to reorder (Alt+↑/↓)"),
            ParsedTooltip { title: "Drag to reorder", shortcut: Some("Alt+↑/↓"), subtitle: None }
        );
        assert_eq!(
            parse_tooltip("Actual size (1)"),
            ParsedTooltip { title: "Actual size", shortcut: Some("1"), subtitle: None }
        );
        assert_eq!(
            parse_tooltip("Previous (←)"),
            ParsedTooltip { title: "Previous", shortcut: Some("←"), subtitle: None }
        );
        // Non-shortcut parentheses must remain intact.
        assert_eq!(
            parse_tooltip("Mert (AFK)"),
            ParsedTooltip { title: "Mert (AFK)", shortcut: None, subtitle: None }
        );
        assert_eq!(
            parse_tooltip("archive.zip (2.4 MB)"),
            ParsedTooltip { title: "archive.zip (2.4 MB)", shortcut: None, subtitle: None }
        );
    }

    #[test]
    fn parses_em_dash_and_multiline_subtitles() {
        assert_eq!(
            parse_tooltip("Music / Studio Mode — unprocessed stereo audio"),
            ParsedTooltip {
                title: "Music / Studio Mode",
                shortcut: None,
                subtitle: Some("unprocessed stereo audio"),
            }
        );
        assert_eq!(
            parse_tooltip("Mute (Ctrl+M)\nClick to silence microphone"),
            ParsedTooltip {
                title: "Mute",
                shortcut: Some("Ctrl+M"),
                subtitle: Some("Click to silence microphone"),
            }
        );
    }
}
