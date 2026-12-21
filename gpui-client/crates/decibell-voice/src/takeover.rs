//! Shared UI helpers and input-routing math for remote game takeover
//! (`FocusView`, `CallStage`, `VoicePane`, `GoLiveDialog`).

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use decibell_common::{display_name, user_name};
use decibell_model::actions::takeover::{
    self, CAP_GAMEPAD, CAP_KB_MOUSE, MOUSE_BTN_LEFT, MOUSE_BTN_MIDDLE, MOUSE_BTN_RIGHT,
    MOUSE_BTN_X1, MOUSE_BTN_X2,
};
use decibell_model::live::hotkeys::{code_of, event_code};
use decibell_model::{Model, Uid};
use decibell_ui::{ActiveTheme as _, Icon, IconName, Label, title_tooltip};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, DispatchPhase, IntoElement, KeyDownEvent, KeyUpEvent,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, ScrollDelta, ScrollEvent, SharedString, Window, canvas, div, prelude::*, px,
};

use crate::dock::{Tone, tone_colors};
use crate::scrim::{black, white};

/// Shown under the "Allow remote control requests" setting when running under X11 on Linux.
pub const X11_HOST_NOTICE: &str =
    "Hosting remote control on Linux requires a Wayland session. You can still request control of someone else's stream.";

/// Discrete 3D mouse sensitivity presets (covers 0.2×..=3.0× for mismatched viewer/host DPI).
const SENS_STEPS: &[f32] = &[0.2, 0.3, 0.4, 0.5, 0.6, 0.75, 0.85, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0];

/// Lock-free mirror of `Takeover::relative_sensitivity` (`f32::to_bits`) so the
/// raw pointer-lock callback scales deltas without borrowing `App` or locking.
static RELATIVE_SENSITIVITY_BITS: AtomicU32 = AtomicU32::new(1.0f32.to_bits());

fn relative_mouse_sensitivity() -> f32 {
    f32::from_bits(RELATIVE_SENSITIVITY_BITS.load(Ordering::Relaxed))
}

fn set_relative_mouse_sensitivity(value: f32, cx: &mut App) {
    let clamped = value.clamp(0.2, 3.0);
    RELATIVE_SENSITIVITY_BITS.store(clamped.to_bits(), Ordering::Relaxed);
    if let Some(model) = cx.try_global::<Model>().cloned() {
        model
            .live
            .voice
            .takeover
            .update(cx, |t, cx| t.set_relative_sensitivity(clamped, cx));
    }
}

fn step_sensitivity(current: f32, delta_step: isize) -> f32 {
    let idx = SENS_STEPS
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| (*a - current).abs().total_cmp(&(*b - current).abs()))
        .map(|(i, _)| i)
        .unwrap_or(7);
    let next = (idx as isize + delta_step).clamp(0, (SENS_STEPS.len() - 1) as isize) as usize;
    SENS_STEPS[next]
}

/// Apply sensitivity multiplier to a raw delta `(dx, dy)` while carrying sub-pixel
/// fractional remainders `(rem_x, rem_y)` across events so slow Wayland/scaled
/// motion never drops sub-unit movement.
fn scale_relative_delta(
    dx: f32,
    dy: f32,
    sensitivity: f32,
    rem_x: &mut f32,
    rem_y: &mut f32,
) -> (i16, i16) {
    let sx = dx * sensitivity + *rem_x;
    let sy = dy * sensitivity + *rem_y;
    let ix = sx.trunc().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    let iy = sy.trunc().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    *rem_x = (sx - ix as f32).clamp(-1.0, 1.0);
    *rem_y = (sy - iy as f32).clamp(-1.0, 1.0);
    (ix, iy)
}

/// Synchronize GPUI window pointer lock with viewer 3D-mouse engagement.
pub fn sync_pointer_lock(lock_active: &mut bool, want_lock: bool, window: &Window) {
    if want_lock && !*lock_active {
        *lock_active = true;
        let mut rem_x = 0.0f32;
        let mut rem_y = 0.0f32;
        window.set_pointer_lock(Some(Box::new(move |dx, dy| {
            let (ix, iy) = scale_relative_delta(
                dx,
                dy,
                relative_mouse_sensitivity(),
                &mut rem_x,
                &mut rem_y,
            );
            if ix != 0 || iy != 0 {
                takeover::viewer_push_mouse_rel(ix, iy);
            }
        })));
    } else if !want_lock && *lock_active {
        *lock_active = false;
        window.set_pointer_lock(None);
    }
}

/// Map a GPUI mouse button to our wire bitmask.
pub fn mouse_button_mask(btn: MouseButton) -> Option<u8> {
    match btn {
        MouseButton::Left => Some(MOUSE_BTN_LEFT),
        MouseButton::Right => Some(MOUSE_BTN_RIGHT),
        MouseButton::Middle => Some(MOUSE_BTN_MIDDLE),
        MouseButton::Navigate(gpui::NavigationDirection::Back) => Some(MOUSE_BTN_X1),
        MouseButton::Navigate(gpui::NavigationDirection::Forward) => Some(MOUSE_BTN_X2),
    }
}

/// Synchronize GPUI window cursor confinement with viewer stream-area lock.
pub fn sync_cursor_clip(
    active: &Cell<Option<Bounds<Pixels>>>,
    target: Option<Bounds<Pixels>>,
    window: &Window,
) {
    if active.get() == target {
        return;
    }
    active.set(target);
    window.set_cursor_clip(target);
}

/// Overlay 100%-size transparent canvas mounted inside the video box so cursor
/// confinement tracks the exact current-frame fitted stream rect (including on
/// window resize and fullscreen transitions, with zero 1-frame lag).
pub fn cursor_clip_guard(
    active: Rc<Cell<Option<Bounds<Pixels>>>>,
    want_clip: bool,
    stream_w: u32,
    stream_h: u32,
) -> AnyElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let target = want_clip
                .then(|| fit_contain_rect(bounds, stream_w, stream_h))
                .flatten();
            sync_cursor_clip(&active, target, window);
        },
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

/// Compute the exact fitted picture rectangle (`Fit::Contain`) inside `bounds`.
/// Returns `None` when `bounds` is empty.
pub fn fit_contain_rect(
    bounds: Bounds<Pixels>,
    stream_w: u32,
    stream_h: u32,
) -> Option<Bounds<Pixels>> {
    let bw = f32::from(bounds.size.width);
    let bh = f32::from(bounds.size.height);
    if bw <= 1.0 || bh <= 1.0 {
        return None;
    }
    let (cw, ch) = if stream_w > 0 && stream_h > 0 {
        let aspect = (stream_w as f32) / (stream_h as f32);
        let box_aspect = bw / bh;
        if box_aspect > aspect {
            (bh * aspect, bh)
        } else {
            (bw, bw / aspect)
        }
    } else {
        (bw, bh)
    };
    let ox = f32::from(bounds.origin.x) + (bw - cw) * 0.5;
    let oy = f32::from(bounds.origin.y) + (bh - ch) * 0.5;
    Some(Bounds::new(
        gpui::point(gpui::px(ox), gpui::px(oy)),
        gpui::size(gpui::px(cw), gpui::px(ch)),
    ))
}

/// Map a point inside `bounds` (the `VideoView` box rendered with `Fit::Contain`)
/// to normalized `(0.0..=1.0, 0.0..=1.0)` coordinates inside the stream picture.
///
/// Snaps the outermost 1-logical-pixel border to exact `0.0` / `1.0` so OS
/// half-open cursor clipping (`right - 1` / `bottom - 1`) still hits the exact
/// remote screen edge for edge-panning games (e.g. Dota 2).
///
/// When `clamp_edges` is `true` (cursor confined to stream area), coordinates
/// slightly outside the rect from subpixel rounding are clamped to `0.0..=1.0`
/// instead of being dropped.
pub fn fit_contain_norm(
    bounds: Bounds<Pixels>,
    stream_w: u32,
    stream_h: u32,
    pos: Point<Pixels>,
    clamp_edges: bool,
) -> Option<(f32, f32)> {
    let rect = fit_contain_rect(bounds, stream_w, stream_h)?;
    let ox = f32::from(rect.origin.x);
    let oy = f32::from(rect.origin.y);
    let cw = f32::from(rect.size.width);
    let ch = f32::from(rect.size.height);
    let px = f32::from(pos.x);
    let py = f32::from(pos.y);
    let raw_rx = (px - ox) / cw;
    let raw_ry = (py - oy) / ch;
    if !clamp_edges && (!(0.0..=1.0).contains(&raw_rx) || !(0.0..=1.0).contains(&raw_ry)) {
        return None;
    }
    let rx = if px <= ox + 0.5 {
        0.0
    } else if px >= ox + cw - 1.0 {
        1.0
    } else {
        raw_rx.clamp(0.0, 1.0)
    };
    let ry = if py <= oy + 0.5 {
        0.0
    } else if py >= oy + ch - 1.0 {
        1.0
    } else {
        raw_ry.clamp(0.0, 1.0)
    };
    Some((rx, ry))
}

/// Returns `true` if the viewer pressed the local capture-release chord
/// (`Shift+Escape` or `Ctrl+Alt+Escape`), pausing remote input without dropping the grant.
pub fn is_release_chord(e: &KeyDownEvent) -> bool {
    let m = &e.keystroke.modifiers;
    let is_esc = e.keystroke.key == "escape"
        || event_code(e.code, &e.keystroke).as_deref() == Some("Escape");
    is_esc && (m.shift || (m.control && m.alt))
}

/// Returns `true` if the viewer pressed `Ctrl+Alt+L` to toggle 3D pointer-lock mouse mode.
pub fn is_toggle_relative_chord(e: &KeyDownEvent) -> bool {
    let m = &e.keystroke.modifiers;
    let is_l = e.keystroke.key.eq_ignore_ascii_case("l")
        || event_code(e.code, &e.keystroke).as_deref() == Some("KeyL");
    is_l && m.control && m.alt && !m.shift && !m.platform
}

/// Returns `true` if the viewer pressed `Ctrl+Alt+C` to toggle cursor confinement to the stream area.
pub fn is_toggle_confine_chord(e: &KeyDownEvent) -> bool {
    let m = &e.keystroke.modifiers;
    let is_c = e.keystroke.key.eq_ignore_ascii_case("c")
        || event_code(e.code, &e.keystroke).as_deref() == Some("KeyC");
    is_c && m.control && m.alt && !m.shift && !m.platform
}

/// Route a focused viewer keyboard press into the core takeover engine.
/// Returns `true` when consumed by takeover.
pub fn handle_viewer_key_down(
    host_uid: Uid,
    e: &KeyDownEvent,
    window: &Window,
    cx: &mut App,
) -> bool {
    let Some(model) = cx.try_global::<Model>().cloned() else {
        return false;
    };
    let (engaged, has_kbm, relative, confine) = {
        let t = model.live.voice.takeover.read(cx);
        (
            t.is_engaged(host_uid),
            t.has_kb_mouse(host_uid),
            t.is_relative_mouse(host_uid),
            t.is_confine_cursor(host_uid),
        )
    };
    if !engaged || !has_kbm {
        return false;
    }
    if is_release_chord(e) {
        window.set_cursor_clip(None);
        window.set_pointer_lock(None);
        takeover::viewer_set_engaged(false, cx);
        return true;
    }
    if is_toggle_relative_chord(e) {
        if relative {
            window.set_pointer_lock(None);
        } else {
            window.set_cursor_clip(None);
        }
        takeover::viewer_set_relative_mouse(!relative, cx);
        return true;
    }
    if is_toggle_confine_chord(e) && !relative {
        if confine {
            window.set_cursor_clip(None);
        }
        takeover::viewer_set_confine_cursor(!confine, cx);
        return true;
    }
    if let Some(code) = event_code(e.code, &e.keystroke) {
        takeover::viewer_push_key(&code, true);
    }
    true
}

/// Invisible 0x0 element mounted while KB+Mouse takeover is engaged so any
/// mouse button release anywhere in (or captured by) the window always clears
/// that button on the remote host, even if the cursor crossed an overlay or
/// left the video bounds while dragging.
pub fn window_mouse_up_guard(host_uid: Uid, active: bool) -> Option<AnyElement> {
    active.then(|| {
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture {
                        handle_viewer_mouse_up(host_uid, e, cx);
                    }
                });
            },
        )
        .absolute()
        .size_0()
        .into_any_element()
    })
}

/// Route focused viewer modifier key transitions (`Shift`, `Ctrl`, `Alt`, `Meta`)
/// into the core takeover engine. GPUI dispatches modifier keys via
/// `ModifiersChangedEvent` rather than `KeyDownEvent` / `KeyUpEvent`.
pub fn handle_viewer_modifiers_changed(
    host_uid: Uid,
    e: &ModifiersChangedEvent,
    cx: &App,
) -> bool {
    let Some(model) = cx.try_global::<Model>() else {
        return false;
    };
    let t = model.live.voice.takeover.read(cx);
    if !t.is_engaged(host_uid) || !t.has_kb_mouse(host_uid) {
        return false;
    }
    if let Some(key) = e.key
        && let Some(code) = code_of(key.code)
    {
        takeover::viewer_push_key(code, key.pressed);
        return true;
    }
    false
}

/// Route a focused viewer keyboard release into the core takeover engine.
pub fn handle_viewer_key_up(host_uid: Uid, e: &KeyUpEvent, cx: &mut App) -> bool {
    let Some(model) = cx.try_global::<Model>().cloned() else {
        return false;
    };
    let t = model.live.voice.takeover.read(cx);
    if !t.is_engaged(host_uid) || !t.has_kb_mouse(host_uid) {
        return false;
    }
    if let Some(code) = event_code(e.code, &e.keystroke) {
        takeover::viewer_push_key(&code, false);
    }
    true
}

/// Route viewer absolute mouse movement when engaged (zero UI notifications).
/// In 3D relative mode, motion deltas come straight from `Window::set_pointer_lock`.
pub fn handle_viewer_mouse_move(
    host_uid: Uid,
    bounds: Bounds<Pixels>,
    stream_w: u32,
    stream_h: u32,
    e: &MouseMoveEvent,
    cx: &App,
) {
    let Some(model) = cx.try_global::<Model>() else {
        return;
    };
    let t = model.live.voice.takeover.read(cx);
    if !t.is_engaged(host_uid) || !t.has_kb_mouse(host_uid) || t.is_relative_mouse(host_uid) {
        return;
    }
    if e.pressed_button.is_none() {
        takeover::viewer_clear_mouse_buttons();
    }
    let clamp_edges = t.is_confine_cursor(host_uid);
    if let Some((nx, ny)) = fit_contain_norm(bounds, stream_w, stream_h, e.position, clamp_edges) {
        takeover::viewer_push_mouse_abs(nx, ny);
    }
}

/// Route viewer mouse button down when engaged. Returns `true` when consumed.
pub fn handle_viewer_mouse_down(
    host_uid: Uid,
    bounds: Bounds<Pixels>,
    stream_w: u32,
    stream_h: u32,
    e: &MouseDownEvent,
    cx: &mut App,
) -> bool {
    let Some(model) = cx.try_global::<Model>().cloned() else {
        return false;
    };
    let (has_kbm, engaged, relative, confine) = {
        let t = model.live.voice.takeover.read(cx);
        (
            t.has_kb_mouse(host_uid),
            t.is_engaged(host_uid),
            t.is_relative_mouse(host_uid),
            t.is_confine_cursor(host_uid),
        )
    };
    if !has_kbm {
        return false;
    }
    if !engaged {
        if e.button == MouseButton::Left {
            takeover::viewer_set_engaged(true, cx);
            return true;
        }
        return false;
    }
    if !relative
        && let Some((nx, ny)) = fit_contain_norm(bounds, stream_w, stream_h, e.position, confine)
    {
        takeover::viewer_push_mouse_abs(nx, ny);
    }
    if let Some(mask) = mouse_button_mask(e.button) {
        takeover::viewer_push_mouse_button(mask, true);
    }
    true
}

/// Route viewer mouse button release when engaged.
pub fn handle_viewer_mouse_up(host_uid: Uid, e: &MouseUpEvent, cx: &App) -> bool {
    let Some(model) = cx.try_global::<Model>() else {
        return false;
    };
    let t = model.live.voice.takeover.read(cx);
    if !t.is_engaged(host_uid) || !t.has_kb_mouse(host_uid) {
        return false;
    }
    if let Some(mask) = mouse_button_mask(e.button) {
        takeover::viewer_push_mouse_button(mask, false);
    }
    true
}

/// Route viewer scroll wheel when engaged.
pub fn handle_viewer_wheel(host_uid: Uid, e: &ScrollEvent, cx: &App) -> bool {
    let Some(model) = cx.try_global::<Model>() else {
        return false;
    };
    let t = model.live.voice.takeover.read(cx);
    if !t.is_engaged(host_uid) || !t.has_kb_mouse(host_uid) {
        return false;
    }
    let (dx, dy) = match e.delta {
        ScrollDelta::Lines(p) => ((p.x * 120.0).round() as i16, (p.y * 120.0).round() as i16),
        ScrollDelta::Pixels(p) => (
            (f32::from(p.x) * 3.0).round() as i16,
            (f32::from(p.y) * 3.0).round() as i16,
        ),
    };
    takeover::viewer_push_wheel(dx, dy);
    true
}

fn describe_requested_caps(name: &str, caps: u32) -> String {
    let wants_kbm = (caps & CAP_KB_MOUSE) != 0;
    let wants_pad = (caps & CAP_GAMEPAD) != 0;
    match (wants_kbm, wants_pad) {
        (true, true) => format!("{name} wants keyboard, mouse & controller access"),
        (false, true) => format!("{name} wants to play with a virtual controller"),
        _ => format!("{name} wants keyboard & mouse control of your stream"),
    }
}

fn format_controller_badge(name: &str, caps: u32, gamepad_slot: u8, paused: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if (caps & CAP_KB_MOUSE) != 0 {
        parts.push("KB+M".to_string());
    }
    if (caps & CAP_GAMEPAD) != 0 {
        if gamepad_slot > 0 {
            parts.push(format!("P{gamepad_slot}"));
        } else {
            parts.push("Gamepad".to_string());
        }
    }
    let caps_tag = if parts.is_empty() {
        String::new()
    } else {
        format!(" · {}", parts.join(" + "))
    };
    if paused {
        format!("{name}{caps_tag} (paused)")
    } else {
        format!("{name}{caps_tag}")
    }
}

/// Host overlay bar rendered at the top of the voice/call stage whenever there
/// are pending takeover requests or active controllers on our stream.
pub fn host_banner(cx: &App) -> Option<AnyElement> {
    let model = cx.try_global::<Model>()?;
    let snap = model.live.voice.takeover.read(cx).state.clone();
    if snap.pending_requests.is_empty() && snap.active_controllers.is_empty() {
        return None;
    }
    let theme = cx.theme();
    let gamepad_ok = snap.gamepad_backend_available;
    let gamepad_missing_tip = snap.gamepad_backend_detail.clone().unwrap_or_else(|| {
        "Virtual controller driver unavailable — install ViGEmBus (Windows) or enable /dev/uinput (Linux)."
            .to_string()
    });
    let mut rows = div()
        .flex()
        .flex_col()
        .gap_1p5()
        .px_4()
        .py_2()
        .bg(theme.color_bg_dark)
        .border_b_1()
        .border_color(theme.color_border_divider);

    let empty_name = SharedString::default();
    for req in snap.pending_requests {
        let uid = req.uid;
        let name = user_name(uid, &empty_name, cx);
        let title = describe_requested_caps(&name, req.requested_caps);
        let warn = snap.host_fullscreen_capture;
        let tip = gamepad_missing_tip.clone();
        let gamepad_btn = if gamepad_ok {
            pill_button(
                ("takeover-allow-pad", uid as u64),
                "Allow Gamepad",
                theme.color_accent,
                theme.color_on_accent,
                cx,
                move |_, _, cx| takeover::host_grant(uid, CAP_GAMEPAD, cx),
            )
            .into_any_element()
        } else {
            div()
                .id(("takeover-allow-pad-disabled", uid as u64))
                .px_2p5()
                .py_1()
                .rounded(theme.radius_sm)
                .bg(theme.color_surface_hover)
                .opacity(0.5)
                .tooltip(title_tooltip(tip))
                .child(
                    Label::new("Gamepad unavailable")
                        .size(12.)
                        .weight(600.)
                        .color(theme.color_text_muted)
                        .nowrap(),
                )
                .into_any_element()
        };

        rows = rows.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap_3()
                .rounded(theme.radius_md)
                .border_1()
                .border_color(theme.color_accent.opacity(0.4))
                .bg(theme.color_accent.opacity(0.1))
                .px_3()
                .py_2()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            Label::new(title)
                                .size(13.)
                                .weight(600.)
                                .color(theme.color_text_bright),
                        )
                        .when(warn, |this| {
                            this.child(
                                Label::new(
                                    "Full screen shared — KB + Mouse lets them interact with any visible window.",
                                )
                                .size(11.)
                                .color(theme.color_warning),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_1p5()
                        .child(gamepad_btn)
                        .child(pill_button(
                            ("takeover-allow-kbm", uid as u64),
                            "Allow KB + Mouse",
                            theme.color_accent,
                            theme.color_on_accent,
                            cx,
                            move |_, _, cx| takeover::host_grant(uid, CAP_KB_MOUSE, cx),
                        ))
                        .when(gamepad_ok, |this| {
                            this.child(pill_button(
                                ("takeover-allow-both", uid as u64),
                                "Allow Both",
                                theme.color_bg_tertiary,
                                theme.color_text_bright,
                                cx,
                                move |_, _, cx| {
                                    takeover::host_grant(uid, CAP_KB_MOUSE | CAP_GAMEPAD, cx)
                                },
                            ))
                        })
                        .child(pill_button(
                            ("takeover-deny", uid as u64),
                            "Decline",
                            theme.color_surface_hover,
                            theme.color_text_secondary,
                            cx,
                            move |_, _, cx| takeover::host_deny(uid, cx),
                        )),
                ),
        );
    }

    if !snap.active_controllers.is_empty() {
        let count = snap.active_controllers.len();
        let mut names = div().flex().items_center().flex_wrap().gap_1p5();
        for ctrl in snap.active_controllers {
            let uid = ctrl.uid;
            let name = user_name(uid, &empty_name, cx);
            let tag = format_controller_badge(&name, ctrl.caps, ctrl.gamepad_slot, ctrl.paused);
            names = names.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .rounded(theme.radius_md)
                    .border_1()
                    .border_color(theme.color_border)
                    .bg(theme.color_bg_light)
                    .px_2()
                    .py_0p5()
                    .child(
                        Label::new(tag)
                            .size(11.5)
                            .weight(500.)
                            .color(theme.color_text_bright),
                    )
                    .child(
                        div()
                            .id(("takeover-revoke-one", uid as u64))
                            .cursor_pointer()
                            .px_1()
                            .rounded(theme.radius_sm)
                            .hover(|st| st.bg(theme.color_error.opacity(0.2)))
                            .on_click(move |_: &ClickEvent, _, cx| takeover::host_revoke(uid, cx))
                            .child(Label::new("×").size(12.).weight(600.).color(theme.color_error)),
                    ),
            );
        }
        rows = rows.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .rounded(theme.radius_md)
                .border_1()
                .border_color(theme.color_error.opacity(0.35))
                .bg(theme.color_error.opacity(0.1))
                .px_3()
                .py_1p5()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Label::new(if count == 1 {
                                "Remote control active:"
                            } else {
                                "Remote controllers active:"
                            })
                            .size(12.)
                            .weight(600.)
                            .color(theme.color_text_bright),
                        )
                        .child(names),
                )
                .child(pill_button(
                    "takeover-revoke-all",
                    "Stop all",
                    theme.color_error,
                    theme.color_on_accent,
                    cx,
                    |_, _, cx| takeover::host_revoke_all(cx),
                )),
        );
        if snap.host_uipi_blocked {
            rows = rows.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(theme.radius_md)
                    .border_1()
                    .border_color(theme.color_warning.opacity(0.45))
                    .bg(theme.color_warning.opacity(0.12))
                    .px_3()
                    .py_1p5()
                    .child(
                        Label::new(
                            "Elevated app focused — Windows blocks remote KB/Mouse input to apps running as Administrator. Run the game normally or restart Decibell as Administrator.",
                        )
                        .size(12.)
                        .weight(500.)
                        .color(theme.color_warning),
                    ),
            );
        }
    }

    Some(rows.into_any_element())
}

/// Width of the compact 3D mouse sensitivity stepper rendered inside a bottom dock island.
pub const DOCK_SENS_WIDTH: f32 = 104.;

/// Resolved viewer remote-control UI state for a focused stream.
#[derive(Clone)]
pub struct ViewerDockTakeover {
    pub host_uid: Uid,
    pub host_name: SharedString,
    pub mode: ViewerTakeoverMode,
    pub relative_sensitivity: f32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ViewerTakeoverMode {
    Hidden,
    Available { friends_blocked: bool },
    Pending,
    Granted {
        has_kbm: bool,
        relative_mouse: bool,
        confine_cursor: bool,
    },
}

/// Resolve the viewer's remote-control dock state for `host_uid`.
pub fn viewer_dock_state(host_uid: Option<Uid>, cx: &App) -> Option<ViewerDockTakeover> {
    let host_uid = host_uid?;
    let model = cx.try_global::<Model>()?;
    let me = model.auth.read(cx).uid;
    if host_uid == me {
        return None;
    }
    let (connected, in_call) = {
        let s = model.live.voice.session.read(cx);
        (s.connected(), s.call_peer.is_some())
    };
    let info = model
        .live
        .voice
        .streams
        .read(cx)
        .session(connected.as_ref(), in_call)
        .into_iter()
        .find(|s| s.owner_uid == host_uid);
    let server = connected.as_ref().map(|k| k.0);
    let owner_name = info
        .as_ref()
        .map(|i| user_name(host_uid, &i.owner_name, cx))
        .unwrap_or_else(|| user_name(host_uid, &SharedString::default(), cx));
    let host_name = display_name(server, host_uid, &owner_name, cx);
    let t = model.live.voice.takeover.read(cx);
    let relative_sensitivity = t.relative_sensitivity;

    let mode = if let Some(grant) = t.viewer_grant().filter(|g| g.host_uid == host_uid) {
        ViewerTakeoverMode::Granted {
            has_kbm: (grant.caps & CAP_KB_MOUSE) != 0,
            relative_mouse: grant.relative_mouse,
            confine_cursor: grant.confine_cursor,
        }
    } else if t.viewer_pending_host_uid() == Some(host_uid) {
        ViewerTakeoverMode::Pending
    } else if let Some(info) = info
        && info.takeover_enabled
    {
        let friends_blocked =
            info.takeover_friends_only && !model.live.friends.read(cx).is_friend(host_uid);
        ViewerTakeoverMode::Available { friends_blocked }
    } else {
        ViewerTakeoverMode::Hidden
    };

    Some(ViewerDockTakeover {
        host_uid,
        host_name,
        mode,
        relative_sensitivity,
    })
}

/// Inert dimmed 40×40 dock button shown when a streamer only allows takeover from friends.
pub fn dock_inert_button(
    id: &'static str,
    title: SharedString,
    icon: IconName,
    over_video: bool,
    cx: &App,
) -> impl IntoElement + use<> {
    let (bg, _, fg, _) = tone_colors(Tone::Soft, over_video, cx);
    div()
        .id(id)
        .flex()
        .flex_none()
        .size_10()
        .items_center()
        .justify_center()
        .rounded(cx.theme().radius_md)
        .bg(bg)
        .opacity(0.45)
        .tooltip(title_tooltip(title))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(Icon::new(icon).size(px(18.)).color(fg))
}

/// Compact 3D mouse sensitivity stepper (`−  1.00×  +`) styled to sit inside a bottom dock island.
pub fn dock_sensitivity_stepper(
    id_prefix: &'static str,
    sens: f32,
    over_video: bool,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let (bg, hover_bg, fg_muted, fg_bright) = if over_video {
        (white(0.08), white(0.16), white(0.8), white(1.))
    } else {
        (
            theme.color_surface_hover,
            theme.color_surface_active,
            theme.color_text_secondary,
            theme.color_text_bright,
        )
    };
    let label = SharedString::from(format!("{sens:.2}×"));
    let prefix = gpui::ElementId::from(id_prefix);
    div()
        .id((prefix.clone(), "sens"))
        .flex()
        .flex_none()
        .h_10()
        .w(px(DOCK_SENS_WIDTH))
        .items_center()
        .justify_between()
        .rounded(theme.radius_md)
        .bg(bg)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .id((prefix.clone(), "sens-down"))
                .h_full()
                .w(px(28.))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .rounded_l(theme.radius_md)
                .hover(move |st| st.bg(hover_bg))
                .cursor_pointer()
                .tooltip(title_tooltip("Decrease 3D mouse sensitivity"))
                .on_click(move |_: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    set_relative_mouse_sensitivity(step_sensitivity(sens, -1), cx);
                })
                .child(Label::new("−").size(14.).weight(600.).color(fg_muted).nowrap()),
        )
        .child(
            div()
                .id((prefix.clone(), "sens-reset"))
                .h_full()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .hover(move |st| st.bg(hover_bg))
                .cursor_pointer()
                .tooltip(title_tooltip("3D mouse sensitivity (click to reset to 1.00×)"))
                .on_click(|_: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    set_relative_mouse_sensitivity(1.0, cx);
                })
                .child(Label::new(label).size(12.).weight(600.).color(fg_bright).nowrap()),
        )
        .child(
            div()
                .id((prefix, "sens-up"))
                .h_full()
                .w(px(28.))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .rounded_r(theme.radius_md)
                .hover(move |st| st.bg(hover_bg))
                .cursor_pointer()
                .tooltip(title_tooltip("Increase 3D mouse sensitivity"))
                .on_click(move |_: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    set_relative_mouse_sensitivity(step_sensitivity(sens, 1), cx);
                })
                .child(Label::new("+").size(14.).weight(600.).color(fg_muted).nowrap()),
        )
}

/// Viewer overlay control buttons (placed in `CallStage` top-right controls).
pub fn viewer_action_button(
    host_uid: Uid,
    host_label: &str,
    takeover_enabled: bool,
    takeover_friends_only: bool,
    is_own_stream: bool,
    cx: &App,
) -> Option<AnyElement> {
    if is_own_stream {
        return None;
    }
    let model = cx.try_global::<Model>()?;
    let t = model.live.voice.takeover.read(cx);
    let theme = cx.theme();

    if let Some(grant) = t.viewer_grant().filter(|g| g.host_uid == host_uid) {
        let has_kbm = (grant.caps & CAP_KB_MOUSE) != 0;
        let relative = grant.relative_mouse;
        let confine = grant.confine_cursor;
        let sens = t.relative_sensitivity;
        return Some(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .when(has_kbm && relative, |this| {
                    let label = SharedString::from(format!("{sens:.2}×"));
                    this.child(
                        div()
                            .id("takeover-viewer-3d-sens")
                            .h_8()
                            .flex()
                            .items_center()
                            .rounded(theme.radius_md)
                            .bg(black(0.65))
                            .border_1()
                            .border_color(white(0.2))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                div()
                                    .id("takeover-viewer-3d-sens-down")
                                    .h_full()
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .rounded_l(theme.radius_md)
                                    .hover(|st| st.bg(white(0.12)))
                                    .cursor_pointer()
                                    .tooltip(title_tooltip("Decrease 3D mouse sensitivity"))
                                    .on_click(move |_: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        set_relative_mouse_sensitivity(step_sensitivity(sens, -1), cx);
                                    })
                                    .child(Label::new("−").size(13.).weight(600.).color(white(0.9)).nowrap()),
                            )
                            .child(
                                div()
                                    .id("takeover-viewer-3d-sens-reset")
                                    .h_full()
                                    .px_1p5()
                                    .flex()
                                    .items_center()
                                    .hover(|st| st.bg(white(0.12)))
                                    .cursor_pointer()
                                    .tooltip(title_tooltip("3D mouse sensitivity (click to reset to 1.00×)"))
                                    .on_click(|_: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        set_relative_mouse_sensitivity(1.0, cx);
                                    })
                                    .child(Label::new(label).size(12.).weight(600.).color(white(0.95)).nowrap()),
                            )
                            .child(
                                div()
                                    .id("takeover-viewer-3d-sens-up")
                                    .h_full()
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .rounded_r(theme.radius_md)
                                    .hover(|st| st.bg(white(0.12)))
                                    .cursor_pointer()
                                    .tooltip(title_tooltip("Increase 3D mouse sensitivity"))
                                    .on_click(move |_: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        set_relative_mouse_sensitivity(step_sensitivity(sens, 1), cx);
                                    })
                                    .child(Label::new("+").size(13.).weight(600.).color(white(0.9)).nowrap()),
                            ),
                    )
                })
                .when(has_kbm && !relative, |this| {
                    this.child(
                        div()
                            .id("takeover-viewer-cursor-confine")
                            .h_8()
                            .px_2p5()
                            .flex()
                            .items_center()
                            .rounded(theme.radius_md)
                            .bg(if confine { theme.color_accent } else { black(0.65) })
                            .border_1()
                            .border_color(if confine {
                                theme.color_accent
                            } else {
                                white(0.2)
                            })
                            .hover(|st| st.opacity(0.9))
                            .cursor_pointer()
                            .tooltip(title_tooltip(if confine {
                                "Allow cursor to leave stream area (Ctrl+Alt+C)"
                            } else {
                                "Keep cursor inside stream area for edge-panning games (Ctrl+Alt+C)"
                            }))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                if confine {
                                    window.set_cursor_clip(None);
                                    takeover::viewer_set_confine_cursor(false, cx);
                                } else {
                                    takeover::viewer_set_confine_cursor(true, cx);
                                    takeover::viewer_set_engaged(true, cx);
                                }
                            })
                            .child(
                                Label::new(if confine { "Cursor Locked" } else { "Lock Cursor" })
                                    .size(12.)
                                    .weight(600.)
                                    .color(if confine {
                                        theme.color_on_accent
                                    } else {
                                        white(0.95)
                                    })
                                    .nowrap(),
                            ),
                    )
                })
                .when(has_kbm, |this| {
                    this.child(
                        div()
                            .id("takeover-viewer-mouse-mode")
                            .h_8()
                            .px_2p5()
                            .flex()
                            .items_center()
                            .rounded(theme.radius_md)
                            .bg(if relative { theme.color_accent } else { black(0.65) })
                            .border_1()
                            .border_color(if relative {
                                theme.color_accent
                            } else {
                                white(0.2)
                            })
                            .hover(|st| st.opacity(0.9))
                            .cursor_pointer()
                            .tooltip(title_tooltip(if relative {
                                "Switch back to normal cursor mode (Ctrl+Alt+L)"
                            } else {
                                "Lock pointer for 3D / first-person games (Ctrl+Alt+L)"
                            }))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                if relative {
                                    window.set_pointer_lock(None);
                                    takeover::viewer_set_relative_mouse(false, cx);
                                } else {
                                    window.set_cursor_clip(None);
                                    takeover::viewer_set_relative_mouse(true, cx);
                                    takeover::viewer_set_engaged(true, cx);
                                }
                            })
                            .child(
                                Label::new(if relative { "3D Locked" } else { "3D Mouse" })
                                    .size(12.)
                                    .weight(600.)
                                    .color(if relative {
                                        theme.color_on_accent
                                    } else {
                                        white(0.95)
                                    })
                                    .nowrap(),
                            ),
                    )
                })
                .child(
                    div()
                        .id("takeover-viewer-release")
                        .h_8()
                        .px_2p5()
                        .flex()
                        .items_center()
                        .rounded(theme.radius_md)
                        .bg(theme.color_error)
                        .hover(|st| st.opacity(0.9))
                        .cursor_pointer()
                        .tooltip(title_tooltip("Release remote control"))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(|_: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            window.set_cursor_clip(None);
                            window.set_pointer_lock(None);
                            takeover::viewer_release(cx);
                        })
                        .child(
                            Label::new("Release control")
                                .size(12.)
                                .weight(600.)
                                .color(white(1.))
                                .nowrap(),
                        ),
                )
                .into_any_element(),
        );
    }

    if t.viewer_pending_host_uid() == Some(host_uid) {
        return Some(
            div()
                .id("takeover-viewer-cancel")
                .h_8()
                .px_2p5()
                .flex()
                .items_center()
                .rounded(theme.radius_md)
                .bg(black(0.65))
                .border_1()
                .border_color(white(0.2))
                .hover(|st| st.bg(black(0.85)))
                .cursor_pointer()
                .tooltip(title_tooltip("Cancel control request"))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    takeover::viewer_release(cx);
                })
                .child(
                    Label::new("Requesting… (Cancel)")
                        .size(12.)
                        .weight(500.)
                        .color(white(0.9))
                        .nowrap(),
                )
                .into_any_element(),
        );
    }

    if !takeover_enabled {
        return None;
    }

    let friends_blocked = takeover_friends_only && !model.live.friends.read(cx).is_friend(host_uid);
    if friends_blocked {
        let tip = format!("{host_label} only accepts takeover requests from friends.");
        return Some(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .id("takeover-viewer-request-pad-disabled")
                        .h_8()
                        .px_2p5()
                        .flex()
                        .items_center()
                        .rounded(theme.radius_md)
                        .bg(black(0.45))
                        .border_1()
                        .border_color(white(0.12))
                        .opacity(0.6)
                        .tooltip(title_tooltip(tip.clone()))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            Label::new("Gamepad")
                                .size(12.)
                                .weight(600.)
                                .color(white(0.5))
                                .nowrap(),
                        ),
                )
                .child(
                    div()
                        .id("takeover-viewer-request-disabled")
                        .h_8()
                        .px_2p5()
                        .flex()
                        .items_center()
                        .rounded(theme.radius_md)
                        .bg(black(0.45))
                        .border_1()
                        .border_color(white(0.12))
                        .opacity(0.6)
                        .tooltip(title_tooltip(tip))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            Label::new("Take over")
                                .size(12.)
                                .weight(600.)
                                .color(white(0.5))
                                .nowrap(),
                        ),
                )
                .into_any_element(),
        );
    }

    Some(
        div()
            .flex()
            .items_center()
            .gap_1p5()
            .child(
                div()
                    .id("takeover-viewer-request-pad")
                    .h_8()
                    .px_2p5()
                    .flex()
                    .items_center()
                    .rounded(theme.radius_md)
                    .bg(black(0.65))
                    .border_1()
                    .border_color(white(0.2))
                    .hover(|st| st.bg(black(0.85)))
                    .cursor_pointer()
                    .tooltip(title_tooltip("Request virtual controller access (co-op)"))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        takeover::viewer_request(host_uid, CAP_GAMEPAD, cx);
                    })
                    .child(
                        Label::new("Gamepad")
                            .size(12.)
                            .weight(600.)
                            .color(white(0.95))
                            .nowrap(),
                    ),
            )
            .child(
                div()
                    .id("takeover-viewer-request")
                    .h_8()
                    .px_2p5()
                    .flex()
                    .items_center()
                    .rounded(theme.radius_md)
                    .bg(theme.color_accent)
                    .hover(|st| st.bg(theme.color_accent_hover))
                    .cursor_pointer()
                    .tooltip(title_tooltip(
                        "Request keyboard, mouse & controller access (host chooses what to allow)",
                    ))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        takeover::viewer_request(host_uid, CAP_KB_MOUSE | CAP_GAMEPAD, cx);
                    })
                    .child(
                        Label::new("Take over")
                            .size(12.)
                            .weight(600.)
                            .color(theme.color_on_accent)
                            .nowrap(),
                    ),
            )
            .into_any_element(),
    )
}

/// Slim top-center status chip shown over the video while controlling a stream.
pub fn viewer_status_chip(host_uid: Uid, host_label: &str, cx: &App) -> Option<AnyElement> {
    let model = cx.try_global::<Model>()?;
    let grant = model.live.voice.takeover.read(cx).viewer_grant()?.clone();
    if grant.host_uid != host_uid {
        return None;
    }
    let theme = cx.theme();
    let has_kbm = (grant.caps & CAP_KB_MOUSE) != 0;
    let has_pad = (grant.caps & CAP_GAMEPAD) != 0;
    let pad_tag = if has_pad {
        if grant.gamepad_slot > 0 {
            format!("P{} Gamepad", grant.gamepad_slot)
        } else {
            "Gamepad".to_string()
        }
    } else {
        String::new()
    };

    let (text, dot_color, border_color) = if grant.paused {
        (
            "Paused — waiting for host's game window".to_string(),
            theme.color_warning,
            theme.color_warning.opacity(0.45),
        )
    } else if has_kbm && grant.uipi_blocked {
        let msg = if has_pad {
            format!("{pad_tag} active · KB/Mouse blocked by Administrator window on host")
        } else {
            "KB/Mouse blocked — host's focused app is running as Administrator".to_string()
        };
        (msg, theme.color_warning, theme.color_warning.opacity(0.55))
    } else if !has_kbm && has_pad {
        (
            format!("{pad_tag} active on {host_label}"),
            theme.color_accent,
            theme.color_accent.opacity(0.45),
        )
    } else if grant.engaged {
        if grant.relative_mouse {
            let prefix = if has_pad {
                format!("{pad_tag} + 3D Mouse Locked on {host_label}")
            } else {
                format!("3D Mouse Locked on {host_label}")
            };
            (
                format!("{prefix} — Shift+Esc to unlock · Ctrl+Alt+L for cursor"),
                theme.color_accent,
                theme.color_accent.opacity(0.55),
            )
        } else {
            let prefix = if has_pad {
                format!("Controlling {host_label} ({pad_tag} + KB/Mouse)")
            } else {
                format!("Controlling {host_label}")
            };
            let hint = if grant.confine_cursor {
                "Shift+Esc to free cursor · Ctrl+Alt+L for 3D mouse"
            } else {
                "Shift+Esc to pause · Ctrl+Alt+L for 3D mouse"
            };
            (format!("{prefix} — {hint}"), theme.color_accent, theme.color_accent.opacity(0.45))
        }
    } else if has_pad {
        (
            format!("{pad_tag} active — click video to resume KB/Mouse"),
            theme.color_text_secondary,
            crate::scrim::hud_border(),
        )
    } else {
        (
            "Control paused — click video to resume".to_string(),
            theme.color_text_muted,
            crate::scrim::hud_border(),
        )
    };
    Some(
        div()
            .absolute()
            .top_3()
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(28.))
                    .px_2p5()
                    .rounded(px(7.))
                    .bg(crate::scrim::hud_bg())
                    .border_1()
                    .border_color(border_color)
                    .shadow(theme.shadow_float.clone())
                    .child(div().size(px(6.)).flex_none().rounded_full().bg(dot_color))
                    .child(Label::new(text).size(11.5).weight(500.).color(theme.color_text_bright).nowrap()),
            )
            .into_any_element(),
    )
}

fn pill_button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    bg: gpui::Hsla,
    fg: gpui::Hsla,
    cx: &App,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let radius = cx.theme().radius_sm;
    div()
        .id(id)
        .px_2p5()
        .py_1()
        .rounded(radius)
        .bg(bg)
        .hover(|st| st.opacity(0.88))
        .cursor_pointer()
        .on_click(on_click)
        .child(Label::new(label).size(12.).weight(600.).color(fg).nowrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px, size};

    #[test]
    fn fit_contain_norm_maps_letterboxed_video() {
        // 16:9 stream inside a wider 2000x1000 container → pillarboxed
        // content width = 1000 * 16/9 = 1777.78, ox = (2000 - 1777.78)/2 = 111.11
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(2000.), px(1000.)));
        assert_eq!(fit_contain_norm(bounds, 1920, 1080, point(px(50.), px(500.)), false), None);
        let (nx, ny) = fit_contain_norm(bounds, 1920, 1080, point(px(1000.), px(500.)), false).unwrap();
        assert!((nx - 0.5).abs() < 1e-4);
        assert!((ny - 0.5).abs() < 1e-4);
    }

    #[test]
    fn fit_contain_norm_snaps_and_clamps_edges_for_edge_panning() {
        let bounds = Bounds::new(point(px(100.), px(50.)), size(px(960.), px(540.)));
        // Half-open right/bottom pixel (origin + size - 1px) snaps to exact 1.0
        let (nx, ny) = fit_contain_norm(bounds, 1920, 1080, point(px(1059.), px(589.)), true).unwrap();
        assert_eq!(nx, 1.0);
        assert_eq!(ny, 1.0);
        // Top-left edge snaps to exact 0.0
        let (nx, ny) = fit_contain_norm(bounds, 1920, 1080, point(px(100.), px(50.)), true).unwrap();
        assert_eq!(nx, 0.0);
        assert_eq!(ny, 0.0);
        // Subpixel overshoot while confined clamps cleanly instead of returning None
        let (nx, ny) = fit_contain_norm(bounds, 1920, 1080, point(px(99.5), px(590.5)), true).unwrap();
        assert_eq!(nx, 0.0);
        assert_eq!(ny, 1.0);
    }

    #[test]
    fn controller_badge_formats_slots_and_kbm() {
        assert_eq!(
            format_controller_badge("Alice", CAP_GAMEPAD, 2, false),
            "Alice · P2"
        );
        assert_eq!(
            format_controller_badge("Bob", CAP_KB_MOUSE | CAP_GAMEPAD, 1, true),
            "Bob · KB+M + P1 (paused)"
        );
        assert_eq!(
            format_controller_badge("Cara", CAP_KB_MOUSE, 0, false),
            "Cara · KB+M"
        );
    }

    #[test]
    fn scale_relative_delta_carries_fractional_remainders_without_drift() {
        let (mut rx, mut ry) = (0.0f32, 0.0f32);
        // Sub-pixel Wayland deltas (0.35 each) accumulate into exact integer ticks.
        let mut total_x = 0i32;
        for _ in 0..10 {
            let (ix, iy) = scale_relative_delta(0.35, -0.35, 1.0, &mut rx, &mut ry);
            total_x += ix as i32;
            assert_eq!(iy, -ix);
        }
        assert_eq!(total_x, 3); // 10 * 0.35 = 3.5 -> 3 emitted, 0.5 remaining

        // 0.5× sensitivity over 4 raw +1 counts emits exact +2.
        let (mut rx2, mut ry2) = (0.0f32, 0.0f32);
        let mut sum = 0i32;
        for _ in 0..4 {
            let (ix, _) = scale_relative_delta(1.0, 0.0, 0.5, &mut rx2, &mut ry2);
            sum += ix as i32;
        }
        assert_eq!(sum, 2);
        assert!(rx2.abs() < 1e-6);

        // Step sensitivity clamps cleanly at both ends.
        assert_eq!(step_sensitivity(1.0, -1), 0.85);
        assert_eq!(step_sensitivity(1.0, 1), 1.25);
        assert_eq!(step_sensitivity(0.2, -5), 0.2);
        assert_eq!(step_sensitivity(3.0, 5), 3.0);
    }
}
