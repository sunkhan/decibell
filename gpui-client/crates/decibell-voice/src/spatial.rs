//! Interactive 2D Spatial Audio stage (`SpatialStage`): listener centered at `(0, 0)` facing
//! `+Y` (top), with every other user connected to the current voice channel or DM call rendered
//! as a draggable avatar node around them. Moving a node updates the core's binaural spatializer
//! live and persists the peer's coordinates in `AppSettings::spatial_positions_by_uid`.
//!
//! **A press, a drag, a key** (audit 2, C-29, C-30, C-32). A press on a node is only a click until
//! the pointer has moved more than [`DRAG_THRESHOLD`] px: a click moves and saves nothing. A drag
//! keeps the node where it was grabbed (no jump of its centre under the pointer); the stage draws
//! it where the pointer is, the engine is handed its place at most once per frame drawn
//! (`actions::voice::drag_user_spatial_position`), and the settings get it once, at the release.
//! Each node is a tab stop with the client's focus ring: the arrows move the focused person by
//! [`KEY_STEP`] of the radius, Shift + arrows by [`KEY_STEP_FINE`], each step saved.

use std::cell::Cell;
use std::collections::HashMap;
use std::f32::consts::PI;
use std::rc::Rc;

use decibell_common::{UserAvatar, Watch};
use decibell_core::media::spatial::{clamp_position, describe_position};
use decibell_model::{Model, Uid, actions};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, LinkButton, Switch, title_tooltip};
use gpui::{
    Bounds, Context, DispatchPhase, FocusHandle, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PathBuilder, Pixels, Point, Render, SharedString, Window, canvas, div, point, prelude::*, px,
};

const STAGE_SIZE: f32 = 280.;
const STAGE_CENTER: f32 = STAGE_SIZE * 0.5;
const STAGE_RADIUS: f32 = 110.;
const SELF_NODE: f32 = 36.;
const PEER_NODE: f32 = 30.;
/// How far the pointer must move (px, either axis) before a press on a node is a drag, not a
/// click (the mini-player's).
const DRAG_THRESHOLD: f32 = 4.;
/// An arrow key's step, and Shift + arrow's, in stage units (the edge ring is 1).
pub const KEY_STEP: f32 = 0.1;
pub const KEY_STEP_FINE: f32 = 0.02;

/// A press on a node, and the drag it may become.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct NodeDrag {
    pub uid: Uid,
    /// Where the press was (window px).
    start: [f32; 2],
    /// The node's position less the pointer's at the press (stage units): kept while it moves.
    grab: [f32; 2],
    /// Where the node is while it is dragged; `None` while the press is still a click.
    pub pos: Option<[f32; 2]>,
    /// `pos` moved since the engine was last handed it.
    unsent: bool,
    /// A hand-over is due at the next frame.
    scheduled: bool,
}

impl NodeDrag {
    /// A press at `pointer` (window px), `at` in stage units, on the node drawn at `node`.
    pub(crate) fn press(uid: Uid, pointer: [f32; 2], at: [f32; 2], node: [f32; 2]) -> Self {
        NodeDrag { uid, start: pointer, grab: [node[0] - at[0], node[1] - at[1]], pos: None, unsent: false, scheduled: false }
    }

    /// The pointer moved to `pointer` (`at` in stage units, unclamped): whether the node moved.
    pub(crate) fn moved(&mut self, pointer: [f32; 2], at: [f32; 2]) -> bool {
        let past = (pointer[0] - self.start[0]).abs() > DRAG_THRESHOLD || (pointer[1] - self.start[1]).abs() > DRAG_THRESHOLD;
        if self.pos.is_none() && !past {
            return false;
        }
        let next = clamp_position(at[0] + self.grab[0], at[1] + self.grab[1]);
        if self.pos == Some(next) {
            return false;
        }
        self.pos = Some(next);
        self.unsent = true;
        true
    }

    /// The place to hand the engine now, once per move.
    pub(crate) fn take_unsent(&mut self) -> Option<[f32; 2]> {
        std::mem::take(&mut self.unsent).then_some(self.pos).flatten()
    }

    /// Whether a hand-over must be scheduled (none is yet).
    fn schedule(&mut self) -> bool {
        !std::mem::replace(&mut self.scheduled, true)
    }

    /// The release: where to save the node (`None`: it was a click; nothing moves or is saved).
    pub(crate) fn release(self) -> Option<[f32; 2]> {
        self.pos
    }
}

#[derive(Clone)]
struct PeerNode {
    uid: Uid,
    name: SharedString,
    pos: [f32; 2],
    speaking: bool,
    soundboard: bool,
    whispering: bool,
    has_saved: bool,
}

struct StagePeers {
    /// Peers drawn on the stage (Studio Mode senders left out while `spatial_ignore_studio_mode` is on).
    drawn: Vec<PeerNode>,
    /// All remote peers in the session (including hidden ones), sorted.
    all_uids: Vec<Uid>,
}

/// Peers drawn on the stage with their positions: the default arc stays computed over every remote
/// peer in the session (`uids`, sorted) so nobody else moves when someone enters or leaves Studio
/// Mode, then peers where `hide(uid)` is true are left off the stage (a6).
fn placed_peers(
    uids: &[Uid],
    settings: &decibell_core::config::AppSettings,
    dragged: Option<(Uid, [f32; 2])>,
    hide: impl Fn(Uid) -> bool,
) -> Vec<(Uid, [f32; 2])> {
    uids.iter()
        .copied()
        .filter(|&uid| !hide(uid))
        .map(|uid| {
            let pos = match dragged {
                Some((d, at)) if d == uid => at,
                _ => actions::voice::spatial_position_of(settings, uid, uids),
            };
            (uid, pos)
        })
        .collect()
}

/// What becomes of a press whose person is no longer drawn.
#[derive(Debug, PartialEq)]
enum PressGone {
    /// Still in the session (hidden because they entered Studio Mode with the setting on: a6,
    /// rule 9): ended as a release, the place saved if it moved (`None`: a mere press, nothing).
    Release(Option<[f32; 2]>),
    /// Gone from the session mid-drag: cancelled, so the engine gets the saved place back.
    Cancel,
    /// Gone from the session on a mere press: nothing to undo.
    Forget,
}

/// `press`'s fate once the stage is drawn from `drawn` (everyone in the session: `all`): `None`
/// while its person is still drawn.
fn press_gone(press: &NodeDrag, drawn: &[PeerNode], all: &[Uid]) -> Option<PressGone> {
    if drawn.iter().any(|peer| peer.uid == press.uid) {
        return None;
    }
    Some(if all.contains(&press.uid) {
        PressGone::Release(press.release())
    } else if press.pos.is_some() {
        PressGone::Cancel
    } else {
        PressGone::Forget
    })
}

pub struct SpatialStage {
    bounds: Rc<Cell<Bounds<Pixels>>>,
    /// A press on a node, a drag once it moves.
    press: Option<NodeDrag>,
    hovered: Option<Uid>,
    /// Each node's tab stop, by person.
    focus: HashMap<Uid, FocusHandle>,
    _watch: Watch,
}

thread_local! {
    /// With test probes on: each node's focus handle, by person.
    static NODE_FOCUS: std::cell::RefCell<HashMap<Uid, FocusHandle>> = std::cell::RefCell::new(HashMap::new());
}

/// The person whose spatial node holds the keyboard focus (with test probes on; none otherwise).
pub fn focused_node(window: &Window) -> Option<Uid> {
    NODE_FOCUS.with(|f| f.borrow().iter().find(|(_, handle)| handle.is_focused(window)).map(|(uid, _)| *uid))
}

impl SpatialStage {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let voice = &model.live.voice;
        let mut watch = Watch::new();
        watch
            .store(&model.settings, cx)
            .store(&voice.session, cx)
            .store(&voice.participants, cx)
            .event(&voice.speaking, cx, |_, _: &decibell_model::live::voice::speaking::SpeakingChanged| true)
            .event(&voice.speaking, cx, |_, _: &decibell_model::live::voice::speaking::SoundboardPlayingChanged| true)
            .event(&voice.speaking, cx, |_, _: &decibell_model::live::voice::speaking::WhisperingChanged| true)
            .people(cx, |_, _| true);
        // The nodes carry server nicknames, as the tiles do (audit2-themes T-3): a nickname that
        // arrives or changes for someone in the channel redraws the stage, nothing else the
        // roster does.
        if let Some((server, _)) = voice.session.read(cx).connected()
            && let Some(community) = model.community(server, cx)
        {
            let mut shown: Vec<(Uid, Option<SharedString>)> = Vec::new();
            watch.store_if(&community.roster, cx, move |_, roster, cx| {
                let now: Vec<(Uid, Option<SharedString>)> = Model::global(cx)
                    .live
                    .voice
                    .participants
                    .read(cx)
                    .list()
                    .iter()
                    .map(|p| (p.uid, roster.nickname(p.uid).cloned()))
                    .collect();
                let changed = now != shown;
                shown = now;
                changed
            });
        }
        // The stage closing during a drag (Esc, the popover's toggle) keeps where the node was put.
        cx.on_release(|this: &mut Self, cx| {
            if let Some(drag) = this.press.take()
                && let Some([x, y]) = drag.release()
            {
                actions::voice::set_user_spatial_position(drag.uid, x, y, cx);
            }
        })
        .detach();
        Self {
            bounds: Rc::new(Cell::new(Bounds::default())),
            press: None,
            hovered: None,
            focus: HashMap::new(),
            _watch: watch,
        }
    }

    /// A window point in stage units (`[x, y]`, the edge ring at 1; not clamped).
    fn stage_point(&self, cursor: Point<Pixels>) -> [f32; 2] {
        let b = self.bounds.get();
        let dx = f32::from(cursor.x - b.left()) - STAGE_CENTER;
        let dy = STAGE_CENTER - f32::from(cursor.y - b.top());
        [dx / STAGE_RADIUS, dy / STAGE_RADIUS]
    }

    /// The node being dragged, while it is.
    fn dragging(&self) -> Option<Uid> {
        self.press.filter(|p| p.pos.is_some()).map(|p| p.uid)
    }

    /// Hand the engine the dragged node's place (once per frame drawn).
    fn hand_over(&mut self, cx: &mut Context<Self>) {
        if let Some(drag) = &mut self.press {
            drag.scheduled = false;
            if let Some([x, y]) = drag.take_unsent() {
                actions::voice::drag_user_spatial_position(drag.uid, x, y, cx);
            }
        }
    }

    /// An arrow key on a focused node: one step that way, saved.
    fn key_step(&mut self, uid: Uid, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let keystroke = &event.keystroke;
        let m = keystroke.modifiers;
        if m.control || m.alt || m.platform || m.function {
            return false;
        }
        let (dx, dy) = match keystroke.key.as_str() {
            "left" => (-1., 0.),
            "right" => (1., 0.),
            "up" => (0., 1.),
            "down" => (0., -1.),
            _ => return false,
        };
        let step = if m.shift { KEY_STEP_FINE } else { KEY_STEP };
        let Some(peer) = self.connected_peers(cx).drawn.into_iter().find(|p| p.uid == uid) else { return false };
        let [x, y] = clamp_position(peer.pos[0] + dx * step, peer.pos[1] + dy * step);
        actions::voice::set_user_spatial_position(uid, x, y, cx);
        true
    }

    fn connected_peers(&self, cx: &Context<Self>) -> StagePeers {
        let model = Model::global(cx);
        let me = model.auth.read(cx).uid;
        let session = model.live.voice.session.read(cx);
        let speaking = model.live.voice.speaking.read(cx);
        let settings = model.settings.read(cx).get();

        let my_freq = session.frequency;
        let mut other_freq: std::collections::HashSet<Uid> = std::collections::HashSet::new();
        let mut raw: Vec<(Uid, SharedString)> = if let Some(peer) = session.call_peer {
            let name = decibell_common::user_name(peer, &SharedString::default(), cx);
            vec![(peer, name)]
        } else {
            // In a community channel each person is named as everywhere in it: their server
            // nickname, else their name (`useDisplayName`).
            let server = session.connected().map(|(server, _)| server);
            model
                .live
                .voice
                .participants
                .read(cx)
                .list()
                .iter()
                .filter(|p| p.uid > 0 && p.uid != me)
                .map(|p| {
                    if p.state.frequency != my_freq {
                        other_freq.insert(p.uid);
                    }
                    let name = decibell_common::user_name(p.uid, &p.name, cx);
                    (p.uid, decibell_common::display_name(server, p.uid, &name, cx))
                })
                .collect()
        };
        raw.sort_by_key(|(uid, _)| *uid);
        raw.dedup_by_key(|(uid, _)| *uid);

        let all_uids: Vec<Uid> = raw.iter().map(|(uid, _)| *uid).collect();
        let names: HashMap<Uid, SharedString> = raw.into_iter().collect();
        let dragged = self.press.and_then(|p| Some((p.uid, p.pos?)));
        let ignore_studio = settings.spatial_ignore_studio_mode;
        let drawn = placed_peers(&all_uids, settings, dragged, |uid| {
            (ignore_studio && session.is_studio_peer(uid)) || other_freq.contains(&uid)
        })
            .into_iter()
            .map(|(uid, pos)| {
                let name = names.get(&uid).cloned().unwrap_or_default();
                let has_saved = settings.spatial_positions_by_uid.contains_key(&uid.to_string());
                PeerNode {
                    uid,
                    name,
                    pos,
                    speaking: speaking.is_speaking(uid),
                    soundboard: speaking.is_soundboard(uid),
                    whispering: speaking.is_whispering(uid),
                    has_saved,
                }
            })
            .collect();
        StagePeers { drawn, all_uids }
    }
}

fn circle_points(cx: Pixels, cy: Pixels, radius: f32, steps: usize) -> Option<gpui::Path> {
    let mut path = PathBuilder::stroke(px(1.));
    for i in 0..=steps {
        let a = (i as f32 / steps as f32) * 2.0 * PI;
        let pt = point(cx + px(a.cos() * radius), cy + px(a.sin() * radius));
        if i == 0 {
            path.move_to(pt);
        } else {
            path.line_to(pt);
        }
    }
    path.build().ok()
}

impl Render for SpatialStage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let StagePeers { drawn: peers, all_uids } = self.connected_peers(cx);
        let any_hidden = all_uids.len() > peers.len();
        // A press or hover on a person no longer drawn goes with them (`press_gone`).
        if let Some(p) = self.press
            && let Some(gone) = press_gone(&p, &peers, &all_uids)
        {
            self.press = None;
            match gone {
                PressGone::Release(Some([x, y])) => actions::voice::set_user_spatial_position(p.uid, x, y, cx),
                PressGone::Release(None) | PressGone::Forget => {}
                PressGone::Cancel => actions::voice::cancel_spatial_drag(cx),
            }
        }
        if let Some(h) = self.hovered && !peers.iter().any(|p| p.uid == h) {
            self.hovered = None;
        }
        self.focus.retain(|uid, _| peers.iter().any(|p| p.uid == *uid));
        for peer in &peers {
            self.focus.entry(peer.uid).or_insert_with(|| cx.focus_handle().tab_index(0).tab_stop(true));
        }
        let keyboard = self.focus.iter().find(|(_, f)| f.is_focused(window)).map(|(uid, _)| *uid);
        if decibell_shell::probes::enabled() {
            NODE_FOCUS.with(|f| f.borrow_mut().clone_from(&self.focus));
        }

        let model = Model::global(cx);
        let auth = model.auth.read(cx);
        let (me, my_name) = (auth.uid, auth.username.clone().unwrap_or_else(|| "You".into()));
        let enabled = model.settings.read(cx).get().spatial_audio_enabled;
        let any_saved = peers.iter().any(|p| p.has_saved);
        let peer_uids: Vec<Uid> = peers.iter().map(|p| p.uid).collect();
        let dragging = self.dragging();

        let focused_peer = dragging
            .or(self.hovered)
            .or(keyboard)
            .and_then(|uid| peers.iter().find(|p| p.uid == uid));

        let theme = cx.theme();
        let accent = theme.color_accent;
        let accent_bright = theme.color_accent_bright;
        let success = theme.color_success;
        let soundboard_color = theme.color_soundboard;
        let whisper_color = theme.color_whisper;
        let divider = theme.color_border_divider;
        let muted = theme.color_text_muted;
        let primary = theme.color_text_primary;
        let bright = theme.color_text_bright;
        let bg_stage = theme.color_bg_primary;
        let bg_tag = theme.color_bg_secondary.opacity(0.92);
        let radius_md = theme.radius_md;
        let radius_sm = theme.radius_sm;

        // Snapshot data for the radar grid & radial tether lines painted beneath the avatars.
        let tethers: Vec<([f32; 2], bool, bool, bool, bool)> = peers
            .iter()
            .map(|p| {
                (
                    p.pos,
                    dragging == Some(p.uid) || self.hovered == Some(p.uid) || keyboard == Some(p.uid),
                    p.speaking,
                    p.soundboard,
                    p.whispering,
                )
            })
            .collect();

        let stage_bounds = self.bounds.clone();
        let grid_canvas = canvas(
            move |b, _, _| stage_bounds.set(b),
            move |bounds, _, window, _| {
                let cx_mid = bounds.left() + px(STAGE_CENTER);
                let cy_mid = bounds.top() + px(STAGE_CENTER);

                // Subtle forward listening cone (+Y, ±38°).
                let mut cone = PathBuilder::fill();
                cone.move_to(point(cx_mid, cy_mid));
                let cone_steps = 18;
                let half_angle = 38.0_f32.to_radians();
                for i in 0..=cone_steps {
                    let a = -half_angle + (i as f32 / cone_steps as f32) * (2.0 * half_angle);
                    cone.line_to(point(
                        cx_mid + px(a.sin() * STAGE_RADIUS),
                        cy_mid - px(a.cos() * STAGE_RADIUS),
                    ));
                }
                cone.close();
                if let Ok(path) = cone.build() {
                    window.paint_path(path, accent.opacity(if enabled { 0.08 } else { 0.03 }));
                }

                // Concentric distance rings at 35%, 70%, 100%.
                for (frac, alpha) in [(0.35_f32, 0.45), (0.70_f32, 0.55), (1.0_f32, 0.80)] {
                    if let Some(ring) = circle_points(cx_mid, cy_mid, STAGE_RADIUS * frac, 64) {
                        window.paint_path(ring, divider.opacity(alpha));
                    }
                }

                // Subtle horizontal & vertical axes inside the outer ring.
                let mut axes = PathBuilder::stroke(px(1.));
                axes.move_to(point(cx_mid - px(STAGE_RADIUS), cy_mid));
                axes.line_to(point(cx_mid + px(STAGE_RADIUS), cy_mid));
                axes.move_to(point(cx_mid, cy_mid - px(STAGE_RADIUS)));
                axes.line_to(point(cx_mid, cy_mid + px(STAGE_RADIUS)));
                if let Ok(path) = axes.build() {
                    window.paint_path(path, divider.opacity(0.35));
                }

                // Radial tether lines from listener center to each peer node.
                for (pos, active, speaking, sb_playing, whispering) in &tethers {
                    let mut line = PathBuilder::stroke(px(if *active { 1.5 } else { 1.0 }));
                    line.move_to(point(cx_mid, cy_mid));
                    line.line_to(point(
                        cx_mid + px(pos[0] * STAGE_RADIUS),
                        cy_mid - px(pos[1] * STAGE_RADIUS),
                    ));
                    let color = if *active {
                        accent_bright.opacity(0.65)
                    } else if *whispering {
                        whisper_color.opacity(0.60)
                    } else if *sb_playing {
                        soundboard_color.opacity(0.55)
                    } else if *speaking {
                        success.opacity(0.45)
                    } else {
                        divider.opacity(0.55)
                    };
                    if let Ok(path) = line.build() {
                        window.paint_path(path, color);
                    }
                }

                // Tiny upward facing triangle notch just above center listener avatar.
                let tip_y = cy_mid - px(SELF_NODE * 0.5 + 7.);
                let mut notch = PathBuilder::fill();
                notch.move_to(point(cx_mid, tip_y));
                notch.line_to(point(cx_mid - px(4.), tip_y + px(5.)));
                notch.line_to(point(cx_mid + px(4.), tip_y + px(5.)));
                notch.close();
                if let Ok(path) = notch.build() {
                    window.paint_path(path, if enabled { accent_bright } else { muted });
                }
            },
        )
        .absolute()
        .size_full();

        // Center listener node ("You").
        let self_node = div()
            .id("spatial-self-node")
            .absolute()
            .left(px(STAGE_CENTER - SELF_NODE * 0.5))
            .top(px(STAGE_CENTER - SELF_NODE * 0.5))
            .size(px(SELF_NODE))
            .rounded(cx.theme().avatar_radius(px(SELF_NODE)))
            .shadow(vec![gpui::BoxShadow {
                color: if enabled { accent } else { divider },
                offset: point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: px(2.),
                inset: false,
            }])
            .tooltip(title_tooltip("You (center listener)"))
            .child(UserAvatar::new(me, my_name, SELF_NODE));

        // Draggable peer avatar nodes, each a tab stop the arrows move.
        let focus_ring = cx.theme().shadow_ring.clone();
        let mut peer_elements = Vec::with_capacity(peers.len());
        for peer in &peers {
            let uid = peer.uid;
            let is_dragging = dragging == Some(uid);
            let is_hovered = self.hovered == Some(uid);
            let px_x = STAGE_CENTER + peer.pos[0] * STAGE_RADIUS;
            let px_y = STAGE_CENTER - peer.pos[1] * STAGE_RADIUS;
            let ring_color = if peer.whispering {
                whisper_color
            } else if peer.soundboard {
                soundboard_color
            } else if peer.speaking {
                success
            } else if is_dragging || is_hovered || keyboard == Some(uid) {
                accent_bright
            } else {
                divider
            };
            let ring_spread = if peer.whispering || peer.soundboard || peer.speaking || is_dragging { px(2.5) } else { px(1.5) };
            let ring = vec![gpui::BoxShadow {
                color: ring_color,
                offset: point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: ring_spread,
                inset: false,
            }];
            let focused_ring: Vec<gpui::BoxShadow> = ring.iter().chain(focus_ring.iter()).cloned().collect();
            let name = peer.name.clone();
            // The name as drawn (a nickname reaching the stage: `tests/theme_screens.rs`).
            if decibell_shell::probes::enabled() {
                decibell_shell::probes::text(format!("spatial-node-name:{uid}"), &name);
            }
            let drawn_at = peer.pos;
            let focus = self.focus.get(&uid).cloned();

            // Anchor container horizontally centered on the avatar (96 px wide so the label centers cleanly).
            const WRAP_W: f32 = 96.;
            let node = div()
                .id(("spatial-peer", uid as usize))
                .absolute()
                .left(px(px_x - WRAP_W * 0.5))
                .top(px(px_y - PEER_NODE * 0.5))
                .w(px(WRAP_W))
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .id(("spatial-peer-handle", uid as usize))
                        .when_some(focus, |this, focus| this.track_focus(&focus))
                        .relative()
                        .children(decibell_shell::probes::probe(SharedString::from(format!("spatial-node:{uid}"))))
                        .size(px(PEER_NODE))
                        .rounded(cx.theme().avatar_radius(px(PEER_NODE)))
                        .cursor(if is_dragging { gpui::CursorStyle::ClosedHand } else { gpui::CursorStyle::OpenHand })
                        .shadow(ring)
                        .focus_visible(move |style| style.shadow(focused_ring))
                        .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            let next = if *hovered { Some(uid) } else if this.hovered == Some(uid) { None } else { this.hovered };
                            if next != this.hovered {
                                this.hovered = next;
                                cx.notify();
                            }
                        }))
                        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                            if this.key_step(uid, event, cx) {
                                cx.stop_propagation();
                            }
                        }))
                        // A release over the node ends its press even before the window's
                        // listeners (registered by the frame after the press) are there.
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseUpEvent, _, cx| {
                                if let Some(drag) = this.press.take_if(|p| p.uid == uid) {
                                    if let Some([x, y]) = drag.release() {
                                        actions::voice::set_user_spatial_position(uid, x, y, cx);
                                    }
                                    cx.notify();
                                }
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if event.click_count >= 2 {
                                    // The second press of a double click: back on the arc (the
                                    // first press moved nothing).
                                    this.press = None;
                                    actions::voice::reset_spatial_positions(&[uid], cx);
                                } else {
                                    let pointer = [f32::from(event.position.x), f32::from(event.position.y)];
                                    let at = this.stage_point(event.position);
                                    this.press = Some(NodeDrag::press(uid, pointer, at, drawn_at));
                                }
                                cx.notify();
                            }),
                        )
                        .child(UserAvatar::new(uid, name.clone(), PEER_NODE)),
                )
                .child(
                    div()
                        .max_w(px(WRAP_W))
                        .rounded(radius_sm)
                        .bg(bg_tag)
                        .px_1p5()
                        .py(px(1.))
                        .child(
                            Label::new(name)
                                .size(10.5)
                                .weight(500.)
                                .color(if is_dragging || peer.speaking { bright } else { primary })
                                .truncate(),
                        ),
                );
            peer_elements.push(node);
        }

        // While a node is pressed, the window's pointer events steer it (a fast drag never drops):
        // past the threshold it follows the pointer, drawn at once and handed to the engine once
        // per frame; the release saves where it is (a click saves nothing).
        let drag_capture = self.press.map(|press| {
            let entity = cx.entity();
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    let e = entity.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture && event.pressed_button == Some(MouseButton::Left) {
                            e.update(cx, |this, cx| {
                                let at = this.stage_point(event.position);
                                let pointer = [f32::from(event.position.x), f32::from(event.position.y)];
                                let Some(drag) = this.press.as_mut().filter(|d| d.uid == press.uid) else { return };
                                if drag.moved(pointer, at) {
                                    if drag.schedule() {
                                        cx.on_next_frame(window, |this, _, cx| this.hand_over(cx));
                                    }
                                    cx.notify();
                                }
                            });
                        }
                    });
                    let e = entity.clone();
                    window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                        if phase == DispatchPhase::Capture {
                            e.update(cx, |this, cx| {
                                if let Some(drag) = this.press.take() {
                                    if let Some([x, y]) = drag.release() {
                                        actions::voice::set_user_spatial_position(drag.uid, x, y, cx);
                                    }
                                    cx.notify();
                                }
                            });
                        }
                    });
                },
            )
            .absolute()
            .size_0()
        });

        let edge_label = |text: &'static str| {
            Label::new(text)
                .font(FontRole::Meta)
                .size(9.5)
                .weight(600.)
                .tracking(0.08)
                .color(muted.opacity(0.75))
        };

        let stage = div()
            .id("spatial-stage-canvas")
            .relative()
            .children(decibell_shell::probes::probe("spatial-stage"))
            .w(px(STAGE_SIZE))
            .h(px(STAGE_SIZE))
            .rounded(radius_md)
            .border_1()
            .border_color(divider)
            .bg(bg_stage)
            .overflow_hidden()
            .when(!enabled, |this| this.opacity(0.5))
            .child(grid_canvas)
            .child(div().absolute().top(px(6.)).left_0().right_0().flex().justify_center().child(edge_label("FRONT")))
            .child(div().absolute().bottom(px(6.)).left_0().right_0().flex().justify_center().child(edge_label("BACK")))
            .child(div().absolute().left(px(8.)).top_0().bottom_0().flex().items_center().child(edge_label("L")))
            .child(div().absolute().right(px(8.)).top_0().bottom_0().flex().items_center().child(edge_label("R")))
            .child(self_node)
            .children(peer_elements)
            .children(drag_capture);

        let footer_text: SharedString = if let Some(p) = focused_peer {
            format!("{} · {}", p.name, describe_position(p.pos[0], p.pos[1])).into()
        } else if !enabled {
            "Turn on to hear positional audio — your layout is saved".into()
        } else if peers.is_empty() && any_hidden {
            "People in Studio Mode are heard as they send, not placed".into()
        } else if peers.is_empty() {
            "Others in this voice channel will appear here".into()
        } else {
            "Drag anyone around you · Double-click to reset".into()
        };
        decibell_shell::probes::text("spatial-footer", &footer_text);

        div()
            .id("spatial-audio-popover")
            .w(px(STAGE_SIZE + 28.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .border_b_1()
                    .border_color(divider)
                    .px_3p5()
                    .py_2p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::StageSpatial).size(px(15.)).color(if enabled { accent_bright } else { muted }))
                            .child(Label::new("Spatial Audio").size(13.).weight(600.).color(bright)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .when(any_saved, |this| {
                                let uids = peer_uids.clone();
                                // A tab stop that Enter / Space press (audit 2, D-20's idiom).
                                this.child(
                                    div()
                                        .id("spatial-reset-all-tip")
                                        .relative()
                                        .children(decibell_shell::probes::probe("spatial-reset-all"))
                                        .tooltip(title_tooltip("Reset positions for everyone here"))
                                        .child(
                                            LinkButton::new("spatial-reset-all", "Reset")
                                                .size(11.5)
                                                .weight(500.)
                                                .recolor()
                                                .on_click(move |_, _, cx| actions::voice::reset_spatial_positions(&uids, cx)),
                                        ),
                                )
                            })
                            .child(
                                div().relative().children(decibell_shell::probes::probe("spatial-popover-toggle")).child(
                                    Switch::new("spatial-popover-toggle", enabled)
                                        .on_toggle(move |_, _, cx| actions::voice::set_spatial_audio_enabled(!enabled, cx)),
                                ),
                            ),
                    ),
            )
            .child(div().p_3p5().pb_2p5().child(stage))
            .child(
                div()
                    .px_3p5()
                    .pb_3()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Label::new(footer_text)
                            .size(11.)
                            .color(if focused_peer.is_some() { primary } else { muted })
                            .truncate(),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The window px of a stage point (the stage's top-left at the window's origin).
    fn px_of([x, y]: [f32; 2]) -> [f32; 2] {
        [STAGE_CENTER + x * STAGE_RADIUS, STAGE_CENTER - y * STAGE_RADIUS]
    }

    fn at([x, y]: [f32; 2]) -> [f32; 2] {
        [(x - STAGE_CENTER) / STAGE_RADIUS, (STAGE_CENTER - y) / STAGE_RADIUS]
    }

    /// A press that doesn't move past the threshold is a click: the node stays and nothing is
    /// handed over or saved (audit 2, C-29: it used to jump its centre under the pointer and save).
    #[test]
    fn a_click_on_a_node_moves_and_saves_nothing() {
        let node = [0.3, 0.4];
        // Pressed 12 px off the node's centre (inside its 30 px avatar), then a 3 px wobble.
        let pointer = { let c = px_of(node); [c[0] + 12., c[1] - 9.] };
        let mut drag = NodeDrag::press(7, pointer, at(pointer), node);
        for wobble in [[1., 0.], [3., -2.], [-4., 4.], [0., 0.]] {
            let p = [pointer[0] + wobble[0], pointer[1] + wobble[1]];
            assert!(!drag.moved(p, at(p)), "a {wobble:?} px wobble moved the node");
        }
        assert_eq!(drag.take_unsent(), None);
        assert_eq!(drag.release(), None, "a click saved a position");
    }

    /// Past the threshold the node follows the pointer from where it was grabbed (no jump), the
    /// engine is handed each new place once, and the release saves the last one.
    #[test]
    fn a_drag_keeps_the_grab_offset_and_hands_each_place_over_once() {
        let node = [0.3, 0.4];
        let pointer = { let c = px_of(node); [c[0] + 12., c[1] - 9.] };
        let mut drag = NodeDrag::press(7, pointer, at(pointer), node);
        let p = [pointer[0] + 5., pointer[1]];
        assert!(drag.moved(p, at(p)));
        let moved = drag.pos.expect("dragging");
        // 5 px right of where it was: the node too, not its centre under the pointer.
        assert!((moved[0] - (node[0] + 5. / STAGE_RADIUS)).abs() < 1e-5 && (moved[1] - node[1]).abs() < 1e-5, "{moved:?}");
        assert_eq!(drag.take_unsent(), Some(moved));
        assert_eq!(drag.take_unsent(), None, "handed over twice");
        // Back inside the threshold it still follows (a drag stays a drag).
        assert!(drag.moved(pointer, at(pointer)));
        let back = drag.pos.unwrap();
        assert!((back[0] - node[0]).abs() < 1e-5 && (back[1] - node[1]).abs() < 1e-5, "{back:?}");
        // Several moves before a frame: one hand-over, of the latest.
        for dx in [10., 20., 30.] {
            let p = [pointer[0] + dx, pointer[1]];
            drag.moved(p, at(p));
        }
        let latest = drag.pos;
        assert_eq!(drag.take_unsent(), latest);
        assert_eq!(drag.take_unsent(), None);
        // Far outside the ring: clamped to the edge.
        let far = [pointer[0] + 400., pointer[1]];
        drag.moved(far, at(far));
        let edge = drag.pos.unwrap();
        assert!(((edge[0] * edge[0] + edge[1] * edge[1]).sqrt() - 1.).abs() < 1e-4, "{edge:?}");
        assert_eq!(drag.release(), Some(edge));
    }

    #[test]
    fn a_hand_over_is_scheduled_once_per_frame() {
        let mut drag = NodeDrag::press(7, [0., 0.], [0., 0.], [0., 0.]);
        assert!(drag.schedule());
        assert!(!drag.schedule(), "two hand-overs scheduled for one frame");
        drag.scheduled = false;
        assert!(drag.schedule());
    }

    /// Decision a6, rule 9: a press on a person who is hidden mid-drag (they entered Studio Mode
    /// with the setting on) ends as a release: a moved node's place is saved, a mere press saves
    /// nothing; a person gone from the session mid-drag cancels it; a drawn one keeps the press.
    #[test]
    fn a_press_on_a_person_no_longer_drawn() {
        let node = |uid| PeerNode { uid, name: SharedString::default(), pos: [0., 0.], speaking: false, soundboard: false, whispering: false, has_saved: false };
        let pointer = px_of([0.3, 0.4]);
        let press = NodeDrag::press(5, pointer, at(pointer), [0.3, 0.4]);
        let mut dragged = press;
        let to = [pointer[0] + 40., pointer[1]];
        assert!(dragged.moved(to, at(to)));
        let moved_to = dragged.pos.expect("dragged");
        // Drawn: nothing happens to the press.
        assert_eq!(press_gone(&dragged, &[node(2), node(5)], &[2, 5]), None);
        // Hidden (still in the session): a release, saved where it was dragged; a press, nothing.
        assert_eq!(press_gone(&dragged, &[node(2)], &[2, 5]), Some(PressGone::Release(Some(moved_to))));
        assert_eq!(press_gone(&press, &[node(2)], &[2, 5]), Some(PressGone::Release(None)));
        // Gone from the session: the drag cancelled, a press forgotten.
        assert_eq!(press_gone(&dragged, &[node(2)], &[2]), Some(PressGone::Cancel));
        assert_eq!(press_gone(&press, &[node(2)], &[2]), Some(PressGone::Forget));
    }

    /// Decision a6: hidden Studio Mode peers are left off the stage while everyone else keeps
    /// their exact place on the full-session arc (nobody shifts when someone enters or leaves
    /// Studio Mode).
    #[test]
    fn hidden_studio_peers_are_left_off_the_stage_without_moving_others() {
        let mut settings = decibell_core::config::AppSettings::default();
        settings.spatial_positions_by_uid.insert("8".into(), [0.4, -0.2]);
        let uids = [2, 5, 8];
        let all = placed_peers(&uids, &settings, None, |_| false);
        assert_eq!(all.len(), 3);
        let without_5 = placed_peers(&uids, &settings, None, |u| u == 5);
        assert_eq!(without_5, vec![all[0], all[2]], "leaving 5 off the stage must not move 2 or 8");
        let none = placed_peers(&uids, &settings, None, |_| true);
        assert!(none.is_empty());
    }
}
