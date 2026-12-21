//! The Soundboard popover opened from the user panel island's Soundboard button.
//!
//! Shows the connected community server's soundboard clips in a responsive grid:
//! - Left-click triggers `SOUNDBOARD_PLAY_REQ` (clicking the same sound again
//!   re-triggers immediately for a DJ effect; clicking different sounds overlaps them).
//! - Right-click (or the hover preview button) auditions locally without broadcasting.
//! - Footer provides a master soundboard volume slider and quick mute-all toggle.

use decibell_common::Watch;
use decibell_core::events::SoundboardSoundPayload;
use decibell_model::live::voice::speaking::SoundboardPlayingChanged;
use decibell_model::stores::overlays::modal;
use decibell_model::stores::permissions::perm;
use decibell_model::{Model, ServerId, actions};
use decibell_text::input::{InputEvent, InputState};
use decibell_ui::{
    ActiveTheme as _, FontRole, Icon, IconName, Label, Slider, TextField, title_tooltip,
};
use gpui::{
    ClickEvent, Context, Entity, IntoElement, MouseButton, MouseDownEvent, Render, ScrollHandle,
    SharedString, Subscription, Window, div, prelude::*, px,
};

fn format_duration(ms: i32) -> SharedString {
    let secs = (ms.max(0) as f32) / 1000.0;
    if secs >= 10.0 {
        SharedString::from(format!("{secs:.0}s"))
    } else {
        SharedString::from(format!("{secs:.1}s"))
    }
}

pub struct SoundboardPopover {
    server: Option<ServerId>,
    search: Entity<InputState>,
    scroll: ScrollHandle,
    _watch: Watch,
    _sb_sub: Option<Subscription>,
    _search_sub: Subscription,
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

        let mut _sb_sub = None;
        if let Some(srv) = server {
            if let Some(comm) = model.community(srv, cx) {
                if !comm.soundboard.read(cx).loaded {
                    actions::soundboard::list_soundboard(srv, cx);
                }
                _sb_sub = Some(cx.observe(&comm.soundboard, |_, _, cx| cx.notify()));
            }
        }

        Self { server, search, scroll: ScrollHandle::new(), _watch: watch, _sb_sub, _search_sub }
    }

    fn sync_server(&mut self, server: Option<ServerId>, cx: &mut Context<Self>) {
        if self.server == server {
            return;
        }
        self.server = server;
        self._sb_sub = None;
        if let Some(srv) = server {
            if let Some(comm) = Model::global(cx).community(srv, cx) {
                if !comm.soundboard.read(cx).loaded {
                    actions::soundboard::list_soundboard(srv, cx);
                }
                self._sb_sub = Some(cx.observe(&comm.soundboard, |_, _, cx| cx.notify()));
            }
        }
    }
}

impl Render for SoundboardPopover {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let session = model.live.voice.session.read(cx);
        let connected = session.connected();
        let server = connected.as_ref().map(|(s, _)| *s);
        let channel = connected.as_ref().map(|(_, c)| c.clone());
        let me = model.auth.read(cx).uid;
        self.sync_server(server, cx);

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

        let (sounds, can_manage) = match server {
            Some(srv) => {
                let sounds = model
                    .community(srv, cx)
                    .map(|c| c.soundboard.read(cx).sounds.clone())
                    .unwrap_or_default();
                let manage = model.has_permission(srv, perm::MANAGE_SOUNDBOARD, cx)
                    || model.has_permission(srv, perm::MANAGE_SERVER, cx);
                (sounds, manage)
            }
            None => (Vec::new(), false),
        };

        let disabled_reason: Option<&'static str> = match (server, channel.as_ref()) {
            (Some(srv), Some(ch)) => {
                if my_participant_state.server_muted || my_participant_state.server_deafened {
                    Some("You are server-muted in this channel")
                } else if !model.channel_permission(srv, ch, perm::SPEAK, cx) {
                    Some("You don't have permission to speak in this channel")
                } else if !model.channel_permission(srv, ch, perm::USE_SOUNDBOARD, cx) {
                    Some("You don't have permission to use the soundboard here")
                } else {
                    None
                }
            }
            _ => Some("Join a voice channel to play soundboards"),
        };

        let query = self.search.read(cx).value().trim().to_ascii_lowercase();
        let filtered: Vec<SoundboardSoundPayload> = if query.is_empty() {
            sounds.clone()
        } else {
            sounds
                .iter()
                .filter(|s| s.name.to_ascii_lowercase().contains(&query))
                .cloned()
                .collect()
        };

        let settings = model.settings.read(cx).get();
        let master_pct = (settings.soundboard_master_volume.clamp(0.0, 2.0) * 100.0).round() as f32;
        let muted_all = settings.soundboard_muted_all;
        let own_playing = model.live.voice.speaking.read(cx).is_soundboard(me);

        let theme = cx.theme();
        let sb_blue = theme.color_soundboard;
        let bg_card = theme.color_bg_light;
        let bg_tile = theme.color_bg_secondary;
        let bg_tile_hover = theme.color_surface_hover;
        let border = theme.color_border;
        let divider = theme.color_border_divider;
        let text_bright = theme.color_text_bright;
        let text_primary = theme.color_text_primary;
        let text_secondary = theme.color_text_secondary;
        let text_muted = theme.color_text_muted;
        let error = theme.color_error;
        let radius_md = theme.radius_md;
        let radius_sm = theme.radius_sm;

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .px_3()
            .pt_2p5()
            .pb_2()
            .border_b_1()
            .border_color(divider)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::SettingsMusic).size(px(15.)).color(if own_playing { sb_blue } else { text_secondary }))
                    .child(Label::new("Soundboard").font(FontRole::Display).size(13.).weight(600.).color(text_bright))
                    .when(!sounds.is_empty(), |this| {
                        this.child(
                            Label::new(SharedString::from(format!("{}", sounds.len())))
                                .font(FontRole::Meta)
                                .size(11.)
                                .color(text_muted),
                        )
                    }),
            )
            .when_some(server.filter(|_| can_manage), |this, srv| {
                this.child(
                    div()
                        .id("sb-popover-manage")
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded(radius_sm)
                        .px_2()
                        .py_1()
                        .cursor_pointer()
                        .hover(move |s| s.bg(bg_tile_hover))
                        .tooltip(title_tooltip("Manage server soundboards"))
                        .on_click(move |_: &ClickEvent, _, cx| {
                            crate::state::VoiceUi::global(cx).update(cx, |u, cx| u.close_popover(cx));
                            let model = Model::global(cx).clone();
                            model.nav.update(cx, |n, cx| n.set_active_server(Some(srv), cx));
                            model.overlays.update(cx, |o, cx| {
                                o.open_modal(modal::SERVER_SETTINGS, cx);
                            });
                        })
                        .child(Icon::new(IconName::SettingsGear).size(px(13.)).color(text_secondary))
                        .child(Label::new("Manage").size(11.5).weight(500.).color(text_secondary)),
                )
            });

        let search_bar = (!sounds.is_empty()).then(|| {
            div().px_3().pt_2().child(
                TextField::new("sb-popover-search")
                    .editor(&self.search)
                    .leading_icon(IconName::SettingsSearch),
            )
        });

        let notice = disabled_reason.map(|reason| {
            div()
                .mx_3()
                .mt_2()
                .rounded(radius_sm)
                .bg(error.opacity(0.10))
                .px_2p5()
                .py_1p5()
                .child(Label::new(reason).size(11.5).color(error))
        });

        let grid_body = if sounds.is_empty() {
            div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_1p5()
                .py_8()
                .px_4()
                .child(Icon::new(IconName::SettingsMusic).size(px(24.)).color(text_muted))
                .child(Label::new("No soundboard clips yet").size(13.).weight(500.).color(text_secondary))
                .child(
                    Label::new(if can_manage {
                        "Upload clips in Server Settings → Soundboard."
                    } else {
                        "Ask a server moderator to add soundboard clips."
                    })
                    .size(11.5)
                    .color(text_muted),
                )
                .into_any_element()
        } else if filtered.is_empty() {
            div()
                .flex()
                .items_center()
                .justify_center()
                .py_6()
                .child(Label::new("No matching sounds").size(12.5).color(text_muted))
                .into_any_element()
        } else {
            let can_play = disabled_reason.is_none();
            let srv_id = server.unwrap();
            let tiles = filtered.into_iter().map(|s| {
                let sid = s.id;
                let s_preview = s.clone();
                let s_preview_btn = s.clone();
                let dur = format_duration(s.duration_ms);
                let emoji = (!s.emoji.is_empty()).then(|| SharedString::from(s.emoji.clone()));
                let name = SharedString::from(s.name.clone());
                let tip = if can_play {
                    SharedString::from(format!("Play {} (right-click to preview locally)", s.name))
                } else {
                    SharedString::from(disabled_reason.unwrap_or("Unavailable"))
                };
                div()
                    .id(("sb-tile", sid as u64))
                    .group(SharedString::from(format!("sb-tile-{sid}")))
                    .relative()
                    .flex()
                    .flex_col()
                    .justify_between()
                    .w(px(100.))
                    .h(px(64.))
                    .rounded(radius_md)
                    .border_1()
                    .border_color(border)
                    .bg(bg_tile)
                    .p_2()
                    .when(can_play, |el| {
                        el.cursor_pointer()
                            .hover(move |st| st.bg(bg_tile_hover).border_color(sb_blue.opacity(0.65)))
                            .on_click(move |_: &ClickEvent, _, cx| {
                                actions::soundboard::play_soundboard(srv_id, sid, cx);
                            })
                    })
                    .when(!can_play, |el| el.opacity(0.55).cursor_default())
                    .on_mouse_down(MouseButton::Right, move |_: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        actions::soundboard::preview_sound(srv_id, s_preview.clone(), cx);
                    })
                    .tooltip(title_tooltip(tip))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .min_w_0()
                                    .children(emoji.map(|em| Label::new(em).size(14.)))
                                    .when(s.emoji.is_empty(), |el| {
                                        el.child(Icon::new(IconName::SettingsMusic).size(px(13.)).color(sb_blue))
                                    }),
                            )
                            .child(
                                div()
                                    .id(("sb-tile-prev", sid as u64))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(18.))
                                    .rounded(radius_sm)
                                    .cursor_pointer()
                                    .hover(move |st| st.bg(bg_card))
                                    .tooltip(title_tooltip("Preview locally"))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                    .on_click(move |_: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        actions::soundboard::preview_sound(srv_id, s_preview_btn.clone(), cx);
                                    })
                                    .child(Icon::new(IconName::ContentPlay).size(px(10.)).color(text_muted)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                Label::new(name)
                                    .font(FontRole::Channel)
                                    .size(12.)
                                    .weight(500.)
                                    .color(text_primary)
                                    .truncate(),
                            )
                            .child(Label::new(dur).font(FontRole::Meta).size(10.).color(text_muted)),
                    )
            });

            div()
                .id("sb-popover-grid")
                .max_h(px(236.))
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .px_3()
                .py_2p5()
                .child(div().flex().flex_wrap().gap_2().children(tiles))
                .into_any_element()
        };

        let footer = div()
            .flex()
            .items_center()
            .gap_2p5()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(divider)
            .child(
                div()
                    .id("sb-master-mute")
                    .flex()
                    .flex_none()
                    .size(px(26.))
                    .items_center()
                    .justify_center()
                    .rounded(radius_sm)
                    .cursor_pointer()
                    .hover(move |s| s.bg(bg_tile_hover))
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
                        .size(px(15.))
                        .color(if muted_all { error } else { text_secondary }),
                    ),
            )
            .child(
                div().flex_1().child(
                    Slider::new("sb-master-volume", if muted_all { 0.0 } else { master_pct }, 0.0, 200.0)
                        .ticks([100.0])
                        .on_change(|v, _, cx| {
                            let pct = if (v - 100.0).abs() <= 4.0 { 100.0 } else { v.round() };
                            actions::soundboard::set_soundboard_master_volume((pct / 100.0) as f64, false, cx);
                        }),
                ),
            )
            .child(
                div().w_9().flex().justify_end().child(
                    Label::new(SharedString::from(if muted_all {
                        "Muted".to_string()
                    } else {
                        format!("{}%", master_pct.round() as u32)
                    }))
                    .font(FontRole::Meta)
                    .size(11.)
                    .color(text_muted)
                    .nowrap(),
                ),
            );

        div()
            .w(px(344.))
            .flex()
            .flex_col()
            .rounded(theme.radius_lg)
            .bg(bg_card)
            .child(header)
            .children(search_bar)
            .children(notice)
            .child(grid_body)
            .child(footer)
    }
}
