//! The floating user panel at the foot of the sidebar group (`features/channels/UserPanel.tsx`,
//! `features/presence/StatusMenu.tsx`): our avatar, name and status (the status menu), mute /
//! deafen / settings, and while in voice the session's rows (channel, latency, streams, the
//! engine's error, Stream / Stop, Disconnect).
//!
//! The voice feature draws what the voice controls open, through [`crate::PanelAction`]
//! (`register_user_panel_action`): the connection-stats popover (the latency button), the Go Live
//! dialog (Stream), the stream-audio popover, the device menu on a right click of mute / deafen.
//! The update chip dispatches [`RestartToUpdate`]; the app's updater answers it.

use crate::ink::Ink;
use crate::slots::{PanelAction, user_panel_action};
use decibell_common::{
    ActivityBadge, ActivityLine, BoundsCell, StatusMessageText, StreamingBadge, StreamingLine, UserAvatar, Watch,
    dot_presence,
};
use decibell_model::Uid;
use decibell_model::live::calls::CallStatus;
use decibell_model::live::presence::{DisplayStatus, OwnStatus};
use decibell_model::stores::overlays::modal;
use decibell_model::stores::permissions::perm;
use decibell_model::{Model, actions};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, Placed, Placement, Side, StatusDot, motion, title_tooltip};
use gpui::{
    Animation, AnimationExt as _, App, ClickEvent, Context, ElementId, Entity, IntoElement, MouseButton, PathBuilder, Pixels, Point,
    Render, SharedString, Window, canvas, div, point, prelude::*, px,
};
use std::time::Duration;

gpui::actions!(
    decibell_shell,
    [
        /// Restart to apply a downloaded update (`quitAndInstall`).
        RestartToUpdate
    ]
);

/// The panel's height as last laid out, for the sidebars' `.sidebar-above-panel` padding (the
/// renderer's `--user-panel-h`, published by a ResizeObserver). 56 px until measured.
pub struct PanelHeight(pub f32);

impl PanelHeight {
    pub const RESTING: f32 = 56.;

    /// `padding-bottom: calc(var(--user-panel-h, 56px) + 16px)`.
    pub fn list_padding(&self) -> Pixels {
        px(self.0 + 16.)
    }
}

pub struct UserPanel {
    height: Entity<PanelHeight>,
    /// The status menu, open at this point (window coordinates).
    status_menu: Option<Point<Pixels>>,
    identity_bounds: BoundsCell,
    /// The voice controls' bounds, for what they open ([`PanelAction`]).
    latency_bounds: BoundsCell,
    spatial_bounds: BoundsCell,
    mic_control_bounds: BoundsCell,
    stream_bounds: BoundsCell,
    soundboard_bounds: BoundsCell,
    audio_bounds: BoundsCell,
    mute_bounds: BoundsCell,
    deafen_bounds: BoundsCell,
    /// What the panel shows of the voice stats: only the latency.
    latency: Option<u32>,
    /// Whether Spatial Audio is enabled (highlights the Spatial button in voice).
    spatial_audio: bool,
    /// Saved noise suppression level (0 = off, >0 shows subtle dot on Mic & Noise button).
    noise_suppression: u8,
    /// The DM call's peer at the last render (their name is drawn: renames redraw).
    call_peer: Option<Uid>,
    /// Whether our own active stream currently has annotations (re-renders only on flip).
    has_own_annotations: bool,
    _watch: Watch,
}

impl UserPanel {
    pub fn new(height: Entity<PanelHeight>, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let voice = model.live.voice.clone();
        let me = model.auth.read(cx).uid;
        let mut watch = Watch::new();
        watch
            .store(&model.auth, cx)
            .store(&voice.session, cx)
            .store(&voice.own_stream, cx)
            .store(&voice.streams, cx)
            .store_if(&voice.annotations, cx, |this, ann, cx| {
                let model = Model::global(cx);
                let uid = model.auth.read(cx).uid;
                let has = uid > 0
                    && model.live.voice.own_stream.read(cx).is_live()
                    && ann.has_marks(uid, std::time::Instant::now());
                std::mem::replace(&mut this.has_own_annotations, has) != has
            })
            .store(&model.live.calls, cx)
            .store_if(&model.settings, cx, |this, s, _| {
                let cfg = s.get();
                let sp = std::mem::replace(&mut this.spatial_audio, cfg.spatial_audio_enabled) != cfg.spatial_audio_enabled;
                let ns = std::mem::replace(&mut this.noise_suppression, cfg.noise_suppression_level) != cfg.noise_suppression_level;
                sp || ns
            })
            .store_if(&voice.stats, cx, |this, stats, _| std::mem::replace(&mut this.latency, stats.latency_ms) != stats.latency_ms)
            .event(&voice.speaking, cx, move |_, e: &decibell_model::live::voice::speaking::SpeakingChanged| e.uid == me || e.uid == 0)
            .event(&voice.speaking, cx, move |_, e: &decibell_model::live::voice::speaking::SoundboardPlayingChanged| e.uid == me)
            .event(&voice.speaking, cx, move |_, e: &decibell_model::live::voice::speaking::WhisperingChanged| e.uid == me || e.uid == 0)
            // Us, and the DM call's peer (named, never a uid: "Call · <name>").
            .people(cx, move |this: &Self, uid| uid == me || this.call_peer == Some(uid))
            // The connected channel's name and our SPEAK there.
            .store(&model.communities, cx);
        let latency = voice.stats.read(cx).latency_ms;
        let (spatial_audio, noise_suppression) = {
            let cfg = model.settings.read(cx).get();
            (cfg.spatial_audio_enabled, cfg.noise_suppression_level)
        };
        Self {
            height,
            status_menu: None,
            identity_bounds: BoundsCell::new(),
            latency_bounds: BoundsCell::new(),
            spatial_bounds: BoundsCell::new(),
            mic_control_bounds: BoundsCell::new(),
            stream_bounds: BoundsCell::new(),
            soundboard_bounds: BoundsCell::new(),
            audio_bounds: BoundsCell::new(),
            mute_bounds: BoundsCell::new(),
            deafen_bounds: BoundsCell::new(),
            latency,
            spatial_audio,
            noise_suppression,
            call_peer: None,
            has_own_annotations: actions::annotations::has_own_stream_annotations(cx),
            _watch: watch,
        }
    }

    fn toggle_status_menu(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.status_menu = if self.status_menu.is_some() { None } else { Some(at) };
        cx.notify();
    }

    fn close_status_menu(&mut self, cx: &mut Context<Self>) {
        if self.status_menu.take().is_some() {
            cx.notify();
        }
    }
}

/// A `<button>` of the panel: a tab stop that Enter / Space click (GPUI's keyboard click reaches
/// `on_click`), with the theme's ring while focused from the keyboard.
fn as_button(el: gpui::Stateful<gpui::Div>, ring: &[gpui::BoxShadow]) -> gpui::Stateful<gpui::Div> {
    let ring = ring.to_vec();
    el.tab_index(0).focus_visible(move |s| s.shadow(ring))
}

/// Whether the connected voice channel denies us `SPEAK` (a DM call or no session is never
/// blocked; an unloaded community counts as blocked, as [`Model::channel_permission`] does).
pub fn speak_blocked(model: &Model, cx: &App) -> bool {
    model
        .live
        .voice
        .session
        .read(cx)
        .connected()
        .is_some_and(|(server, channel)| !model.channel_permission(server, &channel, perm::SPEAK, cx))
}

/// Whether the `"You're muted"` speech bubble should show: the core heard us talk while muted, and
/// unmuting would let us speak in this channel (shared by the user panel and the fullscreen bar).
pub fn shows_muted_bubble(muted_speaking: bool, speak_blocked: bool) -> bool {
    muted_speaking && !speak_blocked
}

/// Discord-style `"You're muted"` speech bubble anchored directly above a mic mute button.
/// Clicking it unmutes the microphone. Must be placed as a child of a `.relative()` button so
/// [`Placement::AboveCentered`] measures the button's exact window bounds on frame 0.
pub fn muted_speech_bubble(id: &'static str, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let bg = theme.color_bg_secondary;
    let border = theme.color_error.opacity(0.65);
    let border_hover = theme.color_error;
    let error = theme.color_error;
    let text = theme.color_text_bright;
    let radius = theme.radius_md;
    let shadow = theme.shadow_float.clone();

    let pill = div()
        .id(id)
        .relative()
        .children(crate::probes::probe(id))
        .occlude()
        .flex()
        .items_center()
        .gap_1p5()
        .rounded(radius)
        .border_1()
        .border_color(border)
        .hover(move |s| s.border_color(border_hover))
        .bg(bg)
        .px_2p5()
        .py_1p5()
        .shadow(shadow)
        .cursor_pointer()
        .tooltip(title_tooltip("Click to unmute"))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| actions::voice::toggle_mute(cx))
        .child(Icon::new(IconName::VoiceMute).size(px(13.)).color(error))
        .child(Label::new("You're muted").size(12.).weight(600.).color(text).nowrap());

    // Downward triangular speech-bubble caret, overlapping the pill's 1 px bottom border so the
    // interior joins seamlessly and the 45° diagonals have a crisp 1 px border.
    let tail = canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let left = bounds.left();
            let right = bounds.right();
            let top = bounds.top();
            let cx_mid = bounds.center().x;

            let mut outer = PathBuilder::fill();
            outer.move_to(point(left, top + px(1.)));
            outer.line_to(point(right, top + px(1.)));
            outer.line_to(point(cx_mid, top + px(7.)));
            outer.close();
            if let Ok(path) = outer.build() {
                window.paint_path(path, border);
            }

            let mut inner = PathBuilder::fill();
            inner.move_to(point(left + px(1.), top));
            inner.line_to(point(right - px(1.), top));
            inner.line_to(point(right - px(1.), top + px(1.)));
            inner.line_to(point(cx_mid, top + px(6.)));
            inner.line_to(point(left + px(1.), top + px(1.)));
            inner.close();
            if let Ok(path) = inner.build() {
                window.paint_path(path, bg);
            }
        },
    )
    .w(px(12.))
    .h(px(7.))
    .mt(px(-1.));

    let bubble = div()
        .flex()
        .flex_col()
        .items_center()
        .child(pill)
        .child(tail)
        .with_animation(
            ElementId::Name(SharedString::from(format!("{id}-pop"))),
            Animation::new(Duration::from_millis(140)).with_easing(motion::POP.easing()),
            |el, t| el.opacity(t).top(px(4. * (1. - t))),
        );

    decibell_ui::layer(2, Placed::new(Placement::AboveCentered { gap: px(4.) }).child(bubble))
}

/// Background-free 32 × 32 icon button for Row 3 (`Mute`, `Deafen`, `Settings`).
/// Transparent at rest; semantic icon colour when danger/active, soft hover on interaction.
#[allow(clippy::too_many_arguments)]
fn panel_button<F: Fn(&ClickEvent, &mut Window, &mut App) + 'static>(
    id: &'static str,
    icon: IconName,
    title: &'static str,
    danger: bool,
    active: bool,
    t: &Ink,
    ring: &[gpui::BoxShadow],
    right_click: Option<(PanelAction, BoundsCell)>,
    on_click: F,
) -> gpui::Stateful<gpui::Div> {
    let (bg_hover, fg, fg_hover) = if danger {
        (t.color_error.opacity(0.14), t.color_error, t.color_error)
    } else if active {
        (t.color_surface_hover, t.color_accent_bright, t.color_accent_bright)
    } else {
        (t.color_surface_hover, t.color_text_secondary, t.color_text_bright)
    };
    div()
        .id(id)
        .group(id)
        .flex()
        .flex_none()
        .size_8()
        .items_center()
        .justify_center()
        .rounded(t.radius_md)
        .hover(move |s| s.bg(bg_hover))
        .map(|this| as_button(this, ring))
        .cursor_pointer()
        .tooltip(title_tooltip(title))
        .on_click(on_click)
        // `user-panel-settings` (the gear), `user-panel-mute`, …: where the self-tests click.
        .relative()
        .children(crate::probes::probe(id))
        .when_some(right_click, |this, (action, bounds)| {
            this.child(bounds.probe()).on_mouse_down(MouseButton::Right, move |_, window, cx| {
                cx.stop_propagation();
                user_panel_action(action, bounds.get(), window, cx);
            })
        })
        .child(Icon::new(icon).size(px(18.)).color(fg).group_hover(id, fg_hover))
}

impl Render for UserPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let t = crate::ink::base(cx);
        let ring = cx.theme().shadow_ring.clone();
        let auth = model.auth.read(cx);
        let (me, username) = (auth.uid, auth.username.clone().unwrap_or_default());
        let voice = &model.live.voice;
        let session = voice.session.read(cx);
        let (connected, call_peer, muted, deafened, muted_speaking, error, frequency) = (
            session.connected(),
            session.call_peer,
            session.muted,
            session.deafened,
            session.muted_speaking,
            session.error.clone(),
            session.frequency,
        );
        // The STUDIO badge says what the engine runs, not what the setting asks (audit 2, C-23:
        // a stereo encoder that couldn't be made left the session mono under the badge).
        let studio_running = session.studio_active;
        let text_faint = cx.theme().color_text_faint;
        // No SPEAK in the connected channel (permissions v3): the mic reads as muted.
        let speak_blocked = speak_blocked(&model, cx);
        let mic_off = muted || speak_blocked;
        let show_muted_speaking = shows_muted_bubble(muted_speaking, speak_blocked);
        // As drawn, for the self-tests: the mic blocked by a missing SPEAK, and the bubble.
        crate::probes::flag("user-panel-speak-blocked", speak_blocked);
        crate::probes::flag("user-panel-muted-speaking", show_muted_speaking);
        let streaming = voice.own_stream.read(cx).is_live();
        // The stream-audio button shows while streaming with audio where apps can be picked.
        let audio_button = streaming
            && actions::voice::can_pick_stream_audio_apps()
            && decibell_model::live::voice::go_live::StreamSettings::of(model.settings.read(cx).get()).share_audio;
        let stream_count = voice.streams.read(cx).session(connected.as_ref(), call_peer.is_some()).len();
        self.call_peer = call_peer;
        let channel_name: Option<SharedString> = if let Some(peer) = call_peer {
            // The peer's name (`UserPanel.tsx` draws the uid: people never see uids, quirk #71).
            Some(SharedString::from(format!("Call · {}", decibell_common::user_name(peer, &SharedString::default(), cx))))
        } else {
            connected.as_ref().map(|(server, channel)| {
                model
                    .community(*server, cx)
                    .and_then(|c| c.channels.read(cx).get(channel).map(|c| c.name.clone()))
                    .unwrap_or_else(|| "Voice".into())
            })
        };
        if let Some(name) = &channel_name {
            crate::probes::text("user-panel-session", name);
        }
        let own = model.live.presence.own.read(cx);
        let supported = own.supported;
        let status = own.display();
        let own_status = own.status;
        let message = own.message.clone();
        let activity = (own_status != OwnStatus::Invisible).then(|| own.activity.clone()).flatten();
        let speaking_store = voice.speaking.read(cx);
        let speaking = speaking_store.is_speaking(me);
        let soundboard_playing = speaking_store.is_soundboard(me);
        let whispering = speaking_store.is_whispering(me);

        let voice_block = channel_name.map(|name| {
            use decibell_model::live::voice::stats::{LatencyLevel, latency_level};
            let (wifi_icon, wifi_color) = match self.latency.map(latency_level) {
                Some(LatencyLevel::Good) | None => (IconName::StageWifi, t.color_success),
                Some(LatencyLevel::Fair) => (IconName::StageWifiFair, t.color_warning),
                Some(LatencyLevel::Poor) => (IconName::StageWifiPoor, t.color_error),
            };
            let latency_tip = match self.latency {
                Some(ms) => format!("Connection stats · {ms}ms"),
                None => "Connection stats".into(),
            };
            let spatial_bounds = self.spatial_bounds.clone();
            let mic_control_bounds = self.mic_control_bounds.clone();
            let latency_bounds = self.latency_bounds.clone();
            let (stream_bounds, soundboard_bounds, audio_bounds) =
                (self.stream_bounds.clone(), self.soundboard_bounds.clone(), self.audio_bounds.clone());
            let spatial_on = self.spatial_audio;
            let ns_active = self.noise_suppression > 0 && !studio_running;
            let is_call = call_peer.is_some();

            let freq_arrow = |up: bool, color: gpui::Hsla| {
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        let w = f32::from(bounds.size.width);
                        let h = f32::from(bounds.size.height);
                        let cx_mid = bounds.origin.x + px(w * 0.5);
                        let left = cx_mid - px(3.2);
                        let right = cx_mid + px(3.2);
                        let top = bounds.origin.y + px(h * 0.5 - 1.6);
                        let bot = bounds.origin.y + px(h * 0.5 + 1.6);
                        let mut pb = PathBuilder::stroke(px(1.5));
                        if up {
                            pb.move_to(point(left, bot));
                            pb.line_to(point(cx_mid, top));
                            pb.line_to(point(right, bot));
                        } else {
                            pb.move_to(point(left, top));
                            pb.line_to(point(cx_mid, bot));
                            pb.line_to(point(right, top));
                        }
                        if let Ok(path) = pb.build() {
                            window.paint_path(path, color);
                        }
                    },
                )
                .w(px(10.))
                .h(px(7.))
            };

            let freq_control = (!is_call).then(|| {
                let freq_color = if frequency > 0 { t.color_accent_bright } else { t.color_text_bright };
                let arrow_color = t.color_text_secondary;
                let tip = format!("Channel frequency {frequency} (0–9)");
                div()
                    .id("user-panel-frequency")
                    .relative()
                    .flex()
                    .flex_none()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .rounded(t.radius_sm)
                    .px(px(2.))
                    .bg(if frequency > 0 { t.color_accent.opacity(0.08) } else { gpui::transparent_black() })
                    .children(crate::probes::probe("user-panel-frequency"))
                    .child(
                        div()
                            .id("user-panel-freq-up")
                            .relative()
                            .flex()
                            .w(px(18.))
                            .h(px(10.))
                            .items_center()
                            .justify_center()
                            .rounded(px(3.))
                            .hover(|s| s.bg(t.color_surface_hover))
                            .map(|this| as_button(this, &ring))
                            .cursor_pointer()
                            .tooltip(title_tooltip("Next frequency"))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(|_, _, cx| actions::voice::step_voice_frequency(1, cx))
                            .children(crate::probes::probe("user-panel-freq-up"))
                            .child(freq_arrow(true, arrow_color)),
                    )
                    .child(
                        div()
                            .id("user-panel-freq-value")
                            .flex()
                            .h(px(12.))
                            .items_center()
                            .justify_center()
                            .tooltip(title_tooltip(tip))
                            .child(
                                Label::new(SharedString::from(frequency.to_string()))
                                    .font(FontRole::Meta)
                                    .size(11.)
                                    .line_height(11.)
                                    .weight(700.)
                                    .color(freq_color)
                                    .nowrap(),
                            ),
                    )
                    .child(
                        div()
                            .id("user-panel-freq-down")
                            .relative()
                            .flex()
                            .w(px(18.))
                            .h(px(10.))
                            .items_center()
                            .justify_center()
                            .rounded(px(3.))
                            .hover(|s| s.bg(t.color_surface_hover))
                            .map(|this| as_button(this, &ring))
                            .cursor_pointer()
                            .tooltip(title_tooltip("Previous frequency"))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(|_, _, cx| actions::voice::step_voice_frequency(-1, cx))
                            .children(crate::probes::probe("user-panel-freq-down"))
                            .child(freq_arrow(false, arrow_color)),
                    )
            });

            // Row 1: [1] Wi-Fi + channel name + [freq] | [2] Spatial [3] Mic & Noise [4] Disconnect
            let session_row = div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .id("user-panel-latency")
                        .relative()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_1p5()
                        .rounded(t.radius_sm)
                        .px_1()
                        .py_0p5()
                        .ml(px(-2.))
                        .hover(|s| s.bg(t.color_surface_hover))
                        .map(|this| as_button(this, &ring))
                        .cursor_pointer()
                        .tooltip(title_tooltip(latency_tip))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_: &ClickEvent, window, cx| {
                            user_panel_action(PanelAction::Latency, latency_bounds.get(), window, cx)
                        })
                        .child(self.latency_bounds.probe())
                        .children(crate::probes::probe("user-panel-latency"))
                        .child(Icon::new(wifi_icon).size(px(17.)).color(wifi_color))
                        .child(
                            div().min_w_0().flex_1().child(
                                Label::new(name)
                                    .font(FontRole::Display)
                                    .size(13.)
                                    .weight(600.)
                                    .color(t.color_text_bright)
                                    .truncate(),
                            ),
                        )
                        .when(studio_running, |this| {
                            this.child(
                                div()
                                    .id("user-panel-studio-badge")
                                    .flex()
                                    .flex_none()
                                    .h(px(16.))
                                    .items_center()
                                    .relative()
                                    .children(crate::probes::probe("user-panel-studio"))
                                    .rounded(t.radius_sm)
                                    .border_1()
                                    .border_color(t.color_accent.opacity(0.30))
                                    .bg(t.color_accent.opacity(0.10))
                                    .px(px(5.))
                                    .tooltip(title_tooltip("Music / Studio Mode — unprocessed stereo audio"))
                                    .child(
                                        Label::new("STUDIO")
                                            .font(FontRole::Meta)
                                            .size(9.)
                                            .line_height(9.)
                                            .weight(600.)
                                            .tracking(0.05)
                                            .color(t.color_accent_bright)
                                            .nowrap(),
                                    ),
                            )
                        }),
                )
                .children(freq_control)
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_0p5()
                        // [2] Spatial audio
                        .child(
                            div()
                                .id("user-panel-spatial")
                                .group("user-panel-spatial")
                                .relative()
                                .flex()
                                .size(px(30.))
                                .items_center()
                                .justify_center()
                                .rounded(t.radius_md)
                                .hover(|s| s.bg(t.color_surface_hover))
                                .map(|this| as_button(this, &ring))
                                .cursor_pointer()
                                .tooltip(title_tooltip("Spatial Audio"))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_: &ClickEvent, window, cx| {
                                    user_panel_action(PanelAction::SpatialAudio, spatial_bounds.get(), window, cx)
                                })
                                .child(self.spatial_bounds.probe())
                                .children(crate::probes::probe("user-panel-spatial"))
                                .child(
                                    Icon::new(IconName::StageSpatial)
                                        .size(px(17.))
                                        .color(if spatial_on { t.color_accent_bright } else { t.color_text_secondary })
                                        .group_hover(
                                            "user-panel-spatial",
                                            if spatial_on { t.color_accent_bright } else { t.color_text_bright },
                                        ),
                                ),
                        )
                        // [3] Mic test & noise cancelling
                        .child(
                            div()
                                .id("user-panel-mic-control")
                                .group("user-panel-mic-control")
                                .relative()
                                .flex()
                                .size(px(30.))
                                .items_center()
                                .justify_center()
                                .rounded(t.radius_md)
                                .hover(|s| s.bg(t.color_surface_hover))
                                .map(|this| as_button(this, &ring))
                                .cursor_pointer()
                                .tooltip(title_tooltip("Mic test & noise cancelling"))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_: &ClickEvent, window, cx| {
                                    user_panel_action(PanelAction::MicControl, mic_control_bounds.get(), window, cx)
                                })
                                .child(self.mic_control_bounds.probe())
                                .children(crate::probes::probe("user-panel-mic-control"))
                                .child(
                                    Icon::new(IconName::SettingsWaves)
                                        .size(px(17.))
                                        .color(t.color_text_secondary)
                                        .group_hover("user-panel-mic-control", t.color_text_bright),
                                )
                                .when(ns_active, |this| {
                                    this.child(div().absolute().top(px(5.)).right(px(5.)).size(px(4.)).rounded_full().bg(t.color_accent))
                                }),
                        )
                        // [4] Disconnect
                        .child(
                            div()
                                .id("user-panel-disconnect")
                                .group("user-panel-disconnect")
                                .relative()
                                .flex()
                                .size(px(30.))
                                .items_center()
                                .justify_center()
                                .rounded(t.radius_md)
                                .hover(|s| s.bg(t.color_error.opacity(0.14)))
                                .map(|this| as_button(this, &ring))
                                .cursor_pointer()
                                .tooltip(title_tooltip(if is_call { "Hang up" } else { "Disconnect" }))
                                .on_click(move |_, _, cx| {
                                    let in_call = Model::global(cx).live.calls.read(cx).status != CallStatus::Idle;
                                    if in_call {
                                        actions::calls::end_call(Some("Call ended"), true, cx);
                                    } else {
                                        actions::voice::leave_voice_channel(cx);
                                    }
                                })
                                .children(crate::probes::probe("user-panel-disconnect"))
                                .child(Icon::new(IconName::StageLeave).size(px(17.)).color(t.color_error)),
                        ),
                );

            let error_row = error.map(|error| {
                div()
                    .rounded(t.radius_sm)
                    .bg(t.color_error.opacity(0.1))
                    .px_2()
                    .py_1()
                    .child(Label::new(error).size(11.).color(t.color_error))
            });

            // Row 2: [ Camera (placeholder) ]  [ Stream / Stop ]  (+ [ Stream sound ] when live with audio)
            let accent = t.color_accent;
            let accent_bright = t.color_accent_bright;
            let media_row = div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .id("user-panel-camera")
                        .group("user-panel-camera")
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .h(px(36.))
                        .items_center()
                        .justify_center()
                        .gap(px(7.))
                        .rounded(t.radius_md)
                        .border_1()
                        .border_color(t.color_border_divider)
                        .px_2p5()
                        .hover(|s| s.bg(t.color_surface_hover).border_color(t.color_border))
                        .cursor_default()
                        .tooltip(title_tooltip("Camera — coming soon"))
                        .child(
                            Icon::new(IconName::StageCameraOff)
                                .size(px(16.5))
                                .color(text_faint)
                                .group_hover("user-panel-camera", t.color_text_muted),
                        )
                        .child(
                            Label::new("Camera")
                                .size(12.5)
                                .weight(500.)
                                .color(text_faint)
                                .truncate(),
                        ),
                )
                .when(!is_call, |this| {
                    let live_border = accent.opacity(0.35);
                    this.child(
                        div()
                            .id("user-panel-stream")
                            .group("user-panel-stream")
                            .relative()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .h(px(36.))
                            .items_center()
                            .justify_center()
                            .gap(px(7.))
                            .overflow_hidden()
                            .rounded(t.radius_md)
                            .border_1()
                            .border_color(if streaming { live_border } else { t.color_border })
                            .px_2p5()
                            .hover(move |s| {
                                if streaming {
                                    s.bg(t.color_accent_soft)
                                } else {
                                    s.bg(t.color_surface_hover)
                                }
                            })
                            .map(|this| as_button(this, &ring))
                            .cursor_pointer()
                            .tooltip(title_tooltip(if streaming { "Stop sharing" } else { "Share screen" }))
                            .child(stream_bounds.probe())
                            .when(stream_count > 0, |this| this.children(crate::probes::probe("user-panel-streams")))
                            .on_click({
                                let bounds = stream_bounds.clone();
                                move |_: &ClickEvent, window, cx| {
                                    if streaming {
                                        actions::voice::stop_stream(cx);
                                    } else {
                                        user_panel_action(PanelAction::GoLive, bounds.get(), window, cx);
                                    }
                                }
                            })
                            .child(
                                Icon::new(if streaming { IconName::StageStopShare } else { IconName::StageScreen })
                                    .size(px(16.5))
                                    .color(if streaming { accent_bright } else { t.color_text_primary })
                                    .group_hover("user-panel-stream", if streaming { accent_bright } else { t.color_text_bright }),
                            )
                            .child(
                                Label::new(if streaming { "Stop" } else { "Stream" })
                                    .size(12.5)
                                    .weight(500.)
                                    .color(if streaming { accent_bright } else { t.color_text_primary })
                                    .truncate(),
                            )
                            .when(streaming, |this| {
                                this.child(div().absolute().left_0().right_0().bottom_0().h(px(2.)).bg(accent))
                            }),
                    )
                    .child({
                        let sb_blue = t.color_soundboard;
                        let sb_active_border = sb_blue.opacity(0.45);
                        let sb_active_bg = sb_blue.opacity(0.14);
                        div()
                            .id("user-panel-soundboard")
                            .group("user-panel-soundboard")
                            .relative()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .h(px(36.))
                            .items_center()
                            .justify_center()
                            .gap(px(6.))
                            .overflow_hidden()
                            .rounded(t.radius_md)
                            .border_1()
                            .border_color(if soundboard_playing { sb_active_border } else { t.color_border })
                            .px_2()
                            .hover(move |s| {
                                if soundboard_playing {
                                    s.bg(sb_active_bg)
                                } else {
                                    s.bg(t.color_surface_hover)
                                }
                            })
                            .map(|this| as_button(this, &ring))
                            .cursor_pointer()
                            .tooltip(title_tooltip("Soundboard"))
                            .child(soundboard_bounds.probe())
                            .children(crate::probes::probe("user-panel-soundboard"))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click({
                                let bounds = soundboard_bounds.clone();
                                move |_: &ClickEvent, window, cx| {
                                    user_panel_action(PanelAction::Soundboard, bounds.get(), window, cx);
                                }
                            })
                            .child(
                                Icon::new(IconName::SettingsMusic)
                                    .size(px(16.))
                                    .color(if soundboard_playing { sb_blue } else { t.color_text_primary })
                                    .group_hover(
                                        "user-panel-soundboard",
                                        if soundboard_playing { sb_blue } else { t.color_text_bright },
                                    ),
                            )
                            .child(
                                Label::new("Sounds")
                                    .size(12.5)
                                    .weight(500.)
                                    .color(if soundboard_playing { sb_blue } else { t.color_text_primary })
                                    .truncate(),
                            )
                            .when(soundboard_playing, |this| {
                                this.child(div().absolute().left_0().right_0().bottom_0().h(px(2.)).bg(sb_blue))
                            })
                    })
                    .when(audio_button, |this| {
                        this.child(
                            div()
                                .id("user-panel-stream-audio")
                                .relative()
                                .flex()
                                .flex_none()
                                .size(px(36.))
                                .items_center()
                                .justify_center()
                                .rounded(t.radius_md)
                                .border_1()
                                .border_color(live_border)
                                .hover(|s| s.bg(t.color_accent_soft))
                                .map(|this| as_button(this, &ring))
                                .cursor_pointer()
                                .tooltip(title_tooltip("Stream sound"))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click({
                                    let bounds = audio_bounds.clone();
                                    move |_: &ClickEvent, window, cx| {
                                        user_panel_action(PanelAction::StreamAudio, bounds.get(), window, cx)
                                    }
                                })
                                .child(audio_bounds.probe())
                                .child(Icon::new(IconName::SettingsSpeaker).size(px(16.5)).color(accent_bright)),
                        )
                    })
                })
                .when(streaming && actions::annotations::has_own_stream_annotations(cx), |this| {
                    let live_border = accent.opacity(0.35);
                    this.child(
                        div()
                            .id("user-panel-clear-annotations")
                            .relative()
                            .flex()
                            .flex_none()
                            .size(px(36.))
                            .items_center()
                            .justify_center()
                            .rounded(t.radius_md)
                            .border_1()
                            .border_color(live_border)
                            .hover(|s| s.bg(t.color_accent_soft))
                            .map(|this| as_button(this, &ring))
                            .cursor_pointer()
                            .tooltip(title_tooltip("Clear all annotations"))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(|_: &ClickEvent, _, cx| {
                                actions::annotations::clear_own_stream_annotations(cx);
                            })
                            .child(Icon::new(IconName::SettingsTrash).size(px(16.)).color(accent_bright)),
                    )
                });

            div()
                .mb_2()
                .pb_2()
                .border_b_1()
                .border_color(t.color_border_divider)
                .flex()
                .flex_col()
                .gap(px(7.))
                .child(session_row)
                .children(error_row)
                .child(media_row)
        });

        // Our avatar, name and status line; a button opening the status menu where central
        // understands statuses.
        let own_ring_color = if whispering {
            Some(t.color_whisper)
        } else if soundboard_playing {
            Some(t.color_soundboard)
        } else if speaking {
            Some(t.color_success)
        } else {
            None
        };
        let avatar = div()
            .relative()
            .flex_none()
            .rounded(cx.theme().avatar_radius(px(36.)))
            // The speaking / soundboard ring flips instantly (no transition).
            .when_some(own_ring_color, |this, ring_col| this.shadow(vec![gpui::BoxShadow {
                color: ring_col,
                offset: point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: px(2.),
                inset: false,
            }]))
            .child(UserAvatar::new(me, username.clone(), 36.))
            .when(supported, |this| {
                this.child(
                    div().absolute().bottom(px(-1.)).right(px(-1.)).child(
                        StatusDot::new(dot_presence(status), t.color_bg_light).size(13.),
                    ),
                )
            });
        // The custom status (`StatusMessageText`, 13 px Twemoji) + at most one badge (Stream > Game > Music),
        // else live streaming / activity, else the status's name.
        let status_line = match (message.clone(), streaming, activity) {
            (Some(message), streaming, activity) => div()
                .flex()
                .items_center()
                .gap_1()
                .min_w_0()
                .when(streaming, |row| row.child(StreamingBadge::new("user-panel-live").size(14.)))
                .when_some((!streaming).then_some(activity).flatten(), |row, act| {
                    row.child(ActivityBadge::new("user-panel-act", act).size(16.).glyph_size(14.))
                })
                .child(
                    div().min_w_0().child(
                        StatusMessageText::new(message)
                            .size(cx.theme().scaled.text_micro + 1.5)
                            .line_height(16.)
                            .color(t.color_text_secondary)
                            .emoji_size(14.),
                    ),
                )
                .into_any_element(),
            (None, true, _) => StreamingLine::new()
                .size(cx.theme().scaled.text_micro)
                .icon_size(14.)
                .into_any_element(),
            (None, false, Some(activity)) => ActivityLine::new(activity)
                .size(cx.theme().scaled.text_micro)
                .color(t.color_text_muted)
                .icon_size(14.)
                .into_any_element(),
            (None, false, None) => Label::new(SharedString::new_static(status.label()))
                .font(FontRole::Meta)
                .size(cx.theme().scaled.text_micro)
                .color(t.color_text_muted)
                .truncate()
                .into_any_element(),
        };
        let identity_body = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_2()
            .child(avatar)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .children(crate::probes::probe("user-panel-name"))
                    .child(
                        Label::new(username)
                            .font(FontRole::Channel)
                            .size(cx.theme().scaled.text_member)
                            .weight(cx.theme().palette.font_weight_emphasis)
                            .color(t.color_text_bright)
                            .truncate(),
                    )
                    .when(supported, |this| this.child(status_line)),
            );
        let identity = if supported {
            div()
                .id("user-panel-identity")
                .relative()
                .flex()
                .flex_1()
                .min_w_0()
                .my(px(-3.))
                .ml(px(-3.))
                .p(px(3.))
                .rounded(t.radius_md)
                .hover(|s| s.bg(t.color_surface_hover))
                .cursor_pointer()
                .tooltip(title_tooltip("Set status"))
                .children(crate::probes::probe("user-panel-identity"))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    // `{ x: rect.left, y: rect.top - 6 }`, opening above.
                    let row = this.identity_bounds.get();
                    this.toggle_status_menu(point(row.left(), row.top() - px(6.)), cx);
                }))
                .child(self.identity_bounds.probe())
                .child(identity_body)
                .into_any_element()
        } else {
            identity_body.into_any_element()
        };

        // Row 3 right cluster: [5] Mute, [6] Deafen, [7] Settings (always on the same row as identity).
        let controls = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_0p5()
            .child(
                panel_button(
                    "user-panel-mute",
                    if mic_off { IconName::VoiceMute } else { IconName::StageMic },
                    if speak_blocked {
                        "You can't speak in this channel"
                    } else if muted {
                        "Unmute"
                    } else {
                        "Mute"
                    },
                    mic_off,
                    mic_off,
                    &t,
                    &ring,
                    Some((PanelAction::InputDevices, self.mute_bounds.clone())),
                    |_, _, cx| actions::voice::toggle_mute(cx),
                )
                .when(show_muted_speaking, |this| {
                    this.child(muted_speech_bubble("user-panel-muted-speaking", cx))
                }),
            )
            .child(panel_button(
                "user-panel-deafen",
                if deafened { IconName::StageHeadphonesOff } else { IconName::StageHeadphones },
                if deafened { "Undeafen" } else { "Deafen" },
                deafened,
                deafened,
                &t,
                &ring,
                Some((PanelAction::OutputDevices, self.deafen_bounds.clone())),
                |_, _, cx| actions::voice::toggle_deafen(cx),
            ))
            .child(panel_button("user-panel-settings", IconName::SettingsGear, "Settings", false, false, &t, &ring, None, |_, _, cx| {
                let overlays = Model::global(cx).overlays.clone();
                overlays.update(cx, |o, cx| o.open_modal(modal::SETTINGS, cx));
            }));

        let height = self.height.clone();
        let identity_bounds = self.identity_bounds.get();
        let menu = self.status_menu.map(|at| status_menu(at, identity_bounds, own_status, message.clone(), cx));

        div()
            .relative()
            .w_full()
            .min_h(px(PanelHeight::RESTING))
            .rounded(t.radius_lg)
            .border_1()
            .border_color(t.color_border)
            .bg(t.color_bg_light)
            .px_2()
            .py(px(9.))
            .shadow(cx.theme().shadow_float.clone())
            // Where the self-tests read the panel's top: the sidebars' lists end 8 px above it.
            .children(crate::probes::probe("user-panel"))
            // Publish the panel's height for the lists above it (one extra frame when it changes).
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let h = f32::from(bounds.size.height);
                        if (height.read(cx).0 - h).abs() >= 0.5 {
                            let height = height.clone();
                            window.defer(cx, move |_, cx| height.update(cx, |p, cx| {
                                p.0 = h;
                                cx.notify();
                            }));
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .children(voice_block)
            .child(div().flex().items_center().gap_1p5().child(identity).child(controls))
            .children(menu)
    }
}

const STATUS_OPTIONS: [(OwnStatus, &str, Option<&str>); 4] = [
    (OwnStatus::Online, "Online", None),
    (OwnStatus::Away, "Away", None),
    (OwnStatus::Dnd, "Do Not Disturb", Some("Mutes notifications")),
    (OwnStatus::Invisible, "Invisible", Some("Appear offline")),
];

/// The status menu (`StatusMenu`): the custom status row, then the four statuses with their
/// dot, label, hint and a tick on ours. `w-60 rounded-lg border bg-bg-secondary p-1
/// shadow-modal`, opening above the user panel.
fn status_menu(
    at: Point<Pixels>,
    trigger: gpui::Bounds<Pixels>,
    current: OwnStatus,
    message: Option<decibell_model::live::presence::StatusMessage>,
    cx: &Context<UserPanel>,
) -> impl IntoElement + use<> {
    let t = crate::ink::base(cx);
    let close = cx.listener(move |this, e: &gpui::MouseDownEvent, _, cx| {
        // The identity button toggles the menu itself on click.
        if e.button == MouseButton::Left && trigger.contains(&e.position) {
            return;
        }
        this.close_status_menu(cx);
    });
    let row = |id: &'static str| {
        div()
            .id(id)
            .flex()
            .w_full()
            .items_start()
            .gap_2p5()
            .rounded(t.radius_sm)
            .px_2p5()
            .py_2()
            .hover(|s| s.bg(t.color_surface_hover))
            .cursor_pointer()
    };
    let custom = match message {
        Some(message) => div()
            .id("status-menu-custom")
            .flex()
            .items_center()
            .gap_1()
            .rounded(t.radius_sm)
            .hover(|s| s.bg(t.color_surface_hover))
            .child(
                div()
                    .id("status-menu-edit")
                    .relative()
                    .children(crate::probes::probe("status-menu-edit"))
                    .flex_1()
                    .min_w_0()
                    .py_2()
                    .pl_2p5()
                    .cursor_pointer()
                    .tooltip(title_tooltip("Edit custom status"))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.close_status_menu(cx);
                        let overlays = Model::global(cx).overlays.clone();
                        overlays.update(cx, |o, cx| o.open_modal(modal::CUSTOM_STATUS, cx));
                    }))
                    .child(StatusMessageText::new(message.clone()).font(FontRole::Sans).size(13.).color(t.color_text_primary).emoji_size(16.)),
            )
            .child(
                div()
                    .id("status-menu-clear")
                    .group("status-menu-clear")
                    .relative()
                    .children(crate::probes::probe("status-menu-clear"))
                    .mr_1()
                    .flex()
                    .flex_none()
                    .size_6()
                    .items_center()
                    .justify_center()
                    .rounded(t.radius_sm)
                    .hover(|s| s.bg(t.color_surface_active))
                    .cursor_pointer()
                    .tooltip(title_tooltip("Clear custom status"))
                    .on_click(|_: &ClickEvent, _, cx| actions::presence::save_status_message(None, 0, cx))
                    .child(
                        Icon::new(IconName::SettingsX)
                            .size(px(14.))
                            .stroke_width(2.5)
                            .color(t.color_text_muted)
                            .group_hover("status-menu-clear", t.color_text_primary),
                    ),
            )
            .into_any_element(),
        None => row("status-menu-set-custom")
            .relative()
            .children(crate::probes::probe("status-menu-set-custom"))
            .items_center()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.close_status_menu(cx);
                let overlays = Model::global(cx).overlays.clone();
                overlays.update(cx, |o, cx| o.open_modal(modal::CUSTOM_STATUS, cx));
            }))
            .child(Icon::new(IconName::ShellSmile).size(px(14.)).color(t.color_text_muted))
            .child(Label::new("Set a custom status").size(13.).weight(500.).color(t.color_text_primary))
            .into_any_element(),
    };
    let options = STATUS_OPTIONS.iter().map(|(status, label, hint)| {
        let (status, selected) = (*status, *status == current);
        let shown = match status {
            OwnStatus::Online => DisplayStatus::Online,
            OwnStatus::Away => DisplayStatus::Away,
            OwnStatus::Dnd => DisplayStatus::Dnd,
            OwnStatus::Invisible => DisplayStatus::Invisible,
        };
        row(label)
            .relative()
            .children(crate::probes::probe(format!("status-menu:{label}")))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if !selected {
                    actions::presence::choose_status(status, cx);
                }
                this.close_status_menu(cx);
            }))
            .child(div().mt_1().child(StatusDot::new(dot_presence(shown), t.color_bg_secondary).size(12.).ring_width(0.)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(Label::new(*label).size(13.).weight(500.).color(t.color_text_primary))
                    .when_some(*hint, |this, hint| {
                        this.child(div().mt_0p5().child(Label::new(hint).size(12.).line_height(16.5).color(t.color_text_muted)))
                    }),
            )
            .when(selected, |this| {
                this.child(div().mt_0p5().child(Icon::new(IconName::Checkmark).size(px(14.)).stroke_width(2.5).color(t.color_accent)))
            })
    });
    let panel = div()
        .id("status-menu")
        .occlude()
        .w(px(240.))
        .rounded(t.radius_lg)
        .border_1()
        .border_color(t.color_border)
        .bg(t.color_bg_secondary)
        .p_1()
        .shadow(cx.theme().shadow_modal.clone())
        .on_mouse_down_out(close)
        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
            if event.keystroke.key == "escape" {
                this.close_status_menu(cx);
            }
        }))
        .child(custom)
        .child(div().mx_1p5().my_1().h(px(1.)).bg(t.color_border_divider))
        .children(options);
    decibell_ui::layer(3, Placed::new(Placement::Menu { anchor: at, prefer: Side::Above }).child(panel))
}

#[cfg(test)]
mod tests {
    use super::shows_muted_bubble;

    #[test]
    fn the_muted_bubble_needs_speak() {
        assert!(shows_muted_bubble(true, false));
        assert!(!shows_muted_bubble(true, true));
        assert!(!shows_muted_bubble(false, false));
        assert!(!shows_muted_bubble(false, true));
    }
}
