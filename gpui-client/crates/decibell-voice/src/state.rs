//! The voice feature's own view state, shared by its panes and overlays (what the renderer kept in
//! component state and module variables: the Go Live dialog's `showPicker`, the user panel's
//! popovers, `streamPipHost`'s last rects). One entity, a global; views observe it.

use decibell_model::{Model, Uid};
use decibell_shell::PanelAction;
use gpui::{App, AppContext as _, Bounds, Context, Entity, Global, Pixels, Point};

use crate::focus::StreamGain;

/// A popover the user panel's voice controls opened.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PanelPopover {
    /// The connection-stats popover over the latency readout.
    Stats(Bounds<Pixels>),
    /// Quick stream quality / FPS / audio toggle / change source popover while live.
    StreamControls(Bounds<Pixels>),
    /// The stream-audio app picker over its button.
    StreamAudio(Bounds<Pixels>),
    /// The community Soundboard popover over the Soundboard button.
    Soundboard(Bounds<Pixels>),
    /// Combined Mic & Spatial Audio tabbed popover over the Audio Controls button.
    AudioControls(Bounds<Pixels>),
    /// The device menu of mute (input) or deafen (output): its arrow, or a right click.
    Devices { input: bool, anchor: Bounds<Pixels> },
    /// Right-click context menu on a watched stream tile.
    StreamMenu { owner: Uid, anchor: Point<Pixels>, seq: u64 },
}

/// Whether `GoLiveDialog` is starting a new stream or switching the capture source of a live stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GoLiveMode {
    #[default]
    Start,
    SwitchSource,
}

pub struct VoiceUi {
    /// The Go Live dialog (`CaptureSourcePicker`) is open.
    pub go_live: bool,
    pub go_live_mode: GoLiveMode,
    pub popover: Option<PanelPopover>,
    /// Monotonic counter so each right-click stream menu gets fresh popover placement.
    menu_seq: u64,
    /// Shared stream-audio gain (0–300% perceptual loudness + own-preview mute), kept in sync
    /// across the focused view, the stream tile right-click menu, and `config.json`.
    pub(crate) stream_gain: StreamGain,
    prev_stream_volume: u16,
    /// Where the focused stream's video last sat (window coordinates): the mini-player shrinks out
    /// of it (`recordFullViewRect`).
    pub full_rect: Option<Bounds<Pixels>>,
    /// Where the mini-player last sat: the focused view grows back out of it (`recordMiniRect`).
    pub mini_rect: Option<Bounds<Pixels>>,
    /// When the mini-player last stopped showing (the voice view opened over it): a focused view
    /// made right after grows out of [`Self::mini_rect`].
    pub mini_left: Option<std::time::Instant>,
    /// Screen rect of the stream tile just clicked in the voice grid so `FocusView` can zoom
    /// smoothly out of it into the focused stage.
    tile_focus_rect: Option<(Uid, Bounds<Pixels>, std::time::Instant)>,
    /// Open Advanced with the dialog regardless of the preset (screens and self-tests).
    pub advanced_on_open: Option<bool>,
    /// Last live stream uid considered for PiP (switching streams clears any prior dismissal).
    mini_tracked_stream: Option<Uid>,
    /// Mini player dismissed via `×`: stays hidden (and unloaded while away from voice/call) until
    /// returning to the stream view and leaving again.
    pub mini_dismissed: bool,
    /// Non-stream participant tile currently focused in the community voice view (mutually
    /// exclusive with `watching.focused`).
    pub focused_person: Option<Uid>,
}

impl Default for VoiceUi {
    fn default() -> Self {
        Self {
            go_live: false,
            go_live_mode: GoLiveMode::Start,
            popover: None,
            menu_seq: 0,
            stream_gain: StreamGain::new(),
            prev_stream_volume: 100,
            full_rect: None,
            mini_rect: None,
            mini_left: None,
            tile_focus_rect: None,
            advanced_on_open: None,
            mini_tracked_stream: None,
            mini_dismissed: false,
            focused_person: None,
        }
    }
}

struct Handle(Entity<VoiceUi>);
impl Global for Handle {}

impl VoiceUi {
    pub fn global(cx: &mut App) -> Entity<VoiceUi> {
        if let Some(h) = cx.try_global::<Handle>() {
            return h.0.clone();
        }
        let saved_vol = cx
            .try_global::<Model>()
            .map(|m| m.settings.read(cx).get().stream_volume.min(300))
            .unwrap_or(100);
        let entity = cx.new(|_| VoiceUi {
            stream_gain: StreamGain::with_volume(saved_vol),
            prev_stream_volume: if saved_vol > 0 { saved_vol } else { 100 },
            ..VoiceUi::default()
        });
        cx.set_global(Handle(entity.clone()));
        entity
    }

    pub fn try_global(cx: &App) -> Option<Entity<VoiceUi>> {
        cx.try_global::<Handle>().map(|h| h.0.clone())
    }

    pub fn open_go_live(&mut self, cx: &mut Context<Self>) {
        self.open_go_live_with_mode(GoLiveMode::Start, cx);
    }

    pub fn open_go_live_with_mode(&mut self, mode: GoLiveMode, cx: &mut Context<Self>) {
        if !self.go_live || self.go_live_mode != mode || self.popover.is_some() {
            self.go_live = true;
            self.go_live_mode = mode;
            self.popover = None;
            cx.notify();
        }
    }

    pub fn close_go_live(&mut self, cx: &mut Context<Self>) {
        if self.go_live {
            self.go_live = false;
            self.go_live_mode = GoLiveMode::Start;
            cx.notify();
        }
    }

    /// Toggle a popover (a second click on the same control closes it, as the renderer's
    /// `setShowStats((v) => !v)`).
    pub fn toggle_popover(&mut self, popover: PanelPopover, cx: &mut Context<Self>) {
        let same = matches!(
            (self.popover, popover),
            (Some(PanelPopover::Stats(_)), PanelPopover::Stats(_))
                | (Some(PanelPopover::StreamControls(_)), PanelPopover::StreamControls(_))
                | (Some(PanelPopover::StreamAudio(_)), PanelPopover::StreamAudio(_))
                | (Some(PanelPopover::Soundboard(_)), PanelPopover::Soundboard(_))
                | (Some(PanelPopover::AudioControls(_)), PanelPopover::AudioControls(_))
        ) || self.popover == Some(popover);
        self.popover = if same { None } else { Some(popover) };
        cx.notify();
    }

    /// The voice session ended: the popovers of the session's controls (connection stats, stream
    /// controls, stream audio, stream tile menu) and the Go Live dialog close, as the renderer
    /// unmounts them with its in-session block. A device menu stays (mute and deafen exist outside
    /// voice too).
    pub fn session_ended(&mut self, cx: &mut Context<Self>) {
        let session_popover = matches!(
            self.popover,
            Some(
                PanelPopover::Stats(_)
                    | PanelPopover::StreamControls(_)
                    | PanelPopover::StreamAudio(_)
                    | PanelPopover::Soundboard(_)
                    | PanelPopover::AudioControls(_)
                    | PanelPopover::StreamMenu { .. }
            )
        );
        if session_popover {
            self.popover = None;
        }
        let reset_mini = self.mini_dismissed || self.mini_tracked_stream.is_some();
        let reset_person = self.focused_person.take().is_some();
        self.mini_dismissed = false;
        self.mini_tracked_stream = None;
        if session_popover || self.go_live || reset_mini || reset_person {
            self.go_live = false;
            cx.notify();
        }
    }

    /// Focus (or unfocus with `None`) a normal participant tile in the community voice view.
    pub fn set_focused_person(&mut self, uid: Option<Uid>, cx: &mut Context<Self>) {
        if self.focused_person != uid {
            self.focused_person = uid;
            cx.notify();
        }
    }

    /// Keep the mini-player dismissal state in sync with navigation and the loaded PiP stream:
    /// returning to the stream view (or switching/ending the stream) clears any prior dismissal.
    /// Returns whether the mini player is currently dismissed.
    pub fn sync_mini_dismiss(&mut self, stream: Option<Uid>, away_from_stream: bool, cx: &mut Context<Self>) -> bool {
        let prev = self.mini_dismissed;
        if !away_from_stream || stream != self.mini_tracked_stream {
            self.mini_dismissed = false;
        }
        self.mini_tracked_stream = stream;
        if self.mini_dismissed != prev {
            cx.notify();
        }
        self.mini_dismissed
    }

    /// Dismiss the mini player until returning to the stream view and navigating away again.
    pub fn dismiss_mini(&mut self, cx: &mut Context<Self>) {
        if !self.mini_dismissed {
            self.mini_dismissed = true;
            cx.notify();
        }
    }

    pub fn open_stream_menu(&mut self, owner: Uid, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        self.menu_seq = self.menu_seq.wrapping_add(1);
        self.popover = Some(PanelPopover::StreamMenu { owner, anchor, seq: self.menu_seq });
        cx.notify();
    }

    pub fn set_stream_volume(&mut self, volume: u16, cx: &mut Context<Self>) {
        let volume = volume.min(300);
        if let Some(gain) = self.stream_gain.set(volume) {
            decibell_model::actions::voice::set_stream_volume_setting(volume, cx);
            crate::focus::set_stream_volume(gain, cx);
            cx.notify();
        }
    }

    pub fn toggle_stream_mute(&mut self, cx: &mut Context<Self>) {
        if self.stream_gain.volume > 0 {
            self.prev_stream_volume = self.stream_gain.volume;
            self.set_stream_volume(0, cx);
        } else {
            let back = if self.prev_stream_volume > 0 { self.prev_stream_volume } else { 100 };
            self.set_stream_volume(back, cx);
        }
    }

    pub fn set_preview_mute(&mut self, own: bool, cx: &mut Context<Self>) {
        if let Some(gain) = self.stream_gain.preview(own) {
            crate::focus::set_stream_volume(gain, cx);
        }
    }

    pub fn release_preview_mute(&mut self, cx: &mut Context<Self>) {
        if let Some(gain) = self.stream_gain.release() {
            crate::focus::set_stream_volume(gain, cx);
        }
    }

    pub fn close_popover(&mut self, cx: &mut Context<Self>) {
        if self.popover.take().is_some() {
            cx.notify();
        }
    }

    /// Recorded without a notify: nothing draws from them until the other surface mounts.
    pub fn record_full_rect(&mut self, rect: Bounds<Pixels>) {
        self.full_rect = Some(rect);
    }

    pub fn record_mini_rect(&mut self, rect: Bounds<Pixels>) {
        self.mini_rect = Some(rect);
    }

    /// The mini-player stopped showing.
    pub fn mini_left(&mut self) {
        self.mini_left = Some(std::time::Instant::now());
    }

    /// For a focused view being made now: the mini-player's last rect when the mini-player went
    /// away just before (returning to the voice view out of it), once. The renderer's panel
    /// grows out of `getMiniRect()` on mount.
    pub fn take_grow_from(&mut self) -> Option<Bounds<Pixels>> {
        let left = self.mini_left.take()?;
        (left.elapsed() < std::time::Duration::from_millis(500)).then_some(self.mini_rect).flatten()
    }

    /// Record the grid tile's screen bounds right before focusing `uid`'s stream.
    pub fn record_tile_focus_rect(&mut self, uid: Uid, rect: Bounds<Pixels>) {
        if rect.size.width >= gpui::px(1.) && rect.size.height >= gpui::px(1.) {
            self.tile_focus_rect = Some((uid, rect, std::time::Instant::now()));
        }
    }

    /// Consume the grid tile rect for `uid` when `FocusView` begins focusing it (once, within 500 ms).
    pub fn take_tile_focus_rect(&mut self, uid: Uid) -> Option<Bounds<Pixels>> {
        let (owner, rect, at) = self.tile_focus_rect?;
        if owner == uid && at.elapsed() < std::time::Duration::from_millis(500) {
            self.tile_focus_rect = None;
            Some(rect)
        } else {
            None
        }
    }
}

/// Open the Go Live dialog, as the renderer mounts `CaptureSourcePicker`: its error line and the
/// picked source are component state there, so each opening starts without the last attempt's
/// error or source (unless a start is still under way); the encoder caps load.
pub fn open_go_live(cx: &mut App) {
    crate::codecs::ensure_caps(cx);
    if let Some(model) = cx.try_global::<decibell_model::Model>().cloned() {
        model.live.voice.own_stream.update(cx, |o, cx| {
            if o.phase == decibell_model::live::voice::streams::OwnStreamPhase::Idle {
                o.set_error(None, cx);
                o.set_source(None, cx);
            }
        });
    }
    VoiceUi::global(cx).update(cx, |u, cx| u.open_go_live(cx));
}

/// Open the Go Live dialog in source-switching mode while a stream is live (Windows grid).
pub fn open_go_live_switch_source(cx: &mut App) {
    crate::codecs::ensure_caps(cx);
    if let Some(model) = cx.try_global::<decibell_model::Model>().cloned() {
        model.live.voice.own_stream.update(cx, |o, cx| {
            o.set_error(None, cx);
        });
    }
    VoiceUi::global(cx).update(cx, |u, cx| u.open_go_live_with_mode(GoLiveMode::SwitchSource, cx));
}

/// Open the right-click context menu for a watched stream tile, closing any open user menu.
pub fn open_stream_menu(owner: Uid, anchor: Point<Pixels>, cx: &mut App) {
    if let Some(model) = cx.try_global::<Model>().cloned() {
        model.overlays.update(cx, |o, cx| o.close_context_menu(cx));
    }
    VoiceUi::global(cx).update(cx, |u, cx| u.open_stream_menu(owner, anchor, cx));
}

/// Focus a normal participant tile in the community voice view (clearing any focused stream
/// without stopping active stream watches so watched streams stay at the front of the bottom strip).
pub fn focus_person_tile(uid: Uid, cx: &mut App) {
    if let Some(model) = cx.try_global::<Model>().cloned() {
        model.live.voice.annotations.update(cx, |a, cx| a.set_active(false, cx));
        model.live.voice.watching.update(cx, |w, cx| w.set_focused(None, cx));
    }
    VoiceUi::global(cx).update(cx, |u, cx| u.set_focused_person(Some(uid), cx));
}

/// The user panel's voice controls (registered with the shell in [`crate::init`]).
pub fn panel_action(action: PanelAction, anchor: Bounds<Pixels>, cx: &mut App) {
    let ui = VoiceUi::global(cx);
    match action {
        PanelAction::GoLive => open_go_live(cx),
        PanelAction::StreamControls => {
            crate::codecs::ensure_caps(cx);
            ui.update(cx, |u, cx| u.toggle_popover(PanelPopover::StreamControls(anchor), cx));
        }
        PanelAction::Latency => ui.update(cx, |u, cx| u.toggle_popover(PanelPopover::Stats(anchor), cx)),
        PanelAction::StreamAudio => ui.update(cx, |u, cx| u.toggle_popover(PanelPopover::StreamAudio(anchor), cx)),
        PanelAction::Soundboard => ui.update(cx, |u, cx| u.toggle_popover(PanelPopover::Soundboard(anchor), cx)),
        PanelAction::AudioControls => ui.update(cx, |u, cx| u.toggle_popover(PanelPopover::AudioControls(anchor), cx)),
        PanelAction::InputDevices | PanelAction::OutputDevices => {
            // The menu holds a watch on the device lists while it is open (`menus::PanelPopovers`):
            // they are read again as it opens and follow the devices meanwhile.
            let input = action == PanelAction::InputDevices;
            ui.update(cx, |u, cx| u.toggle_popover(PanelPopover::Devices { input, anchor }, cx));
        }
    }
}

/// One of the popovers [`panel_action`] opens is open (a stream tile's menu isn't the panel's).
pub fn panel_popover_open(cx: &App) -> bool {
    VoiceUi::try_global(cx).is_some_and(|ui| !matches!(ui.read(cx).popover, None | Some(PanelPopover::StreamMenu { .. })))
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, point, px, size};

    use super::*;

    #[gpui::test]
    fn a_second_click_closes_the_popover(cx: &mut TestAppContext) {
        let ui = cx.new(|_| VoiceUi::default());
        let at = Bounds::new(point(px(10.), px(10.)), size(px(20.), px(20.)));
        let moved = Bounds::new(point(px(12.), px(10.)), size(px(20.), px(20.)));
        ui.update(cx, |u, cx| u.toggle_popover(PanelPopover::Stats(at), cx));
        ui.read_with(cx, |u, _| assert!(matches!(u.popover, Some(PanelPopover::Stats(_)))));
        // The same control (its bounds may have moved a pixel): closed.
        ui.update(cx, |u, cx| u.toggle_popover(PanelPopover::Stats(moved), cx));
        ui.read_with(cx, |u, _| assert!(u.popover.is_none()));
        // Opening Go Live closes any popover.
        ui.update(cx, |u, cx| {
            u.toggle_popover(PanelPopover::Devices { input: true, anchor: at }, cx);
            u.open_go_live(cx);
        });
        ui.read_with(cx, |u, _| assert!(u.go_live && u.popover.is_none()));
    }

    #[gpui::test]
    fn the_full_view_grows_out_of_the_mini_player_only_right_after_it_left(cx: &mut TestAppContext) {
        let ui = cx.new(|_| VoiceUi::default());
        let rect = Bounds::new(point(px(900.), px(600.)), size(px(320.), px(180.)));
        ui.update(cx, |u, _| u.record_mini_rect(rect));
        // The mini-player is still showing (or never left): nothing to grow from.
        ui.update(cx, |u, _| assert_eq!(u.take_grow_from(), None));
        // It just left (the voice view opened): once.
        ui.update(cx, |u, _| u.mini_left());
        ui.update(cx, |u, _| assert_eq!(u.take_grow_from(), Some(rect)));
        ui.update(cx, |u, _| assert_eq!(u.take_grow_from(), None));
        // Left long ago (a stream focused later from the grid): no grow.
        ui.update(cx, |u, _| u.mini_left = Some(std::time::Instant::now() - std::time::Duration::from_secs(2)));
        ui.update(cx, |u, _| assert_eq!(u.take_grow_from(), None));
    }

    #[gpui::test]
    fn the_session_ending_closes_its_popovers_and_go_live_but_not_a_device_menu(cx: &mut TestAppContext) {
        let ui = cx.new(|_| VoiceUi::default());
        let at = Bounds::new(point(px(10.), px(10.)), size(px(20.), px(20.)));
        for popover in [PanelPopover::Stats(at), PanelPopover::StreamControls(at), PanelPopover::StreamAudio(at)] {
            ui.update(cx, |u, cx| u.toggle_popover(popover, cx));
            ui.update(cx, |u, cx| u.session_ended(cx));
            ui.read_with(cx, |u, _| assert!(u.popover.is_none(), "{popover:?} outlived the session"));
        }
        ui.update(cx, |u, cx| u.open_go_live_with_mode(GoLiveMode::SwitchSource, cx));
        ui.read_with(cx, |u, _| assert!(u.go_live && u.go_live_mode == GoLiveMode::SwitchSource));
        ui.update(cx, |u, cx| u.close_go_live(cx));
        ui.read_with(cx, |u, _| assert!(!u.go_live && u.go_live_mode == GoLiveMode::Start));
        ui.update(cx, |u, cx| u.open_go_live(cx));
        ui.update(cx, |u, cx| u.session_ended(cx));
        ui.read_with(cx, |u, _| assert!(!u.go_live, "Go Live outlived the session"));
        let menu = PanelPopover::Devices { input: false, anchor: at };
        ui.update(cx, |u, cx| u.toggle_popover(menu, cx));
        ui.update(cx, |u, cx| u.session_ended(cx));
        ui.read_with(cx, |u, _| assert_eq!(u.popover, Some(menu)));

        ui.update(cx, |u, cx| u.open_stream_menu(3, point(px(100.), px(200.)), cx));
        ui.read_with(cx, |u, _| assert!(matches!(u.popover, Some(PanelPopover::StreamMenu { owner: 3, .. }))));
        ui.update(cx, |u, cx| u.set_focused_person(Some(7), cx));
        ui.update(cx, |u, cx| u.session_ended(cx));
        ui.read_with(cx, |u, _| {
            assert!(u.popover.is_none(), "StreamMenu outlived the session");
            assert!(u.focused_person.is_none(), "focused_person outlived the session");
        });
    }

    #[gpui::test]
    fn stream_volume_and_mute_toggle_restores_previous_level(cx: &mut TestAppContext) {
        let ui = cx.new(|_| VoiceUi::default());
        ui.read_with(cx, |u, _| assert_eq!(u.stream_gain.volume, 100));
        ui.update(cx, |u, cx| u.set_stream_volume(45, cx));
        ui.read_with(cx, |u, _| assert_eq!(u.stream_gain.volume, 45));
        ui.update(cx, |u, cx| u.toggle_stream_mute(cx));
        ui.read_with(cx, |u, _| assert_eq!(u.stream_gain.volume, 0));
        ui.update(cx, |u, cx| u.toggle_stream_mute(cx));
        ui.read_with(cx, |u, _| assert_eq!(u.stream_gain.volume, 45));
    }
}
