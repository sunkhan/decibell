//! The floating control dock (`VoicePanel.tsx`' `VoiceDock`): mic and headphones │ screen share
//! (+ the stream-audio app picker while live) │ leave. And the header's right side
//! (`HeaderStats`: participant count, voice ping), its own view so the 2 s ping redraws only it.

use decibell_common::{BoundsCell, Watch};
use decibell_model::live::voice::go_live::StreamSettings;
use decibell_model::{Model, Uid, actions};
use decibell_ui::motion::{self, CubicBezier, Transition};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, title_tooltip};
use gpui::{App, ClickEvent, Context, Hsla, IntoElement, MouseButton, Render, SharedString, Window, div, prelude::*, px};

use crate::state::{PanelPopover, VoiceUi};
use crate::takeover::{
    DOCK_SENS_WIDTH, ViewerTakeoverMode, dock_inert_button, dock_sensitivity_stepper,
    viewer_dock_state,
};

const BUTTON: f32 = 40.;
const GAP: f32 = 6.;
const DIVIDER: f32 = 1. + 2. * 2.;
const LEAVE: f32 = 56.;
/// Smooth extend/retract curve for dynamic dock controls (matches Go Live's `SHEET_EASE`).
pub(crate) const SLOT_TRANSITION: Transition = Transition::new(240, CubicBezier::new(0.22, 1.0, 0.36, 1.0));

/// `DOCK_TONES`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// `bg-surface-hover text-text-secondary hover:bg-surface-active hover:text-text-bright`.
    Soft,
    /// `bg-error/15 text-error hover:bg-error/25`.
    Danger,
    /// `bg-accent text-on-accent hover:bg-accent-hover`.
    On,
    /// Active soundboard broadcast tint.
    Soundboard,
}

/// The over-video twins (`VIDEO_TONES`, the fullscreen dock's).
pub fn tone_colors(tone: Tone, over_video: bool, cx: &App) -> (Hsla, Hsla, Hsla, Hsla) {
    use crate::scrim::white;
    let t = cx.theme();
    match (tone, over_video) {
        (Tone::Soft, false) => (t.color_surface_hover, t.color_surface_active, t.color_text_secondary, t.color_text_bright),
        (Tone::Soft, true) => (gpui::transparent_black(), white(0.1), white(0.8), white(1.)),
        (Tone::Danger, false) => (t.color_error.opacity(0.15), t.color_error.opacity(0.25), t.color_error, t.color_error),
        (Tone::Danger, true) => (t.color_error.opacity(0.2), t.color_error.opacity(0.3), t.color_error, t.color_error),
        (Tone::On, _) => (t.color_accent, t.color_accent_hover, t.color_on_accent, t.color_on_accent),
        (Tone::Soundboard, false) => (t.color_soundboard.opacity(0.24), t.color_soundboard.opacity(0.34), t.color_accent_bright, t.color_accent_bright),
        (Tone::Soundboard, true) => (t.color_soundboard.opacity(0.28), t.color_soundboard.opacity(0.38), t.color_accent_bright, t.color_accent_bright),
    }
}

/// `DockButton`: `h-10 w-10 rounded-md`, an 18 px glyph.
pub fn dock_button(
    id: &'static str,
    title: &'static str,
    icon: IconName,
    tone: Tone,
    over_video: bool,
    cx: &App,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let (bg, bg_hover, fg, fg_hover) = tone_colors(tone, over_video, cx);
    let tooltip = title_tooltip(title);
    div()
        .id(id)
        .group(id)
        .flex()
        .flex_none()
        .size_10()
        .items_center()
        .justify_center()
        .rounded(cx.theme().radius_md)
        .bg(bg)
        .hover(move |s| s.bg(bg_hover))
        // A `<button>`: a tab stop, Enter / Space click it.
        .map(|this| crate::tiles::tab_stop(this, &[], cx))
        .cursor_pointer()
        .tooltip(move |window, cx| if crate::state::panel_popover_open(cx) { cx.new(|_| gpui::Empty).into() } else { tooltip(window, cx) })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .relative()
        .children(decibell_shell::probes::probe(id))
        .child(Icon::new(icon).size(px(18.)).color(fg).group_hover(id, fg_hover))
}

/// `mx-0.5 h-6 w-px bg-border-divider` (over video `bg-white/10`).
pub fn dock_divider(over_video: bool, cx: &App) -> impl IntoElement + use<> {
    let color = if over_video { crate::scrim::white(0.1) } else { cx.theme().color_border_divider };
    div().mx_0p5().h_6().w(px(1.)).flex_none().bg(color)
}

/// The stream-audio app picker's button (`StreamAudioButton`): only while a stream with sound is
/// live where apps can be picked. Opens the picker in a popover over it.
pub fn stream_audio_button(id: &'static str, over_video: bool, bounds: &BoundsCell, cx: &App) -> Option<impl IntoElement + use<>> {
    if !streaming_audio_button_shown(cx) {
        return None;
    }
    let bounds = bounds.clone();
    Some(
        dock_button(id, "Stream sound", IconName::StageSpeaker, Tone::Soft, over_video, cx, {
            let bounds = bounds.clone();
            move |_, _, cx| {
                let ui = VoiceUi::global(cx);
                ui.update(cx, |u, cx| u.toggle_popover(PanelPopover::StreamAudio(bounds.get()), cx));
            }
        })
        .relative()
        .child(bounds.probe()),
    )
}

pub struct Dock {
    /// STREAM in the connected channel (permissions v2: resolved per channel by the server).
    can_stream: bool,
    /// Focused stream covering the voice stage, if any (adds "Stop watching").
    focused: Option<Uid>,
    /// Whether the voice view is currently covering the whole window (shows muted-speaking bubble).
    fullscreen: bool,
    /// "Share sound" at the last settings change.
    share_audio: bool,
    /// Instant-replay stream clipping enabled at the last settings change.
    clips_enabled: bool,
    /// Cached annotation booleans so 30-80 Hz laser/stroke ticks never re-render the dock.
    has_own_annotations: bool,
    ann_active: bool,
    ann_focused_blocked: bool,
    share_bounds: BoundsCell,
    audio_bounds: BoundsCell,
    soundboard_bounds: BoundsCell,
    on_hover_cb: Option<std::rc::Rc<dyn Fn(bool, bool, &mut App)>>,
    _watch: Watch,
}

impl Dock {
    pub fn new(can_stream: bool, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let me = model.auth.read(cx).uid;
        let mut watch = Watch::new();
        watch
            .store(&model.live.voice.session, cx)
            .store(&model.live.voice.own_stream, cx)
            .store(&model.live.voice.watching, cx)
            .event(
                &model.live.voice.speaking,
                cx,
                move |_, e: &decibell_model::live::voice::speaking::SoundboardPlayingChanged| e.uid == me,
            )
            // Live takeover controls in the focused voice dock follow stream flags, grants,
            // and friendship changes (no-op when not focusing a stream).
            .store_if(&model.live.voice.streams, cx, |this: &mut Self, _, _| this.focused.is_some())
            .store_if(&model.live.voice.takeover, cx, |this: &mut Self, _, _| this.focused.is_some())
            .store_if(&model.live.voice.annotations, cx, |this: &mut Self, ann, cx| {
                let model = Model::global(cx);
                let me = model.auth.read(cx).uid;
                let has_own = me > 0
                    && model.live.voice.own_stream.read(cx).is_live()
                    && ann.has_marks(me, std::time::Instant::now());
                let active = ann.active;
                let focused_blocked = this
                    .focused
                    .is_some_and(|uid| ann.is_blocked_by_host(uid));
                let changed = (this.has_own_annotations, this.ann_active, this.ann_focused_blocked)
                    != (has_own, active, focused_blocked);
                this.has_own_annotations = has_own;
                this.ann_active = active;
                this.ann_focused_blocked = focused_blocked;
                changed
            })
            .store_if(&model.live.friends, cx, |this: &mut Self, _, _| this.focused.is_some())
            // The stream-audio button follows "share sound" (and the dock's size with it).
            .store_if(&model.settings, cx, |this: &mut Self, s, _| {
                let cfg = s.get();
                let share = StreamSettings::of(cfg).share_audio;
                let clips = cfg.clips.enabled;
                let changed = (this.share_audio, this.clips_enabled) != (share, clips);
                this.share_audio = share;
                this.clips_enabled = clips;
                changed
            });
        let (share_audio, clips_enabled) = {
            let cfg = model.settings.read(cx).get();
            (StreamSettings::of(cfg).share_audio, cfg.clips.enabled)
        };
        Self {
            can_stream,
            focused: None,
            fullscreen: false,
            share_audio,
            clips_enabled,
            has_own_annotations: actions::annotations::has_own_stream_annotations(cx),
            ann_active: model.live.voice.annotations.read(cx).active,
            ann_focused_blocked: false,
            share_bounds: BoundsCell::new(),
            audio_bounds: BoundsCell::new(),
            soundboard_bounds: BoundsCell::new(),
            on_hover_cb: None,
            _watch: watch,
        }
    }

    /// Observe pointer hover over the dock (needed because `#voice-dock` occludes mouse events
    /// from reaching its parent `VoicePane`).
    pub fn with_on_hover(mut self, f: impl Fn(bool, bool, &mut App) + 'static) -> Self {
        self.on_hover_cb = Some(std::rc::Rc::new(f));
        self
    }

    pub fn set_can_stream(&mut self, can: bool, cx: &mut Context<Self>) {
        if self.can_stream != can {
            self.can_stream = can;
            cx.notify();
        }
    }

    pub fn set_focused(&mut self, focused: Option<Uid>, cx: &mut Context<Self>) {
        if self.focused != focused {
            self.focused = focused;
            self.ann_focused_blocked = focused.is_some_and(|uid| {
                Model::global(cx)
                    .live
                    .voice
                    .annotations
                    .read(cx)
                    .is_blocked_by_host(uid)
            });
            cx.notify();
        }
    }

    pub fn set_fullscreen(&mut self, fullscreen: bool, cx: &mut Context<Self>) {
        if self.fullscreen != fullscreen {
            self.fullscreen = fullscreen;
            cx.notify();
        }
    }
}

/// Non-interactive visual twin of [`dock_button`] drawn while a slot retracts to 0 px so
/// departing controls fade and close smoothly without staying clickable or probed.
pub(crate) fn departing_dock_button(icon: IconName, tone: Tone, over_video: bool, cx: &App) -> impl IntoElement + use<> {
    let (bg, _, fg, _) = tone_colors(tone, over_video, cx);
    div()
        .flex()
        .flex_none()
        .size_10()
        .items_center()
        .justify_center()
        .rounded(cx.theme().radius_md)
        .bg(bg)
        .child(Icon::new(icon).size(px(18.)).color(fg))
}

/// Smoothly extends or retracts a dock control slot (including its leading [`GAP`]).
///
/// Unmounted (0 px) when `t <= 0.001`; unclipped at rest (`t >= 0.999`) so focus rings never clip.
pub(crate) fn animated_slot(t: f32, item_w: f32, child: impl IntoElement) -> Option<impl IntoElement> {
    if t <= 0.001 {
        return None;
    }
    let total_w = GAP + item_w;
    let settled = t >= 0.999;
    let width = if settled { total_w } else { total_w * t };
    // Delay fade slightly until the slot opens enough to avoid a thin clipped sliver at t ≈ 0.
    let opacity = if settled { 1. } else { ((t - 0.14) / 0.86).clamp(0., 1.) };
    Some(
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .h(px(BUTTON))
            .w(px(width))
            .when(!settled, |this| this.overflow_hidden())
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .pl(px(GAP))
                    .when(!settled, |this| this.opacity(opacity))
                    .child(child),
            ),
    )
}

/// Which optional slots are currently active in [`Dock`], shared between layout sizing and render.
#[derive(Clone, Copy)]
struct DockSlots {
    streaming: bool,
    show_share: bool,
    show_audio: bool,
    show_stop: bool,
    show_clip: bool,
    show_annotate: bool,
    show_clear_annotations: bool,
    show_mid_divider: bool,
    takeover_mode: ViewerTakeoverMode,
    show_takeover_divider: bool,
    show_req_kbm: bool,
    show_req_pad: bool,
    show_cursor_lock: bool,
    show_mouse_3d: bool,
    show_sens_3d: bool,
    show_release: bool,
}

impl Dock {
    fn slots(&self, cx: &App) -> (DockSlots, Option<crate::takeover::ViewerDockTakeover>) {
        let model = Model::global(cx);
        let streaming = model.live.voice.own_stream.read(cx).is_live();
        let me = model.auth.read(cx).uid;
        let show_share = self.can_stream || streaming;
        let show_audio = show_share && streaming_audio_button_shown(cx);
        let show_stop = self.focused.is_some_and(|u| u != me);
        let watched_clip = actions::clips::watched_clip_target(cx);
        let server_clip_avail = (streaming
            && actions::clips::server_clip_target(decibell_core::media::clip::ClipSourceKind::OwnStream, cx).is_some())
            || (watched_clip.is_some()
                && actions::clips::server_clip_target(decibell_core::media::clip::ClipSourceKind::WatchedStream, cx)
                    .is_some());
        let show_clip = server_clip_avail || (self.clips_enabled && (streaming || watched_clip.is_some()));
        let show_annotate = crate::annotations::can_annotate_focused(self.focused, cx);
        let show_clear_annotations = streaming && actions::annotations::has_own_stream_annotations(cx);
        let show_mid_divider =
            show_share || show_stop || show_clip || show_annotate || show_clear_annotations;

        let takeover_state = viewer_dock_state(self.focused, cx);
        let takeover_mode = takeover_state
            .as_ref()
            .map(|s| s.mode)
            .unwrap_or(ViewerTakeoverMode::Hidden);
        let show_takeover_divider = takeover_mode != ViewerTakeoverMode::Hidden;
        let show_req_kbm = matches!(
            takeover_mode,
            ViewerTakeoverMode::Available { .. } | ViewerTakeoverMode::Pending
        );
        let show_req_pad = matches!(takeover_mode, ViewerTakeoverMode::Available { .. });
        let show_cursor_lock = matches!(
            takeover_mode,
            ViewerTakeoverMode::Granted { has_kbm: true, relative_mouse: false, .. }
        );
        let show_mouse_3d = matches!(
            takeover_mode,
            ViewerTakeoverMode::Granted { has_kbm: true, .. }
        );
        let show_sens_3d = matches!(
            takeover_mode,
            ViewerTakeoverMode::Granted { has_kbm: true, relative_mouse: true, .. }
        );
        let show_release = matches!(takeover_mode, ViewerTakeoverMode::Granted { .. });

        (
            DockSlots {
                streaming,
                show_share,
                show_audio,
                show_stop,
                show_clip,
                show_annotate,
                show_clear_annotations,
                show_mid_divider,
                takeover_mode,
                show_takeover_divider,
                show_req_kbm,
                show_req_pad,
                show_cursor_lock,
                show_mouse_3d,
                show_sens_3d,
                show_release,
            },
            takeover_state,
        )
    }

    /// The dock's settled size at rest: `p-1.5` and a 1 px border around 40 px buttons, `gap-1.5`,
    /// dividers of 1 px with `mx-0.5`, dynamic stream/takeover controls, and the 56 px Leave.
    pub fn size(&self, cx: &App) -> gpui::Size<gpui::Pixels> {
        let (slots, _) = self.slots(cx);
        // Outer border (2) + horizontal padding (12) + leading 3 buttons with 2 gaps
        // + trailing gap, divider, gap, and Leave button.
        let mut width = (2. * 6. + 2. * 1.) + (3. * BUTTON + 2. * GAP) + (GAP + DIVIDER + GAP + LEAVE);
        for (shown, item_w) in [
            (slots.show_mid_divider, DIVIDER),
            (slots.show_share, BUTTON),
            (slots.show_audio, BUTTON),
            (slots.show_stop, BUTTON),
            (slots.show_clip, BUTTON),
            (slots.show_annotate, BUTTON),
            (slots.show_clear_annotations, BUTTON),
            (slots.show_takeover_divider, DIVIDER),
            (slots.show_req_kbm, BUTTON),
            (slots.show_req_pad, BUTTON),
            (slots.show_cursor_lock, BUTTON),
            (slots.show_mouse_3d, BUTTON),
            (slots.show_sens_3d, DOCK_SENS_WIDTH),
            (slots.show_release, BUTTON),
        ] {
            if shown {
                width += GAP + item_w;
            }
        }
        gpui::size(px(width), px(BUTTON + 2. * 6. + 2. * 1.))
    }
}

/// The stream-audio button shows ([`stream_audio_button`]'s rule).
fn streaming_audio_button_shown(cx: &App) -> bool {
    let model = Model::global(cx);
    model.live.voice.own_stream.read(cx).is_live()
        && StreamSettings::of(model.settings.read(cx).get()).share_audio
        && actions::voice::can_pick_stream_audio_apps()
}

impl Render for Dock {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("Dock");
        let model = Model::global(cx).clone();
        let (muted, deafened, muted_speaking) = {
            let s = model.live.voice.session.read(cx);
            (s.muted, s.deafened, s.muted_speaking)
        };
        let speak_blocked = decibell_shell::speak_blocked(&model, cx);
        let show_muted_bubble = self.fullscreen && decibell_shell::shows_muted_bubble(muted_speaking, speak_blocked);
        decibell_shell::probes::flag("fs-muted-speaking-shown", show_muted_bubble);
        let me = model.auth.read(cx).uid;
        let focused = self.focused;
        let (slots, takeover_state) = self.slots(cx);
        let DockSlots {
            streaming,
            show_share,
            show_audio,
            show_stop,
            show_clip,
            show_annotate,
            show_clear_annotations,
            show_mid_divider,
            takeover_mode,
            show_takeover_divider,
            show_req_kbm,
            show_req_pad,
            show_cursor_lock,
            show_mouse_3d,
            show_sens_3d,
            show_release,
        } = slots;

        let mid_divider_t = motion::transition_flag(window, cx, "voice-dock-mid-divider", show_mid_divider, SLOT_TRANSITION);
        let share_t = motion::transition_flag(window, cx, "voice-dock-share-slot", show_share, SLOT_TRANSITION);
        let audio_t = motion::transition_flag(window, cx, "voice-dock-audio-slot", show_audio, SLOT_TRANSITION);
        let stop_t = motion::transition_flag(window, cx, "voice-dock-stop-slot", show_stop, SLOT_TRANSITION);
        let clip_t = motion::transition_flag(window, cx, "voice-dock-clip-slot", show_clip, SLOT_TRANSITION);
        let annotate_t = motion::transition_flag(window, cx, "voice-dock-annotate-slot", show_annotate, SLOT_TRANSITION);
        let clear_ann_t = motion::transition_flag(
            window,
            cx,
            "voice-dock-clear-annotations-slot",
            show_clear_annotations,
            SLOT_TRANSITION,
        );
        let takeover_div_t = motion::transition_flag(window, cx, "voice-dock-takeover-divider", show_takeover_divider, SLOT_TRANSITION);
        let req_kbm_t = motion::transition_flag(window, cx, "voice-dock-takeover-req-kbm", show_req_kbm, SLOT_TRANSITION);
        let req_pad_t = motion::transition_flag(window, cx, "voice-dock-takeover-req-pad", show_req_pad, SLOT_TRANSITION);
        let cursor_lock_t = motion::transition_flag(window, cx, "voice-dock-takeover-confine", show_cursor_lock, SLOT_TRANSITION);
        let mouse_3d_t = motion::transition_flag(window, cx, "voice-dock-takeover-3d", show_mouse_3d, SLOT_TRANSITION);
        let sens_3d_t = motion::transition_flag(window, cx, "voice-dock-takeover-sens", show_sens_3d, SLOT_TRANSITION);
        let release_t = motion::transition_flag(window, cx, "voice-dock-takeover-release", show_release, SLOT_TRANSITION);

        let mid_divider_slot = animated_slot(mid_divider_t, DIVIDER, dock_divider(false, cx));
        let share_slot = (share_t > 0.001).then(|| {
            let btn = if show_share {
                let share_bounds = self.share_bounds.clone();
                dock_button(
                    "dock-share",
                    if streaming { "Stream settings & source" } else { "Share your screen" },
                    IconName::StageScreen,
                    if streaming { Tone::On } else { Tone::Soft },
                    false,
                    cx,
                    move |_, _, cx| {
                        if streaming {
                            crate::codecs::ensure_caps(cx);
                            let ui = VoiceUi::global(cx);
                            ui.update(cx, |u, cx| u.toggle_popover(PanelPopover::StreamControls(share_bounds.get()), cx));
                        } else {
                            crate::state::open_go_live(cx);
                        }
                    },
                )
                .child(self.share_bounds.probe())
                .into_any_element()
            } else {
                departing_dock_button(IconName::StageScreen, Tone::Soft, false, cx).into_any_element()
            };
            animated_slot(share_t, BUTTON, btn)
        }).flatten();
        let audio_slot = (audio_t > 0.001).then(|| {
            let btn = if show_audio {
                stream_audio_button("dock-stream-audio", false, &self.audio_bounds, cx)
                    .map(|el| el.into_any_element())
                    .unwrap_or_else(|| departing_dock_button(IconName::StageSpeaker, Tone::Soft, false, cx).into_any_element())
            } else {
                departing_dock_button(IconName::StageSpeaker, Tone::Soft, false, cx).into_any_element()
            };
            animated_slot(audio_t, BUTTON, btn)
        }).flatten();
        let stop_slot = (stop_t > 0.001).then(|| {
            let btn = if let Some(uid) = focused.filter(|u| *u != me) {
                dock_button(
                    "dock-stop-watching",
                    "Stop watching",
                    IconName::StageEyeOff,
                    Tone::Danger,
                    false,
                    cx,
                    move |_, _, cx| crate::focus::stop_watching(uid, cx),
                )
                .into_any_element()
            } else {
                departing_dock_button(IconName::StageEyeOff, Tone::Danger, false, cx).into_any_element()
            };
            animated_slot(stop_t, BUTTON, btn)
        }).flatten();
        let clip_slot = (clip_t > 0.001).then(|| {
            let btn = if show_clip {
                let focused_other = self.focused.filter(|&u| u != me);
                let (target_kind, label) = if focused_other.is_some() {
                    (decibell_core::media::clip::ClipSourceKind::WatchedStream, "Save clip of this stream")
                } else if streaming {
                    (decibell_core::media::clip::ClipSourceKind::OwnStream, "Save clip of your stream")
                } else {
                    (decibell_core::media::clip::ClipSourceKind::WatchedStream, "Save clip of watched stream")
                };
                dock_button(
                    "dock-save-clip",
                    label,
                    IconName::StageClip,
                    Tone::Soft,
                    false,
                    cx,
                    move |_, _, cx| actions::clips::save_clip_for(target_kind, cx),
                )
                .into_any_element()
            } else {
                departing_dock_button(IconName::StageClip, Tone::Soft, false, cx).into_any_element()
            };
            animated_slot(clip_t, BUTTON, btn)
        }).flatten();
        let annotate_active = model.live.voice.annotations.read(cx).active;
        let annotate_slot = (annotate_t > 0.001).then(|| {
            let btn = if show_annotate {
                dock_button(
                    "dock-annotate",
                    if annotate_active {
                        "Stop annotating (Esc)"
                    } else {
                        "Annotate stream"
                    },
                    IconName::SettingsPencil,
                    if annotate_active { Tone::On } else { Tone::Soft },
                    false,
                    cx,
                    move |_, _, cx| {
                        let model = Model::global(cx).clone();
                        let turning_on = !model.live.voice.annotations.read(cx).active;
                        if turning_on {
                            actions::takeover::viewer_set_engaged(false, cx);
                        }
                        model
                            .live
                            .voice
                            .annotations
                            .update(cx, |a, cx| a.toggle_active(cx));
                    },
                )
                .into_any_element()
            } else {
                departing_dock_button(IconName::SettingsPencil, Tone::Soft, false, cx).into_any_element()
            };
            animated_slot(annotate_t, BUTTON, btn)
        }).flatten();
        let clear_ann_slot = (clear_ann_t > 0.001).then(|| {
            let btn = if show_clear_annotations {
                dock_button(
                    "dock-clear-annotations",
                    "Clear all annotations",
                    IconName::SettingsTrash,
                    Tone::Soft,
                    false,
                    cx,
                    |_, _, cx| actions::annotations::clear_own_stream_annotations(cx),
                )
                .into_any_element()
            } else {
                departing_dock_button(IconName::SettingsTrash, Tone::Soft, false, cx).into_any_element()
            };
            animated_slot(clear_ann_t, BUTTON, btn)
        }).flatten();

        let takeover_div_slot = animated_slot(takeover_div_t, DIVIDER, dock_divider(false, cx));
        let req_kbm_slot = (req_kbm_t > 0.001).then(|| {
            let btn = match takeover_state.as_ref().map(|s| (s.host_uid, &s.host_name, s.mode)) {
                Some((_, name, ViewerTakeoverMode::Available { friends_blocked: true })) => {
                    dock_inert_button(
                        "dock-takeover-request-disabled",
                        format!("{name} only accepts takeover requests from friends.").into(),
                        IconName::SettingsRemoteControl,
                        false,
                        cx,
                    )
                    .into_any_element()
                }
                Some((uid, _, ViewerTakeoverMode::Available { friends_blocked: false })) => {
                    dock_button(
                        "dock-takeover-request",
                        "Request remote control (KB+M & controller)",
                        IconName::SettingsRemoteControl,
                        Tone::Soft,
                        false,
                        cx,
                        move |_, _, cx| {
                            actions::takeover::viewer_request(
                                uid,
                                actions::takeover::CAP_KB_MOUSE | actions::takeover::CAP_GAMEPAD,
                                cx,
                            )
                        },
                    )
                    .into_any_element()
                }
                Some((_, _, ViewerTakeoverMode::Pending)) => dock_button(
                    "dock-takeover-cancel",
                    "Requesting remote control… Click to cancel",
                    IconName::SettingsRemoteControl,
                    Tone::On,
                    false,
                    cx,
                    |_, _, cx| actions::takeover::viewer_release(cx),
                )
                .into_any_element(),
                _ => departing_dock_button(IconName::SettingsRemoteControl, Tone::Soft, false, cx).into_any_element(),
            };
            animated_slot(req_kbm_t, BUTTON, btn)
        }).flatten();
        let req_pad_slot = (req_pad_t > 0.001).then(|| {
            let btn = match takeover_state.as_ref().map(|s| (s.host_uid, &s.host_name, s.mode)) {
                Some((_, name, ViewerTakeoverMode::Available { friends_blocked: true })) => {
                    dock_inert_button(
                        "dock-takeover-pad-disabled",
                        format!("{name} only accepts takeover requests from friends.").into(),
                        IconName::StageGamepad,
                        false,
                        cx,
                    )
                    .into_any_element()
                }
                Some((uid, _, ViewerTakeoverMode::Available { friends_blocked: false })) => {
                    dock_button(
                        "dock-takeover-pad",
                        "Request controller access (co-op)",
                        IconName::StageGamepad,
                        Tone::Soft,
                        false,
                        cx,
                        move |_, _, cx| {
                            actions::takeover::viewer_request(uid, actions::takeover::CAP_GAMEPAD, cx)
                        },
                    )
                    .into_any_element()
                }
                _ => departing_dock_button(IconName::StageGamepad, Tone::Soft, false, cx).into_any_element(),
            };
            animated_slot(req_pad_t, BUTTON, btn)
        }).flatten();
        let cursor_lock_slot = (cursor_lock_t > 0.001).then(|| {
            let btn = match takeover_mode {
                ViewerTakeoverMode::Granted {
                    has_kbm: true,
                    relative_mouse: false,
                    confine_cursor,
                } => dock_button(
                    "dock-takeover-confine",
                    if confine_cursor {
                        "Allow cursor to leave stream area (Ctrl+Alt+C)"
                    } else {
                        "Lock cursor inside stream area (Ctrl+Alt+C)"
                    },
                    IconName::StageCursorLock,
                    if confine_cursor { Tone::On } else { Tone::Soft },
                    false,
                    cx,
                    move |_, window, cx| {
                        if confine_cursor {
                            window.set_cursor_clip(None);
                            actions::takeover::viewer_set_confine_cursor(false, cx);
                        } else {
                            actions::takeover::viewer_set_confine_cursor(true, cx);
                            actions::takeover::viewer_set_engaged(true, cx);
                        }
                    },
                )
                .into_any_element(),
                _ => departing_dock_button(IconName::StageCursorLock, Tone::Soft, false, cx).into_any_element(),
            };
            animated_slot(cursor_lock_t, BUTTON, btn)
        }).flatten();
        let mouse_3d_slot = (mouse_3d_t > 0.001).then(|| {
            let btn = match takeover_mode {
                ViewerTakeoverMode::Granted {
                    has_kbm: true,
                    relative_mouse,
                    ..
                } => dock_button(
                    "dock-takeover-3d",
                    if relative_mouse {
                        "Switch to normal cursor mode (Ctrl+Alt+L)"
                    } else {
                        "Enable 3D Mouse pointer lock (Ctrl+Alt+L)"
                    },
                    IconName::StageMouse3d,
                    if relative_mouse { Tone::On } else { Tone::Soft },
                    false,
                    cx,
                    move |_, window, cx| {
                        if relative_mouse {
                            window.set_pointer_lock(None);
                            actions::takeover::viewer_set_relative_mouse(false, cx);
                        } else {
                            window.set_cursor_clip(None);
                            actions::takeover::viewer_set_relative_mouse(true, cx);
                            actions::takeover::viewer_set_engaged(true, cx);
                        }
                    },
                )
                .into_any_element(),
                _ => departing_dock_button(IconName::StageMouse3d, Tone::Soft, false, cx).into_any_element(),
            };
            animated_slot(mouse_3d_t, BUTTON, btn)
        }).flatten();
        let sens_3d_slot = (sens_3d_t > 0.001).then(|| {
            let sens = takeover_state
                .as_ref()
                .map_or(1.0, |s| s.relative_sensitivity);
            let el = if show_sens_3d {
                dock_sensitivity_stepper("dock-takeover", sens, false, cx).into_any_element()
            } else {
                div()
                    .flex_none()
                    .h_10()
                    .w(px(DOCK_SENS_WIDTH))
                    .rounded(cx.theme().radius_md)
                    .bg(cx.theme().color_surface_hover)
                    .into_any_element()
            };
            animated_slot(sens_3d_t, DOCK_SENS_WIDTH, el)
        }).flatten();
        let release_slot = (release_t > 0.001).then(|| {
            let btn = if show_release {
                dock_button(
                    "dock-takeover-release",
                    "Release remote control",
                    IconName::StageRemoteOff,
                    Tone::Danger,
                    false,
                    cx,
                    |_, window, cx| {
                        window.set_cursor_clip(None);
                        window.set_pointer_lock(None);
                        actions::takeover::viewer_release(cx);
                    },
                )
                .into_any_element()
            } else {
                departing_dock_button(IconName::StageRemoteOff, Tone::Danger, false, cx).into_any_element()
            };
            animated_slot(release_t, BUTTON, btn)
        }).flatten();

        let theme = cx.theme();
        let on_hover_cb = self.on_hover_cb.clone();
        div()
            .id("voice-dock")
            .relative()
            .children(decibell_shell::probes::probe("voice-dock"))
            .occlude()
            .when_some(on_hover_cb, |this, cb| {
                this.on_hover(move |hovered: &bool, window, cx| cb(*hovered, window.is_window_hovered(), cx))
            })
            .flex()
            .items_center()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_light)
            .p_1p5()
            .shadow(theme.shadow_float.clone())
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(GAP))
                    .child(
                        dock_button(
                            "dock-mute",
                            if muted { "Unmute" } else { "Mute" },
                            if muted { IconName::StageMicOff } else { IconName::StageMic },
                            if muted { Tone::Danger } else { Tone::Soft },
                            false,
                            cx,
                            |_, _, cx| actions::voice::toggle_mute(cx),
                        )
                        .when(show_muted_bubble, |this| {
                            this.child(decibell_shell::muted_speech_bubble("fs-muted-speaking", cx))
                        }),
                    )
                    .child(dock_button(
                        "dock-deafen",
                        if deafened { "Undeafen" } else { "Deafen" },
                        if deafened { IconName::StageHeadphonesOff } else { IconName::StageHeadphones },
                        if deafened { Tone::Danger } else { Tone::Soft },
                        false,
                        cx,
                        |_, _, cx| actions::voice::toggle_deafen(cx),
                    ))
                    .child({
                        let soundboard_bounds = self.soundboard_bounds.clone();
                        let soundboard_playing = model.live.voice.speaking.read(cx).is_soundboard(me);
                        dock_button(
                            "dock-soundboard",
                            "Soundboard",
                            IconName::StageSounds,
                            if soundboard_playing { Tone::Soundboard } else { Tone::Soft },
                            false,
                            cx,
                            move |_, _, cx| {
                                let ui = VoiceUi::global(cx);
                                ui.update(cx, |u, cx| u.toggle_popover(PanelPopover::Soundboard(soundboard_bounds.get()), cx));
                            },
                        )
                        .child(self.soundboard_bounds.probe())
                    }),
            )
            .children(mid_divider_slot)
            .children(share_slot)
            .children(audio_slot)
            .children(stop_slot)
            .children(clip_slot)
            .children(annotate_slot)
            .children(clear_ann_slot)
            .children(takeover_div_slot)
            .children(req_kbm_slot)
            .children(req_pad_slot)
            .children(cursor_lock_slot)
            .children(mouse_3d_slot)
            .children(sens_3d_slot)
            .children(release_slot)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .pl(px(GAP))
                    .gap(px(GAP))
                    .child(dock_divider(false, cx))
                    .child(
                        div()
                            .id("dock-leave")
                            .flex()
                            .flex_none()
                            .h_10()
                            .w(px(LEAVE))
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius_md)
                            .bg(theme.color_error)
                            .hover(|s| s.bg(theme.color_error.opacity(0.85)))
                            .cursor_pointer()
                            .tooltip(title_tooltip("Disconnect"))
                            .on_click(|_: &ClickEvent, _, cx| actions::voice::leave_voice_channel(cx))
                            .relative()
                            .children(decibell_shell::probes::probe("dock-leave"))
                            .child(Icon::new(IconName::StageLeave).size(px(18.)).color(theme.color_on_error)),
                    ),
            )
    }
}

/// The header's right side (`HeaderStats`): `font-meta text-meta tabular-nums text-text-muted`,
/// the participant count, then (once a ping landed) a divider and the latency in its tone.
pub struct HeaderStats {
    latency: Option<u32>,
    count: usize,
    _watch: Watch,
}

impl HeaderStats {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch
            .store_if(&model.live.voice.stats, cx, |this: &mut Self, s, _| {
                let changed = std::mem::replace(&mut this.latency, s.latency_ms) != s.latency_ms;
                if changed {
                    crate::trace("HeaderStats latency notify");
                }
                changed
            })
            .store_if(&model.live.voice.participants, cx, |this: &mut Self, p, _| {
                std::mem::replace(&mut this.count, p.list().len()) != p.list().len()
            });
        let latency = model.live.voice.stats.read(cx).latency_ms;
        let count = model.live.voice.participants.read(cx).list().len();
        Self { latency, count, _watch: watch }
    }
}

/// `latencyMs <= 70 ? success : < 175 ? warning : error`.
pub fn latency_tone(ms: u32, cx: &App) -> Hsla {
    use decibell_model::live::voice::stats::{LatencyLevel, latency_level};
    let t = cx.theme();
    match latency_level(ms) {
        LatencyLevel::Good => t.color_success,
        LatencyLevel::Fair => t.color_warning,
        LatencyLevel::Poor => t.color_error,
    }
}

impl Render for HeaderStats {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("HeaderStats");
        let theme = cx.theme();
        let meta = theme.scaled.text_meta;
        let muted = theme.color_text_muted;
        let count = self.count;
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_end()
            .gap_1()
            .child(
                div()
                    .id("header-count")
                    .flex()
                    .h_7()
                    .items_center()
                    .gap_1p5()
                    .px_2()
                    .tooltip(title_tooltip(SharedString::from(format!("{} in voice", decibell_model::regional::Regional::get().group(count as u64)))))
                    .child(Icon::new(IconName::StageUsers).size(px(14.)).color(muted))
                    .child(Label::new(SharedString::from(decibell_model::regional::Regional::get().group(count as u64))).font(FontRole::Meta).size(meta).color(muted)),
            )
            .when_some(self.latency, |this, ms| {
                let tone = latency_tone(ms, cx);
                this.child(div().h_4().w(px(1.)).bg(theme.color_border_divider)).child(
                    div()
                        .id("header-latency")
                        .flex()
                        .h_7()
                        .items_center()
                        .gap_1p5()
                        .px_2()
                        .tooltip(title_tooltip("Voice latency"))
                        .child(Icon::new(IconName::StageSignal).size(px(13.)).color(tone))
                        .child(Label::new(SharedString::from(format!("{ms} ms"))).font(FontRole::Meta).size(meta).color(tone)),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use decibell_model::stores::navigation::ActiveView;
    use decibell_shell::probes;
    use gpui::{Entity, Modifiers, TestAppContext, anchored, point, size};

    use super::*;
    use crate::menus::PanelPopovers;

    struct DockHost {
        dock: Entity<Dock>,
        popovers: Entity<PanelPopovers>,
        fullscreen_layer: bool,
    }

    impl Render for DockHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let dock_row = div()
                .size_full()
                .flex()
                .items_end()
                .justify_center()
                .pb_4()
                .child(self.dock.clone());
            let body = if self.fullscreen_layer {
                div()
                    .size_full()
                    .child(decibell_ui::layer(
                        1,
                        anchored()
                            .position(point(px(0.), px(0.)))
                            .child(div().w(px(900.)).h(px(640.)).occlude().child(dock_row)),
                    ))
                    .into_any_element()
            } else {
                dock_row.into_any_element()
            };
            div().relative().size_full().child(body).child(self.popovers.clone())
        }
    }

    #[gpui::test]
    fn dock_replaces_spatial_with_soundboard_and_works_in_fullscreen(cx: &mut TestAppContext) {
        probes::enable_for_selftest();
        probes::forget_all();
        let model = cx.update(|cx| {
            decibell_ui::init(cx, decibell_theme::ThemeId::default()).expect("theme and fonts");
            cx.set_reduce_motion(true);
            let model = Model::init(cx, None);
            model.nav.update(cx, |n, cx| n.set_active_view(ActiveView::Voice, cx));
            model
        });
        let (host, cx) = cx.add_window_view(|_, cx| {
            let dock = cx.new(|cx| Dock::new(true, cx));
            let popovers = cx.new(PanelPopovers::new);
            DockHost { dock, popovers, fullscreen_layer: false }
        });
        cx.simulate_resize(size(px(900.), px(640.)));
        cx.run_until_parked();

        // Spatial Audio is gone from the voice dock; Soundboard takes its place.
        assert!(probes::bounds("dock-spatial").is_none(), "dock-spatial should be removed");
        let sb_btn = probes::bounds("dock-soundboard").expect("dock-soundboard should be drawn");

        // Windowed mode: clicking toggles the Soundboard popover open and closed.
        cx.simulate_click(sb_btn.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(cx.update(|_, cx| matches!(VoiceUi::global(cx).read(cx).popover, Some(PanelPopover::Soundboard(_)))));
        assert!(probes::bounds("soundboard-popover").is_some(), "soundboard popover should open");
        cx.simulate_click(sb_btn.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(cx.update(|_, cx| VoiceUi::global(cx).read(cx).popover.is_none()));

        // Fullscreen mode (layer 1): Soundboard button opens the popover above layer 1, and
        // Escape closes the popover before exiting fullscreen.
        probes::forget("soundboard-popover");
        cx.update(|_, cx| {
            model.live.voice.watching.update(cx, |w, cx| w.set_fullscreen(true, cx));
            host.update(cx, |h, cx| {
                h.fullscreen_layer = true;
                h.dock.update(cx, |d, cx| d.set_fullscreen(true, cx));
                cx.notify();
            });
        });
        cx.run_until_parked();
        let fs_sb_btn = probes::bounds("dock-soundboard").expect("dock-soundboard in fullscreen");
        cx.simulate_click(fs_sb_btn.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(cx.update(|_, cx| matches!(VoiceUi::global(cx).read(cx).popover, Some(PanelPopover::Soundboard(_)))));
        assert!(probes::bounds("soundboard-popover").is_some(), "soundboard popover should render in fullscreen");

        // First Escape closes the popover while staying in fullscreen; second Escape exits fullscreen.
        assert!(cx.update(|_, cx| crate::focus::escape(cx)));
        cx.run_until_parked();
        assert!(cx.update(|_, cx| VoiceUi::global(cx).read(cx).popover.is_none()));
        assert!(cx.update(|_, cx| model.live.voice.watching.read(cx).fullscreen));
        assert!(cx.update(|_, cx| crate::focus::escape(cx)));
        assert!(!cx.update(|_, cx| model.live.voice.watching.read(cx).fullscreen));
    }
}
