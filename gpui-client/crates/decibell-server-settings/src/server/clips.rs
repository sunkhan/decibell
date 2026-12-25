//! Server Settings → Clips tab (`MANAGE_SERVER`):
//! Configure zero-knowledge server-side rolling DVR mode (`Off` / `RAM` / `Disk`),
//! concurrent clippable stream limit, max clip duration, rolling DVR cap, stored
//! clip cap, and private/gallery retention days.

use decibell_common::Watch;
use decibell_core::events::{CommunityClipConfigPayload, CoreEvent};
use decibell_model::save_echo::EchoSave;
use decibell_model::{Model, ServerId, actions};
use decibell_text::input::{InputEvent, InputState};
use decibell_ui::{ActiveTheme as _, Label, SaveBar, Segment, SegmentedControl};
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, IntoElement, Render, SharedString,
    Subscription, Window, div, prelude::*, px,
};

use super::overview::toast_error;
use super::storage::parse_float;
use super::{SettingsTab, TabContext};
use crate::ui::InputBox;

pub struct ClipsTab {
    ctx: TabContext,
    dvr_mode: i32,
    max_duration_secs: i32,
    max_streams: Entity<InputState>,
    dvr_cap_mb: Entity<InputState>,
    storage_cap_mb: Entity<InputState>,
    private_days: Entity<InputState>,
    gallery_days: Entity<InputState>,
    save: EchoSave<()>,
    syncing: bool,
    _watch: Watch,
    _subs: Vec<Subscription>,
}

impl SettingsTab for ClipsTab {
    fn dirty(&self, cx: &App) -> bool {
        self.draft_config(cx) != self.stored_config(cx)
    }
}

impl ClipsTab {
    pub fn new(ctx: TabContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let server = ctx.server;
        let mut watch = Watch::new();
        let initial_cfg = model
            .community(server, cx)
            .map(|c| {
                watch.store(&c.clips, cx);
                c.clips.read(cx).config.clone()
            })
            .unwrap_or_else(|| CommunityClipConfigPayload {
                dvr_mode: 1,
                max_clippable_streams: 4,
                max_duration_secs: 60,
                dvr_buffer_cap_mb: 512,
                clip_storage_cap_mb: 5120,
                private_retention_days: 7,
                gallery_retention_days: 0,
            });

        let make_num = |window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::single_line(window, cx).accept(decibell_text::input::numeric))
        };
        let max_streams = make_num(window, cx);
        let dvr_cap_mb = make_num(window, cx);
        let storage_cap_mb = make_num(window, cx);
        let private_days = make_num(window, cx);
        let gallery_days = make_num(window, cx);

        let mut subs = Vec::new();
        for inp in [&max_streams, &dvr_cap_mb, &storage_cap_mb, &private_days, &gallery_days] {
            subs.push(cx.subscribe(inp, |this: &mut Self, _, e: &InputEvent, cx| {
                if *e == InputEvent::Change && !this.syncing {
                    cx.notify();
                }
            }));
        }
        subs.push(cx.subscribe(&model.answers, move |this: &mut Self, _, event: &CoreEvent, cx| {
            if let CoreEvent::ClipConfigUpdateResponded(p) = event
                && ServerId::from_wire(&p.server_id) == server
            {
                this.save.stop();
                if p.success {
                    this.sync_fields(&p.config, cx);
                } else if !p.message.is_empty() {
                    toast_error("Couldn't save clip settings", p.message.clone(), cx);
                }
                cx.notify();
            }
        }));

        let mut tab = Self {
            ctx,
            dvr_mode: initial_cfg.dvr_mode,
            max_duration_secs: initial_cfg.max_duration_secs,
            max_streams,
            dvr_cap_mb,
            storage_cap_mb,
            private_days,
            gallery_days,
            save: EchoSave::default(),
            syncing: false,
            _watch: watch,
            _subs: subs,
        };
        tab.sync_fields(&initial_cfg, cx);
        tab
    }

    fn stored_config(&self, cx: &App) -> CommunityClipConfigPayload {
        Model::global(cx)
            .community(self.ctx.server, cx)
            .map(|c| c.clips.read(cx).config.clone())
            .unwrap_or_else(|| CommunityClipConfigPayload {
                dvr_mode: 1,
                max_clippable_streams: 4,
                max_duration_secs: 60,
                dvr_buffer_cap_mb: 512,
                clip_storage_cap_mb: 5120,
                private_retention_days: 7,
                gallery_retention_days: 0,
            })
    }

    fn sync_fields(&mut self, cfg: &CommunityClipConfigPayload, cx: &mut Context<Self>) {
        self.syncing = true;
        self.dvr_mode = cfg.dvr_mode.clamp(0, 2);
        self.max_duration_secs = match cfg.max_duration_secs {
            0..=22 => 15,
            23..=37 => 30,
            38..=52 => 45,
            _ => 60,
        };
        let s_streams = cfg.max_clippable_streams.to_string();
        let s_dvr = cfg.dvr_buffer_cap_mb.to_string();
        let s_stor = cfg.clip_storage_cap_mb.to_string();
        let s_priv = cfg.private_retention_days.to_string();
        let s_gal = cfg.gallery_retention_days.to_string();
        self.max_streams.update(cx, |s, cx| s.set_value(&s_streams, cx));
        self.dvr_cap_mb.update(cx, |s, cx| s.set_value(&s_dvr, cx));
        self.storage_cap_mb.update(cx, |s, cx| s.set_value(&s_stor, cx));
        self.private_days.update(cx, |s, cx| s.set_value(&s_priv, cx));
        self.gallery_days.update(cx, |s, cx| s.set_value(&s_gal, cx));
        self.syncing = false;
    }

    fn parse_i32(input: &Entity<InputState>, fallback: i32, min: i32, max: i32, cx: &App) -> i32 {
        let raw = input.read(cx).value();
        parse_float(&raw)
            .map(|v| (v.round() as i32).clamp(min, max))
            .unwrap_or(fallback)
    }

    fn draft_config(&self, cx: &App) -> CommunityClipConfigPayload {
        let cur = self.stored_config(cx);
        CommunityClipConfigPayload {
            dvr_mode: self.dvr_mode.clamp(0, 2),
            max_clippable_streams: Self::parse_i32(&self.max_streams, cur.max_clippable_streams, 0, 64, cx),
            max_duration_secs: self.max_duration_secs.clamp(15, 60),
            dvr_buffer_cap_mb: Self::parse_i32(&self.dvr_cap_mb, cur.dvr_buffer_cap_mb, 64, 16384, cx),
            clip_storage_cap_mb: Self::parse_i32(&self.storage_cap_mb, cur.clip_storage_cap_mb, 128, 1_048_576, cx),
            private_retention_days: Self::parse_i32(&self.private_days, cur.private_retention_days, 1, 365, cx),
            gallery_retention_days: Self::parse_i32(&self.gallery_days, cur.gallery_retention_days, 0, 3650, cx),
        }
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let next = self.draft_config(cx);
        self.save.start((), cx, |this| &mut this.save);
        actions::clips::update_server_clip_config(self.ctx.server, next, cx);
        cx.notify();
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        let cur = self.stored_config(cx);
        self.sync_fields(&cur, cx);
        cx.notify();
    }
}

fn number_field(
    id: &'static str,
    title: &'static str,
    desc: &'static str,
    unit: &'static str,
    input: &Entity<InputState>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(theme.color_border)
        .bg(theme.color_bg_tertiary)
        .px_3p5()
        .py_3()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(Label::new(title).size(13.5).weight(500.).color(theme.color_text_primary))
                .child(Label::new(desc).size(12.).color(theme.color_text_muted)),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .child(
                    div().w(px(96.)).child(
                        InputBox::new(id, input)
                            .text(13., 400)
                            .pad(10., 6.)
                            .bg(theme.color_bg_light)
                            .no_ring(),
                    ),
                )
                .child(Label::new(unit).size(12.).color(theme.color_text_secondary)),
        )
        .into_any_element()
}

impl Render for ClipsTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let dirty = self.dirty(cx);

        let mode_ctrl = SegmentedControl::new(
            "server-clips-dvr-mode",
            vec![
                Segment::new(0i32, "Off"),
                Segment::new(1i32, "RAM"),
                Segment::new(2i32, "Disk"),
            ],
            self.dvr_mode,
        )
        .on_change(cx.listener(|this, &val: &i32, _, cx| {
            this.dvr_mode = val;
            cx.notify();
        }));

        let mode_hint = match self.dvr_mode {
            0 => "Server-side clipping is disabled. No stream packets are buffered on the server.",
            2 => "Buffers encrypted stream segments to temporary disk files. Saves server RAM at the cost of steady disk writes while streams are live.",
            _ => "Recommended default: buffers encrypted stream packets in server RAM with zero disk wear and zero client RAM overhead.",
        };

        let dur_ctrl = SegmentedControl::new(
            "server-clips-duration",
            vec![
                Segment::new(15i32, "15 s"),
                Segment::new(30i32, "30 s"),
                Segment::new(45i32, "45 s"),
                Segment::new(60i32, "60 s"),
            ],
            self.max_duration_secs,
        )
        .on_change(cx.listener(|this, &val: &i32, _, cx| {
            this.max_duration_secs = val;
            cx.notify();
        }));

        let mode_card = div()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_tertiary)
            .px_3p5()
            .py_3()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                Label::new("Server DVR buffering mode")
                                    .size(13.5)
                                    .weight(500.)
                                    .color(theme.color_text_primary),
                            )
                            .child(
                                Label::new(
                                    "Buffers raw MLS-encrypted stream packets on a background thread. The server never holds decryption keys.",
                                )
                                .size(12.)
                                .color(theme.color_text_muted),
                            ),
                    )
                    .child(mode_ctrl),
            )
            .child(Label::new(mode_hint).size(12.).color(theme.color_text_secondary));

        let dur_card = div()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_tertiary)
            .px_3p5()
            .py_3()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(Label::new("Max clip length").size(13.5).weight(500.).color(theme.color_text_primary))
                    .child(
                        Label::new("Rolling replay window kept per clippable stream.")
                            .size(12.)
                            .color(theme.color_text_muted),
                    ),
            )
            .child(dur_ctrl);

        let save_bar = SaveBar::new("server-clips-save-bar", &self.ctx.scroll, dirty || self.save.saving(), self.ctx.nudge.get())
            .saving(self.save.saving())
            .on_save(cx.listener(|this, _, _, cx| this.submit(cx)))
            .on_reset(cx.listener(|this, _, _, cx| this.reset(cx)));

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(Label::new("Server-Side Clipping").size(16.).weight(600.).color(theme.color_text_primary))
                    .child(
                        Label::new(
                            "Let members clip live streams without using their own PC's RAM or uploading clips mid-game. Streamers can opt out per stream from Go Live.",
                        )
                        .size(12.5)
                        .color(theme.color_text_muted),
                    ),
            )
            .child(mode_card)
            .child(dur_card)
            .child(number_field(
                "server-clips-max-streams",
                "Max concurrent clippable streams",
                "Maximum live streams buffered simultaneously (0 = unlimited). Additional streams start normally and notify the streamer that clipping is disabled.",
                "streams",
                &self.max_streams,
                cx,
            ))
            .child(number_field(
                "server-clips-dvr-cap",
                "Rolling DVR memory / temp cap",
                "Global rolling buffer limit across all active clippable streams (64 – 16,384 MiB).",
                "MiB",
                &self.dvr_cap_mb,
                cx,
            ))
            .child(number_field(
                "server-clips-storage-cap",
                "Stored clips disk cap",
                "Total storage ceiling for frozen private clips and published Server Clips gallery videos.",
                "MiB",
                &self.storage_cap_mb,
                cx,
            ))
            .child(number_field(
                "server-clips-private-days",
                "Private clip retention",
                "Days before unshared private clips expire automatically (1 – 365).",
                "days",
                &self.private_days,
                cx,
            ))
            .child(number_field(
                "server-clips-gallery-days",
                "Gallery clip retention",
                "Days before published Server Clips expire (0 = keep forever).",
                "days",
                &self.gallery_days,
                cx,
            ))
            .child(
                div()
                    .rounded(theme.radius_md)
                    .border_1()
                    .border_color(theme.color_border_divider)
                    .bg(theme.color_bg_light)
                    .px_3p5()
                    .py_2p5()
                    .child(
                        Label::new(SharedString::from(
                            "Permissions: Create Clip, View Clips Gallery, and Manage Clips can be configured per role in Server Settings → Roles.",
                        ))
                        .size(12.)
                        .color(theme.color_text_muted),
                    ),
            )
            .child(save_bar)
    }
}
