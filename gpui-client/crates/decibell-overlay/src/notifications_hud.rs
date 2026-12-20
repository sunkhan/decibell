//! Notifications & Incoming Call banner overlay view.
//!
//! Styled strictly in Decibell's Pure Black / Gray palette: flat obsidian toast cards with
//! monochrome context tags, and an incoming call card matched directly to `decibell-voice`'s
//! native `IncomingCall` (`t_raised` washed with 6% caller avatar color, flat 2 px breathing ring,
//! plain muted subtitle, and Decline-left / Accept-right solid chips with quiet hotkey labels).

use std::time::Duration;

use decibell_common::UserAvatar;
use decibell_core::config::OverlaySettings;
use decibell_core::hotkeys::Action;
use decibell_model::Model;
use decibell_model::live::calls::CallStatus;
use decibell_model::live::hotkeys::{bindings as hotkey_bindings, combo_label};
use decibell_ui::identity::{avatar_color, person_slot};
use decibell_ui::motion::{self, POP, Transition};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label};
use gpui::{
    AnyElement, App, Context, Easing, Entity, Hsla, IntoElement, Pixels, Render, SharedString,
    Size, Subscription, TimedTransformation, Transformation, Window, div, prelude::*, px, size,
    svg,
};

use crate::placement::{is_bottom_aligned, is_right_aligned};
use crate::state::{OverlayRuntimeState, OverlayToast};

const TOAST_ENTER: Transition = Transition::new(180, POP);
const TOAST_WIDTH: f32 = 328.0;
const TOAST_HEIGHT: f32 = 64.0;
const CALL_HEIGHT: f32 = 82.0;
const STACK_GAP: f32 = 8.0;

/// One breath of the ringing outline (`decibell-voice/src/calls.rs`).
const BREATHE: Duration = Duration::from_millis(1600);
const BREATHE_FPS: f32 = 30.0;

/// Computes a snug window size for the active notifications and incoming call banner.
pub fn estimate_notifications_hud_size(
    settings: &OverlaySettings,
    toast_count: usize,
    incoming_call: bool,
) -> Size<Pixels> {
    let s = settings.clamped();
    let scale = s.style.scale;
    let pad = 6.0;
    let mut height = pad * 2.0;
    let mut blocks = 0usize;
    if incoming_call {
        height += CALL_HEIGHT;
        blocks += 1;
    }
    if toast_count > 0 {
        height += toast_count as f32 * TOAST_HEIGHT + toast_count.saturating_sub(1) as f32 * STACK_GAP;
        blocks += 1;
    }
    if blocks > 1 {
        height += STACK_GAP;
    }
    size(
        px((TOAST_WIDTH * scale).ceil()),
        px(((height + 4.0) * scale).ceil().max(64.0)),
    )
}

fn bound_combo_for(action: Action, cx: &App) -> Option<String> {
    let settings = Model::global(cx).settings.read(cx).get();
    hotkey_bindings(settings)
        .into_iter()
        .find(|b| b.action == action && !b.keys.is_empty())
        .map(|b| combo_label(&b.keys))
}

fn ring_svg(w: f32, h: f32, radius: f32, stroke: f32) -> Vec<u8> {
    let half = stroke / 2.;
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}"><rect x="{half}" y="{half}" width="{iw}" height="{ih}" rx="{r}" fill="none" stroke="#fff" stroke-width="{stroke}"/></svg>"##,
        iw = w - stroke,
        ih = h - stroke,
        r = (radius - half).max(0.),
    )
    .into_bytes()
}

/// Flat 2 px rounded-rect ring that breathes (opacity 1 ↔ 0.4) by re-presenting, zero glow.
pub(crate) fn breathing_ring(
    w: f32,
    h: f32,
    radius: f32,
    stroke: f32,
    color: Hsla,
    cx: &App,
) -> AnyElement {
    let data = ring_svg(w, h, radius, stroke);
    let mut sprite = svg().data(&data).w(px(w)).h(px(h)).text_color(color);
    if !cx.reduce_motion() {
        sprite = sprite.with_timed_transformation(
            TimedTransformation::new(BREATHE)
                .from(Transformation::alpha(0.4))
                .to(Transformation::alpha(1.))
                .with_easing(Easing::EaseInOut)
                .alternate()
                .with_max_fps(BREATHE_FPS),
        );
    }
    sprite.into_any_element()
}

fn render_toast(
    toast: &OverlayToast,
    settings: &OverlaySettings,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let scale = settings.style.scale;
    let target = if toast.dismissing { 0.0 } else { 1.0 };
    let t = motion::transition_from(
        window,
        cx,
        ("ov-toast", toast.id),
        0.0,
        target,
        TOAST_ENTER,
    );
    let theme = cx.theme();
    let bg = motion::mix(theme.t_sidebar, theme.t_raised, 0.4).opacity(0.95);
    let overall_opacity = settings.style.opacity.clamp(0.15, 1.0);

    div()
        .w_full()
        .overflow_hidden()
        .rounded(theme.radius_lg)
        .bg(bg)
        .border_1()
        .border_color(theme.t_border)
        .shadow(theme.shadow_float.clone())
        .opacity(t * overall_opacity)
        .flex()
        .items_center()
        .gap(px(10.0 * scale))
        .px(px(12.0 * scale))
        .py(px(10.0 * scale))
        .child(UserAvatar::new(
            toast.sender_uid,
            toast.sender_name.clone(),
            32.0 * scale,
        ))
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .flex_col()
                .gap(px(2.0 * scale))
                .child(
                    div()
                        .flex()
                        .min_w_0()
                        .items_center()
                        .gap(px(6.0 * scale))
                        .child(
                            Label::new(toast.sender_name.clone())
                                .size(12.5 * scale)
                                .weight(600.)
                                .color(theme.color_text_bright),
                        )
                        .when(!toast.context_label.is_empty(), |this| {
                            this.child(
                                div()
                                    .flex_none()
                                    .rounded(theme.radius_sm)
                                    .bg(theme.t_high)
                                    .border_1()
                                    .border_color(theme.t_border)
                                    .px(px(5.0 * scale))
                                    .py(px(1.0 * scale))
                                    .child(
                                        Label::new(toast.context_label.clone())
                                            .font(FontRole::Meta)
                                            .size((9.5 * scale).max(8.5))
                                            .color(if toast.is_mention {
                                                theme.color_text_primary
                                            } else {
                                                theme.color_text_muted
                                            }),
                                    ),
                            )
                        }),
                )
                .child(
                    div().min_w_0().overflow_hidden().child(
                        Label::new(toast.body.clone())
                            .size(11.5 * scale)
                            .color(theme.color_text_secondary),
                    ),
                ),
        )
        .into_any_element()
}

fn render_incoming_call(
    caller_uid: i64,
    caller_name: SharedString,
    settings: &OverlaySettings,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let scale = settings.style.scale;
    let t = motion::transition_from(window, cx, "ov-incoming-call", 0.0, 1.0, TOAST_ENTER);
    let accept_key = bound_combo_for(Action::AnswerCall, cx);
    let decline_key = bound_combo_for(Action::DeclineCall, cx);
    let theme = cx.theme();
    let tint = motion::mix(
        theme.t_raised,
        avatar_color(theme, person_slot(caller_uid, &caller_name)),
        theme.palette.tile_tint,
    )
    .opacity(0.95);
    let overall_opacity = settings.style.opacity.clamp(0.15, 1.0);

    let av_px = 40.0 * scale;
    let av_radius = f32::from(theme.avatar_radius(px(av_px)));
    let ring_size = 48.0 * scale;

    div()
        .w_full()
        .rounded(theme.radius_lg)
        .bg(tint)
        .border_1()
        .border_color(theme.t_border)
        .shadow(theme.shadow_float.clone())
        .py(px(10.0 * scale))
        .pl(px(12.0 * scale))
        .pr(px(10.0 * scale))
        .opacity(t * overall_opacity)
        .flex()
        .items_center()
        .gap(px(12.0 * scale))
        .child(
            div()
                .relative()
                .flex_none()
                .child(
                    div()
                        .absolute()
                        .top(px(-4.0 * scale))
                        .left(px(-4.0 * scale))
                        .child(breathing_ring(
                            ring_size,
                            ring_size,
                            av_radius + 4.0 * scale,
                            2.0,
                            theme.color_success,
                            cx,
                        )),
                )
                .child(UserAvatar::new(caller_uid, caller_name.clone(), av_px)),
        )
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .flex_col()
                .child(
                    Label::new(caller_name)
                        .font(FontRole::Display)
                        .size(14.0 * scale)
                        .weight(600.)
                        .color(theme.color_text_bright)
                        .truncate(),
                )
                .child(
                    Label::new("Incoming voice call")
                        .size(11.5 * scale)
                        .color(theme.color_text_secondary),
                ),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_start()
                .gap(px(6.0 * scale))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(3.0 * scale))
                        .child(
                            div()
                                .flex()
                                .w(px(38.0 * scale))
                                .h(px(30.0 * scale))
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_md)
                                .bg(theme.color_error)
                                .child(
                                    Icon::new(IconName::StageLeave)
                                        .size(px(15.0 * scale))
                                        .color(theme.color_on_error),
                                ),
                        )
                        .when_some(decline_key, |this, key| {
                            this.child(
                                Label::new(key)
                                    .font(FontRole::Meta)
                                    .size((9.5 * scale).max(8.5))
                                    .color(theme.color_text_secondary),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(3.0 * scale))
                        .child(
                            div()
                                .flex()
                                .w(px(38.0 * scale))
                                .h(px(30.0 * scale))
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_md)
                                .bg(theme.color_success)
                                .child(
                                    Icon::new(IconName::ShellPhone)
                                        .size(px(15.0 * scale))
                                        .color(theme.color_bg_darkest),
                                ),
                        )
                        .when_some(accept_key, |this, key| {
                            this.child(
                                Label::new(key)
                                    .font(FontRole::Meta)
                                    .size((9.5 * scale).max(8.5))
                                    .color(theme.color_text_secondary),
                            )
                        }),
                ),
        )
        .into_any_element()
}

/// Top-level Notifications & Incoming Call overlay window view.
pub struct NotificationsHudView {
    runtime: Entity<OverlayRuntimeState>,
    _subs: Vec<Subscription>,
}

impl NotificationsHudView {
    pub fn new(runtime: Entity<OverlayRuntimeState>, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let _subs = vec![
            cx.observe(&runtime, |_, _, cx| cx.notify()),
            cx.observe(&model.settings, |_, _, cx| cx.notify()),
            cx.observe(&model.live.calls, |_, _, cx| cx.notify()),
        ];
        Self { runtime, _subs }
    }
}

impl Render for NotificationsHudView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let settings = model.settings.read(cx).get().overlay.clamped();
        let scale = settings.style.scale;
        let bottom = is_bottom_aligned(settings.notifications.placement.anchor);
        let right = is_right_aligned(settings.notifications.placement.anchor);

        let incoming = if settings.notifications.show_incoming_calls {
            let calls = model.live.calls.read(cx);
            if calls.status == CallStatus::Incoming {
                calls.incoming.as_ref().map(|inc| {
                    let name = model.name_of(inc.from_uid, &inc.from, cx);
                    (inc.from_uid, name)
                })
            } else {
                None
            }
        } else {
            None
        };

        let toasts: Vec<OverlayToast> = self.runtime.read(cx).toasts.items().to_vec();
        let mut stack = div()
            .size_full()
            .flex()
            .flex_col()
            .when(bottom, |this| this.justify_end())
            .when(right, |this| this.items_end())
            .p(px(6.0 * scale))
            .gap(px(STACK_GAP * scale));

        if bottom {
            for toast in toasts.iter() {
                stack = stack.child(render_toast(toast, &settings, window, cx));
            }
            if let Some((uid, name)) = incoming {
                stack = stack.child(render_incoming_call(uid, name, &settings, window, cx));
            }
        } else {
            if let Some((uid, name)) = incoming {
                stack = stack.child(render_incoming_call(uid, name, &settings, window, cx));
            }
            for toast in toasts.iter().rev() {
                stack = stack.child(render_toast(toast, &settings, window, cx));
            }
        }

        stack
    }
}
