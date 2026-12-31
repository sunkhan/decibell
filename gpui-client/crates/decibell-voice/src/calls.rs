//! DM calls (`features/call/`): the incoming-call card and the call stage.
//!
//! - [`IncomingCall`] (an overlay; `IncomingCallModal.tsx`): top-centred, no backdrop, the
//!   caller's colour washed into the surface, a breathing ring on their avatar while it rings,
//!   Decline / Accept; Escape declines. When another device of ours answers or declines, the
//!   card says so for 3 s. The ring breathes by re-presenting a retained sprite (at most 30 fps,
//!   only while the card is on screen); nothing is drawn per frame.
//! - [`CallStage`] (`Slot::DmCallStage`, hosted by the DM pane above the conversation;
//!   `CallStage.tsx`): the voice view at DM size. A slim call bar (state, duration, the
//!   verification lock, ping and path, theater), you and the peer as 16:9 tiles and a tile per
//!   live screen share, the dock; a focused stream fills the stage with the controls floating
//!   over it; theater fills the DM panel; fullscreen the window. The compact stage's bottom edge
//!   drags to resize (remembered per mode), a double click resets it.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use decibell_common::{UserAvatar, Watch, user_name};
use decibell_model::live::calls::{CallPath, CallStatus};
use decibell_model::live::voice::session::Participant;
use decibell_model::live::voice::streams::StreamInfo;
use decibell_model::stores::layout::{CALL_STAGE_MAX, CALL_STAGE_MIN, CALL_STAGE_STREAM_DEFAULT, CALL_STAGE_VOICE_DEFAULT, CallStageMode};
use decibell_model::stores::navigation::ActiveView;
use decibell_model::{Model, Uid, actions};
use decibell_ui::identity::{avatar_color, person_slot};
use decibell_ui::motion::mix;
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, title_tooltip};
use decibell_video::{Fit, Viewer};
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, DispatchPhase, Easing, Entity, Hsla, IntoElement,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Render, SharedString, StyleRefinement,
    Subscription, Task, TimedTransformation, Transformation, Window, anchored, canvas, div, prelude::*, px, svg,
};

use crate::dock::{Tone, dock_button, dock_divider, latency_tone};
use crate::focus::{overlay_button, stats_overlay};
use crate::layout::{MAX_TILE_W, TILE_ASPECT, TILE_GAP, fit_grid, tile_height};
use crate::scrim::{self, black, on_video_green, white};
use crate::state::VoiceUi;
use crate::tiles::{ParticipantTile, PersonData, StreamData, StreamTile};
use crate::volume::VolumeControl;
use crate::zoom::StreamZoom;

/// How long the card says "Answered on another device".
pub const ENDED_SHOWN: Duration = Duration::from_millis(3000);
/// One breath of the ringing outline (`animate-[breathe_1.6s_ease-in-out_infinite]`).
pub const BREATHE: Duration = Duration::from_millis(1600);
/// The breathing outline re-presents at most this often (opacity 0.4 → 1 in 0.8 s).
pub const BREATHE_FPS: f32 = 30.;

/// A rounded-rect ring as an SVG sprite (alpha only; tinted when drawn): `w` × `h` box, the ring
/// `stroke` wide on its inside edge, corner `radius`.
fn ring_svg(w: f32, h: f32, radius: f32, stroke: f32) -> Vec<u8> {
    let half = stroke / 2.;
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}"><rect x="{half}" y="{half}" width="{iw}" height="{ih}" rx="{r}" fill="none" stroke="#fff" stroke-width="{stroke}"/></svg>"##,
        iw = w - stroke,
        ih = h - stroke,
        r = (radius - half).max(0.),
    )
    .into_bytes()
}

/// A ring that breathes (opacity 1 ↔ 0.4, ease-in-out) by re-presenting, never re-rendering.
fn breathing_ring(w: f32, h: f32, radius: f32, stroke: f32, color: Hsla, cx: &App) -> AnyElement {
    let data = ring_svg(w, h, radius, stroke);
    let mut sprite = svg().data(&data).w(px(w)).h(px(h)).text_color(color);
    if !cx.reduce_motion() {
        sprite = sprite.with_timed_transformation(
            TimedTransformation::new(BREATHE)
                .from(Transformation::alpha(0.4))
                .to(Transformation::alpha(1.))
                .with_easing(Easing::EaseInOut)
                .alternate()
                .with_max_fps(BREATHE_FPS),
        );
    }
    sprite.into_any_element()
}

// ── Escape ──────────────────────────────────────────────────────────────────────────────

/// Escape at the window (`IncomingCallModal`'s `useEscapeToClose` and `CallStage`'s `keydown`
/// listener on `window`): the app's root element hands every Escape that reached it here, in the
/// bubble phase, after the focused element had its turn. A listener inside the card or the stage
/// never heard it: with nothing focused GPUI dispatches keys to the root's node only, and nothing
/// in them takes the focus. The incoming card declines (or puts away its "answered elsewhere"
/// notice); the stage of the open conversation's call steps back: fullscreen, then the focused
/// stream, then theater. Returns whether it was used.
pub fn escape(cx: &mut App) -> bool {
    let Some(model) = cx.try_global::<Model>().cloned() else { return false };
    let mut used = false;
    let (ringing, ended) = {
        let c = model.live.calls.read(cx);
        (c.status == CallStatus::Incoming && c.incoming.is_some(), c.incoming_ended.is_some())
    };
    if ringing {
        actions::calls::decline_call(cx);
        used = true;
    } else if ended {
        model.live.calls.update(cx, |c, cx| c.clear_incoming_ended(cx));
        used = true;
    }
    let stage_shown = CallStage::call(cx).is_some() && model.nav.read(cx).active_view == ActiveView::Dm;
    if stage_shown {
        if model.live.voice.annotations.read(cx).active {
            model.live.voice.annotations.update(cx, |a, cx| a.set_active(false, cx));
            return true;
        }
        let (fullscreen, focused) = {
            let w = model.live.voice.watching.read(cx);
            (w.fullscreen, w.focused)
        };
        let theater = model.live.calls.read(cx).theater;
        if fullscreen {
            model.live.voice.watching.update(cx, |w, cx| w.set_fullscreen(false, cx));
            used = true;
        } else if focused.is_some() {
            back_to_tiles(cx);
            used = true;
        } else if theater {
            model.live.calls.update(cx, |c, cx| c.set_theater(false, 0, cx));
            used = true;
        }
    }
    used
}

// ── the incoming call ───────────────────────────────────────────────────────────────────

pub struct IncomingCall {
    clear_timer: Option<Task<()>>,
    _watch: Watch,
}

impl IncomingCall {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch.store(&model.live.calls, cx).people(cx, |_, uid| {
            let _ = uid;
            true
        });
        Self { clear_timer: None, _watch: watch }
    }
}

impl Render for IncomingCall {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("IncomingCall");
        let model = Model::global(cx).clone();
        let calls = model.live.calls.read(cx);
        let ringing = calls.status == CallStatus::Incoming && calls.incoming.is_some();
        let shown = if ringing {
            calls.incoming.as_ref().map(|i| (i.from_uid, i.from.clone(), None, false))
        } else {
            calls.incoming_ended.as_ref().map(|e| (e.from_uid, e.from.clone(), Some(e.reason.clone()), e.answered))
        };
        // The "elsewhere" notice stays 3 s (a timer only while it shows).
        let ended = !ringing && shown.is_some();
        if ended && self.clear_timer.is_none() {
            self.clear_timer = Some(cx.spawn(async |_, cx| {
                cx.background_executor().timer(ENDED_SHOWN).await;
                cx.update(|cx| {
                    let model = Model::global(cx).clone();
                    model.live.calls.update(cx, |c, cx| c.clear_incoming_ended(cx));
                });
            }));
        } else if !ended {
            self.clear_timer = None;
        }
        decibell_shell::probes::flag("incoming-call", shown.is_some());
        let Some((from_uid, from, reason, answered)) = shown else { return div().into_any_element() };
        let caller = user_name(from_uid, &from, cx);
        let theme = cx.theme();
        let tint = mix(theme.color_bg_light, avatar_color(theme, person_slot(from_uid, &caller)), theme.palette.tile_tint);
        let viewport = decibell_ui::visible_window_bounds(window, cx);
        let avatar_radius = f32::from(theme.avatar_radius(px(44.)));
        let avatar = div()
            .relative()
            .flex_none()
            .when(ringing, |this| {
                // `outline-2 outline-offset-2`: 2 px, 2 px outside the avatar.
                this.child(
                    div()
                        .absolute()
                        .top(px(-4.))
                        .left(px(-4.))
                        .child(breathing_ring(52., 52., avatar_radius + 4., 2., theme.color_success, cx)),
                )
            })
            .child(div().when(!ringing, |this| this.opacity(0.6)).child(UserAvatar::new(from_uid, caller.clone(), 44.)));
        let buttons: AnyElement = if ringing {
            div()
                .flex()
                .flex_none()
                .gap_1p5()
                .child(
                    div()
                        .id("call-decline")
                        .flex()
                        .h_10()
                        .w_12()
                        .items_center()
                        .justify_center()
                        .rounded(theme.radius_md)
                        .bg(theme.color_error)
                        .hover(|s| s.bg(theme.color_error.opacity(0.85)))
                        .cursor_pointer()
                        .tooltip(title_tooltip("Decline (Esc)"))
                        .on_click(|_: &ClickEvent, _, cx| actions::calls::decline_call(cx))
                        .relative()
                        .children(decibell_shell::probes::probe("call-decline"))
                        .child(Icon::new(IconName::StageLeave).size(px(18.)).color(theme.color_on_error)),
                )
                .child(
                    div()
                        .id("call-accept")
                        .flex()
                        .h_10()
                        .w_12()
                        .items_center()
                        .justify_center()
                        .rounded(theme.radius_md)
                        .bg(theme.color_success)
                        .hover(|s| s.bg(theme.color_success.opacity(0.85)))
                        .cursor_pointer()
                        .tooltip(title_tooltip("Accept"))
                        .on_click(|_: &ClickEvent, _, cx| actions::calls::accept_call(cx))
                        .relative()
                        .children(decibell_shell::probes::probe("call-accept"))
                        .child(Icon::new(IconName::ShellPhone).size(px(18.)).color(theme.color_bg_darkest)),
                )
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_none()
                .h_10()
                .w_12()
                .items_center()
                .justify_center()
                .rounded(theme.radius_md)
                .bg(theme.color_surface_hover)
                .child(Icon::new(if answered { IconName::CallAnswered } else { IconName::CallDeclined }).size(px(16.)).color(theme.color_text_muted))
                .into_any_element()
        };
        let subtitle: SharedString = if ringing { "Incoming voice call".into() } else { reason.unwrap_or_default() };
        let card = div()
            .id("incoming-call")
            .occlude()
            .flex()
            .w(px(384.))
            .items_center()
            .gap_3p5()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.color_border)
            .bg(tint)
            .py_3()
            .pl_3p5()
            .pr_3()
            .shadow(theme.shadow_float.clone())
            .child(avatar)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        Label::new(caller)
                            .font(FontRole::Display)
                            .size(theme.scaled.text_title)
                            .weight(theme.palette.font_weight_emphasis)
                            .tracking(theme.palette.tracking_title)
                            .color(theme.color_text_bright)
                            .truncate(),
                    )
                    .child(Label::new(subtitle).font(FontRole::Meta).size(theme.scaled.text_meta).color(theme.color_text_muted).truncate()),
            )
            .child(buttons);
        // `fixed inset-x-0 top-14 flex justify-center`: 56 px below the window's top.
        let left = viewport.left() + (viewport.size.width - px(384.)) / 2.;
        decibell_ui::layer(7, anchored().position(gpui::point(left, viewport.top() + px(56.))).child(card)).into_any_element()
    }
}

// ── the call stage ──────────────────────────────────────────────────────────────────────

/// Below these stage widths the focused view drops what would collide.
const CHIPS_MIN_W: f32 = 940.;
const STATUS_MIN_W: f32 = 700.;
const QUALITY_MIN_W: f32 = 560.;
/// One row of tiles wins unless the best-fit grid's tiles are this much bigger.
const ROW_PREFERENCE: f32 = 0.85;
/// The chat keeps at least this much under the compact stage (`CHAT_MIN`): the DM pane gives its
/// chat column this minimum and the stage shrinks (to `CALL_STAGE_MIN` at most) to leave it.
pub const CHAT_MIN: f32 = 180.;

pub struct CallStage {
    /// The stage's own width, as laid out.
    width: Rc<Cell<f32>>,
    tiles_size: Rc<Cell<(f32, f32)>>,
    /// The stage's height as last laid out (the compact stage can be drawn shorter than the
    /// height asked for: the chat keeps `CHAT_MIN` under it).
    drawn_height: Rc<Cell<f32>>,
    tiles: Vec<(Uid, Entity<ParticipantTile>)>,
    streams: Vec<(Uid, Entity<StreamTile>)>,
    focused: Option<(Uid, Viewer)>,
    overlay: bool,
    dock_hovered: bool,
    controls_hovered: bool,
    window_hovered: bool,
    hide_timer: Option<Task<()>>,
    duration_timer: Option<Task<()>>,
    stats: bool,
    stats_timer: Option<Task<()>>,
    sampler: decibell_video::StatsSampler,
    rates: Option<decibell_video::StreamRates>,
    resizing: Option<(f32, f32, f32)>,
    /// The focused stream's video as a tab stop outside fullscreen (Enter / Space: back to the
    /// tiles, as its click; the context-menu key or Shift+F10: the stream menu, as its right click).
    video_focus: gpui::FocusHandle,
    /// Where the focused video was laid out: a stream menu opened from the keyboard sits at its
    /// middle.
    video_bounds: decibell_common::BoundsCell,
    pointer_lock_active: bool,
    cursor_clip_active: Rc<Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    takeover_was_engaged: bool,
    zoom: StreamZoom,
    plugin_hover: crate::plugin_overlay::HoverState,
    annotations: crate::annotations::AnnotationController,
    _subs: Vec<Subscription>,
    _watch: Watch,
}

impl CallStage {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let voice = model.live.voice.clone();
        let model_for_plugins_obs = model.clone();
        let mut subs = vec![
            cx.observe(&model.live.calls, |this, _, cx| this.sync(cx)),
            cx.observe(&voice.participants, |this, _, cx| this.sync(cx)),
            cx.observe(&voice.streams, |this, _, cx| this.sync(cx)),
            cx.observe(&voice.watching, |this, _, cx| this.sync(cx)),
            cx.observe(&voice.session, |this, _, cx| this.sync(cx)),
            cx.observe(&voice.own_stream, |this, _, cx| this.sync(cx)),
            cx.observe(&voice.takeover, |_, _, cx| cx.notify()),
            {
                let mut last_has_own = actions::annotations::has_own_stream_annotations(cx);
                cx.observe(&voice.annotations, move |this, _, cx| {
                    let has_own = actions::annotations::has_own_stream_annotations(cx);
                    let own_changed = std::mem::replace(&mut last_has_own, has_own) != has_own;
                    if this.focused.is_some() || own_changed {
                        cx.notify();
                    }
                })
            },
            cx.observe(&model.plugins, move |this, _, cx| {
                this.plugin_hover.refresh_from_store(&model_for_plugins_obs, cx);
                cx.notify();
            }),
            cx.observe(&model.live.friends, |_, _, cx| cx.notify()),
            cx.observe(&model.dm.list, |this, _, cx| this.sync(cx)),
            cx.observe(&model.settings, |this, s, cx| {
                let cfg = s.read(cx).get();
                this.set_stats(cfg.show_stream_stats, cx);
                cx.notify();
            }),
        ];
        if let Some(ui) = VoiceUi::try_global(cx) {
            let mut last_vol = ui.read(cx).stream_gain.volume;
            subs.push(cx.observe(&ui, move |_, ui, cx| {
                let vol = ui.read(cx).stream_gain.volume;
                if vol != last_vol {
                    last_vol = vol;
                    cx.notify();
                }
            }));
        }
        let mut watch = Watch::new();
        watch
            .store_if(&voice.stats, cx, |this: &mut Self, _, _| this.tiles.len() == 2)
            // The chips over a focused stream show who talks.
            .event(&voice.speaking, cx, |this: &mut Self, e: &decibell_model::live::voice::speaking::SpeakingChanged| {
                this.focused.is_some() && this.tiles.iter().any(|(u, _)| *u == e.uid)
            })
            .event(&model.layout, cx, |_, _| true)
            // The focused stream's stall ("Reconnecting…").
            .event(&crate::video_events::StreamStates::global(cx), cx, |this: &mut Self, e: &crate::video_events::StreamStateChanged| {
                this.focused.as_ref().is_some_and(|(u, _)| *u == e.0)
            })
            .people(cx, |this: &Self, uid| this.tiles.iter().any(|(u, _)| *u == uid));
        let mut this = Self {
            width: Rc::new(Cell::new(0.)),
            tiles_size: Rc::new(Cell::new((0., 0.))),
            drawn_height: Rc::new(Cell::new(0.)),
            tiles: Vec::new(),
            streams: Vec::new(),
            focused: None,
            overlay: true,
            dock_hovered: false,
            controls_hovered: false,
            window_hovered: false,
            hide_timer: None,
            duration_timer: None,
            stats: model.settings.read(cx).get().show_stream_stats,
            stats_timer: None,
            sampler: decibell_video::StatsSampler::new(),
            rates: None,
            resizing: None,
            video_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            video_bounds: decibell_common::BoundsCell::new(),
            pointer_lock_active: false,
            cursor_clip_active: Rc::new(Cell::new(None)),
            takeover_was_engaged: false,
            zoom: StreamZoom::new(),
            plugin_hover: crate::plugin_overlay::HoverState::default(),
            annotations: crate::annotations::AnnotationController::default(),
            _subs: subs,
            _watch: watch,
        };
        this.sync(cx);
        this
    }

    /// The call with the open conversation's peer, if the stage shows (`CallStage`: not idle,
    /// not ringing in, and this conversation's peer).
    fn call(cx: &App) -> Option<(Uid, CallStatus)> {
        let model = Model::global(cx);
        let calls = model.live.calls.read(cx);
        let peer = calls.peer?;
        let open = model.dm.list.read(cx).active_peer;
        (matches!(calls.status, CallStatus::Outgoing | CallStatus::Connecting | CallStatus::Active) && open == Some(peer))
            .then_some((peer, calls.status))
    }

    /// Bring the tiles and the focused viewer in line with the stores.
    fn sync(&mut self, cx: &mut Context<Self>) {
        crate::trace("CallStage sync");
        let model = Model::global(cx).clone();
        let me = model.auth.read(cx).uid;
        let Some((peer, status)) = Self::call(cx) else {
            let prev = self.focused.take().map(|(u, _)| u);
            self.annotations.discard_active(prev, cx);
            self.tiles.clear();
            self.streams.clear();
            self.zoom.reset_immediate();
            self.dock_hovered = false;
            self.controls_hovered = false;
            self.hide_timer = None;
            self.duration_timer = None;
            self.stats_timer = None;
            self.rates = None;
            cx.notify();
            return;
        };
        let live = status == CallStatus::Active;
        let voice = model.live.voice.clone();
        let participants: Vec<Participant> = voice.participants.read(cx).list().to_vec();
        let (muted, deafened) = {
            let s = voice.session.read(cx);
            (s.muted, s.deafened)
        };
        let settings = model.settings.read(cx).get().clone();
        let (w, h) = self.tiles_size.get();
        let streams: Vec<StreamInfo> = if live {
            let all = voice.streams.read(cx).session(None, true);
            let own_live = voice.own_stream.read(cx).is_live();
            let peer_stream = all.iter().find(|s| s.owner_uid == peer).cloned();
            let own_stream = own_live.then(|| all.iter().find(|s| s.owner_uid == me).cloned()).flatten();
            [peer_stream, own_stream].into_iter().flatten().collect()
        } else {
            Vec::new()
        };
        let n = 2 + streams.len();
        let best = fit_grid(n, w, h, TILE_GAP, MAX_TILE_W);
        let row_w = ((w - TILE_GAP * (n as f32 - 1.)) / n as f32).min(h * TILE_ASPECT).min(MAX_TILE_W).floor();
        let tile_w = if row_w >= best.tile_w * ROW_PREFERENCE { row_w } else { best.tile_w }.max(0.);
        let mut tiles = Vec::new();
        for (uid, local) in [(me, true), (peer, false)] {
            let p = participants.iter().find(|p| p.uid == uid);
            let state = p.map(|p| p.state).unwrap_or_default();
            let data = PersonData {
                uid,
                name: p.map(|p| p.name.clone()).unwrap_or_else(|| "Unknown user".into()),
                server: None,
                local,
                muted: if local { muted } else { state.muted },
                deafened: if local { deafened } else { state.deafened },
                server_muted: false,
                server_deafened: false,
                suppressed: false,
                streaming: streams.iter().any(|s| s.owner_uid == uid),
                locally_muted: decibell_model::live::voice::gain::locally_muted(&settings, uid),
                width: tile_w,
            };
            let tile = match self.tiles.iter().find(|(u, _)| *u == uid) {
                Some((_, t)) => {
                    t.update(cx, |t, cx| t.set(data, cx));
                    t.clone()
                }
                None => cx.new(|cx| ParticipantTile::new(data, cx)),
            };
            tiles.push((uid, tile));
        }
        self.tiles = tiles;
        let watching = voice.watching.read(cx).clone();
        let mut stream_tiles = Vec::new();
        for info in &streams {
            let owner = info.owner_uid;
            let data = StreamData {
                info: info.clone(),
                server: None,
                watching: watching.is_watching(owner),
                own: owner == me,
                watching_others: false,
                blocked: None,
                width: tile_w,
                call: true,
            };
            let tile = match self.streams.iter().find(|(u, _)| *u == owner) {
                Some((_, t)) => {
                    t.update(cx, |t, cx| t.set(data, cx));
                    t.clone()
                }
                None => cx.new(|cx| StreamTile::new(data, cx)),
            };
            stream_tiles.push((owner, tile));
        }
        // The stream on stage: the peer's or our preview, watched and live.
        let focused = watching
            .focused
            .filter(|u| (*u == peer || *u == me) && watching.is_watching(*u) && streams.iter().any(|s| s.owner_uid == *u));
        if focused != self.focused.as_ref().map(|(u, _)| *u) {
            let prev = self.focused.as_ref().map(|(u, _)| *u);
            let prev_live = prev.is_some_and(|u| streams.iter().any(|s| s.owner_uid == u));
            if prev_live && crate::annotations::can_annotate_focused(prev, cx) {
                self.annotations.cancel_active(prev, cx);
            } else {
                self.annotations.discard_active(prev, cx);
            }
            self.focused = focused.map(|u| (u, crate::players::viewer(u, cx)));
            self.sampler = decibell_video::StatsSampler::new();
            self.rates = None;
            self.zoom.reset_immediate();
            if self.focused.is_some() {
                self.overlay = true;
                self.poke(cx);
                if self.stats && self.stats_timer.is_none() {
                    self.start_stats_timer(cx);
                }
            } else {
                self.dock_hovered = false;
                self.controls_hovered = false;
                self.hide_timer = None;
                self.stats_timer = None;
            }
        }
        if focused.is_some() {
            // The stage shows the stream alone: the stream tiles (and their viewers) go.
            stream_tiles.clear();
        }
        self.streams = stream_tiles;
        // The duration ticks once a second while the call is live and the stage shows it.
        if live && self.duration_timer.is_none() {
            self.duration_timer = Some(cx.spawn(async |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        } else if !live {
            self.duration_timer = None;
        }
        cx.notify();
    }

    fn overlay_visible(&self) -> bool {
        call_overlay_visible(self.overlay, self.window_hovered, self.dock_hovered, self.controls_hovered)
    }

    fn set_dock_hovered(&mut self, hovered: bool, win_hovered: bool, cx: &mut Context<Self>) {
        self.window_hovered = win_hovered;
        let hovered = hovered && win_hovered;
        if self.dock_hovered != hovered {
            self.dock_hovered = hovered;
            cx.notify();
        }
    }

    fn set_controls_hovered(&mut self, hovered: bool, win_hovered: bool, cx: &mut Context<Self>) {
        self.window_hovered = win_hovered;
        let hovered = hovered && win_hovered;
        if self.controls_hovered != hovered {
            self.controls_hovered = hovered;
            cx.notify();
        }
    }

    fn poke(&mut self, cx: &mut Context<Self>) {
        crate::trace("CallStage poke");
        if !self.overlay {
            self.overlay = true;
            cx.notify();
        }
        self.hide_timer = Some(cx.spawn(async |this, cx| {
            cx.background_executor().timer(crate::focus::OVERLAY_HIDE).await;
            let _ = this.update(cx, |this, cx| {
                this.overlay = false;
                if !this.dock_hovered && !this.controls_hovered {
                    crate::focus::rest_cursor(cx);
                }
                cx.notify();
            });
        }));
    }

    /// The pointer left the video: the overlays go at once (`hideOverlay`).
    fn hide(&mut self, cx: &mut Context<Self>) {
        crate::trace("CallStage hide");
        self.hide_timer = None;
        if self.overlay {
            self.overlay = false;
            cx.notify();
        }
    }

    fn start_stats_timer(&mut self, cx: &mut Context<Self>) {
        self.stats_timer = Some(cx.spawn(async |this, cx| {
            loop {
                let ok = this
                    .update(cx, |this, cx| {
                        if let Some((_, viewer)) = &this.focused {
                            this.rates = Some(this.sampler.sample(&viewer.stream().stats()));
                        }
                        cx.notify();
                    })
                    .is_ok();
                if !ok {
                    break;
                }
                cx.background_executor().timer(crate::focus::STATS_REFRESH).await;
            }
        }));
    }

    fn set_stats(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.stats == enabled {
            return;
        }
        self.stats = enabled;
        self.stats_timer = None;
        if self.stats && self.focused.is_some() {
            self.start_stats_timer(cx);
        }
        cx.notify();
    }

    fn toggle_stats(&mut self, cx: &mut Context<Self>) {
        let next = !self.stats;
        actions::voice::set_show_stream_stats(next, cx);
        self.set_stats(next, cx);
    }
}

fn format_duration(d: Duration) -> String {
    let total = d.as_secs();
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m:02}:{s:02}") }
}

fn back_to_tiles(cx: &mut App) {
    let model = Model::global(cx).clone();
    model.live.voice.annotations.update(cx, |a, cx| a.set_active(false, cx));
    model.live.voice.watching.update(cx, |w, cx| w.set_focused(None, cx));
}

fn hang_up(status: CallStatus, cx: &mut App) {
    let model = Model::global(cx).clone();
    if model.live.voice.watching.read(cx).fullscreen {
        model.live.voice.watching.update(cx, |w, cx| w.set_fullscreen(false, cx));
    }
    actions::calls::end_call(Some(if status == CallStatus::Outgoing { "Cancelled" } else { "Call ended" }), true, cx);
}

fn verified_title(verified: bool, peer: &str) -> SharedString {
    if verified {
        format!("End-to-end encrypted. {peer}'s call key matches their verified identity.").into()
    } else {
        format!("End-to-end encrypted, but {peer} hasn't set up encryption, so their identity can't be checked.").into()
    }
}

impl Render for CallStage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("CallStage");
        let model = Model::global(cx).clone();
        let Some((peer, status)) = Self::call(cx) else {
            crate::takeover::sync_cursor_clip(&self.cursor_clip_active, None, window);
            crate::takeover::sync_pointer_lock(&mut self.pointer_lock_active, false, window);
            self.takeover_was_engaged = false;
            return div().into_any_element();
        };
        let me = model.auth.read(cx).uid;
        let live = status == CallStatus::Active;
        let (theater, ringing_acked, started_at, path, verified) = {
            let c = model.live.calls.read(cx);
            (c.theater, c.ringing_acked, c.started_at, c.path, c.verified)
        };
        let fullscreen = model.live.voice.watching.read(cx).fullscreen && self.focused.is_some();
        let latency = model.live.voice.stats.read(cx).latency_ms;
        let error = model.live.voice.session.read(cx).error.clone();
        let streaming = model.live.voice.own_stream.read(cx).is_live();
        let (muted, deafened) = {
            let s = model.live.voice.session.read(cx);
            (s.muted, s.deafened)
        };
        let peer_name = user_name(peer, &"Unknown user".into(), cx);
        let prefs = model.layout.read(cx).prefs().clone();
        let mode = if self.focused.is_some() { CallStageMode::Stream } else { CallStageMode::Voice };
        let stage_height = match mode {
            CallStageMode::Stream => prefs.call_stage_stream_height,
            CallStageMode::Voice => prefs.call_stage_voice_height,
        } as f32;
        let compact = !fullscreen && !theater;
        // The compact stage asks for its height; the layout draws it shorter when the chat under
        // it would get less than `CHAT_MIN` (the DM pane keeps that room for it), never below
        // `CALL_STAGE_MIN` (`maxCompactHeight`).
        let height = self.resizing.map(|(_, _, h)| h).unwrap_or(stage_height);
        let duration = started_at.map(|t| format_duration(Instant::now().saturating_duration_since(t))).unwrap_or_default();
        let stage_w = self.width.get();
        let (c_accent, c_border, c_bg_dark) = {
            let t = cx.theme();
            (t.color_accent, t.color_border, t.color_bg_dark)
        };

        let width_cell = self.width.clone();
        let height_cell = self.drawn_height.clone();
        let this = cx.entity().downgrade();
        let measure = canvas(
            move |bounds, window, cx| {
                height_cell.set(f32::from(bounds.size.height));
                let w = f32::from(bounds.size.width);
                if (width_cell.get() - w).abs() >= 1. {
                    width_cell.set(w);
                    let this = this.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = this.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();

        let focused_uid = self.focused.as_ref().map(|(u, _)| *u);
        let clips_enabled = model.settings.read(cx).get().clips.enabled;
        let watched_clip = actions::clips::watched_clip_target(cx);
        let show_call_clip = live && clips_enabled && (streaming || watched_clip.is_some());
        let call_clip_t = decibell_ui::motion::transition_flag(
            window,
            cx,
            "call-dock-clip-slot",
            show_call_clip,
            crate::dock::SLOT_TRANSITION,
        );
        let show_call_annotate = live && crate::annotations::can_annotate_focused(focused_uid, cx);
        let call_annotate_t = decibell_ui::motion::transition_flag(
            window,
            cx,
            "call-dock-annotate-slot",
            show_call_annotate,
            crate::dock::SLOT_TRANSITION,
        );
        let show_call_clear_ann = live && streaming && actions::annotations::has_own_stream_annotations(cx);
        let call_clear_ann_t = decibell_ui::motion::transition_flag(
            window,
            cx,
            "call-dock-clear-annotations-slot",
            show_call_clear_ann,
            crate::dock::SLOT_TRANSITION,
        );
        let call_annotate_active = model.live.voice.annotations.read(cx).active;

        let dock = |over_video: bool, volume: Option<AnyElement>, cx: &mut Context<Self>| -> AnyElement {
            let theme = cx.theme();
            let end_label = if status == CallStatus::Outgoing { "Cancel" } else { "Hang up" };
            let (border, bg) = if over_video { (white(0.1), black(0.7)) } else { (theme.color_border, theme.color_bg_light) };
            let end = div()
                .id("call-hang-up")
                .flex()
                .flex_none()
                .h_10()
                .items_center()
                .justify_center()
                .gap_2()
                .rounded(theme.radius_md)
                .bg(theme.color_error)
                .hover(|s| s.bg(theme.color_error.opacity(0.85)))
                .cursor_pointer()
                .tooltip(title_tooltip(end_label))
                .map(|this| if live { this.w(px(56.)) } else { this.px_4() })
                .on_click(move |_: &ClickEvent, _, cx| hang_up(status, cx))
                .relative()
                .children(decibell_shell::probes::probe("call-hang-up"))
                .child(Icon::new(IconName::StageLeave).size(px(18.)).color(theme.color_on_error))
                .when(!live, |this| this.child(Label::new(end_label).font(FontRole::Channel).size(13.).weight(600.).color(theme.color_on_error)));
            let audio_bounds = decibell_common::BoundsCell::new();
            let clip_slot = (call_clip_t > 0.001)
                .then(|| {
                    let btn = if show_call_clip {
                        let focused_other = focused_uid.filter(|&u| u != me);
                        let (target_kind, label) = if focused_other.is_some() {
                            (decibell_core::media::clip::ClipSourceKind::WatchedStream, "Save clip of this stream")
                        } else if streaming {
                            (decibell_core::media::clip::ClipSourceKind::OwnStream, "Save clip of your stream")
                        } else {
                            (decibell_core::media::clip::ClipSourceKind::WatchedStream, "Save clip of watched stream")
                        };
                        dock_button(
                            "call-save-clip",
                            label,
                            IconName::StageClip,
                            Tone::Soft,
                            over_video,
                            cx,
                            move |_, _, cx| actions::clips::save_clip_for(target_kind, cx),
                        )
                        .into_any_element()
                    } else {
                        crate::dock::departing_dock_button(IconName::StageClip, Tone::Soft, over_video, cx)
                            .into_any_element()
                    };
                    crate::dock::animated_slot(call_clip_t, 40., btn)
                })
                .flatten();
            let annotate_slot = (over_video && call_annotate_t > 0.001)
                .then(|| {
                    let btn = if show_call_annotate {
                        dock_button(
                            "call-annotate",
                            if call_annotate_active {
                                "Stop annotating (Esc)"
                            } else {
                                "Annotate stream"
                            },
                            IconName::SettingsPencil,
                            if call_annotate_active { Tone::On } else { Tone::Soft },
                            over_video,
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
                        crate::dock::departing_dock_button(IconName::SettingsPencil, Tone::Soft, over_video, cx)
                            .into_any_element()
                    };
                    crate::dock::animated_slot(call_annotate_t, 40., btn)
                })
                .flatten();
            let clear_ann_slot = (call_clear_ann_t > 0.001)
                .then(|| {
                    let btn = if show_call_clear_ann {
                        dock_button(
                            "call-clear-annotations",
                            "Clear all annotations",
                            IconName::SettingsTrash,
                            Tone::Soft,
                            over_video,
                            cx,
                            |_, _, cx| actions::annotations::clear_own_stream_annotations(cx),
                        )
                        .into_any_element()
                    } else {
                        crate::dock::departing_dock_button(IconName::SettingsTrash, Tone::Soft, over_video, cx)
                            .into_any_element()
                    };
                    crate::dock::animated_slot(call_clear_ann_t, 40., btn)
                })
                .flatten();
            div()
                .id(if over_video { "call-dock-video" } else { "call-dock" })
                .occlude()
                .when(over_video, |this| {
                    this.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                            this.set_dock_hovered(*hovered, window.is_window_hovered(), cx);
                        }))
                })
                .flex()
                .items_center()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(border)
                .bg(bg)
                .p_1p5()
                .shadow(theme.shadow_float.clone())
                .when(live, |this| {
                    this.child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_1p5()
                            .child(dock_button(
                                "call-mute",
                                if muted { "Unmute" } else { "Mute" },
                                if muted { IconName::StageMicOff } else { IconName::StageMic },
                                if muted { Tone::Danger } else { Tone::Soft },
                                over_video,
                                cx,
                                |_, _, cx| actions::voice::toggle_mute(cx),
                            ))
                            .child(dock_button(
                                "call-deafen",
                                if deafened { "Undeafen" } else { "Deafen" },
                                if deafened { IconName::StageHeadphonesOff } else { IconName::StageHeadphones },
                                if deafened { Tone::Danger } else { Tone::Soft },
                                over_video,
                                cx,
                                |_, _, cx| actions::voice::toggle_deafen(cx),
                            ))
                            .child(dock_divider(over_video, cx))
                            .child({
                                let share_bounds = decibell_common::BoundsCell::new();
                                let sb = share_bounds.clone();
                                dock_button(
                                    "call-share",
                                    if streaming { "Stream settings & source" } else { "Share your screen" },
                                    IconName::StageScreen,
                                    if streaming { Tone::On } else { Tone::Soft },
                                    over_video,
                                    cx,
                                    move |_, _, cx| {
                                        if streaming {
                                            crate::codecs::ensure_caps(cx);
                                            let ui = VoiceUi::global(cx);
                                            ui.update(cx, |u, cx| {
                                                u.toggle_popover(crate::state::PanelPopover::StreamControls(sb.get()), cx)
                                            });
                                        } else {
                                            crate::state::open_go_live(cx);
                                        }
                                    },
                                )
                                .child(share_bounds.probe())
                            })
                            .children(crate::dock::stream_audio_button("call-stream-audio", over_video, &audio_bounds, cx)),
                    )
                    .children(clip_slot)
                    .children(annotate_slot)
                    .children(clear_ann_slot)
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .pl_1p5()
                            .gap_1p5()
                            .child(dock_divider(over_video, cx))
                            .when_some(volume, |this, v| this.child(v).child(dock_divider(over_video, cx))),
                    )
                })
                .child(div().when(live, |d| d.pl_1p5()).child(end))
                .into_any_element()
        };

        let body: AnyElement = if let Some((uid, viewer)) = self.focused.clone() {
            let info = model.live.voice.streams.read(cx).session(None, true).into_iter().find(|s| s.owner_uid == uid);
            let own = uid == me;
            crate::focus::record_stage_focus(uid, &self.video_focus);
            let owner_name = info.as_ref().map(|i| user_name(uid, &i.owner_name, cx)).unwrap_or_default();
            let label: SharedString = if own { "Your screen".into() } else { format!("{owner_name}'s screen").into() };
            let win_hovered = window.is_window_hovered();
            if !win_hovered {
                if self.window_hovered {
                    self.hide_timer = None;
                    self.overlay = false;
                    self.plugin_hover.clear();
                }
                self.dock_hovered = false;
                self.controls_hovered = false;
            }
            self.window_hovered = win_hovered;
            // The overlays fade in and out in 150 ms (`transition-opacity duration-150`: frames
            // only while they move) and take no clicks while hidden (`pointer-events-none`). They
            // stay visible while the pointer hovers the dock or top-right controls (which occlude
            // `#call-video`), and hide 2.5 s after the pointer stops moving over the video.
            let overlay_visible = self.overlay_visible();
            let t = decibell_ui::motion::transition_flag(window, cx, "call-overlay", overlay_visible, decibell_ui::motion::Transition::TAILWIND);
            decibell_shell::probes::flag("call-overlay", overlay_visible);
            if crate::tracing() {
                crate::trace(&format!("CallStage overlay {} t {t:.3} mouse {:?}", overlay_visible, window.mouse_position()));
            }
            let me_entity = cx.entity().downgrade();
            let volume = (!own).then(|| {
                let volume = VoiceUi::try_global(cx).map_or(100, |ui| ui.read(cx).stream_gain.volume);
                VolumeControl::new("call-volume", volume)
                    .probe("call-volume")
                    .on_change(move |v, _, cx| {
                        if let Some(ui) = VoiceUi::try_global(cx) {
                            ui.update(cx, |u, cx| u.set_stream_volume(v, cx));
                        }
                    })
                    .on_toggle_mute(move |_, cx| {
                        if let Some(ui) = VoiceUi::try_global(cx) {
                            ui.update(cx, |u, cx| u.toggle_stream_mute(cx));
                        }
                    })
                    .into_any_element()
            });
            let docked = dock(true, volume, cx);
            let (picture, stalled, preview_paused) = {
                let state = crate::video_events::StreamStates::global(cx).read(cx).get(uid);
                let paused = own && (state.paused || !decibell_harness::focus::window_focused(window, cx));
                (state.picture, state.picture.is_some() && state.stalled && viewer.stream().is_stalled(), paused)
            };
            let chips = (stage_w >= CHIPS_MIN_W).then(|| {
                div()
                    .id("call-video-chips")
                    .absolute()
                    .bottom(px(26.))
                    .right_3()
                    .flex()
                    .gap_1p5()
                    .opacity(t)
                    .when(t == 0., |this| this.invisible())
                    .child(peer_chip(me, true, cx))
                    .child(peer_chip(peer, false, cx))
            });
            let plugin_pills = crate::plugin_overlay::render_scrim_pills(&model, cx);
            let has_plugin_pills = !plugin_pills.is_empty();
            let stats_top = if has_plugin_pills { 48. } else { 12. };
            let own_encoder = own
                .then(|| model.live.voice.own_stream.read(cx).live().map(|l| l.encoder.clone()))
                .flatten();
            let stream_stats = viewer.stream().stats();
            let stats = self.stats.then(|| {
                info.as_ref().map(|i| div().absolute().left_3().top(px(stats_top)).child(stats_overlay(i, &stream_stats, self.rates, own_encoder.clone(), cx)))
            }).flatten();
            let chroma_444 = stream_stats.chroma_444;
            let quality_capsule = info.as_ref().filter(|_| stage_w >= QUALITY_MIN_W).and_then(|i| scrim::quality_pill(i, true, chroma_444, cx));
            let status_on_video = (live && stage_w >= STATUS_MIN_W).then(|| {
                let theme = cx.theme();
                scrim::scrim_lg(cx)
                    .child(div().size(px(6.)).flex_none().rounded_full().bg(on_video_green()))
                    .child(scrim::scrim_text(duration.clone(), theme.color_text_bright, cx))
                    .when_some(latency, |this, ms| {
                        this.child(scrim::hud_divider()).child(scrim::scrim_text(format!("{ms} ms"), theme.color_text_secondary, cx))
                    })
                    .when_some(verified, |this, v| {
                        this.child(scrim::hud_divider()).child(
                            div()
                                .id("call-verified-video")
                                .tooltip(title_tooltip(verified_title(v, &peer_name)))
                                .child(Icon::new(IconName::ChatLock).size(px(11.)).color(if v { on_video_green() } else { white(0.45) })),
                        )
                    })
            });
            let takeover_enabled = info.as_ref().is_some_and(|i| i.takeover_enabled);
            let takeover_friends_only = info.as_ref().is_some_and(|i| i.takeover_friends_only);
            let stream_stats = viewer.stream().stats();
            let (stream_w, stream_h) = picture
                .filter(|&(w, h)| w > 0 && h > 0)
                .or_else(|| (stream_stats.width > 0 && stream_stats.height > 0).then_some((stream_stats.width, stream_stats.height)))
                .or_else(|| info.as_ref().filter(|i| i.width > 0 && i.height > 0).map(|i| (i.width, i.height)))
                .unwrap_or((0, 0));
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
            if !window.is_window_active() && self.annotations.space_held() {
                self.annotations.set_space_held(false);
            }
            if kbm_engaged_now {
                self.zoom.reset_immediate();
                let (had_laser, stroke_id) = self.annotations.take_discard_state();
                let deactivate = model.live.voice.annotations.read(cx).active;
                if had_laser || stroke_id.is_some() || deactivate {
                    window.defer(cx, move |_, cx| {
                        crate::annotations::AnnotationController::apply_discard_locally(
                            uid,
                            had_laser,
                            stroke_id,
                            cx,
                        );
                        if deactivate {
                            let annotations = Model::global(cx).live.voice.annotations.clone();
                            annotations.update(cx, |a, cx| a.set_active(false, cx));
                        }
                    });
                }
            }
            let can_annotate = crate::annotations::can_annotate_focused(Some(uid), cx);
            let annotate_active = can_annotate && !kbm_engaged_now && model.live.voice.annotations.read(cx).active;
            if !annotate_active
                && (self.annotations.is_dragging()
                    || self.annotations.is_editing_text()
                    || self.annotations.space_held())
            {
                let (had_laser, stroke_id) = self.annotations.take_discard_state();
                if had_laser || stroke_id.is_some() {
                    window.defer(cx, move |_, cx| {
                        crate::annotations::AnnotationController::apply_discard_locally(
                            uid,
                            had_laser,
                            stroke_id,
                            cx,
                        );
                    });
                }
            }
            if kbm_engaged_now && !window.is_window_active() {
                window.defer(cx, |_, cx| decibell_model::actions::takeover::viewer_set_engaged(false, cx));
            } else if kbm_engaged_now && !self.takeover_was_engaged {
                window.focus(&self.video_focus, cx);
            }
            self.takeover_was_engaged = kbm_engaged_now && window.is_window_active();
            let want_pointer_lock =
                takeover_kbm && takeover_engaged && takeover_relative && window.is_window_active();
            let want_cursor_clip = takeover_kbm
                && takeover_engaged
                && !takeover_relative
                && takeover_confine
                && window.is_window_active();
            if !want_cursor_clip {
                crate::takeover::sync_cursor_clip(&self.cursor_clip_active, None, window);
            }
            crate::takeover::sync_pointer_lock(&mut self.pointer_lock_active, want_pointer_lock, window);
            let bounds_now = self.video_bounds.get();
            let viewport = (f32::from(bounds_now.size.width), f32::from(bounds_now.size.height));
            let picture_size = if stream_w > 0 && stream_h > 0 { (stream_w, stream_h) } else { (16, 9) };
            let has_picture = picture.is_some();
            let zoom_frame = self.zoom.sample(viewport, picture_size, window);
            let zoomed = self.zoom.is_zoomed();
            let dragging_zoom = self.zoom.is_dragging();
            let call_bottom_inset = if stage_w >= CHIPS_MIN_W {
                70.
            } else if fullscreen {
                72.
            } else {
                14.
            };
            let ann_drag_guard = self.annotations.drag_guard(
                annotate_active && !preview_paused && has_picture,
                {
                    let entity = me_entity.clone();
                    let bounds_for_ann_move = self.video_bounds.clone();
                    move |pos, _, cx| {
                        let _ = entity.update(cx, |this, cx| {
                            if !this.annotations.is_dragging() {
                                return;
                            }
                            if this.annotations.on_mouse_move(uid, pos, bounds_for_ann_move.get(), picture_size, &this.zoom, cx) {
                                cx.notify();
                            }
                        });
                    }
                },
                {
                    let entity = me_entity.clone();
                    move |_, cx| {
                        let _ = entity.update(cx, |this, cx| {
                            if this.annotations.on_mouse_up(uid, cx) {
                                cx.notify();
                            }
                        });
                    }
                },
            );
            let drag_guard = self.zoom.drag_guard(
                {
                    let entity = me_entity.clone();
                    move |pos, _, cx| {
                        let _ = entity.update(cx, |this, cx| {
                            if this.zoom.on_drag_move(pos) {
                                cx.notify();
                            }
                        });
                    }
                },
                {
                    let entity = me_entity.clone();
                    move |_, cx| {
                        let _ = entity.update(cx, |this, cx| {
                            if this.zoom.end_drag() {
                                cx.notify();
                            }
                        });
                    }
                },
            );
            let minimap = (!kbm_engaged_now && !preview_paused)
                .then(|| {
                    let entity_down = me_entity.clone();
                    let entity_reset = me_entity.clone();
                    self.zoom.minimap(
                        "call-zoom",
                        &viewer,
                        zoom_frame,
                        viewport,
                        picture_size,
                        call_bottom_inset,
                        12.,
                        window,
                        cx,
                        move |pos, sz, _, cx| {
                            let _ = entity_down.update(cx, |this, cx| {
                                if this.zoom.begin_minimap(pos, sz) {
                                    cx.notify();
                                }
                            });
                        },
                        move |_, cx| {
                            let _ = entity_reset.update(cx, |this, cx| {
                                if this.zoom.reset_animated(cx.reduce_motion()) {
                                    cx.notify();
                                }
                            });
                        },
                    )
                })
                .flatten();
            let video_content = self.zoom.video_element(&viewer, zoom_frame, Fit::Contain, None, viewport, picture_size);
            let annotation_layer = (!preview_paused && has_picture)
                .then(|| {
                    crate::annotations::render_annotation_layer(
                        uid,
                        viewport,
                        picture_size,
                        &self.zoom,
                        self.annotations.text_draft(),
                        window,
                        cx,
                    )
                })
                .flatten();
            let annotation_toolbar = (!kbm_engaged_now)
                .then(|| crate::annotations::render_annotation_toolbar("call", uid, own, call_bottom_inset, window, cx))
                .flatten();
            let takeover_btn = crate::takeover::viewer_action_button(
                uid,
                &label,
                takeover_enabled,
                takeover_friends_only,
                own,
                cx,
            );
            let takeover_chip = crate::takeover::viewer_status_chip(uid, &label, cx);
            let bounds_for_move = self.video_bounds.clone();
            let bounds_for_down = self.video_bounds.clone();
            let bounds_for_rdown = self.video_bounds.clone();
            let bounds_for_rdown_fs = self.video_bounds.clone();
            let bounds_for_mdown = self.video_bounds.clone();
            let bounds_for_x1 = self.video_bounds.clone();
            let bounds_for_x2 = self.video_bounds.clone();
            let bounds_for_scroll = self.video_bounds.clone();
            let bounds_for_plugin = self.video_bounds.clone();
            let bounds_for_ann_down = self.video_bounds.clone();
            let model_for_plugin = model.clone();
            let video_focus = self.video_focus.clone();

            div()
                .id("call-video")
                .relative()
                .flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .bg(black(1.))
                .child(self.video_bounds.probe())
                .when(!takeover_kbm && annotate_active && !self.annotations.space_held(), |this| {
                    this.cursor_crosshair()
                })
                .when(!takeover_kbm && (!annotate_active || self.annotations.space_held()) && zoomed, |this| {
                    if dragging_zoom { this.cursor_grabbing() } else { this.cursor_grab() }
                })
                .when(!fullscreen, |this| {
                    let bounds = self.video_bounds.clone();
                    crate::tiles::tab_stop(this.track_focus(&self.video_focus), &[], cx)
                        .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            if !crate::takeover::handle_viewer_mouse_down(uid, bounds_for_rdown.get(), stream_w, stream_h, e, cx) {
                                crate::state::open_stream_menu(uid, e.position, cx);
                            }
                        })
                        // The keyboard's way to the same menu (audit 2, D-7).
                        .on_key_down(cx.listener(move |this, e: &gpui::KeyDownEvent, window, cx| {
                            if crate::takeover::handle_viewer_key_down(uid, e, window, cx) {
                                cx.stop_propagation();
                                return;
                            }
                            if annotate_active && this.annotations.on_key_down(uid, e, cx) {
                                cx.stop_propagation();
                                cx.notify();
                                return;
                            }
                            if decibell_ui::opens_context_menu(&e.keystroke) {
                                cx.stop_propagation();
                                crate::state::open_stream_menu(uid, bounds.get().center(), cx);
                            }
                        }))
                        .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                            if this.annotations.take_click_suppressed() || annotate_active {
                                return;
                            }
                            if this.zoom.take_drag_click_suppressed() {
                                return;
                            }
                            if this.zoom.is_zoomed() {
                                if e.click_count() == 2 && this.zoom.reset_animated(cx.reduce_motion()) {
                                    cx.notify();
                                }
                                return;
                            }
                            if !takeover_kbm {
                                back_to_tiles(cx)
                            }
                        }))
                })
                .when(fullscreen, |this| {
                    this.track_focus(&self.video_focus)
                        .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| {
                            if crate::takeover::handle_viewer_mouse_down(uid, bounds_for_rdown_fs.get(), stream_w, stream_h, e, cx) {
                                cx.stop_propagation();
                            }
                        })
                        .on_key_down(cx.listener(move |this, e: &gpui::KeyDownEvent, window, cx| {
                            if crate::takeover::handle_viewer_key_down(uid, e, window, cx) {
                                cx.stop_propagation();
                                return;
                            }
                            if annotate_active && this.annotations.on_key_down(uid, e, cx) {
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                            if this.annotations.take_click_suppressed() || annotate_active {
                                return;
                            }
                            if this.zoom.take_drag_click_suppressed() {
                                return;
                            }
                            if this.zoom.is_zoomed() {
                                if e.click_count() == 2 && this.zoom.reset_animated(cx.reduce_motion()) {
                                    cx.notify();
                                }
                                return;
                            }
                            if !takeover_kbm && e.click_count() == 2 {
                                let model = Model::global(cx).clone();
                                model.live.voice.watching.update(cx, |w, cx| w.set_fullscreen(false, cx));
                            }
                        }))
                })
                .on_key_up(cx.listener(move |this, e: &gpui::KeyUpEvent, _, cx| {
                    if e.keystroke.key == "space" && this.annotations.space_held() {
                        this.annotations.set_space_held(false);
                        cx.notify();
                    }
                    if crate::takeover::handle_viewer_key_up(uid, e, cx) {
                        cx.stop_propagation();
                    }
                }))
                .on_modifiers_changed(move |e: &gpui::ModifiersChangedEvent, _, cx| {
                    if crate::takeover::handle_viewer_modifiers_changed(uid, e, cx) {
                        cx.stop_propagation();
                    }
                })
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                    if crate::takeover::handle_viewer_mouse_down(uid, bounds_for_down.get(), stream_w, stream_h, e, cx) {
                        window.focus(&video_focus, cx);
                        cx.stop_propagation();
                        return;
                    }
                    if annotate_active && !preview_paused && has_picture
                        && this.annotations.on_mouse_down(uid, e.position, bounds_for_ann_down.get(), picture_size, &this.zoom, cx)
                    {
                        window.focus(&video_focus, cx);
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    if this.zoom.begin_pan(e.position) {
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .on_mouse_down(MouseButton::Middle, cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    if crate::takeover::handle_viewer_mouse_down(uid, bounds_for_mdown.get(), stream_w, stream_h, e, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if this.zoom.begin_pan(e.position) {
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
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
                .on_mouse_up(MouseButton::Left, cx.listener(move |this, e: &gpui::MouseUpEvent, _, cx| {
                    if crate::takeover::handle_viewer_mouse_up(uid, e, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if this.annotations.on_mouse_up(uid, cx) {
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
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
                .on_scroll(cx.listener(move |this, e: &gpui::ScrollEvent, _, cx| {
                    if crate::takeover::handle_viewer_wheel(uid, e, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if kbm_engaged_now || !has_picture || preview_paused {
                        return;
                    }
                    if this.zoom.on_wheel(e, bounds_for_scroll.get(), picture_size, cx.reduce_motion()) {
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .on_mouse_move(cx.listener(move |this, e: &MouseMoveEvent, window, cx| {
                    crate::takeover::handle_viewer_mouse_move(uid, bounds_for_move.get(), stream_w, stream_h, e, cx);
                    if this.annotations.is_dragging() {
                        // Handled window-wide at Capture phase by `ann_drag_guard`.
                        return;
                    }
                    let suppressed = kbm_engaged_now || annotate_active || this.zoom.is_dragging() || preview_paused || !has_picture;
                    if this.plugin_hover.update_pointer(
                        e.position,
                        bounds_for_plugin.get(),
                        picture_size,
                        &this.zoom,
                        suppressed,
                        &model_for_plugin,
                        cx,
                    ) {
                        cx.notify();
                    }
                    let win_hovered = window.is_window_hovered();
                    this.window_hovered = win_hovered;
                    if win_hovered {
                        this.poke(cx);
                    }
                }))
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if !*hovered {
                        if this.plugin_hover.clear() {
                            cx.notify();
                        }
                        this.hide(cx)
                    }
                }))
                .children(decibell_shell::probes::probe("call-video"))
                .children(crate::takeover::window_mouse_up_guard(uid, kbm_engaged_now))
                .children(ann_drag_guard)
                .children(drag_guard)
                .child(crate::takeover::cursor_clip_guard(
                    self.cursor_clip_active.clone(),
                    want_cursor_clip,
                    stream_w,
                    stream_h,
                ))
                .child(video_content)
                .children(annotation_layer)
                .when(preview_paused, |this| this.child(scrim::preview_paused(false, cx)))
                .when(!preview_paused && stalled, |this| this.child(scrim::reconnecting(cx)))
                .children(takeover_chip)
                .children(minimap)
                .children(annotation_toolbar)
                .children((!kbm_engaged_now && !dragging_zoom && !preview_paused && has_picture)
                    .then(|| crate::plugin_overlay::render_tooltip_card(&self.plugin_hover, viewport, cx))
                    .flatten())
                .children((!kbm_engaged_now && !preview_paused)
                    .then(|| crate::plugin_overlay::render_inspector_drawer(&model, 12., call_bottom_inset, cx))
                    .flatten())
                .children(stats)
                .when(has_plugin_pills, |this| {
                    this.child(
                        div()
                            .absolute()
                            .left_3()
                            .top_3()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .opacity(t)
                            .when(t == 0., |this| this.invisible())
                            .children(plugin_pills),
                    )
                })
                .child(
                    div()
                        .id("call-video-controls")
                        .absolute()
                        .right_3()
                        .top_3()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                            this.set_controls_hovered(*hovered, window.is_window_hovered(), cx);
                        }))
                        .opacity(t)
                        .when(t == 0., |this| this.invisible())
                        .when(fullscreen, |this| this.child(div().mr_1p5().child(Label::new("Esc to exit").size(11.).color(white(0.5)))))
                        .children(quality_capsule)
                        .children(takeover_btn)
                        .children(status_on_video)
                        .child(overlay_button("call-stats", "Stream stats", IconName::StageStats, self.stats, cx, {
                            let me = me_entity.clone();
                            move |_, cx| {
                                let _ = me.update(cx, |s, cx| s.toggle_stats(cx));
                            }
                        }))
                        .when(!fullscreen, |this| {
                            this.child(overlay_button(
                                "call-theater",
                                if theater { "Exit theater" } else { "Theater" },
                                if theater { IconName::StageCollapse } else { IconName::CallTheater },
                                theater,
                                cx,
                                move |_, cx| toggle_theater(peer, cx),
                            ))
                        })
                        .child(overlay_button(
                            "call-fullscreen",
                            if fullscreen { "Exit fullscreen" } else { "Fullscreen" },
                            if fullscreen { IconName::StageCollapse } else { IconName::StageExpand },
                            false,
                            cx,
                            move |_, cx| {
                                let model = Model::global(cx).clone();
                                model.live.voice.watching.update(cx, |w, cx| w.set_fullscreen(!fullscreen, cx));
                            },
                        ))
                        .child(overlay_button(
                            "call-close-stream",
                            if own { "Close preview" } else { "Stop watching" },
                            IconName::StageClose,
                            false,
                            cx,
                            move |_, cx| {
                                let model = Model::global(cx).clone();
                                if model.live.voice.watching.read(cx).fullscreen {
                                    model.live.voice.watching.update(cx, |w, cx| w.set_fullscreen(false, cx));
                                }
                                actions::calls::unwatch_call_stream(uid, cx);
                            },
                        )),
                )
                .child(div().absolute().left_0().right_0().bottom_4().flex().justify_center().opacity(t).when(t == 0., |this| this.invisible()).child(docked))
                .children(chips)
                .into_any_element()
        } else {
            crate::takeover::sync_cursor_clip(&self.cursor_clip_active, None, window);
            crate::takeover::sync_pointer_lock(&mut self.pointer_lock_active, false, window);
            self.takeover_was_engaged = false;
            let tiles_cell = self.tiles_size.clone();
            let this = cx.entity().downgrade();
            let tiles_measure = canvas(
                move |bounds, window, cx| {
                    let size = ((f32::from(bounds.size.width) - 48.).max(0.), (f32::from(bounds.size.height) - 4. - 80.).max(0.));
                    if tiles_cell.get() != size {
                        tiles_cell.set(size);
                        let this = this.clone();
                        window.defer(cx, move |_, cx| {
                            let _ = this.update(cx, |s, cx| s.sync(cx));
                        });
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full();
            let tile_w = self.tiles.first().map(|(_, t)| t.read(cx).width()).unwrap_or(0.);
            let tile_h = tile_height(tile_w);
            let n = self.tiles.len() + self.streams.len();
            let (w, h) = self.tiles_size.get();
            let best = fit_grid(n.max(1), w, h, TILE_GAP, MAX_TILE_W);
            let row_w = ((w - TILE_GAP * (n as f32 - 1.)) / n.max(1) as f32).min(h * TILE_ASPECT).min(MAX_TILE_W).floor();
            let cols = if row_w >= best.tile_w * ROW_PREFERENCE { n } else { best.cols };
            let theme = cx.theme();
            let mut children: Vec<AnyElement> = Vec::new();
            for (uid, tile) in &self.tiles {
                let waiting = *uid != me && !live;
                let radius = theme.radius_lg;
                children.push(
                    div()
                        .relative()
                        .flex_none()
                        .w(px(tile_w))
                        .h(px(tile_h))
                        .child(div().size_full().when(waiting, |this| this.opacity(0.55)).child(tile.clone().cached(StyleRefinement::default().w(px(tile_w)).h(px(tile_h)))))
                        .when(waiting && tile_w > 0., |this| {
                            this.child(div().absolute().inset_0().child(breathing_ring(tile_w, tile_h, f32::from(radius), 2., theme.color_accent, cx)))
                        })
                        .into_any_element(),
                );
            }
            for (_, tile) in &self.streams {
                children.push(tile.clone().cached(StyleRefinement::default().w(px(tile_w)).h(px(tile_h))).into_any_element());
            }
            let docked = dock(false, None, cx);
            let bar = call_bar(peer, live, theater, status, ringing_acked, &duration, latency, path, verified, error, &peer_name, cx);
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(bar)
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .px_6()
                        .pb_20()
                        .pt_1()
                        .child(tiles_measure)
                        .when(tile_w > 0., |this| {
                            this.child(div().size_full().flex().items_center().justify_center().child(crate::pane::rows(children, cols)))
                        }),
                )
                .child(div().absolute().left_0().right_0().bottom_4().flex().justify_center().child(docked))
                .into_any_element()
        };

        // The compact stage's bottom edge: drag to resize, double click resets.
        let handle = compact.then(|| {
            let resizing = self.resizing.is_some();
            div()
                .id("call-resize")
                .group("call-resize")
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(-4.))
                .h(px(10.))
                .flex()
                .items_center()
                .justify_center()
                .cursor(gpui::CursorStyle::ResizeUpDown)
                .tooltip(title_tooltip("Drag to resize · double-click to reset"))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                        if e.click_count == 2 {
                            let default = match mode {
                                CallStageMode::Stream => CALL_STAGE_STREAM_DEFAULT,
                                CallStageMode::Voice => CALL_STAGE_VOICE_DEFAULT,
                            } as f32;
                            let model = Model::global(cx).clone();
                            model.layout.update(cx, |l, cx| l.set_call_stage_height(mode, default, cx));
                            return;
                        }
                        // From the height drawn (shorter than the one asked for when the chat
                        // needed the room).
                        let drawn = this.drawn_height.get().max(CALL_STAGE_MIN as f32);
                        this.resizing = Some((f32::from(e.position.y), drawn, drawn));
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .h_1()
                        .w_12()
                        .rounded_full()
                        .bg(if resizing { c_accent } else { c_border })
                        .group_hover("call-resize", move |s| s.bg(c_accent.opacity(0.7))),
                )
        });
        let track = self.resizing.map(|_| {
            let this = cx.entity().downgrade();
            canvas(|_, _, _| {}, move |_, _, window, _| {
                let a = this.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let _ = a.update(cx, |s, cx| {
                        if let Some((start_y, start_h, asked)) = s.resizing {
                            // The layout drew less than was asked: that is the most the chat
                            // leaves (`maxStageHeight`), and the drag stops there.
                            let drawn = s.drawn_height.get();
                            let max = if drawn + 0.5 < asked { drawn } else { CALL_STAGE_MAX as f32 };
                            let h = (start_h + f32::from(e.position.y) - start_y).clamp(CALL_STAGE_MIN as f32, max.max(CALL_STAGE_MIN as f32));
                            s.resizing = Some((start_y, start_h, h));
                            cx.notify();
                        }
                    });
                });
                let b = this.clone();
                window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let _ = b.update(cx, |s, cx| {
                        if let Some((_, _, h)) = s.resizing.take() {
                            // What is drawn is what is kept.
                            let h = h.min(s.drawn_height.get().max(CALL_STAGE_MIN as f32));
                            let model = Model::global(cx).clone();
                            model.layout.update(cx, |l, cx| l.set_call_stage_height(mode, h, cx));
                            cx.notify();
                        }
                    });
                });
            })
            .absolute()
            .size_0()
        });

        let takeover_banner = (!fullscreen).then(|| crate::takeover::host_banner(cx)).flatten();
        let root = div()
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .bg(if fullscreen { black(1.) } else { c_bg_dark })
            .when(!fullscreen, |this| this.border_b_1().border_color(c_border))
            .map(|this| {
                if fullscreen {
                    this.h_full()
                } else if compact {
                    this.flex_shrink(1.).h(px(height)).min_h(px(CALL_STAGE_MIN as f32))
                } else {
                    this.flex_1().min_h_0()
                }
            })
            .child(measure)
            .children(takeover_banner)
            .child(body)
            .children(handle)
            .children(track);
        if fullscreen {
            let bounds = decibell_ui::visible_window_bounds(window, cx);
            return decibell_ui::layer(
                1,
                anchored()
                    .position(bounds.origin)
                    .child(div().w(bounds.size.width).h(bounds.size.height).flex().flex_col().occlude().child(root)),
            )
            .into_any_element();
        }
        root.into_any_element()
    }
}

fn toggle_theater(peer: Uid, cx: &mut App) {
    let model = Model::global(cx).clone();
    let on = !model.live.calls.read(cx).theater;
    let baseline = model.dm.list.read(cx).slice(peer).map(|s| s.read(cx).rows().len()).unwrap_or(0);
    model.live.calls.update(cx, |c, cx| c.set_theater(on, baseline, cx));
}

/// The call bar (`CallBar`): state and duration, the verification lock, the engine's error, the
/// ping and path, the theater toggle.
#[allow(clippy::too_many_arguments)]
fn call_bar(
    peer: Uid,
    live: bool,
    theater: bool,
    status: CallStatus,
    ringing_acked: bool,
    duration: &str,
    latency: Option<u32>,
    path: Option<CallPath>,
    verified: Option<bool>,
    error: Option<SharedString>,
    peer_name: &str,
    cx: &mut Context<CallStage>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let meta = theme.scaled.text_meta;
    let pending = if status == CallStatus::Outgoing { if ringing_acked { "Ringing…" } else { "Calling…" } } else { "Connecting…" };
    let state_dot: AnyElement = if live {
        div().size_2().rounded_full().bg(theme.color_success).into_any_element()
    } else {
        breathing_ring(8., 8., 4., 4., theme.color_accent, cx)
    };
    let status_el = div()
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .child(state_dot)
        .child(Label::new(if live { "Voice call" } else { pending }).font(FontRole::Meta).size(meta).weight(500.).color(theme.color_text_secondary))
        .when(live, |this| {
            this.child(div().h(px(14.)).w(px(1.)).bg(theme.color_border_divider))
                .child(Label::new(SharedString::from(duration.to_string())).font(FontRole::Meta).size(meta).weight(500.).color(theme.color_text_muted))
        });
    let lock = verified.filter(|_| live).map(|v| {
        let (bg, fg) = if v { (theme.color_success.opacity(0.15), theme.color_success) } else { (theme.color_text_muted.opacity(0.15), theme.color_text_muted) };
        div()
            .id("call-verified")
            .flex()
            .flex_none()
            .h(px(22.))
            .items_center()
            .gap_1p5()
            .rounded(theme.radius_sm)
            .bg(bg)
            .px_2()
            .tooltip(title_tooltip(verified_title(v, peer_name)))
            .child(Icon::new(IconName::ChatLock).size(px(11.)).color(fg))
            .child(Label::new(if v { "Verified" } else { "Not verified" }).font(FontRole::Meta).size(theme.scaled.text_micro).weight(500.).color(fg))
    });
    let error_el = error.filter(|_| live).map(|e| {
        div()
            .min_w_0()
            .rounded(theme.radius_sm)
            .bg(theme.color_error.opacity(0.15))
            .px_2()
            .py_0p5()
            .child(Label::new(e).font(FontRole::Meta).size(theme.scaled.text_micro).color(theme.color_error).truncate())
    });
    let path_label = match path {
        Some(CallPath::Host) => Some(("LAN", "Connected over your local network")),
        Some(CallPath::Srflx) => Some(("Direct", "Connected directly, peer to peer")),
        _ => None,
    };
    let stats = (live && (latency.is_some() || path_label.is_some())).then(|| {
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .when_some(latency, |this, ms| {
                let tone = latency_tone(ms, cx);
                this.child(
                    div()
                        .id("call-latency")
                        .flex()
                        .h_7()
                        .items_center()
                        .gap_1p5()
                        .px_1p5()
                        .tooltip(title_tooltip("Voice latency"))
                        .child(Icon::new(IconName::StageSignal).size(px(13.)).color(tone))
                        .child(Label::new(SharedString::from(format!("{ms} ms"))).font(FontRole::Meta).size(meta).color(tone)),
                )
            })
            .when(latency.is_some() && path_label.is_some(), |this| this.child(div().h_4().w(px(1.)).bg(theme.color_border_divider)))
            .when_some(path_label, |this, (label, title)| {
                this.child(
                    div()
                        .id("call-path")
                        .flex()
                        .h_7()
                        .items_center()
                        .px_1p5()
                        .tooltip(title_tooltip(title))
                        .child(Label::new(label).font(FontRole::Meta).size(meta).color(theme.color_text_muted)),
                )
            })
    });
    let theater_button = live.then(|| {
        let (bg, fg) = if theater { (theme.color_accent_soft, theme.color_accent) } else { (gpui::transparent_black(), theme.color_text_muted) };
        div()
            .id("call-bar-theater")
            .group("call-bar-theater")
            .flex()
            .flex_none()
            .size_7()
            .items_center()
            .justify_center()
            .rounded(theme.radius_sm)
            .bg(bg)
            .when(!theater, |this| this.hover(|s| s.bg(theme.color_surface_hover)))
            .cursor_pointer()
            .tooltip(title_tooltip(if theater { "Exit theater (Esc)" } else { "Theater" }))
            .on_click(move |_: &ClickEvent, _, cx| toggle_theater(peer, cx))
            .child(
                Icon::new(if theater { IconName::StageCollapse } else { IconName::CallTheater })
                    .size(px(15.))
                    .color(fg)
                    .group_hover("call-bar-theater", if theater { fg } else { theme.color_text_secondary }),
            )
    });
    div()
        .flex()
        .flex_none()
        .h_11()
        .items_center()
        .gap_2p5()
        .px_4()
        .child(status_el)
        .children(lock)
        .children(error_el)
        .child(div().flex_1())
        .children(stats)
        .children(theater_button)
}

/// One side of the call over the video (`PeerChip`): avatar with the speaking ring, name, mute /
/// deafen; right click opens the user menu.
fn peer_chip(uid: Uid, local: bool, cx: &mut Context<CallStage>) -> impl IntoElement + use<> {
    let model = Model::global(cx).clone();
    let speaking = model.live.voice.speaking.read(cx).is_speaking(uid);
    let p = model.live.voice.participants.read(cx).list().iter().find(|p| p.uid == uid).cloned();
    let (self_muted, self_deafened) = {
        let s = model.live.voice.session.read(cx);
        (s.muted, s.deafened)
    };
    let name = user_name(uid, &p.as_ref().map(|p| p.name.clone()).unwrap_or_else(|| "Unknown user".into()), cx);
    let muted = if local { self_muted } else { p.as_ref().is_some_and(|p| p.state.muted) };
    let deafened = if local { self_deafened } else { p.as_ref().is_some_and(|p| p.state.deafened) };
    let theme = cx.theme();
    let error = theme.color_error;
    scrim::scrim_lg(cx)
        .id(("peer-chip", uid as u64))
        .pl_1()
        .when(speaking, |this| this.border_color(on_video_green().opacity(0.55)))
        .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| decibell_common::open_user_menu(uid, e.position, None, cx))
        .child(UserAvatar::new(uid, name.clone(), 20.))
        .child(scrim::scrim_text(name, if speaking { theme.color_text_bright } else { theme.color_text_primary }, cx))
        .when(deafened, |this| this.child(Icon::new(IconName::StageHeadphonesOff).size(px(13.)).stroke_width(2.0).color(error)))
        .when(!deafened && muted, |this| this.child(Icon::new(IconName::StageMicOff).size(px(13.)).stroke_width(2.0).color(error)))
}

// ── a stand-in host (screens and self-tests only) ────────────────────────────────────────

/// The DM pane's stand-in where no DM pane is registered (this crate's screens and self-tests):
/// the call stage over the conversation's place. The real host is the DM pane, which shows the
/// view registered for `Slot::DmCallStage` above its message list.
struct DmStandIn {
    stage: Option<gpui::AnyView>,
}

impl Render for DmStandIn {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let theater = Model::global(cx).live.calls.read(cx).theater;
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.color_bg_primary)
            .children(self.stage.clone())
            .when(!theater, |this| {
                this.child(
                    div().flex_1().flex().items_center().justify_center().child(
                        Label::new("Conversation").font(FontRole::Display).size(13.).weight(500.).color(theme.color_text_muted),
                    ),
                )
            })
    }
}

/// Host the call stage in a stand-in DM pane when no DM pane is registered.
pub fn host_stage_in_dm_stand_in(cx: &mut App) {
    if decibell_shell::is_registered(cx, decibell_shell::Slot::Dm) {
        return;
    }
    decibell_shell::register_pane(cx, decibell_shell::Slot::Dm, |window, cx| {
        let stage = decibell_shell::build_slot(decibell_shell::Slot::DmCallStage, window, cx);
        cx.new(|_| DmStandIn { stage }).into()
    });
}

fn call_overlay_visible(overlay: bool, window_hovered: bool, dock_hovered: bool, controls_hovered: bool) -> bool {
    overlay || (window_hovered && (dock_hovered || controls_hovered))
}

#[cfg(test)]
mod tests {
    use super::call_overlay_visible;

    #[test]
    fn dm_call_overlay_stays_visible_while_hovering_occluding_dock_or_controls() {
        // Moving from `#call-video` onto the occluding `#call-dock-video` triggers
        // `#call-video`'s `on_hover(false)` (`overlay = false`) while `dock_hovered = true`.
        assert!(call_overlay_visible(false, true, true, false));
        assert!(call_overlay_visible(false, true, false, true));
        // Leaving the video and dock (or leaving the window) hides the overlay cleanly.
        assert!(!call_overlay_visible(false, true, false, false));
        assert!(!call_overlay_visible(false, false, true, false));
        assert!(!call_overlay_visible(false, false, false, true));
        // Active pointer movement over the video shows the overlay.
        assert!(call_overlay_visible(true, true, false, false));
    }
}
