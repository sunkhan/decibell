//! Remote game takeover state (`TakeoverSnapshot` mirrored from `decibell-core`).

use decibell_core::remote_input::{
    self, ActiveControllerView, PendingRequestView, TakeoverSnapshot, ViewerGrantView,
};
use gpui::Context;

use crate::ids::Uid;

pub struct Takeover {
    pub state: TakeoverSnapshot,
    /// Local viewer 3D (relative) mouse sensitivity multiplier (`0.2..=3.0`, default `1.0`).
    pub relative_sensitivity: f32,
}

impl Default for Takeover {
    fn default() -> Self {
        Self {
            state: remote_input::snapshot(),
            relative_sensitivity: 1.0,
        }
    }
}

impl Takeover {
    pub fn set(&mut self, next: TakeoverSnapshot, cx: &mut Context<Self>) {
        self.state = next;
        cx.notify();
    }

    pub fn set_relative_sensitivity(&mut self, value: f32, cx: &mut Context<Self>) {
        let clamped = value.clamp(0.2, 3.0);
        if (self.relative_sensitivity - clamped).abs() > f32::EPSILON {
            self.relative_sensitivity = clamped;
            cx.notify();
        }
    }

    pub fn host_supported(&self) -> bool {
        self.state.host_supported
    }

    pub fn is_x11_host_unsupported(&self) -> bool {
        !self.state.host_supported
            && self.state.host_unsupported_reason.as_deref() == Some("x11")
    }

    pub fn host_enabled(&self) -> bool {
        self.state.host_enabled
    }

    pub fn host_friends_only(&self) -> bool {
        self.state.host_friends_only
    }

    pub fn gamepad_backend_available(&self) -> bool {
        self.state.gamepad_backend_available
    }

    pub fn gamepad_backend_detail(&self) -> Option<&str> {
        self.state.gamepad_backend_detail.as_deref()
    }

    pub fn pending_requests(&self) -> &[PendingRequestView] {
        &self.state.pending_requests
    }

    pub fn active_controllers(&self) -> &[ActiveControllerView] {
        &self.state.active_controllers
    }

    pub fn viewer_grant(&self) -> Option<&ViewerGrantView> {
        self.state.viewer_grant.as_ref()
    }

    pub fn viewer_pending_host_uid(&self) -> Option<Uid> {
        self.state.viewer_pending_host_uid
    }

    pub fn is_controlling(&self, host_uid: Uid) -> bool {
        self.state
            .viewer_grant
            .as_ref()
            .is_some_and(|g| g.host_uid == host_uid)
    }

    pub fn is_engaged(&self, host_uid: Uid) -> bool {
        self.state
            .viewer_grant
            .as_ref()
            .is_some_and(|g| g.host_uid == host_uid && g.engaged)
    }

    pub fn has_kb_mouse(&self, host_uid: Uid) -> bool {
        self.state
            .viewer_grant
            .as_ref()
            .is_some_and(|g| g.host_uid == host_uid && (g.caps & remote_input::CAP_KB_MOUSE) != 0)
    }

    pub fn has_gamepad(&self, host_uid: Uid) -> bool {
        self.state
            .viewer_grant
            .as_ref()
            .is_some_and(|g| g.host_uid == host_uid && (g.caps & remote_input::CAP_GAMEPAD) != 0)
    }

    pub fn is_relative_mouse(&self, host_uid: Uid) -> bool {
        self.state
            .viewer_grant
            .as_ref()
            .is_some_and(|g| g.host_uid == host_uid && g.relative_mouse)
    }

    pub fn is_confine_cursor(&self, host_uid: Uid) -> bool {
        self.state
            .viewer_grant
            .as_ref()
            .is_some_and(|g| g.host_uid == host_uid && g.confine_cursor)
    }
}
