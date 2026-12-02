//! Interactive 2D Spatial Audio stage (`SpatialStage`): listener centered at `(0, 0)` facing
//! `+Y` (top), with every other user connected to the current voice channel or DM call rendered
//! as a draggable avatar node around them. Moving a node updates the core's binaural spatializer
//! live and persists the peer's coordinates in `AppSettings::spatial_positions_by_uid`.

use std::cell::Cell;
use std::f32::consts::PI;
use std::rc::Rc;

use decibell_common::{UserAvatar, Watch};
use decibell_core::media::spatial::{clamp_position, describe_position};
use decibell_model::{Model, Uid, actions};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, Switch, title_tooltip};
use gpui::{
    Bounds, Context, DispatchPhase, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathBuilder,
    Pixels, Point, Render, SharedString, Window, canvas, div, point, prelude::*, px,
};

const STAGE_SIZE: f32 = 280.;
const STAGE_CENTER: f32 = STAGE_SIZE * 0.5;
const STAGE_RADIUS: f32 = 110.;
const SELF_NODE: f32 = 36.;
const PEER_NODE: f32 = 30.;

#[derive(Clone)]
struct PeerNode {
    uid: Uid,
    name: SharedString,
    pos: [f32; 2],
    speaking: bool,
    has_saved: bool,
}

pub struct SpatialStage {
    bounds: Rc<Cell<Bounds<Pixels>>>,
    dragging: Option<Uid>,
    hovered: Option<Uid>,
    _watch: Watch,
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
            .people(cx, |_, _| true);
        Self {
            bounds: Rc::new(Cell::new(Bounds::default())),
            dragging: None,
            hovered: None,
            _watch: watch,
        }
    }

    /// Convert a window cursor point into normalized unit-disc spatial coordinates `[x, y]`.
    fn position_at(&self, cursor: Point<Pixels>) -> [f32; 2] {
        let b = self.bounds.get();
        let dx = f32::from(cursor.x - b.left()) - STAGE_CENTER;
        let dy = STAGE_CENTER - f32::from(cursor.y - b.top());
        clamp_position(dx / STAGE_RADIUS, dy / STAGE_RADIUS)
    }

    fn connected_peers(&self, cx: &Context<Self>) -> Vec<PeerNode> {
        let model = Model::global(cx);
        let me = model.auth.read(cx).uid;
        let session = model.live.voice.session.read(cx);
        let speaking = model.live.voice.speaking.read(cx);
        let settings = model.settings.read(cx).get();

        let mut raw: Vec<(Uid, SharedString)> = if let Some(peer) = session.call_peer {
            let name = decibell_common::user_name(peer, &SharedString::default(), cx);
            vec![(peer, name)]
        } else {
            model
                .live
                .voice
                .participants
                .read(cx)
                .list()
                .iter()
                .filter(|p| p.uid > 0 && p.uid != me)
                .map(|p| (p.uid, decibell_common::user_name(p.uid, &p.name, cx)))
                .collect()
        };
        raw.sort_by_key(|(uid, _)| *uid);
        raw.dedup_by_key(|(uid, _)| *uid);

        let uids: Vec<Uid> = raw.iter().map(|(uid, _)| *uid).collect();
        raw.into_iter()
            .map(|(uid, name)| {
                let pos = actions::voice::spatial_position_of(settings, uid, &uids);
                let has_saved = settings.spatial_positions_by_uid.contains_key(&uid.to_string());
                PeerNode { uid, name, pos, speaking: speaking.is_speaking(uid), has_saved }
            })
            .collect()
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
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx);
        let auth = model.auth.read(cx);
        let (me, my_name) = (auth.uid, auth.username.clone().unwrap_or_else(|| "You".into()));
        let enabled = model.settings.read(cx).get().spatial_audio_enabled;
        let peers = self.connected_peers(cx);
        let any_saved = peers.iter().any(|p| p.has_saved);
        let peer_uids: Vec<Uid> = peers.iter().map(|p| p.uid).collect();

        // Clear stale dragging/hover state if that peer left the channel.
        if let Some(d) = self.dragging && !peers.iter().any(|p| p.uid == d) {
            self.dragging = None;
        }
        if let Some(h) = self.hovered && !peers.iter().any(|p| p.uid == h) {
            self.hovered = None;
        }

        let focused_peer = self
            .dragging
            .or(self.hovered)
            .and_then(|uid| peers.iter().find(|p| p.uid == uid));

        let theme = cx.theme();
        let accent = theme.color_accent;
        let accent_bright = theme.color_accent_bright;
        let success = theme.color_success;
        let divider = theme.color_border_divider;
        let muted = theme.color_text_muted;
        let primary = theme.color_text_primary;
        let bright = theme.color_text_bright;
        let bg_stage = theme.color_bg_primary;
        let bg_tag = theme.color_bg_secondary.opacity(0.92);
        let radius_md = theme.radius_md;
        let radius_sm = theme.radius_sm;

        // Snapshot data for the radar grid & radial tether lines painted beneath the avatars.
        let tethers: Vec<([f32; 2], bool, bool)> = peers
            .iter()
            .map(|p| (p.pos, self.dragging == Some(p.uid) || self.hovered == Some(p.uid), p.speaking))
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
                for (pos, active, speaking) in &tethers {
                    let mut line = PathBuilder::stroke(px(if *active { 1.5 } else { 1.0 }));
                    line.move_to(point(cx_mid, cy_mid));
                    line.line_to(point(
                        cx_mid + px(pos[0] * STAGE_RADIUS),
                        cy_mid - px(pos[1] * STAGE_RADIUS),
                    ));
                    let color = if *active {
                        accent_bright.opacity(0.65)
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
            .rounded(radius_md)
            .shadow(vec![gpui::BoxShadow {
                color: if enabled { accent } else { divider },
                offset: point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: px(2.),
                inset: false,
            }])
            .tooltip(title_tooltip("You (center listener)"))
            .child(UserAvatar::new(me, my_name, SELF_NODE));

        // Draggable peer avatar nodes.
        let mut peer_elements = Vec::with_capacity(peers.len());
        for peer in &peers {
            let uid = peer.uid;
            let is_dragging = self.dragging == Some(uid);
            let is_hovered = self.hovered == Some(uid);
            let px_x = STAGE_CENTER + peer.pos[0] * STAGE_RADIUS;
            let px_y = STAGE_CENTER - peer.pos[1] * STAGE_RADIUS;
            let ring_color = if peer.speaking {
                success
            } else if is_dragging || is_hovered {
                accent_bright
            } else {
                divider
            };
            let ring_spread = if peer.speaking || is_dragging { px(2.5) } else { px(1.5) };
            let name = peer.name.clone();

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
                        .size(px(PEER_NODE))
                        .rounded(radius_md)
                        .cursor(if is_dragging { gpui::CursorStyle::ClosedHand } else { gpui::CursorStyle::OpenHand })
                        .shadow(vec![gpui::BoxShadow {
                            color: ring_color,
                            offset: point(px(0.), px(0.)),
                            blur_radius: px(0.),
                            spread_radius: ring_spread,
                            inset: false,
                        }])
                        .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            let next = if *hovered { Some(uid) } else if this.hovered == Some(uid) { None } else { this.hovered };
                            if next != this.hovered {
                                this.hovered = next;
                                cx.notify();
                            }
                        }))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if event.click_count >= 2 {
                                    this.dragging = None;
                                    actions::voice::reset_spatial_positions(&[uid], cx);
                                } else {
                                    this.dragging = Some(uid);
                                    let [x, y] = this.position_at(event.position);
                                    actions::voice::set_user_spatial_position(uid, x, y, cx);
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

        // Window-level capture listeners while dragging any peer node so fast drags never drop.
        let drag_capture = self.dragging.map(|drag_uid| {
            let entity = cx.entity();
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    let e = entity.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                        if phase == DispatchPhase::Capture && event.pressed_button == Some(MouseButton::Left) {
                            let _ = e.update(cx, |this, cx| {
                                if this.dragging == Some(drag_uid) {
                                    let [x, y] = this.position_at(event.position);
                                    actions::voice::set_user_spatial_position(drag_uid, x, y, cx);
                                }
                            });
                        }
                    });
                    let e = entity.clone();
                    window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                        if phase == DispatchPhase::Capture {
                            let _ = e.update(cx, |this, cx| {
                                if this.dragging.take().is_some() {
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
        } else if peers.is_empty() {
            "Others in this voice channel will appear here".into()
        } else {
            "Drag anyone around you · Double-click to reset".into()
        };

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
                                this.child(
                                    div()
                                        .id("spatial-reset-all")
                                        .cursor_pointer()
                                        .text_color(accent_bright)
                                        .hover(move |s| s.text_color(accent))
                                        .tooltip(title_tooltip("Reset positions for everyone here"))
                                        .on_click(move |_, _, cx| actions::voice::reset_spatial_positions(&uids, cx))
                                        .child(Label::new("Reset").size(11.5).weight(500.)),
                                )
                            })
                            .child(
                                Switch::new("spatial-popover-toggle", enabled)
                                    .on_toggle(move |_, _, cx| actions::voice::set_spatial_audio_enabled(!enabled, cx)),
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
