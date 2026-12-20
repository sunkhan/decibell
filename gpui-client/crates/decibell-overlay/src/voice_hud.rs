//! Voice HUD overlay view: 2 layouts (`Vertical`, `AvatarsOnly`), 3 participant
//! chrome styles (`Card`, `Pills`, `Transparent`), crisp flat speaking rings, monochrome
//! `STUDIO` / semantic `LIVE` & mute badges, optional channel header with ping dot, and the
//! restrained `"You're muted"` cue with optional shortcut chip.

use std::collections::HashMap;

use decibell_common::UserAvatar;
use decibell_core::config::{
    OverlayLayout, OverlaySettings, VoiceOverlayDisplayMode, VoiceOverlayStyle,
};
use decibell_core::hotkeys::Action;
use decibell_model::Model;
use decibell_model::ids::Uid;
use decibell_model::live::hotkeys::{bindings as hotkey_bindings, combo_label};
use decibell_model::live::voice::speaking::SpeakingChanged;
use decibell_model::live::voice::stats::{LatencyLevel, latency_level};
use decibell_ui::motion::{self, EASE_OUT, POP, Transition};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label};
use gpui::{
    AnyElement, App, Context, Entity, Hsla, IntoElement, Pixels, Render, SharedString, Size,
    Subscription, Window, div, prelude::*, px, size,
};

use crate::placement::is_right_aligned;
use crate::state::{OverlayParticipant, OverlayRuntimeState, select_voice_participants};

/// Fixed compact Small avatar diameter shared across Voice HUD, Edit Canvas, and Settings preview.
pub(crate) const OVERLAY_AVATAR_PX: f32 = 24.0;

const OUTER_CLEARANCE: f32 = 2.0;
const DPI_SAFETY_SLACK: f32 = 4.0;
const SPEAKING_TRANSITION: Transition = Transition::new(90, EASE_OUT);
const ENTER_TRANSITION: Transition = Transition::new(160, POP);
const IDLE_PARTICIPANT_OPACITY: f32 = 0.50;
const IDLE_AVATAR_VEIL_ALPHA: f32 = 0.28;

pub(crate) fn should_dim_idle(display_mode: VoiceOverlayDisplayMode) -> bool {
    display_mode != VoiceOverlayDisplayMode::OnlySpeaking
}

pub(crate) fn idle_participant_opacity(display_mode: VoiceOverlayDisplayMode, speak_t: f32) -> f32 {
    if !should_dim_idle(display_mode) {
        return 1.0;
    }
    IDLE_PARTICIPANT_OPACITY + (1.0 - IDLE_PARTICIPANT_OPACITY) * speak_t.clamp(0.0, 1.0)
}

pub(crate) fn idle_avatar_veil_alpha(display_mode: VoiceOverlayDisplayMode, speak_t: f32) -> f32 {
    if !should_dim_idle(display_mode) {
        return 0.0;
    }
    IDLE_AVATAR_VEIL_ALPHA * (1.0 - speak_t.clamp(0.0, 1.0))
}

/// Single-source-of-truth outer box size for an avatar wrapped in `p(1.5 * scale) + border_2()`.
pub(crate) fn avatar_box_px(scale: f32) -> f32 {
    OVERLAY_AVATAR_PX * scale + 3.0 * scale + 4.0
}

fn vertical_row_pad_y(compact: bool, voice_style: VoiceOverlayStyle, scale: f32) -> f32 {
    match voice_style {
        VoiceOverlayStyle::Transparent => (if compact { 2.0 } else { 2.5 }) * scale,
        VoiceOverlayStyle::Card | VoiceOverlayStyle::Pills => {
            (if compact { 3.0 } else { 4.5 }) * scale
        }
    }
}

fn vertical_row_gap(compact: bool, voice_style: VoiceOverlayStyle, scale: f32) -> f32 {
    match voice_style {
        VoiceOverlayStyle::Card => (if compact { 2.0 } else { 3.0 }) * scale,
        VoiceOverlayStyle::Pills => (if compact { 4.0 } else { 5.0 }) * scale,
        VoiceOverlayStyle::Transparent => (if compact { 4.0 } else { 6.0 }) * scale,
    }
}

fn vertical_row_height(
    compact: bool,
    voice_style: VoiceOverlayStyle,
    show_avatars: bool,
    scale: f32,
) -> f32 {
    let pad_y = vertical_row_pad_y(compact, voice_style, scale);
    let pill_border = if voice_style == VoiceOverlayStyle::Pills {
        2.0
    } else {
        0.0
    };
    let core_h = if show_avatars {
        avatar_box_px(scale)
    } else {
        (if compact { 18.0 } else { 20.0 }) * scale
    };
    (core_h + pad_y * 2.0 + pill_border).ceil()
}

fn vertical_header_height(compact: bool, voice_style: VoiceOverlayStyle, scale: f32) -> f32 {
    match voice_style {
        VoiceOverlayStyle::Card => ((if compact { 22.0 } else { 26.0 }) * scale).ceil(),
        VoiceOverlayStyle::Pills => ((if compact { 22.0 } else { 25.0 }) * scale).ceil(),
        VoiceOverlayStyle::Transparent => ((if compact { 16.0 } else { 18.0 }) * scale).ceil(),
    }
}

fn overflow_height(scale: f32) -> f32 {
    (22.0 * scale).ceil()
}

fn shell_pad(compact: bool, voice_style: VoiceOverlayStyle, scale: f32) -> f32 {
    match voice_style {
        VoiceOverlayStyle::Card => (if compact { 6.0 } else { 8.0 }) * scale,
        VoiceOverlayStyle::Pills | VoiceOverlayStyle::Transparent => 4.0 * scale,
    }
}

fn bound_mute_combo(cx: &App) -> Option<String> {
    let settings = Model::global(cx).settings.read(cx).get();
    hotkey_bindings(settings)
        .into_iter()
        .find(|b| b.action == Action::ToggleMute && !b.keys.is_empty())
        .map(|b| combo_label(&b.keys))
}

fn shadowed_label(
    text: impl Into<SharedString>,
    size_px: f32,
    weight: f32,
    color: Hsla,
    role: FontRole,
    shadowed: bool,
) -> AnyElement {
    let text: SharedString = text.into();
    if !shadowed {
        return Label::new(text)
            .font(role)
            .size(size_px)
            .weight(weight)
            .color(color)
            .truncate()
            .into_any_element();
    }
    div()
        .relative()
        .min_w_0()
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .left_0()
                .top(px(1.0))
                .right_0()
                .child(
                    Label::new(text.clone())
                        .font(role)
                        .size(size_px)
                        .weight(weight)
                        .color(gpui::hsla(0., 0., 0., 0.90))
                        .truncate(),
                ),
        )
        .child(
            Label::new(text)
                .font(role)
                .size(size_px)
                .weight(weight)
                .color(color)
                .truncate(),
        )
        .into_any_element()
}

/// Computes a snug window size for the Voice HUD so the GPU swapchain stays minimal while
/// guaranteeing rendered rows and borders never clip.
pub fn estimate_voice_hud_size(
    settings: &OverlaySettings,
    row_count: usize,
    overflow: usize,
    has_muted_cue: bool,
) -> Size<Pixels> {
    let s = settings.clamped();
    let scale = s.style.scale;
    let compact = s.style.compact;
    let voice_style = s.voice.style;
    let pad = shell_pad(compact, voice_style, scale);
    let gap = vertical_row_gap(compact, voice_style, scale);
    let card_border = if voice_style == VoiceOverlayStyle::Card {
        2.0
    } else {
        0.0
    };
    let av_box = avatar_box_px(scale);
    let header_h = if s.voice.show_channel_header {
        vertical_header_height(compact, voice_style, scale)
    } else {
        0.0
    };
    let cue_h = if has_muted_cue {
        (36.0 * scale).ceil()
    } else {
        0.0
    };

    let (w, h) = match s.voice.layout {
        OverlayLayout::Vertical => {
            let row_h = vertical_row_height(compact, voice_style, s.voice.show_avatars, scale);
            let mut width = if s.voice.show_names {
                254.0 * scale
            } else {
                av_box + 46.0 * scale
            };
            if has_muted_cue {
                width = width.max(256.0 * scale);
            }
            let overflow_h = if overflow > 0 {
                overflow_height(scale)
            } else {
                0.0
            };
            let content_h = row_count as f32 * row_h
                + row_count.saturating_sub(1) as f32 * gap
                + if overflow > 0 && row_count > 0 {
                    gap + overflow_h
                } else {
                    overflow_h
                };
            let header_block = if header_h > 0.0 {
                header_h + if content_h > 0.0 { gap } else { 0.0 }
            } else {
                0.0
            };
            let total_h =
                OUTER_CLEARANCE * 2.0 + card_border + pad * 2.0 + header_block + content_h + cue_h
                    + DPI_SAFETY_SLACK;
            (width, total_h)
        }
        OverlayLayout::AvatarsOnly => {
            let chip = av_box + 6.0 * scale;
            let items = row_count.max(1) as f32;
            let overflow_w = if overflow > 0 { 34.0 * scale } else { 0.0 };
            let item_gap = if voice_style == VoiceOverlayStyle::Transparent {
                10.0 * scale
            } else {
                6.0 * scale
            };
            let mut width = (OUTER_CLEARANCE * 2.0
                + card_border
                + pad * 2.0
                + items * chip
                + (items - 1.0) * item_gap
                + overflow_w)
                .clamp(64.0 * scale, 720.0 * scale);
            if has_muted_cue {
                width = width.max(256.0 * scale);
            }
            let header_block = if header_h > 0.0 {
                header_h + gap
            } else {
                0.0
            };
            let total_h = OUTER_CLEARANCE * 2.0
                + card_border
                + pad * 2.0
                + header_block
                + chip
                + cue_h
                + DPI_SAFETY_SLACK;
            (width, total_h)
        }
    };

    size(px(w.ceil()), px(h.ceil().max(40.0)))
}

/// Cached per-participant row view subscribing to keyed `SpeakingChanged` only for its own uid.
struct VoiceRowView {
    uid: Uid,
    data: OverlayParticipant,
    layout: OverlayLayout,
    voice_style: VoiceOverlayStyle,
    display_mode: VoiceOverlayDisplayMode,
    show_avatars: bool,
    show_names: bool,
    compact: bool,
    right_aligned: bool,
    scale: f32,
    _speaking_sub: Subscription,
}

impl VoiceRowView {
    fn new(
        data: OverlayParticipant,
        settings: &OverlaySettings,
        cx: &mut Context<Self>,
    ) -> Self {
        let uid = data.uid;
        let speaking = Model::global(cx).live.voice.speaking.clone();
        let _speaking_sub = cx.subscribe(&speaking, move |this, _, ev: &SpeakingChanged, cx| {
            if ev.uid == uid {
                this.data.speaking = ev.speaking;
                if ev.speaking {
                    this.data.held_visible = true;
                }
                cx.notify();
            }
        });
        Self {
            uid,
            data,
            layout: settings.voice.layout,
            voice_style: settings.voice.style,
            display_mode: settings.voice.display_mode,
            show_avatars: settings.voice.show_avatars,
            show_names: settings.voice.show_names,
            compact: settings.style.compact,
            right_aligned: is_right_aligned(settings.voice.placement.anchor),
            scale: settings.style.scale,
            _speaking_sub,
        }
    }

    fn sync(&mut self, data: OverlayParticipant, settings: &OverlaySettings, cx: &mut Context<Self>) {
        let layout = settings.voice.layout;
        let voice_style = settings.voice.style;
        let display_mode = settings.voice.display_mode;
        let show_avatars = settings.voice.show_avatars;
        let show_names = settings.voice.show_names;
        let compact = settings.style.compact;
        let right_aligned = is_right_aligned(settings.voice.placement.anchor);
        let scale = settings.style.scale;
        if self.data != data
            || self.layout != layout
            || self.voice_style != voice_style
            || self.display_mode != display_mode
            || self.show_avatars != show_avatars
            || self.show_names != show_names
            || self.compact != compact
            || self.right_aligned != right_aligned
            || (self.scale - scale).abs() > f32::EPSILON
        {
            self.data = data;
            self.layout = layout;
            self.voice_style = voice_style;
            self.display_mode = display_mode;
            self.show_avatars = show_avatars;
            self.show_names = show_names;
            self.compact = compact;
            self.right_aligned = right_aligned;
            self.scale = scale;
            cx.notify();
        }
    }
}

impl Render for VoiceRowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let speak_t = motion::transition(
            window,
            cx,
            ("ov-speak", self.uid as u64),
            if self.data.speaking { 1.0 } else { 0.0 },
            SPEAKING_TRANSITION,
        );
        let enter_t = motion::transition_from(
            window,
            cx,
            ("ov-row-in", self.uid as u64),
            0.0,
            1.0,
            ENTER_TRANSITION,
        );
        let theme = cx.theme();
        let is_transparent = self.voice_style == VoiceOverlayStyle::Transparent;
        let is_pills = self.voice_style == VoiceOverlayStyle::Pills;

        let scale = self.scale;
        let avatar_sz = OVERLAY_AVATAR_PX * scale;
        let dim_idle = should_dim_idle(self.display_mode);
        let activity_opacity = idle_participant_opacity(self.display_mode, speak_t);
        let veil_alpha = idle_avatar_veil_alpha(self.display_mode, speak_t);
        let ring_color = theme.color_success.opacity(speak_t);
        let muted = self.data.state.muted || self.data.state.server_muted;
        let deafened = self.data.state.deafened || self.data.state.server_deafened;
        let suppressed = self.data.state.suppressed;
        let icon_sz = (12.0 * scale).max(10.0);

        let pill_bg = motion::mix(theme.t_sidebar, theme.t_raised, speak_t).opacity(0.94);
        let pill_border = motion::mix(theme.t_border, theme.color_success.opacity(0.75), speak_t);
        let avatar_radius = theme.avatar_radius(px(avatar_sz));
        let make_avatar = || {
            div()
                .relative()
                .rounded(avatar_radius)
                .overflow_hidden()
                .child(UserAvatar::new(self.uid, self.data.name.clone(), avatar_sz))
                .when(veil_alpha > 0.01, |el| {
                    el.child(
                        div()
                            .absolute()
                            .inset_0()
                            .bg(theme.t_sidebar.opacity(veil_alpha)),
                    )
                })
        };

        let avatar_el = self.show_avatars.then(|| {
            div()
                .flex_none()
                .rounded(avatar_radius + px(2.0))
                .p(px(1.5 * scale))
                .border_2()
                .border_color(ring_color)
                .when(is_transparent, |this| this.shadow(theme.shadow_raised.clone()))
                .child(make_avatar())
        });

        let badges = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.0 * scale))
            .when(self.data.studio && self.show_names, |this| {
                this.child(
                    div()
                        .rounded(theme.radius_sm)
                        .bg(if is_transparent {
                            theme.t_raised.opacity(0.84)
                        } else {
                            theme.t_high
                        })
                        .border_1()
                        .border_color(theme.t_border)
                        .px(px(4.5 * scale))
                        .py(px(1.5 * scale))
                        .child(
                            Label::new("STUDIO")
                                .font(FontRole::Meta)
                                .size((9.0 * scale).max(8.0))
                                .weight(600.)
                                .color(theme.color_text_primary),
                        ),
                )
            })
            .when(self.data.streaming && self.show_names, |this| {
                this.child(
                    div()
                        .rounded(theme.radius_sm)
                        .bg(theme.color_live)
                        .px(px(4.5 * scale))
                        .py(px(1.5 * scale))
                        .child(
                            Label::new("LIVE")
                                .font(FontRole::Meta)
                                .size((9.0 * scale).max(8.0))
                                .weight(700.)
                                .color(theme.color_av_fg),
                        ),
                )
            })
            .when(deafened, |this| {
                this.child(
                    Icon::new(IconName::StageHeadphonesOff)
                        .size(px(icon_sz))
                        .stroke_width(2.2)
                        .color(theme.color_error),
                )
            })
            .when(!deafened && muted, |this| {
                this.child(
                    Icon::new(IconName::StageMicOff)
                        .size(px(icon_sz))
                        .stroke_width(2.2)
                        .color(theme.color_error),
                )
            })
            .when(suppressed, |this| {
                this.child(
                    Icon::new(IconName::StageSpeakerMuted)
                        .size(px(icon_sz))
                        .stroke_width(2.2)
                        .color(theme.color_warning),
                )
            });

        let pad_x = (if is_transparent {
            2.0
        } else if self.compact {
            6.0
        } else {
            8.0
        }) * scale;

        let name_color = if is_transparent && !dim_idle {
            motion::mix(theme.color_text_primary, theme.color_text_bright, speak_t)
        } else {
            motion::mix(theme.color_text_secondary, theme.color_text_bright, speak_t)
        };
        let name_el = self.show_names.then(|| {
            div().min_w_0().flex_1().overflow_hidden().child(shadowed_label(
                self.data.name.clone(),
                (if self.compact { 12.0 } else { 12.5 }) * scale,
                if self.data.speaking { 600. } else { 500. },
                name_color,
                FontRole::Sans,
                is_transparent,
            ))
        });

        let inner = match self.layout {
            OverlayLayout::AvatarsOnly => {
                let mut tile = div()
                    .relative()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(theme.avatar_radius(px(avatar_sz)) + px(4.0))
                    .p(px(1.5 * scale))
                    .when(!is_transparent, |this| {
                        this.bg(pill_bg)
                            .border_1()
                            .border_color(pill_border)
                            .shadow(theme.shadow_raised.clone())
                    })
                    .when(is_transparent, |this| {
                        this.border_2()
                            .border_color(ring_color)
                            .shadow(theme.shadow_raised.clone())
                    });
                tile = tile
                    .child(make_avatar())
                    .when(deafened || muted, |this| {
                        this.child(
                            div()
                                .absolute()
                                .right(px(-2.0))
                                .bottom(px(-2.0))
                                .rounded_full()
                                .bg(theme.t_sidebar)
                                .border_1()
                                .border_color(theme.t_border)
                                .p(px(2.0))
                                .child(
                                    Icon::new(if deafened {
                                        IconName::StageHeadphonesOff
                                    } else {
                                        IconName::StageMicOff
                                    })
                                    .size(px(10.0 * scale))
                                    .stroke_width(2.4)
                                    .color(theme.color_error),
                                ),
                        )
                    })
                    .when(self.data.streaming && self.show_names, |this| {
                        this.child(
                            div()
                                .absolute()
                                .left(px(-2.0))
                                .bottom(px(-2.0))
                                .size(px(8.0 * scale))
                                .rounded_full()
                                .bg(theme.color_live)
                                .border_1()
                                .border_color(theme.t_sidebar),
                        )
                    });
                tile
            }
            OverlayLayout::Vertical => {
                let row_h = vertical_row_height(
                    self.compact,
                    self.voice_style,
                    self.show_avatars,
                    scale,
                );
                let mut row = div()
                    .relative()
                    .flex()
                    .h(px(row_h))
                    .w_full()
                    .items_center()
                    .gap(px(8.0 * scale))
                    .rounded(theme.radius_md)
                    .px(px(pad_x));
                if is_pills {
                    row = row
                        .bg(pill_bg)
                        .border_1()
                        .border_color(pill_border)
                        .shadow(theme.shadow_raised.clone());
                } else if !is_transparent {
                    // Card style: borderless row illuminated by subtle sage wash + 2px edge rail.
                    row = row
                        .bg(theme.color_success.opacity(0.075 * speak_t))
                        .when(speak_t > 0.01, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .top(px(5.0 * scale))
                                    .bottom(px(5.0 * scale))
                                    .w(px(2.0))
                                    .rounded_full()
                                    .bg(theme.color_success.opacity(speak_t))
                                    .when(self.right_aligned, |r| r.right_0())
                                    .when(!self.right_aligned, |r| r.left_0()),
                            )
                        });
                }
                if self.right_aligned {
                    row = row
                        .justify_end()
                        .child(badges)
                        .children(name_el)
                        .children(avatar_el);
                } else {
                    row = row
                        .children(avatar_el)
                        .children(name_el)
                        .child(badges);
                }
                row
            }
        };

        inner.opacity(enter_t * activity_opacity)
    }
}

/// Top-level Voice HUD overlay window view.
pub struct VoiceHudView {
    runtime: Entity<OverlayRuntimeState>,
    rows: HashMap<Uid, Entity<VoiceRowView>>,
    _subs: Vec<Subscription>,
}

impl VoiceHudView {
    pub fn new(runtime: Entity<OverlayRuntimeState>, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let _subs = vec![
            cx.observe(&runtime, |_, _, cx| cx.notify()),
            cx.observe(&model.settings, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.session, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.participants, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.stats, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.streams, |_, _, cx| cx.notify()),
        ];
        Self {
            runtime,
            rows: HashMap::new(),
            _subs,
        }
    }
}

impl Render for VoiceHudView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let settings = model.settings.read(cx).get().overlay.clamped();
        let voice_style = settings.voice.style;
        let is_card = voice_style == VoiceOverlayStyle::Card;
        let is_pills = voice_style == VoiceOverlayStyle::Pills;
        let is_transparent = voice_style == VoiceOverlayStyle::Transparent;
        let scale = settings.style.scale;
        let compact = settings.style.compact;
        let right_aligned = is_right_aligned(settings.voice.placement.anchor);

        let now = OverlayRuntimeState::now(cx);
        let my_uid = model.auth.read(cx).uid;

        let (channel_label, server_id, muted_speaking, call_peer) = {
            let s = model.live.voice.session.read(cx);
            let label: SharedString = if let (Some(srv), Some(ch)) = (s.server, s.channel.as_ref()) {
                model
                    .community(srv, cx)
                    .and_then(|c| c.channels.read(cx).get(ch).map(|info| info.name.clone()))
                    .unwrap_or_else(|| ch.clone())
            } else if let Some(peer) = s.call_peer {
                let name = model.name_of(peer, &SharedString::default(), cx);
                if name.is_empty() {
                    "DM Call".into()
                } else {
                    name
                }
            } else {
                "Voice".into()
            };
            (label, s.server, s.muted_speaking, s.call_peer)
        };

        let latency_ms = model.live.voice.stats.read(cx).latency_ms;
        let participants = model.live.voice.participants.read(cx).list().to_vec();
        let streaming_owners: Option<Vec<Uid>> =
            model.live.voice.session.read(cx).connected().map(|key| {
                model
                    .live
                    .voice
                    .streams
                    .read(cx)
                    .in_channel(&key)
                    .map(|info| info.owner_uid)
                    .collect()
            });
        let session_ref = model.live.voice.session.read(cx);

        let (selected, overflow) = {
            let rt = self.runtime.read(cx);
            select_voice_participants(
                &participants,
                my_uid,
                muted_speaking,
                settings.voice.show_self_muted_cue,
                settings.voice.display_mode,
                settings.voice.max_users as usize,
                &rt.speaking,
                now,
                |uid, fallback| model.display_name(server_id, uid, fallback, cx),
                |uid| {
                    streaming_owners
                        .as_ref()
                        .is_some_and(|list| list.contains(&uid))
                },
                |uid| session_ref.is_studio_peer(uid),
            )
        };

        let mut active_uids = Vec::with_capacity(selected.len());
        let mut row_views = Vec::with_capacity(selected.len());
        for p in selected {
            active_uids.push(p.uid);
            let entity = if let Some(existing) = self.rows.get(&p.uid) {
                let entity = existing.clone();
                entity.update(cx, |row, cx| row.sync(p, &settings, cx));
                entity
            } else {
                let entity = cx.new(|cx| VoiceRowView::new(p, &settings, cx));
                self.rows.insert(entity.read(cx).uid, entity.clone());
                entity
            };
            row_views.push(entity);
        }
        self.rows.retain(|uid, _| active_uids.contains(uid));

        let show_muted_cue = muted_speaking && settings.voice.show_self_muted_cue;
        let mute_key = if show_muted_cue {
            bound_mute_combo(cx)
        } else {
            None
        };
        let pulse = if show_muted_cue {
            motion::transition_from(window, cx, "ov-muted-cue", 0.92, 1.0, ENTER_TRANSITION)
        } else {
            1.0
        };
        let panel_scale =
            motion::transition_from(window, cx, "ov-voice-pop", 0.96, 1.0, ENTER_TRANSITION);
        let theme = cx.theme();
        let pad = shell_pad(compact, voice_style, scale);
        let gap = vertical_row_gap(compact, voice_style, scale);
        let header_h = vertical_header_height(compact, voice_style, scale);

        let overall_opacity = settings.style.opacity.clamp(0.15, 1.0);
        let container_bg = if is_card {
            motion::mix(theme.t_sidebar, theme.t_raised, 0.35).opacity(0.94)
        } else {
            gpui::transparent_black()
        };
        let container_border = if is_card {
            theme.t_border
        } else {
            gpui::transparent_black()
        };

        let dot_color = match latency_ms.map(latency_level) {
            Some(LatencyLevel::Good) => theme.color_success,
            Some(LatencyLevel::Fair) => theme.color_warning,
            Some(LatencyLevel::Poor) => theme.color_error,
            None => theme.color_text_muted,
        };
        let ping_text = latency_ms.map(|ms| format!("{ms} ms")).unwrap_or_default();
        let _ = call_peer;

        let header = settings.voice.show_channel_header.then(|| {
            if is_transparent {
                div()
                    .flex()
                    .h(px(header_h))
                    .items_center()
                    .gap(px(6.0 * scale))
                    .px(px(2.0 * scale))
                    .child(
                        div()
                            .size(px(6.0 * scale))
                            .flex_none()
                            .rounded_full()
                            .bg(dot_color),
                    )
                    .child(shadowed_label(
                        channel_label,
                        (11.0 * scale).max(9.5),
                        600.,
                        theme.color_text_primary,
                        FontRole::Sans,
                        true,
                    ))
                    .when(!ping_text.is_empty(), |this| {
                        this.child(shadowed_label(
                            ping_text,
                            (10.0 * scale).max(9.0),
                            500.,
                            dot_color,
                            FontRole::Meta,
                            true,
                        ))
                    })
                    .into_any_element()
            } else if is_pills {
                div()
                    .flex()
                    .h(px(header_h))
                    .flex_none()
                    .items_center()
                    .gap(px(6.0 * scale))
                    .rounded(theme.radius_md)
                    .bg(theme.t_sidebar.opacity(0.94))
                    .border_1()
                    .border_color(theme.t_border)
                    .shadow(theme.shadow_raised.clone())
                    .px(px(8.0 * scale))
                    .child(
                        div()
                            .size(px(6.0 * scale))
                            .flex_none()
                            .rounded_full()
                            .bg(dot_color),
                    )
                    .child(
                        Label::new(channel_label)
                            .size((11.0 * scale).max(9.5))
                            .weight(600.)
                            .color(theme.color_text_primary),
                    )
                    .when(!ping_text.is_empty(), |this| {
                        this.child(
                            Label::new(ping_text)
                                .font(FontRole::Meta)
                                .size((10.0 * scale).max(9.0))
                                .color(dot_color),
                        )
                    })
                    .into_any_element()
            } else {
                // Card + Vertical / AvatarsOnly: full-width header with hairline t_divider rule.
                div()
                    .flex()
                    .h(px(header_h))
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0 * scale))
                    .px(px(2.0 * scale))
                    .pb(px(4.0 * scale))
                    .border_b_1()
                    .border_color(theme.t_divider)
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap(px(6.0 * scale))
                            .child(
                                div()
                                    .size(px(6.0 * scale))
                                    .flex_none()
                                    .rounded_full()
                                    .bg(dot_color),
                            )
                            .child(
                                Label::new(channel_label)
                                    .size((11.5 * scale).max(10.0))
                                    .weight(600.)
                                    .color(theme.color_text_primary)
                                    .truncate(),
                            ),
                    )
                    .when(!ping_text.is_empty(), |this| {
                        this.child(
                            Label::new(ping_text)
                                .font(FontRole::Meta)
                                .size((10.5 * scale).max(9.0))
                                .color(dot_color),
                        )
                    })
                    .into_any_element()
            }
        });

        let overflow_el = |text: String| -> AnyElement {
            let h = overflow_height(scale);
            if is_transparent {
                div()
                    .flex()
                    .h(px(h))
                    .items_center()
                    .child(shadowed_label(
                        text,
                        (10.5 * scale).max(9.0),
                        500.,
                        theme.color_text_primary,
                        FontRole::Meta,
                        true,
                    ))
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .h(px(h))
                    .items_center()
                    .px(px(6.0 * scale))
                    .rounded(theme.radius_sm)
                    .bg(theme.t_high)
                    .border_1()
                    .border_color(theme.t_border)
                    .child(
                        Label::new(text)
                            .font(FontRole::Meta)
                            .size((10.0 * scale).max(9.0))
                            .color(theme.color_text_muted),
                    )
                    .into_any_element()
            }
        };

        let body_el: AnyElement = match settings.voice.layout {
            OverlayLayout::Vertical => div()
                .flex()
                .flex_col()
                .w_full()
                .gap(px(gap))
                .when(right_aligned, |this| this.items_end())
                .children(header)
                .children(row_views)
                .when(overflow > 0, |this| {
                    this.child(overflow_el(format!("+{overflow} more")))
                })
                .into_any_element(),
            OverlayLayout::AvatarsOnly => div()
                .flex()
                .flex_col()
                .gap(px(gap))
                .when(right_aligned, |this| this.items_end())
                .children(header)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(if is_transparent { 10.0 * scale } else { 6.0 * scale }))
                        .children(row_views)
                        .when(overflow > 0, |this| {
                            this.child(overflow_el(format!("+{overflow}")))
                        }),
                )
                .into_any_element(),
        };

        let muted_cue = show_muted_cue.then(|| {
            div()
                .mt(px(gap))
                .flex()
                .flex_none()
                .items_center()
                .gap(px(7.0 * scale))
                .rounded(theme.radius_md)
                .bg(theme.t_raised.opacity(0.95))
                .border_1()
                .border_color(theme.color_error.opacity(0.45))
                .shadow(theme.shadow_raised.clone())
                .px(px(10.0 * scale))
                .py(px(5.0 * scale))
                .opacity(pulse)
                .child(
                    Icon::new(IconName::StageMicOff)
                        .size(px(13.0 * scale))
                        .stroke_width(2.2)
                        .color(theme.color_error),
                )
                .child(
                    Label::new("You're muted")
                        .size((12.0 * scale).max(10.0))
                        .weight(500.)
                        .color(theme.color_text_bright),
                )
                .when_some(mute_key, |this, key| {
                    this.child(
                        div()
                            .rounded(theme.radius_sm)
                            .bg(theme.t_high)
                            .border_1()
                            .border_color(theme.t_border)
                            .px(px(5.0 * scale))
                            .py(px(2.0 * scale))
                            .child(
                                Label::new(key)
                                    .font(FontRole::Meta)
                                    .size((9.5 * scale).max(8.5))
                                    .color(theme.color_text_primary),
                            ),
                    )
                })
        });

        let center = gpui::point(
            window.viewport_size().width * 0.5,
            window.viewport_size().height * 0.5,
        );
        window.with_scene_scale(center, panel_scale, |_| {
            div()
                .size_full()
                .flex()
                .flex_col()
                .when(right_aligned, |this| this.items_end())
                .p(px(OUTER_CLEARANCE))
                .gap(px(4.0 * scale))
                .opacity(overall_opacity)
                .child(
                    div()
                        .when(is_card, |this| {
                            this.w_full()
                                .p(px(pad))
                                .rounded(theme.radius_lg)
                                .bg(container_bg)
                                .border_1()
                                .border_color(container_border)
                                .shadow(theme.shadow_float.clone())
                        })
                        .when(!is_card, |this| this.p(px(pad)))
                        .child(body_el),
                )
                .children(muted_cue)
                .into_any_element()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_size_grows_linearly_and_covers_all_rows() {
        for style in [
            VoiceOverlayStyle::Card,
            VoiceOverlayStyle::Pills,
            VoiceOverlayStyle::Transparent,
        ] {
            for show_avatars in [true, false] {
                let mut s = OverlaySettings::default();
                s.voice.style = style;
                s.voice.layout = OverlayLayout::Vertical;
                s.voice.show_avatars = show_avatars;
                s.voice.show_names = !show_avatars;
                s.voice.show_channel_header = true;

                let h1 = f32::from(estimate_voice_hud_size(&s, 1, 0, false).height);
                let h7 = f32::from(estimate_voice_hud_size(&s, 7, 0, false).height);
                let h12 = f32::from(estimate_voice_hud_size(&s, 12, 1, true).height);

                let row_h = vertical_row_height(false, style, show_avatars, 1.0);
                let gap = vertical_row_gap(false, style, 1.0);
                let header_h = vertical_header_height(false, style, 1.0);
                let pad = shell_pad(false, style, 1.0);
                let card_border = if style == VoiceOverlayStyle::Card {
                    2.0
                } else {
                    0.0
                };
                let needed_7 =
                    OUTER_CLEARANCE * 2.0 + card_border + pad * 2.0 + header_h + gap + 7.0 * row_h + 6.0 * gap;

                assert!(
                    h7 >= needed_7,
                    "style={style:?} show_avatars={show_avatars}: h7={h7} < needed_7={needed_7}"
                );
                assert!(h7 > h1);
                assert!(h12 > h7);
            }
        }
    }

    #[test]
    fn idle_dimming_applies_only_when_all_participants_can_be_shown() {
        let eps = 1e-5;
        for (mode, expect_dim) in [
            (VoiceOverlayDisplayMode::OnlySpeaking, false),
            (VoiceOverlayDisplayMode::SpeakingFirst, true),
            (VoiceOverlayDisplayMode::All, true),
        ] {
            let o0 = idle_participant_opacity(mode, 0.0);
            let o_mid = idle_participant_opacity(mode, 0.5);
            let o1 = idle_participant_opacity(mode, 1.0);
            let v0 = idle_avatar_veil_alpha(mode, 0.0);
            let v_mid = idle_avatar_veil_alpha(mode, 0.5);
            let v1 = idle_avatar_veil_alpha(mode, 1.0);

            if expect_dim {
                assert!((o0 - IDLE_PARTICIPANT_OPACITY).abs() < eps);
                assert!((o_mid - 0.75).abs() < eps);
                assert!((o1 - 1.0).abs() < eps);
                assert!((v0 - IDLE_AVATAR_VEIL_ALPHA).abs() < eps);
                assert!((v_mid - IDLE_AVATAR_VEIL_ALPHA * 0.5).abs() < eps);
                assert!(v1.abs() < eps);
            } else {
                assert!((o0 - 1.0).abs() < eps);
                assert!((o_mid - 1.0).abs() < eps);
                assert!((o1 - 1.0).abs() < eps);
                assert!(v0.abs() < eps);
                assert!(v_mid.abs() < eps);
                assert!(v1.abs() < eps);
            }
        }
    }
}
