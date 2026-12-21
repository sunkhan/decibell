//! Declarative GPUI renderer and pure-Rust hover controller for stream plugin overlays.
//!
//! Zero per-frame WASM calls: mouse movement maps `(x, y)` through [`StreamZoom`]
//! into frame coordinates `(u, v)` and hit-tests cached hitboxes purely in Rust.
//! `on_hover` is queried lazily only when the hovered hitbox ID changes.

use decibell_model::Model;
use decibell_plugins::{OverlayCard, RichSpan, StatIcon, StatItem, StatusBadge, Tone, Widget};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, title_tooltip};
use gpui::{
    AnyElement, App, Bounds, Hsla, MouseButton, Pixels, Point, SharedString, div, hsla,
    prelude::*, px, rgb, svg,
};

use crate::scrim::{self, white};
use crate::zoom::StreamZoom;

const TOOLTIP_WIDTH: f32 = 368.;
const INSPECTOR_WIDTH: f32 = 316.;

const COOLDOWN_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 14 14"><path d="M7,7 L7,1 A6,6 0 1,1 1.8,10 Z" fill="#ffffff"/></svg>"##;
const CAST_RANGE_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 14 14"><path d="M5,1.5 A5.8,5.8 0 0,1 5,12.5 L5,9.9 A3.2,3.2 0 0,0 5,4.1 Z" fill="#ffffff"/></svg>"##;

/// Cached hover hit state for one stream video view (`FocusView` or `CallStage`).
#[derive(Default, Debug, Clone)]
pub struct HoverState {
    pub plugin_id: Option<String>,
    pub hitbox_id: Option<String>,
    pub card: Option<OverlayCard>,
    pub anchor_px: Option<(f32, f32, f32, f32)>,
}

impl HoverState {
    /// Clears hover state. Returns `true` only if something was actually cleared
    /// so callers avoid redundant `cx.notify()`.
    pub fn clear(&mut self) -> bool {
        if self.hitbox_id.is_none() && self.plugin_id.is_none() && self.card.is_none() {
            return false;
        }
        self.plugin_id = None;
        self.hitbox_id = None;
        self.card = None;
        self.anchor_px = None;
        true
    }

    /// Updates hover state from a pointer move over the video viewport.
    /// Returns `true` iff the visible tooltip state changed (caller should notify).
    #[allow(clippy::too_many_arguments)]
    pub fn update_pointer(
        &mut self,
        pos: Point<Pixels>,
        bounds: Bounds<Pixels>,
        picture: (u32, u32),
        zoom: &StreamZoom,
        suppressed: bool,
        model: &Model,
        cx: &App,
    ) -> bool {
        if suppressed {
            return self.clear();
        }
        let plugins = model.plugins.read(cx);
        if !plugins.overlay_visible() {
            return self.clear();
        }
        let Some((plugin_id, scene)) = plugins.active_overlay() else {
            return self.clear();
        };
        let Some((u, v)) = zoom.pointer_to_frame(pos, bounds, picture) else {
            return self.clear();
        };
        let frame_w = picture.0 as f32;
        let frame_h = picture.1 as f32;
        let Some(hb) = scene.hit_test(u, v, frame_w, frame_h) else {
            return self.clear();
        };

        // Fast path: moving within the same hitbox costs zero WASM calls and zero redraws.
        if self.plugin_id.as_deref() == Some(plugin_id)
            && self.hitbox_id.as_deref() == Some(hb.id.as_str())
        {
            return false;
        }

        let card = hb
            .card
            .clone()
            .or_else(|| plugins.query_hover(plugin_id, &hb.id));
        let viewport = (f32::from(bounds.size.width), f32::from(bounds.size.height));
        let anchor_px = zoom.frame_rect_to_viewport(hb.anchor.resolve(frame_w, frame_h), viewport, picture);

        self.plugin_id = Some(plugin_id.to_string());
        self.hitbox_id = Some(hb.id.clone());
        self.card = card;
        self.anchor_px = Some(anchor_px);
        true
    }

    /// Refreshes the currently hovered card in place when `PluginsStore` updates
    /// (e.g. patch data finishes loading under a stationary cursor). Clears hover
    /// if the overlay or hovered hitbox is no longer present.
    pub fn refresh_from_store(&mut self, model: &Model, cx: &App) {
        let (Some(pid), Some(hbid)) = (self.plugin_id.clone(), self.hitbox_id.clone()) else {
            return;
        };
        let plugins = model.plugins.read(cx);
        if !plugins.overlay_visible() {
            self.clear();
            return;
        }
        let Some((active_id, scene)) = plugins.active_overlay() else {
            self.clear();
            return;
        };
        if active_id != pid {
            self.clear();
            return;
        }
        let Some(hb) = scene.hitboxes.iter().find(|h| h.id == hbid) else {
            self.clear();
            return;
        };
        self.card = hb
            .card
            .clone()
            .or_else(|| plugins.query_hover(&pid, &hbid));
    }
}

/// Maps a semantic plugin [`Tone`] onto Dota 2's exact in-game tooltip palette.
pub fn tone_color(tone: Tone, cx: &App) -> Hsla {
    let theme = cx.theme();
    match tone {
        Tone::Primary => rgb(0xa5bbd4).into(),
        Tone::Muted => rgb(0x62768e).into(),
        Tone::Accent => theme.color_accent.into(),
        Tone::Positive => rgb(0x71ea73).into(),
        Tone::Warning => rgb(0xd94238).into(),
        Tone::Danger => rgb(0xe05252).into(),
        Tone::Gold => rgb(0xf2c446).into(),
        Tone::Mana => rgb(0x3ea8ff).into(),
        Tone::Cooldown => rgb(0xe8eef5).into(),
        Tone::Scepter => rgb(0x4ba3ff).into(),
        Tone::Shard => rgb(0xb57aff).into(),
        Tone::Facet => rgb(0xe8a838).into(),
    }
}

fn render_stat_icon(icon: StatIcon) -> AnyElement {
    match icon {
        StatIcon::Cooldown => div()
            .flex_none()
            .size(px(15.))
            .rounded(px(2.))
            .bg(rgb(0x282f36))
            .border_1()
            .border_color(rgb(0x0b0f13))
            .flex()
            .items_center()
            .justify_center()
            .child(
                svg()
                    .data(COOLDOWN_SVG)
                    .size(px(13.))
                    .text_color(rgb(0xebeff2)),
            )
            .into_any_element(),
        StatIcon::Mana => div()
            .flex_none()
            .size(px(15.))
            .rounded(px(2.))
            .bg(rgb(0x009ed2))
            .border_1()
            .border_color(rgb(0x081016))
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .h(px(2.))
                    .bg(hsla(195. / 360., 1., 0.72, 0.45)),
            )
            .into_any_element(),
        StatIcon::CastRange => div()
            .flex_none()
            .size(px(15.))
            .rounded(px(2.))
            .bg(rgb(0x1b2329))
            .border_1()
            .border_color(rgb(0x0b0f13))
            .flex()
            .items_center()
            .justify_center()
            .child(
                svg()
                    .data(CAST_RANGE_SVG)
                    .size(px(13.))
                    .text_color(rgb(0x52df24)),
            )
            .into_any_element(),
        StatIcon::Gold => div()
            .flex_none()
            .size(px(13.))
            .rounded_full()
            .bg(rgb(0xf2be36))
            .border_1()
            .border_color(rgb(0xffe680))
            .into_any_element(),
        StatIcon::Health => div()
            .flex_none()
            .size(px(15.))
            .rounded(px(2.))
            .bg(rgb(0x3ac258))
            .border_1()
            .border_color(rgb(0x0b0f13))
            .into_any_element(),
        StatIcon::Charges => div()
            .flex_none()
            .size(px(15.))
            .rounded(px(2.))
            .bg(rgb(0xe8a838))
            .border_1()
            .border_color(rgb(0x0b0f13))
            .into_any_element(),
    }
}

fn render_rich_spans(spans: &[RichSpan], size: f32, cx: &App) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_baseline()
        .gap(px(0.))
        .children(spans.iter().map(|sp| {
            let color: Hsla = if sp.dim {
                match sp.tone {
                    Some(Tone::Muted) | None => rgb(0x636e7b).into(),
                    Some(t) => tone_color(t, cx).opacity(0.72),
                }
            } else {
                sp.tone
                    .map(|t| tone_color(t, cx))
                    .unwrap_or_else(|| rgb(0xa5bbd4).into())
            };
            Label::new(SharedString::from(sp.text.clone()))
                .size(size)
                .weight(if sp.bold { 600. } else { 400. })
                .when(sp.italic, |l| l.italic())
                .color(color)
        }))
        .into_any_element()
}

fn render_stat_item(item: &StatItem, cx: &App) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(render_stat_icon(item.icon))
        .child(render_rich_spans(&item.spans, 12.5, cx))
        .into_any_element()
}

fn render_badge(badge: &StatusBadge, cx: &App) -> AnyElement {
    let color = tone_color(badge.tone, cx);
    div()
        .flex()
        .items_center()
        .px_1p5()
        .py(px(1.))
        .rounded(px(4.))
        .border_1()
        .border_color(color.opacity(0.45))
        .bg(color.opacity(0.14))
        .child(Label::new(SharedString::from(badge.label.clone())).size(10.).weight(600.).color(color).nowrap())
        .into_any_element()
}

pub fn render_widgets(widgets: &[Widget], cx: &App) -> Vec<AnyElement> {
    widgets.iter().map(|w| render_widget(w, cx)).collect()
}

fn render_widget(widget: &Widget, cx: &App) -> AnyElement {
    match widget {
        Widget::VStack { gap, children } => div()
            .flex()
            .flex_col()
            .gap(px((*gap).max(0.)))
            .children(render_widgets(children, cx))
            .into_any_element(),
        Widget::HStack { gap, children } => div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px((*gap).max(0.)))
            .children(render_widgets(children, cx))
            .into_any_element(),
        Widget::Panel {
            title,
            badge,
            tone,
            recessed,
            children,
        } => {
            if *recessed {
                return div()
                    .w_full()
                    .px(px(12.))
                    .py(px(9.))
                    .rounded(px(1.))
                    .bg(rgb(0x060a0d))
                    .border_1()
                    .border_color(rgb(0x141d24))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(render_widgets(children, cx))
                    .into_any_element();
            }
            if title.is_none() && tone.is_none() {
                return div()
                    .w_full()
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(1.))
                    .bg(rgb(0x19222b))
                    .border_1()
                    .border_color(rgb(0x222e3a))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(render_widgets(children, cx))
                    .into_any_element();
            }
            let accent = tone.map(|t| tone_color(t, cx));
            let panel_bg = accent
                .map(|c| c.opacity(0.08))
                .unwrap_or_else(|| Hsla::from(rgb(0x15202c)));
            let border_col = accent
                .map(|c| c.opacity(0.36))
                .unwrap_or_else(|| Hsla::from(rgb(0x2a394a)));
            let header_bg = accent
                .map(|c| c.opacity(0.16))
                .unwrap_or_else(|| Hsla::from(rgb(0x1c2938)));
            let header_border = accent
                .map(|c| c.opacity(0.26))
                .unwrap_or_else(|| Hsla::from(rgb(0x2a394a)));
            let title_col = accent.unwrap_or_else(|| Hsla::from(rgb(0xe6eef5)));
            div()
                .w_full()
                .rounded(px(2.))
                .overflow_hidden()
                .bg(rgb(0x10171d))
                .border_1()
                .border_color(border_col)
                .when_some(accent, |d, c| d.border_l_2().border_color(c.opacity(0.75)))
                .child(
                    div()
                        .w_full()
                        .bg(panel_bg)
                        .flex()
                        .flex_col()
                        .when_some(title.as_ref(), |d, t| {
                            d.child(
                                div()
                                    .w_full()
                                    .px(px(10.))
                                    .py(px(5.))
                                    .bg(header_bg)
                                    .border_b_1()
                                    .border_color(header_border)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        Label::new(SharedString::from(t.clone()))
                                            .size(11.5)
                                            .weight(700.)
                                            .color(title_col),
                                    )
                                    .children(badge.as_ref().map(|b| render_badge(b, cx))),
                            )
                        })
                        .when(!children.is_empty(), |d| {
                            d.child(
                                div()
                                    .w_full()
                                    .px(px(10.))
                                    .py(px(7.))
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .children(render_widgets(children, cx)),
                            )
                        }),
                )
                .into_any_element()
        }
        Widget::Header {
            title,
            subtitle,
            tone,
            badge,
            ..
        } => {
            let color = tone.map(|t| tone_color(t, cx)).unwrap_or_else(|| white(0.96));
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            Label::new(SharedString::from(title.clone()))
                                .size(13.)
                                .weight(700.)
                                .color(color),
                        )
                        .children(badge.as_ref().map(|b| render_badge(b, cx))),
                )
                .children(subtitle.as_ref().map(|s| {
                    Label::new(SharedString::from(s.clone()))
                        .size(11.)
                        .color(rgb(0x8396ab).into())
                }))
                .into_any_element()
        }
        Widget::Text {
            content,
            tone,
            bold,
            italic,
            dim,
        } => {
            let color: Hsla = if *dim {
                match tone {
                    Some(Tone::Muted) | None => rgb(0x636e7b).into(),
                    Some(t) => tone_color(*t, cx).opacity(0.72),
                }
            } else {
                tone.map(|t| tone_color(t, cx)).unwrap_or_else(|| rgb(0xa5bbd4).into())
            };
            Label::new(SharedString::from(content.clone()))
                .size(12.5)
                .weight(if *bold { 600. } else { 400. })
                .when(*italic, |l| l.italic())
                .color(color)
                .line_height(17.5)
                .into_any_element()
        }
        Widget::RichText { spans } => render_rich_spans(spans, 12.5, cx),
        Widget::KeyValue { label, value, tone } => {
            let val_color = tone.map(|t| tone_color(t, cx)).unwrap_or_else(|| rgb(0xdde6ef).into());
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(Label::new(SharedString::from(label.clone())).size(11.5).color(rgb(0x738599).into()))
                .child(
                    Label::new(SharedString::from(value.clone()))
                        .size(11.5)
                        .weight(600.)
                        .color(val_color),
                )
                .into_any_element()
        }
        Widget::ChoiceRow {
            center_label,
            left,
            right,
            left_active,
            right_active,
        } => {
            let side = |text: &str, active: bool, align_right: bool| {
                div()
                    .flex_1()
                    .min_w_0()
                    .px_2()
                    .py_1p5()
                    .rounded(px(3.))
                    .border_1()
                    .border_color(if active { rgb(0xc99c3c) } else { rgb(0x253241) })
                    .bg(if active { rgb(0x2c2312) } else { rgb(0x141c26) })
                    .flex()
                    .items_center()
                    .when(align_right, |d| d.justify_end())
                    .child(
                        Label::new(SharedString::from(text.to_string()))
                            .size(11.)
                            .weight(if active { 600. } else { 400. })
                            .color(if active { rgb(0xffe38f).into() } else { rgb(0x7e8fa3).into() })
                            .line_height(14.),
                    )
            };
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(side(left, *left_active, true))
                .child(
                    div()
                        .w(px(28.))
                        .h(px(28.))
                        .flex_none()
                        .rounded_full()
                        .border_1()
                        .border_color(rgb(0xc49a3a))
                        .bg(rgb(0x121922))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Label::new(SharedString::from(center_label.clone()))
                                .size(11.5)
                                .weight(700.)
                                .color(rgb(0xf5d061).into()),
                        ),
                )
                .child(side(right, *right_active, false))
                .into_any_element()
        }
        Widget::StatRow { items } => div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_4()
            .pt_1()
            .children(items.iter().map(|it| render_stat_item(it, cx)))
            .into_any_element(),
        Widget::TagRow { tags } => div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_1()
            .children(tags.iter().map(|t| render_badge(t, cx)))
            .into_any_element(),
        Widget::ProgressBar { value, max, tone } => {
            let frac = if *max > 0. {
                (*value / *max).clamp(0., 1.)
            } else {
                0.
            };
            let color = tone_color(*tone, cx);
            div()
                .w_full()
                .h(px(5.))
                .rounded(px(3.))
                .bg(white(0.12))
                .overflow_hidden()
                .child(div().h_full().w(gpui::relative(frac)).bg(color))
                .into_any_element()
        }
        Widget::Divider => div().w_full().h(px(1.)).bg(rgb(0x2b383e)).my(px(1.)).into_any_element(),
        Widget::IconRef { path, size } => div()
            .flex_none()
            .size(px((*size).clamp(12, 64) as f32))
            .rounded(px(4.))
            .border_1()
            .border_color(white(0.12))
            .bg(white(0.06))
            .flex()
            .items_center()
            .justify_center()
            .child(
                Label::new(SharedString::from(
                    path.rsplit('/').next().unwrap_or(path).chars().take(2).collect::<String>(),
                ))
                .size(9.)
                .color(white(0.7)),
            )
            .into_any_element(),
    }
}

/// Floating hover tooltip card anchored above lower-HUD slots (growing upward
/// so it never overlaps the HUD) or below top-bar portraits, clamped inside `viewport`.
pub fn render_tooltip_card(hover: &HoverState, viewport: (f32, f32), cx: &App) -> Option<AnyElement> {
    let card = hover.card.as_ref()?;
    let (ax, ay, aw, ah) = hover.anchor_px?;
    let (vw, vh) = viewport;

    let left = (ax + aw * 0.5 - TOOLTIP_WIDTH * 0.5)
        .clamp(12., (vw - TOOLTIP_WIDTH - 12.).max(12.));
    let anchor_above = ay > vh * 0.45;
    let accent_color = card.accent.map(|t| tone_color(t, cx));

    let mut shell = div()
        .id("plugin-tooltip-card")
        .absolute()
        .left(px(left))
        .w(px(TOOLTIP_WIDTH))
        .flex()
        .flex_col()
        .rounded(px(1.))
        .overflow_hidden()
        .border_2()
        .border_color(rgb(0x000000))
        .bg(rgb(0x131b21))
        .shadow_lg();

    if anchor_above {
        let bottom = (vh - ay + 12.).clamp(12., (vh - 60.).max(12.));
        shell = shell.bottom(px(bottom));
    } else {
        let top = (ay + ah + 10.).clamp(12., (vh - 100.).max(12.));
        shell = shell.top(px(top));
    }

    if let Some(color) = accent_color {
        shell = shell.child(div().w_full().h(px(2.)).bg(color));
    }

    let header = div()
        .w_full()
        .px(px(14.))
        .py(px(10.))
        .bg(rgb(0x2b343c))
        .border_b_1()
        .border_color(rgb(0x353e46))
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .child(
                    Label::new(SharedString::from(card.title.clone()))
                        .size(15.5)
                        .weight(700.)
                        .tracking(0.025)
                        .color(rgb(0xe8edf2).into()),
                )
                .children(card.subtitle.as_ref().map(|s| {
                    Label::new(SharedString::from(s.clone()))
                        .size(11.)
                        .color(rgb(0x8396ab).into())
                })),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .children(card.header_meta.as_ref().map(|m| render_stat_item(m, cx)))
                .children(card.badge.as_ref().map(|b| {
                    let color: Hsla = match b.tone {
                        Tone::Muted | Tone::Primary | Tone::Cooldown => rgb(0xe8edf2).into(),
                        other => tone_color(other, cx),
                    };
                    Label::new(SharedString::from(b.label.clone()))
                        .size(13.)
                        .weight(500.)
                        .color(color)
                        .nowrap()
                })),
        );

    Some(
        shell
            .child(header)
            .when(!card.body.is_empty(), |this| {
                this.child(
                    div()
                        .w_full()
                        .px(px(14.))
                        .py(px(11.))
                        .flex()
                        .flex_col()
                        .gap(px(9.))
                        .children(render_widgets(&card.body, cx)),
                )
            })
            .into_any_element(),
    )
}

/// Collapsible right-hand inspector drawer for streams whose HUD coordinates do
/// not align (windowed captures, webcams, overlays) or for browsing hero details.
pub fn render_inspector_drawer(
    model: &Model,
    top_inset: f32,
    bottom_inset: f32,
    cx: &App,
) -> Option<AnyElement> {
    let plugins = model.plugins.read(cx);
    if !plugins.inspector_open() {
        return None;
    }
    let (_, scene) = plugins.active_overlay()?;
    let panel = scene.inspector_panel.as_ref()?;
    let theme = cx.theme();
    let plugins_entity = model.plugins.clone();

    Some(
        div()
            .id("plugin-inspector-drawer")
            .absolute()
            .right_3()
            .top(px(top_inset + 40.))
            .bottom(px(bottom_inset + 8.))
            .w(px(INSPECTOR_WIDTH))
            .flex()
            .flex_col()
            .rounded(px(7.))
            .border_1()
            .border_color(scrim::hud_border())
            .bg(scrim::hud_bg())
            .shadow(theme.shadow_float.clone())
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(white(0.1))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                Label::new(SharedString::from(panel.title.clone()))
                                    .size(13.)
                                    .weight(700.)
                                    .color(white(0.96))
                                    .truncate(),
                            )
                            .children(panel.subtitle.as_ref().map(|s| {
                                Label::new(SharedString::from(s.clone()))
                                    .size(11.)
                                    .color(white(0.6))
                                    .truncate()
                            })),
                    )
                    .child(
                        div()
                            .id("plugin-inspector-close")
                            .cursor_pointer()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .hover(|s| s.bg(white(0.12)))
                            .on_click(move |_, _, cx| {
                                plugins_entity.update(cx, |p, cx| p.set_inspector_open(false, cx));
                            })
                            .child(Label::new("×").size(14.).color(white(0.8))),
                    ),
            )
            .child(
                div()
                    .id("plugin-inspector-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(render_widgets(&panel.body, cx)),
            )
            .into_any_element(),
    )
}

/// Segmented interactive plugin toggle capsule mounted at the top left of focused streams.
pub fn render_scrim_pills(model: &Model, cx: &App) -> Vec<AnyElement> {
    let plugins = model.plugins.read(cx);
    let theme = cx.theme();
    let mut out = Vec::new();
    if let Some((_, scene)) = plugins.active_overlay() {
        let visible = plugins.overlay_visible();
        let inspector_open = plugins.inspector_open();
        let has_inspector = scene.inspector_panel.is_some();
        let label = scene
            .status_badge
            .as_ref()
            .map(|b| b.label.clone())
            .unwrap_or_else(|| "Overlay".into());
        let entity_vis = model.plugins.clone();
        let accent = theme.color_accent;
        let active_bg = accent.opacity(0.16);
        let active_hover = accent.opacity(0.24);
        let idle_hover = white(0.08);
        let vis_seg = div()
            .id("plugin-overlay-toggle")
            .h(px(24.))
            .px_2()
            .rounded(px(5.))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .when(visible, |d| d.bg(active_bg))
            .hover(move |s| s.bg(if visible { active_hover } else { idle_hover }))
            .tooltip(title_tooltip(if visible { "Hide plugin overlay" } else { "Show plugin overlay" }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                entity_vis.update(cx, |p, cx| p.toggle_overlay_visible(cx));
            })
            .child(
                div()
                    .size(px(6.))
                    .flex_none()
                    .rounded_full()
                    .bg(if visible { accent } else { theme.color_text_faint }),
            )
            .child(
                Label::new(SharedString::from(label))
                    .font(FontRole::Meta)
                    .size(11.5)
                    .weight(500.)
                    .color(if visible { theme.color_text_bright } else { theme.color_text_secondary })
                    .nowrap(),
            );

        let mut capsule = div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(28.))
            .p(px(2.))
            .gap(px(2.))
            .rounded(px(7.))
            .border_1()
            .border_color(scrim::hud_border())
            .bg(scrim::hud_bg())
            .shadow(theme.shadow_float.clone())
            .child(vis_seg);

        if has_inspector {
            let entity_ins = model.plugins.clone();
            let ins_seg = div()
                .id("plugin-inspector-toggle")
                .h(px(24.))
                .px_2()
                .rounded(px(5.))
                .flex()
                .flex_none()
                .items_center()
                .gap(px(5.))
                .cursor_pointer()
                .when(inspector_open, |d| d.bg(active_bg))
                .hover(move |s| s.bg(if inspector_open { active_hover } else { idle_hover }))
                .tooltip(title_tooltip(if inspector_open { "Hide inspector" } else { "Open inspector" }))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    entity_ins.update(cx, |p, cx| p.toggle_inspector(cx));
                })
                .child(
                    Icon::new(IconName::ShellPanel)
                        .size(px(12.))
                        .color(if inspector_open { theme.color_accent_bright } else { theme.color_text_secondary }),
                )
                .child(
                    Label::new("Inspector")
                        .font(FontRole::Meta)
                        .size(11.5)
                        .weight(500.)
                        .color(if inspector_open { theme.color_text_bright } else { theme.color_text_secondary })
                        .nowrap(),
                );
            capsule = capsule.child(scrim::hud_divider()).child(ins_seg);
        }
        out.push(capsule.into_any_element());
    } else if let Some(first_unknown) = plugins.unknown_plugins().iter().next() {
        out.push(
            scrim::scrim_lg(cx)
                .child(scrim::scrim_text(
                    format!("Overlay available: {first_unknown}"),
                    theme.color_text_secondary,
                    cx,
                ))
                .into_any_element(),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use decibell_plugins::{Anchor, AnchorOrigin, Hitbox, OverlayScene};
    use gpui::{TestAppContext, point, size};

    #[gpui::test]
    fn hover_state_short_circuits_intra_hitbox_and_suppresses(cx: &mut TestAppContext) {
        let model = cx.update(|cx| Model::init(cx, None));
        let scene = OverlayScene {
            hitboxes: vec![Hitbox {
                id: "ability:0".into(),
                label: Some("Blade Fury".into()),
                anchor: Anchor::PanoramaHeightAnchored {
                    ref_height: 1080.0,
                    origin: AnchorOrigin::BottomCenter,
                    dx: -186.0,
                    dy: -108.0,
                    w: 64.0,
                    h: 64.0,
                },
                layer: 0,
                card: Some(OverlayCard {
                    title: "Blade Fury".into(),
                    subtitle: None,
                    badge: None,
                    accent: None,
                    header_meta: None,
                    body: vec![],
                }),
            }],
            ..Default::default()
        };
        model.plugins.update(cx, |p, cx| {
            p.set_overlay_for_test("org.decibell.dota2-tooltips".into(), Some(scene), cx);
        });

        let zoom = StreamZoom::new();
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));
        let mut hover = HoverState::default();

        cx.update(|cx| {
            // Center of ability:0 hitbox at 1920x1080 is (960 - 154, 1080 - 76) = (806, 1004).
            let changed = hover.update_pointer(
                point(px(806.), px(1004.)),
                bounds,
                (1920, 1080),
                &zoom,
                false,
                &model,
                cx,
            );
            assert!(changed);
            assert_eq!(hover.hitbox_id.as_deref(), Some("ability:0"));
            assert_eq!(hover.card.as_ref().unwrap().title, "Blade Fury");

            // Moving slightly inside the same hitbox returns false (zero redraw / zero WASM).
            let moved_same = hover.update_pointer(
                point(px(810.), px(1000.)),
                bounds,
                (1920, 1080),
                &zoom,
                false,
                &model,
                cx,
            );
            assert!(!moved_same);

            // Suppressed (e.g. Remote Game Takeover or pan-drag) clears hover cleanly.
            let cleared = hover.update_pointer(
                point(px(810.), px(1000.)),
                bounds,
                (1920, 1080),
                &zoom,
                true,
                &model,
                cx,
            );
            assert!(cleared);
            assert!(hover.hitbox_id.is_none());
            // Already cleared → false.
            assert!(!hover.clear());
        });
    }
}
