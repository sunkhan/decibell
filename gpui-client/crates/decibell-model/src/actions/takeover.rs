//! Remote game takeover actions (host + viewer).

use decibell_core::api::takeover as core_takeover;
use gpui::App;

use crate::Model;
use crate::ids::Uid;

pub use decibell_core::remote_input::{CAP_GAMEPAD, CAP_KB_MOUSE, CAP_SYS_SHORTCUTS};
pub use decibell_core::remote_input::protocol::{
    MOUSE_BTN_LEFT, MOUSE_BTN_MIDDLE, MOUSE_BTN_RIGHT, MOUSE_BTN_X1, MOUSE_BTN_X2,
};

fn model(cx: &App) -> Option<Model> {
    cx.try_global::<Model>().cloned()
}

fn apply_snapshot(snap: decibell_core::remote_input::TakeoverSnapshot, cx: &mut App) {
    if let Some(m) = model(cx) {
        m.live.voice.takeover.update(cx, |t, cx| t.set(snap, cx));
    }
}

pub fn set_host_enabled(enabled: bool, cx: &mut App) {
    match core_takeover::set_host_enabled(enabled) {
        Ok(snap) => apply_snapshot(snap, cx),
        Err(e) => {
            if let Some(m) = model(cx) {
                m.toasts.update(cx, |t, cx| {
                    t.warning("Remote control unavailable", Some(e.to_string().into()), cx)
                });
            }
        }
    }
}

pub fn set_host_friends_only(friends_only: bool, cx: &mut App) {
    apply_snapshot(core_takeover::set_host_friends_only(friends_only), cx);
}

pub fn host_grant(viewer_uid: Uid, caps: u32, cx: &mut App) {
    match core_takeover::host_grant(viewer_uid, caps) {
        Ok(snap) => apply_snapshot(snap, cx),
        Err(e) => {
            if let Some(m) = model(cx) {
                m.toasts.update(cx, |t, cx| {
                    t.warning("Could not grant control", Some(e.to_string().into()), cx)
                });
            }
        }
    }
}

pub fn host_deny(viewer_uid: Uid, cx: &mut App) {
    apply_snapshot(core_takeover::host_deny(viewer_uid), cx);
}

pub fn host_revoke(viewer_uid: Uid, cx: &mut App) {
    apply_snapshot(core_takeover::host_revoke(viewer_uid), cx);
}

pub fn host_revoke_all(cx: &mut App) {
    apply_snapshot(core_takeover::host_revoke_all(), cx);
}

pub fn viewer_request(host_uid: Uid, caps: u32, cx: &mut App) {
    apply_snapshot(core_takeover::viewer_request(host_uid, caps), cx);
}

pub fn viewer_release(cx: &mut App) {
    apply_snapshot(core_takeover::viewer_release(), cx);
}

/// Release an active takeover grant or cancel a pending request if it belongs to `host_uid`.
pub fn viewer_release_if_host(host_uid: Uid, cx: &mut App) {
    let Some(m) = model(cx) else { return };
    let matches = {
        let t = m.live.voice.takeover.read(cx);
        t.is_controlling(host_uid) || t.viewer_pending_host_uid() == Some(host_uid)
    };
    if matches {
        viewer_release(cx);
    }
}

pub fn viewer_set_engaged(engaged: bool, cx: &mut App) {
    apply_snapshot(core_takeover::viewer_set_engaged(engaged), cx);
}

pub fn viewer_set_relative_mouse(relative: bool, cx: &mut App) {
    apply_snapshot(core_takeover::viewer_set_relative_mouse(relative), cx);
}

pub fn viewer_set_confine_cursor(confine: bool, cx: &mut App) {
    apply_snapshot(core_takeover::viewer_set_confine_cursor(confine), cx);
}

pub fn reprobe_gamepad_backend(cx: &mut App) {
    apply_snapshot(core_takeover::reprobe_gamepad_backend(), cx);
}

pub fn viewer_push_key(dom_code: &str, pressed: bool) {
    core_takeover::viewer_push_key(dom_code, pressed);
}

pub fn viewer_push_mouse_abs(nx: f32, ny: f32) {
    core_takeover::viewer_push_mouse_abs(nx, ny);
}

pub fn viewer_push_mouse_rel(dx: i16, dy: i16) {
    core_takeover::viewer_push_mouse_rel(dx, dy);
}

pub fn viewer_push_mouse_button(button_mask: u8, pressed: bool) {
    core_takeover::viewer_push_mouse_button(button_mask, pressed);
}

pub fn viewer_clear_mouse_buttons() {
    core_takeover::viewer_clear_mouse_buttons();
}

pub fn viewer_push_wheel(dx: i16, dy: i16) {
    core_takeover::viewer_push_wheel(dx, dy);
}
