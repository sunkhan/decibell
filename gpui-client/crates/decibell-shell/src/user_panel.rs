//! The floating user panel at the foot of the sidebar group (`features/channels/UserPanel.tsx`,
//! `features/presence/StatusMenu.tsx`): our avatar, name and status (the status menu), mute /
//! deafen / settings, and while in voice the session's section above them.
//!
//! The two rows of text share one layout: a square (the signal, our picture), a name over a
//! quieter line, icon buttons at the end. The combined audio-controls button (mic & spatial audio)
//! sits directly to the left of Disconnect on the session row. Between the two rows in a voice
//! channel sit the toolbar (Stream | Soundboard) and the frequency dial, which is also the divider.
//! A DM call has neither toolbar nor dial.
//!
//! The voice feature draws what the voice controls open, through [`crate::PanelAction`]
//! (`register_user_panel_action`): the connection-stats popover (the signal and channel name), the
//! Go Live dialog (Stream), the stream-audio popover, the device menus (the arrow at the end of mute
//! and of deafen, or a right click on either). The update chip dispatches [`RestartToUpdate`]; the app's updater answers it.

use crate::ink::Ink;
use crate::slots::{PanelAction, user_panel_action, user_panel_popover_open};
use decibell_common::{
    ActivityBadge, ActivityLine, BoundsCell, StatusMessageText, StreamingBadge, StreamingLine, UserAvatar, Watch,
    dot_presence,
};
use decibell_model::Uid;
use decibell_model::live::calls::CallStatus;
use decibell_model::live::presence::{DisplayStatus, OwnStatus};
use decibell_model::live::voice::stats::{LatencyLevel, latency_level};
use decibell_model::stores::overlays::modal;
use decibell_model::stores::permissions::perm;
use decibell_model::{ChannelId, Model, ServerId, actions};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, Placed, Placement, Side, Spinner, StatusDot, motion, title_tooltip};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, Bounds, ClickEvent, Context, Corners, Div, ElementId, Entity, Hsla, ImageSource, IntoElement,
    MouseButton, PathBuilder, Pixels, Point, Render, RenderImage, SharedString, Stateful, Window, canvas, div, fill, img, point, prelude::*, px, size,
};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

gpui::actions!(
    decibell_shell,
    [
        /// Restart to apply a downloaded update (`quitAndInstall`).
        RestartToUpdate
    ]
);

/// The panel's height as last laid out, for the sidebars' `.sidebar-above-panel` padding (the
/// renderer's `--user-panel-h`, published by a ResizeObserver). [`PanelHeight::RESTING`] until
/// measured.
pub struct PanelHeight(pub f32);

impl PanelHeight {
    /// Outside voice: our picture ([`SLOT`]) in its padding and the panel's borders.
    pub const RESTING: f32 = SLOT + 2. * PAD + 2.;

    /// `padding-bottom: calc(var(--user-panel-h) + 16px)`.
    pub fn list_padding(&self) -> Pixels {
        px(self.0 + 16.)
    }
}

/// The padding of each of the panel's sections, above and below, and on their sides.
const PAD: f32 = 7.;
const PAD_X: f32 = 6.;
/// Our picture. The signal above it is centred in the same width, so the text beside both starts
/// at the same place.
const SLOT: f32 = 36.;
/// Between that and the text.
const SLOT_GAP: f32 = 8.;
/// Between our name and the buttons.
const NAME_GAP: f32 = 2.;
/// The buttons that share the lit group while streaming.
const COLUMN: f32 = 28.;
/// The arrow at the right end of the mute and deafen buttons, which opens their device menu.
pub const DEVICE_ARROW: f32 = 14.;
/// What `main_view.rs` leaves of the sidebar on each side of the panel.
const SIDEBAR_INSET: f32 = 6.;
/// A panel narrower than this has no room for a name beside the buttons: they take a row of their
/// own.
const NARROW: f32 = 218.;
/// Narrower than this, the toolbar shares its width equally among its buttons.
const NARROW_TOOLBAR: f32 = 196.;
/// From this width the buttons stand further apart, and "Do Not Disturb" still fits beside them.
const ROOMY: f32 = 278.;
/// Stream shows its name only where the icon, the gap and the word fit.
const STREAM_LABEL_ROOM: f32 = 56.;
/// Soundboard shows its full name where it fits, else "Sounds", else the icon alone.
const SOUNDBOARD_LABEL_ROOM: f32 = 98.;
const SOUNDS_SHORT_ROOM: f32 = 72.;
/// "Do Not Disturb" under our name, at the default text size; with less room it reads "DND".
const DND_ROOM: f32 = 80.;
/// The same for the "Streaming" line, which then reads "Live".
const STREAMING_ROOM: f32 = 76.;
/// The frequencies a voice channel has (`0..=9`).
const FREQUENCIES: usize = 10;
/// The dial's needle sliding to another frequency.
const NEEDLE: motion::Transition = motion::Transition::new(180, motion::CubicBezier::new(0.22, 1., 0.36, 1.));
/// The voice section arriving as we join.
const ENTER: motion::Transition = motion::Transition::new(160, motion::EASE_OUT);
/// The active-stream banner unfolding and collapsing at the top of the panel.
const STREAM_BANNER: motion::Transition = motion::Transition::new(240, motion::CubicBezier::new(0.22, 1., 0.36, 1.));

pub struct UserPanel {
    height: Entity<PanelHeight>,
    /// The status menu, open at this point (window coordinates).
    status_menu: Option<Point<Pixels>>,
    identity_bounds: BoundsCell,
    /// The voice controls' bounds, for what they open ([`PanelAction`]).
    stream_banner_bounds: BoundsCell,
    /// Measured natural height of the active-stream banner for smooth enter/exit height transitions.
    stream_banner_h: Rc<Cell<f32>>,
    /// Snapshot of the last live banner kept only while the exit collapse animation runs.
    last_stream_banner: Option<ActiveStreamBanner>,
    latency_bounds: BoundsCell,
    audio_controls_bounds: BoundsCell,
    stream_bounds: BoundsCell,
    soundboard_bounds: BoundsCell,
    audio_bounds: BoundsCell,
    mute_bounds: BoundsCell,
    deafen_bounds: BoundsCell,
    /// The panel's own width, from the sidebar's.
    width: f32,
    /// What the panel shows of the voice stats: only the signal icon's tier.
    latency_level: Option<LatencyLevel>,
    /// How many others are on each frequency (the dial's green ticks).
    others: [u16; FREQUENCIES],
    /// Whether Spatial Audio is enabled (highlights the Spatial button in voice).
    spatial_audio: bool,
    /// Saved noise suppression level (0 = off; above it the microphone button is lit).
    noise_suppression: u8,
    /// The DM call's peer at the last render (their name is drawn: renames redraw).
    call_peer: Option<Uid>,
    /// Whether our own active stream currently has annotations (re-renders only on flip).
    has_own_annotations: bool,
    /// The names of the voice channel we are in and of its community, watched while we are.
    session_names: Option<((ServerId, ChannelId), Watch)>,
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
            // Only who is on which frequency: a mute or a stream of someone else changes nothing here.
            .store_if(&voice.participants, cx, |this: &mut Self, _, cx| {
                let others = others_by_frequency(cx);
                std::mem::replace(&mut this.others, others) != others
            })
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
            .store_if(&model.layout, cx, |this, layout, _| {
                let width = panel_width(layout.prefs().sidebar_width);
                std::mem::replace(&mut this.width, width) != width
            })
            .store_if(&voice.stats, cx, |this, stats, _| {
                let level = stats.latency_ms.map(latency_level);
                std::mem::replace(&mut this.latency_level, level) != level
            })
            .event(&voice.speaking, cx, move |_, e: &decibell_model::live::voice::speaking::SpeakingChanged| e.uid == me || e.uid == 0)
            .event(&voice.speaking, cx, move |_, e: &decibell_model::live::voice::speaking::SoundboardPlayingChanged| e.uid == me)
            .event(&voice.speaking, cx, move |_, e: &decibell_model::live::voice::speaking::WhisperingChanged| e.uid == me || e.uid == 0)
            // Us, and the DM call's peer (named, never a uid).
            .people(cx, move |this: &Self, uid| uid == me || this.call_peer == Some(uid))
            // The connected channel's community arriving, and our SPEAK there.
            .store(&model.communities, cx);
        let latency_level = voice.stats.read(cx).latency_ms.map(latency_level);
        let (spatial_audio, noise_suppression) = {
            let cfg = model.settings.read(cx).get();
            (cfg.spatial_audio_enabled, cfg.noise_suppression_level)
        };
        Self {
            height,
            status_menu: None,
            identity_bounds: BoundsCell::new(),
            stream_banner_bounds: BoundsCell::new(),
            stream_banner_h: Rc::new(Cell::new(0.)),
            last_stream_banner: None,
            latency_bounds: BoundsCell::new(),
            audio_controls_bounds: BoundsCell::new(),
            stream_bounds: BoundsCell::new(),
            soundboard_bounds: BoundsCell::new(),
            audio_bounds: BoundsCell::new(),
            mute_bounds: BoundsCell::new(),
            deafen_bounds: BoundsCell::new(),
            width: panel_width(model.layout.read(cx).prefs().sidebar_width),
            latency_level,
            others: others_by_frequency(cx),
            spatial_audio,
            noise_suppression,
            call_peer: None,
            has_own_annotations: actions::annotations::has_own_stream_annotations(cx),
            session_names: None,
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

    /// Re-render when the voice channel we are in, or its community, is renamed. Nothing else of
    /// those two stores is drawn here, so nothing else of them (an unread count) re-renders us.
    fn watch_session_names(&mut self, connected: Option<&(ServerId, ChannelId)>, cx: &mut Context<Self>) {
        if self.session_names.as_ref().map(|(at, _)| at) == connected {
            return;
        }
        self.session_names = None;
        let Some((server, channel)) = connected else { return };
        // Not loaded yet: its arrival re-renders us (`communities`), and we ask again.
        let Some(community) = Model::global(cx).clone().community(*server, cx) else { return };
        let mut watch = Watch::new();
        let mut place = community.meta.read(cx).name.clone();
        watch.store_if(&community.meta, cx, move |_: &mut Self, meta, _| {
            let changed = meta.name != place;
            place = meta.name.clone();
            changed
        });
        let mut name = community.channels.read(cx).get(channel).map(|c| c.name.clone());
        let id = channel.clone();
        watch.store_if(&community.channels, cx, move |_: &mut Self, channels, _| {
            let now = channels.get(&id).map(|c| c.name.clone());
            let changed = now != name;
            name = now;
            changed
        });
        self.session_names = Some(((*server, channel.clone()), watch));
    }
}

/// The panel's width in a sidebar `sidebar` px wide.
fn panel_width(sidebar: u32) -> f32 {
    sidebar as f32 - 2. * SIDEBAR_INSET
}

/// Where the panel's icons stand: mute, deafen and settings, the toolbar's three above them and
/// Disconnect above those, so the rows line up.
#[derive(Clone, Copy)]
struct Columns {
    /// One icon's button.
    cell: f32,
    /// From one to the next: the arrow of mute and deafen, then clear space.
    gap: f32,
}

impl Columns {
    /// In a panel `width` px wide.
    fn of(width: f32) -> Columns {
        if width >= ROOMY { Columns { cell: 28., gap: 26. } } else { Columns { cell: 24., gap: 18. } }
    }

    fn width(self) -> f32 {
        3. * self.cell + 2. * self.gap
    }
}

/// What our name and status have of a panel `width` px wide.
fn name_room(width: f32) -> f32 {
    let row = width - 2. - 2. * PAD_X - SLOT - SLOT_GAP;
    if width < NARROW { row } else { row - NAME_GAP - Columns::of(width).width() }
}

/// How many people other than us are on each frequency of the voice channel we are in.
fn others_by_frequency(cx: &App) -> [u16; FREQUENCIES] {
    let model = Model::global(cx);
    let me = model.auth.read(cx).uid;
    let mut others = [0u16; FREQUENCIES];
    for p in model.live.voice.participants.read(cx).list() {
        if p.uid != me {
            let at = &mut others[(p.state.frequency as usize).min(FREQUENCIES - 1)];
            *at = at.saturating_add(1);
        }
    }
    others
}

/// What a frequency's tooltip says.
fn frequency_tip(frequency: usize, tuned: bool, others: u16) -> String {
    match (tuned, others) {
        (false, 0) => format!("Frequency {frequency}"),
        (false, n) => format!("Frequency {frequency} · {n} here"),
        (true, 0) => format!("You're on frequency {frequency}"),
        (true, 1) => format!("You're on frequency {frequency} with 1 other"),
        (true, n) => format!("You're on frequency {frequency} with {n} others"),
    }
}

/// A `<button>` of the panel: a tab stop that Enter / Space click (GPUI's keyboard click reaches
/// `on_click`), with the theme's ring while focused from the keyboard.
fn as_button(el: Stateful<Div>, ring: &[gpui::BoxShadow]) -> Stateful<Div> {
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

/// The colours of an icon button: its fill at rest and under the pointer, its icon in both.
#[derive(Clone, Copy)]
struct Tint {
    fill: Option<Hsla>,
    hover: Hsla,
    icon: Hsla,
    icon_hover: Hsla,
}

impl Tint {
    /// Nothing on: a grey icon that brightens over `hover`.
    fn quiet(hover: Hsla, t: &Ink) -> Tint {
        Tint { fill: None, hover, icon: t.color_text_secondary, icon_hover: t.color_text_bright }
    }

    /// A setting that is on: the icon in the accent colour.
    fn lit(hover: Hsla, t: &Ink) -> Tint {
        Tint { fill: None, hover, icon: t.color_accent_bright, icon_hover: t.color_accent_bright }
    }

    /// Muted or deafened: red on a soft red fill, so it reads at a glance.
    fn off(t: &Ink) -> Tint {
        Tint { fill: Some(t.color_error.opacity(0.15)), hover: t.color_error.opacity(0.24), icon: t.color_error, icon_hover: t.color_error }
    }

    /// One part of a [`split`] button, whose shape has this tint: the part under the pointer
    /// stands out from the rest of it.
    fn part(self, t: &Ink) -> Tint {
        Tint { fill: None, hover: if self.fill.is_some() { t.color_error.opacity(0.16) } else { t.color_surface_active }, ..self }
    }

    /// Disconnect: red, filled only under the pointer.
    fn leave(t: &Ink) -> Tint {
        Tint { fill: None, hover: t.color_error.opacity(0.16), icon: t.color_error, icon_hover: t.color_error }
    }
}

/// One icon button of the panel, `id` also being where the self-tests find it (`user-panel-mute`).
/// Its size is the caller's: [`column`] or a share of the row.
fn cell(id: &'static str, icon: IconName, icon_size: f32, title: &'static str, tint: Tint, t: &Ink, ring: &[gpui::BoxShadow]) -> Stateful<Div> {
    let tooltip = title_tooltip(title);
    div()
        .id(id)
        .group(id)
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .rounded(t.radius_md)
        .when_some(tint.fill, |this, fill| this.bg(fill))
        .hover(move |s| s.bg(tint.hover))
        .map(|this| as_button(this, ring))
        .cursor_pointer()
        // Not over the popover it has just opened, which stands where the tooltip would.
        .tooltip(move |window, cx| if user_panel_popover_open(cx) { cx.new(|_| gpui::Empty).into() } else { tooltip(window, cx) })
        .children(crate::probes::probe(id))
        .child(Icon::new(icon).size(px(icon_size)).color(tint.icon).group_hover(id, tint.icon_hover))
}

/// `el` as wide as given, or an equal share of its row.
fn column(el: Stateful<Div>, width: Option<f32>) -> Stateful<Div> {
    match width {
        Some(width) => el.flex_none().w(px(width)),
        None => el.flex_1().min_w_0(),
    }
}

/// `el` opening `action`'s popover at its own bounds on a click.
fn opens(el: Stateful<Div>, action: PanelAction, bounds: &BoundsCell) -> Stateful<Div> {
    let at = bounds.clone();
    el.child(bounds.probe())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_: &ClickEvent, window, cx| user_panel_action(action, at.get(), window, cx))
}

/// The ids of mute's or deafen's parts, and what its arrow opens.
struct Split {
    id: &'static str,
    arrow_id: &'static str,
    arrow_title: &'static str,
    action: PanelAction,
}

/// Mute or deafen with the arrow that opens its device menu: one shape, filled as one, whose parts
/// answer the pointer apart. A right click anywhere on it opens the menu too. `button` (a [`cell`]
/// of [`Tint::part`]) is `width` wide, and the arrow follows it.
fn split(s: Split, button: Stateful<Div>, tint: Tint, width: f32, bounds: &BoundsCell, t: &Ink, ring: &[gpui::BoxShadow]) -> Stateful<Div> {
    let (at, arrow_at) = (bounds.clone(), bounds.clone());
    let action = s.action;
    let arrow = cell(s.arrow_id, IconName::SettingsChevronDown, 12., s.arrow_title, tint.part(t), t, ring)
        .flex_none()
        .w(px(DEVICE_ARROW))
        .rounded_l(px(0.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_: &ClickEvent, window, cx| user_panel_action(action, arrow_at.get(), window, cx));
    column(div().id(s.id), Some(width + DEVICE_ARROW))
        .relative()
        .flex()
        .rounded(t.radius_md)
        .when_some(tint.fill, |this, fill| this.bg(fill))
        .hover(move |s| s.bg(tint.hover))
        .child(bounds.probe())
        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
            cx.stop_propagation();
            user_panel_action(action, at.get(), window, cx);
        })
        .child(column(button, Some(width)).rounded_r(px(0.)))
        .child(arrow)
}

/// A row's type: a name over a quieter line, following Settings → Appearance's text size like the
/// lists above.
#[derive(Clone, Copy)]
struct Type {
    title: f32,
    title_line: f32,
    detail: f32,
    detail_line: f32,
}

impl Type {
    /// The voice session's.
    fn session(cx: &App) -> Type {
        let scale = cx.theme().scaled.ui_text_scale;
        Type { title: 13.5 * scale, title_line: 18. * scale, detail: 11.5 * scale, detail_line: 14. * scale }
    }

    /// Ours, a little larger.
    fn own(cx: &App) -> Type {
        let scale = cx.theme().scaled.ui_text_scale;
        Type { title: 14.5 * scale, title_line: 19. * scale, detail: 12. * scale, detail_line: 15. * scale }
    }

    fn title(self, text: SharedString, t: &Ink) -> Label {
        Label::new(text).font(FontRole::Channel).size(self.title).line_height(self.title_line).weight(600.).tracking(-0.01).color(t.color_text_bright).truncate()
    }

    fn detail(self, text: SharedString, color: Hsla) -> Label {
        Label::new(text).font(FontRole::Meta).size(self.detail).line_height(self.detail_line).color(color)
    }
}

/// The dial's marks, hanging from its top edge: a tick per frequency (green and longer where
/// someone else is), a shorter one between each two, and the needle at `needle` (a frequency, or
/// between two while it slides). Placed on whole device pixels, so the 1 px ticks stay sharp and
/// alike whatever a cell's width comes to.
fn paint_dial(bounds: Bounds<Pixels>, needle: f32, occupied: [bool; FREQUENCIES], t: &Ink, window: &mut Window) {
    let scale = window.scale_factor();
    let snap = |v: f32| (v * scale).round() / scale;
    let cell = f32::from(bounds.size.width) / FREQUENCIES as f32;
    let (left, top) = (f32::from(bounds.left()), snap(f32::from(bounds.top())));
    let mut mark = |at: f32, width: f32, height: f32, color: Hsla| {
        let width = snap(width).max(1. / scale);
        let mark = Bounds::new(point(px(snap(left + at * cell - width / 2.)), px(top)), size(px(width), px(snap(height))));
        let round = Corners { top_left: px(0.), top_right: px(0.), bottom_left: px(1.), bottom_right: px(1.) };
        window.paint_quad(fill(mark, color).corner_radii(round));
    };
    for (i, occupied) in occupied.into_iter().enumerate() {
        if i > 0 {
            mark(i as f32, 1., 3., t.color_text_secondary.opacity(0.2));
        }
        let (height, color) = if occupied { (7., t.color_success) } else { (5., t.color_text_secondary.opacity(0.34)) };
        mark(i as f32 + 0.5, 1., height, color);
    }
    mark(needle + 0.5, 2., 10., t.color_accent);
}

/// The frequency dial: one click tunes, and Left / Right step while it is focused. It runs edge to
/// edge, so it is also the line between the voice section and our own row.
fn dial(tuned: u8, others: [u16; FREQUENCIES], t: Ink, ring: &[gpui::BoxShadow], window: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
    const DIGITS: [&str; FREQUENCIES] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    const PROBES: [&str; FREQUENCIES] = [
        "user-panel-frequency:0", "user-panel-frequency:1", "user-panel-frequency:2", "user-panel-frequency:3", "user-panel-frequency:4",
        "user-panel-frequency:5", "user-panel-frequency:6", "user-panel-frequency:7", "user-panel-frequency:8", "user-panel-frequency:9",
    ];
    let needle = motion::transition(window, cx, "user-panel-dial-needle", tuned as f32, NEEDLE);
    let occupied = others.map(|n| n > 0);
    let cells = (0..FREQUENCIES).map(move |f| {
        let on = f == tuned as usize;
        let color = if on {
            t.color_accent_bright
        } else if occupied[f] {
            t.color_text_primary
        } else {
            t.color_text_secondary.opacity(0.85)
        };
        div()
            .id(("user-panel-frequency", f))
            .relative()
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_end()
            .justify_center()
            .pb(px(4.))
            .hover(move |s| s.bg(t.color_surface_hover))
            .cursor_pointer()
            .tooltip(title_tooltip(frequency_tip(f, on, others[f])))
            .children(crate::probes::probe(PROBES[f]))
            .on_click(move |_: &ClickEvent, _, cx| actions::voice::set_voice_frequency(f as u8, cx))
            .child(
                Label::new(DIGITS[f])
                    .font(FontRole::Meta)
                    .size(10.5)
                    .line_height(13.)
                    .weight(if on { 600. } else { 500. })
                    .tabular()
                    .color(color)
                    .nowrap(),
            )
    });
    div()
        .id("user-panel-dial")
        .relative()
        .flex()
        .w_full()
        .h(px(29.))
        .px(px(PAD))
        .border_t_1()
        .border_b_1()
        .border_color(t.color_border)
        .bg(t.color_bg_dark)
        .map(|this| as_button(this, ring))
        .on_key_down(|e: &gpui::KeyDownEvent, _, cx| {
            let step = match e.keystroke.key.as_str() {
                "left" => -1,
                "right" => 1,
                _ => return,
            };
            cx.stop_propagation();
            actions::voice::step_voice_frequency(step, cx);
        })
        .children(crate::probes::probe("user-panel-frequency"))
        .children(cells)
        // Over the cells, whose hover fill would cover it.
        .child(
            canvas(|_, _, _| {}, move |bounds, _, window, _| paint_dial(bounds, needle, occupied, &t, window))
                .absolute()
                .top_0()
                .left(px(PAD))
                .right(px(PAD))
                .h(px(10.)),
        )
}

/// What one render reads of the voice session (community channel or DM call).
struct InVoice {
    /// The channel's name, or the call's peer.
    title: SharedString,
    /// The community's name, or "Call".
    place: SharedString,
    is_call: bool,
    frequency: u8,
    error: Option<SharedString>,
    streaming: bool,
    /// Someone in the session is streaming.
    has_streams: bool,
    soundboard_playing: bool,
    /// What the engine runs, not what the setting asks (audit 2, C-23: a stereo encoder that
    /// couldn't be made left the session mono under the badge).
    studio_running: bool,
}

/// What the top active-stream strip renders while we are live (and briefly while collapsing out).
#[derive(Clone)]
struct ActiveStreamBanner {
    source_name: SharedString,
    is_window: bool,
    icon: Option<Arc<RenderImage>>,
    spec: SharedString,
    reconfiguring: bool,
    show_audio: bool,
}

/// Format `"1440p 60FPS"` (or `"60FPS"` if height is unknown) for the user panel stream banner.
fn format_stream_spec(height: u32, fps: u32) -> SharedString {
    if height > 0 {
        SharedString::from(format!("{height}p {fps}FPS"))
    } else {
        SharedString::from(format!("{fps}FPS"))
    }
}

impl UserPanel {
    /// Compact active-stream strip at the top of the user panel (above the voice session row):
    /// streamed source badge, name + resolution/FPS spec (clicking opens quick stream controls),
    /// an optional Stream Sound selector button (aligned over Audio Controls) when sharing audio,
    /// and a dedicated End Stream button aligned over Disconnect / Settings.
    ///
    /// Animates smoothly in height, vertical glide, border opacity, and content opacity on both
    /// enter and exit (`progress` in `0.0..=1.0`); unclipped at rest (`progress >= 0.999`) so
    /// keyboard focus rings never clip, and non-interactive while retracting (`!interactive`).
    fn stream_banner(
        &self,
        b: ActiveStreamBanner,
        interactive: bool,
        progress: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = crate::ink::base(cx);
        let ring = cx.theme().shadow_ring.clone();
        let text = Type::session(cx);
        let columns = Columns::of(self.width);
        let settled = progress >= 0.999;
        let content_opacity = if settled { 1. } else { ((progress - 0.12) / 0.88).clamp(0., 1.) };
        let offset_y = if settled { 0. } else { 8. * (1. - progress) };

        let badge_icon = if b.is_window { IconName::SettingsAppWindow } else { IconName::SettingsMonitor };
        let source_tile = match b.icon {
            Some(icon) => div()
                .flex()
                .size(px(32.))
                .items_center()
                .justify_center()
                .rounded(t.radius_md)
                .border_1()
                .border_color(t.color_border)
                .bg(t.color_bg_lighter)
                .child(img(ImageSource::Render(icon)).size(px(20.)))
                .into_any_element(),
            None => div()
                .flex()
                .size(px(32.))
                .items_center()
                .justify_center()
                .rounded(t.radius_md)
                .border_1()
                .border_color(t.color_accent.opacity(0.32))
                .bg(t.color_accent.opacity(0.16))
                .child(Icon::new(badge_icon).size(px(16.)).color(t.color_accent_bright))
                .into_any_element(),
        };
        let badge = div()
            .relative()
            .flex()
            .flex_none()
            .w(px(SLOT))
            .h(px(32.))
            .items_center()
            .justify_center()
            .child(source_tile)
            .child(
                div()
                    .absolute()
                    .bottom(px(-2.))
                    .right(px(0.))
                    .flex()
                    .size(px(14.))
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(t.color_bg_light)
                    .bg(t.color_accent)
                    .child(Icon::new(IconName::StageScreen).size(px(9.)).color(cx.theme().color_on_accent)),
            );

        let spec_row = div()
            .flex()
            .items_center()
            .gap(px(5.))
            .min_w_0()
            .child(
                text.detail(b.spec.clone(), t.color_accent_bright)
                    .weight(500.)
                    .tabular()
                    .nowrap(),
            )
            .when(b.reconfiguring, |this| {
                this.child(Spinner::ring().size(px(10.)).color(t.color_accent_bright))
            });

        let info_content = |container: Div| {
            container
                .flex()
                .flex_1()
                .min_w_0()
                .my(px(-3.))
                .ml(px(-3.))
                .p(px(3.))
                .items_center()
                .gap(px(SLOT_GAP))
                .rounded(t.radius_md)
                .child(badge)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(text.title(b.source_name, &t))
                        .child(spec_row),
                )
        };

        let info: AnyElement = if interactive {
            opens(
                info_content(div())
                    .id("user-panel-stream-info")
                    .relative()
                    .hover(move |s| s.bg(t.color_surface_hover))
                    .map(|this| as_button(this, &ring))
                    .cursor_pointer()
                    .tooltip(title_tooltip("Stream quality & source"))
                    .children(crate::probes::probe("user-panel-stream-info")),
                PanelAction::StreamControls,
                &self.stream_banner_bounds,
            )
            .into_any_element()
        } else {
            info_content(div()).into_any_element()
        };

        let stream_audio: Option<AnyElement> = b.show_audio.then(|| {
            if interactive {
                column(
                    opens(
                        cell(
                            "user-panel-stream-audio",
                            IconName::SettingsSpeaker,
                            16.,
                            "Stream sound",
                            Tint::quiet(t.color_surface_hover, &t),
                            &t,
                            &ring,
                        ),
                        PanelAction::StreamAudio,
                        &self.audio_bounds,
                    ),
                    Some(columns.cell),
                )
                .h(px(30.))
                .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_none()
                    .w(px(columns.cell))
                    .h(px(30.))
                    .items_center()
                    .justify_center()
                    .child(Icon::new(IconName::SettingsSpeaker).size(px(16.)).color(t.color_text_secondary))
                    .into_any_element()
            }
        });

        let stop: AnyElement = if interactive {
            column(
                cell(
                    "user-panel-stop-stream",
                    IconName::StageStopShare,
                    16.,
                    "Stop streaming",
                    Tint::leave(&t),
                    &t,
                    &ring,
                ),
                Some(columns.cell),
            )
            .h(px(30.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| actions::voice::stop_stream(cx))
            .into_any_element()
        } else {
            div()
                .flex()
                .flex_none()
                .w(px(columns.cell))
                .h(px(30.))
                .items_center()
                .justify_center()
                .child(Icon::new(IconName::StageStopShare).size(px(16.)).color(t.color_error))
                .into_any_element()
        };

        let h_slot = self.stream_banner_h.clone();
        let inner_row = div()
            .relative()
            .top(px(offset_y))
            .opacity(content_opacity)
            .flex()
            .w_full()
            .items_center()
            .gap(px(6.))
            .px(px(PAD_X))
            .py(px(PAD))
            .when(interactive, |this| {
                this.child(
                    canvas(
                        move |bounds, _, _| {
                            let h = f32::from(bounds.size.height);
                            if h > 1. {
                                h_slot.set(h + 1.);
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
            })
            .child(info)
            .child(div().flex().flex_none().gap(px(2.)).children(stream_audio).child(stop));

        let wrapper = div()
            .id("user-panel-stream-banner")
            .relative()
            .w_full()
            .border_b_1()
            .border_color(t.color_border.opacity(progress))
            .when(interactive, |this| this.children(crate::probes::probe("user-panel-stream-banner")))
            .child(inner_row);

        if settled {
            wrapper.into_any_element()
        } else {
            let est_h = 32.0_f32.max(text.title_line + text.detail_line) + 2. * PAD + 1.;
            let natural_h = {
                let measured = self.stream_banner_h.get();
                if measured > 1. { measured } else { est_h }
            };
            wrapper
                .h(px(natural_h * progress))
                .overflow_hidden()
                .into_any_element()
        }
    }

    /// The session's section: its row, the engine's error, and in a voice channel the toolbar and
    /// the dial.
    fn voice_section(&self, v: InVoice, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = crate::ink::base(cx);
        let ring = cx.theme().shadow_ring.clone();
        let text = Type::session(cx);
        let entered = motion::transition_from(window, cx, "user-panel-voice-in", 0., 1., ENTER);

        let (signal_icon, signal) = match self.latency_level {
            Some(LatencyLevel::Good) | None => (IconName::StageWifi, t.color_success),
            Some(LatencyLevel::Fair) => (IconName::StageWifiFair, t.color_warning),
            Some(LatencyLevel::Poor) => (IconName::StageWifiPoor, t.color_error),
        };
        let detail = if v.studio_running {
            div()
                .id("user-panel-studio-badge")
                .relative()
                .flex_none()
                .children(crate::probes::probe("user-panel-studio"))
                .tooltip(title_tooltip("Music / Studio Mode — unprocessed stereo audio"))
                .child(text.detail("Studio".into(), t.color_accent_bright).weight(500.).nowrap())
                .into_any_element()
        } else {
            div().min_w_0().child(text.detail(v.place.clone(), t.color_text_secondary).truncate()).into_any_element()
        };
        let session = opens(
            div()
                .id("user-panel-latency")
                .relative()
                .flex()
                .flex_1()
                .min_w_0()
                .my(px(-3.))
                .ml(px(-3.))
                .p(px(3.))
                .items_center()
                .gap(px(SLOT_GAP))
                .rounded(t.radius_md)
                .hover(move |s| s.bg(t.color_surface_hover))
                .map(|this| as_button(this, &ring))
                .cursor_pointer()
                .tooltip(title_tooltip("Connection stats"))
                .children(crate::probes::probe("user-panel-latency")),
            PanelAction::Latency,
            &self.latency_bounds,
        )
        .child(
            div().flex().flex_none().w(px(SLOT)).h(px(32.)).items_center().justify_center().child(Icon::new(signal_icon).size(px(18.)).color(signal)),
        )
        .child(div().flex().flex_col().flex_1().min_w_0().child(text.title(v.title.clone(), &t)).child(detail));

        // Studio Mode bypasses noise suppression, whatever the setting says.
        let suppressing = self.noise_suppression > 0 && !v.studio_running;
        let audio_lit = self.spatial_audio || suppressing;
        let audio_tint = if audio_lit {
            Tint::lit(t.color_surface_hover, &t)
        } else {
            Tint::quiet(t.color_surface_hover, &t)
        };
        let is_call = v.is_call;
        let columns = Columns::of(self.width);
        let audio_controls = column(
            opens(
                cell("user-panel-audio-controls", IconName::SettingsSliders, 16., "Audio controls", audio_tint, &t, &ring),
                PanelAction::AudioControls,
                &self.audio_controls_bounds,
            ),
            Some(columns.cell),
        )
        .h(px(30.));
        let disconnect = column(
            cell(
                "user-panel-disconnect",
                IconName::StageLeave,
                16.,
                if is_call { "Hang up" } else { "Disconnect" },
                Tint::leave(&t),
                &t,
                &ring,
            ),
            Some(columns.cell),
        )
        .h(px(30.))
        .on_click(|_, _, cx| {
            let in_call = Model::global(cx).live.calls.read(cx).status != CallStatus::Idle;
            if in_call {
                actions::calls::end_call(Some("Call ended"), true, cx);
            } else {
                actions::voice::leave_voice_channel(cx);
            }
        });

        let toolbar = (!is_call).then(|| self.toolbar(&v, cx));
        let error = v.error.map(|error| {
            div()
                .rounded(t.radius_md)
                .bg(t.color_error.opacity(0.1))
                .px(px(8.))
                .py(px(6.))
                .child(Label::new(error).size(11.5).line_height(15.).color(t.color_error))
        });
        let dial = (!is_call).then(|| dial(v.frequency, self.others, t, &ring, window, cx));
        div()
            .relative()
            .top(px(8. * (1. - entered)))
            .opacity(entered)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(PAD))
                    .px(px(PAD_X))
                    .py(px(PAD))
                    .map(|this| if is_call { this.border_b_1().border_color(t.color_border) } else { this.pb(px(8.)) })
                    .child(
                        div().flex().items_center().gap(px(6.)).child(session).child(
                            div().flex().flex_none().gap(px(2.)).child(audio_controls).child(disconnect),
                        ),
                    )
                    .children(error)
                    .children(toolbar),
            )
            .children(dial)
    }

    /// Stream (lit while live, with Clear annotations beside it when marks exist) beside
    /// Soundboard, separated by a vertical border divider inside a bordered strip.
    fn toolbar(&self, v: &InVoice, cx: &App) -> impl IntoElement + use<> {
        let t = crate::ink::base(cx);
        let ring = &cx.theme().shadow_ring;
        let narrow = self.width < NARROW_TOOLBAR;
        let extra_width = (!narrow).then_some(COLUMN);
        let streaming = v.streaming;
        let clear = streaming && actions::annotations::has_own_stream_annotations(cx);
        let extra = clear as u8 as f32;

        // Inner width of the bordered toolbar strip.
        let inner = (self.width - 2. - 2. * PAD_X - 2.).max(0.);
        let compact_sounds = extra > 0.;
        let half = ((inner - 1.) * 0.5).max(0.);
        let stream_room = if compact_sounds {
            (inner - 1. - 38. - extra * COLUMN).max(0.)
        } else {
            half
        };
        let stream_labelled = stream_room >= STREAM_LABEL_ROOM;
        let sounds_label: Option<&'static str> = if compact_sounds {
            None
        } else if half >= SOUNDBOARD_LABEL_ROOM {
            Some("Soundboard")
        } else if half >= SOUNDS_SHORT_ROOM {
            Some("Sounds")
        } else {
            None
        };
        let color = if streaming { t.color_accent_bright } else { t.color_text_primary };
        let live_hover = t.color_accent.opacity(0.1);
        let stream_tint = if streaming {
            Tint::lit(live_hover, &t)
        } else {
            Tint { fill: None, hover: t.color_surface_active, icon: color, icon_hover: t.color_text_bright }
        };
        let (icon, tip) = if streaming {
            (IconName::StageScreen, "Stream settings & source")
        } else {
            (IconName::StageScreen, "Share screen")
        };
        let at = self.stream_bounds.clone();
        let stream = cell("user-panel-stream", icon, 16., tip, stream_tint, &t, ring)
            .flex_1()
            .flex_basis(px(0.))
            .min_w_0()
            .h_full()
            .gap(px(6.))
            .child(self.stream_bounds.probe())
            .when(v.has_streams, |this| this.children(crate::probes::probe("user-panel-streams")))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_: &ClickEvent, window, cx| {
                let action = if streaming { PanelAction::StreamControls } else { PanelAction::GoLive };
                user_panel_action(action, at.get(), window, cx);
            })
            .when(stream_labelled, |this| {
                this.child(Label::new("Stream").size(12.5).line_height(16.).weight(500.).color(color).nowrap())
            });
        let stream = if streaming {
            div()
                .flex()
                .flex_1()
                .flex_basis(px(0.))
                .min_w_0()
                .h_full()
                .rounded(t.radius_md - px(1.))
                .bg(t.color_accent.opacity(0.15))
                .child(stream)
                .when(clear, |this| {
                    let button = cell("user-panel-clear-annotations", IconName::SettingsTrash, 16., "Clear all annotations", Tint::lit(live_hover, &t), &t, ring);
                    this.child(
                        column(button, extra_width)
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(|_: &ClickEvent, _, cx| actions::annotations::clear_own_stream_annotations(cx)),
                    )
                })
                .into_any_element()
        } else {
            stream.into_any_element()
        };

        let sounds_color = if v.soundboard_playing { t.color_accent_bright } else { t.color_text_primary };
        let sounds_tint = if v.soundboard_playing {
            Tint {
                fill: Some(t.color_soundboard.opacity(0.28)),
                hover: t.color_soundboard.opacity(0.38),
                icon: t.color_accent_bright,
                icon_hover: t.color_accent_bright,
            }
        } else {
            Tint { fill: None, hover: t.color_surface_active, icon: sounds_color, icon_hover: t.color_text_bright }
        };
        let sounds = opens(
            cell("user-panel-soundboard", IconName::StageSounds, 16., "Soundboard", sounds_tint, &t, ring)
                .h_full()
                .gap(px(6.))
                .when_some(sounds_label, |this, label| {
                    this.child(Label::new(label).size(12.5).line_height(16.).weight(500.).color(sounds_color).nowrap())
                }),
            PanelAction::Soundboard,
            &self.soundboard_bounds,
        );
        let sounds = if compact_sounds {
            column(sounds, Some(38.))
        } else {
            sounds.flex_1().flex_basis(px(0.)).min_w_0()
        };
        let divider = div()
            .flex()
            .flex_none()
            .w(px(1.))
            .h_full()
            .items_center()
            .justify_center()
            .child(div().w(px(1.)).h(px(16.)).bg(t.color_border));
        div()
            .flex()
            .h(px(32.))
            .rounded(t.radius_md)
            .border_1()
            .border_color(t.color_border)
            .bg(t.color_bg_lighter)
            .child(stream)
            .child(divider)
            .child(sounds)
    }

    /// The line under our name: the custom status with at most one badge (Stream > Game > Music),
    /// else live streaming / activity, else the status's name.
    fn status_line(&self, streaming: bool, cx: &App) -> AnyElement {
        let t = crate::ink::base(cx);
        let text = Type::own(cx);
        let own = Model::global(cx).live.presence.own.read(cx);
        let activity = (own.status != OwnStatus::Invisible && !streaming).then(|| own.activity.clone()).flatten();
        match (own.message.clone(), streaming, activity) {
            (Some(message), streaming, activity) => div()
                .flex()
                .items_center()
                .gap_1()
                .min_w_0()
                .when(streaming, |row| row.child(StreamingBadge::new("user-panel-live").size(14.)))
                .when_some(activity, |row, act| row.child(ActivityBadge::new("user-panel-act", act).size(14.).glyph_size(13.)))
                .child(
                    div().min_w_0().child(
                        StatusMessageText::new(message).size(text.detail).line_height(text.detail_line).color(t.color_text_secondary).emoji_size(13.),
                    ),
                )
                .into_any_element(),
            (None, true, _) if name_room(self.width) < STREAMING_ROOM * cx.theme().scaled.ui_text_scale => div()
                .flex()
                .items_center()
                .gap_1()
                .child(StreamingBadge::new("user-panel-live").size(13.))
                .child(text.detail("Live".into(), t.color_text_secondary).weight(600.).nowrap())
                .into_any_element(),
            (None, true, _) => StreamingLine::new().size(text.detail).line_height(text.detail_line).icon_size(13.).into_any_element(),
            (None, false, Some(activity)) => ActivityLine::new(activity)
                .size(text.detail)
                .line_height(text.detail_line)
                .color(t.color_text_secondary)
                .icon_size(13.)
                .into_any_element(),
            (None, false, None) => {
                let short = own.display() == DisplayStatus::Dnd && name_room(self.width) < DND_ROOM * cx.theme().scaled.ui_text_scale;
                let label = if short { "DND" } else { own.display().label() };
                text.detail(SharedString::new_static(label), t.color_text_secondary).truncate().into_any_element()
            }
        }
    }
}

impl Render for UserPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let t = crate::ink::base(cx);
        let ring = cx.theme().shadow_ring.clone();
        let text = Type::own(cx);
        let narrow = self.width < NARROW;
        let auth = model.auth.read(cx);
        let (me, username) = (auth.uid, auth.username.clone().unwrap_or_default());
        let voice = &model.live.voice;
        let session = voice.session.read(cx);
        let (connected, call_peer, muted, deafened, muted_speaking) =
            (session.connected(), session.call_peer, session.muted, session.deafened, session.muted_speaking);
        let (error, frequency, studio_running) = (session.error.clone(), session.frequency, session.studio_active);
        // No SPEAK in the connected channel (permissions v3): the mic reads as muted.
        let speak_blocked = speak_blocked(&model, cx);
        let mic_off = muted || speak_blocked;
        let show_muted_speaking = shows_muted_bubble(muted_speaking, speak_blocked);
        // As drawn, for the self-tests: the mic blocked by a missing SPEAK, and the bubble.
        crate::probes::flag("user-panel-speak-blocked", speak_blocked);
        crate::probes::flag("user-panel-muted-speaking", show_muted_speaking);
        let (streaming, stream_banner_data) = {
            let own_stream = voice.own_stream.read(cx);
            let data = own_stream.live().map(|live| ActiveStreamBanner {
                source_name: own_stream.display_source_name(),
                is_window: own_stream.source_is_window,
                icon: own_stream.source_icon.clone(),
                spec: format_stream_spec(live.height, live.fps),
                reconfiguring: own_stream.reconfiguring,
                show_audio: live.has_audio && actions::voice::can_pick_stream_audio_apps(),
            });
            (data.is_some(), data)
        };
        let stream_t = motion::transition_flag(window, cx, "user-panel-stream-banner-t", streaming, STREAM_BANNER);
        let stream_animating = stream_t > 0.001 && stream_t < 0.999;
        if let Some(data) = &stream_banner_data {
            // Keep an icon-free snapshot for the exit collapse (OwnStream drops `source_icon`
            // as soon as it transitions to Idle, so we never retain a dropped GPU image).
            self.last_stream_banner = Some(ActiveStreamBanner {
                icon: None,
                reconfiguring: false,
                ..data.clone()
            });
        } else if stream_t <= 0.001 {
            self.last_stream_banner = None;
        }
        let stream_banner = (stream_t > 0.001).then(|| {
            if let Some(data) = stream_banner_data {
                Some(self.stream_banner(data, true, stream_t, cx))
            } else {
                self.last_stream_banner.clone().map(|data| self.stream_banner(data, false, stream_t, cx))
            }
        }).flatten();
        let speaking_store = voice.speaking.read(cx);
        let speaking = speaking_store.is_speaking(me);
        let soundboard_playing = speaking_store.is_soundboard(me);
        let whispering = speaking_store.is_whispering(me);

        self.call_peer = call_peer;
        self.watch_session_names(connected.as_ref(), cx);
        let names: Option<(SharedString, SharedString)> = if let Some(peer) = call_peer {
            // The peer's name (`UserPanel.tsx` draws the uid: people never see uids, quirk #71).
            Some((decibell_common::user_name(peer, &SharedString::default(), cx), "Call".into()))
        } else {
            connected.as_ref().map(|(server, channel)| {
                let community = model.community(*server, cx);
                let channel = community.as_ref().and_then(|c| c.channels.read(cx).get(channel).map(|c| c.name.clone()));
                let place = community.map(|c| c.meta.read(cx).name.clone()).filter(|name| !name.is_empty());
                (channel.unwrap_or_else(|| "Voice".into()), place.unwrap_or_else(|| "Connected".into()))
            })
        };
        let has_streams = !voice.streams.read(cx).session(connected.as_ref(), call_peer.is_some()).is_empty();
        let voice_section = names.map(|(title, place)| {
            crate::probes::text("user-panel-session", &title);
            let in_voice = InVoice {
                title,
                place,
                is_call: call_peer.is_some(),
                frequency,
                error,
                streaming,
                has_streams,
                soundboard_playing,
                studio_running,
            };
            self.voice_section(in_voice, window, cx)
        });

        let own = model.live.presence.own.read(cx);
        let (supported, status, own_status, message) = (own.supported, own.display(), own.status, own.message.clone());
        let own_ring_color = if whispering {
            Some(t.color_whisper)
        } else if soundboard_playing {
            Some(t.color_soundboard)
        } else if speaking {
            Some(t.color_success)
        } else {
            None
        };
        let avatar_radius = cx.theme().avatar_radius(px(SLOT));
        let avatar = div()
            .relative()
            .flex_none()
            .size(px(SLOT))
            // The speaking / soundboard ring flips instantly (no transition). An outline of its own,
            // set off from the picture: a spread shadow would keep the picture's corner radius.
            .when_some(own_ring_color, |this, color| {
                this.child(
                    div()
                        .absolute()
                        .top(px(-3.))
                        .left(px(-3.))
                        .size(px(SLOT + 6.))
                        .rounded(avatar_radius + px(3.))
                        .border_2()
                        .border_color(color),
                )
            })
            .child(UserAvatar::new(me, username.clone(), SLOT))
            .when(supported, |this| {
                this.child(
                    div()
                        .absolute()
                        .bottom(px(-3.))
                        .right(px(-3.))
                        .child(StatusDot::new(dot_presence(status), t.color_bg_light).size(12.).ring_width(2.)),
                )
            });
        // Our avatar, name and status line; a button opening the status menu where central
        // understands statuses.
        let identity = div()
            .id("user-panel-identity")
            .relative()
            .flex()
            .map(|this| if narrow { this.flex_none() } else { this.flex_1().min_w_0() })
            .my(px(-3.))
            .ml(px(-3.))
            .py(px(3.))
            .pl(px(3.))
            .items_center()
            .gap(px(SLOT_GAP))
            .rounded(t.radius_md)
            .when(supported, |this| {
                this.hover(move |s| s.bg(t.color_surface_hover))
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
            })
            .child(avatar)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .children(crate::probes::probe("user-panel-name"))
                    .child(text.title(username, &t).weight(450.))
                    .when(supported, |this| this.child(self.status_line(streaming, cx))),
            );

        let tint = |off: bool| if off { Tint::off(&t) } else { Tint::quiet(t.color_surface_hover, &t) };
        let mic_title = if speak_blocked {
            "You can't speak in this channel"
        } else if muted {
            "Unmute"
        } else {
            "Mute"
        };
        let columns = Columns::of(self.width);
        let mic_tint = tint(mic_off);
        let mute_icon = if mic_off { IconName::VoiceMute } else { IconName::StageMic };
        let mute = split(
            Split {
                id: "user-panel-mic",
                arrow_id: "user-panel-input-devices",
                arrow_title: "Input device",
                action: PanelAction::InputDevices,
            },
            cell("user-panel-mute", mute_icon, 19., mic_title, mic_tint.part(&t), &t, &ring)
                .on_click(|_, _, cx| actions::voice::toggle_mute(cx))
                .when(show_muted_speaking, |this| this.child(muted_speech_bubble("user-panel-muted-speaking", cx))),
            mic_tint,
            columns.cell,
            &self.mute_bounds,
            &t,
            &ring,
        );
        let (deafen_icon, deafen_title) =
            if deafened { (IconName::StageHeadphonesOff, "Undeafen") } else { (IconName::StageHeadphones, "Deafen") };
        let sound_tint = tint(deafened);
        let deafen = split(
            Split {
                id: "user-panel-sound",
                arrow_id: "user-panel-output-devices",
                arrow_title: "Output device",
                action: PanelAction::OutputDevices,
            },
            cell("user-panel-deafen", deafen_icon, 19., deafen_title, sound_tint.part(&t), &t, &ring)
                .on_click(|_, _, cx| actions::voice::toggle_deafen(cx)),
            sound_tint,
            columns.cell,
            &self.deafen_bounds,
            &t,
            &ring,
        );
        let settings = column(cell("user-panel-settings", IconName::SettingsGear, 19., "Settings", tint(false), &t, &ring), Some(columns.cell)).on_click(|_, _, cx| {
            let overlays = Model::global(cx).overlays.clone();
            overlays.update(cx, |o, cx| o.open_modal(modal::SETTINGS, cx));
        });
        let controls = div()
            .flex()
            .flex_none()
            // In a row of their own, from edge to edge.
            .map(|this| if narrow { this.justify_between() } else { this.gap(px(columns.gap - DEVICE_ARROW)) })
            .children([mute, deafen, settings].map(|button| button.h(px(32.))));

        let height = self.height.clone();
        let identity_bounds = self.identity_bounds.get();
        let menu = self.status_menu.map(|at| status_menu(at, identity_bounds, own_status, message, cx));

        let card = div()
            .relative()
            .w_full()
            .min_h(px(PanelHeight::RESTING))
            .rounded(t.radius_xl)
            .border_1()
            .border_color(t.color_border)
            .bg(t.color_bg_light)
            .shadow(cx.theme().shadow_float.clone())
            // Where the self-tests read the panel's top: the sidebars' lists end 8 px above it.
            .children(crate::probes::probe("user-panel"))
            // Publish the settled panel height for the sidebar lists above it (skip mid-animation
            // frames so channel/DM lists don't re-render every vsync while the banner unfolds).
            .child(
                canvas(
                    move |bounds, window, cx| {
                        if stream_animating {
                            return;
                        }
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
            .children(stream_banner)
            .children(voice_section)
            .child(
                div()
                    .flex()
                    .px(px(PAD_X))
                    .py(px(PAD))
                    .map(|this| if narrow { this.flex_col().gap(px(6.)) } else { this.items_center().gap(px(NAME_GAP)) })
                    .child(identity)
                    .child(controls),
            )
            .children(menu);

        // Fill our cached slot and pin the card to the bottom so height transitions grow upward on
        // the exact same frame without waiting on a parent height update. No background or mouse
        // handler here so pointer events above the card pass through to the sidebar underneath.
        div().size_full().flex().flex_col().justify_end().child(card)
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
    use super::*;

    #[test]
    fn the_muted_bubble_needs_speak() {
        assert!(shows_muted_bubble(true, false));
        assert!(!shows_muted_bubble(true, true));
        assert!(!shows_muted_bubble(false, false));
        assert!(!shows_muted_bubble(false, true));
    }

    #[test]
    fn a_frequencys_tooltip_counts_the_others() {
        assert_eq!(frequency_tip(4, false, 0), "Frequency 4");
        assert_eq!(frequency_tip(0, false, 2), "Frequency 0 · 2 here");
        assert_eq!(frequency_tip(3, true, 0), "You're on frequency 3");
        assert_eq!(frequency_tip(3, true, 1), "You're on frequency 3 with 1 other");
        assert_eq!(frequency_tip(3, true, 2), "You're on frequency 3 with 2 others");
    }
}

/// The panel laid out and clicked, on the shell's fixture.
#[cfg(all(test, feature = "fixtures"))]
mod layout_tests {
    use decibell_core::events::{CoreEvent, VoicePresenceUpdatedPayload, VoiceUserStatePayload};
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::*;
    use crate::fixture::{self, ME, ME_NAME, Scene};
    use crate::probes;

    /// Holds the panel as the sidebar does: as wide as it is given, as tall as it comes out.
    struct Host(Entity<UserPanel>);

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(div().absolute().top_0().left_0().right_0().child(self.0.clone()))
        }
    }

    /// The panel in a window as wide as it is in a sidebar `sidebar` px wide.
    fn panel(scene: Scene, sidebar: u32, cx: &mut TestAppContext) -> (Model, Entity<UserPanel>, &mut VisualTestContext) {
        probes::enable_for_selftest();
        probes::forget_all();
        let model = cx.update(|cx| {
            decibell_ui::init(cx, decibell_theme::ThemeId::default()).expect("the theme and fonts");
            cx.set_reduce_motion(true);
            let model = fixture::apply(scene, cx);
            model.layout.update(cx, |l, cx| l.set_sidebar_width(sidebar as f32, cx));
            model
        });
        let (host, cx) = cx.add_window_view(|_, cx| {
            let height = cx.new(|_| PanelHeight(PanelHeight::RESTING));
            Host(cx.new(|cx| UserPanel::new(height, cx)))
        });
        let panel = host.read_with(cx, |h, _| h.0.clone());
        cx.simulate_resize(size(px(panel_width(sidebar)), px(400.)));
        cx.run_until_parked();
        (model, panel, cx)
    }

    fn at(key: &str) -> Bounds<Pixels> {
        probes::bounds(key).unwrap_or_else(|| panic!("{key} isn't drawn"))
    }

    fn middle(key: &str) -> f32 {
        f32::from(at(key).center().x)
    }

    #[gpui::test]
    fn outside_voice_the_panel_is_one_row_of_its_resting_height(cx: &mut TestAppContext) {
        let (_, _, _cx) = panel(Scene::Home, 240, cx);
        // The probe is laid out inside the panel's 1 px border, here and below.
        assert_eq!(f32::from(at("user-panel").size.height) + 2., PanelHeight::RESTING);
        assert_eq!(PanelHeight::RESTING, 52.);
        assert!(probes::bounds("user-panel-frequency").is_none(), "no dial outside voice");
    }

    /// At the default sidebar and at a wide one, where the buttons stand further apart.
    fn the_rows_line_up(sidebar: u32, cx: &mut TestAppContext) {
        let (_, _, _cx) = panel(Scene::Server, sidebar, cx);
        assert!((middle("user-panel-disconnect") - middle("user-panel-settings")).abs() < 0.01);
        // The combined audio-controls button sits directly to the left of Disconnect on the same row.
        let (audio, disconnect) = (at("user-panel-audio-controls"), at("user-panel-disconnect"));
        assert!(audio.right() <= disconnect.left(), "audio {audio:?} not left of disconnect {disconnect:?}");
        assert!((f32::from(audio.center().y) - f32::from(disconnect.center().y)).abs() < 0.01);
        assert!(probes::bounds("user-panel-spatial").is_none());
        assert!(probes::bounds("user-panel-mic-control").is_none());
        // The toolbar splits cleanly between Stream and Soundboard.
        let (stream, sounds) = (at("user-panel-stream"), at("user-panel-soundboard"));
        assert!(stream.right() <= sounds.left(), "stream {stream:?} overlaps sounds {sounds:?}");
        assert!((f32::from(stream.size.width) - f32::from(sounds.size.width)).abs() <= 1.);
        // The dial runs from border to border.
        let (panel, dial) = (at("user-panel"), at("user-panel-frequency"));
        assert_eq!((dial.left(), dial.right()), (panel.left(), panel.right()));
        // Beside our name, not under it.
        let (name, mute) = (at("user-panel-name"), at("user-panel-mute"));
        assert!(name.right() <= mute.left() && mute.center().y > name.top() && mute.center().y < name.bottom());
        // As wide as the labels are measured against.
        assert_eq!(f32::from(name.size.width), name_room(panel_width(sidebar)));
    }

    #[gpui::test]
    fn the_buttons_of_the_three_rows_share_columns(cx: &mut TestAppContext) {
        the_rows_line_up(240, cx);
    }

    #[gpui::test]
    fn on_a_wide_panel_too(cx: &mut TestAppContext) {
        the_rows_line_up(353, cx);
    }

    #[test]
    fn standing_further_apart_leaves_room_for_the_longest_status() {
        assert!(name_room(ROOMY) >= DND_ROOM && name_room(ROOMY) >= STREAMING_ROOM);
        // One pixel less, the buttons are together and the name has more.
        assert!(name_room(ROOMY - 1.) > name_room(ROOMY));
        // The least a name gets beside the buttons.
        assert_eq!(name_room(NARROW), 50.);
    }

    #[gpui::test]
    fn the_arrows_and_a_right_click_open_the_device_menus(cx: &mut TestAppContext) {
        type Asked = Vec<(PanelAction, Bounds<Pixels>)>;
        let asked = std::rc::Rc::new(std::cell::RefCell::new(Asked::new()));
        let heard = asked.clone();
        cx.update(|cx| crate::slots::register_user_panel_action(cx, move |action, bounds, _, _| heard.borrow_mut().push((action, bounds))));
        for sidebar in [180, 240, 353] {
            let (model, _, cx) = panel(Scene::Home, sidebar, cx);
            for (button, arrow, action) in [
                ("user-panel-mute", "user-panel-input-devices", PanelAction::InputDevices),
                ("user-panel-deafen", "user-panel-output-devices", PanelAction::OutputDevices),
            ] {
                let (button, arrow) = (at(button), at(arrow));
                // One shape: the arrow follows the button at once, and is as tall.
                assert_eq!((arrow.left(), arrow.top(), arrow.bottom()), (button.right(), button.top(), button.bottom()));
                assert_eq!(f32::from(arrow.size.width), DEVICE_ARROW);
                cx.simulate_click(arrow.center(), Modifiers::none());
                cx.simulate_mouse_down(button.center(), MouseButton::Right, Modifiers::none());
                // Both name the whole shape, whose right end the menu knows as the arrow.
                let whole = Bounds::from_corners(button.origin, arrow.bottom_right());
                assert_eq!(asked.take(), [(action, whole), (action, whole)]);
            }
            let session = cx.update(|_, cx| (model.live.voice.session.read(cx).muted, model.live.voice.session.read(cx).deafened));
            assert_eq!(session, (false, false), "an arrow muted or deafened");
        }
    }

    #[gpui::test]
    fn a_narrow_panel_gives_the_buttons_a_row_of_their_own(cx: &mut TestAppContext) {
        let (_, _, _cx) = panel(Scene::Server, 180, cx);
        let (panel, name) = (at("user-panel"), at("user-panel-name"));
        let buttons = ["user-panel-mute", "user-panel-input-devices", "user-panel-deafen", "user-panel-output-devices", "user-panel-settings"].map(at);
        for button in buttons {
            assert!(button.top() >= name.bottom(), "{button:?} beside the name at {name:?}");
            assert!(button.left() >= panel.left() && button.right() <= panel.right());
        }
        // In order, each pair together and apart from the next.
        assert!(buttons[2].left() - buttons[1].right() > px(8.) && buttons[4].left() - buttons[3].right() > px(8.), "{buttons:?}");
        for key in ["user-panel-stream", "user-panel-soundboard", "user-panel-audio-controls", "user-panel-disconnect"] {
            assert!(at(key).left() >= panel.left() && at(key).right() <= panel.right(), "{key} leaves the panel");
        }
    }

    #[gpui::test]
    fn a_click_on_the_dial_tunes_and_the_arrow_keys_step(cx: &mut TestAppContext) {
        let (model, _, cx) = panel(Scene::Server, 240, cx);
        let tuned = |cx: &mut VisualTestContext| cx.update(|_, cx| model.live.voice.session.read(cx).frequency);
        assert_eq!(tuned(cx), 0);
        cx.simulate_click(at("user-panel-frequency:7").center(), Modifiers::none());
        assert_eq!(tuned(cx), 7);
        // The click left the dial focused.
        cx.simulate_keystrokes("right right");
        assert_eq!(tuned(cx), 9);
        cx.simulate_keystrokes("left");
        assert_eq!(tuned(cx), 8);
    }

    #[gpui::test]
    fn the_dial_knows_who_else_is_on_a_frequency(cx: &mut TestAppContext) {
        let (model, panel, cx) = panel(Scene::Server, 240, cx);
        // The fixture: perf2 with us in Squad, both on 0. We don't count ourselves.
        assert_eq!(panel.read_with(cx, |p, _| p.others), [1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let state = |name: &str, uid: i64, voice_frequency: u8| VoiceUserStatePayload {
            username: name.into(),
            uid,
            is_muted: false,
            is_deafened: false,
            is_server_muted: false,
            is_server_deafened: false,
            is_suppressed: false,
            voice_frequency,
        };
        let moved = CoreEvent::VoicePresenceUpdated(VoicePresenceUpdatedPayload {
            server_id: fixture::DAILY_GAMING.to_string(),
            channel_id: "squad".into(),
            participants: vec!["perf2".into(), ME_NAME.into()],
            participant_uids: vec![7, ME],
            user_states: vec![state("perf2", 7, 5), state(ME_NAME, ME, 0)],
            user_capabilities: Vec::new(),
            active_duration_ms: None,
        });
        cx.update(|_, cx| decibell_model::events::route(&model, moved, cx));
        cx.run_until_parked();
        assert_eq!(panel.read_with(cx, |p, _| p.others), [0, 0, 0, 0, 0, 1, 0, 0, 0, 0]);
    }

    #[gpui::test]
    fn live_stream_shows_top_banner_aligned_with_controls_and_opens_stream_controls(cx: &mut TestAppContext) {
        use decibell_model::live::voice::VideoCodec;
        use decibell_model::live::voice::streams::{LiveStream, OwnStreamPhase};

        let asked = std::rc::Rc::new(std::cell::RefCell::new(Vec::<PanelAction>::new()));
        let heard = asked.clone();
        cx.update(|cx| crate::slots::register_user_panel_action(cx, move |action, _, _, _| heard.borrow_mut().push(action)));

        for sidebar in [180, 240, 353] {
            let (model, _, cx) = panel(Scene::Server, sidebar, cx);
            assert!(probes::bounds("user-panel-stream-banner").is_none());
            cx.update(|_, cx| {
                model.live.voice.own_stream.update(cx, |o, cx| {
                    o.set_source_display(Some("Screen 1".into()), false, None, cx);
                    o.set_phase(
                        OwnStreamPhase::Live(LiveStream {
                            codec: VideoCodec::H265,
                            enforced: VideoCodec::Unknown,
                            width: 2560,
                            height: 1440,
                            fps: 60,
                            has_audio: true,
                            encoder: "NVENC (NVIDIA)".into(),
                            server: Some(ServerId::from_central(fixture::DAILY_GAMING)),
                            channel: Some("squad".into()),
                        }),
                        cx,
                    );
                });
            });
            cx.run_until_parked();
            let (panel_rect, banner, stop, disconnect, audio_controls) = (
                at("user-panel"),
                at("user-panel-stream-banner"),
                at("user-panel-stop-stream"),
                at("user-panel-disconnect"),
                at("user-panel-audio-controls"),
            );
            assert!(banner.bottom() <= disconnect.top(), "banner must sit above voice session row");
            assert!(stop.left() >= panel_rect.left() && stop.right() <= panel_rect.right());
            assert!(
                (f32::from(stop.center().x) - f32::from(disconnect.center().x)).abs() < 0.5,
                "stop stream {stop:?} should align vertically with disconnect {disconnect:?}"
            );
            if actions::voice::can_pick_stream_audio_apps() {
                let stream_audio = at("user-panel-stream-audio");
                assert!(
                    stream_audio.right() <= stop.left(),
                    "stream audio {stream_audio:?} must sit to the left of stop {stop:?}"
                );
                assert!(
                    (f32::from(stream_audio.center().y) - f32::from(stop.center().y)).abs() < 0.5,
                    "stream audio {stream_audio:?} should share the banner row with stop {stop:?}"
                );
                assert!(
                    (f32::from(stream_audio.center().x) - f32::from(audio_controls.center().x)).abs() < 0.5,
                    "stream audio {stream_audio:?} should align vertically with audio controls {audio_controls:?}"
                );
                // Toolbar Stream & Soundboard remain evenly split now that stream audio lives in the banner.
                let (stream_btn, sounds_btn) = (at("user-panel-stream"), at("user-panel-soundboard"));
                assert!((f32::from(stream_btn.size.width) - f32::from(sounds_btn.size.width)).abs() <= 1.);
                asked.borrow_mut().clear();
                cx.simulate_click(stream_audio.center(), Modifiers::none());
                assert_eq!(asked.take(), [PanelAction::StreamAudio]);
            }
            asked.borrow_mut().clear();
            cx.simulate_click(at("user-panel-stream").center(), Modifiers::none());
            cx.simulate_click(at("user-panel-stream-info").center(), Modifiers::none());
            assert_eq!(asked.take(), [PanelAction::StreamControls, PanelAction::StreamControls]);
            // Turning stream audio off hides the stream-sound button from the banner.
            cx.update(|_, cx| {
                model.live.voice.own_stream.update(cx, |o, cx| {
                    if let Some(cur) = o.live().cloned() {
                        o.set_phase(OwnStreamPhase::Live(LiveStream { has_audio: false, ..cur }), cx);
                    }
                });
            });
            cx.run_until_parked();
            probes::forget_all();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            assert!(probes::bounds("user-panel-stream-audio").is_none());
            let stop = at("user-panel-stop-stream");
            // Clicking the top banner's Stop button ends the stream and removes the banner.
            cx.simulate_click(stop.center(), Modifiers::none());
            cx.run_until_parked();
            assert!(!cx.update(|_, cx| model.live.voice.own_stream.read(cx).is_live()));
        }
    }

    #[gpui::test]
    fn stream_banner_animation_keeps_panel_bottom_locked_and_passes_clicks_above_card(cx: &mut TestAppContext) {
        use decibell_model::live::voice::VideoCodec;
        use decibell_model::live::voice::streams::{LiveStream, OwnStreamPhase};
        use gpui::StyleRefinement;

        struct CachedSidebarHost {
            panel: Entity<UserPanel>,
            sidebar_clicks: Rc<Cell<usize>>,
        }

        impl Render for CachedSidebarHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.sidebar_clicks.clone();
                div()
                    .relative()
                    .size_full()
                    .child(
                        div()
                            .id("behind-sidebar-button")
                            .w_full()
                            .h(px(40.))
                            .on_click(move |_, _, _| clicks.set(clicks.get() + 1)),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom(px(8.))
                            .left(px(6.))
                            .right(px(6.))
                            .child(self.panel.clone().cached(StyleRefinement::default().size_full())),
                    )
            }
        }

        probes::enable_for_selftest();
        probes::forget_all();
        let model = cx.update(|cx| {
            decibell_ui::init(cx, decibell_theme::ThemeId::default()).expect("the theme and fonts");
            cx.set_reduce_motion(false);
            let model = fixture::apply(Scene::Server, cx);
            model.layout.update(cx, |l, cx| l.set_sidebar_width(240., cx));
            model
        });
        let sidebar_clicks = Rc::new(Cell::new(0));
        let (_, cx) = cx.add_window_view(|_, cx| {
            let height = cx.new(|_| PanelHeight(PanelHeight::RESTING));
            CachedSidebarHost {
                panel: cx.new(|cx| UserPanel::new(height, cx)),
                sidebar_clicks: sidebar_clicks.clone(),
            }
        });
        cx.simulate_resize(size(px(240.), px(600.)));
        cx.run_until_parked();

        // Clicks in the transparent area above the card must still hit the sidebar underneath.
        cx.simulate_click(point(px(120.), px(20.)), Modifiers::none());
        assert_eq!(sidebar_clicks.get(), 1, "transparent area above UserPanel blocked sidebar click");

        let base_rect = at("user-panel");
        let expected_bottom = f32::from(base_rect.bottom());
        let mut prev_top = f32::from(base_rect.top());

        // Start streaming and step through the entire enter animation frame by frame.
        cx.update(|_, cx| {
            model.live.voice.own_stream.update(cx, |o, cx| {
                o.set_source_display(Some("Screen 1".into()), false, None, cx);
                o.set_phase(
                    OwnStreamPhase::Live(LiveStream {
                        codec: VideoCodec::H265,
                        enforced: VideoCodec::Unknown,
                        width: 2560,
                        height: 1440,
                        fps: 60,
                        has_audio: true,
                        encoder: "NVENC (NVIDIA)".into(),
                        server: Some(ServerId::from_central(fixture::DAILY_GAMING)),
                        channel: Some("squad".into()),
                    }),
                    cx,
                );
            });
        });

        cx.run_until_parked();

        for step in 0..20 {
            cx.background_executor.advance_clock(Duration::from_millis(16));
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
            let rect = at("user-panel");
            let bottom = f32::from(rect.bottom());
            let top = f32::from(rect.top());
            assert!(
                (bottom - expected_bottom).abs() < 0.01,
                "enter frame {step}: bottom jumped from {expected_bottom} to {bottom}"
            );
            assert!(
                top <= prev_top + 0.01,
                "enter frame {step}: top moved downward from {prev_top} to {top}"
            );
            prev_top = top;
        }
        assert!(prev_top < f32::from(base_rect.top()) - 30., "banner should have expanded upward");
        assert_eq!(
            cx.update(|window, cx| window.simulate_next_frame(cx)),
            0,
            "no frames should be requested once settled"
        );

        // Stop streaming and step through the entire exit animation frame by frame.
        cx.update(|_, cx| {
            model.live.voice.own_stream.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Idle, cx));
        });
        cx.run_until_parked();
        for step in 0..20 {
            cx.background_executor.advance_clock(Duration::from_millis(16));
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
            let rect = at("user-panel");
            let bottom = f32::from(rect.bottom());
            let top = f32::from(rect.top());
            assert!(
                (bottom - expected_bottom).abs() < 0.01,
                "exit frame {step}: bottom jumped from {expected_bottom} to {bottom}"
            );
            assert!(
                top >= prev_top - 0.01,
                "exit frame {step}: top moved upward from {prev_top} to {top}"
            );
            prev_top = top;
        }
        assert!(
            (prev_top - f32::from(base_rect.top())).abs() < 0.01,
            "panel should return to exact resting top"
        );
        assert_eq!(
            cx.update(|window, cx| window.simulate_next_frame(cx)),
            0,
            "no frames should be requested once collapsed"
        );
    }
}
