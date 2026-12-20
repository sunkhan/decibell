//! Compact click-through Quick Actions status pill shown in locked mode only when the user
//! explicitly pins the Quick Actions widget while in voice or a call.

use decibell_core::config::OverlaySettings;
use decibell_model::Model;
use decibell_ui::{ActiveTheme as _, Icon, IconName};
use gpui::{Context, IntoElement, Pixels, Render, Size, Subscription, Window, div, prelude::*, px, size};

/// Computes the snug window size for the pinned Quick Actions indicator pill.
pub fn estimate_quick_actions_hud_size(settings: &OverlaySettings) -> Size<Pixels> {
    let scale = settings.clamped().style.scale;
    size(px((112.0 * scale).ceil()), px((38.0 * scale).ceil()))
}

/// Click-through voice status indicator mirroring the pinned Quick Actions bar position.
pub struct QuickActionsHudView {
    _subs: Vec<Subscription>,
}

impl QuickActionsHudView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let _subs = vec![
            cx.observe(&model.settings, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.session, |_, _, cx| cx.notify()),
        ];
        Self { _subs }
    }
}

impl Render for QuickActionsHudView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let settings = model.settings.read(cx).get().overlay.clamped();
        let scale = settings.style.scale;
        let (muted, deafened) = {
            let s = model.live.voice.session.read(cx);
            (s.muted, s.deafened)
        };
        let theme = cx.theme();

        let icon_slot = |icon: IconName, active: bool| {
            div()
                .flex()
                .size(px(26.0 * scale))
                .items_center()
                .justify_center()
                .rounded(theme.radius_md)
                .bg(if active {
                    theme.color_error.opacity(0.18)
                } else {
                    gpui::transparent_black()
                })
                .child(
                    Icon::new(icon)
                        .size(px(14.5 * scale))
                        .color(if active {
                            theme.color_error
                        } else {
                            theme.color_text_primary
                        }),
                )
        };

        let overall_opacity = settings.style.opacity.clamp(0.15, 1.0);
        div().size_full().p(px(2.0)).opacity(overall_opacity).child(
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(4.0 * scale))
                .rounded(theme.radius_lg)
                .bg(theme.t_raised.opacity(0.95))
                .border_1()
                .border_color(theme.t_border)
                .shadow(theme.shadow_float.clone())
                .px(px(6.0 * scale))
                .child(
                    div()
                        .size(px(6.0 * scale))
                        .flex_none()
                        .rounded_full()
                        .bg(theme.color_success),
                )
                .child(icon_slot(
                    if muted {
                        IconName::StageMicOff
                    } else {
                        IconName::StageMic
                    },
                    muted,
                ))
                .child(icon_slot(
                    if deafened {
                        IconName::StageHeadphonesOff
                    } else {
                        IconName::StageHeadphones
                    },
                    deafened,
                )),
        )
    }
}
