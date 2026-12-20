//! Full-output interactive unlock canvas styled after Discord Overlay v3 in Decibell's Pure
//! Black / Gray palette. Every element is independently movable inside the always-visible
//! rounded outer limits frame (`OVERLAY_EDGE_INSET_PX`) with zero snapping:
//!
//! - **Toolbar** (default top-right): `Widgets` | `Hide All` | `Reset Default Layout` | `×`
//!   (+ quiet hotkey hint below `×`).
//! - **Notifications** (default top-left): translucent rounded placeholder (or live call/toasts)
//!   with external floating micro-bar (`Notifications` + gear + eye-off).
//! - **Quick Actions** (default below Notifications): compact horizontal action bar (Mic, Deafen,
//!   Open Decibell, Settings, Leave when in voice) with external floating micro-bar
//!   (`Quick Actions` + pin + eye-off).
//! - **Voice** (default below Quick Actions): translucent rounded placeholder (or live
//!   participants with click-for-volume drawer) with external floating micro-bar (`Voice` + gear
//!   + eye-off).
//! - **Settings & Widgets Panel** (opened from `Widgets` or any widget gear): movable tabbed
//!   popover (`Widgets` | `Voice` | `Alerts` | `Style`) with direct link to Full Settings.

use decibell_common::UserAvatar;
use decibell_core::config::{
    OverlayLayout, OverlayPlacement, OverlaySettings, VoiceOverlayDisplayMode, VoiceOverlayStyle,
};
use decibell_core::hotkeys::Action;
use decibell_model::ids::Uid;
use decibell_model::live::calls::CallStatus;
use decibell_model::live::hotkeys::{bindings as hotkey_bindings, combo_label};
use decibell_model::live::voice::gain::{
    DEFAULT_DB, MAX_PERCENT, MIN_PERCENT, db_to_loudness_percent, locally_muted, percent_to_db,
    user_db,
};
use decibell_model::stores::overlays::modal;
use decibell_model::{Model, actions};
use decibell_ui::identity::{avatar_color, person_slot};
use decibell_ui::motion::{self, EASE_OUT, POP, Transition};
use decibell_ui::{
    ActiveTheme as _, FontRole, Icon, IconName, Label, ScrollArea, ScrollHandle, Segment,
    SegmentedControl, Slider, Switch,
};
use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, Context, DispatchPhase, Entity, FocusHandle,
    IntoElement, KeyDownEvent, MouseButton, MouseMoveEvent, MouseUpEvent, Pixels, Point, Render,
    Size, Subscription, Window, canvas, div, point, prelude::*, px, size,
};

use crate::notifications_hud::{breathing_ring, estimate_notifications_hud_size};
use crate::placement::{
    ClampResult, OVERLAY_EDGE_INSET_PX, clamp_drag_position, compute_window_bounds,
};
use crate::state::{OverlayRuntimeState, OverlayToast, select_voice_participants};
use crate::voice_hud::{OVERLAY_AVATAR_PX, estimate_voice_hud_size};

const INLINE_VOLUME_HEIGHT: f32 = 38.0;
const MICRO_BAR_HEIGHT: f32 = 24.0;
const MICRO_BAR_GAP: f32 = 5.0;
const BACKDROP_FADE: Transition = Transition::new(70, EASE_OUT);
const DOCK_POP: Transition = Transition::new(85, POP);
const TOOLBAR_WIDTH: f32 = 396.0;
const TOOLBAR_HEIGHT: f32 = 40.0;
const QUICK_ACTIONS_HEIGHT: f32 = 48.0;
const PANEL_WIDTH: f32 = 368.0;
const PANEL_HEIGHT: f32 = 456.0;
const EMPTY_NOTIF_SIZE: (f32, f32) = (316.0, 74.0);
const EMPTY_VOICE_SIZE: (f32, f32) = (264.0, 64.0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragZone {
    Voice,
    Notifications,
    QuickActions,
    Toolbar,
    SettingsPanel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Widgets,
    Voice,
    Alerts,
    Style,
}

#[derive(Debug, Clone)]
struct ActiveDrag {
    target: DragZone,
    grab_offset: Point<Pixels>,
    origin: Point<Pixels>,
    widget_size: Size<Pixels>,
    clamped: ClampResult,
}

/// Whether the primary left mouse button is currently reported as held down.
fn is_left_button_held(pressed: Option<MouseButton>) -> bool {
    pressed == Some(MouseButton::Left)
}

/// Subtracts `offset` from `position` to compute a dragged widget's raw top-left origin.
fn drag_raw_origin(position: Point<Pixels>, grab_offset: Point<Pixels>) -> Point<Pixels> {
    point(position.x - grab_offset.x, position.y - grab_offset.y)
}

/// Converts a slider percentage (`0..=200`) into a clamped dB gain value for voice users.
fn slider_percent_to_db(percent: f32) -> f64 {
    percent_to_db((percent as f64).clamp(MIN_PERCENT, MAX_PERCENT))
}

/// Places a floating widget's external micro-bar directly below it, or above if near the bottom
/// edge of the outer limits frame so it never clips outside.
fn micro_bar_above(widget_top: Pixels, widget_height: Pixels, viewport_height: Pixels) -> bool {
    let bottom_limit = f32::from(viewport_height) - OVERLAY_EDGE_INSET_PX;
    f32::from(widget_top) + f32::from(widget_height) + MICRO_BAR_GAP + MICRO_BAR_HEIGHT
        > bottom_limit
}

fn bound_lock_combo(cx: &App) -> Option<String> {
    let settings = Model::global(cx).settings.read(cx).get();
    let list = hotkey_bindings(settings);
    if let Some(b) = list
        .iter()
        .find(|b| b.action == Action::ToggleOverlayLock && !b.keys.is_empty())
    {
        return Some(combo_label(&b.keys));
    }
    list.iter()
        .find(|b| b.action == Action::HoldOverlayInteract && !b.keys.is_empty())
        .map(|b| format!("Hold {}", combo_label(&b.keys)))
}

fn change_overlay(cx: &mut App, f: impl FnOnce(&mut OverlaySettings)) {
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

fn reset_default_layout(cx: &mut App) {
    change_overlay(cx, |o| {
        o.notifications.enabled = true;
        o.notifications.placement = OverlayPlacement::notifications_default();
        o.quick_actions.enabled = true;
        o.quick_actions.placement = OverlayPlacement::quick_actions_default();
        o.voice.enabled = true;
        o.voice.placement = OverlayPlacement::voice_default();
        o.toolbar_placement = OverlayPlacement::toolbar_default();
    });
}

fn widgets_grid_icon(color: gpui::Hsla) -> AnyElement {
    let sq = || div().size(px(5.0)).rounded(px(1.5)).bg(color);
    div()
        .flex()
        .flex_none()
        .flex_col()
        .gap(px(2.0))
        .child(div().flex().gap(px(2.0)).child(sq()).child(sq()))
        .child(div().flex().gap(px(2.0)).child(sq()).child(sq()))
        .into_any_element()
}

fn panel_toggle_row(
    id: &'static str,
    label: &'static str,
    checked: bool,
    disabled: bool,
    on_toggle: impl Fn(&bool, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    div()
        .flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_3()
        .py(px(3.5))
        .child(
            Label::new(label)
                .size(12.5)
                .weight(500.)
                .color(if disabled {
                    theme.color_text_muted
                } else {
                    theme.color_text_primary
                }),
        )
        .child(
            Switch::new(id, checked)
                .disabled(disabled)
                .on_toggle(on_toggle),
        )
        .into_any_element()
}

fn panel_slider_row(
    id: &'static str,
    label: &'static str,
    value_text: String,
    value: f32,
    min: f32,
    max: f32,
    step: f32,
    on_change: impl Fn(&f32, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    div()
        .flex()
        .w_full()
        .flex_col()
        .gap(px(5.0))
        .py(px(3.5))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    Label::new(label)
                        .size(12.5)
                        .weight(500.)
                        .color(theme.color_text_primary),
                )
                .child(
                    Label::new(value_text)
                        .font(FontRole::Meta)
                        .size(11.0)
                        .color(theme.color_text_muted),
                ),
        )
        .child(
            Slider::new(id, value, min, max)
                .step(step)
                .fill()
                .on_change(on_change),
        )
        .into_any_element()
}

fn micro_icon_btn(
    id: &'static str,
    icon: IconName,
    active: bool,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let theme = cx.theme();
    div()
        .id(id)
        .flex()
        .size(px(18.0))
        .flex_none()
        .items_center()
        .justify_center()
        .rounded(theme.radius_sm)
        .bg(if active {
            theme.t_high
        } else {
            gpui::transparent_black()
        })
        .hover(|s| s.bg(theme.color_surface_hover))
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(Icon::new(icon).size(px(11.5)).color(if active {
            theme.color_text_bright
        } else {
            theme.color_text_secondary
        }))
}

/// Full-screen transparent interactive surface shown while the overlay is unlocked.
pub struct EditCanvasView {
    runtime: Entity<OverlayRuntimeState>,
    main_window: AnyWindowHandle,
    focus_handle: FocusHandle,
    focused_once: bool,
    drag: Option<ActiveDrag>,
    selected_volume_uid: Option<Uid>,
    settings_open: bool,
    settings_tab: SettingsTab,
    settings_origin: Option<Point<Pixels>>,
    settings_scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl EditCanvasView {
    pub fn new(
        runtime: Entity<OverlayRuntimeState>,
        main_window: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) -> Self {
        let model = Model::global(cx).clone();
        let _subs = vec![
            cx.observe(&runtime, |_, _, cx| cx.notify()),
            cx.observe(&model.settings, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.session, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.participants, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.speaking, |_, _, cx| cx.notify()),
            cx.observe(&model.live.calls, |_, _, cx| cx.notify()),
        ];
        Self {
            runtime,
            main_window,
            focus_handle: cx.focus_handle(),
            focused_once: false,
            drag: None,
            selected_volume_uid: None,
            settings_open: false,
            settings_tab: SettingsTab::Widgets,
            settings_origin: None,
            settings_scroll: ScrollHandle::new(),
            _subs,
        }
    }

    fn relock(&mut self, cx: &mut Context<Self>) {
        self.drag = None;
        self.selected_volume_uid = None;
        self.settings_open = false;
        self.runtime.update(cx, |rt, cx| rt.set_unlocked(false, cx));
    }

    fn dismiss_layer(&mut self, cx: &mut Context<Self>) {
        if self.settings_open {
            self.settings_open = false;
            cx.notify();
        } else {
            self.relock(cx);
        }
    }

    fn open_settings_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        if self.settings_open && self.settings_tab == tab {
            self.settings_open = false;
        } else {
            self.settings_open = true;
            self.settings_tab = tab;
        }
        cx.notify();
    }

    fn commit_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        if drag.target == DragZone::SettingsPanel {
            self.settings_origin = Some(drag.clamped.origin);
            cx.notify();
            return;
        }
        let placement = drag.clamped.placement;
        let model = Model::global(cx).clone();
        model.settings.update(cx, |s, cx| {
            s.change(
                |cfg| match drag.target {
                    DragZone::Voice => cfg.overlay.voice.placement = placement.clone(),
                    DragZone::Notifications => {
                        cfg.overlay.notifications.placement = placement.clone();
                    }
                    DragZone::QuickActions => {
                        cfg.overlay.quick_actions.placement = placement.clone();
                    }
                    DragZone::Toolbar => cfg.overlay.toolbar_placement = placement.clone(),
                    DragZone::SettingsPanel => {}
                },
                cx,
            );
        });
        cx.notify();
    }

    fn begin_drag(
        &mut self,
        target: DragZone,
        pointer: Point<Pixels>,
        current_origin: Point<Pixels>,
        widget_size: Size<Pixels>,
        viewport: Size<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let grab_offset = point(pointer.x - current_origin.x, pointer.y - current_origin.y);
        let clamped = clamp_drag_position(
            viewport,
            widget_size,
            current_origin,
            OVERLAY_EDGE_INSET_PX,
        );
        self.drag = Some(ActiveDrag {
            target,
            grab_offset,
            origin: clamped.origin,
            widget_size,
            clamped,
        });
        cx.notify();
    }

    fn update_drag(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.drag.is_some() && !is_left_button_held(event.pressed_button) {
            self.commit_drag(cx);
            return;
        }
        let Some(drag) = self.drag.as_mut() else {
            return;
        };
        let raw_origin = drag_raw_origin(event.position, drag.grab_offset);
        let clamped = clamp_drag_position(
            window.viewport_size(),
            drag.widget_size,
            raw_origin,
            OVERLAY_EDGE_INSET_PX,
        );
        drag.origin = clamped.origin;
        drag.clamped = clamped;
        if drag.target == DragZone::SettingsPanel {
            self.settings_origin = Some(drag.origin);
        }
        cx.notify();
    }

    fn on_drag_end(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        if event.button == MouseButton::Left && self.drag.is_some() {
            self.commit_drag(cx);
        }
    }

    fn widget_frame_border(&self, zone: DragZone, cx: &App) -> gpui::Hsla {
        let theme = cx.theme();
        let dragging = self.drag.as_ref().is_some_and(|d| d.target == zone);
        if dragging {
            theme.color_text_muted.opacity(0.75)
        } else {
            theme.color_text_muted.opacity(0.32)
        }
    }

    /// Renders a Discord-style widget wrapper: drag anywhere on the frame, with a compact
    /// floating micro-toolbar positioned just below (or above when near the bottom limit).
    #[allow(clippy::too_many_arguments)]
    fn render_widget_shell(
        &self,
        id: &'static str,
        zone: DragZone,
        origin: Point<Pixels>,
        widget_size: Size<Pixels>,
        viewport: Size<Pixels>,
        body: AnyElement,
        micro_bar: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let dragging_this = self.drag.as_ref().is_some_and(|d| d.target == zone);
        let above = micro_bar_above(origin.y, widget_size.height, viewport.height);
        let bar_top = if above {
            origin.y - px(MICRO_BAR_HEIGHT + MICRO_BAR_GAP)
        } else {
            origin.y + widget_size.height + px(MICRO_BAR_GAP)
        };
        let border = self.widget_frame_border(zone, cx);

        div()
            .child(
                div()
                    .id(id)
                    .absolute()
                    .left(origin.x)
                    .top(origin.y)
                    .w(widget_size.width)
                    .h(widget_size.height)
                    .rounded(cx.theme().radius_lg)
                    .border_1()
                    .border_color(border)
                    .overflow_hidden()
                    .map(|el| {
                        if dragging_this {
                            el.cursor_grabbing()
                        } else {
                            el.cursor_grab()
                        }
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.begin_drag(zone, ev.position, origin, widget_size, viewport, cx);
                        }),
                    )
                    .child(body),
            )
            .child(
                div()
                    .id(gpui::SharedString::from(format!("{id}-bar")))
                    .absolute()
                    .left(origin.x)
                    .top(bar_top)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(micro_bar),
            )
            .into_any_element()
    }

    fn render_micro_bar(
        &self,
        title: &'static str,
        extra_buttons: Vec<AnyElement>,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        div()
            .flex()
            .h(px(MICRO_BAR_HEIGHT))
            .items_center()
            .gap(px(4.0))
            .px(px(7.0))
            .rounded(theme.radius_md)
            .bg(theme.t_raised.opacity(0.92))
            .border_1()
            .border_color(theme.t_border)
            .child(
                Label::new(title)
                    .size(11.0)
                    .weight(600.)
                    .color(theme.color_text_bright),
            )
            .children(extra_buttons)
            .into_any_element()
    }

    fn render_notifications_zone(
        &self,
        settings: &OverlaySettings,
        viewport: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let model = Model::global(cx).clone();
        let incoming = {
            let calls = model.live.calls.read(cx);
            if calls.status == CallStatus::Incoming && settings.notifications.show_incoming_calls {
                calls.incoming.as_ref().map(|inc| {
                    let name = model.name_of(inc.from_uid, &inc.from, cx);
                    (inc.from_uid, name)
                })
            } else {
                None
            }
        };
        let toasts: Vec<OverlayToast> = self.runtime.read(cx).toasts.items().to_vec();
        let has_real = incoming.is_some() || !toasts.is_empty();
        let widget_size = if has_real {
            let est = estimate_notifications_hud_size(settings, toasts.len(), incoming.is_some());
            size(est.width + px(4.0), est.height + px(4.0))
        } else {
            size(px(EMPTY_NOTIF_SIZE.0), px(EMPTY_NOTIF_SIZE.1))
        };

        let origin = match &self.drag {
            Some(d) if d.target == DragZone::Notifications => d.origin,
            _ => compute_window_bounds(
                Bounds::new(Point::default(), viewport),
                widget_size,
                &settings.notifications.placement,
            )
            .origin,
        };

        let theme = cx.theme();
        let scale = settings.style.scale;
        let body: AnyElement = if !has_real {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.t_sidebar.opacity(0.62))
                .child(
                    Icon::new(IconName::SettingsMessage)
                        .size(px(19.0))
                        .color(theme.color_text_muted),
                )
                .into_any_element()
        } else {
            let mut cards: Vec<AnyElement> = Vec::new();
            if let Some((caller_uid, caller_name)) = incoming {
                let tint = motion::mix(
                    theme.t_raised,
                    avatar_color(theme, person_slot(caller_uid, &caller_name)),
                    theme.palette.tile_tint,
                );
                let av_px = 38.0 * scale;
                let av_radius = f32::from(theme.avatar_radius(px(av_px)));
                let ring_size = 46.0 * scale;
                cards.push(
                    div()
                        .flex()
                        .w_full()
                        .items_center()
                        .gap(px(10.0 * scale))
                        .py(px(9.0 * scale))
                        .pl(px(11.0 * scale))
                        .pr(px(9.0 * scale))
                        .rounded(theme.radius_md)
                        .bg(tint)
                        .border_1()
                        .border_color(theme.t_border)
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
                                        .size(13.5 * scale)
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
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id("ov-call-decline")
                                        .flex()
                                        .w(px(40.0))
                                        .h(px(32.0))
                                        .items_center()
                                        .justify_center()
                                        .rounded(theme.radius_md)
                                        .bg(theme.color_error)
                                        .hover(|s| s.bg(theme.color_error.opacity(0.85)))
                                        .cursor_pointer()
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(|_, _, cx| {
                                            cx.stop_propagation();
                                            actions::calls::decline_call(cx);
                                        })
                                        .child(
                                            Icon::new(IconName::StageLeave)
                                                .size(px(15.0))
                                                .color(theme.color_on_error),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("ov-call-accept")
                                        .flex()
                                        .w(px(40.0))
                                        .h(px(32.0))
                                        .items_center()
                                        .justify_center()
                                        .rounded(theme.radius_md)
                                        .bg(theme.color_success)
                                        .hover(|s| s.bg(theme.color_success.opacity(0.85)))
                                        .cursor_pointer()
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(|_, _, cx| {
                                            cx.stop_propagation();
                                            actions::calls::accept_call(cx);
                                        })
                                        .child(
                                            Icon::new(IconName::ShellPhone)
                                                .size(px(15.0))
                                                .color(theme.color_bg_darkest),
                                        ),
                                ),
                        )
                        .into_any_element(),
                );
            }

            for toast in toasts {
                let toast_id = toast.id;
                cards.push(
                    div()
                        .flex()
                        .w_full()
                        .items_center()
                        .gap_2p5()
                        .px(px(10.0 * scale))
                        .py(px(9.0 * scale))
                        .rounded(theme.radius_md)
                        .bg(theme.t_raised)
                        .border_1()
                        .border_color(theme.t_border)
                        .child(UserAvatar::new(
                            toast.sender_uid,
                            toast.sender_name.clone(),
                            28.0 * scale,
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .flex()
                                        .min_w_0()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            Label::new(toast.sender_name)
                                                .size(12.0 * scale)
                                                .weight(600.)
                                                .color(theme.color_text_bright)
                                                .truncate(),
                                        )
                                        .when(!toast.context_label.is_empty(), |this| {
                                            this.child(
                                                div()
                                                    .flex_none()
                                                    .rounded(theme.radius_sm)
                                                    .bg(theme.t_high)
                                                    .border_1()
                                                    .border_color(theme.t_border)
                                                    .px(px(5.0))
                                                    .py(px(1.0))
                                                    .child(
                                                        Label::new(toast.context_label)
                                                            .font(FontRole::Meta)
                                                            .size(9.5)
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
                                    Label::new(toast.body)
                                        .size(11.0 * scale)
                                        .color(theme.color_text_secondary)
                                        .truncate(),
                                ),
                        )
                        .child(
                            div()
                                .id(("ov-toast-close", toast_id))
                                .flex()
                                .size_6()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_sm)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.color_surface_hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.runtime
                                        .update(cx, |rt, cx| rt.dismiss_toast(toast_id, cx));
                                }))
                                .child(
                                    Icon::new(IconName::WindowClose)
                                        .size(px(11.0))
                                        .color(theme.color_text_muted),
                                ),
                        )
                        .into_any_element(),
                );
            }

            div()
                .size_full()
                .flex()
                .flex_col()
                .bg(theme.t_sidebar.opacity(0.92))
                .p(px(6.0))
                .gap(px(6.0))
                .children(cards)
                .into_any_element()
        };

        let gear = micro_icon_btn(
            "ov-notif-gear",
            IconName::SettingsGear,
            self.settings_open && self.settings_tab == SettingsTab::Alerts,
            cx,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.open_settings_tab(SettingsTab::Alerts, cx);
        }))
        .into_any_element();
        let hide = micro_icon_btn("ov-notif-hide", IconName::StageEyeOff, false, cx)
            .on_click(|_, _, cx| {
                cx.stop_propagation();
                change_overlay(cx, |o| o.notifications.enabled = false);
            })
            .into_any_element();
        let micro_bar = self.render_micro_bar("Notifications", vec![gear, hide], cx);

        self.render_widget_shell(
            "ov-edit-notif-zone",
            DragZone::Notifications,
            origin,
            widget_size,
            viewport,
            body,
            micro_bar,
            cx,
        )
    }

    fn render_quick_actions_zone(
        &self,
        settings: &OverlaySettings,
        in_voice_or_call: bool,
        muted: bool,
        deafened: bool,
        viewport: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let btn_count = if in_voice_or_call { 5 } else { 4 };
        let width = 12.0 + btn_count as f32 * 38.0 + (btn_count - 1) as f32 * 6.0;
        let widget_size = size(px(width), px(QUICK_ACTIONS_HEIGHT));

        let origin = match &self.drag {
            Some(d) if d.target == DragZone::QuickActions => d.origin,
            _ => compute_window_bounds(
                Bounds::new(Point::default(), viewport),
                widget_size,
                &settings.quick_actions.placement,
            )
            .origin,
        };

        let theme = cx.theme();
        let main_window = self.main_window;
        let runtime = self.runtime.clone();

        let action_btn = |id: &'static str, icon: IconName, danger: bool, active: bool| {
            div()
                .id(id)
                .flex()
                .w(px(38.0))
                .h(px(34.0))
                .flex_none()
                .items_center()
                .justify_center()
                .rounded(theme.radius_md)
                .cursor_pointer()
                .bg(if danger || active {
                    theme.color_error.opacity(0.18)
                } else {
                    theme.t_high
                })
                .hover(|s| {
                    s.bg(if danger || active {
                        theme.color_error.opacity(0.28)
                    } else {
                        theme.color_surface_active
                    })
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(Icon::new(icon).size(px(16.0)).color(if danger || active {
                    theme.color_error
                } else {
                    theme.color_text_primary
                }))
        };

        let body = div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .px(px(6.0))
            .bg(theme.t_raised.opacity(0.95))
            .child(
                action_btn(
                    "ov-qa-mute",
                    if muted {
                        IconName::StageMicOff
                    } else {
                        IconName::StageMic
                    },
                    false,
                    muted,
                )
                .on_click(|_, _, cx| {
                    cx.stop_propagation();
                    actions::voice::toggle_mute(cx);
                }),
            )
            .child(
                action_btn(
                    "ov-qa-deafen",
                    if deafened {
                        IconName::StageHeadphonesOff
                    } else {
                        IconName::StageHeadphones
                    },
                    false,
                    deafened,
                )
                .on_click(|_, _, cx| {
                    cx.stop_propagation();
                    actions::voice::toggle_deafen(cx);
                }),
            )
            .child(
                action_btn("ov-qa-open", IconName::SettingsAppWindow, false, false).on_click(
                    move |_, _, cx| {
                        cx.stop_propagation();
                        runtime.update(cx, |rt, cx| rt.set_unlocked(false, cx));
                        let _ = main_window.update(cx, |_, window, _| {
                            window.activate_window();
                        });
                    },
                ),
            )
            .child(
                action_btn("ov-qa-settings", IconName::SettingsGear, false, false).on_click(
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_settings_tab(SettingsTab::Widgets, cx);
                    }),
                ),
            )
            .when(in_voice_or_call, |el| {
                el.child(
                    action_btn("ov-qa-leave", IconName::StageLeave, true, false).on_click(
                        |_, _, cx| {
                            cx.stop_propagation();
                            actions::voice::leave_voice_or_call(cx);
                        },
                    ),
                )
            })
            .into_any_element();

        let pin = micro_icon_btn(
            "ov-qa-pin",
            IconName::ChatPin,
            settings.quick_actions.pinned,
            cx,
        )
        .on_click(|_, _, cx| {
            cx.stop_propagation();
            change_overlay(cx, |o| o.quick_actions.pinned = !o.quick_actions.pinned);
        })
        .into_any_element();
        let hide = micro_icon_btn("ov-qa-hide", IconName::StageEyeOff, false, cx)
            .on_click(|_, _, cx| {
                cx.stop_propagation();
                change_overlay(cx, |o| o.quick_actions.enabled = false);
            })
            .into_any_element();
        let micro_bar = self.render_micro_bar("Quick Actions", vec![pin, hide], cx);

        self.render_widget_shell(
            "ov-edit-qa-zone",
            DragZone::QuickActions,
            origin,
            widget_size,
            viewport,
            body,
            micro_bar,
            cx,
        )
    }

    fn render_voice_zone(
        &self,
        settings: &OverlaySettings,
        viewport: Size<Pixels>,
        in_voice_or_call: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let model = Model::global(cx).clone();
        let my_uid = model.auth.read(cx).uid;
        let server_id = model.live.voice.session.read(cx).server;
        let participants = model.live.voice.participants.read(cx).list().to_vec();
        let muted_speaking = model.live.voice.session.read(cx).muted_speaking;
        let now = OverlayRuntimeState::now(cx);

        let (selected, overflow) = if in_voice_or_call {
            let rt = self.runtime.read(cx);
            select_voice_participants(
                &participants,
                my_uid,
                muted_speaking,
                settings.voice.show_self_muted_cue,
                settings.voice.display_mode,
                settings.voice.max_users as usize,
                &rt.speaking,
                now,
                |uid, fallback| model.display_name(server_id, uid, fallback, cx),
                |_| false,
                |uid| model.live.voice.session.read(cx).is_studio_peer(uid),
            )
        } else {
            (Vec::new(), 0)
        };

        let is_empty = !in_voice_or_call || selected.is_empty();
        let scale = settings.style.scale;
        let avatar_px = OVERLAY_AVATAR_PX * scale;
        let is_avatars_only = settings.voice.layout == OverlayLayout::AvatarsOnly;
        let selected_remote = selected
            .iter()
            .find(|p| p.uid != my_uid && p.uid > 0 && self.selected_volume_uid == Some(p.uid))
            .cloned();

        let widget_size = if is_empty {
            size(px(EMPTY_VOICE_SIZE.0), px(EMPTY_VOICE_SIZE.1))
        } else if is_avatars_only {
            let chip_px = avatar_px + 3.0 * scale + 8.0;
            let row_gap = 6.0 * scale;
            let count = selected.len() as f32;
            let row_w = 14.0 * scale + count * chip_px + (count - 1.0).max(0.0) * row_gap;
            let expanded = selected_remote.is_some();
            let width = if expanded {
                row_w.max(248.0 * scale)
            } else {
                row_w.max(chip_px + 14.0 * scale)
            };
            let drawer_h = if expanded {
                INLINE_VOLUME_HEIGHT + 22.0
            } else {
                0.0
            };
            let height = 14.0 * scale + chip_px + drawer_h + 6.0;
            size(px(width.ceil()), px(height.ceil()))
        } else {
            let base = estimate_voice_hud_size(
                settings,
                selected.len(),
                overflow,
                muted_speaking && settings.voice.show_self_muted_cue,
            );
            let expanded_extra = if selected_remote.is_some() {
                INLINE_VOLUME_HEIGHT + 6.0
            } else {
                0.0
            };
            size(
                base.width.max(px(264.0)),
                base.height + px(expanded_extra + 6.0),
            )
        };

        let origin = match &self.drag {
            Some(d) if d.target == DragZone::Voice => d.origin,
            _ => compute_window_bounds(
                Bounds::new(Point::default(), viewport),
                widget_size,
                &settings.voice.placement,
            )
            .origin,
        };

        let body: AnyElement = if is_empty {
            let theme = cx.theme();
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.t_sidebar.opacity(0.62))
                .child(
                    Icon::new(IconName::StageSpeaker)
                        .size(px(19.0))
                        .color(theme.color_text_muted),
                )
                .into_any_element()
        } else if is_avatars_only {
            let app_settings = model.settings.read(cx).get().clone();
            let theme = cx.theme();
            let avatar_chips: Vec<AnyElement> = selected
                .iter()
                .map(|p| {
                    let uid = p.uid;
                    let can_adjust = uid != my_uid && uid > 0;
                    let is_open = can_adjust && self.selected_volume_uid == Some(uid);
                    let muted = p.state.muted || p.state.server_muted;
                    let deafened = p.state.deafened || p.state.server_deafened;
                    div()
                        .id(("ov-edit-avatar", uid as u64))
                        .relative()
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .rounded(theme.avatar_radius(px(avatar_px)) + px(4.0))
                        .p(px(1.5 * scale))
                        .bg(if is_open {
                            theme.t_high
                        } else {
                            theme.t_raised.opacity(0.85)
                        })
                        .border_2()
                        .border_color(if is_open {
                            theme.color_text_primary
                        } else if p.speaking {
                            theme.color_success
                        } else {
                            theme.t_border
                        })
                        .when(can_adjust, |el| {
                            el.cursor_pointer()
                                .hover(|s| s.border_color(theme.color_text_muted))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.selected_volume_uid =
                                        if this.selected_volume_uid == Some(uid) {
                                            None
                                        } else {
                                            Some(uid)
                                        };
                                    cx.notify();
                                }))
                        })
                        .child(UserAvatar::new(uid, p.name.clone(), avatar_px))
                        .when(deafened || muted, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .right(px(-2.0))
                                    .bottom(px(-2.0))
                                    .rounded_full()
                                    .bg(theme.t_sidebar)
                                    .border_1()
                                    .border_color(theme.t_border)
                                    .p(px(2.0))
                                    .child(
                                        Icon::new(if deafened {
                                            IconName::StageHeadphonesOff
                                        } else {
                                            IconName::StageMicOff
                                        })
                                        .size(px(9.5 * scale))
                                        .stroke_width(2.4)
                                        .color(theme.color_error),
                                    ),
                            )
                        })
                        .into_any_element()
                })
                .collect();

            let drawer = selected_remote.map(|p| {
                let uid = p.uid;
                let is_muted_locally = locally_muted(&app_settings, uid);
                let db = user_db(&app_settings, uid).unwrap_or(DEFAULT_DB);
                let pct = if is_muted_locally {
                    0.0
                } else {
                    db_to_loudness_percent(db) as f32
                };
                div()
                    .flex()
                    .w_full()
                    .flex_col()
                    .gap(px(4.0))
                    .px_2p5()
                    .py_1p5()
                    .rounded(theme.radius_md)
                    .bg(theme.color_bg_dark)
                    .border_1()
                    .border_color(theme.t_border)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                Label::new(p.name)
                                    .size(11.5)
                                    .weight(600.)
                                    .color(theme.color_text_bright)
                                    .truncate(),
                            )
                            .child(
                                Label::new(if is_muted_locally {
                                    "Muted".to_string()
                                } else {
                                    format!("{}%", pct.round() as i32)
                                })
                                .font(FontRole::Meta)
                                .size(10.5)
                                .color(if is_muted_locally {
                                    theme.color_error
                                } else if pct > 100.0 {
                                    theme.color_warning
                                } else {
                                    theme.color_text_primary
                                }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id(("ov-av-vol-mute", uid as u64))
                                    .flex()
                                    .size_6()
                                    .flex_none()
                                    .items_center()
                                    .justify_center()
                                    .rounded(theme.radius_sm)
                                    .cursor_pointer()
                                    .bg(if is_muted_locally {
                                        theme.color_error.opacity(0.18)
                                    } else {
                                        theme.color_surface_hover
                                    })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        actions::voice::toggle_local_mute(uid, cx);
                                    })
                                    .child(
                                        Icon::new(if is_muted_locally {
                                            IconName::StageSpeakerMuted
                                        } else {
                                            IconName::StageSpeaker
                                        })
                                        .size(px(13.0))
                                        .color(if is_muted_locally {
                                            theme.color_error
                                        } else {
                                            theme.color_text_secondary
                                        }),
                                    ),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Slider::new(
                                        ("ov-av-vol-slider", uid as u64),
                                        pct,
                                        MIN_PERCENT as f32,
                                        MAX_PERCENT as f32,
                                    )
                                    .step(5.0)
                                    .fill()
                                    .on_change(move |value, _, cx| {
                                        let db = slider_percent_to_db(*value);
                                        actions::voice::set_user_volume(uid, db, cx);
                                    }),
                                ),
                            ),
                    )
            });

            div()
                .size_full()
                .flex()
                .flex_col()
                .bg(theme.t_sidebar.opacity(0.92))
                .p(px(7.0 * scale))
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0 * scale))
                        .children(avatar_chips),
                )
                .children(drawer)
                .into_any_element()
        } else {
            let app_settings = model.settings.read(cx).get().clone();
            let theme = cx.theme();
            let mut elements = Vec::with_capacity(selected.len() * 2);
            for p in selected {
                let uid = p.uid;
                let can_adjust = uid != my_uid && uid > 0;
                let is_open = can_adjust && self.selected_volume_uid == Some(uid);
                let is_muted_locally = locally_muted(&app_settings, uid);
                let db = user_db(&app_settings, uid).unwrap_or(DEFAULT_DB);
                let pct = if is_muted_locally {
                    0.0
                } else {
                    db_to_loudness_percent(db) as f32
                };

                elements.push(
                    div()
                        .id(("ov-edit-user", uid as u64))
                        .relative()
                        .flex()
                        .w_full()
                        .items_center()
                        .gap(px(9.0 * scale))
                        .rounded(theme.radius_md)
                        .bg(if p.speaking {
                            theme.color_success.opacity(0.075)
                        } else if is_open {
                            theme.t_high.opacity(0.6)
                        } else {
                            gpui::transparent_black()
                        })
                        .px(px(8.0 * scale))
                        .py(px(4.5 * scale))
                        .when(p.speaking, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top(px(5.0 * scale))
                                    .bottom(px(5.0 * scale))
                                    .w(px(2.0))
                                    .rounded_full()
                                    .bg(theme.color_success),
                            )
                        })
                        .when(can_adjust, |el| {
                            el.cursor_pointer()
                                .hover(|s| s.bg(theme.color_surface_hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.selected_volume_uid =
                                        if this.selected_volume_uid == Some(uid) {
                                            None
                                        } else {
                                            Some(uid)
                                        };
                                    cx.notify();
                                }))
                        })
                        .child(
                            div()
                                .flex_none()
                                .rounded(theme.avatar_radius(px(avatar_px)) + px(2.0))
                                .p(px(1.5 * scale))
                                .border_2()
                                .border_color(if p.speaking {
                                    theme.color_success
                                } else {
                                    gpui::transparent_black()
                                })
                                .child(UserAvatar::new(uid, p.name.clone(), avatar_px)),
                        )
                        .child(
                            div().min_w_0().flex_1().overflow_hidden().child(
                                Label::new(p.name)
                                    .size(12.5 * scale)
                                    .weight(if p.speaking { 600. } else { 500. })
                                    .color(if p.speaking {
                                        theme.color_text_bright
                                    } else {
                                        theme.color_text_primary
                                    })
                                    .truncate(),
                            ),
                        )
                        .when(can_adjust, |el| {
                            el.child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .gap(px(5.0))
                                    .rounded(theme.radius_sm)
                                    .bg(if is_open {
                                        theme.t_high
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .px(px(5.0))
                                    .py(px(2.0))
                                    .child(
                                        Icon::new(if is_muted_locally {
                                            IconName::StageSpeakerMuted
                                        } else {
                                            IconName::StageSpeaker
                                        })
                                        .size(px(12.0))
                                        .color(if is_muted_locally {
                                            theme.color_error
                                        } else if is_open {
                                            theme.color_text_bright
                                        } else {
                                            theme.color_text_muted
                                        }),
                                    )
                                    .child(
                                        Label::new(if is_muted_locally {
                                            "Muted".to_string()
                                        } else {
                                            format!("{}%", pct.round() as i32)
                                        })
                                        .font(FontRole::Meta)
                                        .size(10.0)
                                        .color(if is_muted_locally {
                                            theme.color_error
                                        } else if is_open {
                                            theme.color_text_bright
                                        } else {
                                            theme.color_text_muted
                                        }),
                                    ),
                            )
                        })
                        .into_any_element(),
                );

                if is_open {
                    elements.push(
                        div()
                            .flex()
                            .h(px(INLINE_VOLUME_HEIGHT - 4.0))
                            .w_full()
                            .items_center()
                            .gap_2()
                            .px_2p5()
                            .rounded(theme.radius_md)
                            .bg(theme.color_bg_dark)
                            .border_1()
                            .border_color(theme.t_border)
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                div()
                                    .id(("ov-vol-mute", uid as u64))
                                    .flex()
                                    .size_6()
                                    .flex_none()
                                    .items_center()
                                    .justify_center()
                                    .rounded(theme.radius_sm)
                                    .cursor_pointer()
                                    .bg(if is_muted_locally {
                                        theme.color_error.opacity(0.18)
                                    } else {
                                        theme.color_surface_hover
                                    })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        actions::voice::toggle_local_mute(uid, cx);
                                    })
                                    .child(
                                        Icon::new(if is_muted_locally {
                                            IconName::StageSpeakerMuted
                                        } else {
                                            IconName::StageSpeaker
                                        })
                                        .size(px(13.0))
                                        .color(if is_muted_locally {
                                            theme.color_error
                                        } else {
                                            theme.color_text_secondary
                                        }),
                                    ),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Slider::new(
                                        ("ov-vol-slider", uid as u64),
                                        pct,
                                        MIN_PERCENT as f32,
                                        MAX_PERCENT as f32,
                                    )
                                    .step(5.0)
                                    .fill()
                                    .on_change(move |value, _, cx| {
                                        let db = slider_percent_to_db(*value);
                                        actions::voice::set_user_volume(uid, db, cx);
                                    }),
                                ),
                            )
                            .child(
                                Label::new(format!("{}%", pct.round() as i32))
                                    .font(FontRole::Meta)
                                    .size(10.5)
                                    .color(if pct > 100.0 {
                                        theme.color_warning
                                    } else {
                                        theme.color_text_primary
                                    }),
                            )
                            .into_any_element(),
                    );
                }
            }
            div()
                .size_full()
                .flex()
                .flex_col()
                .bg(theme.t_sidebar.opacity(0.92))
                .p(px(7.0 * scale))
                .gap(px(3.0 * scale))
                .children(elements)
                .into_any_element()
        };

        let gear = micro_icon_btn(
            "ov-voice-gear",
            IconName::SettingsGear,
            self.settings_open && self.settings_tab == SettingsTab::Voice,
            cx,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.open_settings_tab(SettingsTab::Voice, cx);
        }))
        .into_any_element();
        let hide = micro_icon_btn("ov-voice-hide", IconName::StageEyeOff, false, cx)
            .on_click(|_, _, cx| {
                cx.stop_propagation();
                change_overlay(cx, |o| o.voice.enabled = false);
            })
            .into_any_element();
        let micro_bar = self.render_micro_bar("Voice", vec![gear, hide], cx);

        self.render_widget_shell(
            "ov-edit-voice-zone",
            DragZone::Voice,
            origin,
            widget_size,
            viewport,
            body,
            micro_bar,
            cx,
        )
    }

    fn render_toolbar(
        &self,
        settings: &OverlaySettings,
        viewport: Size<Pixels>,
        dock_t: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let widget_size = size(px(TOOLBAR_WIDTH), px(TOOLBAR_HEIGHT));
        let origin = match &self.drag {
            Some(d) if d.target == DragZone::Toolbar => d.origin,
            _ => compute_window_bounds(
                Bounds::new(Point::default(), viewport),
                widget_size,
                &settings.toolbar_placement,
            )
            .origin,
        };
        let dragging_this = self
            .drag
            .as_ref()
            .is_some_and(|d| d.target == DragZone::Toolbar);
        let lock_hint = bound_lock_combo(cx).unwrap_or_else(|| "Esc".to_string());
        let theme = cx.theme();
        let dot_color = if dragging_this {
            theme.color_text_primary
        } else {
            theme.color_text_muted
        };
        let grip_row = || {
            div()
                .flex()
                .gap(px(2.0))
                .child(div().size(px(2.5)).rounded_full().bg(dot_color))
                .child(div().size(px(2.5)).rounded_full().bg(dot_color))
        };
        let grip = div()
            .flex()
            .flex_none()
            .flex_col()
            .gap(px(2.0))
            .pl(px(4.0))
            .pr(px(2.0))
            .child(grip_row())
            .child(grip_row())
            .child(grip_row());

        let bar_btn = |id: &'static str, label: &'static str, icon: AnyElement, active: bool| {
            div()
                .id(id)
                .flex()
                .h(px(28.0))
                .flex_none()
                .items_center()
                .gap(px(6.0))
                .px(px(8.0))
                .rounded(theme.radius_md)
                .bg(if active {
                    theme.color_surface_active
                } else {
                    gpui::transparent_black()
                })
                .hover(|s| s.bg(theme.color_surface_hover))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(icon)
                .child(
                    Label::new(label)
                        .size(12.0)
                        .weight(500.)
                        .color(if active {
                            theme.color_text_bright
                        } else {
                            theme.color_text_primary
                        }),
                )
        };

        div()
            .absolute()
            .left(origin.x)
            .top(origin.y)
            .flex()
            .flex_col()
            .items_end()
            .gap(px(4.0))
            .opacity(dock_t)
            .child(
                div()
                    .id("ov-toolbar")
                    .flex()
                    .h(px(TOOLBAR_HEIGHT))
                    .items_center()
                    .gap(px(2.0))
                    .px(px(6.0))
                    .rounded(theme.radius_lg)
                    .bg(theme.t_raised.opacity(0.95))
                    .border_1()
                    .border_color(self.widget_frame_border(DragZone::Toolbar, cx))
                    .shadow(theme.shadow_modal.clone())
                    .map(|el| {
                        if dragging_this {
                            el.cursor_grabbing()
                        } else {
                            el.cursor_grab()
                        }
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.begin_drag(
                                DragZone::Toolbar,
                                ev.position,
                                origin,
                                widget_size,
                                viewport,
                                cx,
                            );
                        }),
                    )
                    .child(grip)
                    .child(
                        bar_btn(
                            "ov-tb-widgets",
                            "Widgets",
                            widgets_grid_icon(if self.settings_open {
                                theme.color_text_bright
                            } else {
                                theme.color_text_primary
                            }),
                            self.settings_open,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.open_settings_tab(SettingsTab::Widgets, cx);
                        })),
                    )
                    .child(
                        bar_btn(
                            "ov-tb-hide",
                            "Hide All",
                            Icon::new(IconName::StageEyeOff)
                                .size(px(14.0))
                                .color(theme.color_text_primary)
                                .into_any_element(),
                            false,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.runtime.update(cx, |rt, cx| rt.toggle_visible(cx));
                        })),
                    )
                    .child(
                        bar_btn(
                            "ov-tb-reset",
                            "Reset Default Layout",
                            Icon::new(IconName::PictureReset)
                                .size(px(14.0))
                                .color(theme.color_text_primary)
                                .into_any_element(),
                            false,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.settings_origin = None;
                            reset_default_layout(cx);
                            cx.notify();
                        })),
                    )
                    .child(div().mx(px(2.0)).h(px(18.0)).w(px(1.0)).bg(theme.t_divider))
                    .child(
                        div()
                            .id("ov-tb-close")
                            .flex()
                            .size(px(28.0))
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius_md)
                            .hover(|s| s.bg(theme.color_surface_hover))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.relock(cx);
                            }))
                            .child(
                                Icon::new(IconName::WindowClose)
                                    .size(px(13.0))
                                    .color(theme.color_text_primary),
                            ),
                    ),
            )
            .child(
                div()
                    .rounded(theme.radius_sm)
                    .bg(theme.t_raised.opacity(0.92))
                    .border_1()
                    .border_color(theme.t_border)
                    .px(px(5.0))
                    .py(px(1.5))
                    .child(
                        Label::new(lock_hint)
                            .font(FontRole::Meta)
                            .size(9.5)
                            .color(theme.color_text_secondary),
                    ),
            )
            .into_any_element()
    }

    fn render_settings_panel(
        &self,
        settings: &OverlaySettings,
        viewport: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let panel_size = size(px(PANEL_WIDTH), px(PANEL_HEIGHT));
        let default_origin = {
            let tb_origin = compute_window_bounds(
                Bounds::new(Point::default(), viewport),
                size(px(TOOLBAR_WIDTH), px(TOOLBAR_HEIGHT)),
                &settings.toolbar_placement,
            )
            .origin;
            let raw = point(
                tb_origin.x + px(TOOLBAR_WIDTH - PANEL_WIDTH),
                tb_origin.y + px(TOOLBAR_HEIGHT + 28.0),
            );
            clamp_drag_position(viewport, panel_size, raw, OVERLAY_EDGE_INSET_PX).origin
        };
        let current_origin = match &self.drag {
            Some(d) if d.target == DragZone::SettingsPanel => d.origin,
            _ => match self.settings_origin {
                Some(saved) => {
                    clamp_drag_position(viewport, panel_size, saved, OVERLAY_EDGE_INSET_PX).origin
                }
                None => default_origin,
            },
        };
        let dragging_this = self
            .drag
            .as_ref()
            .is_some_and(|d| d.target == DragZone::SettingsPanel);

        let theme = cx.theme();
        let main_window = self.main_window;
        let runtime = self.runtime.clone();
        let voice_disabled = !settings.voice.enabled;
        let notif_disabled = !settings.notifications.enabled;

        let tab_btn = |id: &'static str, label: &'static str, tab: SettingsTab| {
            let active = self.settings_tab == tab;
            div()
                .id(id)
                .flex()
                .flex_1()
                .h(px(28.0))
                .items_center()
                .justify_center()
                .rounded(theme.radius_sm)
                .bg(if active {
                    theme.t_raised
                } else {
                    gpui::transparent_black()
                })
                .border_1()
                .border_color(if active {
                    theme.t_border
                } else {
                    gpui::transparent_black()
                })
                .hover(|s| s.bg(theme.color_surface_hover))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.settings_tab = tab;
                    cx.notify();
                }))
                .child(
                    Label::new(label)
                        .size(11.5)
                        .weight(if active { 600. } else { 500. })
                        .color(if active {
                            theme.color_text_bright
                        } else {
                            theme.color_text_secondary
                        }),
                )
        };

        let body_content: AnyElement = match self.settings_tab {
            SettingsTab::Widgets => div()
                .flex()
                .w_full()
                .flex_col()
                .gap(px(8.0))
                .child(panel_toggle_row(
                    "ov-qs-w-notif",
                    "Notifications",
                    settings.notifications.enabled,
                    false,
                    |on, _, cx| change_overlay(cx, |o| o.notifications.enabled = *on),
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-w-qa",
                    "Quick Actions",
                    settings.quick_actions.enabled,
                    false,
                    |on, _, cx| change_overlay(cx, |o| o.quick_actions.enabled = *on),
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-w-qa-pin",
                    "Pin Quick Actions while locked",
                    settings.quick_actions.pinned,
                    !settings.quick_actions.enabled,
                    |on, _, cx| change_overlay(cx, |o| o.quick_actions.pinned = *on),
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-w-voice",
                    "Voice",
                    settings.voice.enabled,
                    false,
                    |on, _, cx| change_overlay(cx, |o| o.voice.enabled = *on),
                    cx,
                ))
                .child(div().my_1().h(px(1.0)).w_full().bg(theme.t_divider))
                .child(
                    div()
                        .id("ov-qs-reset")
                        .flex()
                        .h_8()
                        .w_full()
                        .items_center()
                        .justify_center()
                        .rounded(theme.radius_md)
                        .bg(theme.t_high)
                        .border_1()
                        .border_color(theme.t_border)
                        .hover(|s| s.bg(theme.color_surface_hover))
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.settings_origin = None;
                            reset_default_layout(cx);
                            cx.notify();
                        }))
                        .child(
                            Label::new("Reset Default Layout")
                                .size(12.0)
                                .weight(500.)
                                .color(theme.color_text_primary),
                        ),
                )
                .child(
                    div()
                        .id("ov-qs-full-settings")
                        .flex()
                        .h_8()
                        .w_full()
                        .items_center()
                        .justify_center()
                        .rounded(theme.radius_md)
                        .bg(theme.color_surface_hover)
                        .hover(|s| s.bg(theme.color_surface_active))
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            runtime.update(cx, |rt, cx| rt.set_unlocked(false, cx));
                            let model = Model::global(cx).clone();
                            model.nav.update(cx, |n, cx| n.set_settings_tab("overlay", cx));
                            model
                                .overlays
                                .update(cx, |o, cx| o.open_modal(modal::SETTINGS, cx));
                            let _ = main_window.update(cx, |_, window, _| {
                                window.activate_window();
                            });
                        })
                        .child(
                            Label::new("Open Full Settings")
                                .size(12.0)
                                .weight(500.)
                                .color(theme.color_text_primary),
                        ),
                )
                .into_any_element(),
            SettingsTab::Voice => div()
                .flex()
                .w_full()
                .flex_col()
                .gap(px(9.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            Label::new("Layout")
                                .size(12.0)
                                .weight(500.)
                                .color(theme.color_text_primary),
                        )
                        .child(
                            SegmentedControl::new(
                                "ov-qs-voice-layout",
                                vec![
                                    Segment::new(OverlayLayout::Vertical, "Vertical"),
                                    Segment::new(OverlayLayout::AvatarsOnly, "Avatars"),
                                ],
                                settings.voice.layout,
                            )
                            .disabled(voice_disabled)
                            .on_change(|v: &OverlayLayout, _, cx| {
                                let next = *v;
                                change_overlay(cx, |o| o.voice.layout = next);
                            }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            Label::new("Voice style")
                                .size(12.0)
                                .weight(500.)
                                .color(theme.color_text_primary),
                        )
                        .child(
                            SegmentedControl::new(
                                "ov-qs-voice-style",
                                vec![
                                    Segment::new(VoiceOverlayStyle::Card, "Card"),
                                    Segment::new(VoiceOverlayStyle::Pills, "Pills"),
                                    Segment::new(VoiceOverlayStyle::Transparent, "Transparent"),
                                ],
                                settings.voice.style,
                            )
                            .disabled(voice_disabled)
                            .on_change(|v: &VoiceOverlayStyle, _, cx| {
                                let next = *v;
                                change_overlay(cx, |o| o.voice.style = next);
                            }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            Label::new("Participants")
                                .size(12.0)
                                .weight(500.)
                                .color(theme.color_text_primary),
                        )
                        .child(
                            SegmentedControl::new(
                                "ov-qs-voice-display",
                                vec![
                                    Segment::new(
                                        VoiceOverlayDisplayMode::OnlySpeaking,
                                        "Speaking",
                                    ),
                                    Segment::new(VoiceOverlayDisplayMode::SpeakingFirst, "First"),
                                    Segment::new(VoiceOverlayDisplayMode::All, "All"),
                                ],
                                settings.voice.display_mode,
                            )
                            .disabled(voice_disabled)
                            .on_change(|v: &VoiceOverlayDisplayMode, _, cx| {
                                let next = *v;
                                change_overlay(cx, |o| o.voice.display_mode = next);
                            }),
                        ),
                )
                .child(panel_toggle_row(
                    "ov-qs-voice-header",
                    "Channel header & ping",
                    settings.voice.show_channel_header,
                    voice_disabled,
                    |on, _, cx| change_overlay(cx, |o| o.voice.show_channel_header = *on),
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-voice-avatars",
                    "Show avatars",
                    settings.voice.show_avatars,
                    voice_disabled || !settings.voice.show_names,
                    |on, _, cx| {
                        change_overlay(cx, |o| {
                            if !*on && !o.voice.show_names {
                                return;
                            }
                            o.voice.show_avatars = *on;
                        });
                    },
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-voice-names",
                    "Show names",
                    settings.voice.show_names,
                    voice_disabled || !settings.voice.show_avatars,
                    |on, _, cx| {
                        change_overlay(cx, |o| {
                            if !*on && !o.voice.show_avatars {
                                return;
                            }
                            o.voice.show_names = *on;
                        });
                    },
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-muted-cue",
                    "\"You're muted\" cue",
                    settings.voice.show_self_muted_cue,
                    voice_disabled,
                    |on, _, cx| change_overlay(cx, |o| o.voice.show_self_muted_cue = *on),
                    cx,
                ))
                .into_any_element(),
            SettingsTab::Alerts => div()
                .flex()
                .w_full()
                .flex_col()
                .gap(px(8.0))
                .child(panel_toggle_row(
                    "ov-qs-notif-enabled",
                    "Show notifications",
                    settings.notifications.enabled,
                    false,
                    |on, _, cx| change_overlay(cx, |o| o.notifications.enabled = *on),
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-notif-dm",
                    "Direct messages",
                    settings.notifications.show_dm_messages,
                    notif_disabled,
                    |on, _, cx| change_overlay(cx, |o| o.notifications.show_dm_messages = *on),
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-notif-mentions",
                    "Mentions",
                    settings.notifications.show_mentions,
                    notif_disabled,
                    |on, _, cx| change_overlay(cx, |o| o.notifications.show_mentions = *on),
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-notif-calls",
                    "Incoming calls",
                    settings.notifications.show_incoming_calls,
                    notif_disabled,
                    |on, _, cx| change_overlay(cx, |o| o.notifications.show_incoming_calls = *on),
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-notif-privacy",
                    "Hide message previews",
                    settings.notifications.hide_message_content,
                    notif_disabled,
                    |on, _, cx| change_overlay(cx, |o| o.notifications.hide_message_content = *on),
                    cx,
                ))
                .into_any_element(),
            SettingsTab::Style => div()
                .flex()
                .w_full()
                .flex_col()
                .gap(px(8.0))
                .child(panel_slider_row(
                    "ov-qs-opacity",
                    "Opacity",
                    format!("{}%", (settings.style.opacity * 100.0).round() as u32),
                    (settings.style.opacity * 100.0).round(),
                    15.0,
                    100.0,
                    2.0,
                    |v, _, cx| {
                        let next = (*v / 100.0).clamp(0.15, 1.0);
                        change_overlay(cx, |o| o.style.opacity = next);
                    },
                    cx,
                ))
                .child(panel_slider_row(
                    "ov-qs-scale",
                    "Scale",
                    format!("{}%", (settings.style.scale * 100.0).round() as u32),
                    (settings.style.scale * 100.0).round(),
                    75.0,
                    150.0,
                    5.0,
                    |v, _, cx| {
                        let next = (*v / 100.0).clamp(0.75, 1.5);
                        change_overlay(cx, |o| o.style.scale = next);
                    },
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-compact",
                    "Compact density",
                    settings.style.compact,
                    false,
                    |on, _, cx| change_overlay(cx, |o| o.style.compact = *on),
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-hide-focused",
                    "Hide when Decibell is focused",
                    settings.hide_when_focused,
                    false,
                    |on, _, cx| change_overlay(cx, |o| o.hide_when_focused = *on),
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-exclude-capture",
                    "Hide from screen capture",
                    settings.exclude_from_capture,
                    false,
                    |on, _, cx| change_overlay(cx, |o| o.exclude_from_capture = *on),
                    cx,
                ))
                .into_any_element(),
        };

        div()
            .id("ov-settings-panel")
            .absolute()
            .left(current_origin.x)
            .top(current_origin.y)
            .w(panel_size.width)
            .h(panel_size.height)
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(theme.radius_lg)
            .bg(theme.t_raised.opacity(0.97))
            .border_1()
            .border_color(self.widget_frame_border(DragZone::SettingsPanel, cx))
            .shadow(theme.shadow_modal.clone())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id("ov-settings-drag-header")
                    .flex()
                    .h(px(38.0))
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px(px(12.0))
                    .bg(theme.t_high)
                    .border_b_1()
                    .border_color(theme.t_border)
                    .map(|el| {
                        if dragging_this {
                            el.cursor_grabbing()
                        } else {
                            el.cursor_grab()
                        }
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.begin_drag(
                                DragZone::SettingsPanel,
                                ev.position,
                                current_origin,
                                panel_size,
                                viewport,
                                cx,
                            );
                        }),
                    )
                    .child(
                        Label::new("Overlay Settings")
                            .size(12.5)
                            .weight(600.)
                            .color(theme.color_text_bright),
                    )
                    .child(
                        div()
                            .id("ov-qs-close")
                            .flex()
                            .size_6()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius_sm)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.color_surface_hover))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.settings_open = false;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(IconName::WindowClose)
                                    .size(px(12.0))
                                    .color(theme.color_text_muted),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(4.0))
                    .p(px(6.0))
                    .bg(theme.t_sidebar)
                    .border_b_1()
                    .border_color(theme.t_divider)
                    .child(tab_btn("ov-tab-widgets", "Widgets", SettingsTab::Widgets))
                    .child(tab_btn("ov-tab-voice", "Voice", SettingsTab::Voice))
                    .child(tab_btn("ov-tab-alerts", "Alerts", SettingsTab::Alerts))
                    .child(tab_btn("ov-tab-style", "Style", SettingsTab::Style)),
            )
            .child(
                ScrollArea::new("ov-settings-scroll")
                    .track_scroll(&self.settings_scroll)
                    .without_keys()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .flex()
                            .w_full()
                            .flex_col()
                            .px(px(14.0))
                            .py(px(12.0))
                            .child(body_content),
                    ),
            )
            .into_any_element()
    }
}

impl Render for EditCanvasView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focused_once {
            self.focused_once = true;
            window.focus(&self.focus_handle, cx);
        }

        let backdrop_t = motion::transition_from(window, cx, "ov-edit-bg", 0.0, 1.0, BACKDROP_FADE);
        let dock_t = motion::transition_from(window, cx, "ov-edit-dock-in", 0.0, 1.0, DOCK_POP);
        let viewport = window.viewport_size();
        let model = Model::global(cx).clone();
        let settings = model.settings.read(cx).get().overlay.clamped();
        let (in_voice_or_call, muted, deafened) = {
            let s = model.live.voice.session.read(cx);
            (s.media_session_active(), s.muted, s.deafened)
        };

        let notif_zone = settings
            .notifications
            .enabled
            .then(|| self.render_notifications_zone(&settings, viewport, cx));
        let qa_zone = settings.quick_actions.enabled.then(|| {
            self.render_quick_actions_zone(&settings, in_voice_or_call, muted, deafened, viewport, cx)
        });
        let voice_zone = settings
            .voice
            .enabled
            .then(|| self.render_voice_zone(&settings, viewport, in_voice_or_call, cx));
        let toolbar = self.render_toolbar(&settings, viewport, dock_t, cx);
        let settings_panel = self
            .settings_open
            .then(|| self.render_settings_panel(&settings, viewport, cx));

        let theme = cx.theme();

        // Always-visible rounded outer limits frame matching OVERLAY_EDGE_INSET_PX.
        let outer_limits_frame = div()
            .absolute()
            .top(px(OVERLAY_EDGE_INSET_PX))
            .right(px(OVERLAY_EDGE_INSET_PX))
            .bottom(px(OVERLAY_EDGE_INSET_PX))
            .left(px(OVERLAY_EDGE_INSET_PX))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.color_text_muted.opacity(0.32 * backdrop_t));

        // Window-level Capture-phase pointer tracker while dragging so releasing LMB anywhere
        // (even directly over a child element or outside the dragged frame) always ends the drag.
        let drag_tracker = self.drag.is_some().then(|| {
            let this = cx.entity().downgrade();
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    let this_move = this.clone();
                    window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                        if phase != DispatchPhase::Capture {
                            return;
                        }
                        let _ = this_move.update(cx, |view, cx| {
                            view.update_drag(e, window, cx);
                        });
                    });
                    let this_up = this.clone();
                    window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                        if phase != DispatchPhase::Capture || e.button != MouseButton::Left {
                            return;
                        }
                        let _ = this_up.update(cx, |view, cx| {
                            view.on_drag_end(e, cx);
                        });
                    });
                },
            )
            .absolute()
            .size_0()
        });

        div()
            .id("ov-edit-canvas")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .bg(theme.color_bg_darkest.opacity(0.42 * backdrop_t))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    this.dismiss_layer(cx);
                }
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                this.update_drag(ev, window, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, _, cx| {
                    this.on_drag_end(ev, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, _, cx| {
                    this.on_drag_end(ev, cx);
                }),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                if this.drag.is_none() {
                    this.dismiss_layer(cx);
                }
            }))
            .children(drag_tracker)
            .child(outer_limits_frame)
            .children(notif_zone)
            .children(qa_zone)
            .children(voice_zone)
            .child(toolbar)
            .children(settings_panel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use decibell_model::live::voice::gain::{MAX_DB, MIN_DB};

    #[test]
    fn drag_raw_origin_subtracts_grab_offset() {
        let origin = drag_raw_origin(point(px(240.0), px(180.0)), point(px(40.0), px(20.0)));
        assert_eq!(origin, point(px(200.0), px(160.0)));
    }

    #[test]
    fn slider_percent_clamps_to_db_bounds() {
        assert_eq!(slider_percent_to_db(-10.0), MIN_DB);
        assert!((slider_percent_to_db(100.0) - DEFAULT_DB).abs() < 1e-6);
        assert!((slider_percent_to_db(300.0) - MAX_DB).abs() < 1e-6);
    }

    #[test]
    fn micro_bar_flips_above_near_bottom_edge() {
        assert!(!micro_bar_above(px(200.0), px(64.0), px(1080.0)));
        assert!(micro_bar_above(px(995.0), px(64.0), px(1080.0)));
    }

    #[test]
    fn left_button_held_matches_only_left() {
        assert!(is_left_button_held(Some(MouseButton::Left)));
        assert!(!is_left_button_held(None));
        assert!(!is_left_button_held(Some(MouseButton::Right)));
        assert!(!is_left_button_held(Some(MouseButton::Middle)));
    }
}
