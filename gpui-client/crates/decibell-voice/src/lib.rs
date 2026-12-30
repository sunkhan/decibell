//! The voice view of the Decibell GPUI client (`electron-client/src/features/voice/`,
//! `features/call/`): what a person sees and does in a voice channel or a DM call.
//!
//! - [`pane::VoicePane`] (`Slot::Voice`): the stage of 16:9 tiles (alone, grid with "+N more" and
//!   the hidden-speaker swap, streams over a people row), the focused stream with its filmstrip
//!   and window fullscreen ([`focus`]), the floating dock.
//! - [`mini::MiniPlayer`] (an overlay): the watched stream floating over every other view.
//! - [`go_live::GoLiveDialog`] (an overlay): presets, Advanced, the stream-audio picker.
//! - [`menus`]: the user menu's voice sections (local mute, volume, voice moderation: joined into
//!   the people crate's menu by the app), the device menus, the connection-stats popover, the
//!   stream-audio popover (the user panel's controls).
//! - [`calls`]: the incoming-call card (an overlay) and the call stage (`Slot::DmCallStage`, hosted
//!   by the DM pane).
//!
//! Streams are drawn by `decibell-video`: one decoder per stream, a [`decibell_video::VideoView`]
//! per place it shows ([`players`]). Layout maths: [`layout`]. Lean rules (CONVENTIONS.md "Voice"):
//! a speaking ring redraws its tile only; no timer without a live reason; a watched stream costs
//! one present per picture.

pub mod annotations;
pub mod calls;
pub mod clip_trimmer;
pub mod clips_view;
pub mod codecs;
pub mod dock;
#[cfg(feature = "fixtures")]
pub mod fixture;
pub mod focus;
pub mod go_live;
pub mod sources;
pub mod layout;
pub mod menus;
pub mod mini;
pub mod pane;
pub mod people;
pub mod players;
pub mod plugin_overlay;
pub mod rewind;
pub mod rewind_bar;
pub mod scrim;
pub mod soundboard_popover;
pub mod spatial;
#[cfg(feature = "fixtures")]
mod screens;
mod selftests;
pub mod state;
pub mod takeover;
pub mod tiles;
pub mod video_events;
pub mod volume;
pub mod zoom;

use gpui::{App, AppContext as _, Global};

pub use video_events::video_event;

/// `DECIBELL_VOICE_TRACE=1`: log each render of the voice views (which view redrew a frame).
pub(crate) fn trace(view: &str) {
    if tracing() {
        log::info!("[voice-trace] render {view}");
    }
}

/// `DECIBELL_VOICE_TRACE=1` is set (a detail is formatted only then).
pub(crate) fn tracing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DECIBELL_VOICE_TRACE").is_some_and(|v| v == "1"))
}

struct Initialized;
impl Global for Initialized {}

/// Once, from the app's `init_features` (and the screens, which a capture builds without it): the
/// voice pane, the overlays, the call stage, the user panel's voice controls, and the stores the
/// views share. A second call does nothing.
pub fn init(cx: &mut App) {
    if cx.has_global::<Initialized>() {
        return;
    }
    cx.set_global(Initialized);
    state::VoiceUi::global(cx);
    video_events::install(cx);
    players::Players::install(cx);
    decibell_shell::register_pane(cx, decibell_shell::Slot::Voice, |_, cx| cx.new(pane::VoicePane::new).into());
    decibell_shell::register_pane(cx, decibell_shell::Slot::Clips, |_, cx| cx.new(clips_view::ServerClipsPane::new).into());
    decibell_shell::register_pane(cx, decibell_shell::Slot::DmCallStage, |_, cx| cx.new(calls::CallStage::new).into());
    // Each overlay watches everything it draws, so it is drawn cached: the main layout renders
    // for every change on its path (a latency readout's), and they replay instead of rendering.
    decibell_shell::register_overlay(cx, |_, cx| CachedOverlay::wrap(cx.new(mini::MiniPlayer::new).into(), cx));
    decibell_shell::register_overlay(cx, |_, cx| CachedOverlay::wrap(cx.new(go_live::GoLiveDialog::new).into(), cx));
    decibell_shell::register_overlay(cx, |_, cx| CachedOverlay::wrap(cx.new(menus::PanelPopovers::new).into(), cx));
    decibell_shell::register_overlay(cx, |_, cx| CachedOverlay::wrap(cx.new(calls::IncomingCall::new).into(), cx));
    decibell_shell::register_overlay(cx, |_, cx| CachedOverlay::wrap(cx.new(clip_trimmer::ClipTrimmerOverlay::new).into(), cx));
    decibell_shell::register_user_panel_action(cx, |action, anchor, _, cx| state::panel_action(action, anchor, cx));
    decibell_shell::register_user_panel_popover_open(cx, state::panel_popover_open);
    // The first voice session needs the codec caps (decode, and the encoder probe for Go Live).
    // When a session ends (left, hung up, disconnected by a moderator), what the renderer draws
    // inside its in-session block goes with it: the connection-stats and stream-audio popovers,
    // and the Go Live dialog (`showPicker && inSession`).
    if let Some(model) = cx.try_global::<decibell_model::Model>().cloned() {
        let mut was_active = model.live.voice.session.read(cx).media_session_active();
        cx.observe(&model.live.voice.session, move |session, cx| {
            let active = session.read(cx).media_session_active();
            if active {
                codecs::ensure_caps(cx);
            } else if was_active {
                state::VoiceUi::global(cx).update(cx, |ui, cx| ui.session_ended(cx));
            }
            was_active = active;
        })
        .detach();
    }
}

/// An overlay drawn cached over the whole window (the shell draws overlays uncached, as children
/// of the main layout): it renders only when it notifies, never because the main layout rendered
/// for something else. Its own root places itself (absolute, deferred layers).
struct CachedOverlay(gpui::AnyView);

impl CachedOverlay {
    fn wrap(inner: gpui::AnyView, cx: &mut App) -> gpui::AnyView {
        cx.new(|_| CachedOverlay(inner)).into()
    }
}

impl gpui::Render for CachedOverlay {
    fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use gpui::Styled as _;
        self.0.clone().cached(gpui::StyleRefinement::default().absolute().top_0().left_0().size_full())
    }
}

/// The voice feature's screens (with the `fixtures` feature).
pub fn screens() -> Vec<decibell_harness::Screen> {
    #[cfg(feature = "fixtures")]
    return screens::screens();
    #[cfg(not(feature = "fixtures"))]
    Vec::new()
}

/// The voice feature's self-tests (each starts the app in a child process against the local
/// stack; see `selftests.rs`).
pub fn selftests() -> Vec<decibell_harness::SelfTest> {
    selftests::selftests()
}

/// The checks `decibell --check <name>` runs inside the signed-in app.
pub fn checks() -> Vec<decibell_harness::SelfTest> {
    selftests::checks()
}
