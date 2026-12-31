//! The community voice view:
//!
//! ```text
//!   alone    → our tile, large, with an invite / share prompt
//!   grid     → streams first (with one tile always reserved for people), then participants, all
//!              equal-sized 16:9 tiles best-fit to the stage; streams past the rest collapse into
//!              "+N streams" (watched streams keep tiles first), people past their room collapse
//!              into "+N more" and hidden speakers swap into view
//!   focused  → the watched stream covers the stage with only the bottom dock remaining
//! ```
//!
//! The dock floats over the bottom of every mode except window fullscreen. The pane computes its
//! layout when what it shows changes (the stores' observers, a new size), never in `render`; the
//! tiles are cached views it pushes their data to.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::cell::Cell;
use std::time::{Duration, Instant};

use decibell_common::{NicknameWatch, UserAvatar, Watch, user_name};
use decibell_model::live::voice::codecs::can_watch;
use decibell_model::live::voice::gain;
use decibell_model::live::voice::session::{Participant, VoiceE2ee, VoiceE2eePhase};
use decibell_model::live::voice::speaking::SpeakingChanged;
use decibell_model::live::voice::streams::StreamInfo;
use decibell_model::stores::layout::LayoutEvent;
use decibell_model::stores::overlays::modal;
use decibell_model::stores::permissions::perm;
use decibell_model::{ChannelId, Model, ServerId, Uid};
use decibell_ui::motion::{self, CubicBezier, Transition};
use decibell_ui::{
    ActiveTheme as _, FontRole, Icon, IconName, Label, ScrollArea, ScrollHandle, ScrollStrip, StripHandle, title_tooltip,
};
use decibell_video::{Fit, VideoView, Viewer};
use gpui::{
    AnyElement, App, AppContext as _, Bounds, ClickEvent, ClipboardItem, Context, Entity, IntoElement, Pixels, Render,
    SharedString, StyleRefinement, Subscription, Task, Window, anchored, canvas, div, linear_color_stop,
    linear_gradient, point, prelude::*, px, size, transparent_black,
};

use crate::dock::{Dock, HeaderStats, SLOT_TRANSITION, Tone, dock_button, dock_divider};
use crate::focus::FocusView;
use crate::layout::{self, FocusTarget, Mode, Stage, StripItem, TILE_GAP};
use crate::people::{People, PeopleHost, TileContext};
use crate::scrim::black;
use crate::state::VoiceUi;
use crate::tiles::{
    FocusedPersonView, HiddenStreamData, OtherFreqData, OtherFreqPeer, OtherFreqTile, ParticipantTile, PersonData,
    StreamData, StreamOverflowData, StreamOverflowTile, StreamTile,
};
use crate::volume::VolumeControl;

/// Padding of the stage's scroll box inside the safe header/dock zone: the measured content box is inside it.
const PAD_X: f32 = 24.;
const PAD_TOP: f32 = 12.;
const PAD_BOTTOM: f32 = 12.;
/// Reserved vertical zone for the top channel header (`h = 56 px`) so tiles never enter it.
const HEADER_SAFE_TOP: f32 = 56.;
/// Reserved vertical zone for the bottom buttons island (`16 px` bottom margin + `54 px` dock + `12 px` gap).
const DOCK_SAFE_BOTTOM: f32 = 82.;
/// Vertical gap between the focused tile area and the bottom mini-tiles strip.
const STRIP_TOP_GAP: f32 = 10.;
/// Smooth slide + resize curve when hiding or showing the focused bottom mini-tiles strip.
const STRIP_TRANSITION: Transition = Transition::new(260, CubicBezier::new(0.22, 1.0, 0.36, 1.0));

/// Slide + fade curve for the floating top header and bottom control dock on hover.
const CHROME_TRANSITION: Transition = Transition::new(220, CubicBezier::new(0.16, 1.0, 0.3, 1.0));
/// Horizontal inset (`left_4` / `right_4`) of the floating bottom dock bar.
const DOCK_BAR_INSET: f32 = 16.;
/// Hard minimum gap between the main voice dock and the right utility island (matches `gap_3`).
const DOCK_MIN_GAP: f32 = 12.;
/// Breathing room threshold at which the main dock glides left so it never crowds the utility island.
const DOCK_SHIFT_GAP: f32 = 16.;
/// Extra width required before gliding back to center, preventing flicker near the breakpoint.
const DOCK_SHIFT_HYSTERESIS: f32 = 24.;
/// Smooth horizontal glide when the main dock shifts left to clear the utility island and back.
const DOCK_ALIGN_TRANSITION: Transition = Transition::new(300, CubicBezier::new(0.22, 1.0, 0.36, 1.0));
/// Smooth shrink animation when unfocusing a stream back into the grid.
const UNFOCUS_DURATION: Duration = Duration::from_millis(260);
const UNFOCUS_EASE: CubicBezier = CubicBezier::new(0.22, 1.0, 0.36, 1.0);
/// Smooth fade + gentle shrink/drift when a participant leaves the voice channel.
const LEAVE_TILE_DURATION: Duration = Duration::from_millis(240);
const LEAVE_TILE_EASE: CubicBezier = CubicBezier::new(0.4, 0.0, 0.2, 1.0);

/// Animates an unfocused stream smoothly from its focused stage bounds back into its grid tile.
struct UnfocusAnim {
    uid: Uid,
    viewer: Viewer,
    from: Bounds<Pixels>,
    started: Option<Instant>,
}

/// Snapshot of a participant tile that just left the voice channel, animating out at its old bounds.
struct LeavingTile {
    uid: Uid,
    data: PersonData,
    bounds: Bounds<Pixels>,
    started: Instant,
}

/// What the pane draws, computed by [`VoicePane::relayout`].
#[derive(Clone, PartialEq)]
struct Shown {
    stage: Stage,
    people: Vec<Uid>,
    has_other_freq: bool,
    streams: Vec<Uid>,
    hidden_streams: Vec<Uid>,
    channel_name: SharedString,
    focused: Option<FocusTarget>,
    show_strip: bool,
    strip: Vec<StripItem>,
    fullscreen: bool,
    can_stream: bool,
    can_invite: bool,
    server_name: SharedString,
    alone: Option<Uid>,
    e2ee: Option<VoiceE2ee>,
    connected: bool,
}

pub struct VoicePane {
    /// The stage's content box as last laid out (width, height); shared with the canvas that
    /// measures it.
    measured: Rc<Cell<(f32, f32)>>,
    /// Window-space origin of `#voice-pane`, so in-tree unfocus animations align pixel-exact
    /// beneath the floating header and bottom control dock.
    pane_origin: Rc<Cell<Option<gpui::Point<Pixels>>>>,
    /// Last laid-out width of `#voice-pane` (measured across all modes, including focused streams,
    /// so the bottom dock shifts left gracefully when narrow and returns to center when wide).
    pane_width: Rc<Cell<f32>>,
    /// Whether the main bottom dock is currently left-aligned to avoid colliding with the right
    /// utility island (updated with hysteresis once `pane_width` has been measured).
    dock_align_left: bool,
    dock_align_seeded: bool,
    /// Last laid-out window bounds of the stage `body` area (seeded into newly mounted `FocusView`
    /// instances so tile-focus zoom starts immediately with zero flash).
    body_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Last laid-out outer size of the focused `[main + strip]` container (stationary during strip
    /// hide/show animations, used to compute exact same-frame `focused_main_size`).
    focused_outer_size: Rc<Cell<(f32, f32)>>,
    /// Shared same-frame size of the focused main area pushed before child render so `FocusView`
    /// and `FocusedPersonView` resize in zero-lag lockstep with the strip animation.
    focused_main_size: Rc<Cell<Option<(f32, f32)>>>,
    /// Last `focused_main_size` pushed during `render`, used to bypass `.cached(...)` on frames
    /// where the focused main area resized so the child view re-renders on the exact same frame.
    last_pushed_main_size: Option<(f32, f32)>,
    /// True while the bottom mini-tiles strip is animating out after being hidden, so strip tiles
    /// stay visible during the 260 ms slide/fade-out and are dropped once `strip_t == 0`.
    strip_closing: bool,
    size: (f32, f32),
    shown: Shown,
    people: People,
    other_freq_tile: Option<Entity<OtherFreqTile>>,
    stream_tiles: HashMap<Uid, Entity<StreamTile>>,
    stream_overflow: Option<Entity<StreamOverflowTile>>,
    stats: Entity<HeaderStats>,
    dock: Entity<Dock>,
    focus: Option<Entity<FocusView>>,
    focused_person_view: Option<Entity<FocusedPersonView>>,
    strip_people: HashMap<Uid, Entity<ParticipantTile>>,
    strip_streams: HashMap<Uid, Entity<StreamTile>>,
    strip_scroll: StripHandle,
    scroll: ScrollHandle,
    channels: Option<(ServerId, Subscription)>,
    /// The focused stream owner's nickname in the session's community (the header).
    nickname: NicknameWatch,
    /// The header's MLS badge: a tab stop while it copies the privacy code (audit 2, C-41).
    e2ee_focus: gpui::FocusHandle,
    /// Pointer hover state over the voice view, header, and bottom islands (drives auto-hiding chrome).
    pane_hovered: bool,
    header_hovered: bool,
    dock_hovered: bool,
    utility_dock_hovered: bool,
    /// Last observed `window.is_window_hovered()`, so leaving the window to another monitor
    /// hides fullscreen/windowed chrome immediately instead of waiting for the idle timer.
    window_hovered: bool,
    /// Fullscreen auto-hide chrome visibility & 2.5 s idle timer (active only while in fullscreen).
    fs_chrome_awake: bool,
    fs_hide_timer: Option<Task<()>>,
    /// Active shrink animation when returning from a focused stream back to the grid.
    unfocus: Option<UnfocusAnim>,
    /// Connected `(server, channel)` as of the last relayout (switching channels skips leave ghosts).
    connected_channel: Option<(ServerId, ChannelId)>,
    /// Recently departed participant tiles fading/shrinking out at their last measured bounds.
    leaving_tiles: Vec<LeavingTile>,
    _subs: Vec<Subscription>,
    _watch: Watch,
}

impl PeopleHost for VoicePane {
    fn people(&mut self) -> &mut People {
        &mut self.people
    }

    fn relayout(&mut self, cx: &mut Context<Self>) {
        VoicePane::relayout(self, cx);
    }
}

impl VoicePane {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let voice = model.live.voice.clone();
        let voice_ui = VoiceUi::global(cx);
        // Every one of these changes the layout: recompute (which notifies when it moved).
        let subs = vec![
            cx.observe(&voice.session, |this, _, cx| this.relayout(cx)),
            cx.observe(&voice.participants, |this, _, cx| this.relayout(cx)),
            cx.observe(&voice.streams, |this, _, cx| this.relayout(cx)),
            cx.observe(&voice.watching, |this, _, cx| this.relayout(cx)),
            cx.observe(&voice.codecs, |this, _, cx| this.relayout(cx)),
            cx.observe(&voice.takeover, |_, _, cx| cx.notify()),
            cx.observe(&voice_ui, |this, ui, cx| {
                let ui_person = ui.read(cx).focused_person;
                if ui_person != this.shown.focused.and_then(FocusTarget::person_uid) {
                    this.relayout(cx);
                } else {
                    cx.notify();
                }
            }),
            cx.subscribe(&model.layout, |this, _, e: &LayoutEvent, cx| {
                if *e == LayoutEvent::Panels {
                    this.relayout(cx);
                }
            }),
            cx.observe(&model.settings, |this, _, cx| this.relayout(cx)),
            cx.observe(&model.nav, |this, _, cx| this.relayout(cx)),
            cx.subscribe(&voice.speaking, |this, _, e: &SpeakingChanged, cx| {
                this.people.speaking(e.uid, e.speaking, cx);
                if this.shown.focused.is_some()
                    && this.shown.show_strip
                    && layout::focus_strip_overflows(this.shown.strip.len(), this.pane_width.get())
                {
                    this.relayout(cx);
                }
            }),
        ];
        // The header names the focused stream's or focused participant's owner.
        let mut watch = Watch::new();
        watch.people(cx, |this: &VoicePane, uid| this.shown.focused.map(FocusTarget::uid) == Some(uid));
        let stats = cx.new(HeaderStats::new);
        let pane_weak = cx.weak_entity();
        let dock = cx.new(|cx| {
            Dock::new(false, cx).with_on_hover(move |hovered, win_hovered, cx| {
                let _ = pane_weak.update(cx, |this, cx| this.set_dock_hovered(hovered, win_hovered, cx));
            })
        });
        // Posters are kept while the voice view shows; also clear voice-view fullscreen if this
        // pane unmounts while not in a DM call so the window can never stay stuck in fullscreen.
        cx.defer(decibell_model::actions::voice::retain_thumbnails);
        cx.on_release(|_, cx| {
            decibell_model::actions::voice::release_thumbnails(cx);
            if let Some(model) = cx.try_global::<Model>().cloned()
                && model.live.voice.session.read(cx).call_peer.is_none()
                && model.live.voice.watching.read(cx).fullscreen
            {
                cx.defer(move |cx| crate::focus::set_fullscreen(false, cx));
            }
        })
        .detach();
        crate::codecs::ensure_caps(cx);
        let mut pane = Self {
            _subs: subs,
            measured: Rc::new(Cell::new((0., 0.))),
            pane_origin: Rc::new(Cell::new(None)),
            pane_width: Rc::new(Cell::new(0.)),
            dock_align_left: false,
            dock_align_seeded: false,
            body_bounds: Rc::new(Cell::new(None)),
            focused_outer_size: Rc::new(Cell::new((0., 0.))),
            focused_main_size: Rc::new(Cell::new(None)),
            last_pushed_main_size: None,
            strip_closing: false,
            size: (0., 0.),
            shown: Shown {
                stage: layout::stage(0, 0, 0., 0.),
                people: Vec::new(),
                has_other_freq: false,
                streams: Vec::new(),
                hidden_streams: Vec::new(),
                channel_name: "Voice".into(),
                focused: None,
                show_strip: true,
                strip: Vec::new(),
                fullscreen: false,
                can_stream: false,
                can_invite: false,
                server_name: "the server".into(),
                alone: None,
                e2ee: None,
                connected: false,
            },
            people: People::new(),
            other_freq_tile: None,
            stream_tiles: HashMap::new(),
            stream_overflow: None,
            stats,
            dock,
            focus: None,
            focused_person_view: None,
            strip_people: HashMap::new(),
            strip_streams: HashMap::new(),
            strip_scroll: StripHandle::new(),
            scroll: ScrollHandle::new(),
            channels: None,
            nickname: NicknameWatch::default(),
            e2ee_focus: {
                let focus = cx.focus_handle().tab_index(0).tab_stop(true);
                if decibell_shell::probes::enabled() {
                    E2EE_FOCUS.with(|f| *f.borrow_mut() = Some(focus.clone()));
                }
                focus
            },
            pane_hovered: false,
            header_hovered: false,
            dock_hovered: false,
            utility_dock_hovered: false,
            window_hovered: false,
            fs_chrome_awake: false,
            fs_hide_timer: None,
            unfocus: None,
            connected_channel: None,
            leaving_tiles: Vec::new(),
            _watch: watch,
        };
        pane.relayout(cx);
        pane
    }

    /// Recompute what the stage shows and push it to the tiles (each redraws only if its data
    /// changed); notify when the pane's own layout moved.
    pub fn relayout(&mut self, cx: &mut Context<Self>) {
        let model = Model::global(cx).clone();
        let voice = model.live.voice.clone();
        let me = model.auth.read(cx).uid;
        let (connected, self_muted, self_deafened, e2ee, my_frequency) = {
            let s = voice.session.read(cx);
            (s.connected(), s.muted, s.deafened, s.e2ee.clone(), s.frequency)
        };
        self.follow_channels(connected.as_ref().map(|k| k.0), cx);
        let all_participants: Vec<Participant> = voice.participants.read(cx).list().to_vec();
        let mut participants: Vec<Participant> = Vec::with_capacity(all_participants.len());
        let mut other_freq_peers: Vec<OtherFreqPeer> = Vec::new();
        for p in &all_participants {
            if p.uid == me || p.state.frequency == my_frequency {
                participants.push(p.clone());
            } else {
                other_freq_peers.push(OtherFreqPeer {
                    uid: p.uid,
                    name: p.name.clone(),
                    frequency: p.state.frequency,
                });
            }
        }
        other_freq_peers.sort_by_key(|p| (p.frequency, p.uid));
        let has_other_freq = !other_freq_peers.is_empty();
        let streams: Vec<StreamInfo> = voice.streams.read(cx).session(connected.as_ref(), false);
        let watching = voice.watching.read(cx).clone();
        let decode = voice.codecs.read(cx).decode.clone();
        let streamers: HashSet<Uid> = streams.iter().map(|s| s.owner_uid).collect();
        let mut pinned = streamers.clone();
        if me > 0 {
            pinned.insert(me);
        }
        let (channel_name, server_name, can_stream, can_invite) = match &connected {
            Some((server, channel)) => {
                let community = model.community(*server, cx);
                let name = community
                    .as_ref()
                    .and_then(|c| c.channels.read(cx).get(channel).map(|c| c.name.clone()))
                    .unwrap_or_else(|| "Voice".into());
                let server_name = model.servers.read(cx).get(*server).map(|s| s.name.clone()).unwrap_or_else(|| "the server".into());
                let can_stream = model.channel_permission(*server, channel, perm::STREAM, cx);
                let can_invite = (model.has_permission(*server, perm::CREATE_INVITE, cx)
                    || model.has_permission(*server, perm::MANAGE_INVITES, cx))
                    && model.nav.read(cx).active_server == Some(*server);
                (name, server_name, can_stream, can_invite)
            }
            None => ("Voice".into(), "the server".into(), false, false),
        };
        let (w, h) = self.size;
        let n = participants.len() + usize::from(has_other_freq);
        let stage = layout::stage(n, streams.len(), w, h);
        let tile_w = match stage.mode {
            Mode::Alone { tile_w } => tile_w,
            _ => stage.tile_w,
        };
        let tcx = TileContext {
            me,
            server: connected.as_ref().map(|k| k.0),
            channel_name: channel_name.clone(),
            participants: &participants,
            self_muted,
            self_deafened,
            streamers: &streamers,
            width: tile_w,
        };
        let focused_stream = watching.focused.filter(|u| streamers.contains(u));
        let same_channel = connected.is_some() && connected == self.connected_channel;
        let raw_focused_person = VoiceUi::try_global(cx).and_then(|ui| ui.read(cx).focused_person);
        let focused_person = if focused_stream.is_some() || !same_channel {
            None
        } else {
            raw_focused_person.filter(|uid| participants.iter().any(|p| p.uid == *uid))
        };
        if raw_focused_person.is_some() && focused_person.is_none() {
            cx.defer(|cx| {
                if let Some(ui) = VoiceUi::try_global(cx) {
                    ui.update(cx, |u, cx| u.set_focused_person(None, cx));
                }
            });
        }
        let focused: Option<FocusTarget> = focused_stream
            .map(FocusTarget::Stream)
            .or_else(|| focused_person.map(FocusTarget::Person));
        let show_strip = model.layout.read(cx).prefs().voice_focus_tiles;
        if !same_channel || focused.is_some() || cx.reduce_motion() {
            self.leaving_tiles.clear();
        } else {
            let current_uids: HashSet<Uid> = all_participants.iter().map(|p| p.uid).collect();
            self.leaving_tiles.retain(|t| !current_uids.contains(&t.uid));
            if self.shown.focused.is_none() {
                let now = Instant::now();
                for (&uid, tile) in &self.people.tiles {
                    if !current_uids.contains(&uid)
                        && !self.leaving_tiles.iter().any(|t| t.uid == uid)
                    {
                        let t = tile.read(cx);
                        let bounds = t.last_bounds();
                        if bounds.size.width >= px(1.) && bounds.size.height >= px(1.) {
                            self.leaving_tiles.push(LeavingTile {
                                uid,
                                data: t.data().clone(),
                                bounds,
                                started: now,
                            });
                        }
                    }
                }
            }
        }
        self.connected_channel = connected.clone();

        let people_slots = if has_other_freq && stage.slots >= 2 {
            stage.slots - 1
        } else {
            stage.slots
        };
        let placed = self.people.place(people_slots, pinned, &tcx, cx);
        if has_other_freq && focused.is_none() {
            let data = OtherFreqData {
                peers: other_freq_peers,
                width: tile_w,
                server: tcx.server,
                channel_name: channel_name.clone(),
            };
            match &self.other_freq_tile {
                Some(tile) => tile.update(cx, |t, cx| t.set(data, cx)),
                None => self.other_freq_tile = Some(cx.new(|cx| OtherFreqTile::new(data, cx))),
            }
        } else {
            self.other_freq_tile = None;
        }
        let alone = matches!(stage.mode, Mode::Alone { .. }).then(|| participants.first().map(|p| p.uid).unwrap_or(me));
        // Alone with nobody listed yet: our own tile stands in (the renderer's `roster[0] ?? ownUid`).
        if let Some(uid) = alone
            && !self.people.tiles.contains_key(&uid)
            && uid > 0
        {
            let name = model.auth.read(cx).username.clone().unwrap_or_default();
            let data = crate::tiles::PersonData {
                uid,
                name,
                server: tcx.server,
                local: uid == me,
                muted: self_muted,
                deafened: self_deafened,
                server_muted: false,
                server_deafened: false,
                suppressed: false,
                streaming: false,
                locally_muted: false,
                width: tile_w,
            };
            let tile = cx.new(|cx| crate::tiles::ParticipantTile::new(data, cx));
            self.people.tiles.insert(uid, tile);
        }

        // While a stream or participant is focused, the grid's stream tiles aren't drawn (a watched
        // tile would otherwise keep a hidden decoder); instead, watched/unwatched stream tiles for
        // the bottom strip are mounted in `self.strip_streams` ONLY while the strip is visible.
        let keep: HashSet<Uid> = watching.list().iter().copied().collect();
        let order: Vec<Uid> = streams.iter().map(|s| s.owner_uid).collect();
        let (visible_streams, hidden_streams) = layout::split_streams(&order, stage.stream_slots, &keep);
        let visible_set: HashSet<Uid> = visible_streams.iter().copied().collect();
        if focused.is_some() {
            self.stream_tiles.clear();
            self.stream_overflow = None;
        } else {
            for info in streams.iter().filter(|s| visible_set.contains(&s.owner_uid)) {
                let owner = info.owner_uid;
                let own = owner == me;
                let data = StreamData {
                    info: info.clone(),
                    server: tcx.server,
                    watching: watching.is_watching(owner),
                    own,
                    watching_others: watching.list().iter().any(|u| *u != owner && *u != me),
                    blocked: if own { None } else { can_watch(info, &decode).err() },
                    width: tile_w,
                    call: false,
                };
                match self.stream_tiles.get(&owner) {
                    Some(tile) => tile.update(cx, |t, cx| t.set(data, cx)),
                    None => {
                        let tile = cx.new(|cx| StreamTile::new(data, cx));
                        self.stream_tiles.insert(owner, tile);
                    }
                }
            }
            self.stream_tiles.retain(|uid, _| visible_set.contains(uid));
            if hidden_streams.is_empty() {
                self.stream_overflow = None;
            } else {
                let hidden_set: HashSet<Uid> = hidden_streams.iter().copied().collect();
                let rows: Vec<HiddenStreamData> = streams
                    .iter()
                    .filter(|s| hidden_set.contains(&s.owner_uid))
                    .map(|info| {
                        let owner = info.owner_uid;
                        let own = owner == me;
                        HiddenStreamData {
                            info: info.clone(),
                            watching: watching.is_watching(owner),
                            own,
                            watching_others: watching.list().iter().any(|u| *u != owner && *u != me),
                            blocked: if own { None } else { can_watch(info, &decode).err() },
                        }
                    })
                    .collect();
                let data = StreamOverflowData {
                    streams: rows,
                    width: tile_w,
                    server: tcx.server,
                    channel_name: channel_name.clone(),
                };
                match &self.stream_overflow {
                    Some(tile) => tile.update(cx, |t, cx| t.set(data, cx)),
                    None => self.stream_overflow = Some(cx.new(|cx| StreamOverflowTile::new(data, cx))),
                }
            }
        }

        // Focused-view bottom strip (ordered: watched streams, streams, speaking users when
        // overflowing, the rest) and focused normal participant card.
        let strip = match focused {
            Some(target) => {
                let participant_order: Vec<Uid> = participants.iter().map(|p| p.uid).collect();
                let strip_count = order.iter().filter(|&&u| target != FocusTarget::Stream(u)).count()
                    + participant_order.iter().filter(|&&u| target != FocusTarget::Person(u)).count();
                let prioritize_speakers = layout::focus_strip_overflows(strip_count, self.pane_width.get());
                let speaking_set: HashSet<Uid> = if prioritize_speakers {
                    let speaking_store = voice.speaking.read(cx);
                    participant_order
                        .iter()
                        .copied()
                        .filter(|&uid| speaking_store.is_speaking(uid))
                        .collect()
                } else {
                    HashSet::new()
                };
                layout::order_focus_strip(
                    target,
                    &order,
                    &keep,
                    &participant_order,
                    &speaking_set,
                    prioritize_speakers,
                )
            }
            None => Vec::new(),
        };
        let has_other_tiles = !strip.is_empty();
        // Keep strip tiles mounted for the 260 ms close animation when the user toggles the strip
        // off while focused; `finish_strip_close` drops them as soon as `strip_t` reaches 0.
        if focused.is_none() || !has_other_tiles || show_strip || cx.reduce_motion() {
            self.strip_closing = false;
        } else if self.shown.focused.is_some() && self.shown.show_strip && !show_strip {
            self.strip_closing = true;
        }
        let mount_strip_tiles = focused.is_some() && has_other_tiles && (show_strip || self.strip_closing);
        let settings = model.settings.read(cx).get().clone();
        let make_person_data = |uid: Uid, width: f32| -> PersonData {
            let p = participants.iter().find(|p| p.uid == uid);
            let local = uid == me;
            let state = p.map(|p| p.state).unwrap_or_default();
            PersonData {
                uid,
                name: p.map(|p| p.name.clone()).unwrap_or_default(),
                server: tcx.server,
                local,
                muted: if local { self_muted } else { state.muted },
                deafened: if local { self_deafened } else { state.deafened },
                server_muted: state.server_muted,
                server_deafened: state.server_deafened,
                suppressed: state.suppressed,
                streaming: streamers.contains(&uid),
                locally_muted: gain::locally_muted(&settings, uid),
                width,
            }
        };
        if let Some(FocusTarget::Person(uid)) = focused {
            let data = make_person_data(uid, tile_w);
            match &self.focused_person_view {
                Some(view) => view.update(cx, |v, cx| v.set(data, has_other_tiles, cx)),
                None => {
                    let synced = self.focused_main_size.clone();
                    self.focused_person_view = Some(cx.new(|cx| {
                        FocusedPersonView::new(data, has_other_tiles, cx).with_synced_stage_size(synced)
                    }));
                }
            }
        } else {
            self.focused_person_view = None;
        }
        if mount_strip_tiles {
            let mut keep_strip_streams = HashSet::new();
            let mut keep_strip_people = HashSet::new();
            for item in &strip {
                match *item {
                    StripItem::Stream(owner) => {
                        keep_strip_streams.insert(owner);
                        if let Some(info) = streams.iter().find(|s| s.owner_uid == owner) {
                            let own = owner == me;
                            let data = StreamData {
                                info: info.clone(),
                                server: tcx.server,
                                watching: watching.is_watching(owner),
                                own,
                                watching_others: watching.list().iter().any(|u| *u != owner && *u != me),
                                blocked: if own { None } else { can_watch(info, &decode).err() },
                                width: layout::STRIP_TILE_W,
                                call: false,
                            };
                            match self.strip_streams.get(&owner) {
                                Some(tile) => tile.update(cx, |t, cx| t.set(data, cx)),
                                None => {
                                    let tile = cx.new(|cx| StreamTile::new(data, cx));
                                    self.strip_streams.insert(owner, tile);
                                }
                            }
                        }
                    }
                    StripItem::Person(uid) => {
                        keep_strip_people.insert(uid);
                        let data = make_person_data(uid, layout::STRIP_TILE_W);
                        match self.strip_people.get(&uid) {
                            Some(tile) => tile.update(cx, |t, cx| t.set(data, cx)),
                            None => {
                                let tile = cx.new(|cx| ParticipantTile::new(data, cx));
                                self.strip_people.insert(uid, tile);
                            }
                        }
                    }
                }
            }
            self.strip_streams.retain(|uid, _| keep_strip_streams.contains(uid));
            self.strip_people.retain(|uid, _| keep_strip_people.contains(uid));
        } else {
            self.strip_streams.clear();
            self.strip_people.clear();
        }
        // The focused view lives while any stream is watched (its volume and stats toggle are
        // kept across focus changes, as the renderer kept the hidden panel mounted).
        let strip_reserve = if show_strip && has_other_tiles {
            layout::tile_height(layout::STRIP_TILE_W) + STRIP_TOP_GAP
        } else {
            0.
        };
        let seed_bounds = self.body_bounds.get().map(|mut b| {
            b.size.height = (b.size.height - px(strip_reserve)).max(px(0.));
            b
        });
        if watching.list().is_empty() {
            self.focus = None;
        } else if self.focus.is_none() {
            let fs = watching.fullscreen;
            let synced = self.focused_main_size.clone();
            self.focus = Some(cx.new(|cx| {
                let mut view = FocusView::new(cx).with_synced_stage_size(synced);
                if let Some(bounds) = seed_bounds {
                    view.seed_stage_bounds(bounds, fs);
                }
                view
            }));
        } else if focused_stream.is_some()
            && self.shown.focused.and_then(FocusTarget::stream_uid).is_none()
            && let Some(bounds) = seed_bounds
            && let Some(focus) = &self.focus
        {
            focus.update(cx, |view, _| view.seed_stage_bounds(bounds, watching.fullscreen));
        }
        self.dock.update(cx, |d, cx| {
            d.set_can_stream(can_stream, cx);
            d.set_focused(focused_stream, cx);
            d.set_fullscreen(watching.fullscreen, cx);
        });

        let shown = Shown {
            stage,
            people: placed.shown,
            has_other_freq,
            streams: visible_streams,
            hidden_streams,
            channel_name,
            focused,
            show_strip,
            strip,
            fullscreen: watching.fullscreen,
            can_stream,
            can_invite,
            server_name,
            alone,
            e2ee,
            connected: connected.is_some(),
        };
        let prev_focused = self.shown.focused;
        let prev_fullscreen = self.shown.fullscreen;
        let prev_fs_stream = prev_fullscreen && matches!(prev_focused, Some(FocusTarget::Stream(_)));
        let next_fs_stream = shown.fullscreen && matches!(shown.focused, Some(FocusTarget::Stream(_)));
        if shown.focused.is_none()
            || prev_focused.is_none()
            || prev_fullscreen != shown.fullscreen
            || prev_fs_stream != next_fs_stream
        {
            self.focused_outer_size.set((0., 0.));
            self.focused_main_size.set(None);
            self.last_pushed_main_size = None;
        }
        if shown.focused.is_some() {
            self.unfocus = None;
        } else if let Some(FocusTarget::Stream(prev_uid)) = prev_focused
            && !cx.reduce_motion()
            && let Some(from) = VoiceUi::try_global(cx)
                .and_then(|ui| ui.read(cx).full_rect)
                .filter(|r| r.size.width >= px(1.) && r.size.height >= px(1.))
        {
            self.unfocus = Some(UnfocusAnim {
                uid: prev_uid,
                viewer: crate::players::viewer(prev_uid, cx),
                from,
                started: None,
            });
        }

        let server = Model::global(cx).live.voice.session.read(cx).server;
        self.nickname.follow(server, shown.focused.map(FocusTarget::uid).unwrap_or(0), cx);
        if shown != self.shown {
            self.shown = shown;
            if !prev_fullscreen && self.shown.fullscreen {
                self.header_hovered = false;
                self.dock_hovered = false;
                self.utility_dock_hovered = false;
                self.poke_fullscreen_chrome(cx);
            } else if prev_fullscreen && !self.shown.fullscreen {
                self.fs_hide_timer = None;
                self.fs_chrome_awake = false;
                self.header_hovered = false;
                self.dock_hovered = false;
                self.utility_dock_hovered = false;
            }
            crate::trace("VoicePane::relayout notify");
            cx.notify();
        }
    }

    fn chrome_visible(&self, cx: &App) -> bool {
        let popover_open = self.chrome_popover_open(cx);
        if self.shown.fullscreen {
            self.fs_chrome_awake
                || (self.window_hovered && (self.header_hovered || self.dock_hovered || self.utility_dock_hovered))
                || popover_open
        } else {
            (self.window_hovered
                && (self.pane_hovered || self.header_hovered || self.dock_hovered || self.utility_dock_hovered))
                || popover_open
        }
    }

    fn set_pane_hovered(&mut self, hovered: bool, win_hovered: bool, cx: &mut Context<Self>) {
        self.window_hovered = win_hovered;
        let hovered = hovered && win_hovered;
        if self.pane_hovered != hovered {
            self.pane_hovered = hovered;
            // Only clear fullscreen awake state when the pointer actually left the window — not
            // when an occluding child (#voice-dock / #focus-utility-dock) took hover inside it.
            if !win_hovered && self.shown.fullscreen {
                self.fs_hide_timer = None;
                self.fs_chrome_awake = false;
            }
            cx.notify();
        }
    }

    fn set_header_hovered(&mut self, hovered: bool, win_hovered: bool, cx: &mut Context<Self>) {
        self.window_hovered = win_hovered;
        let hovered = accept_chrome_hover(hovered, win_hovered, self.shown.fullscreen, self.chrome_visible(cx));
        if self.header_hovered != hovered {
            self.header_hovered = hovered;
            if !hovered && self.shown.fullscreen && win_hovered {
                self.poke_fullscreen_chrome(cx);
            }
            cx.notify();
        }
    }

    fn set_dock_hovered(&mut self, hovered: bool, win_hovered: bool, cx: &mut Context<Self>) {
        self.window_hovered = win_hovered;
        let hovered = accept_chrome_hover(hovered, win_hovered, self.shown.fullscreen, self.chrome_visible(cx));
        if self.dock_hovered != hovered {
            self.dock_hovered = hovered;
            if !hovered && self.shown.fullscreen && win_hovered {
                self.poke_fullscreen_chrome(cx);
            }
            cx.notify();
        }
    }

    fn set_utility_dock_hovered(&mut self, hovered: bool, win_hovered: bool, cx: &mut Context<Self>) {
        self.window_hovered = win_hovered;
        let hovered = accept_chrome_hover(hovered, win_hovered, self.shown.fullscreen, self.chrome_visible(cx));
        if self.utility_dock_hovered != hovered {
            self.utility_dock_hovered = hovered;
            if !hovered && self.shown.fullscreen && win_hovered {
                self.poke_fullscreen_chrome(cx);
            }
            cx.notify();
        }
    }

    /// Wake the floating fullscreen chrome on pointer movement and arm the 2.5 s idle hide timer.
    fn poke_fullscreen_chrome(&mut self, cx: &mut Context<Self>) {
        if !self.shown.fullscreen {
            return;
        }
        if !self.fs_chrome_awake {
            self.fs_chrome_awake = true;
            cx.notify();
        }
        self.fs_hide_timer = Some(cx.spawn(async |this, cx| {
            cx.background_executor().timer(crate::focus::OVERLAY_HIDE).await;
            let _ = this.update(cx, |this, cx| {
                this.fs_hide_timer = None;
                if this.fs_chrome_awake {
                    this.fs_chrome_awake = false;
                    cx.notify();
                }
                if this.shown.fullscreen
                    && matches!(this.shown.focused, Some(FocusTarget::Stream(_)))
                    && !this.header_hovered
                    && !this.dock_hovered
                    && !this.utility_dock_hovered
                    && !this.chrome_popover_open(cx)
                {
                    crate::focus::rest_cursor(cx);
                }
            });
        }));
    }

    fn chrome_popover_open(&self, cx: &App) -> bool {
        VoiceUi::try_global(cx).is_some_and(|ui| ui.read(cx).popover.is_some())
    }

    /// Keep a subscription to the connected community's channels (the header's name, STREAM).
    fn follow_channels(&mut self, server: Option<ServerId>, cx: &mut Context<Self>) {
        if self.channels.as_ref().map(|(s, _)| *s) == server {
            return;
        }
        self.channels = server.and_then(|server| {
            let community = Model::global(cx).community(server, cx)?;
            Some((server, cx.observe(&community.channels, |this, _, cx| this.relayout(cx))))
        });
    }

    fn set_size(&mut self, size: (f32, f32), cx: &mut Context<Self>) {
        if self.size != size {
            self.size = size;
            self.relayout(cx);
        }
    }

    /// Drops hidden bottom-strip tile entities (and any watched-stream decoders they held) once
    /// the 260 ms hide animation has finished sliding out.
    fn finish_strip_close(&mut self, cx: &mut Context<Self>) {
        if self.strip_closing && !self.shown.show_strip {
            self.strip_closing = false;
            self.strip_streams.clear();
            self.strip_people.clear();
            cx.notify();
        }
    }
}

impl Render for VoicePane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("VoicePane");
        let s = self.shown.clone();
        decibell_shell::probes::flag("voice-pane", true);
        let (bg, radius, border_color, shadow_float) = {
            let theme = cx.theme();
            (theme.color_bg_mid, theme.radius_lg, theme.color_border, theme.shadow_float.clone())
        };

        // The stage's content box, measured as laid out; a change recomputes the layout (one
        // more frame, only when the size moved).
        let measured = self.measured.clone();
        let body_bounds_cell = self.body_bounds.clone();
        let this = cx.entity().downgrade();
        let probe = canvas(
            move |bounds, window, cx| {
                body_bounds_cell.set(Some(bounds));
                let w = (f32::from(bounds.size.width) - 2. * PAD_X).floor().max(0.);
                let h = (f32::from(bounds.size.height) - PAD_TOP - PAD_BOTTOM).floor().max(0.);
                // The content box the grid is fitted to, for the self-tests (`voice-grid`).
                decibell_shell::probes::record(
                    "voice-stage",
                    gpui::Bounds::new(bounds.origin + gpui::point(px(PAD_X), px(PAD_TOP)), gpui::size(px(w), px(h))),
                );
                if measured.get() != (w, h) {
                    measured.set((w, h));
                    let this = this.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = this.update(cx, |p, cx| p.set_size((w, h), cx));
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();

        let pane_origin_cell = self.pane_origin.clone();
        let pane_width_cell = self.pane_width.clone();
        let this_for_width = cx.entity().downgrade();
        let pane_origin_probe = canvas(
            move |bounds, window, cx| {
                pane_origin_cell.set(Some(bounds.origin));
                let w = f32::from(bounds.size.width).floor().max(0.);
                if (pane_width_cell.get() - w).abs() >= 1. {
                    pane_width_cell.set(w);
                    let this = this_for_width.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = this.update(cx, |this, cx| {
                            if this.shown.focused.is_some() {
                                this.relayout(cx);
                            } else {
                                cx.notify();
                            }
                        });
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();

        let win_hovered = window.is_window_hovered();
        if !win_hovered {
            if self.window_hovered {
                self.fs_hide_timer = None;
                self.fs_chrome_awake = false;
            }
            self.pane_hovered = false;
            self.header_hovered = false;
            self.dock_hovered = false;
            self.utility_dock_hovered = false;
        }
        self.window_hovered = win_hovered;

        let chrome_visible = self.chrome_visible(cx);
        let chrome_t = motion::transition_flag(window, cx, "voice-chrome-hover", chrome_visible, CHROME_TRANSITION);

        // Smooth shrink animation when unfocusing a stream back to the grid. Rendered in-tree
        // beneath `header` and `dock` so the floating controls stay cleanly in front throughout.
        let pane_origin = self.pane_origin.get();
        let mut unfocus_el = None;
        let mut unfocus_hide_tile: Option<Uid> = None;
        let mut grid_opacity = 1.0f32;
        if s.focused.is_none() && self.unfocus.is_some() {
            let mut finished = false;
            if let Some(anim) = &mut self.unfocus {
                let target_bounds = self
                    .stream_tiles
                    .get(&anim.uid)
                    .map(|t| t.read(cx).last_bounds())
                    .filter(|b| b.size.width >= px(1.) && b.size.height >= px(1.));
                if anim.started.is_none() && target_bounds.is_none() && self.stream_tiles.contains_key(&anim.uid) {
                    // Wait one frame for the newly mounted grid tile to record its screen bounds.
                    unfocus_hide_tile = Some(anim.uid);
                    grid_opacity = 0.15;
                    let start_radius = if s.fullscreen { px(0.) } else { radius };
                    let inner_radius = (start_radius - px(1.)).max(px(0.));
                    if let Some(origin) = pane_origin {
                        unfocus_el = Some(
                            div()
                                .absolute()
                                .left(anim.from.left() - origin.x)
                                .top(anim.from.top() - origin.y)
                                .w(anim.from.size.width)
                                .h(anim.from.size.height)
                                .overflow_hidden()
                                .rounded(start_radius)
                                .when(!s.fullscreen, |this| this.border_1().border_color(border_color))
                                .bg(black(1.))
                                .shadow(shadow_float.clone())
                                .child(VideoView::new(&anim.viewer).fit(Fit::Cover).rounded(inner_radius)),
                        );
                    }
                    window.request_animation_frame();
                } else {
                    let started = *anim.started.get_or_insert_with(Instant::now);
                    let raw = (started.elapsed().as_secs_f32() / UNFOCUS_DURATION.as_secs_f32()).min(1.);
                    if raw >= 1. {
                        finished = true;
                    } else {
                        let e = UNFOCUS_EASE.y(raw as f64) as f32;
                        grid_opacity = 0.15 + 0.85 * e;
                        let (at, sz, layer_opacity) = match target_bounds {
                            Some(to) => {
                                unfocus_hide_tile = Some(anim.uid);
                                let lerp = |a: Pixels, b: Pixels| a + (b - a) * e;
                                (
                                    point(lerp(anim.from.left(), to.left()), lerp(anim.from.top(), to.top())),
                                    size(lerp(anim.from.size.width, to.size.width), lerp(anim.from.size.height, to.size.height)),
                                    1.0f32,
                                )
                            }
                            None => {
                                let scale = 1. - 0.14 * e;
                                let w = anim.from.size.width * scale;
                                let h = anim.from.size.height * scale;
                                let at = point(
                                    anim.from.left() + (anim.from.size.width - w) / 2.,
                                    anim.from.top() + (anim.from.size.height - h) / 2.,
                                );
                                (at, size(w, h), 1. - e)
                            }
                        };
                        let card_radius = if s.fullscreen { radius * e } else { radius };
                        let inner_radius = (card_radius - px(1.)).max(px(0.));
                        if let Some(origin) = pane_origin {
                            unfocus_el = Some(
                                div()
                                    .absolute()
                                    .left(at.x - origin.x)
                                    .top(at.y - origin.y)
                                    .w(sz.width)
                                    .h(sz.height)
                                    .overflow_hidden()
                                    .rounded(card_radius)
                                    .border_1()
                                    .border_color(border_color)
                                    .bg(black(1.))
                                    .shadow(shadow_float.clone())
                                    .opacity(layer_opacity)
                                    .child(VideoView::new(&anim.viewer).fit(Fit::Cover).rounded(inner_radius)),
                            );
                        }
                        window.request_animation_frame();
                    }
                }
            }
            if finished {
                self.unfocus = None;
                window.request_animation_frame();
            }
        }

        let mut leaving_els: Vec<AnyElement> = Vec::new();
        if s.focused.is_none() && !self.leaving_tiles.is_empty() {
            let mut any_active = false;
            self.leaving_tiles.retain(|anim| {
                let raw = anim.started.elapsed().as_secs_f32() / LEAVE_TILE_DURATION.as_secs_f32();
                if raw >= 1. {
                    return false;
                }
                any_active = true;
                let e = LEAVE_TILE_EASE.y(raw as f64) as f32;
                if let Some(origin) = pane_origin {
                    leaving_els.push(crate::tiles::render_leaving_tile(&anim.data, anim.bounds, origin, e, cx));
                }
                true
            });
            if any_active {
                window.request_animation_frame();
            }
        }

        // Floating top header overlay: slides smoothly up and fades away when hidden.
        let header = (chrome_t > 0.).then(|| {
            let offset_y = -22. * (1. - chrome_t);
            div()
                .id("voice-header-overlay")
                .absolute()
                .left_0()
                .right_0()
                .top(px(offset_y))
                .opacity(chrome_t)
                .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                    this.set_header_hovered(*hovered, window.is_window_hovered(), cx)
                }))
                .child(self.header(&s, cx))
        });
        let fs_bounds = s.fullscreen.then(|| decibell_ui::visible_window_bounds(window, cx));
        let pane_w = fs_bounds
            .map(|b| f32::from(b.size.width))
            .unwrap_or_else(|| self.pane_width.get());
        let pane_bg = if s.fullscreen && matches!(s.focused, Some(FocusTarget::Stream(_))) { black(1.) } else { bg };

        let strip_want = s.focused.is_some() && s.show_strip && !s.strip.is_empty();
        // Keep the transition seeded to `show_strip` while in the grid so entering focused view
        // lands immediately at its resting strip state without fighting the tile-focus zoom.
        let strip_flag = if s.focused.is_some() { strip_want } else { s.show_strip };
        let strip_t = motion::transition_flag(window, cx, "voice-focus-strip", strip_flag, STRIP_TRANSITION);
        let strip_w = layout::STRIP_TILE_W;
        let strip_h = layout::tile_height(strip_w);
        let fs_stream_strip = s.fullscreen && matches!(s.focused, Some(FocusTarget::Stream(_)));
        let strip_frame = if s.focused.is_some() && !s.strip.is_empty() {
            strip_animation_frame(strip_h, strip_t, fs_stream_strip, chrome_t)
        } else {
            StripAnimFrame::hidden()
        };
        let strip_slot_h = strip_frame.slot_h;
        if s.focused.is_some() && !strip_want && strip_t <= 0.001 && self.strip_closing {
            let this_close = cx.entity().downgrade();
            window.defer(cx, move |_, cx| {
                let _ = this_close.update(cx, |this, cx| this.finish_strip_close(cx));
            });
        }
        // Push the exact same-frame main area size to `FocusView` / `FocusedPersonView` so the
        // focused card resizes in zero-lag lockstep with the sliding bottom strip.
        let (outer_w, outer_h) = self.focused_outer_size.get();
        let next_main_size = if s.focused.is_some() && outer_w > 0. && outer_h > 0. {
            Some((outer_w, (outer_h - strip_slot_h).max(0.)))
        } else {
            None
        };
        let main_size_changed = next_main_size != self.last_pushed_main_size;
        self.last_pushed_main_size = next_main_size;
        self.focused_main_size.set(next_main_size);
        let sync_focused_child = strip_frame.animating() || main_size_changed;

        let strip_el: Option<AnyElement> = strip_frame.visible().then(|| {
            let settled = strip_frame.settled;
            let strip_opacity = strip_frame.opacity;
            let slide_y = strip_frame.slide_y;
            let mut items: Vec<AnyElement> = Vec::with_capacity(s.strip.len());
            for item in &s.strip {
                match *item {
                    StripItem::Stream(uid) => {
                        if let Some(tile) = self.strip_streams.get(&uid) {
                            items.push(
                                tile.clone()
                                    .cached(StyleRefinement::default().w(px(strip_w)).h(px(strip_h)))
                                    .into_any_element(),
                            );
                        }
                    }
                    StripItem::Person(uid) => {
                        if let Some(tile) = self.strip_people.get(&uid) {
                            items.push(
                                tile.clone()
                                    .cached(StyleRefinement::default().w(px(strip_w)).h(px(strip_h)))
                                    .into_any_element(),
                            );
                        }
                    }
                }
            }
            let row: AnyElement = if layout::focus_strip_overflows(items.len(), pane_w) {
                ScrollStrip::new("voice-focus-strip")
                    .track_scroll(&self.strip_scroll)
                    .w_full()
                    .h(px(strip_h))
                    .item_gap(px(layout::STRIP_GAP))
                    .item_padding(px(layout::STRIP_PAD_X))
                    .fade(pane_bg)
                    .children(items)
                    .into_any_element()
            } else {
                div()
                    .id("voice-focus-strip")
                    .w_full()
                    .h(px(strip_h))
                    .px_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(layout::STRIP_GAP))
                    .children(items)
                    .into_any_element()
            };
            div()
                .flex_none()
                .w_full()
                .h(px(strip_slot_h))
                .when(!settled, |this| this.overflow_hidden())
                .child(
                    div()
                        .w_full()
                        .pt(px(STRIP_TOP_GAP + slide_y))
                        .when(!settled, |this| this.opacity(strip_opacity))
                        .child(row),
                )
                .into_any_element()
        });

        let focused_outer_cell = self.focused_outer_size.clone();
        let this_for_outer = cx.entity().downgrade();
        let focused_outer_probe = canvas(
            move |bounds, window, cx| {
                let sz = (
                    f32::from(bounds.size.width).floor().max(0.),
                    f32::from(bounds.size.height).floor().max(0.),
                );
                let prev = focused_outer_cell.get();
                if (prev.0 - sz.0).abs() >= 1. || (prev.1 - sz.1).abs() >= 1. {
                    focused_outer_cell.set(sz);
                    let this = this_for_outer.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = this.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();

        let fullscreen_stream = s.fullscreen && matches!(s.focused, Some(FocusTarget::Stream(_)));
        let inner_body: AnyElement = match (s.focused, &self.focus, &self.focused_person_view) {
            (Some(FocusTarget::Stream(_)), Some(focus), _) => {
                let main_child: AnyElement = if sync_focused_child {
                    div().flex().size_full().child(focus.clone()).into_any_element()
                } else {
                    focus.clone().cached(StyleRefinement::default().size_full()).into_any_element()
                };
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .size_full()
                    .child(focused_outer_probe)
                    .child(div().flex().flex_1().min_h_0().child(main_child))
                    .children(strip_el)
                    .into_any_element()
            }
            (Some(FocusTarget::Person(_)), _, Some(person_view)) => {
                let main_child: AnyElement = if sync_focused_child {
                    div().flex().size_full().child(person_view.clone()).into_any_element()
                } else {
                    person_view.clone().cached(StyleRefinement::default().size_full()).into_any_element()
                };
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .size_full()
                    .child(focused_outer_probe)
                    .child(div().flex().flex_1().min_h_0().child(main_child))
                    .children(strip_el)
                    .into_any_element()
            }
            _ => div()
                .relative()
                .size_full()
                .opacity(grid_opacity)
                .child(probe)
                .child(
                    ScrollArea::new("voice-stage")
                        .track_scroll(&self.scroll)
                        .size_full()
                        .child(div().pt(px(PAD_TOP)).pb(px(PAD_BOTTOM)).px(px(PAD_X)).child(self.stage(&s, unfocus_hide_tile, cx))),
                )
                .into_any_element(),
        };
        // Reserve clear header (top) and buttons-island (bottom) zones in normal voice view (and
        // fullscreen grid/person views) so neither grid tiles, focused tiles, nor the bottom strip
        // ever intrude into the header or dock area. Fullscreen focused streams stay full-bleed.
        let body: AnyElement = div()
            .flex()
            .flex_1()
            .min_h_0()
            .when(!fullscreen_stream, |this| this.pt(px(HEADER_SAFE_TOP)).pb(px(DOCK_SAFE_BOTTOM)))
            .child(inner_body)
            .into_any_element();
        // Floating bottom control bar: main voice dock centered (gliding smoothly to the left when
        // the pane is too narrow to keep it clear of the right utility island), plus a matching
        // bottom-right utility island (fullscreen toggle always visible, plus smoothly extending
        // stream volume slider whenever a stream with audio is focused).
        let show_volume = s.focused.and_then(FocusTarget::stream_uid).is_some_and(|uid| {
            let model = Model::global(cx);
            let me = model.auth.read(cx).uid;
            let (connected, in_call) = {
                let sess = model.live.voice.session.read(cx);
                (sess.connected(), sess.call_peer.is_some())
            };
            let has_audio = model
                .live
                .voice
                .streams
                .read(cx)
                .session(connected.as_ref(), in_call)
                .into_iter()
                .find(|st| st.owner_uid == uid)
                .is_some_and(|st| st.has_audio);
            uid != me && has_audio
        });
        let vol_slot_t = motion::transition_flag(window, cx, "voice-utility-volume-slot", show_volume, SLOT_TRANSITION);
        // Utility island base (40 px fullscreen button + 12 px padding + 2 px border = 54 px).
        // VolumeControl (40 + 10 + 84 + 10 + 36 + 6 = 186) + gap (6) + divider (5) + gap (6) = 203 px.
        const UTILITY_BASE_W: f32 = 40. + 2. * 6. + 2. * 1.;
        const VOL_SLOT_W: f32 = 203.;
        let vol_slot_w = if vol_slot_t > 0.001 {
            if vol_slot_t >= 0.999 { VOL_SLOT_W } else { VOL_SLOT_W * vol_slot_t }
        } else {
            0.
        };
        let current_util_w = UTILITY_BASE_W + vol_slot_w;
        let target_util_w = UTILITY_BASE_W + if show_volume { VOL_SLOT_W } else { 0. };
        let target_dock_w = f32::from(self.dock.read(cx).size(cx).width);
        let bar_w = (pane_w - 2. * DOCK_BAR_INSET).max(0.);
        let align_left_t = if pane_w > 0. {
            self.dock_align_left = resolve_dock_align_left(
                self.dock_align_left,
                self.dock_align_seeded,
                bar_w,
                target_dock_w,
                target_util_w,
            );
            self.dock_align_seeded = true;
            motion::transition_flag(window, cx, "voice-dock-align-left", self.dock_align_left, DOCK_ALIGN_TRANSITION)
        } else {
            0.
        };
        let utility_dock = {
            let volume = VoiceUi::try_global(cx).map_or(100, |ui| ui.read(cx).stream_gain.volume);
            let theme = cx.theme();
            let vol_slot = (vol_slot_t > 0.001).then(|| {
                let settled = vol_slot_t >= 0.999;
                let opacity = if settled { 1. } else { ((vol_slot_t - 0.14) / 0.86).clamp(0., 1.) };
                let mut vc = VolumeControl::new("focus-volume", volume).dock_style(true);
                if show_volume {
                    vc = vc
                        .probe("focus-volume")
                        .on_change(|v, _, cx| {
                            VoiceUi::global(cx).update(cx, |u, cx| u.set_stream_volume(v, cx));
                        })
                        .on_toggle_mute(|_, cx| {
                            VoiceUi::global(cx).update(cx, |u, cx| u.toggle_stream_mute(cx));
                        });
                }
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_end()
                    .h_10()
                    .w(px(vol_slot_w))
                    .when(!settled, |this| this.overflow_hidden())
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(6.))
                            .pr(px(6.))
                            .when(!settled, |this| this.opacity(opacity))
                            .child(vc)
                            .child(dock_divider(false, cx)),
                    )
            });
            let fs_now = s.fullscreen;
            div()
                .id("focus-utility-dock")
                .occlude()
                .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                    this.set_utility_dock_hovered(*hovered, window.is_window_hovered(), cx)
                }))
                .flex()
                .flex_none()
                .items_center()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.color_border)
                .bg(theme.color_bg_light)
                .p_1p5()
                .shadow(theme.shadow_float.clone())
                .children(vol_slot)
                .child(dock_button(
                    "focus-fullscreen",
                    if fs_now { "Exit fullscreen" } else { "Fullscreen" },
                    if fs_now { IconName::StageCollapse } else { IconName::StageExpand },
                    Tone::Soft,
                    false,
                    cx,
                    move |_, _, cx| crate::focus::set_fullscreen(!fs_now, cx),
                ))
        };
        let dock = (chrome_t > 0.).then(|| {
            let bottom_y = 16. - 28. * (1. - chrome_t);
            dock_bar_row(bar_w, target_dock_w, current_util_w, align_left_t, self.dock.clone(), utility_dock)
                .absolute()
                .left_4()
                .right_4()
                .bottom(px(bottom_y))
                .opacity(chrome_t)
        });
        let takeover_banner = crate::takeover::host_banner(cx);
        let pane_root = div()
            .id("voice-pane")
            .relative()
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(pane_bg)
            .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                this.set_pane_hovered(*hovered, window.is_window_hovered(), cx)
            }))
            .on_mouse_move(cx.listener(|this, _: &gpui::MouseMoveEvent, window, cx| {
                this.window_hovered = window.is_window_hovered();
                if !this.shown.fullscreen || !this.window_hovered {
                    return;
                }
                let kbm_engaged = this.shown.focused.and_then(FocusTarget::stream_uid).is_some_and(|uid| {
                    let t = Model::global(cx).live.voice.takeover.read(cx);
                    t.has_kb_mouse(uid) && t.is_engaged(uid)
                });
                if !kbm_engaged {
                    this.poke_fullscreen_chrome(cx);
                }
            }))
            .child(pane_origin_probe)
            .children(takeover_banner)
            .child(body)
            .children(leaving_els)
            .children(unfocus_el)
            .children(header)
            .children(dock);
        if let Some(bounds) = fs_bounds {
            // Discord-style voice fullscreen: the whole voice view (alone, grid, or focused
            // stream, plus floating header & docks) covers the entire window above the shell
            // chrome (layer 1), while popovers (2), context menus (4), tooltips (1+5), incoming
            // calls (7), modals (10), and toasts (1000) still paint cleanly above it.
            return div()
                .size_full()
                .child(decibell_ui::layer(
                    1,
                    anchored()
                        .position(bounds.origin)
                        .child(div().w(bounds.size.width).h(bounds.size.height).occlude().child(pane_root)),
                ))
                .into_any_element();
        }
        pane_root.into_any_element()
    }
}

impl VoicePane {
    /// `VoiceHeader`: `h-12 border-b border-border-divider px-4 gap-2.5`, the speaker glyph, the
    /// channel name (or the breadcrumb back to the grid while a stream is focused), the
    /// encryption badge, the stats.
    fn header(&self, s: &Shown, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let model = Model::global(cx).clone();
        let me = model.auth.read(cx).uid;
        let server = model.live.voice.session.read(cx).server;
        let focused_owner = s.focused.map(|target| {
            let uid = target.uid();
            let account_name = user_name(uid, &SharedString::default(), cx);
            let title_text = match target {
                FocusTarget::Stream(_) => {
                    if uid == me {
                        SharedString::new_static("Your screen")
                    } else {
                        let name = decibell_common::display_name(server, uid, &account_name, cx);
                        SharedString::from(format!("{name}'s screen"))
                    }
                }
                FocusTarget::Person(_) => decibell_common::display_name(server, uid, &account_name, cx),
            };
            (uid, account_name, title_text)
        });
        let badge = s.connected.then(|| encryption_badge(&s.e2ee, &self.e2ee_focus, cx));
        let theme = cx.theme();
        let title = |text: SharedString| {
            Label::new(text)
                .font(FontRole::Display)
                .size(theme.scaled.text_title)
                .weight(theme.palette.font_weight_emphasis)
                .tracking(theme.palette.tracking_title)
                .color(theme.color_text_bright)
                .truncate()
        };
        let lead: AnyElement = match focused_owner {
            Some((uid, account_name, name)) => div()
                .flex()
                .min_w_0()
                .items_center()
                .gap_2p5()
                .child(
                    div()
                        .id("voice-breadcrumb")
                        .flex_none()
                        .mx(px(-4.))
                        .px_1()
                        .rounded(theme.radius_sm)
                        .hover(|st| st.bg(theme.color_surface_hover))
                        .cursor_pointer()
                        .tooltip(title_tooltip("Back to the grid (Esc)"))
                        .on_click(|_: &ClickEvent, _, cx| {
                            crate::focus::unfocus_to_grid(cx);
                        })
                        .child(
                            Label::new(s.channel_name.clone())
                                .font(FontRole::Channel)
                                .size(theme.scaled.text_title)
                                .weight(500.)
                                .tracking(theme.palette.tracking_title)
                                .color(theme.color_text_secondary)
                                .nowrap(),
                        ),
                )
                .child(div().mx(px(-4.)).child(Icon::new(IconName::StageChevronRight).size(px(14.)).color(theme.color_text_muted)))
                .child(
                    div()
                        .flex()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(UserAvatar::new(uid, account_name, 20.))
                        .child(div().min_w_0().child(title(name))),
                )
                .into_any_element(),
            None => div().min_w_0().child(title(s.channel_name.clone())).into_any_element(),
        };
        let top_scrim = linear_gradient(
            180.,
            linear_color_stop(theme.color_bg_dark.opacity(0.9), 0.),
            linear_color_stop(transparent_black(), 1.),
        );
        div()
            .flex()
            .flex_none()
            .h(px(56.))
            .items_center()
            .gap_2p5()
            .bg(top_scrim)
            .px_4()
            .pb_1()
            .relative()
            .children(decibell_shell::probes::probe("voice-header"))
            .child(Icon::new(IconName::StageSpeaker).size(px(18.)).color(theme.color_text_muted))
            .child(lead)
            .children(badge)
            .child(div().ml_auto().flex_none().h_7().child(self.stats.clone()))
    }

    /// The stage body for the current mode.
    fn stage(&self, s: &Shown, hide_stream: Option<Uid>, cx: &mut Context<Self>) -> AnyElement {
        let (_, h) = self.size;
        match s.stage.mode {
            Mode::Unmeasured => div().into_any_element(),
            Mode::Alone { tile_w } => self.alone(s, tile_w, h, cx).into_any_element(),
            Mode::Grid => div()
                .flex()
                .min_h(px(h))
                .items_center()
                .justify_center()
                .child(self.grid_rows(s, hide_stream, cx))
                .into_any_element(),
        }
    }

    /// Streams first (and "+N streams"), then participants (and "+N more"), all equal-sized in rows
    /// of the layout's column count, each row centred (`gap-3` both ways).
    fn grid_rows(&self, s: &Shown, hide_stream: Option<Uid>, _cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let w = s.stage.tile_w;
        let height = layout::tile_height(w);
        let mut tiles: Vec<AnyElement> = s
            .streams
            .iter()
            .filter_map(|uid| {
                let tile = self.stream_tiles.get(uid)?;
                let el = tile.clone().cached(StyleRefinement::default().w(px(w)).h(px(height)));
                Some(if hide_stream == Some(*uid) {
                    div().w(px(w)).h(px(height)).opacity(0.).child(el).into_any_element()
                } else {
                    el.into_any_element()
                })
            })
            .collect();
        if !s.hidden_streams.is_empty()
            && let Some(overflow) = &self.stream_overflow
        {
            tiles.push(overflow.clone().cached(StyleRefinement::default().w(px(w)).h(px(height))).into_any_element());
        }
        tiles.extend(
            s.people
                .iter()
                .filter_map(|uid| self.people.tiles.get(uid))
                .map(|t| t.clone().cached(StyleRefinement::default().w(px(w)).h(px(height))).into_any_element()),
        );
        if let Some(overflow) = &self.people.overflow {
            tiles.push(overflow.clone().cached(StyleRefinement::default().w(px(w)).h(px(height))).into_any_element());
        }
        if s.has_other_freq
            && let Some(other) = &self.other_freq_tile
        {
            tiles.push(other.clone().cached(StyleRefinement::default().w(px(w)).h(px(height))).into_any_element());
        }
        rows(tiles, s.stage.cols)
    }

    /// `AloneStage`: our tile, large, then "It's just you in …" and the invite / share buttons.
    fn alone(&self, s: &Shown, tile_w: f32, height: f32, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let copy = if s.can_invite {
            format!("Invite people to {}{}", s.server_name, if s.can_stream { ", or share your screen while you wait." } else { "." })
        } else if s.can_stream {
            "Share your screen while you wait for others.".into()
        } else {
            "People show up here as they join.".into()
        };
        decibell_shell::probes::text("voice-alone-copy", &SharedString::from(copy.clone()));
        let tile = s.alone.and_then(|uid| self.people.tiles.get(&uid)).map(|t| {
            t.clone().cached(StyleRefinement::default().w(px(tile_w)).h(px(layout::tile_height(tile_w))))
        });
        let invite = s.can_invite.then(|| {
            div()
                .id("alone-invite")
                .flex()
                .items_center()
                .gap_2()
                .rounded(theme.radius_sm)
                .bg(theme.color_accent)
                .hover(|st| st.bg(theme.color_accent_hover))
                .px_4()
                .py_2()
                .cursor_pointer()
                .on_click(|_: &ClickEvent, _, cx| {
                    let overlays = Model::global(cx).overlays.clone();
                    overlays.update(cx, |o, cx| o.open_modal(modal::INVITE_MANAGE, cx));
                })
                .child(Icon::new(IconName::StageUserPlus).size(px(16.)).color(theme.color_on_accent))
                .child(Label::new("Invite people").size(13.).weight(600.).color(theme.color_on_accent).nowrap())
        });
        let share = s.can_stream.then(|| {
            div()
                .id("alone-share")
                .relative()
                .children(decibell_shell::probes::probe("alone-share"))
                .flex()
                .items_center()
                .gap_2()
                .rounded(theme.radius_sm)
                .bg(theme.color_surface_hover)
                .hover(|st| st.bg(theme.color_surface_active))
                .px_4()
                .py_2()
                .cursor_pointer()
                .on_click(|_: &ClickEvent, _, cx| crate::state::open_go_live(cx))
                .child(Icon::new(IconName::StageScreen).size(px(16.)).color(theme.color_text_primary))
                .child(Label::new("Share screen").size(13.).weight(600.).color(theme.color_text_primary).nowrap())
        });
        div()
            .flex()
            .flex_col()
            .min_h(px(height))
            .items_center()
            .justify_center()
            .gap(px(22.))
            .children(tile)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Label::new(SharedString::from(format!("It's just you in {}", s.channel_name)))
                            .font(FontRole::Display)
                            .size(theme.scaled.text_title)
                            .weight(theme.palette.font_weight_emphasis)
                            .tracking(theme.palette.tracking_title)
                            .color(theme.color_text_bright),
                    )
                    .child(Label::new(SharedString::from(copy)).size(13.).color(theme.color_text_muted)),
            )
            .when(s.can_invite || s.can_stream, |this| this.child(div().flex().gap_2().children(invite).children(share)))
    }
}

/// Per-frame geometry and opacity for the focused bottom mini-tiles strip animation.
#[derive(Clone, Copy, Debug, PartialEq)]
struct StripAnimFrame {
    slot_h: f32,
    slide_y: f32,
    opacity: f32,
    settled: bool,
    visible: bool,
}

impl StripAnimFrame {
    const fn hidden() -> Self {
        Self { slot_h: 0., slide_y: 14., opacity: 0., settled: true, visible: false }
    }

    const fn visible(self) -> bool {
        self.visible
    }

    const fn animating(self) -> bool {
        self.visible && !self.settled
    }
}

/// Computes the focused bottom strip's slot height, gentle slide offset, and fade opacity for a
/// normalized transition progress `t ∈ [0, 1]`.
fn strip_animation_frame(strip_h: f32, t: f32, fullscreen_stream: bool, chrome_t: f32) -> StripAnimFrame {
    let t = t.clamp(0., 1.);
    if t <= 0.001 {
        return StripAnimFrame::hidden();
    }
    let settled = t >= 0.999;
    let strip_pb = if fullscreen_stream { (16. + 66. * chrome_t.clamp(0., 1.)) * t } else { 0. };
    let slot_h = ((strip_h + STRIP_TOP_GAP) * t + strip_pb).round();
    let slide_y = if settled { 0. } else { 14. * (1. - t) };
    let opacity = if settled { 1. } else { ((t - 0.12) / 0.88).clamp(0., 1.) };
    StripAnimFrame { slot_h, slide_y, opacity, settled, visible: true }
}

/// Whether a floating chrome element (`#voice-header-overlay`, `#voice-dock`, `#focus-utility-dock`)
/// should accept hover.
///
/// - When `!win_hovered` (pointer left the window, e.g. onto a stacked monitor below), hover is
///   always rejected so a sliding-out bar cannot re-trigger itself at a frozen cursor position.
/// - In fullscreen, hover-enter is also ignored once `chrome_visible` is already `false`, so a
///   bar sliding away after the 2.5 s idle timeout cannot re-wake itself over a stationary cursor
///   parked in the bottom margin.
/// - In non-fullscreen, hover is accepted whenever `win_hovered` is true: when the cursor enters
///   from the bottom and the sliding `.occlude()` dock sweeps under it, GPUI fires
///   `pane.on_hover(false)` before `dock.on_hover(true)` in the same frame — gating on
///   `chrome_visible` here would reject the handoff and bounce the dock in and out.
fn accept_chrome_hover(hovered: bool, win_hovered: bool, fullscreen: bool, chrome_visible: bool) -> bool {
    hovered && win_hovered && (!fullscreen || chrome_visible)
}

/// Whether the main bottom dock should glide to the left edge to avoid crowding or overlapping the
/// right utility island. Uses hysteresis once seeded so resizing near the breakpoint never flickers.
fn resolve_dock_align_left(current: bool, seeded: bool, bar_w: f32, dock_w: f32, util_w: f32) -> bool {
    let shift_threshold = dock_w + 2. * (util_w + DOCK_SHIFT_GAP);
    if !seeded {
        return bar_w < shift_threshold;
    }
    if current {
        bar_w < shift_threshold + DOCK_SHIFT_HYSTERESIS
    } else {
        bar_w < shift_threshold
    }
}

/// Flex row hosting the main voice dock and the right-pinned utility island.
///
/// `align_left_t = 0` centers `main_dock` across the full bar (using `current_util_w` to mirror the
/// right island with zero frame lag as slots animate); `align_left_t = 1` pins `main_dock` to the
/// left edge. Mapping `s = p / (2 - p)` for `p = 1 - align_left_t` moves `main_dock` linearly along
/// the eased curve while keeping both flex-grow weights `>= 1` and letting the left spacer shrink
/// down to 0 so the two islands never overlap even during sudden resizes.
fn dock_bar_row(
    bar_w: f32,
    target_dock_w: f32,
    current_util_w: f32,
    align_left_t: f32,
    main_dock: impl IntoElement,
    utility_dock: impl IntoElement,
) -> gpui::Div {
    let min_gap = if bar_w > 0. {
        (bar_w - target_dock_w - current_util_w).clamp(0., DOCK_MIN_GAP)
    } else {
        DOCK_MIN_GAP
    };
    let center_weight = (1. - align_left_t).clamp(0., 1.);
    if center_weight <= 0.001 {
        div()
            .flex()
            .items_center()
            .child(div().flex_none().child(main_dock))
            .child(div().flex_grow_1().flex_shrink_0().flex_basis(px(0.)).min_w(px(min_gap)))
            .child(utility_dock)
    } else {
        let s = center_weight / (2. - center_weight);
        div()
            .flex()
            .items_center()
            .child(div().flex_grow_1().flex_shrink_1().flex_basis(px(current_util_w * s)).min_w_0())
            .child(div().flex_none().child(main_dock))
            .child(div().flex_grow(1. / s).flex_shrink_0().flex_basis(px(0.)).min_w(px(min_gap)))
            .child(utility_dock)
    }
}

/// Rows of at most `cols` tiles, each centred, `gap-3` both ways.
pub fn rows(tiles: Vec<AnyElement>, cols: usize) -> impl IntoElement {
    let cols = cols.max(1);
    let mut rows: Vec<AnyElement> = Vec::new();
    let mut tiles = tiles.into_iter().peekable();
    while tiles.peek().is_some() {
        let row: Vec<AnyElement> = tiles.by_ref().take(cols).collect();
        rows.push(div().flex().justify_center().gap(px(TILE_GAP)).children(row).into_any_element());
    }
    div().flex().flex_col().items_center().gap(px(TILE_GAP)).children(rows)
}

/// `VoiceEncryptionBadge`: the connected channel's MLS state and spoken Voice Privacy Code.
/// The header's MLS badge (`VoiceE2eeBadge`): its label and title for the group's phase.
fn badge_words(e2ee: &Option<VoiceE2ee>, name: impl Fn(Uid) -> String) -> (&'static str, SharedString) {
    match e2ee.as_ref().map(|e| e.phase).unwrap_or(VoiceE2eePhase::Joining) {
        VoiceE2eePhase::Ready => {
            let (epoch, members, code) = e2ee
                .as_ref()
                .map(|e| (e.epoch, e.members, e.privacy_code.as_ref()))
                .unwrap_or((0, 0, ""));
            let grouped = decibell_model::regional::Regional::get().group(members as u64);
            let title = if code.is_empty() {
                format!("End-to-end encrypted (MLS epoch {epoch}, {grouped} members)")
            } else {
                format!("End-to-end encrypted (MLS epoch {epoch}, {grouped} members) · Privacy code: {code} — click to copy")
            };
            ("Encrypted", title.into())
        }
        VoiceE2eePhase::Quarantine => {
            let names: Vec<String> = e2ee
                .as_ref()
                .map(|e| e.unverified.iter().map(|uid| name(*uid)).collect())
                .unwrap_or_default();
            ("Unverified member", format!("Not sending: {} could not be verified", names.join(", ")).into())
        }
        VoiceE2eePhase::Failed => ("Encryption failed", "Leave and rejoin the channel".into()),
        _ => ("Securing…", "Joining the channel's encryption group".into()),
    }
}

fn encryption_badge(e2ee: &Option<VoiceE2ee>, focus: &gpui::FocusHandle, cx: &mut Context<VoicePane>) -> impl IntoElement + use<> {
    let model = Model::global(cx).clone();
    let (label, title) = badge_words(e2ee, |uid| model.name_of(uid, &"Unknown user".into(), cx).to_string());
    decibell_shell::probes::text("voice-e2ee", &SharedString::from(label));
    let theme = cx.theme();
    let phase = e2ee.as_ref().map(|e| e.phase).unwrap_or(VoiceE2eePhase::Joining);
    let tone = match phase {
        VoiceE2eePhase::Ready => theme.color_success,
        VoiceE2eePhase::Quarantine => theme.color_warning,
        VoiceE2eePhase::Failed => theme.color_error,
        _ => theme.color_text_muted,
    };
    let (bg, border, hover_bg, hover_border, fg) = (
        tone.opacity(0.09),
        tone.opacity(0.28),
        tone.opacity(0.16),
        tone.opacity(0.42),
        tone,
    );
    let copy_code = (phase == VoiceE2eePhase::Ready)
        .then(|| e2ee.as_ref().map(|e| e.privacy_code.clone()))
        .flatten()
        .filter(|c| !c.is_empty());
    let badge = div()
        .id("voice-e2ee")
        .relative()
        .children(decibell_shell::probes::probe("voice-e2ee-badge"))
        .flex()
        .flex_none()
        .h(px(22.))
        .items_center()
        .gap(px(5.))
        .rounded(theme.radius_md)
        .border_1()
        .border_color(border)
        .bg(bg)
        .px_2()
        .tooltip(title_tooltip(title))
        .child(Icon::new(IconName::ChatLock).size(px(11.)).color(fg))
        .child(Label::new(label).font(FontRole::Meta).size(11.).weight(500.).color(fg).nowrap());
    match copy_code {
        Some(code) => copyable_code(badge.hover(move |st| st.bg(hover_bg).border_color(hover_border)), code, focus, cx).into_any_element(),
        None => badge.into_any_element(),
    }
}

thread_local! {
    /// With test probes on: the MLS badge's focus handle.
    static E2EE_FOCUS: std::cell::RefCell<Option<gpui::FocusHandle>> = const { std::cell::RefCell::new(None) };
}

/// Whether the header's MLS badge holds the keyboard focus (with test probes on; false otherwise).
pub fn e2ee_badge_focused(window: &Window) -> bool {
    E2EE_FOCUS.with(|f| f.borrow().as_ref().is_some_and(|h| h.is_focused(window)))
}

/// The privacy code's copy on `el`, by a click and from the keyboard: a tab stop with the client's
/// focus ring that Enter / Space press (GPUI's keyboard click reaches `on_click`; audit 2, C-41).
fn copyable_code(el: gpui::Stateful<gpui::Div>, code: SharedString, focus: &gpui::FocusHandle, cx: &App) -> gpui::Stateful<gpui::Div> {
    let ring = cx.theme().shadow_ring.clone();
    el.track_focus(focus)
        .focus_visible(move |st| st.shadow(ring))
        .cursor_pointer()
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_: &ClickEvent, _, cx| {
            cx.stop_propagation();
            copy_privacy_code(&code, cx);
        })
}

fn copy_privacy_code(code: &SharedString, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
    if let Some(model) = cx.try_global::<Model>().cloned() {
        let detail = SharedString::from(format!("Compare {code} with everyone in the channel."));
        model.toasts.update(cx, |t, cx| t.success("Voice privacy code copied", Some(detail), cx));
    }
}

#[cfg(test)]
mod badge_tests {
    use super::*;

    struct CodeHolder {
        focus: gpui::FocusHandle,
    }

    impl Render for CodeHolder {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().size(px(200.)).child(copyable_code(div().id("code").size(px(40.)), "04821 91034".into(), &self.focus, cx))
        }
    }

    /// The privacy code's badge is reached by Tab and copies on Enter and on Space, as a click
    /// does (audit 2, C-41: it took no keyboard focus). The test platform's clipboard.
    #[gpui::test]
    fn the_privacy_code_copies_from_the_keyboard(cx: &mut gpui::TestAppContext) {
        use gpui::{KeyCode, KeyDownEvent, KeyUpEvent, Keystroke};
        cx.update(|cx| decibell_ui::Theme::init(cx, decibell_theme::ThemeId::default()));
        let (holder, cx) = cx.add_window_view(|_, cx| CodeHolder { focus: cx.focus_handle().tab_index(0).tab_stop(true) });
        cx.run_until_parked();
        cx.update(|window, cx| window.focus_next(cx));
        cx.run_until_parked();
        let focus = cx.update(|_, cx| holder.read(cx).focus.clone());
        assert!(cx.update(|window, _| focus.is_focused(window)), "Tab doesn't reach the badge");
        for key in ["enter", "space"] {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("before".into()));
            let keystroke = Keystroke::parse(key).unwrap();
            cx.simulate_event(KeyDownEvent { keystroke: keystroke.clone(), is_held: false, prefer_character_input: false, code: KeyCode::Unknown });
            cx.simulate_event(KeyUpEvent { keystroke, code: KeyCode::Unknown });
            cx.run_until_parked();
            let copied = cx.read_from_clipboard().and_then(|c| c.text());
            assert_eq!(copied.as_deref(), Some("04821 91034"), "{key} didn't copy the code");
        }
    }

    #[test]
    fn the_mls_badge_reads_the_groups_phase() {
        let name = |uid: Uid| format!("u{uid}");
        let state = |phase, code: &'static str| {
            Some(VoiceE2ee {
                phase,
                epoch: 7,
                members: 3,
                unverified: vec![42 as Uid, 43],
                privacy_code: code.into(),
            })
        };
        assert_eq!(badge_words(&None, name).0, "Securing…");
        assert_eq!(badge_words(&state(VoiceE2eePhase::Joining, ""), name).0, "Securing…");
        assert_eq!(badge_words(&state(VoiceE2eePhase::Resyncing, ""), name).0, "Securing…");
        let (label, title) = badge_words(&state(VoiceE2eePhase::Ready, "04821 91034 55280 77319"), name);
        assert_eq!(label, "Encrypted");
        assert!(title.starts_with("End-to-end encrypted (MLS epoch 7, 3 members)"), "{title}");
        assert!(title.contains("Privacy code: 04821 91034 55280 77319"), "{title}");
        let (label_plain, title_plain) = badge_words(&state(VoiceE2eePhase::Ready, ""), name);
        assert_eq!(label_plain, "Encrypted");
        assert!(!title_plain.contains("Privacy code"), "{title_plain}");
        let (label, title) = badge_words(&state(VoiceE2eePhase::Quarantine, ""), name);
        assert_eq!((label, title.as_ref()), ("Unverified member", "Not sending: u42, u43 could not be verified"));
        assert_eq!(badge_words(&state(VoiceE2eePhase::Failed, ""), name), ("Encryption failed", "Leave and rejoin the channel".into()));
    }
}

#[cfg(test)]
mod dock_bar_tests {
    use super::*;

    #[test]
    fn align_left_switches_with_hysteresis() {
        let dock_w = 425.;
        let util_w = 257.;
        // Shift threshold = 425 + 2 * (257 + 16) = 971.
        assert!(resolve_dock_align_left(false, false, 970., dock_w, util_w));
        assert!(!resolve_dock_align_left(false, false, 971., dock_w, util_w));
        // Once left-aligned, stays left until bar_w >= 971 + 24 = 995.
        assert!(resolve_dock_align_left(true, true, 975., dock_w, util_w));
        assert!(resolve_dock_align_left(true, true, 994., dock_w, util_w));
        assert!(!resolve_dock_align_left(true, true, 995., dock_w, util_w));
        // Once centered, stays centered until bar_w < 971.
        assert!(!resolve_dock_align_left(false, true, 971., dock_w, util_w));
        assert!(resolve_dock_align_left(false, true, 970., dock_w, util_w));
    }

    struct DockBarProbe {
        bar_w: f32,
        dock_w: f32,
        util_w: f32,
        align_left_t: f32,
        main_bounds: Rc<Cell<Bounds<Pixels>>>,
        util_bounds: Rc<Cell<Bounds<Pixels>>>,
    }

    impl Render for DockBarProbe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let main_cell = self.main_bounds.clone();
            let util_cell = self.util_bounds.clone();
            let main_dock = div()
                .relative()
                .flex_none()
                .w(px(self.dock_w))
                .h(px(54.))
                .child(
                    canvas(move |b, _, _| main_cell.set(b), |_, _, _, _| {})
                        .absolute()
                        .size_full(),
                );
            let utility_dock = div()
                .relative()
                .flex_none()
                .w(px(self.util_w))
                .h(px(54.))
                .child(
                    canvas(move |b, _, _| util_cell.set(b), |_, _, _, _| {})
                        .absolute()
                        .size_full(),
                );
            dock_bar_row(self.bar_w, self.dock_w, self.util_w, self.align_left_t, main_dock, utility_dock)
                .w(px(self.bar_w))
                .h(px(54.))
        }
    }

    #[gpui::test]
    fn dock_bar_centers_slides_left_and_never_overlaps(cx: &mut gpui::TestAppContext) {
        let main_bounds = Rc::new(Cell::new(Bounds::default()));
        let util_bounds = Rc::new(Cell::new(Bounds::default()));
        let (view, cx) = cx.add_window_view(|_, _| DockBarProbe {
            bar_w: 1100.,
            dock_w: 425.,
            util_w: 257.,
            align_left_t: 0.,
            main_bounds: main_bounds.clone(),
            util_bounds: util_bounds.clone(),
        });
        cx.run_until_parked();

        // 1. Wide bar, centered: main dock sits at exact center (1100 - 425) / 2 = 337.5.
        let m = main_bounds.get();
        let u = util_bounds.get();
        assert!((f32::from(m.left()) - 337.5).abs() <= 1., "expected centered at 337.5, got {:?}", m);
        assert!((f32::from(u.right()) - 1100.).abs() <= 1., "expected right-pinned at 1100, got {:?}", u);

        // 2. Wide bar, mid-transition (align_left_t = 0.5): main dock sits halfway to left (168.75).
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.align_left_t = 0.5;
                cx.notify();
            });
        });
        cx.run_until_parked();
        let m = main_bounds.get();
        let u = util_bounds.get();
        assert!((f32::from(m.left()) - 168.75).abs() <= 1., "expected mid-slide at 168.75, got {:?}", m);
        assert!((f32::from(u.right()) - 1100.).abs() <= 1., "expected right-pinned at 1100, got {:?}", u);

        // 3. Narrow bar, left-aligned (align_left_t = 1.0): main dock flush left, utility flush right.
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.bar_w = 880.;
                v.align_left_t = 1.;
                cx.notify();
            });
        });
        cx.run_until_parked();
        let m = main_bounds.get();
        let u = util_bounds.get();
        assert!(f32::from(m.left()).abs() <= 1., "expected flush left, got {:?}", m);
        assert!((f32::from(u.right()) - 880.).abs() <= 1., "expected right-pinned at 880, got {:?}", u);
        assert!(f32::from(m.right()) + DOCK_MIN_GAP <= f32::from(u.left()), "expected clear gap: {:?} vs {:?}", m, u);

        // 4. Sudden narrow bar while still at align_left_t = 0.0: hard flex guard prevents overlap.
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.bar_w = 820.;
                v.align_left_t = 0.;
                cx.notify();
            });
        });
        cx.run_until_parked();
        let m = main_bounds.get();
        let u = util_bounds.get();
        assert!(
            f32::from(m.right()) + DOCK_MIN_GAP <= f32::from(u.left()) + 0.5,
            "islands must never overlap: main={:?} util={:?}",
            m,
            u
        );
        assert!((f32::from(u.right()) - 820.).abs() <= 1., "expected right-pinned at 820, got {:?}", u);
    }

    #[test]
    fn chrome_hover_handoff_works_in_windowed_mode_and_stays_guarded_in_fullscreen() {
        // Windowed mode: entering from the bottom causes pane.on_hover(false) before
        // dock.on_hover(true), so chrome_visible is momentarily false while win_hovered is true.
        assert!(accept_chrome_hover(true, true, false, false));
        assert!(accept_chrome_hover(true, true, false, true));
        assert!(!accept_chrome_hover(true, false, false, true));
        assert!(!accept_chrome_hover(false, true, false, true));

        // Fullscreen mode: rejects hover when off-window (stacked monitor) or when chrome is
        // already sliding away after the idle timeout, while accepting active hover onto the dock.
        assert!(!accept_chrome_hover(true, false, true, true));
        assert!(!accept_chrome_hover(true, true, true, false));
        assert!(accept_chrome_hover(true, true, true, true));
    }

    #[test]
    fn strip_animation_frame_interpolates_slot_slide_and_opacity_cleanly() {
        let strip_h = layout::tile_height(layout::STRIP_TILE_W);
        // Fully hidden: 0 height, not visible, not animating.
        let hidden = strip_animation_frame(strip_h, 0., false, 1.);
        assert_eq!(hidden.slot_h, 0.);
        assert!(!hidden.visible());
        assert!(!hidden.animating());

        // Early reveal (t = 0.10): slot starts opening, content stays transparent until past 0.12.
        let early = strip_animation_frame(strip_h, 0.10, false, 1.);
        assert!(early.visible());
        assert!(early.animating());
        assert_eq!(early.opacity, 0.);
        assert!(early.slot_h > 0. && early.slot_h < strip_h + STRIP_TOP_GAP);
        assert!(early.slide_y > 10. && early.slide_y < 14.);

        // Mid-transition (t = 0.5): monotonic halfway slot height, partial opacity & slide.
        let mid = strip_animation_frame(strip_h, 0.5, false, 1.);
        assert!(mid.animating());
        assert_eq!(mid.slot_h, ((strip_h + STRIP_TOP_GAP) * 0.5).round());
        assert!((mid.slide_y - 7.).abs() < 0.01);
        assert!(mid.opacity > 0.4 && mid.opacity < 0.5);

        // Fully settled open (windowed): exact resting height, 0 slide, full opacity, not animating.
        let open = strip_animation_frame(strip_h, 1., false, 1.);
        assert!(open.visible());
        assert!(!open.animating());
        assert_eq!(open.slot_h, (strip_h + STRIP_TOP_GAP).round());
        assert_eq!(open.slide_y, 0.);
        assert_eq!(open.opacity, 1.);

        // Fullscreen focused stream: reserves bottom clearance matching chrome visibility (16..82 px).
        let fs_chrome_hidden = strip_animation_frame(strip_h, 1., true, 0.);
        let fs_chrome_shown = strip_animation_frame(strip_h, 1., true, 1.);
        assert_eq!(fs_chrome_hidden.slot_h, (strip_h + STRIP_TOP_GAP + 16.).round());
        assert_eq!(fs_chrome_shown.slot_h, (strip_h + STRIP_TOP_GAP + 82.).round());
        assert_eq!(strip_animation_frame(strip_h, 0., true, 1.).slot_h, 0.);
    }
}
