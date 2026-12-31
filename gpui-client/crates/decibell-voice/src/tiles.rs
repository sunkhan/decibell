//! The stage's tiles (`stage/StageTiles.tsx`): a participant, a live stream, the "+N more" tile,
//! the "+N streams" tile.
//!
//! Each tile is its own entity drawn as a cached view at the width the stage computed: the stage
//! pushes what it knows (flags, width) and a tile notifies itself only when that changed. A tile
//! subscribes to exactly its own keyed events: speaking for its uid, its person's name and
//! picture, its stream's poster and first picture. A speaking flip redraws that tile and
//! nothing else (the stage replays the others' last paint).
//!
//! Two surface families, as in the renderer: participant tiles sit on the theme (bg-light washed
//! with the person's avatar colour); stream tiles are video, so what is over them is the fixed
//! dark scrim of [`crate::scrim`].

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use decibell_common::{BoundsCell, NicknameWatch, UserAvatar, Watch, display_name, open_profile_beside, open_user_menu, user_name, want_member};
use decibell_model::live::voice::speaking::{SoundboardPlayingChanged, SpeakingChanged, WhisperingChanged};
use decibell_model::live::voice::streams::{StreamInfo, ThumbnailChanged};
use decibell_model::live::voice::whisper::WhisperTargetChanged;
use decibell_model::stores::layout::LayoutEvent;
use decibell_model::{Model, ServerId, Uid, actions};
use decibell_ui::identity::{avatar_color, person_slot};
use decibell_ui::motion::mix;
use decibell_ui::{ActiveTheme as _, DismissEvent, FontRole, Icon, IconName, Label, Popover, Side, Spinner, title_tooltip};
use decibell_video::{Fit, VideoView, Viewer};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, Bounds, ClickEvent, Context, Element, GlobalElementId, Hsla,
    ImageSource, InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent, ObjectFit, Pixels, Point,
    Render, SharedString, Subscription, Window, canvas, div, img, point, prelude::*, px,
};

use crate::layout::avatar_for;
use crate::scrim::{self, LiveSize, black, white};
use crate::video_events::{StreamStateChanged, StreamStates};

/// `outline-2 -outline-offset-2`: a 2 px ring inside the tile's edge, over its border.
pub fn inset_outline(color: Hsla, radius: gpui::Pixels) -> impl IntoElement {
    // An absolute child sits inside the tile's 1 px border: −1 px puts it on the border box, where
    // `outline-2 -outline-offset-2` draws (the outer 2 px, over the border).
    div().absolute().top(px(-1.)).left(px(-1.)).right(px(-1.)).bottom(px(-1.)).rounded(radius).border_2().border_color(color)
}

/// A `role="button" tabIndex={0}` element (the stage's tiles): a tab stop that Enter / Space click
/// (GPUI's keyboard click reaches `on_click`), drawn with `base` plus the theme's focus ring while
/// focused from the keyboard.
pub fn tab_stop(el: gpui::Stateful<gpui::Div>, base: &[gpui::BoxShadow], cx: &App) -> gpui::Stateful<gpui::Div> {
    let shadow: Vec<gpui::BoxShadow> = base.iter().chain(cx.theme().shadow_ring.iter()).cloned().collect();
    el.tab_index(0).focus_visible(move |s| s.shadow(shadow))
}

/// `ring-N ring-<color>`: a spread shadow of `width` around a box.
pub fn ring(color: Hsla, width: f32) -> Vec<gpui::BoxShadow> {
    vec![gpui::BoxShadow { color, offset: point(px(0.), px(0.)), blur_radius: px(0.), spread_radius: px(width), inset: false }]
}

// ── participant tile ─────────────────────────────────────────────────────────────────────

/// What the stage knows about one participant tile.
#[derive(Debug, Clone, PartialEq)]
pub struct PersonData {
    pub uid: Uid,
    /// The name the roster carried (drawn through the users store).
    pub name: SharedString,
    pub server: Option<ServerId>,
    pub local: bool,
    pub muted: bool,
    pub deafened: bool,
    pub server_muted: bool,
    pub server_deafened: bool,
    /// No SPEAK in this channel (permissions v3).
    pub suppressed: bool,
    pub streaming: bool,
    pub locally_muted: bool,
    pub width: f32,
}

static PARTICIPANT_ENTER_SEQ: AtomicU64 = AtomicU64::new(1);

pub struct ParticipantTile {
    data: PersonData,
    bounds: BoundsCell,
    /// Monotonic id for the one-shot entrance animation when a participant joins the stage.
    entered: u64,
    /// Their nickname in the voice session's community (looked up, followed).
    nickname: NicknameWatch,
    _watch: Watch,
}

impl ParticipantTile {
    pub fn new(data: PersonData, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch
            .event(&model.live.voice.speaking, cx, |this: &mut Self, e: &SpeakingChanged| e.uid == this.data.uid)
            .event(&model.live.voice.speaking, cx, |this: &mut Self, e: &SoundboardPlayingChanged| e.uid == this.data.uid)
            .event(&model.live.voice.speaking, cx, |this: &mut Self, e: &WhisperingChanged| e.uid == this.data.uid)
            .event(&model.live.voice.whisper_list, cx, |this: &mut Self, e: &WhisperTargetChanged| e.uid == this.data.uid)
            .people(cx, |this: &Self, uid| uid == this.data.uid);
        let mut nickname = NicknameWatch::default();
        nickname.follow(data.server, data.uid, cx);
        let entered = PARTICIPANT_ENTER_SEQ.fetch_add(1, Ordering::Relaxed);
        Self { data, bounds: BoundsCell::new(), entered, nickname, _watch: watch }
    }

    /// The width the stage gave it.
    pub fn width(&self) -> f32 {
        self.data.width
    }

    /// Last measured window bounds of this tile (used by exit animations when a participant leaves).
    pub fn last_bounds(&self) -> Bounds<Pixels> {
        self.bounds.get()
    }

    /// Latest participant snapshot drawn by this tile.
    pub fn data(&self) -> &PersonData {
        &self.data
    }

    /// The stage's latest word on this tile: redraws only when it changed. The width alone needs
    /// no notify: the tile is laid out at it, and a cached view re-renders when its bounds move.
    pub fn set(&mut self, data: PersonData, cx: &mut Context<Self>) {
        if data != self.data {
            let only_width = PersonData { width: self.data.width, ..data.clone() } == self.data;
            self.data = data;
            self.nickname.follow(self.data.server, self.data.uid, cx);
            if !only_width {
                crate::trace("ParticipantTile::set notify");
                cx.notify();
            }
        }
    }
}

impl Render for ParticipantTile {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("ParticipantTile");
        let d = self.data.clone();
        let model = Model::global(cx).clone();
        let speaking_store = model.live.voice.speaking.read(cx);
        let speaking = speaking_store.is_speaking(d.uid);
        let soundboard = speaking_store.is_soundboard(d.uid);
        let whispering = speaking_store.is_whispering(d.uid);
        let me = model.auth.read(cx).uid;
        let (in_voice_channel, in_community_voice) = {
            let sess = model.live.voice.session.read(cx);
            (sess.channel.is_some(), sess.connected().is_some() && sess.call_peer.is_none())
        };
        let is_whisper_target = in_voice_channel && d.uid != me && model.live.voice.whisper_list.read(cx).contains(d.uid);
        let username = user_name(d.uid, &d.name, cx);
        let shown = display_name(d.server, d.uid, &username, cx);
        if decibell_shell::probes::enabled() {
            // The name as drawn (the people self-tests: a nickname reaching a tile on screen).
            decibell_shell::probes::text(format!("voice-tile-name:{}", d.uid), &shown);
        }
        let theme = cx.theme();
        let height = crate::layout::tile_height(d.width);
        let icon = 14.;
        let radius = theme.radius_lg;
        // `color-mix(in srgb, <avatar colour> var(--tile-tint), var(--color-bg-light))`.
        let tint = mix(theme.color_bg_light, avatar_color(theme, person_slot(d.uid, &username)), theme.palette.tile_tint);
        let avatar = avatar_for(height);
        let lift = if height < 140. { 20. } else { 0. };
        let (success, sb_blue, whisper_purple, error, accent, on_error) = (
            theme.color_success,
            theme.color_soundboard,
            theme.color_whisper,
            theme.color_error,
            theme.color_accent,
            theme.color_on_error,
        );
        let active_ring = if whispering {
            Some(whisper_purple)
        } else if soundboard {
            Some(sb_blue)
        } else if speaking {
            Some(success)
        } else {
            None
        };
        let meta = theme.scaled.text_meta;
        let avatar_radius = theme.avatar_radius(px(avatar));

        let badge = (d.server_muted || d.server_deafened || d.suppressed).then(|| {
            let title = if d.server_deafened {
                "Server deafened by a moderator"
            } else if d.server_muted {
                "Server muted by a moderator"
            } else {
                "Can't speak in this channel"
            };
            div()
                .id("server-mod")
                .flex()
                .flex_none()
                .size_4()
                .items_center()
                .justify_center()
                .rounded(theme.radius_sm)
                .bg(error)
                .tooltip(title_tooltip(title))
                .child(
                    Icon::new(if d.server_deafened { IconName::StageHeadphonesOff } else { IconName::StageMicOff })
                        .size(px(10.))
                        .stroke_width(2.5)
                        .color(on_error),
                )
        });
        let chip = div()
            .absolute()
            .bottom_2()
            .left_2()
            .flex()
            .h(px(26.))
            .max_w(px(d.width - 16.))
            .items_center()
            .gap_1p5()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_dark.opacity(0.86))
            .px_2()
            .child(
                div().min_w_0().child(
                    Label::new(shown.clone())
                        .font(FontRole::Channel)
                        .size(meta)
                        .weight(500.)
                        .color(theme.color_text_primary)
                        .truncate(),
                ),
            )
            .when(d.local, |this| {
                this.child(
                    Label::new("you").font(FontRole::Channel).size(meta).color(theme.color_text_muted).nowrap(),
                )
            })
            .children(badge)
            .when(d.muted || d.deafened, |this| {
                this.child(
                    div().id("Muted").tooltip(title_tooltip("Muted")).child(Icon::new(IconName::StageMicOff).size(px(icon)).stroke_width(2.5).color(error)),
                )
            })
            .when(d.deafened, |this| {
                this.child(
                    div().id("Deafened").tooltip(title_tooltip("Deafened")).child(Icon::new(IconName::StageHeadphonesOff).size(px(icon)).stroke_width(2.5).color(error)),
                )
            })
            .when(d.locally_muted, |this| {
                this.child(
                    div()
                        .id("muted-by-you")
                        .tooltip(title_tooltip("Muted by you"))
                        .child(Icon::new(IconName::StageSpeakerMuted).size(px(icon)).stroke_width(2.5).color(accent)),
                )
            });

        let uid = d.uid;
        let server = d.server;
        let bounds = self.bounds.clone();
        let tile = div()
            .id(("participant-tile", uid as u64))
            .group("participant-tile")
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .w(px(d.width))
            .h(px(height))
            .pb(px(lift))
            .rounded(radius)
            .border_1()
            .border_color(theme.color_border)
            .bg(tint)
            .shadow(theme.shadow_raised.clone())
            .map(|this| tab_stop(this, &theme.shadow_raised, cx))
            .cursor_pointer()
            .on_click(move |_: &ClickEvent, _, cx| {
                if in_community_voice {
                    crate::state::focus_person_tile(uid, cx);
                } else {
                    open_profile_beside(uid, bounds.get(), server, cx);
                }
            })
            .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| open_user_menu(uid, e.position, server, cx))
            .when(in_voice_channel && uid != me, |this| {
                this.on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                    cx.stop_propagation();
                    actions::voice::toggle_whisper_target(uid, cx);
                })
            })
            .child(self.bounds.probe())
            .children(decibell_shell::probes::probe(format!("participant-tile:{uid}")))
            // The hover wash (`group-hover:bg-surface-hover` on an inset layer).
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(radius)
                    .group_hover("participant-tile", |s| s.bg(theme.color_surface_hover)),
            )
            .child(
                div()
                    .relative()
                    .rounded(avatar_radius)
                    // `ring-4 ring-success/25` while speaking, blue while playing a soundboard.
                    .when_some(active_ring, |this, ring_col| this.shadow(ring(ring_col.opacity(0.25), 4.)))
                    .child(UserAvatar::new(uid, username, avatar)),
            )
            .when(d.streaming, |this| this.child(div().absolute().left_2().top_2().child(scrim::live_pill(LiveSize::Md, cx))))
            .when(is_whisper_target, |this| {
                this.child(
                    div()
                        .id(("tile-whisper-marker", uid as u64))
                        .absolute()
                        .right_2()
                        .top_2()
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded_full()
                        .bg(whisper_purple.opacity(0.20))
                        .border_1()
                        .border_color(whisper_purple.opacity(0.65))
                        .px(px(6.))
                        .py(px(2.))
                        .tooltip(title_tooltip("In whisper list (middle-click to remove)"))
                        .child(div().size(px(6.)).rounded_full().bg(whisper_purple)),
                )
            })
            .child(chip)
            .when_some(active_ring, |this, ring_col| this.child(inset_outline(ring_col, radius)));

        if cx.reduce_motion() {
            tile.into_any_element()
        } else {
            const TILE_EASE: decibell_ui::motion::CubicBezier =
                decibell_ui::motion::CubicBezier::new(0.16, 1.0, 0.3, 1.0);
            div()
                .relative()
                .rounded(radius)
                .child(tile)
                .with_animation(
                    ("participant-tile-in", self.entered),
                    Animation::new(Duration::from_millis(260)).with_easing(TILE_EASE.easing()),
                    move |el, progress| {
                        let inv = 1. - progress;
                        let el = el.opacity(progress).top(px(10. * inv));
                        if progress < 0.99 {
                            el.shadow(vec![gpui::BoxShadow {
                                color: accent.opacity(0.45 * inv * inv),
                                offset: point(px(0.), px(0.)),
                                blur_radius: px(8. * inv),
                                spread_radius: px(1.5 * inv),
                                inset: false,
                            }])
                        } else {
                            el
                        }
                    },
                )
                .into_any_element()
        }
    }
}

// ── leaving participant tile ─────────────────────────────────────────────────────────────

/// Paints a child scaled around its centre on the GPU so exiting tiles shrink smoothly without
/// reflowing text or avatars.
struct ScaledTile {
    scale: f32,
    child: AnyElement,
}

impl Element for ScaledTile {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_scene_scale(bounds.center(), self.scale, |window| {
            self.child.paint(window, cx);
        });
    }
}

/// Non-interactive exit ghost for a participant who just left the voice stage: drifts slightly
/// down, scales down smoothly, and fades out at their last screen bounds.
pub fn render_leaving_tile(
    d: &PersonData,
    bounds: Bounds<Pixels>,
    pane_origin: Point<Pixels>,
    progress: f32,
    cx: &App,
) -> AnyElement {
    let username = user_name(d.uid, &d.name, cx);
    let shown = display_name(d.server, d.uid, &username, cx);
    let theme = cx.theme();
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    let radius = theme.radius_lg;
    let tint = mix(theme.color_bg_light, avatar_color(theme, person_slot(d.uid, &username)), theme.palette.tile_tint);
    let avatar = avatar_for(height);
    let lift = if height < 140. { 20. } else { 0. };
    let meta = theme.scaled.text_meta;
    let avatar_radius = theme.avatar_radius(px(avatar));
    let inv = (1. - progress).max(0.);
    let scale = 1. - 0.08 * progress;

    let chip = div()
        .absolute()
        .bottom_2()
        .left_2()
        .flex()
        .h(px(26.))
        .max_w(px((width - 16.).max(0.)))
        .items_center()
        .gap_1p5()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(theme.color_border)
        .bg(theme.color_bg_dark.opacity(0.86))
        .px_2()
        .child(
            div().min_w_0().child(
                Label::new(shown)
                    .font(FontRole::Channel)
                    .size(meta)
                    .weight(500.)
                    .color(theme.color_text_primary)
                    .truncate(),
            ),
        );

    let card = div()
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .w(bounds.size.width)
        .h(bounds.size.height)
        .pb(px(lift))
        .rounded(radius)
        .border_1()
        .border_color(theme.color_border)
        .bg(tint)
        .shadow(theme.shadow_raised.clone())
        .opacity(inv)
        .child(div().relative().rounded(avatar_radius).child(UserAvatar::new(d.uid, username, avatar)))
        .child(chip)
        .into_any_element();

    div()
        .absolute()
        .left(bounds.left() - pane_origin.x)
        .top(bounds.top() - pane_origin.y + px(10. * progress))
        .w(bounds.size.width)
        .h(bounds.size.height)
        .child(ScaledTile { scale, child: card })
        .into_any_element()
}

// ── focused participant tile & strip toggle ──────────────────────────────────────────────

/// Compact toggle button sitting directly to the right of the username pill at the bottom-left
/// of a focused voice tile (stream or participant), hiding/showing the bottom strip of smaller
/// tiles. The choice is persisted in `Model::layout` (`ui.json`).
pub(crate) fn focus_strip_toggle_button(showing: bool, over_video: bool, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let (bg, bg_hover, border) = if over_video {
        (scrim::hud_bg(), gpui::hsla(225. / 360., 0.24, 0.14, 0.92), scrim::hud_border())
    } else {
        (theme.color_bg_dark.opacity(0.86), theme.color_surface_hover, theme.color_border)
    };
    let chevron = if showing { IconName::SelectChevron } else { IconName::VoiceChevronUp };
    let tip = if showing { "Hide other tiles" } else { "Show other tiles" };
    div()
        .id("voice-focus-strip-toggle")
        .flex()
        .flex_none()
        .h(px(28.))
        .items_center()
        .gap_1()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(border)
        .bg(bg)
        .px_2()
        .hover(move |s| s.bg(bg_hover))
        .cursor_pointer()
        .tooltip(title_tooltip(tip))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_: &ClickEvent, _, cx| {
            cx.stop_propagation();
            let layout = Model::global(cx).layout.clone();
            layout.update(cx, |l, cx| l.toggle_voice_focus_tiles(cx));
        })
        .child(Icon::new(chevron).size(px(12.)).color(theme.color_text_secondary))
        .child(Icon::new(IconName::StageUsers).size(px(13.)).color(theme.color_text_primary))
}

/// Large focused view for a normal (non-stream) participant tile, sized to a centered 16:9 card
/// with their avatar, speaking ring, bottom-left username badge, and bottom-strip toggle button.
pub struct FocusedPersonView {
    data: PersonData,
    has_other_tiles: bool,
    stage_size: (f32, f32),
    measured: Rc<Cell<(f32, f32)>>,
    synced_stage_size: Option<Rc<Cell<Option<(f32, f32)>>>>,
    nickname: NicknameWatch,
    _layout_sub: Subscription,
    _watch: Watch,
}

impl FocusedPersonView {
    pub fn new(data: PersonData, has_other_tiles: bool, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch
            .event(&model.live.voice.speaking, cx, |this: &mut Self, e: &SpeakingChanged| e.uid == this.data.uid)
            .event(&model.live.voice.speaking, cx, |this: &mut Self, e: &SoundboardPlayingChanged| e.uid == this.data.uid)
            .event(&model.live.voice.speaking, cx, |this: &mut Self, e: &WhisperingChanged| e.uid == this.data.uid)
            .event(&model.live.voice.whisper_list, cx, |this: &mut Self, e: &WhisperTargetChanged| e.uid == this.data.uid)
            .people(cx, |this: &Self, uid| uid == this.data.uid);
        let layout_sub = cx.subscribe(&model.layout, |_, _, e: &LayoutEvent, cx| {
            if *e == LayoutEvent::Panels {
                cx.notify();
            }
        });
        let mut nickname = NicknameWatch::default();
        nickname.follow(data.server, data.uid, cx);
        Self {
            data,
            has_other_tiles,
            stage_size: (0., 0.),
            measured: Rc::new(Cell::new((0., 0.))),
            synced_stage_size: None,
            nickname,
            _layout_sub: layout_sub,
            _watch: watch,
        }
    }

    pub fn with_synced_stage_size(mut self, cell: Rc<Cell<Option<(f32, f32)>>>) -> Self {
        self.synced_stage_size = Some(cell);
        self
    }

    pub fn set(&mut self, data: PersonData, has_other_tiles: bool, cx: &mut Context<Self>) {
        if data != self.data || has_other_tiles != self.has_other_tiles {
            self.data = data;
            self.has_other_tiles = has_other_tiles;
            self.nickname.follow(self.data.server, self.data.uid, cx);
            cx.notify();
        }
    }

    fn set_stage_size(&mut self, size: (f32, f32), cx: &mut Context<Self>) {
        if self.stage_size != size {
            self.stage_size = size;
            cx.notify();
        }
    }
}

impl Render for FocusedPersonView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let d = self.data.clone();
        let model = Model::global(cx).clone();
        let speaking_store = model.live.voice.speaking.read(cx);
        let speaking = speaking_store.is_speaking(d.uid);
        let soundboard = speaking_store.is_soundboard(d.uid);
        let whispering = speaking_store.is_whispering(d.uid);
        let me = model.auth.read(cx).uid;
        let in_voice_channel = model.live.voice.session.read(cx).channel.is_some();
        let is_whisper_target = in_voice_channel && d.uid != me && model.live.voice.whisper_list.read(cx).contains(d.uid);
        let showing_tiles = model.layout.read(cx).prefs().voice_focus_tiles;
        let username = user_name(d.uid, &d.name, cx);
        let shown = display_name(d.server, d.uid, &username, cx);
        let theme = cx.theme();
        let radius = theme.radius_lg;
        let tint = mix(theme.color_bg_light, avatar_color(theme, person_slot(d.uid, &username)), theme.palette.tile_tint);
        let (success, sb_blue, whisper_purple, error, accent, on_error) = (
            theme.color_success,
            theme.color_soundboard,
            theme.color_whisper,
            theme.color_error,
            theme.color_accent,
            theme.color_on_error,
        );
        let active_ring = if whispering {
            Some(whisper_purple)
        } else if soundboard {
            Some(sb_blue)
        } else if speaking {
            Some(success)
        } else {
            None
        };
        let effective_stage_size = self
            .synced_stage_size
            .as_ref()
            .and_then(|c| c.get())
            .map(|(w, h)| ((w - 32.).floor().max(0.), (h - 16.).floor().max(0.)))
            .filter(|&(w, h)| w > 0. && h > 0.)
            .unwrap_or(self.stage_size);
        let fitted = crate::focus::fit_card(effective_stage_size, (16, 9), 1.);
        let card_h = fitted.map(|(_, h)| h).unwrap_or(effective_stage_size.1.max(240.));
        let avatar = (card_h * 0.24).clamp(48., 112.).round();
        let avatar_radius = theme.avatar_radius(px(avatar));
        let meta = theme.scaled.text_meta;

        let mod_badge = (d.server_muted || d.server_deafened || d.suppressed).then(|| {
            let title = if d.server_deafened {
                "Server deafened by a moderator"
            } else if d.server_muted {
                "Server muted by a moderator"
            } else {
                "Can't speak in this channel"
            };
            div()
                .id("focused-server-mod")
                .flex()
                .flex_none()
                .size_4()
                .items_center()
                .justify_center()
                .rounded(theme.radius_sm)
                .bg(error)
                .tooltip(title_tooltip(title))
                .child(
                    Icon::new(if d.server_deafened { IconName::StageHeadphonesOff } else { IconName::StageMicOff })
                        .size(px(10.))
                        .stroke_width(2.5)
                        .color(on_error),
                )
        });

        let name_chip = div()
            .flex()
            .h(px(28.))
            .max_w(px(320.))
            .items_center()
            .gap_1p5()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_dark.opacity(0.86))
            .px_2p5()
            .child(
                div().min_w_0().child(
                    Label::new(shown)
                        .font(FontRole::Channel)
                        .size(meta)
                        .weight(600.)
                        .color(theme.color_text_bright)
                        .truncate(),
                ),
            )
            .when(d.local, |this| {
                this.child(
                    Label::new("you").font(FontRole::Channel).size(meta).color(theme.color_text_muted).nowrap(),
                )
            })
            .children(mod_badge)
            .when(d.muted || d.deafened, |this| {
                this.child(
                    div()
                        .id("focused-muted")
                        .tooltip(title_tooltip("Muted"))
                        .child(Icon::new(IconName::StageMicOff).size(px(14.)).stroke_width(2.5).color(error)),
                )
            })
            .when(d.deafened, |this| {
                this.child(
                    div()
                        .id("focused-deafened")
                        .tooltip(title_tooltip("Deafened"))
                        .child(Icon::new(IconName::StageHeadphonesOff).size(px(14.)).stroke_width(2.5).color(error)),
                )
            })
            .when(d.locally_muted, |this| {
                this.child(
                    div()
                        .id("focused-muted-by-you")
                        .tooltip(title_tooltip("Muted by you"))
                        .child(Icon::new(IconName::StageSpeakerMuted).size(px(14.)).stroke_width(2.5).color(accent)),
                )
            });

        let uid = d.uid;
        let server = d.server;
        let mut card = div()
            .id(("focused-person-tile", uid as u64))
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(radius)
            .border_1()
            .border_color(theme.color_border)
            .bg(tint)
            .shadow(theme.shadow_raised.clone())
            .cursor_pointer()
            .on_click(|_: &ClickEvent, _, cx| {
                cx.stop_propagation();
                crate::focus::unfocus_to_grid(cx);
            })
            .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                open_user_menu(uid, e.position, server, cx);
            })
            .when(in_voice_channel && uid != me, |this| {
                this.on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                    cx.stop_propagation();
                    actions::voice::toggle_whisper_target(uid, cx);
                })
            })
            .child(
                div()
                    .relative()
                    .rounded(avatar_radius)
                    .when_some(active_ring, |this, ring_col| this.shadow(ring(ring_col.opacity(0.25), 5.)))
                    .child(UserAvatar::new(uid, username, avatar)),
            )
            .when(d.streaming, |this| this.child(div().absolute().left_3().top_3().child(scrim::live_pill(LiveSize::Md, cx))))
            .when(is_whisper_target, |this| {
                this.child(
                    div()
                        .id(("focused-whisper-marker", uid as u64))
                        .absolute()
                        .right_3()
                        .top_3()
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded_full()
                        .bg(whisper_purple.opacity(0.20))
                        .border_1()
                        .border_color(whisper_purple.opacity(0.65))
                        .px(px(6.))
                        .py(px(2.))
                        .tooltip(title_tooltip("In whisper list (middle-click to remove)"))
                        .child(div().size(px(6.)).rounded_full().bg(whisper_purple)),
                )
            })
            .child(
                div()
                    .absolute()
                    .bottom_3()
                    .left_3()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(name_chip)
                    .when(self.has_other_tiles, |this| {
                        this.child(focus_strip_toggle_button(showing_tiles, false, cx))
                    }),
            )
            .when_some(active_ring, |this, ring_col| this.child(inset_outline(ring_col, radius)));

        card = match fitted {
            Some((w, h)) => card.w(px(w)).h(px(h)),
            None => card.size_full(),
        };

        let measured = self.measured.clone();
        let this = cx.entity().downgrade();
        let probe = canvas(
            move |bounds, window, cx| {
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
            .id("focused-person-backdrop")
            .size_full()
            .px_4()
            .py_2()
            .on_click(|_: &ClickEvent, _, cx| crate::focus::unfocus_to_grid(cx))
            .child(
                div()
                    .relative()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(probe)
                    .child(card),
            )
    }
}

// ── stream tile ──────────────────────────────────────────────────────────────────────────

/// What the stage knows about one stream tile.
#[derive(Clone, PartialEq)]
pub struct StreamData {
    pub info: StreamInfo,
    pub server: Option<ServerId>,
    pub watching: bool,
    pub own: bool,
    /// Another stream is watched: the hover offers Switch / Watch too.
    pub watching_others: bool,
    /// Why it can't be played here (codec), if it can't.
    pub blocked: Option<SharedString>,
    pub width: f32,
    /// A DM call's stream tile (`CallStreamTile`): no thumbnails, call watch actions.
    pub call: bool,
}

pub struct StreamTile {
    data: StreamData,
    /// Held while watched: the hub decodes the stream while any viewer of it exists.
    viewer: Option<Viewer>,
    /// The owner's nickname in the voice session's community (looked up, followed).
    nickname: NicknameWatch,
    /// The tile's tab stop (a handle of its own so the self-tests can tell where the keyboard
    /// focus is: [`focused_stream_tile`]).
    focus: gpui::FocusHandle,
    /// Where the tile was laid out: a stream menu opened from the keyboard sits at its middle.
    bounds: BoundsCell,
    _watch: Watch,
}

thread_local! {
    /// With test probes on: each stream tile's focus handle, by owner.
    static TILE_FOCUS: std::cell::RefCell<HashMap<Uid, gpui::FocusHandle>> = std::cell::RefCell::new(HashMap::new());
}

/// The stream tile holding the keyboard focus (with test probes on; none otherwise).
pub fn focused_stream_tile(window: &Window) -> Option<Uid> {
    TILE_FOCUS.with(|t| t.borrow().iter().find(|(_, handle)| handle.is_focused(window)).map(|(uid, _)| *uid))
}

impl StreamTile {
    pub fn new(data: StreamData, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let states = StreamStates::global(cx);
        let mut watch = Watch::new();
        watch
            .event(&model.live.voice.thumbnails, cx, |this: &mut Self, e: &ThumbnailChanged| e.0 == this.data.info.owner_uid)
            .event(&states, cx, |this: &mut Self, e: &StreamStateChanged| e.0 == this.data.info.owner_uid)
            .people(cx, |this: &Self, uid| uid == this.data.info.owner_uid);
        let viewer = data.watching.then(|| crate::players::viewer(data.info.owner_uid, cx));
        let mut nickname = NicknameWatch::default();
        nickname.follow(data.server, data.info.owner_uid, cx);
        let focus = cx.focus_handle().tab_index(0).tab_stop(true);
        if decibell_shell::probes::enabled() {
            TILE_FOCUS.with(|t| t.borrow_mut().insert(data.info.owner_uid, focus.clone()));
        }
        Self { data, viewer, nickname, focus, bounds: BoundsCell::new(), _watch: watch }
    }

    pub fn set(&mut self, data: StreamData, cx: &mut Context<Self>) {
        if data == self.data {
            return;
        }
        if data.watching != self.viewer.is_some() {
            self.viewer = data.watching.then(|| crate::players::viewer(data.info.owner_uid, cx));
        }
        let only_width = StreamData { width: self.data.width, ..data.clone() } == self.data;
        self.data = data;
        self.nickname.follow(self.data.server, self.data.info.owner_uid, cx);
        if !only_width {
            cx.notify();
        }
    }

    /// Last measured screen bounds of this stream tile (used by focus/unfocus zoom animations).
    pub fn last_bounds(&self) -> gpui::Bounds<gpui::Pixels> {
        self.bounds.get()
    }
}

/// `ACTION_PRIMARY`: solid white over video. `ACTION_SECONDARY`: outlined white.
/// `owner` names its test probe (`stream-<id>:<owner>`).
#[allow(clippy::too_many_arguments)]
pub fn action_button(
    owner: Uid,
    id: &'static str,
    primary: bool,
    icon: Option<(IconName, f32, bool)>,
    label: &'static str,
    title: Option<&'static str>,
    cx: &App,
    on_click: impl Fn(&mut App) + 'static,
) -> impl IntoElement {
    let theme = cx.theme();
    let (bg, hover, fg) = if primary { (white(1.), white(0.9), black(1.)) } else { (white(0.15), white(0.25), white(1.)) };
    div()
        .id(id)
        .flex()
        .flex_none()
        .h_9()
        .items_center()
        .gap_2()
        .rounded(theme.radius_md)
        .px_3p5()
        .bg(bg)
        .hover(move |s| s.bg(hover))
        .when(!primary, |this| this.border_1().border_color(white(0.3)))
        .cursor_pointer()
        .when_some(title, |this, title| this.tooltip(title_tooltip(title)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_: &ClickEvent, _, cx| {
            cx.stop_propagation();
            on_click(cx);
        })
        .relative()
        .children(decibell_shell::probes::probe(format!("stream-{id}:{owner}")))
        .when_some(icon, |this, (name, size, bold)| {
            this.child(Icon::new(name).size(px(size)).stroke_width(if bold { 2.5 } else { 2. }).color(fg))
        })
        .child(Label::new(label).size(13.).weight(600.).color(fg).nowrap())
}

impl Render for StreamTile {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("StreamTile");
        let d = self.data.clone();
        let owner = d.info.owner_uid;
        let model = Model::global(cx).clone();
        let owner_name = user_name(owner, &d.info.owner_name, cx);
        let shown = display_name(d.server, owner, &owner_name, cx);
        let label: SharedString = if d.own { "Your screen".into() } else { format!("{shown}'s screen").into() };
        if decibell_shell::probes::enabled() {
            decibell_shell::probes::text(format!("stream-tile-label:{owner}"), &label);
        }
        let thumbnail = (!d.call).then(|| model.live.voice.thumbnails.read(cx).get(owner).map(|t| t.image.clone())).flatten();
        let poster_shown = self.viewer.is_none() && thumbnail.is_some();
        let image_cache = poster_shown.then(|| decibell_common::shared_image_cache(cx));
        let state = StreamStates::global(cx).read(cx).get(owner);
        let preview_paused = d.own && (state.paused || !decibell_harness::focus::window_focused(window, cx));
        let (has_picture, stalled) = (
            state.picture.is_some(),
            state.stalled && self.viewer.as_ref().is_some_and(|v| v.stream().is_stalled()),
        );
        let theme = cx.theme();
        let height = crate::layout::tile_height(d.width);
        let radius = theme.radius_lg;
        let inner = (radius - px(1.)).max(px(0.));
        let can_watch = d.blocked.is_none();

        let content: AnyElement = match &self.viewer {
            Some(viewer) => div()
                .size_full()
                .relative()
                .child(VideoView::new(viewer).fit(Fit::Cover).rounded(inner))
                .when(preview_paused, |this| {
                    this.child(crate::scrim::preview_paused(height < 160., cx).rounded(inner))
                })
                .when(!preview_paused && !has_picture, |this| {
                    this.child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Spinner::new().size(px(32.)).color(theme.color_accent)),
                    )
                })
                .when(!preview_paused && has_picture && stalled, |this| {
                    this.child(crate::scrim::reconnecting(cx).rounded(inner))
                })
                .into_any_element(),
            None => match thumbnail.zip(image_cache) {
                Some((image, cache)) => img(ImageSource::Image(image))
                    .image_cache(&cache)
                    .size_full()
                    .object_fit(ObjectFit::Cover)
                    .rounded(inner)
                    .into_any_element(),
                None => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(UserAvatar::new(owner, owner_name.clone(), 56.))
                    .into_any_element(),
            },
        };

        let compact = d.width < 190.;
        let actions: Option<AnyElement> = if !can_watch {
            let codec = scrim::short_codec(if d.info.enforced_codec != decibell_model::live::voice::VideoCodec::Unknown {
                d.info.enforced_codec
            } else {
                d.info.current_codec
            });
            let text: SharedString = format!("Can't play {}", codec.unwrap_or("this codec")).into();
            Some(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(inner)
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(black(0.55))
                    .child(
                        scrim::scrim(cx)
                            .child(Icon::new(IconName::StageLock).size(px(12.)).stroke_width(2.5).color(white(1.)))
                            .child(scrim::scrim_text(text, white(1.), cx)),
                    )
                    .into_any_element(),
            )
        } else if d.watching {
            // Watched tiles have no hover darkening or Focus/Stop buttons: clicking the tile
            // directly focuses the stream.
            None
        } else {
            let record_bounds = self.bounds.clone();
            let buttons: Vec<AnyElement> = if d.call {
                vec![
                    action_button(
                        owner,
                        "watch",
                        true,
                        Some((IconName::StagePlay, 12., false)),
                        if d.own { "Preview" } else { "Watch stream" },
                        None,
                        cx,
                        move |cx| actions::calls::watch_call_stream(owner, cx),
                    )
                    .into_any_element(),
                ]
            } else if d.own {
                let bounds_preview = record_bounds.clone();
                vec![
                    action_button(owner, "preview", true, Some((IconName::StagePlay, 12., false)), "Preview", None, cx, move |cx| {
                        crate::state::VoiceUi::global(cx).update(cx, |u, _| u.record_tile_focus_rect(owner, bounds_preview.get()));
                        actions::voice::focus_stream(owner, cx)
                    })
                    .into_any_element(),
                ]
            } else if d.watching_others {
                let bounds_switch = record_bounds.clone();
                if compact {
                    vec![
                        action_button(
                            owner,
                            "switch",
                            true,
                            Some((IconName::StagePlay, 11., false)),
                            "Switch",
                            Some("Stop the streams you're watching and watch this one"),
                            cx,
                            move |cx| {
                                crate::state::VoiceUi::global(cx).update(cx, |u, _| u.record_tile_focus_rect(owner, bounds_switch.get()));
                                actions::voice::switch_to_stream(owner, cx)
                            },
                        )
                        .into_any_element(),
                    ]
                } else {
                    vec![
                        action_button(
                            owner,
                            "switch",
                            true,
                            Some((IconName::StagePlay, 12., false)),
                            "Switch",
                            Some("Stop the streams you're watching and watch this one"),
                            cx,
                            move |cx| {
                                crate::state::VoiceUi::global(cx).update(cx, |u, _| u.record_tile_focus_rect(owner, bounds_switch.get()));
                                actions::voice::switch_to_stream(owner, cx)
                            },
                        )
                        .into_any_element(),
                        action_button(
                            owner,
                            "watch-too",
                            false,
                            Some((IconName::StagePlus, 14., true)),
                            "Watch too",
                            Some("Keep what you're watching and add this stream"),
                            cx,
                            move |cx| actions::voice::watch_stream_too(owner, cx),
                        )
                        .into_any_element(),
                    ]
                }
            } else {
                let bounds_watch = record_bounds.clone();
                vec![
                    action_button(
                        owner,
                        "watch",
                        true,
                        Some((IconName::StagePlay, 12., false)),
                        if compact { "Watch" } else { "Watch stream" },
                        None,
                        cx,
                        move |cx| {
                            crate::state::VoiceUi::global(cx).update(cx, |u, _| u.record_tile_focus_rect(owner, bounds_watch.get()));
                            actions::voice::focus_stream(owner, cx)
                        },
                    )
                    .into_any_element(),
                ]
            };
            Some(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(inner)
                    .flex()
                    .flex_wrap()
                    .content_center()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .px_2()
                    .bg(black(0.45))
                    .opacity(0.)
                    .group_hover("stream-tile", |s| s.opacity(1.))
                    .children(buttons)
                    .into_any_element(),
            )
        };

        let pills = (!d.watching).then(|| {
            div()
                .absolute()
                .left_2()
                .top_2()
                .flex()
                .gap_1p5()
                .child(scrim::live_pill(if compact { LiveSize::Sm } else { LiveSize::Md }, cx))
        });

        let footer = div()
            .absolute()
            .inset_0()
            .child(
                div().absolute().bottom_2().left_2().flex().max_w(px(d.width - if d.call || compact { 16. } else { 72. })).child(
                    scrim::scrim(cx)
                        .min_w_0()
                        .pl(px(5.))
                        .child(UserAvatar::new(owner, owner_name.clone(), 16.))
                        .child(div().min_w_0().child(scrim::scrim_text(label.clone(), theme.color_text_bright, cx).truncate()))
                        .when(d.info.has_audio && !d.call && !compact, |this| {
                            this.child(scrim::hud_tile_divider()).child(
                                div()
                                    .id("has-audio")
                                    .tooltip(title_tooltip("Has audio"))
                                    .child(Icon::new(IconName::StageSpeaker).size(px(12.5)).color(theme.color_text_secondary)),
                            )
                        }),
                ),
            )
            .when(d.info.watcher_count > 0 && !d.call && !compact, |this| {
                let count = decibell_model::regional::Regional::get().group(d.info.watcher_count as u64);
                this.child(
                    div().absolute().bottom_2().right_2().child(
                        scrim::scrim(cx)
                            .id("watching")
                            .tooltip(title_tooltip(SharedString::from(format!("{count} watching"))))
                            .child(Icon::new(IconName::StageEye).size(px(12.5)).color(theme.color_text_secondary))
                            .child(scrim::scrim_text(count, theme.color_text_primary, cx)),
                    ),
                )
            });

        let call = d.call;
        let (watching, own, watching_others) = (d.watching, d.own, d.watching_others);
        let click_bounds = self.bounds.clone();
        div()
            .id(("stream-tile", owner as u64))
            .group("stream-tile")
            .relative()
            .flex_none()
            .w(px(d.width))
            .h(px(height))
            .rounded(radius)
            .border_1()
            .border_color(theme.color_border)
            .bg(black(1.))
            .shadow(theme.shadow_raised.clone())
            .child(self.bounds.probe())
            // `tabIndex={canWatch ? 0 : -1}`: Enter / Space run the click's action.
            .when(can_watch, |this| tab_stop(this.track_focus(&self.focus), &theme.shadow_raised, cx))
            .when(can_watch, |this| this.cursor_pointer())
            .when(!can_watch, |this| this.cursor_not_allowed())
            .when(watching, |this| {
                let bounds = self.bounds.clone();
                this.on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    crate::state::open_stream_menu(owner, e.position, cx);
                })
                // The keyboard's way to the same menu (audit 2, D-7).
                .on_key_down(move |e: &gpui::KeyDownEvent, _, cx| {
                    if decibell_ui::opens_context_menu(&e.keystroke) {
                        cx.stop_propagation();
                        crate::state::open_stream_menu(owner, bounds.get().center(), cx);
                    }
                })
            })
            .on_click(move |_: &ClickEvent, _, cx| {
                if !can_watch {
                    return;
                }
                // A click on the tile runs its first hover action.
                if call {
                    if watching { focus_call_stream(owner, cx) } else { actions::calls::watch_call_stream(owner, cx) }
                } else if watching || own || !watching_others {
                    crate::state::VoiceUi::global(cx).update(cx, |u, _| u.record_tile_focus_rect(owner, click_bounds.get()));
                    actions::voice::focus_stream(owner, cx)
                } else {
                    crate::state::VoiceUi::global(cx).update(cx, |u, _| u.record_tile_focus_rect(owner, click_bounds.get()));
                    actions::voice::switch_to_stream(owner, cx)
                }
            })
            .children(decibell_shell::probes::probe(format!("stream-tile:{owner}")))
            .when(poster_shown, |this| this.children(decibell_shell::probes::probe(format!("stream-poster:{owner}"))))
            .child(div().absolute().inset_0().flex().items_center().justify_center().child(content))
            .children(actions)
            .children(pills)
            .child(footer)
    }
}

/// `CallStage`'s focus: the stream takes the stage (it is already watched).
pub fn focus_call_stream(owner: Uid, cx: &mut App) {
    if let Some(model) = cx.try_global::<Model>().cloned() {
        model.live.voice.watching.update(cx, |w, cx| w.set_focused(Some(owner), cx));
    }
}

// ── "+N more" ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct OtherFreqPeer {
    pub uid: Uid,
    pub name: SharedString,
    pub frequency: u8,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OtherFreqData {
    pub peers: Vec<OtherFreqPeer>,
    pub width: f32,
    pub server: Option<ServerId>,
    pub channel_name: SharedString,
}

/// Grayed-out stage tile standing in for peers currently on other frequencies of the same
/// voice channel: shows stacked profile pictures, count, and active frequencies; clicking
/// lists them so you can jump straight to any peer's frequency (or whisper/open menus).
pub struct OtherFreqTile {
    data: OtherFreqData,
    uids: HashSet<Uid>,
    open: bool,
    bounds: BoundsCell,
    roster: Option<gpui::Subscription>,
    dismissed: Option<(Point<Pixels>, std::time::Instant)>,
    press_closed: bool,
    _watch: Watch,
}

impl OtherFreqTile {
    pub fn new(data: OtherFreqData, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch
            .event(&model.live.voice.speaking, cx, |this: &mut Self, e: &WhisperingChanged| this.uids.contains(&e.uid))
            .event(&model.live.voice.whisper_list, cx, |this: &mut Self, e: &WhisperTargetChanged| this.uids.contains(&e.uid))
            .people(cx, |this: &Self, uid| this.uids.contains(&uid))
            .store_if(&model.live.voice.participants, cx, |this: &mut Self, _, _| this.open);
        let uids = data.peers.iter().map(|p| p.uid).collect();
        Self {
            data,
            uids,
            open: false,
            bounds: BoundsCell::new(),
            roster: None,
            dismissed: None,
            press_closed: false,
            _watch: watch,
        }
    }

    fn want_peers(&self, cx: &mut Context<Self>) {
        if let Some(server) = self.data.server {
            for p in &self.data.peers {
                want_member(server, p.uid, cx);
            }
        }
    }

    pub fn set(&mut self, data: OtherFreqData, cx: &mut Context<Self>) {
        if data != self.data {
            let only_width = OtherFreqData { width: self.data.width, ..data.clone() } == self.data;
            self.uids = data.peers.iter().map(|p| p.uid).collect();
            self.data = data;
            if self.open {
                self.want_peers(cx);
            }
            if !only_width {
                cx.notify();
            }
        }
    }

    fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.open != open {
            self.open = open;
            self.roster = None;
            if open {
                self.want_peers(cx);
                let community = self.data.server.and_then(|server| Model::global(cx).community(server, cx));
                self.roster = community.map(|community| cx.observe(&community.roster, |_, _, cx| cx.notify()));
            }
            cx.notify();
        }
    }
}

impl Render for OtherFreqTile {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("OtherFreqTile");
        let d = self.data.clone();
        let model = Model::global(cx).clone();
        let speaking = model.live.voice.speaking.read(cx);
        let any_whispering = d.peers.iter().any(|p| speaking.is_whispering(p.uid));
        let names: Vec<(Uid, SharedString)> = d
            .peers
            .iter()
            .take(4)
            .map(|p| (p.uid, user_name(p.uid, &p.name, cx)))
            .collect();
        let mut distinct_freqs: Vec<u8> = d.peers.iter().map(|p| p.frequency).collect();
        distinct_freqs.sort_unstable();
        distinct_freqs.dedup();
        let freq_summary = if distinct_freqs.len() == 1 {
            format!("Frequency {}", distinct_freqs[0])
        } else {
            let joined = distinct_freqs.iter().map(|f| f.to_string()).collect::<Vec<_>>().join(" · ");
            format!("Frequencies {joined}")
        };
        let count = d.peers.len();
        let label = if count == 1 {
            "1 on another frequency".to_string()
        } else {
            format!("{} on other frequencies", decibell_model::regional::Regional::get().group(count as u64))
        };
        let bounds = self.bounds.clone();
        let popover = self.open.then(|| {
            let b = self.bounds.get();
            let anchor = point(b.right(), b.top() - px(8.));
            Popover::new("other-freq-list", anchor)
                .prefer(Side::Above)
                .on_dismiss(cx.listener(|this, _: &DismissEvent, window, cx| {
                    this.dismissed = Some((window.mouse_position(), std::time::Instant::now()));
                    this.set_open(false, cx)
                }))
                .child(other_freq_list(&d, cx))
        });
        let theme = cx.theme();
        let height = crate::layout::tile_height(d.width);
        let stack = if height < 110. { 26. } else { 32. };
        let radius = theme.radius_lg;
        let outline = if self.open {
            Some(theme.color_accent)
        } else if any_whispering {
            Some(theme.color_whisper)
        } else {
            None
        };
        let avatars = names.into_iter().enumerate().map(|(i, (uid, name))| {
            div()
                .rounded(theme.avatar_radius(px(stack)))
                .shadow(ring(theme.color_bg_secondary, 2.))
                .when(i > 0, |this| this.ml(px(-9.)))
                .opacity(0.68)
                .child(UserAvatar::new(uid, name, stack))
        });
        div()
            .id("other-freq-tile")
            .group("other-freq-tile")
            .relative()
            .children(decibell_shell::probes::probe("other-freq-tile"))
            .flex()
            .flex_col()
            .flex_none()
            .items_center()
            .justify_center()
            .gap_2()
            .w(px(d.width))
            .h(px(height))
            .rounded(radius)
            .border_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_secondary.opacity(0.76))
            .opacity(if self.open { 0.96 } else { 0.72 })
            .hover(|s| s.opacity(0.95).border_color(theme.color_border))
            .map(|this| tab_stop(this, &[], cx))
            .cursor_pointer()
            .tooltip(title_tooltip(SharedString::from(format!("{label} · Click to view or switch"))))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.press_closed = this.dismissed.take().is_some_and(|(at, when)| {
                        at == event.position && when.elapsed() < std::time::Duration::from_millis(250)
                    });
                }),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                let _ = &bounds;
                if std::mem::take(&mut this.press_closed) {
                    return;
                }
                let open = !this.open;
                this.set_open(open, cx);
            }))
            .child(self.bounds.probe())
            .child(div().flex().items_center().children(avatars))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_0p5()
                    .px_3()
                    .child(
                        Label::new(SharedString::from(label))
                            .font(FontRole::Channel)
                            .size(theme.scaled.text_member)
                            .weight(500.)
                            .color(theme.color_text_secondary)
                            .truncate(),
                    )
                    .child(
                        Label::new(SharedString::from(freq_summary))
                            .font(FontRole::Meta)
                            .size(theme.scaled.text_micro)
                            .color(theme.color_text_muted)
                            .nowrap(),
                    ),
            )
            .when_some(outline, |this, color| this.child(inset_outline(color, radius)))
            .children(popover)
    }
}

fn other_freq_list(d: &OtherFreqData, cx: &mut Context<OtherFreqTile>) -> impl IntoElement + use<> {
    let model = Model::global(cx).clone();
    let theme = cx.theme();
    let heading = div().px_2().pb_1p5().pt_2().child(
        Label::new(SharedString::from(format!(
            "OTHER FREQUENCIES IN {}",
            d.channel_name.to_uppercase()
        )))
        .font(FontRole::Section)
        .size(theme.scaled.text_section)
        .weight(500.)
        .line_height(theme.scaled.text_section)
        .tracking(theme.palette.tracking_section)
        .color(theme.color_text_muted),
    );
    let speaking = model.live.voice.speaking.read(cx);
    let whisper_list = model.live.voice.whisper_list.read(cx);
    let me = model.auth.read(cx).uid;
    let in_voice_channel = model.live.voice.session.read(cx).channel.is_some();
    let rows: Vec<AnyElement> = d
        .peers
        .iter()
        .map(|peer| {
            let uid = peer.uid;
            let freq = peer.frequency;
            let username = user_name(uid, &peer.name, cx);
            let shown = display_name(d.server, uid, &username, cx);
            let whispering = speaking.is_whispering(uid);
            let is_whisper_target = in_voice_channel && uid != me && whisper_list.contains(uid);
            let server = d.server;
            let accent = theme.color_accent;
            let accent_bright = theme.color_accent_bright;
            let border = theme.color_border;
            let bg_pill = theme.color_bg_lighter;
            let whisper_col = theme.color_whisper;
            div()
                .id(("other-freq-row", uid as u64))
                .relative()
                .flex()
                .h_9()
                .items_center()
                .gap_2p5()
                .rounded(theme.radius_sm)
                .px_2()
                .hover(|s| s.bg(theme.color_surface_hover))
                .cursor_pointer()
                .tooltip(title_tooltip(SharedString::from(format!("Click to switch to frequency {freq}"))))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.set_open(false, cx);
                    actions::voice::set_voice_frequency(freq, cx);
                }))
                .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    open_user_menu(uid, e.position, server, cx);
                })
                .when(in_voice_channel && uid != me, |this| {
                    this.on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                        cx.stop_propagation();
                        actions::voice::toggle_whisper_target(uid, cx);
                    })
                })
                .when(is_whisper_target, |this| {
                    this.child(
                        div()
                            .absolute()
                            .left(px(1.))
                            .top_0()
                            .bottom_0()
                            .my_auto()
                            .w(px(3.))
                            .h(px(16.))
                            .rounded_full()
                            .bg(whisper_col),
                    )
                })
                .child(
                    div()
                        .flex_none()
                        .rounded(theme.avatar_radius(px(24.)))
                        .when(whispering, |this| this.shadow(ring(whisper_col, 2.)))
                        .child(UserAvatar::new(uid, username, 24.)),
                )
                .child(
                    div().min_w_0().flex_1().child(
                        Label::new(shown)
                            .font(FontRole::Channel)
                            .size(theme.scaled.text_member)
                            .color(theme.color_text_primary)
                            .truncate(),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .h(px(18.))
                        .min_w(px(20.))
                        .items_center()
                        .justify_center()
                        .rounded(theme.radius_sm)
                        .border_1()
                        .border_color(border)
                        .bg(bg_pill)
                        .px(px(5.))
                        .text_color(accent_bright)
                        .hover(move |s| s.bg(accent.opacity(0.20)).border_color(accent.opacity(0.55)))
                        .child(
                            Label::new(SharedString::from(format!("F{freq}")))
                                .font(FontRole::Meta)
                                .size(10.5)
                                .line_height(10.5)
                                .weight(700.)
                                .nowrap(),
                        ),
                )
                .into_any_element()
        })
        .collect();
    div()
        .w(px(268.))
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.color_border)
        .bg(theme.color_bg_secondary)
        .p_1p5()
        .shadow(theme.shadow_float.clone())
        .child(heading)
        .child(div().flex().flex_col().gap_0p5().children(rows))
}

// ── "+N more" (overflow) ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct OverflowData {
    pub hidden: Vec<Uid>,
    /// The roster's names of the first three (the stack's letters).
    pub names: Vec<SharedString>,
    pub width: f32,
    pub server: Option<ServerId>,
    pub channel_name: SharedString,
}

/// Stands in for the people who don't fit: a few stacked avatars and the count; a click lists
/// them. Lights up while someone in it talks (they swap into view a moment later).
pub struct OverflowTile {
    data: OverflowData,
    hidden: HashSet<Uid>,
    open: bool,
    bounds: BoundsCell,
    /// While the list is open: the community's roster (the rows' nicknames).
    roster: Option<gpui::Subscription>,
    /// Where and when the list was last dismissed by a press: the list's outside-press runs
    /// before the tile sees that press, and a press on the tile itself is the tile's toggle
    /// (`OverflowPopover`: "The tile toggles itself").
    dismissed: Option<(Point<Pixels>, std::time::Instant)>,
    /// The press now on the tile is the one that dismissed the list: its click doesn't reopen it.
    press_closed: bool,
    _watch: Watch,
}

impl OverflowTile {
    pub fn new(data: OverflowData, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch
            .event(&model.live.voice.speaking, cx, |this: &mut Self, e: &SpeakingChanged| this.hidden.contains(&e.uid))
            .event(&model.live.voice.speaking, cx, |this: &mut Self, e: &SoundboardPlayingChanged| this.hidden.contains(&e.uid))
            .event(&model.live.voice.speaking, cx, |this: &mut Self, e: &WhisperingChanged| this.hidden.contains(&e.uid))
            .event(&model.live.voice.whisper_list, cx, |this: &mut Self, e: &WhisperTargetChanged| this.hidden.contains(&e.uid))
            .people(cx, |this: &Self, uid| this.hidden.contains(&uid))
            // The open list shows each one's flags.
            .store_if(&model.live.voice.participants, cx, |this: &mut Self, _, _| this.open);
        let hidden = data.hidden.iter().copied().collect();
        Self { data, hidden, open: false, bounds: BoundsCell::new(), roster: None, dismissed: None, press_closed: false, _watch: watch }
    }

    /// The open list names everyone hidden (`HiddenRow`'s `useDisplayName`): look up those the
    /// roster lacks.
    fn want_hidden(&self, cx: &mut Context<Self>) {
        if let Some(server) = self.data.server {
            for uid in &self.data.hidden {
                want_member(server, *uid, cx);
            }
        }
    }

    pub fn set(&mut self, data: OverflowData, cx: &mut Context<Self>) {
        if data != self.data {
            let only_width = OverflowData { width: self.data.width, ..data.clone() } == self.data;
            self.hidden = data.hidden.iter().copied().collect();
            self.data = data;
            if self.open {
                self.want_hidden(cx);
            }
            if !only_width {
                cx.notify();
            }
        }
    }

    fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.open != open {
            self.open = open;
            self.roster = None;
            if open {
                self.want_hidden(cx);
                let community = self.data.server.and_then(|server| Model::global(cx).community(server, cx));
                self.roster = community.map(|community| cx.observe(&community.roster, |_, _, cx| cx.notify()));
            }
            cx.notify();
        }
    }
}

impl Render for OverflowTile {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("OverflowTile");
        let d = self.data.clone();
        let model = Model::global(cx).clone();
        let speaking = model.live.voice.speaking.read(cx);
        let any_whispering = d.hidden.iter().any(|u| speaking.is_whispering(*u));
        let any_soundboard = d.hidden.iter().any(|u| speaking.is_soundboard(*u));
        let any_speaking = d.hidden.iter().any(|u| speaking.is_speaking(*u));
        let names: Vec<SharedString> =
            d.hidden.iter().zip(d.names.iter()).take(3).map(|(u, name)| user_name(*u, name, cx)).collect();
        let bounds = self.bounds.clone();
        let popover = self.open.then(|| {
            let b = self.bounds.get();
            // Anchored at the tile's right edge, 8 px above it; flips to end flush with the tile
            // where the list doesn't fit to the right.
            let anchor = point(b.right(), b.top() - px(8.));
            Popover::new("overflow-list", anchor)
                .prefer(Side::Above)
                .on_dismiss(cx.listener(|this, _: &DismissEvent, window, cx| {
                    this.dismissed = Some((window.mouse_position(), std::time::Instant::now()));
                    this.set_open(false, cx)
                }))
                .child(overflow_list(&d, cx))
        });
        let theme = cx.theme();
        let height = crate::layout::tile_height(d.width);
        let stack = if height < 110. { 24. } else { 28. };
        let radius = theme.radius_lg;
        let outline = if self.open {
            Some(theme.color_accent)
        } else if any_whispering {
            Some(theme.color_whisper)
        } else if any_soundboard {
            Some(theme.color_soundboard)
        } else if any_speaking {
            Some(theme.color_success)
        } else {
            None
        };
        let count = d.hidden.len();
        let avatars = d.hidden.iter().take(3).zip(names).enumerate().map(|(i, (uid, name))| {
            div()
                .rounded(theme.avatar_radius(px(stack)))
                .shadow(ring(theme.color_bg_light, 2.))
                .when(i > 0, |this| this.ml(px(-8.)))
                .child(UserAvatar::new(*uid, name, stack))
        });
        decibell_shell::probes::flag("overflow-list", self.open);
        div()
            .id("overflow-tile")
            .group("overflow-tile")
            .relative()
            .children(decibell_shell::probes::probe("overflow-tile"))
            .flex()
            .flex_col()
            .flex_none()
            .items_center()
            .justify_center()
            .gap_2()
            .w(px(d.width))
            .h(px(height))
            .rounded(radius)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_light)
            .shadow(theme.shadow_raised.clone())
            .map(|this| tab_stop(this, &theme.shadow_raised, cx))
            .cursor_pointer()
            .tooltip(title_tooltip(SharedString::from(format!("{} more in {}", decibell_model::regional::Regional::get().group(count as u64), d.channel_name))))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    // The same press that just closed the list (its outside-press ran first).
                    this.press_closed = this.dismissed.take().is_some_and(|(at, when)| {
                        at == event.position && when.elapsed() < std::time::Duration::from_millis(250)
                    });
                }),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                let _ = &bounds;
                if std::mem::take(&mut this.press_closed) {
                    return;
                }
                let open = !this.open;
                this.set_open(open, cx);
            }))
            .child(self.bounds.probe())
            .child(div().absolute().inset_0().rounded(radius).group_hover("overflow-tile", |s| s.bg(theme.color_surface_hover)))
            .child(div().flex().children(avatars))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_1()
                    .child(
                        Label::new(SharedString::from(format!("+{}", decibell_model::regional::Regional::get().group(count as u64))))
                            .font(FontRole::Channel)
                            .size(theme.scaled.text_member)
                            .weight(theme.palette.font_weight_emphasis)
                            .color(theme.color_text_bright),
                    )
                    .child(Label::new("more").font(FontRole::Meta).size(theme.scaled.text_micro).color(theme.color_text_muted)),
            )
            .when_some(outline, |this, color| this.child(inset_outline(color, radius)))
            .children(popover)
    }
}

/// The list of hidden people (`OverflowPopover`): `w-70 p-1.5`, a section heading, one row each.
fn overflow_list(d: &OverflowData, cx: &mut Context<OverflowTile>) -> impl IntoElement + use<> {
    let model = Model::global(cx).clone();
    let theme = cx.theme();
    let heading = div().px_2().pb_1p5().pt_2().child(
        Label::new(SharedString::from(format!(
            "{} MORE IN {}",
            decibell_model::regional::Regional::get().group(d.hidden.len() as u64),
            d.channel_name.to_uppercase()
        )))
            .font(FontRole::Section)
            .size(theme.scaled.text_section)
            .weight(500.)
            .line_height(theme.scaled.text_section)
            .tracking(theme.palette.tracking_section)
            .color(theme.color_text_muted),
    );
    let participants = model.live.voice.participants.read(cx);
    let speaking = model.live.voice.speaking.read(cx);
    let whisper_list = model.live.voice.whisper_list.read(cx);
    let me = model.auth.read(cx).uid;
    let in_voice_channel = model.live.voice.session.read(cx).channel.is_some();
    let settings = model.settings.read(cx).get();
    let rows: Vec<AnyElement> = d
        .hidden
        .iter()
        .map(|uid| {
            let uid = *uid;
            let p = participants.list().iter().find(|p| p.uid == uid).cloned();
            let fallback: SharedString = p.as_ref().map(|p| p.name.clone()).unwrap_or_else(|| "Unknown user".into());
            let username = user_name(uid, &fallback, cx);
            let shown = display_name(d.server, uid, &username, cx);
            let whispering = speaking.is_whispering(uid);
            let sb_playing = speaking.is_soundboard(uid);
            let talking = speaking.is_speaking(uid);
            let is_whisper_target = in_voice_channel && uid != me && whisper_list.contains(uid);
            let row_ring = if whispering {
                Some(theme.color_whisper)
            } else if sb_playing {
                Some(theme.color_soundboard)
            } else if talking {
                Some(theme.color_success)
            } else {
                None
            };
            let local_mute = decibell_model::live::voice::gain::locally_muted(settings, uid);
            let state = p.map(|p| p.state).unwrap_or_default();
            let server = d.server;
            let row_bounds = BoundsCell::new();
            let probe = row_bounds.probe();
            div()
                .id(("hidden-row", uid as u64))
                .group("hidden-row")
                .relative()
                .flex()
                .h_9()
                .items_center()
                .gap_2p5()
                .rounded(theme.radius_sm)
                .px_2()
                .hover(|s| s.bg(theme.color_surface_hover))
                .map(|this| tab_stop(this, &[], cx))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    open_profile_beside(uid, row_bounds.get(), server, cx);
                    this.set_open(false, cx);
                }))
                .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| open_user_menu(uid, e.position, server, cx))
                .when(in_voice_channel && uid != me, |this| {
                    this.on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                        cx.stop_propagation();
                        actions::voice::toggle_whisper_target(uid, cx);
                    })
                })
                .when(is_whisper_target, |this| {
                    this.child(
                        div()
                            .flex_none()
                            .w(px(3.))
                            .h(px(14.))
                            .rounded_full()
                            .bg(theme.color_whisper),
                    )
                })
                .child(probe)
                .child(
                    div()
                        .flex_none()
                        .rounded(theme.avatar_radius(px(24.)))
                        .when_some(row_ring, |this, c| this.shadow(ring(c, 2.)))
                        .child(UserAvatar::new(uid, username, 24.)),
                )
                .child(
                    div().min_w_0().child(
                        Label::new(shown)
                            .font(FontRole::Channel)
                            .size(theme.scaled.text_member)
                            .color(row_ring.unwrap_or(theme.color_text_secondary))
                            .truncate(),
                    ),
                )
                .child(
                    div()
                        .ml_auto()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_1p5()
                        .when(state.server_muted || state.server_deafened || state.suppressed, |this| {
                            this.child(
                                div()
                                    .flex()
                                    .size_4()
                                    .items_center()
                                    .justify_center()
                                    .rounded(theme.radius_sm)
                                    .bg(theme.color_error)
                                    .child(
                                        Icon::new(if state.server_deafened { IconName::StageHeadphonesOff } else { IconName::StageMicOff })
                                            .size(px(10.))
                                            .stroke_width(2.5)
                                            .color(theme.color_on_error),
                                    ),
                            )
                        })
                        .when(state.muted || state.deafened, |this| {
                            this.child(Icon::new(IconName::StageMicOff).size(px(14.)).stroke_width(2.5).color(theme.color_error))
                        })
                        .when(state.deafened, |this| {
                            this.child(Icon::new(IconName::StageHeadphonesOff).size(px(14.)).stroke_width(2.5).color(theme.color_error))
                        })
                        .when(local_mute, |this| {
                            this.child(Icon::new(IconName::StageSpeakerMuted).size(px(14.)).stroke_width(2.5).color(theme.color_accent))
                        }),
                )
                .into_any_element()
        })
        .collect();
    div().w(px(280.)).p_1p5().child(heading).children(rows)
}

// ── "+N streams" ─────────────────────────────────────────────────────────────────────────

/// One stream listed behind "+N streams" (computed by the pane as [`StreamData`] is).
#[derive(Debug, Clone, PartialEq)]
pub struct HiddenStreamData {
    pub info: StreamInfo,
    pub watching: bool,
    pub own: bool,
    /// Another stream is watched: clicking switches, and the row offers "Watch too".
    pub watching_others: bool,
    /// Why it can't be played here (codec), if it can't.
    pub blocked: Option<SharedString>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamOverflowData {
    pub streams: Vec<HiddenStreamData>,
    pub width: f32,
    pub server: Option<ServerId>,
    pub channel_name: SharedString,
}

/// Stands in for the live streams that don't fit: up to three stacked avatars and the count; a
/// click opens a list of the hidden streams with their watch / switch / watch-too actions. Holds
/// no [`Viewer`] and no thumbnail.
pub struct StreamOverflowTile {
    data: StreamOverflowData,
    hidden: HashSet<Uid>,
    open: bool,
    bounds: BoundsCell,
    /// While the list is open: the community's roster (the rows' nicknames).
    roster: Option<gpui::Subscription>,
    /// Where and when the list was last dismissed by a press (the same toggle guard as
    /// [`OverflowTile`]).
    dismissed: Option<(Point<Pixels>, std::time::Instant)>,
    press_closed: bool,
    /// The tile's tab stop, and each playable row's while the list is open (handles of their own
    /// so the self-tests can tell where the keyboard focus is: [`streams_overflow_focused`],
    /// [`focused_hidden_stream_row`]).
    focus: gpui::FocusHandle,
    row_focus: HashMap<Uid, gpui::FocusHandle>,
    _watch: Watch,
}

thread_local! {
    /// With test probes on: the "+N streams" tile's focus handle and its list rows', by owner. Weak:
    /// a test's look must not keep a handle alive past its tile (the root takes the focus back at
    /// once only when the focused handle is gone with what drew it).
    static STREAMS_OVERFLOW_FOCUS: std::cell::RefCell<(Option<gpui::WeakFocusHandle>, HashMap<Uid, gpui::WeakFocusHandle>)> =
        std::cell::RefCell::new((None, HashMap::new()));
}

/// Whether the "+N streams" tile holds the keyboard focus (with test probes on; false otherwise).
pub fn streams_overflow_focused(window: &Window) -> bool {
    STREAMS_OVERFLOW_FOCUS.with(|f| f.borrow().0.as_ref().and_then(|h| h.upgrade()).is_some_and(|h| h.is_focused(window)))
}

/// The row of the "+N streams" list holding the keyboard focus (with test probes on).
pub fn focused_hidden_stream_row(window: &Window) -> Option<Uid> {
    STREAMS_OVERFLOW_FOCUS.with(|f| {
        f.borrow().1.iter().find(|(_, handle)| handle.upgrade().is_some_and(|h| h.is_focused(window))).map(|(uid, _)| *uid)
    })
}

impl StreamOverflowTile {
    pub fn new(data: StreamOverflowData, cx: &mut Context<Self>) -> Self {
        let mut watch = Watch::new();
        watch.people(cx, |this: &Self, uid| this.hidden.contains(&uid));
        let hidden = data.streams.iter().map(|s| s.info.owner_uid).collect();
        let focus = cx.focus_handle().tab_index(0).tab_stop(true);
        if decibell_shell::probes::enabled() {
            STREAMS_OVERFLOW_FOCUS.with(|f| f.borrow_mut().0 = Some(focus.downgrade()));
        }
        Self {
            data,
            hidden,
            open: false,
            bounds: BoundsCell::new(),
            roster: None,
            dismissed: None,
            press_closed: false,
            focus,
            row_focus: HashMap::new(),
            _watch: watch,
        }
    }

    fn want_hidden(&self, cx: &mut Context<Self>) {
        if let Some(server) = self.data.server {
            for s in &self.data.streams {
                want_member(server, s.info.owner_uid, cx);
            }
        }
    }

    pub fn set(&mut self, data: StreamOverflowData, cx: &mut Context<Self>) {
        if data != self.data {
            let only_width = StreamOverflowData { width: self.data.width, ..data.clone() } == self.data;
            self.hidden = data.streams.iter().map(|s| s.info.owner_uid).collect();
            self.data = data;
            if self.open {
                self.want_hidden(cx);
            }
            if !only_width {
                cx.notify();
            }
        }
    }

    fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.open != open {
            self.open = open;
            self.roster = None;
            if open {
                self.want_hidden(cx);
                let community = self.data.server.and_then(|server| Model::global(cx).community(server, cx));
                self.roster = community.map(|community| cx.observe(&community.roster, |_, _, cx| cx.notify()));
            } else {
                self.row_focus.clear();
            }
            cx.notify();
        }
    }

    /// A focus handle for each playable row of the open list (kept while the row is listed).
    fn row_focus_handles(&mut self, cx: &mut Context<Self>) -> HashMap<Uid, gpui::FocusHandle> {
        let playable: HashSet<Uid> = self.data.streams.iter().filter(|s| s.blocked.is_none()).map(|s| s.info.owner_uid).collect();
        self.row_focus.retain(|uid, _| playable.contains(uid));
        for uid in playable {
            self.row_focus.entry(uid).or_insert_with(|| cx.focus_handle().tab_index(0).tab_stop(true));
        }
        if decibell_shell::probes::enabled() {
            STREAMS_OVERFLOW_FOCUS.with(|f| f.borrow_mut().1 = self.row_focus.iter().map(|(uid, h)| (*uid, h.downgrade())).collect());
        }
        self.row_focus.clone()
    }
}

impl Drop for StreamOverflowTile {
    fn drop(&mut self) {
        decibell_shell::probes::flag("streams-overflow-list", false);
    }
}

impl Render for StreamOverflowTile {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("StreamOverflowTile");
        let d = self.data.clone();
        let names: Vec<SharedString> =
            d.streams.iter().take(3).map(|s| user_name(s.info.owner_uid, &s.info.owner_name, cx)).collect();
        let row_focus = self.open.then(|| self.row_focus_handles(cx));
        let popover = row_focus.map(|row_focus| {
            let b = self.bounds.get();
            let anchor = point(b.right(), b.top() - px(8.));
            Popover::new("streams-overflow-list", anchor)
                .prefer(Side::Above)
                .on_dismiss(cx.listener(|this, _: &DismissEvent, window, cx| {
                    this.dismissed = Some((window.mouse_position(), std::time::Instant::now()));
                    this.set_open(false, cx)
                }))
                .child(stream_overflow_list(&d, &row_focus, cx))
        });
        let theme = cx.theme();
        let height = crate::layout::tile_height(d.width);
        let stack = if height < 110. { 24. } else { 28. };
        let radius = theme.radius_lg;
        let outline = self.open.then_some(theme.color_accent);
        let count = d.streams.len();
        let grouped = decibell_model::regional::Regional::get().group(count as u64);
        let unit = if count == 1 { "stream" } else { "streams" };
        let avatars = d.streams.iter().take(3).zip(names).enumerate().map(|(i, (s, name))| {
            div()
                .rounded(theme.avatar_radius(px(stack)))
                .shadow(ring(theme.color_bg_light, 2.))
                .when(i > 0, |this| this.ml(px(-8.)))
                .child(UserAvatar::new(s.info.owner_uid, name, stack))
        });
        decibell_shell::probes::flag("streams-overflow-list", self.open);
        div()
            .id("streams-overflow-tile")
            .group("streams-overflow-tile")
            .relative()
            .children(decibell_shell::probes::probe("streams-overflow-tile"))
            .flex()
            .flex_col()
            .flex_none()
            .items_center()
            .justify_center()
            .gap_2()
            .w(px(d.width))
            .h(px(height))
            .rounded(radius)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_light)
            .shadow(theme.shadow_raised.clone())
            .map(|this| tab_stop(this.track_focus(&self.focus), &theme.shadow_raised, cx))
            .cursor_pointer()
            .tooltip(title_tooltip(SharedString::from(format!("{grouped} more {unit} in {}", d.channel_name))))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.press_closed = this.dismissed.take().is_some_and(|(at, when)| {
                        at == event.position && when.elapsed() < std::time::Duration::from_millis(250)
                    });
                }),
            )
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                if std::mem::take(&mut this.press_closed) {
                    return;
                }
                let open = !this.open;
                this.set_open(open, cx);
            }))
            .child(self.bounds.probe())
            .child(div().absolute().inset_0().rounded(radius).group_hover("streams-overflow-tile", |s| s.bg(theme.color_surface_hover)))
            .child(div().flex().children(avatars))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_1()
                    .child(
                        Label::new(SharedString::from(format!("+{grouped}")))
                            .font(FontRole::Channel)
                            .size(theme.scaled.text_member)
                            .weight(theme.palette.font_weight_emphasis)
                            .color(theme.color_text_bright),
                    )
                    .child(Label::new(unit).font(FontRole::Meta).size(theme.scaled.text_micro).color(theme.color_text_muted)),
            )
            .when_some(outline, |this, color| this.child(inset_outline(color, radius)))
            .children(popover)
    }
}

/// Plain-text quality summary for a hidden stream row (`resolution · fps · codec`).
fn stream_quality_text(info: &StreamInfo) -> Option<SharedString> {
    let mut parts: Vec<String> = Vec::new();
    if info.width > 0 && info.height > 0 {
        parts.push(scrim::format_resolution(info.width, info.height));
    }
    if info.fps > 0 {
        parts.push(format!("{} fps", decibell_model::regional::Regional::get().group(u64::from(info.fps))));
    }
    if let Some(codec) = scrim::short_codec(info.current_codec) {
        parts.push(codec.into());
    }
    (!parts.is_empty()).then(|| parts.join(" · ").into())
}

/// The list of hidden streams: `w-70 p-1.5`, a section heading, one row each. `row_focus`: each
/// playable row's tab stop.
fn stream_overflow_list(
    d: &StreamOverflowData,
    row_focus: &HashMap<Uid, gpui::FocusHandle>,
    cx: &mut Context<StreamOverflowTile>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let probes_on = decibell_shell::probes::enabled();
    let count = d.streams.len();
    let grouped = decibell_model::regional::Regional::get().group(count as u64);
    let heading_unit = if count == 1 { "STREAM" } else { "STREAMS" };
    let heading_text = SharedString::from(format!("{grouped} {heading_unit} IN {}", d.channel_name.to_uppercase()));
    if probes_on {
        decibell_shell::probes::text("streams-overflow-heading", &heading_text);
    }
    let heading = div().px_2().pb_1p5().pt_2().child(
        Label::new(heading_text)
            .font(FontRole::Section)
            .size(theme.scaled.text_section)
            .weight(500.)
            .line_height(theme.scaled.text_section)
            .tracking(theme.palette.tracking_section)
            .color(theme.color_text_muted),
    );
    let hover_bg = theme.color_surface_hover;
    let active_bg = theme.color_surface_active;
    let rows: Vec<AnyElement> = d
        .streams
        .iter()
        .map(|s| {
            let owner = s.info.owner_uid;
            let username = user_name(owner, &s.info.owner_name, cx);
            let shown = display_name(d.server, owner, &username, cx);
            let label: SharedString = if s.own { "Your screen".into() } else { format!("{shown}'s screen").into() };
            let can_watch = s.blocked.is_none();
            let (watching, own, watching_others) = (s.watching, s.own, s.watching_others);
            let quality = stream_quality_text(&s.info);
            let blocked_label = (!can_watch).then(|| {
                let codec = scrim::short_codec(if s.info.enforced_codec != decibell_model::live::voice::VideoCodec::Unknown {
                    s.info.enforced_codec
                } else {
                    s.info.current_codec
                });
                SharedString::from(format!("Can't play {}", codec.unwrap_or("this codec")))
            });
            let offers_watch_too = can_watch && !watching && !own && watching_others;
            if probes_on {
                // What the row says, for the self-tests: its name, its second line, "Watch too".
                let mut said = vec![label.to_string()];
                said.extend(blocked_label.as_ref().map(|b| b.to_string()));
                if blocked_label.is_none() {
                    said.extend(quality.as_ref().map(|q| q.to_string()));
                    if watching {
                        said.push("Watching".into());
                    }
                }
                if offers_watch_too {
                    said.push("Watch too".into());
                }
                decibell_shell::probes::text(format!("hidden-stream-text:{owner}"), &SharedString::from(said.join(" · ")));
            }
            let watch_too = offers_watch_too.then(|| {
                div()
                    .id(("hidden-stream-watch-too", owner as u64))
                    .relative()
                    .children(decibell_shell::probes::probe(format!("hidden-stream-watch-too:{owner}")))
                    .flex()
                    .flex_none()
                    .h_6()
                    .items_center()
                    .gap_1()
                    .rounded(theme.radius_sm)
                    .border_1()
                    .border_color(theme.color_border)
                    .bg(theme.color_bg_light)
                    .hover(move |st| st.bg(active_bg))
                    .px_2()
                    .cursor_pointer()
                    .tooltip(title_tooltip("Keep what you're watching and add this stream"))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        actions::voice::watch_stream_too(owner, cx);
                        this.set_open(false, cx);
                    }))
                    .child(Icon::new(IconName::StagePlus).size(px(12.)).stroke_width(2.5).color(theme.color_text_primary))
                    .child(
                        Label::new("Watch too")
                            .font(FontRole::Meta)
                            .size(theme.scaled.text_micro)
                            .weight(600.)
                            .color(theme.color_text_primary)
                            .nowrap(),
                    )
            });
            let meta: Option<AnyElement> = if let Some(blocked_text) = blocked_label {
                Some(
                    Label::new(blocked_text)
                        .font(FontRole::Meta)
                        .size(theme.scaled.text_micro)
                        .color(theme.color_text_muted)
                        .truncate()
                        .into_any_element(),
                )
            } else if quality.is_some() || watching {
                Some(
                    div()
                        .flex()
                        .min_w_0()
                        .items_center()
                        .gap_1p5()
                        .when_some(quality, |this, q| {
                            this.child(
                                div().min_w_0().child(
                                    Label::new(q)
                                        .font(FontRole::Meta)
                                        .size(theme.scaled.text_micro)
                                        .color(theme.color_text_muted)
                                        .truncate(),
                                ),
                            )
                        })
                        .when(watching, |this| {
                            this.child(
                                Label::new("Watching")
                                    .font(FontRole::Meta)
                                    .size(theme.scaled.text_micro)
                                    .weight(600.)
                                    .color(theme.color_accent)
                                    .nowrap(),
                            )
                        })
                        .into_any_element(),
                )
            } else {
                None
            };
            div()
                .id(("hidden-stream-row", owner as u64))
                .relative()
                .flex()
                .min_h(px(36.))
                .items_center()
                .gap_2p5()
                .rounded(theme.radius_sm)
                .px_2()
                .py_1p5()
                .when_some(row_focus.get(&owner).filter(|_| can_watch), |this, focus| this.track_focus(focus))
                .when(can_watch, |this| {
                    this.hover(move |st| st.bg(hover_bg))
                        .map(|this| tab_stop(this, &[], cx))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            if watching || own || !watching_others {
                                actions::voice::focus_stream(owner, cx);
                            } else {
                                actions::voice::switch_to_stream(owner, cx);
                            }
                            this.set_open(false, cx);
                        }))
                })
                .when(!can_watch, |this| this.opacity(0.5).cursor_not_allowed())
                .when_some(s.blocked.clone(), |this, reason| this.tooltip(title_tooltip(reason)))
                .when(watching, |this| {
                    this.on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.set_open(false, cx);
                            crate::state::open_stream_menu(owner, e.position, cx);
                        }),
                    )
                })
                .children(decibell_shell::probes::probe(format!("hidden-stream-row:{owner}")))
                .child(
                    div()
                        .flex_none()
                        .rounded(theme.avatar_radius(px(24.)))
                        .child(UserAvatar::new(owner, username, 24.)),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .child(
                            Label::new(label)
                                .font(FontRole::Channel)
                                .size(theme.scaled.text_member)
                                .color(theme.color_text_secondary)
                                .truncate(),
                        )
                        .children(meta),
                )
                .children(watch_too)
                .into_any_element()
        })
        .collect();
    div().w(px(280.)).p_1p5().child(heading).children(rows)
}
