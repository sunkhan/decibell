//! Pinned click-through Stream HUD overlay window and shared stream-watch helpers.
//!
//! Shares Decibell's existing `VideoHub` decoder so watching a stream inside the overlay costs
//! zero extra decoder threads when the stream is already open in the main client, and drops its
//! `Viewer` immediately when hidden, closed, stopped, or deselected.

use decibell_core::config::OverlaySettings;
use decibell_model::ids::Uid;
use decibell_model::live::voice::streams::StreamInfo;
use decibell_model::{Model, actions};
use decibell_ui::{ActiveTheme as _, Icon, IconName, Label};
use decibell_video::{Fit, VideoHub, VideoView, Viewer};
use gpui::{
    App, Context, Entity, IntoElement, Pixels, Render, SharedString, Size, Subscription, Window,
    div, prelude::*, px, size,
};

use crate::state::OverlayRuntimeState;

/// Computes the exact window size for the pinned Stream HUD from clamped overlay settings.
pub fn estimate_stream_hud_size(settings: &OverlaySettings) -> Size<Pixels> {
    let s = settings.clamped();
    size(px(s.stream.width.round()), px(s.stream.height.round()))
}

/// Lists all currently live streams in the active voice channel or DM call.
pub(crate) fn session_streams(model: &Model, cx: &App) -> Vec<StreamInfo> {
    let (connected, in_call) = {
        let s = model.live.voice.session.read(cx);
        (s.connected(), s.call_peer.is_some())
    };
    if connected.is_none() && !in_call {
        return Vec::new();
    }
    model
        .live
        .voice
        .streams
        .read(cx)
        .session(connected.as_ref(), in_call)
}

/// Subscribes to `uid`'s stream for overlay viewing, stopping the previous overlay-only watch
/// if switching streams.
pub(crate) fn start_overlay_watch(uid: Uid, runtime: &Entity<OverlayRuntimeState>, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else {
        return;
    };
    let in_call = model.live.voice.session.read(cx).call_peer.is_some();
    let old = runtime.read(cx).watched_stream_uid;

    if old == Some(uid) {
        if in_call {
            actions::calls::watch_call_stream(uid, cx);
        } else {
            actions::voice::watch_stream_too(uid, cx);
        }
        return;
    }

    if let Some(prev) = old {
        maybe_stop_server_watch(prev, cx);
        restore_own_stream_focus_gate(prev, cx);
    }

    if in_call {
        actions::calls::watch_call_stream(uid, cx);
    } else {
        actions::voice::watch_stream_too(uid, cx);
    }
    runtime.update(cx, |rt, cx| rt.set_watched_stream(Some(uid), cx));
}

/// Stops watching the currently selected overlay stream and restores our own preview's focus gate
/// if applicable.
pub(crate) fn stop_overlay_watch(runtime: &Entity<OverlayRuntimeState>, cx: &mut App) {
    let prev = runtime.read(cx).watched_stream_uid;
    runtime.update(cx, |rt, cx| rt.set_watched_stream(None, cx));
    if let Some(uid) = prev {
        maybe_stop_server_watch(uid, cx);
        restore_own_stream_focus_gate(uid, cx);
    }
}

/// Stops the underlying server watch only if the main Decibell window is neither focusing nor
/// holding `uid` in its mini player.
fn maybe_stop_server_watch(uid: Uid, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else {
        return;
    };
    let main_using = {
        let w = model.live.voice.watching.read(cx);
        w.focused == Some(uid) || w.pip == Some(uid)
    };
    if main_using {
        return;
    }
    let in_call = model.live.voice.session.read(cx).call_peer.is_some();
    if in_call {
        actions::calls::unwatch_call_stream(uid, cx);
    } else {
        actions::voice::stop_watching_stream(uid, cx);
    }
}

/// Acquires a `VideoHub` viewer for overlay playback with `require_active` disabled so video
/// keeps decoding while a game has OS focus.
pub(crate) fn acquire_overlay_viewer(uid: Uid, cx: &mut App) -> Viewer {
    let stream = VideoHub::global(cx).stream(&uid.to_string());
    stream.set_require_active(false);
    stream.viewer()
}

/// Restores `require_active(true)` on our own stream preview once the overlay stops viewing it.
pub(crate) fn restore_own_stream_focus_gate(uid: Uid, cx: &mut App) {
    let is_me = cx
        .try_global::<Model>()
        .is_some_and(|m| m.auth.read(cx).uid == uid && uid > 0);
    if is_me {
        VideoHub::global(cx)
            .stream(&uid.to_string())
            .set_require_active(true);
    }
}

/// Pinned click-through live stream overlay window shown above games when locked.
pub struct StreamHudView {
    runtime: Entity<OverlayRuntimeState>,
    viewer: Option<(Uid, Viewer)>,
    _subs: Vec<Subscription>,
}

impl StreamHudView {
    pub fn new(runtime: Entity<OverlayRuntimeState>, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let _subs = vec![
            cx.observe(&runtime, |this: &mut Self, _, cx| {
                this.sync_viewer(cx);
                cx.notify();
            }),
            cx.observe(&model.settings, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.session, |this: &mut Self, _, cx| {
                this.sync_viewer(cx);
                cx.notify();
            }),
            cx.observe(&model.live.voice.streams, |this: &mut Self, _, cx| {
                this.sync_viewer(cx);
                cx.notify();
            }),
        ];
        let mut view = Self {
            runtime,
            viewer: None,
            _subs,
        };
        view.sync_viewer(cx);
        view
    }

    fn active_uid(&self, cx: &App) -> Option<Uid> {
        let uid = self.runtime.read(cx).watched_stream_uid?;
        let model = cx.try_global::<Model>()?;
        let live = session_streams(model, cx)
            .iter()
            .any(|s| s.owner_uid == uid);
        live.then_some(uid)
    }

    fn sync_viewer(&mut self, cx: &mut Context<Self>) {
        match self.active_uid(cx) {
            Some(uid) if self.viewer.as_ref().map(|(u, _)| *u) != Some(uid) => {
                // Create the new viewer before dropping the old one so transitions stay clean.
                let next = acquire_overlay_viewer(uid, cx);
                let prev = self.viewer.replace((uid, next));
                if let Some((old_uid, _)) = prev {
                    restore_own_stream_focus_gate(old_uid, cx);
                }
            }
            None => {
                if let Some((old_uid, _)) = self.viewer.take() {
                    restore_own_stream_focus_gate(old_uid, cx);
                }
            }
            _ => {}
        }
    }
}

impl Render for StreamHudView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let Some(uid) = self.active_uid(cx) else {
            return div().size_full().into_any_element();
        };

        if self.viewer.as_ref().map(|(u, _)| *u) != Some(uid) {
            let next = acquire_overlay_viewer(uid, cx);
            let prev = self.viewer.replace((uid, next));
            if let Some((old_uid, _)) = prev {
                restore_own_stream_focus_gate(old_uid, cx);
            }
        }
        let Some((_, viewer)) = self.viewer.as_ref() else {
            return div().size_full().into_any_element();
        };

        let server_id = model.live.voice.session.read(cx).server;
        let fallback_name = session_streams(&model, cx)
            .into_iter()
            .find(|s| s.owner_uid == uid)
            .map(|s| s.owner_name)
            .unwrap_or_default();
        let streamer_name: SharedString = model.display_name(server_id, uid, &fallback_name, cx);
        let theme = cx.theme();

        div()
            .relative()
            .size_full()
            .rounded(theme.radius_lg)
            .overflow_hidden()
            .bg(theme.color_bg_darkest)
            .border_1()
            .border_color(theme.t_border)
            .child(
                // Static placeholder behind the opaque video surface (no animated Spinner).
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
                    .bg(theme.t_raised.opacity(0.76))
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
                        Label::new(streamer_name)
                            .size(11.0)
                            .weight(600.)
                            .color(theme.color_text_bright)
                            .truncate(),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use decibell_core::config::{
        STREAM_OVERLAY_DEFAULT_HEIGHT, STREAM_OVERLAY_DEFAULT_WIDTH, STREAM_OVERLAY_MAX_HEIGHT,
        STREAM_OVERLAY_MAX_WIDTH, STREAM_OVERLAY_MIN_HEIGHT, STREAM_OVERLAY_MIN_WIDTH,
    };

    #[test]
    fn estimate_stream_hud_size_respects_clamped_dimensions() {
        let defaults = OverlaySettings::default();
        assert_eq!(
            estimate_stream_hud_size(&defaults),
            size(
                px(STREAM_OVERLAY_DEFAULT_WIDTH.round()),
                px(STREAM_OVERLAY_DEFAULT_HEIGHT.round()),
            )
        );

        let mut custom = OverlaySettings::default();
        custom.stream.width = 480.4;
        custom.stream.height = 270.6;
        assert_eq!(
            estimate_stream_hud_size(&custom),
            size(px(480.0), px(271.0))
        );

        let mut tiny = OverlaySettings::default();
        tiny.stream.width = 10.0;
        tiny.stream.height = 10.0;
        assert_eq!(
            estimate_stream_hud_size(&tiny),
            size(px(STREAM_OVERLAY_MIN_WIDTH), px(STREAM_OVERLAY_MIN_HEIGHT))
        );

        let mut huge = OverlaySettings::default();
        huge.stream.width = 4000.0;
        huge.stream.height = 4000.0;
        assert_eq!(
            estimate_stream_hud_size(&huge),
            size(px(STREAM_OVERLAY_MAX_WIDTH), px(STREAM_OVERLAY_MAX_HEIGHT))
        );
    }
}
