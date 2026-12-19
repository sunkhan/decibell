//! Declarative GPUI renderer and pure-Rust hover controller for stream plugin overlays.
//!
//! Zero per-frame WASM calls: mouse movement maps `(x, y)` through [`StreamZoom`]
//! into frame coordinates `(u, v)` and hit-tests cached hitboxes purely in Rust.
//! `on_hover` is queried lazily only when the hovered hitbox ID changes.

use decibell_model::Model;
use decibell_plugins::{OverlayCard, StatusBadge, Tone, Widget};
use decibell_ui::{ActiveTheme as _, Label};
use gpui::{
    AnyElement, App, Bounds, Hsla, MouseButton, Pixels, Point, SharedString, div, hsla,
    prelude::*, px, rgb,
};

use crate::scrim::{self, black, white};
use crate::zoom::StreamZoom;

const TOOLTIP_WIDTH: f32 = 300.;
const TOOLTIP_EST_HEIGHT: f32 = 200.;
const INSPECTOR_WIDTH: f32 = 300.;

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
}

/// Maps a semantic plugin [`Tone`] onto Decibell's active theme or fixed game accents.
pub fn tone_color(tone: Tone, cx: &App) -> Hsla {
    let theme = cx.theme();
    match tone {
        Tone::Primary => white(0.92),
        Tone::Muted => white(0.58),
        Tone::Accent => theme.color_accent.into(),
        Tone::Positive => scrim::on_video_green(),
        Tone::Warning => theme.color_warning.into(),
        Tone::Danger => scrim::red_400(),
        Tone::Gold => rgb(0xfacc15).into(),
        Tone::Mana => rgb(0x38bdf8).into(),
        Tone::Cooldown => rgb(0x94a3b8).into(),
        Tone::Scepter => rgb(0x60a5fa).into(),
        Tone::Shard => rgb(0xc084fc).into(),
        Tone::Facet => rgb(0xf59e0b).into(),
    }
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
                        .color(white(0.62))
                }))
                .into_any_element()
        }
        Widget::Text {
            content,
            tone,
            bold,
            dim,
        } => {
            let mut color = tone.map(|t| tone_color(t, cx)).unwrap_or_else(|| white(0.86));
            if *dim {
                color = color.opacity(0.65);
            }
            Label::new(SharedString::from(content.clone()))
                .size(11.5)
                .weight(if *bold { 600. } else { 400. })
                .color(color)
                .line_height(15.5)
                .into_any_element()
        }
        Widget::RichText { spans } => div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_baseline()
            .gap(px(0.))
            .children(spans.iter().map(|sp| {
                let mut color = sp
                    .tone
                    .map(|t| tone_color(t, cx))
                    .unwrap_or_else(|| white(0.86));
                if sp.dim {
                    color = color.opacity(0.6);
                }
                Label::new(SharedString::from(sp.text.clone()))
                    .size(11.5)
                    .weight(if sp.bold { 600. } else { 400. })
                    .color(color)
            }))
            .into_any_element(),
        Widget::KeyValue { label, value, tone } => {
            let val_color = tone.map(|t| tone_color(t, cx)).unwrap_or_else(|| white(0.92));
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(Label::new(SharedString::from(label.clone())).size(11.).color(white(0.6)))
                .child(
                    Label::new(SharedString::from(value.clone()))
                        .size(11.)
                        .weight(600.)
                        .color(val_color),
                )
                .into_any_element()
        }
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
        Widget::Divider => div().w_full().h(px(1.)).bg(white(0.1)).my(px(2.)).into_any_element(),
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

/// Floating hover tooltip card anchored near `hover.anchor_px` and clamped inside
/// `viewport`. Never accepts clicks or wheel events so stream interaction continues.
pub fn render_tooltip_card(hover: &HoverState, viewport: (f32, f32), cx: &App) -> Option<AnyElement> {
    let card = hover.card.as_ref()?;
    let (ax, ay, aw, _ah) = hover.anchor_px?;
    let (vw, vh) = viewport;

    let left = (ax + aw * 0.5 - TOOLTIP_WIDTH * 0.5)
        .clamp(12., (vw - TOOLTIP_WIDTH - 12.).max(12.));
    let preferred_top = ay - TOOLTIP_EST_HEIGHT - 12.;
    let top = if preferred_top >= 12. {
        preferred_top
    } else {
        (ay + 24.).clamp(12., (vh - 100.).max(12.))
    };

    let theme = cx.theme();
    Some(
        div()
            .id("plugin-tooltip-card")
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(TOOLTIP_WIDTH))
            .p_3()
            .flex()
            .flex_col()
            .gap_1p5()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(white(0.16))
            .bg(hsla(0., 0., 0.05, 0.94))
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        Label::new(SharedString::from(card.title.clone()))
                            .size(13.5)
                            .weight(700.)
                            .color(white(0.98)),
                    )
                    .children(card.badge.as_ref().map(|b| render_badge(b, cx))),
            )
            .children(card.subtitle.as_ref().map(|s| {
                Label::new(SharedString::from(s.clone()))
                    .size(11.)
                    .color(white(0.62))
            }))
            .when(!card.body.is_empty(), |this| {
                this.child(div().w_full().h(px(1.)).bg(white(0.1)).my(px(2.)))
                    .children(render_widgets(&card.body, cx))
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
            .rounded(theme.radius_md)
            .border_1()
            .border_color(white(0.14))
            .bg(hsla(0., 0., 0.04, 0.92))
            .shadow_lg()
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

/// Compact toggle pills mounted inside the focused stream's top-left scrim row.
pub fn render_scrim_pills(model: &Model, cx: &App) -> Vec<AnyElement> {
    let plugins = model.plugins.read(cx);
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
        out.push(
            div()
                .id("plugin-overlay-toggle")
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    entity_vis.update(cx, |p, cx| p.toggle_overlay_visible(cx));
                })
                .child(
                    scrim::scrim_lg(cx)
                        .border_1()
                        .border_color(if visible { white(0.28) } else { white(0.08) })
                        .bg(if visible { black(0.75) } else { black(0.45) })
                        .child(scrim::scrim_text(
                            format!("{} · {}", label, if visible { "On" } else { "Off" }),
                            if visible { white(0.95) } else { white(0.55) },
                            cx,
                        )),
                )
                .into_any_element(),
        );
        if has_inspector {
            let entity_ins = model.plugins.clone();
            out.push(
                div()
                    .id("plugin-inspector-toggle")
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        entity_ins.update(cx, |p, cx| p.toggle_inspector(cx));
                    })
                    .child(
                        scrim::scrim_lg(cx)
                            .border_1()
                            .border_color(if inspector_open { white(0.32) } else { white(0.1) })
                            .child(scrim::scrim_text(
                                if inspector_open { "Hide Inspector" } else { "Inspector" },
                                white(0.9),
                                cx,
                            )),
                    )
                    .into_any_element(),
            );
        }
    } else if let Some(first_unknown) = plugins.unknown_plugins().iter().next() {
        out.push(
            scrim::scrim_lg(cx)
                .child(scrim::scrim_text(
                    format!("Overlay available: {first_unknown}"),
                    white(0.75),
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
