//! The focused stream (`StreamViewPanel.tsx`): the watched stream fills almost the whole voice
//! view (only the bottom control dock remains); overlays fade in with the pointer and out 2.5 s
//! after it rests; window fullscreen puts it over the whole window with its own dock. A click on
//! the video goes back to the grid (Esc too); in fullscreen a double click or Esc leaves
//! fullscreen.
//!
//! The overlays' hide timer exists only while they show; the stats overlay refreshes twice a
//! second only while it is open (its numbers are on screen). The video itself costs one present
//! per picture: nothing here redraws for a frame.
//!
//! In fullscreen the mouse cursor goes with the overlays (`cursor-none` while they are hidden):
//! the same one-shot timer, re-armed by pointer movement only, hides it
//! (`App::hide_cursor_until_mouse_moves`, GPUI patch `0013`), and the platform shows it again
//! when the pointer next moves, which is also what brings the overlays back.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use decibell_common::{NicknameWatch, UserAvatar, Watch, display_name, user_name};
use decibell_model::live::voice::streams::StreamInfo;
use decibell_model::{Model, Uid, actions};
use decibell_ui::motion::{self, Transition};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, title_tooltip};
use decibell_video::{Fit, StatsSampler, StreamRates, VideoHub, VideoView, Viewer};
use gpui::{
    App, ClickEvent, Context, IntoElement, MouseButton, MouseDownEvent, Render, SharedString, Subscription, Task,
    Window, canvas, div, prelude::*, px,
};

use crate::dock::{Tone, dock_button, dock_divider};
use crate::scrim::{self, LiveSize, black, white};
use crate::state::VoiceUi;
use crate::video_events::{StreamStateChanged, StreamStates};
use crate::volume::VolumeControl;

/// Overlays hide after the pointer has been still this long.
pub const OVERLAY_HIDE: Duration = Duration::from_millis(2500);
/// The stats overlay's refresh while it is open (the renderer published stats every 500 ms).
pub const STATS_REFRESH: Duration = Duration::from_millis(500);

pub struct FocusView {
    /// The stream on stage, and the viewer this view holds of it.
    shown: Option<(Uid, Viewer)>,
    /// `watching.fullscreen` at the last look (entering it arms the overlays' timer).
    fullscreen: bool,
    overlay: bool,
    hide_timer: Option<Task<()>>,
    stats: bool,
    stats_timer: Option<Task<()>>,
    sampler: StatsSampler,
    rates: Option<StreamRates>,
    /// The owner's nickname in the voice session's community (the label).
    nickname: NicknameWatch,
    /// The available non-fullscreen stage area (inside padding), as last laid out.
    stage_size: (f32, f32),
    measured: Rc<Cell<(f32, f32)>>,
    /// Window-space origin of the inner non-fullscreen stage box, so tile-focus grow renders
    /// in-tree beneath `VoicePane`'s floating header and bottom control dock.
    stage_origin: Rc<Cell<Option<gpui::Point<gpui::Pixels>>>>,
    /// Growing the video back out of the mini-player (returning to the voice view out of it).
    grow: Option<Grow>,
    /// The video's tab stop outside fullscreen (Enter / Space: back to the grid, as its click; the
    /// context-menu key or Shift+F10: the stream menu, as its right click).
    focus: gpui::FocusHandle,
    /// Where the video was laid out: a stream menu opened from the keyboard sits at its middle.
    bounds: decibell_common::BoundsCell,
    pointer_lock_active: bool,
    cursor_clip_active: Rc<Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    takeover_was_engaged: bool,
    _subs: Vec<Subscription>,
    _watch: Watch,
}

/// Animates the video card smoothly from an origin rect (`from`: either the mini-player or a
/// clicked grid stream tile) to its focused stage rect (`to`) in a layer. Frames only while moving.
struct Grow {
    from: gpui::Bounds<gpui::Pixels>,
    /// The video box's own rect, once laid out (the animation starts the frame after).
    to: Rc<Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    started: Option<std::time::Instant>,
    /// True when zooming out of a grid tile (smooth deceleration); false for mini-player spring.
    from_tile: bool,
}

/// `transform 340ms cubic-bezier(0.34, 1.32, 0.64, 1)` (the mini-player's own entrance curve).
const GROW: Duration = Duration::from_millis(340);
const GROW_EASE: motion::CubicBezier = motion::CubicBezier::new(0.34, 1.32, 0.64, 1.);
/// Smooth zoom-expand when clicking a stream tile in the voice grid.
const TILE_FOCUS: Duration = Duration::from_millis(260);
const TILE_FOCUS_EASE: motion::CubicBezier = motion::CubicBezier::new(0.22, 1.0, 0.36, 1.0);

impl FocusView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let voice = model.live.voice.clone();
        let states = StreamStates::global(cx);
        let ui = VoiceUi::global(cx);
        let mut last_vol = ui.read(cx).stream_gain.volume;
        let subs = vec![
            cx.observe(&voice.watching, |this, _, cx| this.follow(cx)),
            cx.observe(&voice.streams, |this, _, cx| this.follow(cx)),
            cx.observe(&voice.session, |_, _, cx| cx.notify()),
            cx.observe(&voice.takeover, |_, _, cx| cx.notify()),
            cx.observe(&model.live.friends, |_, _, cx| cx.notify()),
            cx.observe(&ui, move |_, ui, cx| {
                let vol = ui.read(cx).stream_gain.volume;
                if vol != last_vol {
                    last_vol = vol;
                    cx.notify();
                }
            }),
        ];
        let mut watch = Watch::new();
        watch
            .event(&states, cx, |this: &mut Self, e: &StreamStateChanged| this.focused() == Some(e.0))
            .people(cx, |this: &Self, uid| this.focused() == Some(uid));
        let mut this = Self {
            shown: None,
            fullscreen: false,
            overlay: false,
            hide_timer: None,
            stats: false,
            stats_timer: None,
            sampler: StatsSampler::new(),
            rates: None,
            nickname: NicknameWatch::default(),
            stage_size: (0., 0.),
            measured: Rc::new(Cell::new((0., 0.))),
            stage_origin: Rc::new(Cell::new(None)),
            grow: None,
            focus: cx.focus_handle().tab_index(0).tab_stop(true),
            bounds: decibell_common::BoundsCell::new(),
            pointer_lock_active: false,
            cursor_clip_active: Rc::new(Cell::new(None)),
            takeover_was_engaged: false,
            _subs: subs,
            _watch: watch,
        };
        // Dropped while our own preview has the gain at 0 (the watch list emptied: Stop watching,
        // Stop sharing, leaving): put the slider's value back, as the renderer's unmount cleanup
        // does, or every stream watched later is silent while its slider shows 100 %.
        cx.on_release(|_, cx| {
            if let Some(ui) = VoiceUi::try_global(cx) {
                ui.update(cx, |u, cx| u.release_preview_mute(cx));
            }
        })
        .detach();
        this.follow(cx);
        // Mount check for mini-player grow (tile-focus grow is armed inside `follow`).
        if this.grow.is_none() && this.shown.is_some() && !cx.reduce_motion() {
            let from = crate::state::VoiceUi::try_global(cx).and_then(|ui| ui.update(cx, |u, _| u.take_grow_from()));
            this.grow = from
                .filter(|r| r.size.width >= px(1.))
                .map(|from| Grow { from, to: Rc::default(), started: None, from_tile: false });
        }
        this
    }

    /// Pre-seeds the inner stage origin & size from `VoicePane`'s body bounds so tile-focus
    /// animations can start on frame 0 with no 1-frame flash before the first layout pass.
    pub fn seed_stage_bounds(&mut self, body_bounds: gpui::Bounds<gpui::Pixels>) {
        const PAD: f32 = 16.;
        let w = (f32::from(body_bounds.size.width) - 2. * PAD).floor().max(0.);
        let h = (f32::from(body_bounds.size.height) - 2. * PAD).floor().max(0.);
        if w > 0. && h > 0. {
            self.stage_origin.set(Some(body_bounds.origin + gpui::point(px(PAD), px(PAD))));
            self.measured.set((w, h));
            self.stage_size = (w, h);
        }
    }

    fn focused(&self) -> Option<Uid> {
        self.shown.as_ref().map(|(uid, _)| *uid)
    }

    /// Hold a viewer of the focused stream (the new one before the old one goes).
    fn follow(&mut self, cx: &mut Context<Self>) {
        let model = Model::global(cx).clone();
        let voice = &model.live.voice;
        let me = model.auth.read(cx).uid;
        let (connected, in_call) = {
            let s = voice.session.read(cx);
            (s.connected(), s.call_peer.is_some())
        };
        let live: HashSet<Uid> =
            voice.streams.read(cx).session(connected.as_ref(), in_call).iter().map(|s| s.owner_uid).collect();
        let focused = voice.watching.read(cx).focused.filter(|u| live.contains(u));
        self.nickname.follow(connected.as_ref().map(|k| k.0), focused.unwrap_or(0), cx);
        // Entering fullscreen: the overlays show for their 2.5 s and then go with the cursor,
        // also when the pointer never moves again (the button that was under it moved away).
        let fullscreen = voice.watching.read(cx).fullscreen && focused.is_some();
        if std::mem::replace(&mut self.fullscreen, fullscreen) != fullscreen && fullscreen {
            self.poke(cx);
        }
        if focused != self.focused() {
            self.shown = focused.map(|uid| (uid, crate::players::viewer(uid, cx)));
            self.sampler = StatsSampler::new();
            self.rates = None;
            if let Some(uid) = focused {
                if !cx.reduce_motion() {
                    let from_tile = crate::state::VoiceUi::try_global(cx)
                        .and_then(|ui| ui.update(cx, |u, _| u.take_tile_focus_rect(uid)));
                    if let Some(from) = from_tile.filter(|r| r.size.width >= px(1.)) {
                        self.grow = Some(Grow { from, to: Rc::default(), started: None, from_tile: true });
                    }
                }
            } else {
                self.grow = None;
            }
            if self.shown.is_none() {
                self.stats_timer = None;
                self.hide_timer = None;
            } else if self.stats && self.stats_timer.is_none() {
                self.start_stats_timer(cx);
            }
            // Our own preview: the (global) stream-audio gain is muted while it shows, restored
            // when it goes (switching to someone else's, or leaving).
            let own = focused == Some(me) && me > 0;
            VoiceUi::global(cx).update(cx, |u, cx| u.set_preview_mute(own, cx));
            cx.notify();
        }
    }

    /// Pointer moved over the video: show the overlays, hide them after it rests.
    fn poke(&mut self, cx: &mut Context<Self>) {
        if !self.overlay {
            self.overlay = true;
            cx.notify();
        }
        self.hide_timer = Some(cx.spawn(async |this, cx| {
            cx.background_executor().timer(OVERLAY_HIDE).await;
            let _ = this.update(cx, |this, cx| {
                this.hide(cx);
                // The pointer rested on the video: in fullscreen the cursor goes too.
                rest_cursor(cx);
            });
        }));
    }

    fn hide(&mut self, cx: &mut Context<Self>) {
        self.hide_timer = None;
        if self.overlay {
            self.overlay = false;
            cx.notify();
        }
    }

    fn start_stats_timer(&mut self, cx: &mut Context<Self>) {
        self.sample(cx);
        self.stats_timer = Some(cx.spawn(async |this, cx| {
            loop {
                cx.background_executor().timer(STATS_REFRESH).await;
                if this.update(cx, |this, cx| this.sample(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    fn toggle_stats(&mut self, cx: &mut Context<Self>) {
        self.stats = !self.stats;
        self.stats_timer = None;
        if self.stats && self.shown.is_some() {
            self.start_stats_timer(cx);
        }
        cx.notify();
    }

    fn sample(&mut self, cx: &mut Context<Self>) {
        if let Some((_, viewer)) = &self.shown {
            let stats = viewer.stream().stats();
            self.rates = Some(self.sampler.sample(&stats));
            cx.notify();
        }
    }

    fn set_volume(&mut self, volume: u16, cx: &mut Context<Self>) {
        VoiceUi::global(cx).update(cx, |u, cx| u.set_stream_volume(volume, cx));
    }

    fn toggle_volume_mute(&mut self, cx: &mut Context<Self>) {
        VoiceUi::global(cx).update(cx, |u, cx| u.toggle_stream_mute(cx));
    }

    fn set_stage_size(&mut self, size: (f32, f32), cx: &mut Context<Self>) {
        if self.stage_size != size {
            self.stage_size = size;
            cx.notify();
        }
    }
}

/// The footage's dimensions in pixels: the live decoded picture first (exact even after a
/// mid-stream resize), falling back to the stream's announced resolution while the first frame is
/// loading, and finally `16:9` if neither is known yet.
fn stream_dimensions(picture: Option<(u32, u32)>, stats: (u32, u32), info: &StreamInfo) -> (u32, u32) {
    if let Some((w, h)) = picture.filter(|&(w, h)| w > 0 && h > 0) {
        return (w, h);
    }
    if stats.0 > 0 && stats.1 > 0 {
        return stats;
    }
    if info.width > 0 && info.height > 0 {
        return (info.width, info.height);
    }
    (16, 9)
}

/// The non-fullscreen focused card's outer size (px): aspect-matched to the stream's footage
/// `picture` inside the available stage box `avail`, accounting for the card's `border` (1 px on
/// each side) so the inner video area matches the footage aspect ratio with no letterbox or
/// pillarbox bars.
///
/// Returns `None` before the stage has been measured.
pub(crate) fn fit_card(avail: (f32, f32), picture: (u32, u32), border: f32) -> Option<(f32, f32)> {
    let (avail_w, avail_h) = avail;
    if avail_w <= 0. || avail_h <= 0. {
        return None;
    }
    let (pw, ph) = match picture {
        (w, h) if w > 0 && h > 0 => (w as f32, h as f32),
        _ => (16., 9.),
    };
    let max_inner_w = (avail_w - 2. * border).max(1.);
    let max_inner_h = (avail_h - 2. * border).max(1.);
    let scale = (max_inner_w / pw).min(max_inner_h / ph);
    let inner_w = (pw * scale).round().clamp(1., max_inner_w);
    let inner_h = (ph * scale).round().clamp(1., max_inner_h);
    Some(((inner_w + 2. * border).min(avail_w), (inner_h + 2. * border).min(avail_h)))
}

/// The pointer has rested over a stream for [`OVERLAY_HIDE`] and the overlays went: while the
/// stream fills the window (`watching.fullscreen`) the mouse cursor is hidden until it moves
/// (`StreamViewPanel.tsx`: `cursor-none` while fullscreen and the overlays are hidden).
pub fn rest_cursor(cx: &mut App) {
    let fullscreen = cx.try_global::<Model>().is_some_and(|m| m.live.voice.watching.read(cx).fullscreen);
    if fullscreen {
        cx.hide_cursor_until_mouse_moves();
        CURSOR_RESTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Times [`rest_cursor`] hid the cursor (self-tests).
pub static CURSOR_RESTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Times the focused view grew out of the mini-player (self-tests).
pub static GROWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// With test probes on: the focused stream's video (the voice view's or a call's) as a tab stop,
    /// by owner ([`focused_stage_stream`]).
    static STAGE_FOCUS: std::cell::RefCell<Option<(Uid, gpui::FocusHandle)>> = const { std::cell::RefCell::new(None) };
}

/// Records the stage's focused stream video and its tab stop (with test probes on).
pub(crate) fn record_stage_focus(uid: Uid, focus: &gpui::FocusHandle) {
    if decibell_shell::probes::enabled() {
        STAGE_FOCUS.with(|s| *s.borrow_mut() = Some((uid, focus.clone())));
    }
}

/// Whose focused stream video holds the keyboard focus (with test probes on; none otherwise).
pub fn focused_stage_stream(window: &Window) -> Option<Uid> {
    STAGE_FOCUS.with(|s| s.borrow().as_ref().filter(|(_, focus)| focus.is_focused(window)).map(|(uid, _)| *uid))
}

/// The global stream-audio gain as the focused view drives it: the linear `0%–300%`
/// perceptual loudness slider, and whether the preview of our own stream holds it at 0.
/// Each change returns the linear amplitude gain to hand the core when it moves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct StreamGain {
    /// The slider, `0..=300` perceptual loudness percent (default `100` = 0 dB).
    pub volume: u16,
    preview_muted: bool,
}

impl StreamGain {
    pub fn new() -> Self {
        Self::with_volume(100)
    }

    pub fn with_volume(volume: u16) -> Self {
        Self { volume: volume.min(300), preview_muted: false }
    }

    /// The focused stream changed: 0 while it is our own, the slider's value when it stops being.
    pub fn preview(&mut self, own: bool) -> Option<f64> {
        if own == self.preview_muted {
            return None;
        }
        self.preview_muted = own;
        Some(if own { 0. } else { self.level() })
    }

    /// The slider moved.
    pub fn set(&mut self, volume: u16) -> Option<f64> {
        let volume = volume.min(300);
        if self.volume == volume {
            return None;
        }
        self.volume = volume;
        Some(self.level())
    }

    /// The view goes (the renderer's unmount cleanup, which exists only while the preview is
    /// ours): exactly the slider's value back, or nothing when the preview didn't touch the gain.
    pub fn release(&mut self) -> Option<f64> {
        self.preview(false)
    }

    fn level(&self) -> f64 {
        decibell_model::live::voice::gain::percent_to_gain(self.volume as f64)
    }
}

/// The last stream-audio gain handed to the core, for the self-tests (the core has no getter).
pub use decibell_model::actions::voice::stream_gain_sent;

/// The global stream-audio gain: to the running engine, and kept by the model for every engine
/// after it (a rejoin, a channel switch, a DM call: audit 2, L-4).
pub fn set_stream_volume(volume: f64, cx: &mut App) {
    decibell_model::actions::voice::set_stream_gain(volume, cx);
}

/// Escape while the voice view shows a focused stream steps back: fullscreen → the panel → the
/// grid (`StreamViewPanel`'s keydown listener on `window`). The root calls it for an Escape
/// nothing focused took (a dialog, a menu, a text field come first); true when it was used. A
/// listener of this view's own missed the Escape in fullscreen, where the view draws in a layer.
pub fn escape(cx: &mut App) -> bool {
    let Some(model) = cx.try_global::<Model>().cloned() else { return false };
    let (focused, fullscreen) = {
        let w = model.live.voice.watching.read(cx);
        (w.focused, w.fullscreen)
    };
    if focused.is_none() || model.nav.read(cx).active_view != decibell_model::stores::navigation::ActiveView::Voice {
        return false;
    }
    if fullscreen {
        set_fullscreen(false, cx);
    } else {
        back_to_grid(cx);
    }
    true
}

fn back_to_grid(cx: &mut App) {
    let model = Model::global(cx).clone();
    let fullscreen = model.live.voice.watching.read(cx).fullscreen;
    model.live.voice.watching.update(cx, |w, cx| {
        if fullscreen {
            w.set_fullscreen(false, cx);
        }
        w.set_focused(None, cx);
    });
}

fn set_fullscreen(on: bool, cx: &mut App) {
    let model = Model::global(cx).clone();
    model.live.voice.watching.update(cx, |w, cx| w.set_fullscreen(on, cx));
}

/// The square button over video (`OverlayButton`): `h-8 w-8 rounded-sm border border-white/10`,
/// `bg-black/70 text-white hover:bg-black/85`, or the accent while active.
pub fn overlay_button(
    id: &'static str,
    title: &'static str,
    icon: IconName,
    active: bool,
    cx: &App,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let theme = cx.theme();
    let (bg, hover, fg) = if active {
        (theme.color_accent, theme.color_accent, theme.color_on_accent)
    } else {
        (black(0.7), black(0.85), white(1.))
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .size_8()
        .items_center()
        .justify_center()
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(white(0.1))
        .bg(bg)
        .hover(move |s| s.bg(hover))
        .cursor_pointer()
        .tooltip(title_tooltip(title))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_: &ClickEvent, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        })
        .relative()
        .children(decibell_shell::probes::probe(id))
        .child(Icon::new(icon).size(px(16.)).color(fg))
}

/// `StreamStatsOverlay`: `min-w-[150px] rounded-md border border-white/10 bg-black/70 px-3 py-2
/// font-mono text-[11px] leading-relaxed text-white/90 shadow-float`. One row more than the
/// renderer's: how the stream is decoded (hardware / software), and for our own stream the
/// encoder, which the native client reports (the owner's "report which path is in use").
pub fn stats_overlay(info: &StreamInfo, viewer: &Viewer, rates: Option<StreamRates>, encoder: Option<SharedString>, cx: &App) -> impl IntoElement {
    let stats = viewer.stream().stats();
    let theme = cx.theme();
    let codec = stats.codec.map(|c| c.label()).unwrap_or_else(|| scrim::short_codec(info.current_codec).unwrap_or("—"));
    let resolution = if stats.width > 0 { format!("{}×{}", stats.width, stats.height) } else { "—".into() };
    let rates = rates.unwrap_or_default();
    let mut rows: Vec<(&str, String, bool)> = vec![
        ("Codec", codec.to_string(), false),
        ("Resolution", resolution, false),
        ("Input", format!("{} fps", rates.input_fps.round()), false),
        ("Decode", format!("{} fps", rates.decoded_fps.round()), false),
        ("Queue", stats.queue.to_string(), stats.queue > 3),
        ("Dropped", decibell_model::regional::Regional::get().group(stats.dropped), stats.dropped > 0),
        ("Path", stats.path.map(|p| p.label().to_string()).unwrap_or_else(|| "—".into()), false),
    ];
    if let Some(encoder) = encoder.filter(|e| !e.is_empty()) {
        rows.push(("Encoder", encoder.to_string(), false));
    }
    div()
        .min_w(px(150.))
        .rounded(theme.radius_md)
        .border_1()
        .border_color(white(0.1))
        .bg(black(0.7))
        .px_3()
        .py_2()
        .shadow(theme.shadow_float.clone())
        .children(rows.into_iter().map(|(k, v, warn)| {
            div()
                .flex()
                .justify_between()
                .gap_4()
                .child(Label::new(k).font(FontRole::Mono).size(11.).line_height(17.875).color(white(0.5)))
                .child(
                    Label::new(SharedString::from(v))
                        .font(FontRole::Mono)
                        .size(11.)
                        .line_height(17.875)
                        .color(if warn { theme.color_warning } else { white(0.9) }),
                )
        }))
}

impl Render for FocusView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("FocusView");
        let model = Model::global(cx).clone();
        let me = model.auth.read(cx).uid;
        let fullscreen = model.live.voice.watching.read(cx).fullscreen;
        let (connected, in_call, muted, deafened, muted_speaking) = {
            let s = model.live.voice.session.read(cx);
            (s.connected(), s.call_peer.is_some(), s.muted, s.deafened, s.muted_speaking)
        };
        let speak_blocked = decibell_shell::speak_blocked(&model, cx);
        let Some((uid, viewer)) = self.shown.clone() else {
            crate::takeover::sync_cursor_clip(&self.cursor_clip_active, None, window);
            crate::takeover::sync_pointer_lock(&mut self.pointer_lock_active, false, window);
            self.takeover_was_engaged = false;
            return div().size_full().into_any_element();
        };
        let Some(info) = model.live.voice.streams.read(cx).session(connected.as_ref(), in_call).into_iter().find(|s| s.owner_uid == uid)
        else {
            crate::takeover::sync_cursor_clip(&self.cursor_clip_active, None, window);
            crate::takeover::sync_pointer_lock(&mut self.pointer_lock_active, false, window);
            self.takeover_was_engaged = false;
            return div().size_full().into_any_element();
        };
        let own = uid == me;
        record_stage_focus(uid, &self.focus);
        let server = connected.as_ref().map(|k| k.0);
        let owner_name = user_name(uid, &info.owner_name, cx);
        let shown_name = display_name(server, uid, &owner_name, cx);
        let label: SharedString = if own { "Your screen".into() } else { format!("{shown_name}'s screen").into() };
        decibell_shell::probes::text("focus-label", &label);
        let state = StreamStates::global(cx).read(cx).get(uid);
        let (has_picture, stalled) = (state.picture.is_some(), state.stalled && viewer.stream().is_stalled());
        let stats = viewer.stream().stats();
        let picture_size = stream_dimensions(state.picture, (stats.width, stats.height), &info);
        let fitted = (!fullscreen).then(|| fit_card(self.stage_size, picture_size, 1.)).flatten();
        let video_fit = if !fullscreen && fitted.is_some() && has_picture { Fit::Cover } else { Fit::Contain };
        let encoder = own.then(|| model.live.voice.own_stream.read(cx).live().map(|l| l.encoder.clone())).flatten();
        let show_volume = !own && info.has_audio;
        // The overlays fade in 150 ms (`transition-opacity duration-150`): frames only while
        // they move.
        let t = motion::transition_flag(window, cx, "focus-overlay", self.overlay, Transition::new(150, motion::EASE));
        decibell_shell::probes::flag("focus-overlay", self.overlay);
        let show_muted_bubble = fullscreen && decibell_shell::shows_muted_bubble(muted_speaking, speak_blocked) && t > 0.;
        decibell_shell::probes::flag("fs-muted-speaking-shown", show_muted_bubble);
        let radius = cx.theme().radius_lg;
        // Where the video sits, for the mini-player's shrink (and the grow out of it).
        let ui = VoiceUi::try_global(cx);
        let grow_to = self.grow.as_ref().map(|g| g.to.clone());
        let rect_ready = fullscreen || fitted.is_some();
        let record = canvas(
            move |bounds, window, cx| {
                if !rect_ready {
                    return;
                }
                if let Some(ui) = &ui {
                    ui.update(cx, |u, _| u.record_full_rect(bounds));
                }
                if let Some(to) = &grow_to
                    && to.get().is_none()
                {
                    to.set(Some(bounds));
                    window.request_animation_frame();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        // The grow out of the mini-player or a grid stream tile: where the video is this frame
        // (None: in its place). Tile-focus renders in-tree (`grow_inline`) so `VoicePane`'s
        // floating header and bottom control dock remain painted in front throughout the zoom;
        // mini-player grow uses a deferred layer so it can travel across pane boundaries.
        let mut grow_layer = None;
        let mut grow_inline = None;
        let mut growing = false;
        if let Some(grow) = &mut self.grow {
            growing = true;
            let from_tile = grow.from_tile;
            let inline_origin = (from_tile && !fullscreen).then(|| self.stage_origin.get()).flatten();
            let build_card = |size: gpui::Size<gpui::Pixels>, fit: Fit, cx: &App| {
                div()
                    .w(size.width)
                    .h(size.height)
                    .overflow_hidden()
                    .rounded(radius)
                    .border_1()
                    .border_color(cx.theme().color_border)
                    .bg(black(1.))
                    .shadow(cx.theme().shadow_float.clone())
                    .child(VideoView::new(&viewer).fit(fit).rounded(radius - px(1.)))
            };
            match grow.to.get() {
                None => {
                    // Waiting one frame for `record` to capture the target rect: hold the card at
                    // `from` in-tree so there's no blank flash before the zoom begins.
                    if let Some(origin) = inline_origin {
                        let fit = if has_picture { Fit::Cover } else { Fit::Contain };
                        grow_inline = Some(
                            div()
                                .absolute()
                                .left(grow.from.left() - origin.x)
                                .top(grow.from.top() - origin.y)
                                .child(build_card(grow.from.size, fit, cx)),
                        );
                    }
                }
                Some(to) => {
                    let started = *grow.started.get_or_insert_with(|| {
                        if !from_tile {
                            GROWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        std::time::Instant::now()
                    });
                    let dur = if from_tile { TILE_FOCUS } else { GROW };
                    let ease = if from_tile { TILE_FOCUS_EASE } else { GROW_EASE };
                    let t = (started.elapsed().as_secs_f32() / dur.as_secs_f32()).min(1.);
                    if t >= 1. {
                        growing = false;
                    } else {
                        let e = ease.y(t as f64) as f32;
                        let lerp = |a: gpui::Pixels, b: gpui::Pixels| a + (b - a) * e;
                        let (from, at) = (grow.from, gpui::point(lerp(grow.from.left(), to.left()), lerp(grow.from.top(), to.top())));
                        let size = gpui::size(lerp(from.size.width, to.size.width), lerp(from.size.height, to.size.height));
                        let fit = if from_tile && has_picture { Fit::Cover } else { Fit::Contain };
                        let card = build_card(size, fit, cx);
                        if let Some(origin) = inline_origin {
                            grow_inline = Some(
                                div()
                                    .absolute()
                                    .left(at.x - origin.x)
                                    .top(at.y - origin.y)
                                    .child(card),
                            );
                        } else {
                            grow_layer = Some(decibell_ui::layer(5, gpui::anchored().position(at).child(card)));
                        }
                        window.request_animation_frame();
                    }
                }
            }
        }
        if !growing && self.grow.take().is_some() {
            window.request_animation_frame();
        }

        let own_uid = model.auth.read(cx).uid;
        let is_own_stream = uid == own_uid;
        let (takeover_kbm, takeover_engaged, takeover_relative, takeover_confine) = {
            let t = model.live.voice.takeover.read(cx);
            (
                t.has_kb_mouse(uid),
                t.is_engaged(uid),
                t.is_relative_mouse(uid),
                t.is_confine_cursor(uid),
            )
        };
        let kbm_engaged_now = takeover_kbm && takeover_engaged;
        if kbm_engaged_now && !window.is_window_active() {
            window.defer(cx, |_, cx| decibell_model::actions::takeover::viewer_set_engaged(false, cx));
        } else if kbm_engaged_now && !self.takeover_was_engaged {
            window.focus(&self.focus, cx);
        }
        self.takeover_was_engaged = kbm_engaged_now && window.is_window_active();
        let want_pointer_lock =
            takeover_kbm && takeover_engaged && takeover_relative && window.is_window_active();
        let want_cursor_clip = takeover_kbm
            && takeover_engaged
            && !takeover_relative
            && takeover_confine
            && !growing
            && window.is_window_active();
        if !want_cursor_clip {
            crate::takeover::sync_cursor_clip(&self.cursor_clip_active, None, window);
        }
        crate::takeover::sync_pointer_lock(&mut self.pointer_lock_active, want_pointer_lock, window);
        let theme = cx.theme();
        let (stream_w, stream_h) = picture_size;
        let bounds_for_move = self.bounds.clone();
        let bounds_for_down = self.bounds.clone();
        let bounds_for_rdown = self.bounds.clone();
        let bounds_for_rdown_fs = self.bounds.clone();
        let bounds_for_mdown = self.bounds.clone();
        let bounds_for_x1 = self.bounds.clone();
        let bounds_for_x2 = self.bounds.clone();
        let focus_handle = self.focus.clone();
        let takeover_btn = crate::takeover::viewer_action_button(
            uid,
            &label,
            info.takeover_enabled,
            info.takeover_friends_only,
            is_own_stream,
            cx,
        );
        let takeover_chip = crate::takeover::viewer_status_chip(uid, &label, cx);

        let overlay_t = if growing { 0. } else { t };
        // Keep top pills clear of the voice view's floating top header when the focused video
        // reaches near the top edge (not applicable in fullscreen where that header is hidden).
        let top_inset = if fullscreen {
            12.
        } else {
            let card_h = fitted.map(|(_, h)| h).unwrap_or(self.stage_size.1);
            let video_top = 16. + ((self.stage_size.1 - card_h) / 2.).max(0.);
            (54. - video_top).max(12.)
        };

        let video_box = div()
            .id("focus-video")
            .relative()
            .flex()
            .map(|this| match fitted {
                Some((w, h)) => this.flex_none().w(px(w)).h(px(h)),
                None if fullscreen => this.flex_1().min_h_0().min_w_0(),
                None => this.size_full(),
            })
            .items_center()
            .justify_center()
            .overflow_hidden()
            .when(!growing, |this| this.bg(black(1.)))
            .child(self.bounds.probe())
            .when(!fullscreen, |this| {
                let bounds = self.bounds.clone();
                crate::tiles::tab_stop(this.track_focus(&self.focus), &[], cx)
                    .cursor_pointer()
                    .rounded(radius)
                    .when(!growing, |this| {
                        this.border_1()
                            .border_color(if takeover_engaged { theme.color_accent } else { theme.color_border })
                    })
                    .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        if !crate::takeover::handle_viewer_mouse_down(uid, bounds_for_rdown.get(), stream_w, stream_h, e, cx) {
                            crate::state::open_stream_menu(uid, e.position, cx);
                        }
                    })
                    // The keyboard's way to the same menu (audit 2, D-7).
                    .on_key_down(move |e: &gpui::KeyDownEvent, window, cx| {
                        if crate::takeover::handle_viewer_key_down(uid, e, window, cx) {
                            cx.stop_propagation();
                            return;
                        }
                        if decibell_ui::opens_context_menu(&e.keystroke) {
                            cx.stop_propagation();
                            crate::state::open_stream_menu(uid, bounds.get().center(), cx);
                        }
                    })
                    .on_click(move |e: &ClickEvent, _, cx| {
                        if !takeover_kbm && e.click_count() == 1 {
                            back_to_grid(cx)
                        }
                    })
            })
            .when(fullscreen, |this| {
                // `cursor-none` while the overlays are hidden: `rest_cursor`, from the hide timer.
                this.track_focus(&self.focus)
                    .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| {
                        if crate::takeover::handle_viewer_mouse_down(uid, bounds_for_rdown_fs.get(), stream_w, stream_h, e, cx) {
                            cx.stop_propagation();
                        }
                    })
                    .on_key_down(move |e: &gpui::KeyDownEvent, window, cx| {
                        if crate::takeover::handle_viewer_key_down(uid, e, window, cx) {
                            cx.stop_propagation();
                        }
                    })
                    .on_click(move |e: &ClickEvent, _, cx| {
                        if !takeover_kbm && e.click_count() == 2 {
                            set_fullscreen(false, cx)
                        }
                    })
            })
            .on_key_up(move |e: &gpui::KeyUpEvent, _, cx| {
                if crate::takeover::handle_viewer_key_up(uid, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_modifiers_changed(move |e: &gpui::ModifiersChangedEvent, _, cx| {
                if crate::takeover::handle_viewer_modifiers_changed(uid, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, window, cx| {
                if crate::takeover::handle_viewer_mouse_down(uid, bounds_for_down.get(), stream_w, stream_h, e, cx) {
                    window.focus(&focus_handle, cx);
                    cx.stop_propagation();
                }
            })
            .on_mouse_down(MouseButton::Middle, move |e: &MouseDownEvent, _, cx| {
                if crate::takeover::handle_viewer_mouse_down(uid, bounds_for_mdown.get(), stream_w, stream_h, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_mouse_down(MouseButton::Navigate(gpui::NavigationDirection::Back), move |e: &MouseDownEvent, _, cx| {
                if crate::takeover::handle_viewer_mouse_down(uid, bounds_for_x1.get(), stream_w, stream_h, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_mouse_down(MouseButton::Navigate(gpui::NavigationDirection::Forward), move |e: &MouseDownEvent, _, cx| {
                if crate::takeover::handle_viewer_mouse_down(uid, bounds_for_x2.get(), stream_w, stream_h, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_mouse_up(MouseButton::Left, move |e: &gpui::MouseUpEvent, _, cx| {
                if crate::takeover::handle_viewer_mouse_up(uid, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_mouse_up(MouseButton::Right, move |e: &gpui::MouseUpEvent, _, cx| {
                if crate::takeover::handle_viewer_mouse_up(uid, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_mouse_up(MouseButton::Middle, move |e: &gpui::MouseUpEvent, _, cx| {
                if crate::takeover::handle_viewer_mouse_up(uid, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_scroll(move |e: &gpui::ScrollEvent, _, cx| {
                if crate::takeover::handle_viewer_wheel(uid, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_mouse_move(cx.listener(move |this, e: &gpui::MouseMoveEvent, _, cx| {
                crate::takeover::handle_viewer_mouse_move(uid, bounds_for_move.get(), stream_w, stream_h, e, cx);
                this.poke(cx)
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !*hovered {
                    this.hide(cx)
                }
            }))
            .children(decibell_shell::probes::probe("focus-video"))
            .children(crate::takeover::window_mouse_up_guard(uid, kbm_engaged_now))
            .child(crate::takeover::cursor_clip_guard(
                self.cursor_clip_active.clone(),
                want_cursor_clip,
                stream_w,
                stream_h,
            ))
            .child(record)
            .child(div().size_full().when(!growing, |this| {
                this.child(VideoView::new(&viewer).fit(video_fit).when(!fullscreen, |v| v.rounded(radius - px(1.))))
            }))
            .children(grow_layer)
            .when(!has_picture, |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(decibell_ui::Spinner::new().size(px(32.)).color(theme.color_accent)),
                )
            })
            .when(has_picture && stalled, |this| this.child(scrim::reconnecting(cx)))
            .children(takeover_chip)
            .when(self.stats && !growing, |this| {
                this.child(
                    div()
                        .absolute()
                        .left_3()
                        .top(px(top_inset + 44.))
                        .child(stats_overlay(&info, &viewer, self.rates, encoder.clone(), cx)),
                )
            })
            // Top left: what this is.
            .child(
                div()
                    .absolute()
                    .left_3()
                    .top(px(top_inset))
                    .flex()
                    .gap_1p5()
                    .opacity(overlay_t)
                    .when(overlay_t == 0., |this| this.invisible())
                    .child(scrim::live_pill(LiveSize::Lg, cx))
                    .child(
                        scrim::scrim_lg(cx)
                            .child(UserAvatar::new(uid, owner_name.clone(), 18.))
                            .child(scrim::scrim_text(label, white(1.), cx)),
                    )
                    .children(scrim::quality_pill(&info, true, cx)),
            )
            // Top right: the view controls.
            .child(
                div()
                    .id("focus-controls")
                    .absolute()
                    .right_3()
                    .top(px(top_inset))
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .opacity(overlay_t)
                    .when(overlay_t == 0., |this| this.invisible())
                    .when(fullscreen, |this| {
                        this.child(div().mr_1p5().child(Label::new("Esc to exit").size(11.).color(white(0.5)).nowrap()))
                    })
                    .children(takeover_btn)
                    .child(overlay_button("focus-stats", "Stream stats", IconName::StageStats, self.stats, cx, {
                        let this = cx.entity().downgrade();
                        move |_, cx| {
                            let _ = this.update(cx, |this, cx| this.toggle_stats(cx));
                        }
                    }))
                    .child(overlay_button(
                        "focus-fullscreen",
                        if fullscreen { "Exit fullscreen" } else { "Fullscreen" },
                        if fullscreen { IconName::StageCollapse } else { IconName::StageExpand },
                        false,
                        cx,
                        move |_, cx| set_fullscreen(!fullscreen, cx),
                    ))
                    .child(overlay_button("focus-stop", "Stop watching", IconName::StageClose, false, cx, move |_, cx| {
                        stop_watching(uid, cx)
                    })),
            )
            .when(!fullscreen && show_volume, |this| {
                let me = cx.entity().downgrade();
                let me2 = me.clone();
                let volume = VoiceUi::try_global(cx).map_or(100, |ui| ui.read(cx).stream_gain.volume);
                this.child(
                    div().absolute().right_3().bottom_3().opacity(overlay_t).when(overlay_t == 0., |this| this.invisible()).child(
                        VolumeControl::new("focus-volume", volume)
                            .probe("focus-volume")
                            .on_change(move |v, _, cx| {
                                let _ = me.update(cx, |this, cx| this.set_volume(v, cx));
                            })
                            .on_toggle_mute(move |_, cx| {
                                let _ = me2.update(cx, |this, cx| this.toggle_volume_mute(cx));
                            }),
                    ),
                )
            })
            .when(fullscreen, |this| {
                let me = cx.entity().downgrade();
                let me2 = me.clone();
                let volume = VoiceUi::try_global(cx).map_or(100, |ui| ui.read(cx).stream_gain.volume);
                this.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_6()
                        .flex()
                        .justify_center()
                        .opacity(t)
                        .when(t == 0., |this| this.invisible())
                        .child(
                            div()
                                .id("focus-fullscreen-dock")
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .rounded(radius)
                                .border_1()
                                .border_color(white(0.1))
                                .bg(black(0.7))
                                .p_1p5()
                                .shadow(theme.shadow_float.clone())
                                .child(
                                    dock_button(
                                        "fs-mute",
                                        if muted { "Unmute" } else { "Mute" },
                                        if muted { IconName::StageMicOff } else { IconName::StageMic },
                                        if muted { Tone::Danger } else { Tone::Soft },
                                        true,
                                        cx,
                                        |_, _, cx| actions::voice::toggle_mute(cx),
                                    )
                                    .when(show_muted_bubble, |this| {
                                        this.child(decibell_shell::muted_speech_bubble("fs-muted-speaking", cx))
                                    }),
                                )
                                .child(dock_button(
                                    "fs-deafen",
                                    if deafened { "Undeafen" } else { "Deafen" },
                                    if deafened { IconName::StageHeadphonesOff } else { IconName::StageHeadphones },
                                    if deafened { Tone::Danger } else { Tone::Soft },
                                    true,
                                    cx,
                                    |_, _, cx| actions::voice::toggle_deafen(cx),
                                ))
                                .when(show_volume, |this| {
                                    this.child(dock_divider(true, cx)).child(
                                        VolumeControl::new("fs-volume", volume)
                                            .probe("fs-volume")
                                            .on_change(move |v, _, cx| {
                                                let _ = me.update(cx, |this, cx| this.set_volume(v, cx));
                                            })
                                            .on_toggle_mute(move |_, cx| {
                                                let _ = me2.update(cx, |this, cx| this.toggle_volume_mute(cx));
                                            }),
                                    )
                                })
                                .child(dock_divider(true, cx))
                                .child(dock_button(
                                    "fs-stop-watching",
                                    "Stop watching",
                                    IconName::StageEyeOff,
                                    Tone::Danger,
                                    true,
                                    cx,
                                    move |_, _, cx| stop_watching(uid, cx),
                                ))
                                .child(dock_button(
                                    "fs-exit",
                                    "Exit fullscreen",
                                    IconName::StageCollapse,
                                    Tone::Soft,
                                    true,
                                    cx,
                                    |_, _, cx| set_fullscreen(false, cx),
                                )),
                        ),
                )
            });

        if fullscreen {
            return div().size_full().flex().flex_col().bg(black(1.)).child(video_box).into_any_element();
        }
        let measured = self.measured.clone();
        let stage_origin = self.stage_origin.clone();
        let this = cx.entity().downgrade();
        let stage_probe = canvas(
            move |bounds, window, cx| {
                stage_origin.set(Some(bounds.origin));
                let w = f32::from(bounds.size.width).floor().max(0.);
                let h = f32::from(bounds.size.height).floor().max(0.);
                if measured.get() != (w, h) {
                    measured.set((w, h));
                    let this = this.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = this.update(cx, |this, cx| this.set_stage_size((w, h), cx));
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        div()
            .size_full()
            .px_4()
            .py_4()
            .child(
                div()
                    .relative()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(stage_probe)
                    .child(video_box)
                    .children(grow_inline),
            )
            .into_any_element()
    }
}

/// "Stop watching" over the focused video (`handleStopWatching`): the community watch or the
/// call's, the watch gone, fullscreen left.
pub fn stop_watching(uid: Uid, cx: &mut App) {
    let model = Model::global(cx).clone();
    let me = model.auth.read(cx).uid;
    let in_call = model.live.voice.session.read(cx).call_peer.is_some();
    let fullscreen = model.live.voice.watching.read(cx).fullscreen;
    if in_call {
        if uid != me {
            actions::calls::unwatch_call_stream(uid, cx);
        } else {
            model.live.voice.watching.update(cx, |w, cx| w.remove(uid, cx));
        }
    } else {
        actions::voice::stop_watching_stream(uid, cx);
    }
    if fullscreen {
        set_fullscreen(false, cx);
    }
}

/// The renderer's `VideoHub` handle for tests.
pub fn hub(cx: &mut App) -> VideoHub {
    VideoHub::global(cx)
}

#[cfg(test)]
mod tests {
    use super::{StreamGain, fit_card};

    #[test]
    fn focused_card_matches_stream_footage_aspect_ratio() {
        // Unmeasured stage returns None (falls back to filling until measured).
        assert_eq!(fit_card((0., 640.), (1920, 1080), 1.), None);
        assert_eq!(fit_card((1000., 0.), (1920, 1080), 1.), None);

        // Wide stage with 16:9 stream: height-constrained, hugs footage width with no side bars.
        let (w, h) = fit_card((1600., 646.), (1920, 1080), 1.).unwrap();
        assert_eq!((w, h), (1147., 646.));
        assert!(((w - 2.) / (h - 2.) - 16. / 9.).abs() < 0.005);

        // Tall/narrow stage with 16:9 stream: width-constrained, hugs footage height with no top/bottom bars.
        let (w, h) = fit_card((1036., 646.), (1920, 1080), 1.).unwrap();
        assert_eq!((w, h), (1036., 584.));
        assert!(((w - 2.) / (h - 2.) - 16. / 9.).abs() < 0.005);

        // 16:10 laptop stream (e.g. 2304x1440 / 2560x1600): hugs 16:10 exactly.
        let (w, h) = fit_card((1036., 646.), (2304, 1440), 1.).unwrap();
        assert_eq!((w, h), (1032., 646.));
        assert!(((w - 2.) / (h - 2.) - 1.6).abs() < 0.005);

        // Portrait stream: tall narrow card centered in the stage.
        let (w, h) = fit_card((1036., 646.), (1080, 1920), 1.).unwrap();
        assert_eq!((w, h), (364., 646.));
        assert!(((w - 2.) / (h - 2.) - 9. / 16.).abs() < 0.005);

        // Ultrawide 21:9 stream: wide short card.
        let (w, h) = fit_card((1036., 646.), (3440, 1440), 1.).unwrap();
        assert_eq!((w, h), (1036., 435.));
        assert!(((w - 2.) / (h - 2.) - 3440. / 1440.).abs() < 0.005);

        // Unknown dimensions (0x0) default to 16:9.
        assert_eq!(fit_card((1036., 646.), (0, 0), 1.), Some((1036., 584.)));
    }

    #[test]
    fn our_own_preview_mutes_the_stream_gain_and_releasing_the_view_restores_it_exactly() {
        use decibell_model::live::voice::gain::percent_to_gain;
        // The slider at 60 %, then our own stream focused: 0.
        let mut gain = StreamGain::new();
        let g60 = percent_to_gain(60.0);
        assert_eq!(gain.set(60), Some(g60));
        assert_eq!(gain.preview(true), Some(0.0));
        assert_eq!(gain.preview(true), None, "still ours: nothing sent");
        // The view is dropped while previewing (Stop watching / Stop sharing / leaving): exactly
        // the slider's value comes back, once.
        assert_eq!(gain.release(), Some(g60));
        assert_eq!(gain.release(), None);

        // Switching from our preview to someone else's stream restores it too (including >100%).
        let mut gain = StreamGain::with_volume(200);
        assert_eq!(gain.preview(true), Some(0.0));
        assert_eq!(gain.preview(false), Some(percent_to_gain(200.0)));
        assert_eq!(gain.release(), None, "a view that isn't previewing leaves the gain alone");

        // A view that never showed our stream never touches the gain when it goes.
        let mut gain = StreamGain::new();
        let g35 = percent_to_gain(35.0);
        assert_eq!(gain.set(35), Some(g35));
        assert_eq!(gain.set(35), None);
        assert_eq!(gain.preview(false), None);
        assert_eq!(gain.release(), None);

        // Muted by the slider (0), then our preview, then released: back to 0, not 100.
        let mut gain = StreamGain::new();
        assert_eq!(gain.set(0), Some(0.0));
        assert_eq!(gain.preview(true), Some(0.0));
        assert_eq!(gain.release(), Some(0.0));
    }
}
