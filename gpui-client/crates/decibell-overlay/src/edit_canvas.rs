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
//!   participants showing speaking highlights, streaming/studio/mute badges) — grabbable from
//!   anywhere inside its frame — with external floating micro-bar (`Voice` + gear + eye-off).
//! - **Streams** (default bottom-right): movable, resizable, pinnable live stream widget with an
//!   in-widget stream picker and external floating micro-bar (`Streams` + switch + stop + pin + eye-off).
//! - **Settings & Widgets Panel** (opened from `Widgets` or any widget gear): movable tabbed
//!   popover (`Widgets` | `Voice` | `Alerts` | `Style`) with direct link to Full Settings.

use std::sync::Arc;

use decibell_common::UserAvatar;
use decibell_core::config::{
    OverlayPlacement, OverlaySettings, STREAM_OVERLAY_DEFAULT_HEIGHT,
    STREAM_OVERLAY_DEFAULT_WIDTH, STREAM_OVERLAY_MAX_HEIGHT, STREAM_OVERLAY_MAX_WIDTH,
    STREAM_OVERLAY_MIN_HEIGHT, STREAM_OVERLAY_MIN_WIDTH, VoiceOverlayDisplayMode,
    VoiceOverlayStyle,
};
use decibell_core::hotkeys::Action;
use decibell_model::ids::Uid;
use decibell_model::live::calls::CallStatus;
use decibell_model::live::hotkeys::{bindings as hotkey_bindings, combo_label};
use decibell_model::live::voice::go_live::{STREAM_PRESETS, StreamSettings};
use decibell_model::live::voice::streams::OwnStreamPhase;
use decibell_model::stores::overlays::modal;
use decibell_model::stores::permissions::perm;
use decibell_model::{Model, actions};
use decibell_ui::identity::{avatar_color, person_slot};
use decibell_ui::motion;
use decibell_ui::{
    ActiveTheme as _, FontRole, Icon, IconName, Label, ScrollArea, ScrollHandle, Segment,
    SegmentedControl, Slider, Switch, title_tooltip,
};
use decibell_video::{Fit, VideoView, Viewer};
use decibell_voice::sources::{self, ListedSource, SourceKind};
use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, Context, CursorStyle, DispatchPhase, Entity,
    FocusHandle, ImageSource, IntoElement, KeyDownEvent, MouseButton, MouseMoveEvent,
    MouseUpEvent, ObjectFit, Pixels, Point, Render, RenderImage, SharedString, Size, Subscription,
    Task, Window, canvas, div, img, point, prelude::*, px, size,
};

use crate::notifications_hud::{breathing_ring, estimate_notifications_hud_size};
use crate::placement::{
    ClampResult, OVERLAY_EDGE_INSET_PX, clamp_drag_position, compute_window_bounds,
};
use crate::state::{OverlayRuntimeState, OverlayToast, select_voice_participants};
use crate::stream_hud::{
    acquire_overlay_viewer, estimate_stream_hud_size, restore_own_stream_focus_gate,
    session_streams, start_overlay_watch, stop_overlay_watch,
};
use crate::voice_hud::{
    OVERLAY_AVATAR_PX, estimate_voice_hud_size, idle_avatar_veil_alpha, idle_participant_opacity,
};

const MICRO_BAR_HEIGHT: f32 = 24.0;
const MICRO_BAR_GAP: f32 = 5.0;
const TOOLBAR_WIDTH: f32 = 396.0;
const TOOLBAR_HEIGHT: f32 = 40.0;
const QUICK_ACTIONS_HEIGHT: f32 = 48.0;
const PANEL_WIDTH: f32 = 368.0;
const PANEL_HEIGHT: f32 = 456.0;
const GO_LIVE_GRID_WIDTH: f32 = 460.0;
const GO_LIVE_GRID_HEIGHT: f32 = 440.0;
const GO_LIVE_PORTAL_WIDTH: f32 = 380.0;
const GO_LIVE_PORTAL_HEIGHT: f32 = 260.0;
const EMPTY_NOTIF_SIZE: (f32, f32) = (316.0, 74.0);
const EMPTY_VOICE_SIZE: (f32, f32) = (218.0, 52.0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragZone {
    Voice,
    Notifications,
    QuickActions,
    Stream,
    Toolbar,
    SettingsPanel,
    GoLivePanel,
}

struct OverlayGoLiveSource {
    id: SharedString,
    name: SharedString,
    kind: SourceKind,
    still: Option<Arc<RenderImage>>,
    icon: Option<Arc<RenderImage>>,
}

/// Whether the user is currently in a voice channel (not a DM call) and holds `perm::STREAM`.
fn can_stream_in_voice_channel(model: &Model, cx: &App) -> bool {
    let Some((server, channel)) = model.live.voice.session.read(cx).connected() else {
        return false;
    };
    model.channel_permission(server, &channel, perm::STREAM, cx)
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

#[derive(Debug, Clone)]
struct ActiveResize {
    origin: Point<Pixels>,
    start_size: Size<Pixels>,
    start_pointer: Point<Pixels>,
    current_size: Size<Pixels>,
}

/// Clamps a bottom-right resize drag for the Stream widget to configured min/max limits and
/// the monitor's outer inset frame.
fn clamp_stream_resize(
    origin: Point<Pixels>,
    start_size: Size<Pixels>,
    start_pointer: Point<Pixels>,
    pointer: Point<Pixels>,
    viewport: Size<Pixels>,
) -> Size<Pixels> {
    let dx = f32::from(pointer.x) - f32::from(start_pointer.x);
    let dy = f32::from(pointer.y) - f32::from(start_pointer.y);
    let max_w = (f32::from(viewport.width) - OVERLAY_EDGE_INSET_PX - f32::from(origin.x))
        .min(STREAM_OVERLAY_MAX_WIDTH)
        .max(STREAM_OVERLAY_MIN_WIDTH);
    let max_h = (f32::from(viewport.height) - OVERLAY_EDGE_INSET_PX - f32::from(origin.y))
        .min(STREAM_OVERLAY_MAX_HEIGHT)
        .max(STREAM_OVERLAY_MIN_HEIGHT);
    let w = (f32::from(start_size.width) + dx)
        .clamp(STREAM_OVERLAY_MIN_WIDTH, max_w)
        .round();
    let h = (f32::from(start_size.height) + dy)
        .clamp(STREAM_OVERLAY_MIN_HEIGHT, max_h)
        .round();
    size(px(w), px(h))
}

/// Whether the primary left mouse button is currently reported as held down.
fn is_left_button_held(pressed: Option<MouseButton>) -> bool {
    pressed == Some(MouseButton::Left)
}

/// Subtracts `offset` from `position` to compute a dragged widget's raw top-left origin.
fn drag_raw_origin(position: Point<Pixels>, grab_offset: Point<Pixels>) -> Point<Pixels> {
    point(position.x - grab_offset.x, position.y - grab_offset.y)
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
        o.stream.enabled = true;
        o.stream.width = STREAM_OVERLAY_DEFAULT_WIDTH;
        o.stream.height = STREAM_OVERLAY_DEFAULT_HEIGHT;
        o.stream.placement = OverlayPlacement::stream_default();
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

#[allow(clippy::too_many_arguments)]
fn panel_slider_row(
    id: &'static str,
    label: &'static str,
    value_text: String,
    value: f32,
    min: f32,
    max: f32,
    step: f32,
    disabled: bool,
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
                        .color(if disabled {
                            theme.color_text_muted
                        } else {
                            theme.color_text_primary
                        }),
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
                .disabled(disabled)
                .on_change(on_change),
        )
        .into_any_element()
}

fn micro_icon_btn(
    id: &'static str,
    icon: IconName,
    active: bool,
    tooltip: &'static str,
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
        .tooltip(title_tooltip(tooltip))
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
    was_visible: bool,
    drag: Option<ActiveDrag>,
    resize: Option<ActiveResize>,
    stream_picker_open: bool,
    stream_picker_scroll: ScrollHandle,
    stream_viewer: Option<(Uid, Viewer)>,
    settings_open: bool,
    settings_tab: SettingsTab,
    settings_origin: Option<Point<Pixels>>,
    settings_scroll: ScrollHandle,
    go_live_open: bool,
    go_live_origin: Option<Point<Pixels>>,
    go_live_scroll: ScrollHandle,
    go_live_source_tab: SourceKind,
    go_live_sources: Vec<OverlayGoLiveSource>,
    go_live_sources_loaded: bool,
    go_live_sources_error: Option<SharedString>,
    go_live_task: Option<Task<()>>,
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
            cx.observe(&runtime, |this: &mut Self, rt, cx| {
                if !rt.read(cx).unlocked {
                    this.clear_interaction_state(cx);
                } else if rt.read(cx).watched_stream_uid.is_none() {
                    this.release_stream_viewer(cx);
                }
                cx.notify();
            }),
            cx.observe(&model.settings, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.session, |this: &mut Self, _, cx| {
                this.sync_stream_viewer_if_stale(cx);
                if this.go_live_open {
                    let allowed = cx
                        .try_global::<Model>()
                        .is_some_and(|m| can_stream_in_voice_channel(m, cx));
                    if !allowed {
                        this.close_go_live_panel(cx);
                    }
                }
                cx.notify();
            }),
            cx.observe(&model.live.voice.own_stream, |this: &mut Self, own, cx| {
                if this.go_live_open && own.read(cx).is_live() {
                    this.close_go_live_panel(cx);
                }
                cx.notify();
            }),
            cx.observe(&model.live.voice.participants, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.speaking, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.streams, |this: &mut Self, _, cx| {
                this.sync_stream_viewer_if_stale(cx);
                cx.notify();
            }),
            cx.observe(&model.live.calls, |_, _, cx| cx.notify()),
        ];
        Self {
            runtime,
            main_window,
            focus_handle: cx.focus_handle(),
            was_visible: false,
            drag: None,
            resize: None,
            stream_picker_open: false,
            stream_picker_scroll: ScrollHandle::new(),
            stream_viewer: None,
            settings_open: false,
            settings_tab: SettingsTab::Widgets,
            settings_origin: None,
            settings_scroll: ScrollHandle::new(),
            go_live_open: false,
            go_live_origin: None,
            go_live_scroll: ScrollHandle::new(),
            go_live_source_tab: SourceKind::Screen,
            go_live_sources: Vec::new(),
            go_live_sources_loaded: false,
            go_live_sources_error: None,
            go_live_task: None,
            _subs,
        }
    }

    fn release_stream_viewer(&mut self, cx: &mut App) {
        if let Some((old_uid, _)) = self.stream_viewer.take() {
            restore_own_stream_focus_gate(old_uid, cx);
        }
    }

    fn drop_go_live_sources(&mut self, cx: &mut App) {
        for source in std::mem::take(&mut self.go_live_sources) {
            for image in [source.still, source.icon].into_iter().flatten() {
                cx.drop_image(image, None);
            }
        }
        self.go_live_sources_loaded = false;
        self.go_live_sources_error = None;
    }

    fn close_go_live_panel(&mut self, cx: &mut App) {
        self.go_live_open = false;
        self.go_live_task = None;
        self.drop_go_live_sources(cx);
    }

    fn refresh_go_live_sources(&mut self, cx: &mut Context<Self>) {
        if !sources::supported() {
            return;
        }
        let tab = self.go_live_source_tab;
        self.go_live_sources_error = None;
        self.go_live_task = Some(cx.spawn(async move |this, cx| {
            let listed = cx
                .background_spawn(async move { sources::list(tab, &|_| true) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.go_live_task = None;
                this.apply_go_live_sources(listed, cx);
            });
        }));
    }

    fn apply_go_live_sources(
        &mut self,
        listed: Result<Vec<ListedSource>, String>,
        cx: &mut Context<Self>,
    ) {
        if !self.go_live_open {
            return;
        }
        self.drop_go_live_sources(cx);
        match listed {
            Ok(list) => {
                self.go_live_sources_loaded = true;
                self.go_live_sources = list
                    .into_iter()
                    .map(|src| OverlayGoLiveSource {
                        id: src.id.into(),
                        name: src.name.into(),
                        kind: src.kind,
                        still: src.thumbnail.and_then(sources::bitmap_to_render_image),
                        icon: src.icon.and_then(sources::bitmap_to_render_image),
                    })
                    .collect();
            }
            Err(err) => {
                log::warn!("[overlay] go live source listing failed: {err}");
                self.go_live_sources_loaded = true;
                self.go_live_sources_error = Some(err.into());
            }
        }
        cx.notify();
    }

    fn toggle_go_live_panel(&mut self, cx: &mut Context<Self>) {
        if self.go_live_open {
            self.close_go_live_panel(cx);
            cx.notify();
            return;
        }
        let Some(model) = cx.try_global::<Model>().cloned() else {
            return;
        };
        if !can_stream_in_voice_channel(&model, cx) {
            return;
        }
        decibell_voice::codecs::ensure_caps(cx);
        model.live.voice.own_stream.update(cx, |o, cx| {
            if o.phase == OwnStreamPhase::Idle {
                o.set_error(None, cx);
                o.set_source(None, cx);
            }
        });
        self.go_live_open = true;
        self.go_live_sources_loaded = false;
        self.go_live_sources_error = None;
        self.refresh_go_live_sources(cx);
        cx.notify();
    }

    fn clear_interaction_state(&mut self, cx: &mut App) {
        self.drag = None;
        self.resize = None;
        self.settings_open = false;
        self.stream_picker_open = false;
        self.release_stream_viewer(cx);
        self.close_go_live_panel(cx);
    }

    fn sync_stream_viewer_if_stale(&mut self, cx: &mut App) {
        let Some((held_uid, _)) = self.stream_viewer.as_ref() else {
            return;
        };
        let held_uid = *held_uid;
        let watched = self.runtime.read(cx).watched_stream_uid;
        let still_live = cx
            .try_global::<Model>()
            .is_some_and(|m| session_streams(m, cx).iter().any(|s| s.owner_uid == held_uid));
        if watched != Some(held_uid) || !still_live {
            self.release_stream_viewer(cx);
        }
    }

    fn relock(&mut self, cx: &mut Context<Self>) {
        self.clear_interaction_state(cx);
        self.runtime.update(cx, |rt, cx| rt.set_unlocked(false, cx));
    }

    fn dismiss_layer(&mut self, cx: &mut Context<Self>) {
        if self.go_live_open {
            self.close_go_live_panel(cx);
            cx.notify();
        } else if self.settings_open {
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
        if drag.target == DragZone::GoLivePanel {
            self.go_live_origin = Some(drag.clamped.origin);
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
                    DragZone::Stream => cfg.overlay.stream.placement = placement.clone(),
                    DragZone::Toolbar => cfg.overlay.toolbar_placement = placement.clone(),
                    DragZone::SettingsPanel | DragZone::GoLivePanel => {}
                },
                cx,
            );
        });
        cx.notify();
    }

    fn commit_resize(&mut self, viewport: Size<Pixels>, cx: &mut Context<Self>) {
        let Some(resize) = self.resize.take() else {
            return;
        };
        let clamped = clamp_drag_position(
            viewport,
            resize.current_size,
            resize.origin,
            OVERLAY_EDGE_INSET_PX,
        );
        let new_w = f32::from(resize.current_size.width);
        let new_h = f32::from(resize.current_size.height);
        change_overlay(cx, |o| {
            o.stream.width = new_w;
            o.stream.height = new_h;
            o.stream.placement = clamped.placement;
        });
        cx.notify();
    }

    fn begin_resize(
        &mut self,
        origin: Point<Pixels>,
        start_size: Size<Pixels>,
        pointer: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.drag = None;
        self.resize = Some(ActiveResize {
            origin,
            start_size,
            start_pointer: pointer,
            current_size: start_size,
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
        self.resize = None;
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

    fn update_pointer(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if (self.drag.is_some() || self.resize.is_some())
            && !is_left_button_held(event.pressed_button)
        {
            if self.drag.is_some() {
                self.commit_drag(cx);
            }
            if self.resize.is_some() {
                self.commit_resize(window.viewport_size(), cx);
            }
            return;
        }
        if let Some(resize) = self.resize.as_mut() {
            resize.current_size = clamp_stream_resize(
                resize.origin,
                resize.start_size,
                resize.start_pointer,
                event.position,
                window.viewport_size(),
            );
            cx.notify();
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
        } else if drag.target == DragZone::GoLivePanel {
            self.go_live_origin = Some(drag.origin);
        }
        cx.notify();
    }

    fn on_pointer_end(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button == MouseButton::Left {
            if self.drag.is_some() {
                self.commit_drag(cx);
            }
            if self.resize.is_some() {
                self.commit_resize(window.viewport_size(), cx);
            }
        }
    }

    fn widget_frame_border(&self, zone: DragZone, cx: &App) -> gpui::Hsla {
        let theme = cx.theme();
        let active = self.drag.as_ref().is_some_and(|d| d.target == zone)
            || (zone == DragZone::Stream && self.resize.is_some());
        if active {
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
                                        .tooltip(title_tooltip("Decline call"))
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
                                        .tooltip(title_tooltip("Accept call"))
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
                                .tooltip(title_tooltip("Dismiss notification"))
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
            "Notification settings",
            cx,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.open_settings_tab(SettingsTab::Alerts, cx);
        }))
        .into_any_element();
        let hide = micro_icon_btn(
            "ov-notif-hide",
            IconName::StageEyeOff,
            false,
            "Hide Notifications widget",
            cx,
        )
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

    #[allow(clippy::too_many_arguments)]
    fn render_quick_actions_zone(
        &self,
        settings: &OverlaySettings,
        in_voice_or_call: bool,
        muted: bool,
        deafened: bool,
        can_stream: bool,
        is_streaming: bool,
        viewport: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let show_go_live = can_stream || is_streaming;
        let btn_count = 4 + usize::from(show_go_live) + usize::from(in_voice_or_call);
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

        let action_btn = |id: &'static str,
                          icon: IconName,
                          danger: bool,
                          active: bool,
                          tooltip: &'static str| {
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
                .tooltip(title_tooltip(tooltip))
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
                    if muted { "Unmute" } else { "Mute" },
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
                    if deafened { "Undeafen" } else { "Deafen" },
                )
                .on_click(|_, _, cx| {
                    cx.stop_propagation();
                    actions::voice::toggle_deafen(cx);
                }),
            )
            .when(show_go_live, |el| {
                el.child(
                    action_btn(
                        "ov-qa-go-live",
                        if is_streaming {
                            IconName::StageStopShare
                        } else {
                            IconName::StageScreen
                        },
                        false,
                        is_streaming,
                        if is_streaming {
                            "Stop streaming"
                        } else {
                            "Go Live"
                        },
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if is_streaming {
                            this.close_go_live_panel(cx);
                            actions::voice::stop_stream(cx);
                            cx.notify();
                        } else {
                            this.toggle_go_live_panel(cx);
                        }
                    })),
                )
            })
            .child(
                action_btn(
                    "ov-qa-open",
                    IconName::SettingsAppWindow,
                    false,
                    false,
                    "Open Decibell",
                )
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    runtime.update(cx, |rt, cx| rt.set_unlocked(false, cx));
                    let _ = main_window.update(cx, |_, window, _| {
                        window.activate_window();
                    });
                }),
            )
            .child(
                action_btn(
                    "ov-qa-settings",
                    IconName::SettingsGear,
                    false,
                    false,
                    "Overlay settings",
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.open_settings_tab(SettingsTab::Widgets, cx);
                })),
            )
            .when(in_voice_or_call, |el| {
                el.child(
                    action_btn(
                        "ov-qa-leave",
                        IconName::StageLeave,
                        true,
                        false,
                        "Disconnect",
                    )
                    .on_click(|_, _, cx| {
                        cx.stop_propagation();
                        actions::voice::leave_voice_or_call(cx);
                    }),
                )
            })
            .into_any_element();

        let pin = micro_icon_btn(
            "ov-qa-pin",
            IconName::ChatPin,
            settings.quick_actions.pinned,
            if settings.quick_actions.pinned {
                "Unpin from game"
            } else {
                "Pin over game"
            },
            cx,
        )
        .on_click(|_, _, cx| {
            cx.stop_propagation();
            change_overlay(cx, |o| o.quick_actions.pinned = !o.quick_actions.pinned);
        })
        .into_any_element();
        let hide = micro_icon_btn(
            "ov-qa-hide",
            IconName::StageEyeOff,
            false,
            "Hide Quick Actions widget",
            cx,
        )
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
        let streaming_owners: Option<Vec<i64>> =
            model.live.voice.session.read(cx).connected().map(|key| {
                model
                    .live
                    .voice
                    .streams
                    .read(cx)
                    .in_channel(&key)
                    .map(|info| info.owner_uid)
                    .collect()
            });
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
                |uid| {
                    streaming_owners
                        .as_ref()
                        .is_some_and(|list| list.contains(&uid))
                },
                |uid| model.live.voice.session.read(cx).is_studio_peer(uid),
            )
        } else {
            (Vec::new(), 0)
        };

        let is_empty = !in_voice_or_call || selected.is_empty();
        let scale = settings.style.scale;
        let avatar_px = OVERLAY_AVATAR_PX * scale;
        let voice_opacity = settings.voice.opacity.clamp(0.15, 1.0);

        let widget_size = if is_empty {
            size(px(EMPTY_VOICE_SIZE.0), px(EMPTY_VOICE_SIZE.1))
        } else {
            let base = estimate_voice_hud_size(
                settings,
                selected.len(),
                overflow,
                muted_speaking && settings.voice.show_self_muted_cue,
            );
            size(base.width.max(px(218.0)), base.height + px(2.0))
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
        } else {
            let theme = cx.theme();
            let icon_sz = (12.0 * scale).max(10.0);
            let mut elements = Vec::with_capacity(selected.len() + 1);
            for p in selected {
                let uid = p.uid;
                let muted = p.state.muted || p.state.server_muted;
                let deafened = p.state.deafened || p.state.server_deafened;
                let suppressed = p.state.suppressed;
                let active_t = if p.speaking { 1.0 } else { 0.0 };
                let row_opacity =
                    idle_participant_opacity(settings.voice.display_mode, active_t);
                let veil_alpha = idle_avatar_veil_alpha(settings.voice.display_mode, active_t);
                let avatar_radius = theme.avatar_radius(px(avatar_px));

                let badges = div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(4.0 * scale))
                    .when(p.studio && settings.voice.show_names, |this| {
                        this.child(
                            div()
                                .rounded(theme.radius_sm)
                                .bg(theme.t_high)
                                .border_1()
                                .border_color(theme.t_border)
                                .px(px(4.5 * scale))
                                .py(px(1.5 * scale))
                                .child(
                                    Label::new("STUDIO")
                                        .font(FontRole::Meta)
                                        .size((9.0 * scale).max(8.0))
                                        .weight(600.)
                                        .color(theme.color_text_primary),
                                ),
                        )
                    })
                    .when(p.streaming && settings.voice.show_names, |this| {
                        this.child(
                            div()
                                .rounded(theme.radius_sm)
                                .bg(theme.color_live)
                                .px(px(4.5 * scale))
                                .py(px(1.5 * scale))
                                .child(
                                    Label::new("LIVE")
                                        .font(FontRole::Meta)
                                        .size((9.0 * scale).max(8.0))
                                        .weight(700.)
                                        .color(theme.color_av_fg),
                                ),
                        )
                    })
                    .when(muted, |this| {
                        this.child(
                            Icon::new(IconName::StageMicOff)
                                .size(px(icon_sz))
                                .stroke_width(2.2)
                                .color(theme.color_error),
                        )
                    })
                    .when(deafened, |this| {
                        this.child(
                            Icon::new(IconName::StageHeadphonesOff)
                                .size(px(icon_sz))
                                .stroke_width(2.2)
                                .color(theme.color_error),
                        )
                    })
                    .when(suppressed, |this| {
                        this.child(
                            Icon::new(IconName::StageSpeakerMuted)
                                .size(px(icon_sz))
                                .stroke_width(2.2)
                                .color(theme.color_warning),
                        )
                    });

                elements.push(
                    div()
                        .relative()
                        .flex()
                        .w_full()
                        .items_center()
                        .gap(px(6.5 * scale))
                        .rounded(theme.radius_md)
                        .opacity(row_opacity)
                        .px(px(6.0 * scale))
                        .py(px(2.5 * scale))
                        .when(p.speaking, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top(px(4.0 * scale))
                                    .bottom(px(4.0 * scale))
                                    .w(px(2.0))
                                    .rounded_full()
                                    .bg(theme.color_success),
                            )
                        })
                        .when(settings.voice.show_avatars, |this| {
                            this.child(
                                div()
                                    .flex_none()
                                    .rounded(avatar_radius + px(2.0))
                                    .p(px(1.0 * scale))
                                    .border_2()
                                    .border_color(if p.speaking {
                                        theme.color_success
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .child(
                                        div()
                                            .relative()
                                            .rounded(avatar_radius)
                                            .overflow_hidden()
                                            .child(UserAvatar::new(uid, p.name.clone(), avatar_px))
                                            .when(veil_alpha > 0.01, |el| {
                                                el.child(
                                                    div()
                                                        .absolute()
                                                        .inset_0()
                                                        .bg(theme.t_sidebar.opacity(veil_alpha)),
                                                )
                                            }),
                                    ),
                            )
                        })
                        .when(settings.voice.show_names, |this| {
                            this.child(
                                div().min_w_0().flex_1().overflow_hidden().child(
                                    Label::new(p.name)
                                        .size(12.0 * scale)
                                        .weight(if p.speaking { 600. } else { 500. })
                                        .color(if p.speaking {
                                            theme.color_text_bright
                                        } else {
                                            theme.color_text_secondary
                                        })
                                        .truncate(),
                                ),
                            )
                        })
                        .child(badges)
                        .into_any_element(),
                );
            }
            if overflow > 0 {
                elements.push(
                    div()
                        .flex()
                        .items_center()
                        .px(px(5.0 * scale))
                        .py(px(1.5 * scale))
                        .rounded(theme.radius_sm)
                        .bg(theme.t_high)
                        .border_1()
                        .border_color(theme.t_border)
                        .child(
                            Label::new(format!("+{overflow} more"))
                                .font(FontRole::Meta)
                                .size((9.5 * scale).max(8.5))
                                .color(theme.color_text_muted),
                        )
                        .into_any_element(),
                );
            }
            div()
                .size_full()
                .flex()
                .flex_col()
                .bg(theme.t_sidebar.opacity(0.94))
                .p(px(5.0 * scale))
                .gap(px(2.0 * scale))
                .opacity(voice_opacity)
                .children(elements)
                .into_any_element()
        };

        let gear = micro_icon_btn(
            "ov-voice-gear",
            IconName::SettingsGear,
            self.settings_open && self.settings_tab == SettingsTab::Voice,
            "Voice settings",
            cx,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.open_settings_tab(SettingsTab::Voice, cx);
        }))
        .into_any_element();
        let hide = micro_icon_btn(
            "ov-voice-hide",
            IconName::StageEyeOff,
            false,
            "Hide Voice widget",
            cx,
        )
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

    fn render_stream_zone(
        &mut self,
        settings: &OverlaySettings,
        in_voice_or_call: bool,
        viewport: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let model = Model::global(cx).clone();
        let my_uid = model.auth.read(cx).uid;
        let server_id = model.live.voice.session.read(cx).server;
        let streams = if in_voice_or_call {
            session_streams(&model, cx)
        } else {
            Vec::new()
        };

        let watched_uid = self.runtime.read(cx).watched_stream_uid;
        let active_stream = watched_uid
            .and_then(|uid| streams.iter().find(|s| s.owner_uid == uid))
            .cloned();
        let has_active_stream = active_stream.is_some();
        let showing_video = has_active_stream && !self.stream_picker_open;

        if showing_video {
            if let Some(info) = active_stream.as_ref() {
                let uid = info.owner_uid;
                if self.stream_viewer.as_ref().map(|(u, _)| *u) != Some(uid) {
                    let viewer = acquire_overlay_viewer(uid, cx);
                    let prev = self.stream_viewer.replace((uid, viewer));
                    if let Some((old_uid, _)) = prev {
                        restore_own_stream_focus_gate(old_uid, cx);
                    }
                }
            }
        } else {
            self.release_stream_viewer(cx);
        }

        let widget_size = match &self.resize {
            Some(r) => r.current_size,
            None => estimate_stream_hud_size(settings),
        };
        let origin = match (&self.drag, &self.resize) {
            (Some(d), _) if d.target == DragZone::Stream => d.origin,
            (_, Some(r)) => r.origin,
            _ => compute_window_bounds(
                Bounds::new(Point::default(), viewport),
                widget_size,
                &settings.stream.placement,
            )
            .origin,
        };

        let theme = cx.theme();
        let body: AnyElement = if showing_video
            && let Some(info) = active_stream.as_ref()
            && let Some((_, viewer)) = self.stream_viewer.as_ref()
        {
            let streamer_name = model.display_name(server_id, info.owner_uid, &info.owner_name, cx);
            div()
                .relative()
                .size_full()
                .bg(theme.color_bg_darkest)
                .child(
                    div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .child(
                            Icon::new(IconName::StageScreen)
                                .size(px(20.0))
                                .color(theme.color_text_muted),
                        )
                        .child(
                            Label::new("Waiting for video...")
                                .size(11.5)
                                .color(theme.color_text_muted),
                        ),
                )
                .child(
                    div().absolute().inset_0().child(
                        VideoView::new(viewer)
                            .fit(Fit::Contain)
                            .rounded(theme.radius_lg - px(1.0)),
                    ),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(8.0))
                        .left(px(8.0))
                        .flex()
                        .max_w(px(200.0))
                        .items_center()
                        .gap(px(5.0))
                        .rounded(theme.radius_sm)
                        .bg(theme.t_raised.opacity(0.78))
                        .border_1()
                        .border_color(theme.t_border)
                        .px(px(6.0))
                        .py(px(2.5))
                        .child(
                            div()
                                .size(px(5.0))
                                .flex_none()
                                .rounded_full()
                                .bg(theme.color_error),
                        )
                        .child(
                            Label::new("LIVE")
                                .font(FontRole::Meta)
                                .size(9.0)
                                .weight(700.)
                                .color(theme.color_error)
                                .nowrap(),
                        )
                        .child(
                            Label::new(streamer_name)
                                .size(11.0)
                                .weight(600.)
                                .color(theme.color_text_bright)
                                .truncate(),
                        ),
                )
                .into_any_element()
        } else if !in_voice_or_call {
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(12.0))
                .bg(theme.t_sidebar.opacity(0.76))
                .child(
                    Icon::new(IconName::StageScreen)
                        .size(px(20.0))
                        .color(theme.color_text_muted),
                )
                .child(
                    Label::new("Join a voice channel to watch streams")
                        .size(11.5)
                        .color(theme.color_text_muted),
                )
                .into_any_element()
        } else if streams.is_empty() {
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(12.0))
                .bg(theme.t_sidebar.opacity(0.76))
                .child(
                    Icon::new(IconName::StageScreen)
                        .size(px(20.0))
                        .color(theme.color_text_muted),
                )
                .child(
                    Label::new("No active streams in channel")
                        .size(11.5)
                        .color(theme.color_text_muted),
                )
                .into_any_element()
        } else {
            let count = streams.len();
            let runtime = self.runtime.clone();
            let rows: Vec<AnyElement> = streams
                .into_iter()
                .map(|info| {
                    let uid = info.owner_uid;
                    let is_selected = watched_uid == Some(uid);
                    let display_name = model.display_name(server_id, uid, &info.owner_name, cx);
                    let title = if uid == my_uid && my_uid > 0 {
                        format!("{display_name} (You)")
                    } else {
                        display_name.to_string()
                    };
                    let meta = if info.height > 0 && info.fps > 0 {
                        format!("{}p · {} fps", info.height, info.fps)
                    } else if info.height > 0 {
                        format!("{}p", info.height)
                    } else {
                        String::new()
                    };
                    let rt = runtime.clone();
                    div()
                        .id(("ov-stream-pick", uid as u64))
                        .flex()
                        .w_full()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(theme.radius_md)
                        .cursor_pointer()
                        .bg(if is_selected {
                            theme.color_surface_active
                        } else {
                            theme.t_raised.opacity(0.78)
                        })
                        .border_1()
                        .border_color(if is_selected {
                            theme.color_text_muted.opacity(0.55)
                        } else {
                            theme.t_border
                        })
                        .hover(|s| s.bg(theme.color_surface_hover))
                        .tooltip(title_tooltip("Watch stream in overlay"))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            start_overlay_watch(uid, &rt, cx);
                            this.stream_picker_open = false;
                            cx.notify();
                        }))
                        .child(UserAvatar::new(uid, display_name, 24.0))
                        .child(
                            div()
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .flex_col()
                                .child(
                                    Label::new(title)
                                        .size(12.0)
                                        .weight(500.)
                                        .color(theme.color_text_bright)
                                        .truncate(),
                                )
                                .when(!meta.is_empty(), |el| {
                                    el.child(
                                        Label::new(meta)
                                            .font(FontRole::Meta)
                                            .size(10.0)
                                            .color(theme.color_text_muted),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(4.0))
                                .rounded(theme.radius_sm)
                                .bg(theme.color_live)
                                .px(px(4.5))
                                .py(px(1.5))
                                .child(
                                    Label::new("LIVE")
                                        .font(FontRole::Meta)
                                        .size(8.5)
                                        .weight(700.)
                                        .color(theme.color_av_fg),
                                ),
                        )
                        .into_any_element()
                })
                .collect();

            div()
                .size_full()
                .flex()
                .flex_col()
                .bg(theme.t_sidebar.opacity(0.92))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_between()
                        .px(px(10.0))
                        .py(px(6.0))
                        .border_b_1()
                        .border_color(theme.t_divider)
                        .child(
                            Label::new("Active streams")
                                .size(11.5)
                                .weight(600.)
                                .color(theme.color_text_bright),
                        )
                        .child(
                            Label::new(count.to_string())
                                .font(FontRole::Meta)
                                .size(10.5)
                                .color(theme.color_text_muted),
                        ),
                )
                .child(
                    ScrollArea::new("ov-stream-picker-scroll")
                        .track_scroll(&self.stream_picker_scroll)
                        .without_keys()
                        .flex_1()
                        .min_h_0()
                        .child(
                            div()
                                .flex()
                                .w_full()
                                .flex_col()
                                .p(px(8.0))
                                .gap(px(5.0))
                                .children(rows),
                        ),
                )
                .into_any_element()
        };

        let resize_handle = div()
            .id("ov-stream-resize")
            .group("ov-stream-resize")
            .absolute()
            .right_0()
            .bottom_0()
            .size(px(22.0))
            .flex()
            .items_end()
            .justify_end()
            .p(px(3.0))
            .cursor(CursorStyle::ResizeUpLeftDownRight)
            .tooltip(title_tooltip("Drag to resize"))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.begin_resize(origin, widget_size, ev.position, cx);
                }),
            )
            .child(
                div()
                    .size(px(10.0))
                    .border_b_2()
                    .border_r_2()
                    .rounded_br(px(3.0))
                    .border_color(theme.color_text_muted.opacity(0.65))
                    .group_hover("ov-stream-resize", |s| {
                        s.border_color(theme.color_text_bright)
                    }),
            );

        let wrapped_body = div()
            .relative()
            .size_full()
            .child(body)
            .child(resize_handle)
            .into_any_element();

        let mut bar_buttons: Vec<AnyElement> = Vec::new();
        if has_active_stream {
            bar_buttons.push(
                micro_icon_btn(
                    "ov-stream-switch",
                    IconName::StageScreen,
                    self.stream_picker_open,
                    if self.stream_picker_open {
                        "Back to stream"
                    } else {
                        "Switch stream"
                    },
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.stream_picker_open = !this.stream_picker_open;
                    cx.notify();
                }))
                .into_any_element(),
            );
            let rt_stop = self.runtime.clone();
            bar_buttons.push(
                micro_icon_btn(
                    "ov-stream-stop",
                    IconName::StageStopShare,
                    false,
                    "Stop watching",
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.stream_picker_open = false;
                    this.release_stream_viewer(cx);
                    stop_overlay_watch(&rt_stop, cx);
                    cx.notify();
                }))
                .into_any_element(),
            );
        }
        bar_buttons.push(
            micro_icon_btn(
                "ov-stream-pin",
                IconName::ChatPin,
                settings.stream.pinned,
                if settings.stream.pinned {
                    "Unpin stream from game"
                } else {
                    "Pin stream over game"
                },
                cx,
            )
            .on_click(|_, _, cx| {
                cx.stop_propagation();
                change_overlay(cx, |o| o.stream.pinned = !o.stream.pinned);
            })
            .into_any_element(),
        );
        bar_buttons.push(
            micro_icon_btn(
                "ov-stream-hide",
                IconName::StageEyeOff,
                false,
                "Hide Stream widget",
                cx,
            )
            .on_click(|_, _, cx| {
                cx.stop_propagation();
                change_overlay(cx, |o| o.stream.enabled = false);
            })
            .into_any_element(),
        );
        let micro_bar = self.render_micro_bar("Streams", bar_buttons, cx);

        self.render_widget_shell(
            "ov-edit-stream-zone",
            DragZone::Stream,
            origin,
            widget_size,
            viewport,
            wrapped_body,
            micro_bar,
            cx,
        )
    }

    fn render_toolbar(
        &self,
        settings: &OverlaySettings,
        viewport: Size<Pixels>,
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

        let bar_btn = |id: &'static str,
                       label: &'static str,
                       icon: AnyElement,
                       active: bool,
                       tooltip: &'static str| {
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
                .tooltip(title_tooltip(tooltip))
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
                            "Toggle overlay widgets & settings",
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
                            "Hide overlay",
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
                            "Reset widget positions & sizes",
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.settings_origin = None;
                            this.go_live_origin = None;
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
                            .tooltip(title_tooltip(format!("Lock overlay ({lock_hint})")))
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
                .child(panel_toggle_row(
                    "ov-qs-w-stream",
                    "Streams",
                    settings.stream.enabled,
                    false,
                    |on, _, cx| change_overlay(cx, |o| o.stream.enabled = *on),
                    cx,
                ))
                .child(panel_toggle_row(
                    "ov-qs-w-stream-pin",
                    "Pin Stream while locked",
                    settings.stream.pinned,
                    !settings.stream.enabled,
                    |on, _, cx| change_overlay(cx, |o| o.stream.pinned = *on),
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
                        .tooltip(title_tooltip("Restore default widget layout"))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.settings_origin = None;
                            this.go_live_origin = None;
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
                        .tooltip(title_tooltip("Open Overlay settings in Decibell"))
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
                .child(panel_slider_row(
                    "ov-qs-voice-opacity",
                    "Voice opacity",
                    format!("{}%", (settings.voice.opacity * 100.0).round() as u32),
                    (settings.voice.opacity * 100.0).round(),
                    15.0,
                    100.0,
                    2.0,
                    voice_disabled,
                    |v, _, cx| {
                        let next = (*v / 100.0).clamp(0.15, 1.0);
                        change_overlay(cx, |o| o.voice.opacity = next);
                    },
                    cx,
                ))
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
                    false,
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
                    false,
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
                    "ov-qs-only-over-games",
                    "Only show over games",
                    settings.only_over_games,
                    false,
                    |on, _, cx| change_overlay(cx, |o| o.only_over_games = *on),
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
                            .tooltip(title_tooltip("Close settings"))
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

    fn render_go_live_panel(
        &self,
        settings: &OverlaySettings,
        viewport: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let model = Model::global(cx).clone();
        let grid_supported = sources::supported();
        let panel_size = if grid_supported {
            size(px(GO_LIVE_GRID_WIDTH), px(GO_LIVE_GRID_HEIGHT))
        } else {
            size(px(GO_LIVE_PORTAL_WIDTH), px(GO_LIVE_PORTAL_HEIGHT))
        };
        let default_origin = {
            let qa_origin = compute_window_bounds(
                Bounds::new(Point::default(), viewport),
                size(px(240.0), px(QUICK_ACTIONS_HEIGHT)),
                &settings.quick_actions.placement,
            )
            .origin;
            let raw = point(
                qa_origin.x,
                qa_origin.y + px(QUICK_ACTIONS_HEIGHT + MICRO_BAR_HEIGHT + 16.0),
            );
            clamp_drag_position(viewport, panel_size, raw, OVERLAY_EDGE_INSET_PX).origin
        };
        let current_origin = match &self.drag {
            Some(d) if d.target == DragZone::GoLivePanel => d.origin,
            _ => match self.go_live_origin {
                Some(saved) => {
                    clamp_drag_position(viewport, panel_size, saved, OVERLAY_EDGE_INSET_PX).origin
                }
                None => default_origin,
            },
        };
        let dragging_this = self
            .drag
            .as_ref()
            .is_some_and(|d| d.target == DragZone::GoLivePanel);

        let channel_name: SharedString = {
            let s = model.live.voice.session.read(cx);
            if let (Some(srv), Some(ch)) = (s.server, s.channel.as_ref()) {
                model
                    .community(srv, cx)
                    .and_then(|c| c.channels.read(cx).get(ch).map(|info| info.name.clone()))
                    .unwrap_or_else(|| ch.clone())
            } else {
                "Voice".into()
            }
        };

        let (starting, error) = {
            let own = model.live.voice.own_stream.read(cx);
            (own.phase == OwnStreamPhase::Starting, own.error.clone())
        };
        let stream_settings = StreamSettings::of(model.settings.read(cx).get());
        let sound_available = actions::voice::can_pick_stream_audio_apps();
        let active_preset = stream_settings.preset().map(|p| p.id);
        let theme = cx.theme();

        let body: AnyElement = if grid_supported {
            let tab = self.go_live_source_tab;
            let matching: Vec<&OverlayGoLiveSource> = self
                .go_live_sources
                .iter()
                .filter(|s| s.kind == tab)
                .collect();

            let grid_content: AnyElement = if !self.go_live_sources_loaded && self.go_live_task.is_some()
            {
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Label::new("Loading sources...")
                            .size(12.0)
                            .color(theme.color_text_muted),
                    )
                    .into_any_element()
            } else if let Some(err) = self.go_live_sources_error.clone() {
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .child(
                        Label::new(err)
                            .size(11.5)
                            .color(theme.color_error),
                    )
                    .into_any_element()
            } else if matching.is_empty() {
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Label::new(if tab == SourceKind::Screen {
                            "No screens found"
                        } else {
                            "No shareable windows found"
                        })
                        .size(12.0)
                        .color(theme.color_text_muted),
                    )
                    .into_any_element()
            } else {
                let mut rows: Vec<AnyElement> = Vec::new();
                for pair in matching.chunks(2) {
                    let mut row = div().flex().w_full().gap(px(8.0));
                    for src in pair {
                        let source_id = src.id.to_string();
                        let name = src.name.clone();
                        let still = src.still.clone();
                        let icon = src.icon.clone();
                        let tile_id = SharedString::from(format!("ov-gl-src-{}", src.id));
                        row = row.child(
                            div()
                                .id(tile_id)
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .flex_col()
                                .gap(px(5.0))
                                .p(px(6.0))
                                .rounded(theme.radius_md)
                                .bg(theme.t_sidebar)
                                .border_1()
                                .border_color(theme.t_border)
                                .hover(|s| {
                                    s.bg(theme.color_surface_hover)
                                        .border_color(theme.color_text_muted.opacity(0.6))
                                })
                                .cursor_pointer()
                                .tooltip(title_tooltip("Start streaming"))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    if starting {
                                        return;
                                    }
                                    let model = Model::global(cx).clone();
                                    let id = source_id.clone();
                                    model.live.voice.own_stream.update(cx, |own, cx| {
                                        own.set_source(Some(id), cx);
                                    });
                                    actions::voice::go_live(cx);
                                })
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(108.0))
                                        .rounded(theme.radius_sm)
                                        .overflow_hidden()
                                        .bg(theme.color_bg_darkest)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .map(|box_el| {
                                            if let Some(still) = still {
                                                box_el.child(
                                                    img(ImageSource::Render(still))
                                                        .size_full()
                                                        .object_fit(ObjectFit::Contain),
                                                )
                                            } else {
                                                box_el.child(
                                                    Icon::new(IconName::StageScreen)
                                                        .size(px(20.0))
                                                        .color(theme.color_text_muted),
                                                )
                                            }
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .min_w_0()
                                        .items_center()
                                        .gap(px(5.0))
                                        .when_some(icon, |el, ic| {
                                            el.child(
                                                img(ImageSource::Render(ic))
                                                    .size(px(14.0))
                                                    .flex_none(),
                                            )
                                        })
                                        .child(
                                            Label::new(name)
                                                .size(11.5)
                                                .weight(500.)
                                                .color(theme.color_text_bright)
                                                .truncate(),
                                        ),
                                ),
                        );
                    }
                    if pair.len() == 1 {
                        row = row.child(div().flex_1());
                    }
                    rows.push(row.into_any_element());
                }
                ScrollArea::new("ov-gl-scroll")
                    .track_scroll(&self.go_live_scroll)
                    .without_keys()
                    .size_full()
                    .child(
                        div()
                            .flex()
                            .w_full()
                            .flex_col()
                            .p(px(10.0))
                            .gap(px(8.0))
                            .children(rows),
                    )
                    .into_any_element()
            };

            div()
                .flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .px(px(10.0))
                        .pt(px(8.0))
                        .pb(px(6.0))
                        .border_b_1()
                        .border_color(theme.t_divider)
                        .child(
                            SegmentedControl::new(
                                "ov-gl-tabs",
                                vec![
                                    Segment::new(SourceKind::Screen, "Screens"),
                                    Segment::new(SourceKind::Window, "Windows"),
                                ],
                                tab,
                            )
                            .on_change(cx.listener(|this, next: &SourceKind, _, cx| {
                                if this.go_live_source_tab != *next {
                                    this.go_live_source_tab = *next;
                                    this.go_live_sources_loaded = false;
                                    this.refresh_go_live_sources(cx);
                                    cx.notify();
                                }
                            })),
                        ),
                )
                .child(div().flex_1().min_h_0().w_full().child(grid_content))
                .into_any_element()
        } else {
            let summary = match stream_settings.preset() {
                Some(p) => format!("{} · {}", p.label, p.spec),
                None => format!(
                    "Custom · {} · {} fps",
                    stream_settings.resolution.label(),
                    stream_settings.fps
                ),
            };
            div()
                .flex()
                .flex_1()
                .w_full()
                .flex_col()
                .justify_center()
                .gap(px(12.0))
                .p(px(14.0))
                .child(
                    div()
                        .flex()
                        .w_full()
                        .flex_col()
                        .gap(px(4.0))
                        .rounded(theme.radius_md)
                        .bg(theme.t_sidebar)
                        .border_1()
                        .border_color(theme.t_border)
                        .px(px(12.0))
                        .py(px(10.0))
                        .child(
                            Label::new(summary)
                                .size(12.5)
                                .weight(600.)
                                .color(theme.color_text_bright),
                        )
                        .child(
                            Label::new(
                                "Your desktop picker opens so you can choose a screen or window.",
                            )
                            .size(11.5)
                            .color(theme.color_text_secondary),
                        ),
                )
                .child(
                    div()
                        .id("ov-gl-launch")
                        .flex()
                        .h(px(34.0))
                        .w_full()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .rounded(theme.radius_md)
                        .bg(theme.color_accent)
                        .hover(|s| s.bg(theme.color_accent_hover))
                        .cursor_pointer()
                        .tooltip(title_tooltip("Start sharing your screen"))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            if !starting {
                                actions::voice::go_live(cx);
                            }
                        })
                        .child(
                            Icon::new(IconName::StageScreen)
                                .size(px(14.0))
                                .color(theme.color_on_accent),
                        )
                        .child(
                            Label::new(if starting { "Starting..." } else { "Go Live" })
                                .size(12.5)
                                .weight(600.)
                                .color(theme.color_on_accent),
                        ),
                )
                .into_any_element()
        };

        let footer_toggle = |id: &'static str, icon: IconName, active: bool, tooltip: &'static str| {
            div()
                .id(id)
                .flex()
                .size(px(28.0))
                .flex_none()
                .items_center()
                .justify_center()
                .rounded(theme.radius_sm)
                .bg(if active {
                    theme.color_surface_active
                } else {
                    theme.t_high
                })
                .border_1()
                .border_color(if active {
                    theme.color_text_muted.opacity(0.45)
                } else {
                    theme.t_border
                })
                .hover(|s| s.bg(theme.color_surface_hover))
                .cursor_pointer()
                .tooltip(title_tooltip(tooltip))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(Icon::new(icon).size(px(13.5)).color(if active {
                    theme.color_text_bright
                } else {
                    theme.color_text_muted
                }))
        };

        let footer = div()
            .flex()
            .flex_none()
            .flex_col()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(8.0))
            .bg(theme.t_sidebar)
            .border_t_1()
            .border_color(theme.t_divider)
            .when_some(error, |el, err| {
                el.child(
                    Label::new(err)
                        .size(11.0)
                        .color(theme.color_error)
                        .truncate(),
                )
            })
            .child(
                div()
                    .flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .flex_1()
                            .items_center()
                            .gap(px(4.0))
                            .children(STREAM_PRESETS.iter().map(|preset| {
                                let selected = active_preset == Some(preset.id);
                                div()
                                    .id(SharedString::from(format!("ov-gl-preset-{}", preset.id)))
                                    .flex()
                                    .h(px(26.0))
                                    .items_center()
                                    .px(px(7.0))
                                    .rounded(theme.radius_sm)
                                    .bg(if selected {
                                        theme.t_raised
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .border_1()
                                    .border_color(if selected {
                                        theme.color_text_muted.opacity(0.55)
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .hover(|s| s.bg(theme.color_surface_hover))
                                    .cursor_pointer()
                                    .tooltip(title_tooltip(preset.spec))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        actions::voice::update_stream_settings(
                                            |st| st.apply_preset(preset),
                                            cx,
                                        );
                                    })
                                    .child(
                                        Label::new(preset.label)
                                            .size(10.5)
                                            .weight(if selected { 600. } else { 500. })
                                            .color(if selected {
                                                theme.color_text_bright
                                            } else {
                                                theme.color_text_secondary
                                            }),
                                    )
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(4.0))
                            .when(sound_available, |el| {
                                el.child(
                                    footer_toggle(
                                        "ov-gl-audio",
                                        if stream_settings.share_audio {
                                            IconName::StageSpeaker
                                        } else {
                                            IconName::StageSpeakerMuted
                                        },
                                        stream_settings.share_audio,
                                        if stream_settings.share_audio {
                                            "Mute stream audio"
                                        } else {
                                            "Share stream audio"
                                        },
                                    )
                                    .on_click(|_, _, cx| {
                                        cx.stop_propagation();
                                        actions::voice::update_stream_settings(
                                            |st| st.share_audio = !st.share_audio,
                                            cx,
                                        );
                                    }),
                                )
                            })
                            .child(
                                footer_toggle(
                                    "ov-gl-cursor",
                                    IconName::StageCursorLock,
                                    stream_settings.include_cursor,
                                    if stream_settings.include_cursor {
                                        "Hide cursor in stream"
                                    } else {
                                        "Show cursor in stream"
                                    },
                                )
                                .on_click(|_, _, cx| {
                                    cx.stop_propagation();
                                    actions::voice::update_stream_settings(
                                        |st| st.include_cursor = !st.include_cursor,
                                        cx,
                                    );
                                }),
                            ),
                    ),
            );

        div()
            .id("ov-go-live-panel")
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
            .border_color(self.widget_frame_border(DragZone::GoLivePanel, cx))
            .shadow(theme.shadow_modal.clone())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id("ov-go-live-drag-header")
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
                                DragZone::GoLivePanel,
                                ev.position,
                                current_origin,
                                panel_size,
                                viewport,
                                cx,
                            );
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Label::new("Go Live")
                                    .size(12.5)
                                    .weight(600.)
                                    .color(theme.color_text_bright),
                            )
                            .child(
                                div()
                                    .rounded(theme.radius_sm)
                                    .bg(theme.t_sidebar)
                                    .border_1()
                                    .border_color(theme.t_border)
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .child(
                                        Label::new(channel_name)
                                            .font(FontRole::Meta)
                                            .size(10.0)
                                            .color(theme.color_text_muted)
                                            .truncate(),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(2.0))
                            .when(grid_supported, |el| {
                                el.child(
                                    div()
                                        .id("ov-gl-refresh")
                                        .flex()
                                        .size_6()
                                        .items_center()
                                        .justify_center()
                                        .rounded(theme.radius_sm)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.color_surface_hover))
                                        .tooltip(title_tooltip("Refresh sources"))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.go_live_sources_loaded = false;
                                            this.refresh_go_live_sources(cx);
                                            cx.notify();
                                        }))
                                        .child(
                                            Icon::new(IconName::PictureReset)
                                                .size(px(12.0))
                                                .color(theme.color_text_muted),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .id("ov-gl-close")
                                    .flex()
                                    .size_6()
                                    .items_center()
                                    .justify_center()
                                    .rounded(theme.radius_sm)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.color_surface_hover))
                                    .tooltip(title_tooltip("Close Go Live"))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.close_go_live_panel(cx);
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(IconName::WindowClose)
                                            .size(px(12.0))
                                            .color(theme.color_text_muted),
                                    ),
                            ),
                    ),
            )
            .child(body)
            .child(footer)
            .into_any_element()
    }
}

impl Render for EditCanvasView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let visible = self.runtime.read(cx).unlocked;
        if !visible {
            if self.was_visible {
                self.was_visible = false;
                self.clear_interaction_state(cx);
            }
            return div().size_full().into_any_element();
        }
        if !self.was_visible {
            self.was_visible = true;
            window.focus(&self.focus_handle, cx);
        }

        let viewport = window.viewport_size();
        let model = Model::global(cx).clone();
        let settings = model.settings.read(cx).get().overlay.clamped();
        let (in_voice_or_call, muted, deafened) = {
            let s = model.live.voice.session.read(cx);
            (s.media_session_active(), s.muted, s.deafened)
        };
        let can_stream = can_stream_in_voice_channel(&model, cx);
        let is_streaming = model.live.voice.own_stream.read(cx).is_live();

        let notif_zone = settings
            .notifications
            .enabled
            .then(|| self.render_notifications_zone(&settings, viewport, cx));
        let qa_zone = settings.quick_actions.enabled.then(|| {
            self.render_quick_actions_zone(
                &settings,
                in_voice_or_call,
                muted,
                deafened,
                can_stream,
                is_streaming,
                viewport,
                cx,
            )
        });
        let voice_zone = settings
            .voice
            .enabled
            .then(|| self.render_voice_zone(&settings, viewport, in_voice_or_call, cx));
        let stream_zone = if settings.stream.enabled {
            Some(self.render_stream_zone(&settings, in_voice_or_call, viewport, cx))
        } else {
            self.release_stream_viewer(cx);
            None
        };
        let toolbar = self.render_toolbar(&settings, viewport, cx);
        let settings_panel = self
            .settings_open
            .then(|| self.render_settings_panel(&settings, viewport, cx));
        let go_live_panel = (self.go_live_open && can_stream && !is_streaming)
            .then(|| self.render_go_live_panel(&settings, viewport, cx));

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
            .border_color(theme.color_text_muted.opacity(0.32));

        // Window-level Capture-phase pointer tracker while dragging or resizing so releasing LMB
        // anywhere (even directly over a child element or outside the frame) always ends it.
        let pointer_tracker = (self.drag.is_some() || self.resize.is_some()).then(|| {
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
                            view.update_pointer(e, window, cx);
                        });
                    });
                    let this_up = this.clone();
                    window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
                        if phase != DispatchPhase::Capture || e.button != MouseButton::Left {
                            return;
                        }
                        let _ = this_up.update(cx, |view, cx| {
                            view.on_pointer_end(e, window, cx);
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
            .bg(theme.color_bg_darkest.opacity(0.42))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    this.dismiss_layer(cx);
                }
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                this.update_pointer(ev, window, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.on_pointer_end(ev, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.on_pointer_end(ev, window, cx);
                }),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                if this.drag.is_none() && this.resize.is_none() {
                    this.dismiss_layer(cx);
                }
            }))
            .children(pointer_tracker)
            .child(outer_limits_frame)
            .children(notif_zone)
            .children(qa_zone)
            .children(voice_zone)
            .children(stream_zone)
            .child(toolbar)
            .children(settings_panel)
            .children(go_live_panel)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_raw_origin_subtracts_grab_offset() {
        let origin = drag_raw_origin(point(px(240.0), px(180.0)), point(px(40.0), px(20.0)));
        assert_eq!(origin, point(px(200.0), px(160.0)));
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

    #[test]
    fn stream_resize_clamps_to_min_max_and_outer_limits() {
        let viewport = size(px(1280.0), px(720.0));
        let start = size(px(360.0), px(203.0));
        let ptr = point(px(500.0), px(400.0));

        // Normal grow.
        let grown = clamp_stream_resize(
            point(px(100.0), px(100.0)),
            start,
            ptr,
            point(px(620.0), px(480.0)),
            viewport,
        );
        assert_eq!(grown, size(px(480.0), px(283.0)));

        // Shrink below minimum clamps to STREAM_OVERLAY_MIN_*.
        let shrunk = clamp_stream_resize(
            point(px(100.0), px(100.0)),
            start,
            ptr,
            point(px(100.0), px(100.0)),
            viewport,
        );
        assert_eq!(
            shrunk,
            size(px(STREAM_OVERLAY_MIN_WIDTH), px(STREAM_OVERLAY_MIN_HEIGHT))
        );

        // Grow past configured max clamps to STREAM_OVERLAY_MAX_*.
        let huge = clamp_stream_resize(
            point(px(16.0), px(16.0)),
            start,
            ptr,
            point(px(2000.0), px(1500.0)),
            size(px(2560.0), px(1440.0)),
        );
        assert_eq!(
            huge,
            size(px(STREAM_OVERLAY_MAX_WIDTH), px(STREAM_OVERLAY_MAX_HEIGHT))
        );

        // Grow past viewport outer limit clamps inside OVERLAY_EDGE_INSET_PX.
        let edge = clamp_stream_resize(
            point(px(900.0), px(500.0)),
            start,
            ptr,
            point(px(1200.0), px(900.0)),
            viewport,
        );
        assert_eq!(
            edge,
            size(
                px(1280.0 - OVERLAY_EDGE_INSET_PX - 900.0),
                px(720.0 - OVERLAY_EDGE_INSET_PX - 500.0),
            )
        );
    }

    #[gpui::test]
    fn clicks_succeed_while_key_is_held(cx: &mut gpui::TestAppContext) {
        use std::cell::Cell;
        use std::rc::Rc;

        struct ClickCounterView {
            clicks: Rc<Cell<usize>>,
        }

        impl Render for ClickCounterView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.clicks.clone();
                div().size_full().child(
                    div()
                        .id("click-target")
                        .size(px(100.))
                        .on_click(move |_, _, _| {
                            clicks.set(clicks.get() + 1);
                        }),
                )
            }
        }

        let key_down = |is_held: bool| {
            gpui::PlatformInput::KeyDown(KeyDownEvent {
                keystroke: gpui::Keystroke::parse("v").expect("valid keystroke"),
                is_held,
                prefer_character_input: false,
                code: gpui::KeyCode::Unknown,
            })
        };

        let clicks = Rc::new(Cell::new(0usize));
        let (_view, cx) = cx.add_window_view({
            let clicks = clicks.clone();
            move |_, _| ClickCounterView {
                clicks: clicks.clone(),
            }
        });
        let pos = point(px(50.), px(50.));
        cx.run_until_parked();
        cx.simulate_mouse_move(pos, None, gpui::Modifiers::none());

        cx.update(|window, cx| {
            // Repeat keydowns while holding a hotkey must not flip modality away from Mouse
            // or drop clicks between MouseDown and MouseUp.
            for expected in 1..=2 {
                window.dispatch_event(
                    gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                        position: pos,
                        button: MouseButton::Left,
                        modifiers: gpui::Modifiers::default(),
                        click_count: 1,
                        first_mouse: false,
                    }),
                    cx,
                );
                window.dispatch_event(key_down(true), cx);
                assert!(!window.last_input_was_keyboard());
                window.dispatch_event(
                    gpui::PlatformInput::MouseUp(MouseUpEvent {
                        position: pos,
                        button: MouseButton::Left,
                        modifiers: gpui::Modifiers::default(),
                        click_count: 1,
                    }),
                    cx,
                );
                assert_eq!(clicks.get(), expected);
            }

            // A fresh (non-held) KeyDown still enters keyboard modality, and MouseUp restores
            // mouse modality so the click is still delivered.
            window.dispatch_event(key_down(false), cx);
            assert!(window.last_input_was_keyboard());

            window.dispatch_event(
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    position: pos,
                    button: MouseButton::Left,
                    modifiers: gpui::Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(key_down(false), cx);
            assert!(window.last_input_was_keyboard());
            window.dispatch_event(
                gpui::PlatformInput::MouseUp(MouseUpEvent {
                    position: pos,
                    button: MouseButton::Left,
                    modifiers: gpui::Modifiers::default(),
                    click_count: 1,
                }),
                cx,
            );
            assert!(!window.last_input_was_keyboard());
            assert_eq!(clicks.get(), 3);
        });
    }
}
