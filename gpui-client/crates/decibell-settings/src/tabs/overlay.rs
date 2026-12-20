//! Settings → Overlay: configures Decibell's native compositor overlay (Windows
//! DirectComposition / Wayland `wlr-layer-shell`), with live mini-preview, monitor picker,
//! anchor controls, interactive layout launch button, and hotkey link.

use decibell_common::Watch;
use decibell_core::config::{
    OverlayAnchor, OverlayLayout, OverlayPlacement, OverlaySettings, VoiceOverlayDisplayMode,
    VoiceOverlayStyle,
};
use decibell_model::Model;
use decibell_model::live::OverlayCommand;
use decibell_ui::{
    ActiveTheme as _, Button, ButtonSize, ButtonVariant, FontRole, Icon, IconName, Label,
    LetterAvatar, ScrollHandle, Segment, SegmentedControl, Select, SelectOption, Slider,
};
use gpui::{
    AnyElement, App, Context, IntoElement, Render, SharedString, Window, div, prelude::*, px,
};

use super::TabId;
use crate::rows::{ToggleRow, card, section_label};
use crate::window::CloseLink;

const ALL_ANCHORS: [(OverlayAnchor, &str); 9] = [
    (OverlayAnchor::TopLeft, "Top Left"),
    (OverlayAnchor::TopCenter, "Top Center"),
    (OverlayAnchor::TopRight, "Top Right"),
    (OverlayAnchor::MiddleLeft, "Middle Left"),
    (OverlayAnchor::Center, "Center"),
    (OverlayAnchor::MiddleRight, "Middle Right"),
    (OverlayAnchor::BottomLeft, "Bottom Left"),
    (OverlayAnchor::BottomCenter, "Bottom Center"),
    (OverlayAnchor::BottomRight, "Bottom Right"),
];

pub struct OverlayTab {
    scroll: ScrollHandle,
    close: CloseLink,
    shown: OverlaySettings,
    _watch: Watch,
}

impl OverlayTab {
    pub fn new(close: CloseLink, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch.store_if(&model.settings, cx, |this: &mut OverlayTab, s, _| {
            let next = s.get().overlay.clamped();
            std::mem::replace(&mut this.shown, next.clone()) != next
        });
        let shown = model.settings.read(cx).get().overlay.clamped();
        Self {
            scroll: ScrollHandle::new(),
            close,
            shown,
            _watch: watch,
        }
    }
}

fn change(cx: &mut App, f: impl FnOnce(&mut OverlaySettings)) {
    let settings = Model::global(cx).settings.clone();
    settings.update(cx, |s, cx| {
        s.change(
            |cfg| {
                let mut next = cfg.overlay.clamped();
                f(&mut next);
                cfg.overlay = next.clamped();
            },
            cx,
        );
    });
}

fn anchor_options() -> Vec<SelectOption<OverlayAnchor>> {
    ALL_ANCHORS
        .iter()
        .map(|(a, label)| SelectOption::new(*a, *label))
        .collect()
}

fn monitor_options(cx: &App) -> Vec<SelectOption<Option<String>>> {
    let mut out = vec![SelectOption::new(None, "Primary Monitor")];
    for (i, d) in cx.displays().into_iter().enumerate() {
        let bounds = d.bounds();
        let w = f32::from(bounds.size.width).round() as u32;
        let h = f32::from(bounds.size.height).round() as u32;
        let uuid = d.uuid().ok().map(|u| u.to_string());
        if let Some(id) = uuid {
            out.push(SelectOption::new(
                Some(id),
                format!("Display {} ({}×{})", i + 1, w, h),
            ));
        }
    }
    out
}

fn slider_row(
    id: &'static str,
    label: &'static str,
    value_text: impl Into<SharedString>,
    value: f32,
    min: f32,
    max: f32,
    step: f32,
    disabled: bool,
    on_change: impl Fn(&f32, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    card(cx)
        .px_4()
        .py_3p5()
        .flex()
        .flex_col()
        .gap_2p5()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    Label::new(label)
                        .size(14.)
                        .weight(500.)
                        .color(if disabled {
                            theme.color_text_muted
                        } else {
                            theme.color_text_primary
                        }),
                )
                .child(
                    Label::new(value_text)
                        .font(FontRole::Meta)
                        .size(12.)
                        .color(theme.color_text_muted),
                ),
        )
        .child(
            Slider::new(id, value, min, max)
                .step(step)
                .fill()
                .disabled(disabled)
                .on_change(on_change),
        )
        .into_any_element()
}

fn select_row<T: Clone + PartialEq + 'static>(
    label: &'static str,
    description: &'static str,
    select: AnyElement,
    disabled: bool,
    cx: &App,
) -> AnyElement {
    let _ = std::marker::PhantomData::<T>;
    let theme = cx.theme();
    card(cx)
        .px_4()
        .py_3p5()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(
                    Label::new(label)
                        .size(14.)
                        .weight(500.)
                        .color(if disabled {
                            theme.color_text_muted
                        } else {
                            theme.color_text_primary
                        }),
                )
                .child(
                    div().mt_1().child(
                        Label::new(description)
                            .size(12.)
                            .line_height(12. * 1.45)
                            .color(theme.color_text_muted),
                    ),
                ),
        )
        .child(div().w(px(210.)).flex_none().child(select))
        .into_any_element()
}

fn render_mini_preview(s: &OverlaySettings, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let avatar = (24.0 * s.style.scale * 0.92).clamp(18.0, 32.0);
    let compact = s.style.compact;
    let voice_style = s.voice.style;
    let is_card = voice_style == VoiceOverlayStyle::Card;
    let is_pills = voice_style == VoiceOverlayStyle::Pills;
    let is_transparent = voice_style == VoiceOverlayStyle::Transparent;
    let pad = if is_card {
        if compact { 6.0 } else { 8.0 }
    } else {
        4.0
    };
    let gap = match voice_style {
        VoiceOverlayStyle::Card => {
            if compact { 2.0 } else { 3.0 }
        }
        VoiceOverlayStyle::Pills => {
            if compact { 4.0 } else { 5.0 }
        }
        VoiceOverlayStyle::Transparent => {
            if compact { 4.0 } else { 6.0 }
        }
    };
    let overall_opacity = s.style.opacity.clamp(0.15, 1.0);
    let dim_idle = s.voice.display_mode != VoiceOverlayDisplayMode::OnlySpeaking;
    let card_bg = decibell_ui::motion::mix(theme.t_sidebar, theme.t_raised, 0.35).opacity(0.94);

    let sample_row = |uid: i64, name: &'static str, speaking: bool, studio: bool, muted: bool| {
        let row_opacity = if dim_idle && !speaking { 0.50 } else { 1.0 };
        let veil_alpha = if dim_idle && !speaking { 0.28 } else { 0.0 };
        let avatar_radius = theme.avatar_radius(px(avatar));
        let pill_bg =
            decibell_ui::motion::mix(theme.t_sidebar, theme.t_raised, if speaking { 1.0 } else { 0.0 })
                .opacity(0.94);
        let pill_border = if speaking {
            theme.color_success.opacity(0.75)
        } else {
            theme.t_border
        };
        let make_avatar = || {
            div()
                .relative()
                .rounded(avatar_radius)
                .overflow_hidden()
                .child(LetterAvatar::new(uid, name, avatar))
                .when(veil_alpha > 0.01, |el| {
                    el.child(
                        div()
                            .absolute()
                            .inset_0()
                            .bg(theme.t_sidebar.opacity(veil_alpha)),
                    )
                })
        };
        let avatar_el = s.voice.show_avatars.then(|| {
            div()
                .flex_none()
                .rounded(avatar_radius + px(2.0))
                .p(px(2.0))
                .border_2()
                .border_color(if speaking {
                    theme.color_success
                } else {
                    gpui::transparent_black()
                })
                .when(is_transparent, |el| el.shadow(theme.shadow_raised.clone()))
                .child(make_avatar())
        });
        let name_el = s.voice.show_names.then(|| {
            let fg = if speaking {
                theme.color_text_bright
            } else if is_transparent && !dim_idle {
                theme.color_text_primary
            } else {
                theme.color_text_secondary
            };
            let weight = if speaking { 600. } else { 500. };
            let sz = if compact { 11.5 } else { 12.5 };
            if is_transparent {
                div()
                    .relative()
                    .child(
                        div().absolute().left_0().top(px(1.0)).child(
                            Label::new(name)
                                .size(sz)
                                .weight(weight)
                                .color(gpui::hsla(0., 0., 0., 0.90)),
                        ),
                    )
                    .child(Label::new(name).size(sz).weight(weight).color(fg))
                    .into_any_element()
            } else {
                Label::new(name).size(sz).weight(weight).color(fg).into_any_element()
            }
        });
        match s.voice.layout {
            OverlayLayout::AvatarsOnly => div()
                .rounded(avatar_radius + px(4.0))
                .p(px(2.0))
                .opacity(row_opacity)
                .when(!is_transparent, |el| {
                    el.bg(pill_bg)
                        .border_1()
                        .border_color(pill_border)
                        .shadow(theme.shadow_raised.clone())
                })
                .when(is_transparent, |el| {
                    el.border_2()
                        .border_color(if speaking {
                            theme.color_success
                        } else {
                            gpui::transparent_black()
                        })
                        .shadow(theme.shadow_raised.clone())
                })
                .child(make_avatar())
                .into_any_element(),
            OverlayLayout::Vertical => div()
                .relative()
                .flex()
                .items_center()
                .gap(px(7.0))
                .rounded(theme.radius_md)
                .opacity(row_opacity)
                .when(is_pills, |el| {
                    el.bg(pill_bg)
                        .border_1()
                        .border_color(pill_border)
                        .shadow(theme.shadow_raised.clone())
                })
                .when(is_card && speaking, |el| {
                    el.bg(theme.color_success.opacity(0.075))
                        .when(s.voice.layout == OverlayLayout::Vertical, |r| {
                            r.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top(px(5.0))
                                    .bottom(px(5.0))
                                    .w(px(2.0))
                                    .rounded_full()
                                    .bg(theme.color_success),
                            )
                        })
                })
                .px(px(if is_transparent {
                    2.0
                } else if compact {
                    7.0
                } else {
                    9.0
                }))
                .py(px(if is_transparent {
                    2.5
                } else if compact {
                    3.5
                } else {
                    5.0
                }))
                .children(avatar_el)
                .children(name_el)
                .when(studio && s.voice.show_names, |el| {
                    el.child(
                        div()
                            .ml_auto()
                            .rounded(theme.radius_sm)
                            .bg(if is_transparent {
                                theme.t_raised.opacity(0.84)
                            } else {
                                theme.t_high
                            })
                            .border_1()
                            .border_color(theme.t_border)
                            .px(px(4.5))
                            .py(px(1.5))
                            .child(
                                Label::new("STUDIO")
                                    .font(FontRole::Meta)
                                    .size(8.5)
                                    .weight(600.)
                                    .color(theme.color_text_primary),
                            ),
                    )
                })
                .when(muted, |el| {
                    el.child(
                        div().ml_auto().child(
                            Icon::new(IconName::StageMicOff)
                                .size(px(11.0))
                                .color(theme.color_error),
                        ),
                    )
                })
                .into_any_element(),
        }
    };

    let header = s.voice.show_channel_header.then(|| {
        if is_transparent {
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .px(px(2.0))
                .pb(px(2.0))
                .child(div().size(px(6.0)).rounded_full().bg(theme.color_success))
                .child(
                    Label::new("squad-voice")
                        .size(11.0)
                        .weight(600.)
                        .color(theme.color_text_primary),
                )
                .child(
                    Label::new("18 ms")
                        .font(FontRole::Meta)
                        .size(9.5)
                        .color(theme.color_success),
                )
                .into_any_element()
        } else if is_pills {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.0))
                .rounded(theme.radius_md)
                .bg(theme.t_sidebar.opacity(0.94))
                .border_1()
                .border_color(theme.t_border)
                .px(px(8.0))
                .py(px(3.5))
                .child(div().size(px(6.0)).rounded_full().bg(theme.color_success))
                .child(
                    Label::new("squad-voice")
                        .size(11.0)
                        .weight(600.)
                        .color(theme.color_text_primary),
                )
                .child(
                    Label::new("18 ms")
                        .font(FontRole::Meta)
                        .size(9.5)
                        .color(theme.color_success),
                )
                .into_any_element()
        } else {
            div()
                .flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_3()
                .px(px(2.0))
                .pb(px(5.0))
                .mb(px(2.0))
                .border_b_1()
                .border_color(theme.t_divider)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(div().size(px(6.0)).rounded_full().bg(theme.color_success))
                        .child(
                            Label::new("squad-voice")
                                .size(11.0)
                                .weight(600.)
                                .color(theme.color_text_primary),
                        ),
                )
                .child(
                    Label::new("18 ms")
                        .font(FontRole::Meta)
                        .size(9.5)
                        .color(theme.color_success),
                )
                .into_any_element()
        }
    });

    let list = match s.voice.layout {
        OverlayLayout::Vertical => div()
            .flex()
            .flex_col()
            .w(px(228.0))
            .gap(px(gap))
            .children(header)
            .child(sample_row(1, "Alex", true, true, false))
            .child(sample_row(2, "Jordan", false, false, true)),
        OverlayLayout::AvatarsOnly => div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(if is_transparent { 10.0 } else { gap }))
            .children(header)
            .child(sample_row(1, "Alex", true, false, false))
            .child(sample_row(2, "Jordan", false, false, true)),
    };

    // Slightly elevated neutral dark backdrop so Transparent, Pills, and Card are all clear.
    div()
        .w_full()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(theme.color_border_divider)
        .bg(theme.color_bg_lighter)
        .p_5()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(gap))
                .opacity(overall_opacity)
                .when(is_card, |el| {
                    el.p(px(pad))
                        .rounded(theme.radius_lg)
                        .bg(card_bg)
                        .border_1()
                        .border_color(theme.t_border)
                        .shadow(theme.shadow_float.clone())
                })
                .child(list),
        )
        .into_any_element()
}

impl Render for OverlayTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.shown.clone();
        let supported = cx.supports_native_overlay();
        let compositor = cx.compositor_name();
        let controls_disabled = !supported || !s.enabled;

        let (status_title, status_detail, status_ok) = if cfg!(windows) {
            (
                "Windows DirectComposition Overlay",
                "Ready — renders above borderless fullscreen and windowed apps with zero game injection.",
                true,
            )
        } else if supported {
            (
                "Wayland Layer Shell Overlay",
                "Ready — uses zwlr_layer_shell_v1 to render above fullscreen windows.",
                true,
            )
        } else if compositor == "X11" {
            (
                "Overlay unavailable on X11",
                "Native compositor overlay currently supports Windows and Wayland compositors with wlr-layer-shell.",
                false,
            )
        } else {
            (
                "Compositor does not support Layer Shell",
                "This Wayland compositor (for example GNOME/Mutter) does not expose zwlr_layer_shell_v1.",
                false,
            )
        };

        let monitors = monitor_options(cx);
        let theme = cx.theme();
        let status_card = card(cx)
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_2p5()
                    .child(
                        div()
                            .mt(px(5.0))
                            .size(px(8.0))
                            .flex_none()
                            .rounded_full()
                            .bg(if status_ok {
                                theme.color_success
                            } else {
                                theme.color_warning
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                Label::new(status_title)
                                    .size(14.)
                                    .weight(600.)
                                    .color(theme.color_text_bright),
                            )
                            .child(
                                div().mt_0p5().child(
                                    Label::new(status_detail)
                                        .size(12.)
                                        .line_height(12. * 1.5)
                                        .color(theme.color_text_muted),
                                ),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("overlay-edit-on-screen", "Edit Layout on Screen")
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Sm)
                            .disabled(controls_disabled)
                            .on_click(|_, _, cx| {
                                let model = Model::global(cx).clone();
                                model.live.overlay_commands.update(cx, |o, cx| {
                                    o.send(OverlayCommand::SetUnlocked(true), cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("overlay-configure-hotkeys", "Configure Hotkeys")
                            .variant(ButtonVariant::Secondary)
                            .size(ButtonSize::Sm)
                            .on_click(|_, _, cx| {
                                let model = Model::global(cx).clone();
                                model.nav.update(cx, |n, cx| {
                                    n.set_settings_tab("keybinds", cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("overlay-reset-positions", "Reset Positions")
                            .variant(ButtonVariant::Ghost)
                            .size(ButtonSize::Sm)
                            .disabled(!supported)
                            .on_click(|_, _, cx| {
                                change(cx, |o| {
                                    o.voice.placement = OverlayPlacement::voice_default();
                                    o.notifications.placement =
                                        OverlayPlacement::notifications_default();
                                    o.quick_actions.placement =
                                        OverlayPlacement::quick_actions_default();
                                    o.toolbar_placement = OverlayPlacement::toolbar_default();
                                });
                            }),
                    ),
            );

        let preview = render_mini_preview(&s, cx);

        let general = div()
            .flex()
            .flex_col()
            .gap_2p5()
            .child(section_label("General", true, cx))
            .child(
                ToggleRow::new(
                    "overlay-enabled",
                    "Enable Overlay",
                    "Show Decibell's lightweight native overlay over games and fullscreen apps. Zero windows exist when idle.",
                    s.enabled,
                )
                .disabled(!supported)
                .on_toggle(move |on, _, cx| change(cx, |o| o.enabled = *on)),
            )
            .child(select_row::<Option<String>>(
                "Monitor",
                "Choose which display the overlay attaches to.",
                Select::options("overlay-monitor", Some(s.monitor.clone()), monitors)
                    .disabled(controls_disabled)
                    .on_change(|v: &Option<String>, _, cx| {
                        let next = v.clone();
                        change(cx, |o| o.monitor = next);
                    })
                    .into_any_element(),
                controls_disabled,
                cx,
            ))
            .child(
                ToggleRow::new(
                    "overlay-hide-focused",
                    "Hide while Decibell is focused",
                    "Automatically tear down overlay surfaces whenever the main Decibell window is active.",
                    s.hide_when_focused,
                )
                .disabled(controls_disabled)
                .on_toggle(move |on, _, cx| change(cx, |o| o.hide_when_focused = *on)),
            )
            .child(
                ToggleRow::new(
                    "overlay-exclude-capture",
                    "Hide from screen capture",
                    "Exclude overlay surfaces from recordings and streams on Windows (WDA_EXCLUDEFROMCAPTURE).",
                    s.exclude_from_capture,
                )
                .disabled(controls_disabled)
                .on_toggle(move |on, _, cx| change(cx, |o| o.exclude_from_capture = *on)),
            )
            .child(
                ToggleRow::new(
                    "overlay-suppress-os",
                    "Suppress duplicate OS notifications",
                    "Skip system toast banners while overlay notifications are active to avoid double popups.",
                    s.suppress_os_notifications,
                )
                .disabled(controls_disabled)
                .on_toggle(move |on, _, cx| change(cx, |o| o.suppress_os_notifications = *on)),
            );

        let voice_disabled = controls_disabled || !s.voice.enabled;
        let voice = div()
            .flex()
            .flex_col()
            .gap_2p5()
            .child(section_label("Voice HUD", true, cx))
            .child(
                ToggleRow::new(
                    "overlay-voice-enabled",
                    "Show Voice HUD",
                    "Display active voice channel participants, speaking rings, and mute status.",
                    s.voice.enabled,
                )
                .disabled(controls_disabled)
                .on_toggle(move |on, _, cx| change(cx, |o| o.voice.enabled = *on)),
            )
            .child(
                card(cx)
                    .px_4()
                    .py_3p5()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        Label::new("Layout")
                            .size(14.)
                            .weight(500.)
                            .color(cx.theme().color_text_primary),
                    )
                    .child(
                        SegmentedControl::new(
                            "overlay-voice-layout",
                            vec![
                                Segment::new(OverlayLayout::Vertical, "Vertical"),
                                Segment::new(OverlayLayout::AvatarsOnly, "Avatars Only"),
                            ],
                            s.voice.layout,
                        )
                        .disabled(voice_disabled)
                        .on_change(|v: &OverlayLayout, _, cx| {
                            let next = *v;
                            change(cx, |o| o.voice.layout = next);
                        }),
                    ),
            )
            .child(
                card(cx)
                    .px_4()
                    .py_3p5()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        Label::new("Voice style")
                            .size(14.)
                            .weight(500.)
                            .color(cx.theme().color_text_primary),
                    )
                    .child(
                        SegmentedControl::new(
                            "overlay-voice-style",
                            vec![
                                Segment::new(VoiceOverlayStyle::Card, "Card"),
                                Segment::new(VoiceOverlayStyle::Pills, "Pills"),
                                Segment::new(VoiceOverlayStyle::Transparent, "Transparent"),
                            ],
                            s.voice.style,
                        )
                        .disabled(voice_disabled)
                        .on_change(|v: &VoiceOverlayStyle, _, cx| {
                            let next = *v;
                            change(cx, |o| o.voice.style = next);
                        }),
                    ),
            )
            .child(
                card(cx)
                    .px_4()
                    .py_3p5()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        Label::new("Participants")
                            .size(14.)
                            .weight(500.)
                            .color(cx.theme().color_text_primary),
                    )
                    .child(
                        SegmentedControl::new(
                            "overlay-voice-display",
                            vec![
                                Segment::new(VoiceOverlayDisplayMode::OnlySpeaking, "Only Speaking"),
                                Segment::new(VoiceOverlayDisplayMode::SpeakingFirst, "Speaking First"),
                                Segment::new(VoiceOverlayDisplayMode::All, "All"),
                            ],
                            s.voice.display_mode,
                        )
                        .disabled(voice_disabled)
                        .on_change(|v: &VoiceOverlayDisplayMode, _, cx| {
                            let next = *v;
                            change(cx, |o| o.voice.display_mode = next);
                        }),
                    ),
            )
            .child(select_row::<OverlayAnchor>(
                "Anchor position",
                "Corner or edge the Voice HUD attaches to and grows away from.",
                Select::options(
                    "overlay-voice-anchor",
                    Some(s.voice.placement.anchor),
                    anchor_options(),
                )
                .disabled(voice_disabled)
                .on_change(|v: &OverlayAnchor, _, cx| {
                    let next = *v;
                    change(cx, |o| o.voice.placement.anchor = next);
                })
                .into_any_element(),
                voice_disabled,
                cx,
            ))
            .child(slider_row(
                "overlay-max-users",
                "Max visible participants",
                s.voice.max_users.to_string(),
                s.voice.max_users as f32,
                1.0,
                20.0,
                1.0,
                voice_disabled,
                |v, _, cx| {
                    let n = v.round().clamp(1.0, 20.0) as u8;
                    change(cx, |o| o.voice.max_users = n);
                },
                cx,
            ))
            .child(slider_row(
                "overlay-speaking-hold",
                "Speaking hold decay",
                format!("{} ms", s.voice.speaking_hold_ms),
                s.voice.speaking_hold_ms.min(2000) as f32,
                0.0,
                2000.0,
                100.0,
                voice_disabled,
                |v, _, cx| {
                    let ms = v.round().clamp(0.0, 5000.0) as u32;
                    change(cx, |o| o.voice.speaking_hold_ms = ms);
                },
                cx,
            ))
            .child(
                ToggleRow::new(
                    "overlay-voice-header",
                    "Show channel header & ping",
                    "Display the connected channel name and live latency indicator.",
                    s.voice.show_channel_header,
                )
                .disabled(voice_disabled)
                .on_toggle(move |on, _, cx| change(cx, |o| o.voice.show_channel_header = *on)),
            )
            .child(
                ToggleRow::new(
                    "overlay-voice-avatars",
                    "Show avatars",
                    "Render participant profile pictures or letter avatars. At least one of avatars or names must stay enabled.",
                    s.voice.show_avatars,
                )
                .disabled(voice_disabled || !s.voice.show_names)
                .on_toggle(move |on, _, cx| {
                    change(cx, |o| {
                        if !*on && !o.voice.show_names {
                            return;
                        }
                        o.voice.show_avatars = *on;
                    })
                }),
            )
            .child(
                ToggleRow::new(
                    "overlay-voice-names",
                    "Show names",
                    "Display usernames alongside avatars in Vertical layout.",
                    s.voice.show_names,
                )
                .disabled(voice_disabled || !s.voice.show_avatars)
                .on_toggle(move |on, _, cx| {
                    change(cx, |o| {
                        if !*on && !o.voice.show_avatars {
                            return;
                        }
                        o.voice.show_names = *on;
                    })
                }),
            )
            .child(
                ToggleRow::new(
                    "overlay-self-muted-cue",
                    "Show \"You're muted\" cue",
                    "Display a subtle alert pill if you speak while your microphone is muted.",
                    s.voice.show_self_muted_cue,
                )
                .disabled(voice_disabled)
                .on_toggle(move |on, _, cx| change(cx, |o| o.voice.show_self_muted_cue = *on)),
            );

        let notif_disabled = controls_disabled || !s.notifications.enabled;
        let notifications = div()
            .flex()
            .flex_col()
            .gap_2p5()
            .child(section_label("Notifications & Calls", true, cx))
            .child(
                ToggleRow::new(
                    "overlay-notif-enabled",
                    "Show overlay notifications",
                    "Display DM alerts, @mentions, and incoming calls in an independent corner.",
                    s.notifications.enabled,
                )
                .disabled(controls_disabled)
                .on_toggle(move |on, _, cx| change(cx, |o| o.notifications.enabled = *on)),
            )
            .child(select_row::<OverlayAnchor>(
                "Anchor position",
                "Corner or edge where notifications stack.",
                Select::options(
                    "overlay-notif-anchor",
                    Some(s.notifications.placement.anchor),
                    anchor_options(),
                )
                .disabled(notif_disabled)
                .on_change(|v: &OverlayAnchor, _, cx| {
                    let next = *v;
                    change(cx, |o| o.notifications.placement.anchor = next);
                })
                .into_any_element(),
                notif_disabled,
                cx,
            ))
            .child(
                ToggleRow::new(
                    "overlay-notif-dms",
                    "Direct messages",
                    "Show incoming DM notifications on the overlay.",
                    s.notifications.show_dm_messages,
                )
                .disabled(notif_disabled)
                .on_toggle(move |on, _, cx| change(cx, |o| o.notifications.show_dm_messages = *on)),
            )
            .child(
                ToggleRow::new(
                    "overlay-notif-mentions",
                    "Mentions & replies",
                    "Show @mention and reply notifications from communities.",
                    s.notifications.show_mentions,
                )
                .disabled(notif_disabled)
                .on_toggle(move |on, _, cx| change(cx, |o| o.notifications.show_mentions = *on)),
            )
            .child(
                ToggleRow::new(
                    "overlay-notif-calls",
                    "Incoming calls",
                    "Show ringing call banners with hotkey hints (clickable when unlocked).",
                    s.notifications.show_incoming_calls,
                )
                .disabled(notif_disabled)
                .on_toggle(move |on, _, cx| change(cx, |o| o.notifications.show_incoming_calls = *on)),
            )
            .child(
                ToggleRow::new(
                    "overlay-notif-privacy",
                    "Hide message content",
                    "Display \"New message\" instead of message text (safe while streaming).",
                    s.notifications.hide_message_content,
                )
                .disabled(notif_disabled)
                .on_toggle(move |on, _, cx| {
                    change(cx, |o| o.notifications.hide_message_content = *on);
                }),
            )
            .child(slider_row(
                "overlay-notif-duration",
                "Display duration",
                format!("{} s", s.notifications.duration_secs),
                s.notifications.duration_secs as f32,
                2.0,
                15.0,
                1.0,
                notif_disabled,
                |v, _, cx| {
                    let secs = v.round().clamp(2.0, 15.0) as u8;
                    change(cx, |o| o.notifications.duration_secs = secs);
                },
                cx,
            ))
            .child(slider_row(
                "overlay-notif-max",
                "Max simultaneous toasts",
                s.notifications.max_visible.to_string(),
                s.notifications.max_visible as f32,
                1.0,
                5.0,
                1.0,
                notif_disabled,
                |v, _, cx| {
                    let max = v.round().clamp(1.0, 5.0) as u8;
                    change(cx, |o| o.notifications.max_visible = max);
                },
                cx,
            ));

        let style = div()
            .flex()
            .flex_col()
            .gap_2p5()
            .child(section_label("Appearance", true, cx))
            .child(slider_row(
                "overlay-opacity",
                "Opacity",
                format!("{}%", (s.style.opacity * 100.0).round() as i32),
                (s.style.opacity * 100.0).round(),
                15.0,
                100.0,
                5.0,
                controls_disabled,
                |v, _, cx| {
                    let next = (v / 100.0).clamp(0.15, 1.0);
                    change(cx, |o| o.style.opacity = next);
                },
                cx,
            ))
            .child(slider_row(
                "overlay-scale",
                "Overlay scale",
                format!("{}%", (s.style.scale * 100.0).round() as i32),
                (s.style.scale * 100.0).round(),
                75.0,
                150.0,
                5.0,
                controls_disabled,
                |v, _, cx| {
                    let next = (v / 100.0).clamp(0.75, 1.5);
                    change(cx, |o| o.style.scale = next);
                },
                cx,
            ))
            .child(
                ToggleRow::new(
                    "overlay-compact",
                    "Compact density",
                    "Tighter padding and spacing for smaller corner footprints.",
                    s.style.compact,
                )
                .disabled(controls_disabled)
                .on_toggle(move |on, _, cx| change(cx, |o| o.style.compact = *on)),
            )
            .child(
                ToggleRow::new(
                    "overlay-blur",
                    "Compositor backdrop blur",
                    "Request background blur on Wayland compositors supporting ext-background-effect or KDE blur.",
                    s.style.blur,
                )
                .disabled(controls_disabled)
                .on_toggle(move |on, _, cx| change(cx, |o| o.style.blur = *on)),
            );

        let body = div()
            .flex()
            .flex_col()
            .gap_5()
            .child(status_card)
            .child(preview)
            .child(general)
            .child(voice)
            .child(notifications)
            .child(style);

        super::pane(TabId::Overlay, &self.scroll, &self.close).child(body)
    }
}
