//! The Soundboard popover opened from the user panel island's Soundboard button.
//!
//! Compact hardware-pad deck (`360px` wide) matching Decibell's Pure Black tokens:
//! - Left-click triggers `SOUNDBOARD_PLAY_REQ` (clicking the same pad again re-triggers
//!   immediately for a DJ effect; clicking different pads overlaps them) with a live
//!   soundboard-blue progress sweep along the pad's bottom edge.
//! - Right-click (or the top-right hover headphones button) auditions locally without
//!   broadcasting, highlighted with an accent progress sweep and `LOCAL` tag.
//! - Hover pin button pins/unpins favorite clips per server (`AppSettings::soundboard_favorites`),
//!   surfacing a `PINNED` section and a quick pinned-only filter beside search.
//! - Contextual bottom micro-inspector shows hovered clip metadata (name, uploader, duration, gain).
//! - Footer provides mute-all, a filled master volume slider with 100% unity snap/reset, and a
//!   dynamic Stop button while playback is active.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use decibell_common::Watch;
use decibell_core::events::{CoreEvent, SoundboardSoundPayload};
use decibell_model::live::voice::speaking::SoundboardPlayingChanged;
use decibell_model::stores::overlays::modal;
use decibell_model::stores::permissions::perm;
use decibell_model::{Model, ServerId, actions};
use decibell_text::input::{InputEvent, InputState, TextInput};
use decibell_ui::{
    ActiveTheme as _, FontRole, Icon, IconName, Label, Slider, TextField, title_tooltip,
};
use gpui::Focusable as _;
use gpui::{
    AnyElement, BoxShadow, ClickEvent, Context, Entity, Hsla, IntoElement, MouseButton,
    MouseDownEvent, Render, ScrollHandle, SharedString, Subscription, Task, Window, div, point,
    prelude::*, px, relative,
};

const POPOVER_WIDTH: f32 = 360.0;
const PAD_WIDTH: f32 = 108.0;
const PAD_HEIGHT: f32 = 56.0;
const TICK_INTERVAL: Duration = Duration::from_millis(33);

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlayMode {
    Broadcast,
    Preview,
}

#[derive(Clone, Copy)]
struct ActivePlay {
    mode: PlayMode,
    started: Instant,
    duration_ms: u32,
}

impl ActivePlay {
    fn progress(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.started).as_secs_f32();
        let total = (self.duration_ms.max(1) as f32) / 1000.0;
        (elapsed / total).clamp(0.0, 1.0)
    }

    fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started).as_millis() >= u128::from(self.duration_ms)
    }
}

fn format_duration(ms: i32) -> SharedString {
    let secs = (ms.max(0) as f32) / 1000.0;
    if secs >= 10.0 {
        SharedString::from(format!("{secs:.0}s"))
    } else {
        SharedString::from(format!("{secs:.1}s"))
    }
}

/// Three crisp animated EQ bars driven by elapsed wall-clock phase (0 allocations).
fn eq_bars(elapsed_secs: f32, max_h: f32, bar_w: f32, color: Hsla) -> impl IntoElement {
    let phases = [0.0f32, 1.85, 3.6];
    let speeds = [10.5f32, 12.8, 9.2];
    div()
        .flex()
        .items_end()
        .gap(px(1.5))
        .h(px(max_h))
        .children((0..3).map(|i| {
            let wave = ((elapsed_secs * speeds[i] + phases[i]).sin() * 0.5 + 0.5).clamp(0.0, 1.0);
            let h = (max_h * (0.28 + 0.72 * wave)).round().max(2.0);
            div().w(px(bar_w)).h(px(h)).rounded_full().bg(color)
        }))
}

fn section_header(title: &'static str, count: usize, muted: Hsla, faint: Hsla) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_1p5()
        .px(px(2.))
        .child(
            Label::new(title)
                .font(FontRole::Section)
                .size(10.)
                .weight(600.)
                .tracking(0.06)
                .color(muted),
        )
        .child(
            Label::new(SharedString::from(count.to_string()))
                .font(FontRole::Mono)
                .size(9.5)
                .color(faint),
        )
}

pub struct SoundboardPopover {
    server: Option<ServerId>,
    search: Entity<InputState>,
    scroll: ScrollHandle,
    favorites_only: bool,
    hovered_sound: Option<i64>,
    active_plays: HashMap<i64, ActivePlay>,
    anim_epoch: Instant,
    tick_task: Option<Task<()>>,
    _watch: Watch,
    _sb_sub: Option<Subscription>,
    _meta_sub: Option<Subscription>,
    _search_sub: Subscription,
    _answers_sub: Subscription,
}

impl SoundboardPopover {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let server = model.live.voice.session.read(cx).connected().map(|(s, _)| s);
        let search = cx.new(|cx| InputState::single_line(window, cx).placeholder("Search sounds…"));
        let _search_sub = cx.subscribe(&search, |_, _, e: &InputEvent, cx| {
            if *e == InputEvent::Change {
                cx.notify();
            }
        });

        let mut watch = Watch::new();
        let me = model.auth.read(cx).uid;
        watch
            .store(&model.live.voice.session, cx)
            .store(&model.live.voice.participants, cx)
            .store(&model.settings, cx)
            .store(&model.communities, cx)
            .event(&model.live.voice.speaking, cx, move |_, e: &SoundboardPlayingChanged| e.uid == me);

        let _answers_sub = cx.subscribe(&model.answers, move |this: &mut Self, _, ev: &CoreEvent, cx| {
            match ev {
                CoreEvent::SoundboardPlayEvent(p)
                    if p.uid == me
                        && this.server.is_some_and(|s| s == ServerId::from_wire(&p.server_id)) =>
                {
                    this.start_play(p.sound_id, p.duration_ms, PlayMode::Broadcast, cx);
                }
                CoreEvent::SoundboardPlayRejected(p)
                    if this.server.is_some_and(|s| s == ServerId::from_wire(&p.server_id))
                        && this
                            .active_plays
                            .get(&p.sound_id)
                            .is_some_and(|a| a.mode == PlayMode::Broadcast) =>
                {
                    this.active_plays.remove(&p.sound_id);
                    if this.active_plays.is_empty() {
                        this.tick_task = None;
                    }
                    cx.notify();
                }
                _ => {}
            }
        });

        let mut _sb_sub = None;
        let mut _meta_sub = None;
        if let Some(srv) = server
            && let Some(comm) = model.community(srv, cx)
        {
            if !comm.soundboard.read(cx).loaded {
                actions::soundboard::list_soundboard(srv, cx);
            }
            _sb_sub = Some(cx.observe(&comm.soundboard, |_, _, cx| cx.notify()));
            _meta_sub = Some(cx.observe(&comm.meta, |_, _, cx| cx.notify()));
        }

        Self {
            server,
            search,
            scroll: ScrollHandle::new(),
            favorites_only: false,
            hovered_sound: None,
            active_plays: HashMap::new(),
            anim_epoch: Instant::now(),
            tick_task: None,
            _watch: watch,
            _sb_sub,
            _meta_sub,
            _search_sub,
            _answers_sub,
        }
    }

    fn sync_server(&mut self, server: Option<ServerId>, cx: &mut Context<Self>) {
        if self.server == server {
            return;
        }
        self.server = server;
        self.hovered_sound = None;
        self.active_plays.clear();
        self.tick_task = None;
        self._sb_sub = None;
        self._meta_sub = None;
        if let Some(srv) = server
            && let Some(comm) = Model::global(cx).community(srv, cx)
        {
            if !comm.soundboard.read(cx).loaded {
                actions::soundboard::list_soundboard(srv, cx);
            }
            self._sb_sub = Some(cx.observe(&comm.soundboard, |_, _, cx| cx.notify()));
            self._meta_sub = Some(cx.observe(&comm.meta, |_, _, cx| cx.notify()));
        }
    }

    fn start_play(&mut self, sound_id: i64, duration_ms: i32, mode: PlayMode, cx: &mut Context<Self>) {
        if mode == PlayMode::Preview {
            self.active_plays.retain(|_, p| p.mode != PlayMode::Preview);
        }
        self.active_plays.insert(
            sound_id,
            ActivePlay {
                mode,
                started: Instant::now(),
                duration_ms: duration_ms.max(250) as u32,
            },
        );
        self.ensure_ticker(cx);
        cx.notify();
    }

    fn ensure_ticker(&mut self, cx: &mut Context<Self>) {
        if self.tick_task.is_some() || self.active_plays.is_empty() {
            return;
        }
        let weak = cx.weak_entity();
        self.tick_task = Some(cx.spawn(async move |_, cx| loop {
            cx.background_executor().timer(TICK_INTERVAL).await;
            let keep = weak
                .update(cx, |this, cx| {
                    let now = Instant::now();
                    this.active_plays.retain(|_, p| !p.finished(now));
                    let active = !this.active_plays.is_empty();
                    if !active {
                        this.tick_task = None;
                    }
                    cx.notify();
                    active
                })
                .unwrap_or(false);
            if !keep {
                break;
            }
        }));
    }

    fn stop_all(&mut self, cx: &mut Context<Self>) {
        actions::soundboard::stop_all_playback();
        self.active_plays.clear();
        self.tick_task = None;
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pad(
        &self,
        sound: &SoundboardSoundPayload,
        srv_id: ServerId,
        can_play: bool,
        disabled_reason: Option<&'static str>,
        is_fav: bool,
        now: Instant,
        elapsed_secs: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let sb_blue = theme.color_soundboard;
        let accent = theme.color_accent;
        let accent_bright = theme.color_accent_bright;
        let accent_mid = theme.color_accent_mid;
        let bg_card = theme.color_bg_light;
        let bg_pad = theme.color_bg_lighter;
        let bg_pad_hover = theme.color_surface_hover;
        let border = theme.color_border;
        let text_bright = theme.color_text_bright;
        let text_primary = theme.color_text_primary;
        let text_secondary = theme.color_text_secondary;
        let text_muted = theme.color_text_muted;
        let text_faint = theme.color_text_faint;
        let warning = theme.color_warning;
        let radius_md = theme.radius_md;
        let radius_sm = theme.radius_sm;

        let sid = sound.id;
        let dur_ms = sound.duration_ms;
        let dur_label = format_duration(dur_ms);
        let emoji = (!sound.emoji.is_empty()).then(|| SharedString::from(sound.emoji.clone()));
        let name = SharedString::from(sound.name.clone());
        let group_name = SharedString::from(format!("sb-tile-{sid}"));

        let active = self.active_plays.get(&sid).copied().filter(|p| !p.finished(now));
        let is_broadcast = active.is_some_and(|p| p.mode == PlayMode::Broadcast);
        let is_preview = active.is_some_and(|p| p.mode == PlayMode::Preview);

        let (pad_bg, pad_border) = if is_broadcast {
            (sb_blue.opacity(0.13), sb_blue.opacity(0.60))
        } else if is_preview {
            (accent.opacity(0.12), accent.opacity(0.58))
        } else {
            (bg_pad, border)
        };

        let pad_bevel = vec![BoxShadow {
            color: if is_broadcast {
                sb_blue.opacity(0.18)
            } else if is_preview {
                accent.opacity(0.16)
            } else {
                gpui::hsla(0., 0., 1., 0.035)
            },
            offset: point(px(0.), px(1.)),
            blur_radius: px(0.),
            spread_radius: px(0.),
            inset: true,
        }];

        let tip = if can_play {
            SharedString::from(format!("Play {} ({}) — right-click to preview", sound.name, dur_label))
        } else {
            SharedString::from(disabled_reason.unwrap_or("Unavailable"))
        };

        let s_preview_rclick = sound.clone();
        let s_preview_btn = sound.clone();

        let top_row = div()
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .gap_1()
            .h(px(19.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(match emoji {
                        Some(em) => Label::new(em)
                            .size(16.)
                            .line_height(16.)
                            .emoji(16.)
                            .into_any_element(),
                        None => Icon::new(IconName::SettingsMusic)
                            .size(px(14.))
                            .color(if is_broadcast {
                                sb_blue
                            } else if is_preview {
                                accent_bright
                            } else {
                                text_muted
                            })
                            .into_any_element(),
                    })
                    .when(is_broadcast, |this| this.child(eq_bars(elapsed_secs, 10., 2., sb_blue)))
                    .when(is_preview, |this| {
                        this.child(
                            div()
                                .rounded(px(3.))
                                .bg(accent_mid)
                                .px_1()
                                .py(px(0.5))
                                .child(
                                    Label::new("LOCAL")
                                        .font(FontRole::Mono)
                                        .size(8.5)
                                        .weight(600.)
                                        .line_height(9.)
                                        .color(accent_bright),
                                ),
                        )
                    }),
            )
            // Resting duration + pin dot (hidden on group hover so action buttons replace cleanly)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(3.))
                    .when(!is_preview, |el| el.group_hover(group_name.clone(), |st| st.invisible()))
                    .when(is_preview, |el| el.invisible())
                    .when(is_fav, |this| {
                        this.child(div().size(px(4.)).rounded_full().bg(warning))
                    })
                    .child(
                        Label::new(dur_label)
                            .font(FontRole::Mono)
                            .size(9.5)
                            .color(text_faint)
                            .nowrap(),
                    ),
            )
            // Overlaid top-right micro-actions (Pin + Local Audition) — zero layout impact on title
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .when(!is_preview, |el| {
                        el.invisible().group_hover(group_name.clone(), |st| st.visible())
                    })
                    .child(
                        div()
                            .id(("sb-tile-pin", sid as u64))
                            .flex()
                            .size(px(19.))
                            .items_center()
                            .justify_center()
                            .rounded(radius_sm)
                            .border_1()
                            .border_color(if is_fav { warning.opacity(0.45) } else { border })
                            .bg(bg_card)
                            .cursor_pointer()
                            .hover(move |st| st.bg(bg_pad_hover))
                            .tooltip(title_tooltip(if is_fav {
                                "Unpin sound"
                            } else {
                                "Pin sound to top"
                            }))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                actions::soundboard::toggle_soundboard_favorite(srv_id, sid, cx);
                            })
                            .child(
                                Icon::new(IconName::ChatPin)
                                    .size(px(10.))
                                    .color(if is_fav { warning } else { text_muted }),
                            ),
                    )
                    .child(
                        div()
                            .id(("sb-tile-prev", sid as u64))
                            .flex()
                            .size(px(19.))
                            .items_center()
                            .justify_center()
                            .rounded(radius_sm)
                            .border_1()
                            .border_color(if is_preview { accent } else { border })
                            .bg(if is_preview { accent_mid } else { bg_card })
                            .cursor_pointer()
                            .hover(move |st| st.bg(if is_preview { accent_mid } else { bg_pad_hover }))
                            .tooltip(title_tooltip("Preview locally (only you hear it)"))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                actions::soundboard::preview_sound(srv_id, s_preview_btn.clone(), cx);
                                this.start_play(sid, dur_ms, PlayMode::Preview, cx);
                            }))
                            .child(
                                Icon::new(IconName::StageHeadphones)
                                    .size(px(10.))
                                    .color(if is_preview { accent_bright } else { text_secondary }),
                            ),
                    ),
            );

        let progress_bar = active.map(|p| {
            let frac = p.progress(now);
            let bar_color = match p.mode {
                PlayMode::Broadcast => sb_blue,
                PlayMode::Preview => accent,
            };
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .h(px(2.))
                .bg(gpui::hsla(0., 0., 1., 0.06))
                .child(div().h_full().w(relative(frac)).bg(bar_color))
        });

        div()
            .id(("sb-tile", sid as u64))
            .group(group_name)
            .relative()
            .overflow_hidden()
            .flex()
            .flex_col()
            .justify_between()
            .w(px(PAD_WIDTH))
            .h(px(PAD_HEIGHT))
            .rounded(radius_md)
            .border_1()
            .border_color(pad_border)
            .bg(pad_bg)
            .shadow(pad_bevel)
            .px_2()
            .py_1p5()
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                let next = if *hovered {
                    Some(sid)
                } else if this.hovered_sound == Some(sid) {
                    None
                } else {
                    this.hovered_sound
                };
                if next != this.hovered_sound {
                    this.hovered_sound = next;
                    cx.notify();
                }
            }))
            .when(can_play, |el| {
                el.cursor_pointer()
                    .when(!is_broadcast && !is_preview, |el| {
                        el.hover(move |st| st.bg(bg_pad_hover).border_color(accent.opacity(0.38)))
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        actions::soundboard::play_soundboard(srv_id, sid, cx);
                        this.start_play(sid, dur_ms, PlayMode::Broadcast, cx);
                    }))
            })
            .when(!can_play, |el| el.opacity(0.58).cursor_default())
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    actions::soundboard::preview_sound(srv_id, s_preview_rclick.clone(), cx);
                    this.start_play(sid, dur_ms, PlayMode::Preview, cx);
                }),
            )
            .tooltip(title_tooltip(tip))
            .child(top_row)
            .child(
                div().min_w_0().w_full().child(
                    Label::new(name)
                        .font(FontRole::Sans)
                        .size(11.5)
                        .weight(500.)
                        .line_height(14.)
                        .color(if is_broadcast || is_preview {
                            text_bright
                        } else {
                            text_primary
                        })
                        .truncate(),
                ),
            )
            .children(progress_bar)
            .into_any_element()
    }
}

impl Render for SoundboardPopover {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let session = model.live.voice.session.read(cx);
        let connected = session.connected();
        let server = connected.as_ref().map(|(s, _)| *s);
        let channel = connected.as_ref().map(|(_, c)| c.clone());
        let me = model.auth.read(cx).uid;
        self.sync_server(server, cx);

        let now = Instant::now();
        self.active_plays.retain(|_, p| !p.finished(now));
        let elapsed_secs = now.saturating_duration_since(self.anim_epoch).as_secs_f32();

        let my_participant_state = model
            .live
            .voice
            .participants
            .read(cx)
            .list()
            .iter()
            .find(|p| p.uid == me)
            .map(|p| p.state)
            .unwrap_or_default();

        let (sounds, server_name, can_manage) = match server {
            Some(srv) => {
                let (sounds, server_name) = model
                    .community(srv, cx)
                    .map(|c| {
                        (
                            c.soundboard.read(cx).sounds.clone(),
                            c.meta.read(cx).name.clone(),
                        )
                    })
                    .unwrap_or_default();
                let manage = model.has_permission(srv, perm::MANAGE_SOUNDBOARD, cx)
                    || model.has_permission(srv, perm::MANAGE_SERVER, cx);
                (sounds, server_name, manage)
            }
            None => (Vec::new(), SharedString::default(), false),
        };

        let disabled_reason: Option<&'static str> = match (server, channel.as_ref()) {
            (Some(srv), Some(ch)) => {
                if my_participant_state.server_muted || my_participant_state.server_deafened {
                    Some("Server-muted here — right-click to preview locally.")
                } else if !model.channel_permission(srv, ch, perm::SPEAK, cx) {
                    Some("No speak permission here — right-click to preview locally.")
                } else if !model.channel_permission(srv, ch, perm::USE_SOUNDBOARD, cx) {
                    Some("Soundboard disabled in this channel — right-click to preview.")
                } else {
                    None
                }
            }
            _ => Some("Join a voice channel to play soundboards."),
        };

        let settings = model.settings.read(cx).get();
        let master_pct = (settings.soundboard_master_volume.clamp(0.0, 2.0) * 100.0).round() as f32;
        let muted_all = settings.soundboard_muted_all;

        let fav_set: HashSet<i64> = server
            .and_then(|srv| settings.soundboard_favorites.get(&srv.wire()))
            .map(|ids| ids.iter().copied().collect())
            .unwrap_or_default();
        let active_fav_count = sounds.iter().filter(|s| fav_set.contains(&s.id)).count();

        let own_playing = model.live.voice.speaking.read(cx).is_soundboard(me);
        let any_broadcast =
            own_playing || self.active_plays.values().any(|p| p.mode == PlayMode::Broadcast);
        let any_active_play = own_playing || !self.active_plays.is_empty();

        let raw_query = self.search.read(cx).value().to_string();
        let query = raw_query.trim().to_ascii_lowercase();
        let filtered: Vec<SoundboardSoundPayload> = sounds
            .iter()
            .filter(|s| {
                if self.favorites_only && !fav_set.contains(&s.id) {
                    return false;
                }
                if query.is_empty() {
                    true
                } else {
                    s.name.to_ascii_lowercase().contains(&query)
                        || s.emoji.contains(&query)
                        || s.uploader_name.to_ascii_lowercase().contains(&query)
                }
            })
            .cloned()
            .collect();

        let hovered_clip = self
            .hovered_sound
            .and_then(|id| sounds.iter().find(|s| s.id == id))
            .cloned();

        let search_style = TextField::input_style(FontRole::Sans, 12., 1.35, cx);
        let search_focused = self.search.read(cx).focus_handle(cx).is_focused(window);

        let theme = cx.theme();
        let sb_blue = theme.color_soundboard;
        let accent = theme.color_accent;
        let accent_bright = theme.color_accent_bright;
        let bg_darkest = theme.color_bg_darkest;
        let bg_dark = theme.color_bg_dark;
        let bg_card = theme.color_bg_light;
        let bg_lighter = theme.color_bg_lighter;
        let bg_hover = theme.color_surface_hover;
        let border = theme.color_border;
        let divider = theme.color_border_divider;
        let text_bright = theme.color_text_bright;
        let text_primary = theme.color_text_primary;
        let text_secondary = theme.color_text_secondary;
        let text_muted = theme.color_text_muted;
        let text_faint = theme.color_text_faint;
        let warning = theme.color_warning;
        let error = theme.color_error;
        let radius_md = theme.radius_md;
        let radius_sm = theme.radius_sm;
        let shadow_ring = theme.shadow_ring.clone();

        // 1. Compact Single-Row Header
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(divider)
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .flex_1()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .size(px(22.))
                            .items_center()
                            .justify_center()
                            .rounded(radius_sm)
                            .border_1()
                            .border_color(if any_broadcast { sb_blue.opacity(0.55) } else { border })
                            .bg(if any_broadcast { sb_blue.opacity(0.14) } else { bg_lighter })
                            .child(if any_broadcast {
                                eq_bars(elapsed_secs, 10., 2., sb_blue).into_any_element()
                            } else {
                                Icon::new(IconName::SettingsMusic)
                                    .size(px(12.))
                                    .color(text_secondary)
                                    .into_any_element()
                            }),
                    )
                    .child(
                        Label::new("Soundboard")
                            .font(FontRole::Display)
                            .size(12.5)
                            .weight(600.)
                            .color(text_bright)
                            .nowrap(),
                    )
                    .when(!server_name.is_empty(), |this| {
                        this.child(
                            div().min_w_0().child(
                                Label::new(SharedString::from(format!("· {server_name}")))
                                    .size(11.)
                                    .color(text_faint)
                                    .truncate(),
                            ),
                        )
                    })
                    .when(!sounds.is_empty(), |this| {
                        this.child(
                            div()
                                .flex_none()
                                .rounded(radius_sm)
                                .border_1()
                                .border_color(divider)
                                .bg(bg_lighter)
                                .px_1p5()
                                .py(px(1.))
                                .child(
                                    Label::new(SharedString::from(sounds.len().to_string()))
                                        .font(FontRole::Mono)
                                        .size(10.)
                                        .line_height(11.)
                                        .color(text_muted)
                                        .nowrap(),
                                ),
                        )
                    }),
            )
            .when_some(server.filter(|_| can_manage), |this, srv| {
                this.child(
                    div()
                        .id("sb-popover-manage")
                        .group("sb-popover-manage")
                        .flex()
                        .flex_none()
                        .h_6()
                        .items_center()
                        .gap_1()
                        .rounded(radius_sm)
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .px_2()
                        .cursor_pointer()
                        .hover(move |s| s.bg(bg_hover).border_color(border))
                        .tooltip(title_tooltip("Manage server soundboards"))
                        .on_click(move |_: &ClickEvent, _, cx| {
                            crate::state::VoiceUi::global(cx)
                                .update(cx, |u, cx| u.close_popover(cx));
                            let model = Model::global(cx).clone();
                            model.nav.update(cx, |n, cx| n.set_active_server(Some(srv), cx));
                            model.overlays.update(cx, |o, cx| {
                                o.open_modal(modal::SERVER_SETTINGS, cx);
                            });
                        })
                        .child(
                            Icon::new(IconName::SettingsGear)
                                .size(px(12.))
                                .color(text_secondary)
                                .group_hover("sb-popover-manage", text_primary),
                        )
                        .child(
                            Label::new("Manage")
                                .size(11.)
                                .weight(500.)
                                .color(text_secondary)
                                .nowrap(),
                        ),
                )
            });

        // 2. Compact Search + Pinned Filter Strip
        let search_strip = (!sounds.is_empty()).then(|| {
            let has_query = !raw_query.is_empty();
            let search_entity = self.search.clone();
            let fav_active = self.favorites_only;
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .px(px(10.))
                .py_2()
                .border_b_1()
                .border_color(divider)
                .child(
                    div()
                        .id("sb-popover-search")
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .h_7()
                        .items_center()
                        .gap_1p5()
                        .rounded(radius_md)
                        .border_1()
                        .border_color(if search_focused { accent } else { border })
                        .bg(bg_darkest)
                        .px_2()
                        .when(search_focused, |this| this.shadow(shadow_ring))
                        .child(
                            Icon::new(IconName::ComposerSearch)
                                .size(px(12.5))
                                .color(text_muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(TextInput::new(&self.search, search_style)),
                        )
                        .when(has_query, |this| {
                            this.child(
                                div()
                                    .id("sb-search-clear")
                                    .group("sb-search-clear")
                                    .flex()
                                    .flex_none()
                                    .size_4()
                                    .items_center()
                                    .justify_center()
                                    .rounded(radius_sm)
                                    .cursor_pointer()
                                    .tooltip(title_tooltip("Clear search"))
                                    .on_click(move |_, _, cx| {
                                        search_entity.update(cx, |s, cx| s.clear(cx));
                                    })
                                    .child(
                                        Icon::new(IconName::ComposerX)
                                            .size(px(11.))
                                            .stroke_width(2.2)
                                            .color(text_muted)
                                            .group_hover("sb-search-clear", text_primary),
                                    ),
                            )
                        }),
                )
                .child(
                    div()
                        .id("sb-fav-filter")
                        .flex()
                        .flex_none()
                        .h_7()
                        .items_center()
                        .gap_1()
                        .rounded(radius_md)
                        .border_1()
                        .border_color(if fav_active {
                            warning.opacity(0.45)
                        } else {
                            border
                        })
                        .bg(if fav_active {
                            warning.opacity(0.12)
                        } else {
                            bg_darkest
                        })
                        .px_2()
                        .cursor_pointer()
                        .when(!fav_active, |el| el.hover(move |s| s.bg(bg_hover)))
                        .tooltip(title_tooltip(if fav_active {
                            "Show all sounds"
                        } else {
                            "Show pinned sounds only"
                        }))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.favorites_only = !this.favorites_only;
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::ChatPin)
                                .size(px(11.5))
                                .color(if fav_active { warning } else { text_secondary }),
                        )
                        .child(
                            Label::new(SharedString::from(active_fav_count.to_string()))
                                .font(FontRole::Mono)
                                .size(10.5)
                                .color(if fav_active { warning } else { text_secondary })
                                .nowrap(),
                        ),
                )
        });

        // 3. Permission / Disabled Notice
        let notice = disabled_reason.map(|reason| {
            div()
                .bg(bg_dark)
                .px(px(10.))
                .pt_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .rounded(radius_md)
                        .border_1()
                        .border_color(error.opacity(0.24))
                        .bg(error.opacity(0.10))
                        .px_2()
                        .py_1p5()
                        .child(Icon::new(IconName::AlertCircle).size(px(13.)).color(error))
                        .child(div().min_w_0().flex_1().child(Label::new(reason).size(11.).color(error))),
                )
        });

        // 4. Recessed Tactile Pad Deck
        let deck_body: AnyElement = if sounds.is_empty() {
            div()
                .bg(bg_dark)
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .py_8()
                .px_4()
                .child(
                    div()
                        .flex()
                        .size_9()
                        .items_center()
                        .justify_center()
                        .rounded(radius_md)
                        .border_1()
                        .border_color(border)
                        .bg(bg_lighter)
                        .child(Icon::new(IconName::SettingsMusic).size(px(17.)).color(text_muted)),
                )
                .child(
                    Label::new("No soundboard clips yet")
                        .size(12.5)
                        .weight(500.)
                        .color(text_primary),
                )
                .child(
                    Label::new(if can_manage {
                        "Upload clips in Server Settings → Soundboard."
                    } else {
                        "Ask a server moderator to add soundboard clips."
                    })
                    .size(11.)
                    .color(text_muted),
                )
                .into_any_element()
        } else if filtered.is_empty() {
            let (title, hint) = if self.favorites_only && query.is_empty() {
                (
                    "No pinned sounds yet",
                    "Hover any pad and click the pin icon to keep favorites here.",
                )
            } else {
                ("No matching sounds", "Try a different sound name or clear the filter.")
            };
            div()
                .bg(bg_dark)
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_1()
                .py_7()
                .px_4()
                .child(Label::new(title).size(12.).weight(500.).color(text_secondary))
                .child(Label::new(hint).size(11.).color(text_muted))
                .into_any_element()
        } else {
            let can_play = disabled_reason.is_none();
            let srv_id = server.unwrap();
            let show_groups = query.is_empty() && !self.favorites_only && active_fav_count > 0;

            let deck_content: AnyElement = if show_groups {
                let pinned: Vec<_> = filtered.iter().filter(|s| fav_set.contains(&s.id)).collect();
                let others: Vec<_> = filtered.iter().filter(|s| !fav_set.contains(&s.id)).collect();
                let pinned_count = pinned.len();
                let others_count = others.len();

                let pinned_pads: Vec<AnyElement> = pinned
                    .into_iter()
                    .map(|s| {
                        self.render_pad(s, srv_id, can_play, disabled_reason, true, now, elapsed_secs, cx)
                    })
                    .collect();
                let other_pads: Vec<AnyElement> = others
                    .into_iter()
                    .map(|s| {
                        self.render_pad(s, srv_id, can_play, disabled_reason, false, now, elapsed_secs, cx)
                    })
                    .collect();

                div()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .when(pinned_count > 0, |this| {
                        this.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(section_header("PINNED", pinned_count, text_muted, text_faint))
                                .child(div().flex().flex_wrap().gap_1p5().children(pinned_pads)),
                        )
                    })
                    .when(others_count > 0, |this| {
                        this.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(section_header("SERVER SOUNDS", others_count, text_muted, text_faint))
                                .child(div().flex().flex_wrap().gap_1p5().children(other_pads)),
                        )
                    })
                    .into_any_element()
            } else {
                let pads: Vec<AnyElement> = filtered
                    .iter()
                    .map(|s| {
                        let is_fav = fav_set.contains(&s.id);
                        self.render_pad(s, srv_id, can_play, disabled_reason, is_fav, now, elapsed_secs, cx)
                    })
                    .collect();
                div().flex().flex_wrap().gap_1p5().children(pads).into_any_element()
            };

            div()
                .id("sb-popover-grid")
                .bg(bg_dark)
                .max_h(px(240.))
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .px(px(10.))
                .py(px(10.))
                .child(deck_content)
                .into_any_element()
        };

        // 5. Contextual Micro-Inspector (fixed 22px height, zero layout jump)
        let inspector = div()
            .flex()
            .h(px(22.))
            .items_center()
            .justify_between()
            .gap_2()
            .border_t_1()
            .border_color(divider)
            .bg(bg_card)
            .px_3()
            .map(|this| match hovered_clip {
                Some(clip) => {
                    let prefix = if clip.emoji.is_empty() {
                        clip.name.clone()
                    } else {
                        format!("{} {}", clip.emoji, clip.name)
                    };
                    let left_text = if clip.uploader_name.is_empty() {
                        prefix
                    } else {
                        format!("{prefix} · by {}", clip.uploader_name)
                    };
                    let right_text = format!(
                        "{} · {}%",
                        format_duration(clip.duration_ms),
                        clip.volume_percent
                    );
                    this.child(
                        div().min_w_0().flex_1().child(
                            Label::new(SharedString::from(left_text))
                                .size(10.5)
                                .color(text_secondary)
                                .truncate(),
                        ),
                    )
                    .child(
                        Label::new(SharedString::from(right_text))
                            .font(FontRole::Mono)
                            .size(10.)
                            .color(text_faint)
                            .nowrap(),
                    )
                }
                None => {
                    let hint = if disabled_reason.is_some() {
                        "Right-click or press headphones to preview locally"
                    } else {
                        "Click pad to broadcast · Right-click to audition locally"
                    };
                    this.child(
                        div().min_w_0().flex_1().child(
                            Label::new(hint).size(10.5).color(text_faint).truncate(),
                        ),
                    )
                }
            });

        // 6. Compact Master Mixer Footer
        let vol_is_unity = !muted_all && (master_pct - 100.0).abs() < 0.5;
        let footer = div()
            .flex()
            .items_center()
            .gap_2()
            .border_t_1()
            .border_color(divider)
            .bg(bg_card)
            .px(px(10.))
            .py_2()
            .child(
                div()
                    .id("sb-master-mute")
                    .flex()
                    .flex_none()
                    .size_6()
                    .items_center()
                    .justify_center()
                    .rounded(radius_sm)
                    .border_1()
                    .border_color(if muted_all {
                        error.opacity(0.28)
                    } else {
                        gpui::transparent_black()
                    })
                    .bg(if muted_all {
                        error.opacity(0.12)
                    } else {
                        gpui::transparent_black()
                    })
                    .cursor_pointer()
                    .when(!muted_all, |el| el.hover(move |s| s.bg(bg_hover)))
                    .tooltip(title_tooltip(if muted_all {
                        "Unmute all soundboards"
                    } else {
                        "Mute all soundboards"
                    }))
                    .on_click(move |_: &ClickEvent, _, cx| {
                        let s = Model::global(cx).settings.read(cx).get();
                        actions::soundboard::set_soundboard_master_volume(
                            s.soundboard_master_volume,
                            !s.soundboard_muted_all,
                            cx,
                        );
                    })
                    .child(
                        Icon::new(if muted_all || master_pct <= 0.5 {
                            IconName::StageSpeakerMuted
                        } else {
                            IconName::StageSpeaker
                        })
                        .size(px(14.))
                        .color(if muted_all { error } else { text_secondary }),
                    ),
            )
            .child(
                div().flex_1().child(
                    Slider::new(
                        "sb-master-volume",
                        if muted_all { 0.0 } else { master_pct },
                        0.0,
                        200.0,
                    )
                    .fill()
                    .ticks([100.0])
                    .on_change(|v, _, cx| {
                        let pct = if (v - 100.0).abs() <= 4.0 {
                            100.0
                        } else {
                            v.round()
                        };
                        actions::soundboard::set_soundboard_master_volume(
                            (pct / 100.0) as f64,
                            false,
                            cx,
                        );
                    }),
                ),
            )
            .child(
                div()
                    .id("sb-volume-reset")
                    .flex()
                    .flex_none()
                    .min_w(px(38.))
                    .h_5()
                    .items_center()
                    .justify_end()
                    .rounded(radius_sm)
                    .px_1()
                    .cursor_pointer()
                    .hover(move |s| s.bg(bg_hover))
                    .tooltip(title_tooltip("Click to reset volume to 100%"))
                    .on_click(|_: &ClickEvent, _, cx| {
                        actions::soundboard::set_soundboard_master_volume(1.0, false, cx);
                    })
                    .child(
                        Label::new(SharedString::from(if muted_all {
                            "Muted".to_string()
                        } else {
                            format!("{}%", master_pct.round() as u32)
                        }))
                        .font(FontRole::Mono)
                        .size(10.5)
                        .color(if muted_all {
                            error
                        } else if vol_is_unity {
                            text_muted
                        } else {
                            accent_bright
                        })
                        .nowrap(),
                    ),
            )
            .when(any_active_play, |this| {
                this.child(
                    div()
                        .id("sb-stop-all")
                        .flex()
                        .flex_none()
                        .h_6()
                        .items_center()
                        .gap_1()
                        .rounded(radius_sm)
                        .border_1()
                        .border_color(error.opacity(0.30))
                        .bg(error.opacity(0.12))
                        .px_2()
                        .cursor_pointer()
                        .hover(move |s| s.bg(error.opacity(0.20)))
                        .tooltip(title_tooltip("Silence active soundboard playback"))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.stop_all(cx);
                        }))
                        .child(div().size(px(8.)).rounded(px(2.)).bg(error))
                        .child(
                            Label::new("Stop")
                                .size(10.5)
                                .weight(500.)
                                .color(error)
                                .nowrap(),
                        ),
                )
            });

        div()
            .relative()
            .children(decibell_shell::probes::probe("soundboard-popover"))
            .w(px(POPOVER_WIDTH))
            .flex()
            .flex_col()
            .bg(bg_card)
            .child(header)
            .children(search_strip)
            .children(notice)
            .child(deck_body)
            .child(inspector)
            .child(footer)
    }
}
