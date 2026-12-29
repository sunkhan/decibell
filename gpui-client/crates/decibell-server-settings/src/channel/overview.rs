//! Channel settings → Overview (`channelSettings/OverviewTab.tsx`): the name, a text channel's
//! topic, slowmode and encryption (chosen at creation, fixed), a voice channel's bitrate.

use decibell_model::actions::threads as thread_actions;
use decibell_model::stores::community::{Channel, ChannelKind};
use decibell_ui::{ActiveTheme as _, Field, FontRole, Icon, IconName, Label, Select, SelectOption, SelectSize, Slider, Switch, TextField};
use gpui::{AnyElement, ClickEvent, Context, IntoElement, ParentElement as _, SharedString, Styled as _, div, prelude::*, px, rgb};

use super::{ChannelSettingsWindow, TOPIC_MAX_BYTES, channel_icon};
use crate::ui::{InputBox, Tone, description, group, notice, pill, row};

pub const AUTO_ARCHIVE: [(i32, &str); 4] = [
    (60, "1 hour"),
    (1440, "24 hours"),
    (4320, "3 days"),
    (10080, "1 week"),
];

pub const FORUM_SORT: [(i32, &str); 2] = [
    (0, "Recent activity"),
    (1, "Newest posts"),
];

pub const TAG_COLORS: [u32; 8] = [
    0x3b82f6, // blue
    0x22c55e, // green
    0xf59e0b, // amber
    0xef4444, // red
    0xa855f7, // purple
    0xec4899, // pink
    0x06b6d4, // cyan
    0x64748b, // slate
];

pub const SLOWMODE: [(i32, &str); 9] = [
    (0, "Off"),
    (5, "5 seconds"),
    (10, "10 seconds"),
    (30, "30 seconds"),
    (60, "1 minute"),
    (300, "5 minutes"),
    (900, "15 minutes"),
    (3600, "1 hour"),
    (21600, "6 hours"),
];

/// Reference ticks on the bitrate slider (kbps). Purely visual: the slider is continuous.
pub const BITRATE_MARKS: [i32; 5] = [32, 64, 128, 192, 256];
pub const BITRATE_MIN: i32 = 16;
pub const BITRATE_MAX: i32 = 320;
pub const BITRATE_DEFAULT: i32 = 64;

/// Reference ticks on the voice user-limit slider. 0 (leftmost) = ∞ (no limit).
pub const USER_LIMIT_MARKS: [i32; 3] = [25, 50, 75];
pub const USER_LIMIT_MIN: i32 = 0;
pub const USER_LIMIT_MAX: i32 = 100;

fn frac(k: i32) -> f32 {
    (k - BITRATE_MIN) as f32 / (BITRATE_MAX - BITRATE_MIN) as f32
}

fn user_limit_frac(k: i32) -> f32 {
    (k - USER_LIMIT_MIN) as f32 / (USER_LIMIT_MAX - USER_LIMIT_MIN) as f32
}

impl ChannelSettingsWindow {
    pub(crate) fn overview_tab(&mut self, channel: &Channel, editable: bool, cx: &mut Context<Self>) -> AnyElement {
        let Some(draft) = self.fields(cx) else { return div().into_any_element() };
        // `<textarea disabled={!editable}>`: the topic box reads the state's flag (the kit's
        // TextField sets it itself).
        self.topic.update(cx, |s, cx| s.set_disabled(!editable, cx));
        let theme = cx.theme();
        let is_text = channel.kind == ChannelKind::Text;
        let is_forum = channel.kind == ChannelKind::Forum;
        let is_voice = channel.kind == ChannelKind::Voice;
        let left = TOPIC_MAX_BYTES as i64 - draft.topic.len() as i64;
        let mut out = div().flex().flex_col().gap_7();
        if !editable {
            out = out.child(notice(IconName::SettingsLock, "You need Manage Channels in this channel to change these.", cx));
        }
        out = out.child(
            Field::new(if channel.kind == ChannelKind::Category { "Category name" } else { "Channel name" })
                .child(TextField::new("channel-name").editor(&self.name).leading_icon(channel_icon(channel.kind)).disabled(!editable)),
        );
        if is_text || is_forum {
            let theme = cx.theme();
            decibell_harness::probes::flag("channel-topic-unencrypted-note", channel.encrypted);
            let hint: AnyElement = if is_forum {
                Label::new("Shown to members when browsing or creating a post in this forum.")
                    .size(12.)
                    .line_height(12. * 1.55)
                    .color(theme.color_text_muted)
                    .into_any_element()
            } else if channel.encrypted {
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(Icon::new(IconName::SettingsLockOpen).size(px(13.)).color(theme.color_text_muted))
                    .child(Label::new("Topics aren't encrypted. The server host can read them.").size(12.).line_height(12. * 1.55).color(theme.color_text_muted))
                    .into_any_element()
            } else {
                Label::new("Shown next to the channel name at the top of the chat.").size(12.).line_height(12. * 1.55).color(theme.color_text_muted).into_any_element()
            };
            let mut field = Field::new(if is_forum { "Post guidelines" } else { "Topic" });
            if left < 100 {
                field = field.aside(
                    Label::new(decibell_model::regional::Regional::get().group_signed(left))
                        .font(FontRole::Meta)
                        .tabular()
                        .size(theme.scaled.text_meta)
                        .color(if left < 20 { theme.color_warning } else { theme.color_text_muted }),
                );
            }
            out = out.child(
                field
                    .child(InputBox::new("channel-topic", &self.topic).text(13., 400).leading(20. / 13.).pad(12., 10.).rows(3).hover())
                    .child(div().mt_2().child(hint)),
            );
            let slowmode = Select::options(
                "channel-slowmode",
                Some(draft.slowmode),
                SLOWMODE.iter().map(|(v, l)| SelectOption::new(*v, *l)).collect(),
            )
            .size(SelectSize::Sm)
            .disabled(!editable)
            .searchable(false)
            .on_change(cx.listener(|this, v: &i32, _, cx| {
                let v = *v;
                this.change(cx, |d| d.slowmode = v);
            }));
            let auto_archive = Select::options(
                "channel-auto-archive",
                Some(draft.auto_archive_minutes),
                AUTO_ARCHIVE.iter().map(|(v, l)| SelectOption::new(*v, *l)).collect(),
            )
            .size(SelectSize::Sm)
            .disabled(!editable)
            .searchable(false)
            .on_change(cx.listener(|this, v: &i32, _, cx| {
                let v = *v;
                this.change(cx, |d| d.auto_archive_minutes = v);
            }));
            let mut msg_rows = vec![
                row(
                    Some(IconName::SettingsHourglass),
                    Tone::Neutral,
                    "Slowmode",
                    Some(description("Members wait this long between messages. Anyone who can Manage Messages here is exempt.", cx)),
                    Some(div().w(px(160.)).flex_none().child(slowmode).into_any_element()),
                    None,
                    cx,
                )
                .into_any_element(),
                row(
                    Some(IconName::ChatArchive),
                    Tone::Neutral,
                    if is_forum { "Hide inactive posts after" } else { "Auto-archive threads after" },
                    Some(description("Inactive threads and posts automatically archive after this duration.", cx)),
                    Some(div().w(px(160.)).flex_none().child(auto_archive).into_any_element()),
                    None,
                    cx,
                )
                .into_any_element(),
            ];
            if is_text {
                let enc_text = if channel.encrypted {
                    "Messages and attachments are sealed on members' devices with keys the server never holds. Set when the channel was created; it can't be changed."
                } else {
                    "Messages are stored on the server as plain text. Set when the channel was created; it can't be changed."
                };
                msg_rows.push(
                    row(
                        Some(if channel.encrypted { IconName::SettingsLock } else { IconName::SettingsLockOpen }),
                        if channel.encrypted { Tone::Good } else { Tone::Neutral },
                        "End-to-end encryption",
                        Some(description(enc_text, cx)),
                        Some(
                            if channel.encrypted { pill(true, Some(IconName::SettingsLock), "On", cx) } else { pill(false, None, "Off", cx) }.into_any_element(),
                        ),
                        None,
                        cx,
                    )
                    .into_any_element(),
                );
            }
            out = out.child(group(if is_forum { "Posting & Threads" } else { "Messages" }, None, msg_rows, cx));

            if is_forum {
                let sort_select = Select::options(
                    "forum-default-sort",
                    Some(draft.forum_sort),
                    FORUM_SORT.iter().map(|(v, l)| SelectOption::new(*v, *l)).collect(),
                )
                .size(SelectSize::Sm)
                .disabled(!editable)
                .searchable(false)
                .on_change(cx.listener(|this, v: &i32, _, cx| {
                    let v = *v;
                    this.change(cx, |d| d.forum_sort = v);
                }));
                let require_switch = Switch::new("forum-require-tag", draft.require_forum_tag)
                    .disabled(!editable)
                    .on_toggle(cx.listener(|this, on: &bool, _, cx| {
                        let on = *on;
                        this.change(cx, |d| d.require_forum_tag = on);
                    }));
                out = out.child(group(
                    "Forum Defaults",
                    None,
                    vec![
                        row(
                            Some(IconName::SettingsSliders),
                            Tone::Neutral,
                            "Default sort order",
                            Some(description("How posts are ordered by default when opening this forum.", cx)),
                            Some(div().w(px(160.)).flex_none().child(sort_select).into_any_element()),
                            None,
                            cx,
                        )
                        .into_any_element(),
                        row(
                            Some(IconName::ChatForum),
                            Tone::Neutral,
                            "Require a tag on new posts",
                            Some(description("Members must pick at least one tag before posting.", cx)),
                            Some(require_switch.into_any_element()),
                            None,
                            cx,
                        )
                        .into_any_element(),
                    ],
                    cx,
                ));

                // Live Forum Tags manager
                let theme = cx.theme();
                let (bg_light, border, text_primary, text_muted, accent, on_accent, danger, surface_hover, radius_sm, radius_md) = (
                    theme.color_bg_light,
                    theme.color_border_divider,
                    theme.color_text_primary,
                    theme.color_text_muted,
                    theme.color_accent,
                    theme.color_on_accent,
                    theme.color_danger,
                    theme.color_surface_hover,
                    theme.radius_sm,
                    theme.radius_md,
                );
                let mut tag_chips = div().flex().flex_wrap().gap_2();
                if channel.forum_tags.is_empty() {
                    tag_chips = tag_chips.child(
                        Label::new("No tags yet. Add tags below so members can categorize and filter posts.")
                            .size(12.)
                            .color(text_muted),
                    );
                } else {
                    let server = self.server;
                    let ch_id = channel.id.clone();
                    for tag in &channel.forum_tags {
                        let tag_id = tag.id;
                        let dot_color = if tag.color == 0 { accent } else { rgb(tag.color).into() };
                        let ch_del = ch_id.clone();
                        tag_chips = tag_chips.child(
                            div()
                                .id(SharedString::from(format!("settings-forum-tag-{tag_id}")))
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .rounded_full()
                                .border_1()
                                .border_color(border)
                                .bg(bg_light)
                                .px_2p5()
                                .py_1()
                                .child(div().size(px(8.)).rounded_full().bg(dot_color))
                                .child(Label::new(tag.name.clone()).size(12.).weight(500.).color(text_primary))
                                .when(tag.moderated, |this| {
                                    this.child(Label::new("MOD").size(10.).weight(600.).color(text_muted))
                                })
                                .when(editable, |this| {
                                    this.child(
                                        div()
                                            .id(SharedString::from(format!("del-forum-tag-{tag_id}")))
                                            .ml_0p5()
                                            .flex()
                                            .size_4()
                                            .items_center()
                                            .justify_center()
                                            .rounded_full()
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(surface_hover))
                                            .child(Icon::new(IconName::Close).size(px(10.)).color(danger))
                                            .on_click(move |_, _, cx| {
                                                thread_actions::delete_forum_tag(server, ch_del.clone(), tag_id, cx);
                                            }),
                                    )
                                }),
                        );
                    }
                }
                let mut tags_box = div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .rounded(radius_md)
                    .border_1()
                    .border_color(border)
                    .bg(bg_light)
                    .p_3()
                    .child(tag_chips);

                if editable && channel.forum_tags.len() < 20 {
                    let can_add = !self.new_tag_name.read(cx).value().trim().is_empty();
                    let mut swatches = div().flex().items_center().gap_1p5();
                    for &c in &TAG_COLORS {
                        let selected = self.new_tag_color == c;
                        swatches = swatches.child(
                            div()
                                .id(SharedString::from(format!("tag-color-{c:06x}")))
                                .size(px(18.))
                                .rounded_full()
                                .bg(rgb(c))
                                .cursor_pointer()
                                .when(selected, |this| this.border_2().border_color(text_primary))
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.new_tag_color = c;
                                    cx.notify();
                                })),
                        );
                    }
                    let mod_toggle = div()
                        .id("new-tag-moderated")
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .cursor_pointer()
                        .child(
                            Switch::new("new-tag-mod-switch", self.new_tag_moderated).on_toggle(cx.listener(
                                |this, on: &bool, _, cx| {
                                    this.new_tag_moderated = *on;
                                    cx.notify();
                                },
                            )),
                        )
                        .child(Label::new("Mods only").size(12.).color(text_muted));
                    let add_btn = div()
                        .id("add-forum-tag-btn")
                        .rounded(radius_sm)
                        .bg(if can_add { accent } else { surface_hover })
                        .px_3()
                        .py_1p5()
                        .when(can_add, |this| this.cursor_pointer())
                        .child(
                            Label::new("Add Tag")
                                .size(12.)
                                .weight(600.)
                                .color(if can_add { on_accent } else { text_muted }),
                        )
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            let name = this.new_tag_name.read(cx).value().trim().to_string();
                            if name.is_empty() {
                                return;
                            }
                            thread_actions::upsert_forum_tag(
                                this.server,
                                this.channel_id.clone(),
                                0,
                                name,
                                this.new_tag_color,
                                String::new(),
                                this.new_tag_moderated,
                                cx,
                            );
                            this.new_tag_name.update(cx, |s, cx| s.clear(cx));
                            this.new_tag_moderated = false;
                            cx.notify();
                        }));
                    tags_box = tags_box.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .border_t_1()
                            .border_color(border)
                            .pt_3()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().flex_1().child(TextField::new("new-forum-tag").editor(&self.new_tag_name)))
                                    .child(add_btn),
                            )
                            .child(div().flex().items_center().justify_between().gap_2().child(swatches).child(mod_toggle)),
                    );
                }
                out = out.child(Field::new("Forum Tags").child(tags_box));
            }
        }
        if is_voice {
            let shown = if draft.bitrate == 0 { BITRATE_DEFAULT } else { draft.bitrate };
            let theme = cx.theme();
            let control = div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .when(draft.bitrate != 0 && editable, |this| {
                    let (muted, primary, hover) = (theme.color_text_muted, theme.color_text_primary, theme.color_surface_hover);
                    this.child(
                        div()
                            .id("bitrate-reset")
                            .relative()
                            .children(decibell_harness::probes::probe("bitrate-reset"))
                            .rounded(theme.radius_sm)
                            .px_2()
                            .py_1()
                            .text_color(muted)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover).text_color(primary))
                            .child(Label::new("Reset").size(12.).weight(600.))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.change(cx, |d| d.bitrate = 0))),
                    )
                })
                .child(
                    div()
                        .flex()
                        .h_8()
                        .min_w(px(96.))
                        .items_baseline()
                        .justify_center()
                        .gap_1()
                        .rounded(theme.radius_md)
                        .border_1()
                        .border_color(theme.color_border_divider)
                        .bg(theme.color_bg_lighter)
                        .px_2p5()
                        .pt_1p5()
                        .child(Label::new(shown.to_string()).font(FontRole::Meta).tabular().size(14.).weight(600.).color(theme.color_text_primary))
                        .child(Label::new("kbps").font(FontRole::Meta).tabular().size(12.).color(theme.color_text_muted)),
                );
            // The labels under the slider, each centred on its tick (the thumb's centre travels
            // 7 px inside each end).
            let label_at = |k: i32, f: f32, bold: bool| {
                div().absolute().top_0().left(gpui::relative(f)).w(px(0.)).flex().justify_center().child(
                    Label::new(k.to_string())
                        .font(FontRole::Meta)
                        .size(11.)
                        .line_height(11.)
                        .weight(if bold { 600. } else { 400. })
                        .color(if bold { theme.color_text_secondary } else { theme.color_text_muted })
                        .nowrap(),
                )
            };
            let mut labels = div().absolute().top_0().bottom_0().left(px(7.)).right(px(7.));
            for k in BITRATE_MARKS {
                labels = labels.child(label_at(k, frac(k), k == BITRATE_DEFAULT));
            }
            let below = div()
                .mt_4()
                .pl(px(50.))
                .when(!editable, |this| this.opacity(0.6))
                .child(
                    Slider::new("bitrate", shown as f32, BITRATE_MIN as f32, BITRATE_MAX as f32)
                        .step(1.)
                        .fill()
                        .ticks(BITRATE_MARKS.map(|k| k as f32))
                        .disabled(!editable)
                        .on_change(cx.listener(|this, v: &f32, _, cx| {
                            let v = v.round() as i32;
                            this.change(cx, |d| d.bitrate = v);
                        })),
                )
                .child(
                    div()
                        .relative()
                        .mt_2()
                        .h(px(14.))
                        .child(div().absolute().left_0().child(Label::new(BITRATE_MIN.to_string()).font(FontRole::Meta).size(11.).line_height(11.).color(theme.color_text_muted)))
                        .child(labels)
                        .child(div().absolute().right_0().child(Label::new(BITRATE_MAX.to_string()).font(FontRole::Meta).size(11.).line_height(11.).color(theme.color_text_muted))),
                )
                .when(draft.bitrate == 0, |this| {
                    this.child(
                        div().mt_3().child(
                            Label::new(format!("Using the default, {BITRATE_DEFAULT} kbps. Drag to set this channel's own.")).size(12.).color(theme.color_text_muted),
                        ),
                    )
                });

            let user_limit = draft.user_limit.clamp(USER_LIMIT_MIN, USER_LIMIT_MAX);
            let limit_control = div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .when(user_limit > 0 && editable, |this| {
                    let (muted, primary, hover) = (theme.color_text_muted, theme.color_text_primary, theme.color_surface_hover);
                    this.child(
                        div()
                            .id("user-limit-reset")
                            .relative()
                            .children(decibell_harness::probes::probe("user-limit-reset"))
                            .rounded(theme.radius_sm)
                            .px_2()
                            .py_1()
                            .text_color(muted)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover).text_color(primary))
                            .child(Label::new("Reset").size(12.).weight(600.))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.change(cx, |d| d.user_limit = 0))),
                    )
                })
                .child(
                    div()
                        .flex()
                        .h_8()
                        .min_w(px(96.))
                        .items_baseline()
                        .justify_center()
                        .gap_1()
                        .rounded(theme.radius_md)
                        .border_1()
                        .border_color(theme.color_border_divider)
                        .bg(theme.color_bg_lighter)
                        .px_2p5()
                        .pt_1p5()
                        .when(user_limit == 0, |this| {
                            this.child(Label::new("∞").font(FontRole::Meta).size(15.).weight(600.).color(theme.color_text_primary))
                                .child(Label::new("no limit").font(FontRole::Meta).size(12.).color(theme.color_text_muted))
                        })
                        .when(user_limit > 0, |this| {
                            this.child(Label::new(user_limit.to_string()).font(FontRole::Meta).tabular().size(14.).weight(600.).color(theme.color_text_primary))
                                .child(Label::new(if user_limit == 1 { "user" } else { "users" }).font(FontRole::Meta).size(12.).color(theme.color_text_muted))
                        }),
                );
            let mut limit_labels = div().absolute().top_0().bottom_0().left(px(7.)).right(px(7.));
            for k in USER_LIMIT_MARKS {
                limit_labels = limit_labels.child(label_at(k, user_limit_frac(k), false));
            }
            let limit_below = div()
                .mt_4()
                .pl(px(50.))
                .when(!editable, |this| this.opacity(0.6))
                .child(
                    Slider::new("user-limit", user_limit as f32, USER_LIMIT_MIN as f32, USER_LIMIT_MAX as f32)
                        .step(1.)
                        .fill()
                        .ticks(USER_LIMIT_MARKS.map(|k| k as f32))
                        .disabled(!editable)
                        .on_change(cx.listener(|this, v: &f32, _, cx| {
                            let v = (v.round() as i32).clamp(USER_LIMIT_MIN, USER_LIMIT_MAX);
                            this.change(cx, |d| d.user_limit = v);
                        })),
                )
                .child(
                    div()
                        .relative()
                        .mt_2()
                        .h(px(14.))
                        .child(
                            div().absolute().left_0().child(
                                Label::new("∞")
                                    .font(FontRole::Meta)
                                    .size(13.)
                                    .line_height(11.)
                                    .weight(if user_limit == 0 { 600. } else { 400. })
                                    .color(if user_limit == 0 { theme.color_text_secondary } else { theme.color_text_muted }),
                            ),
                        )
                        .child(limit_labels)
                        .child(div().absolute().right_0().child(Label::new(USER_LIMIT_MAX.to_string()).font(FontRole::Meta).size(11.).line_height(11.).color(theme.color_text_muted))),
                )
                .when(user_limit == 0, |this| {
                    this.child(
                        div().mt_3().child(
                            Label::new("No limit. Drag right to cap how many users can connect at once.").size(12.).color(theme.color_text_muted),
                        ),
                    )
                });
            out = out.child(group(
                "Voice",
                None,
                vec![
                    row(
                        Some(IconName::SettingsWaves),
                        Tone::Neutral,
                        "Bitrate",
                        Some(description("Higher sounds better and uses more bandwidth for everyone listening. Connected members retune right away.", cx)),
                        Some(control.into_any_element()),
                        Some(below.into_any_element()),
                        cx,
                    )
                    .into_any_element(),
                    row(
                        Some(IconName::SettingsUsers),
                        Tone::Neutral,
                        "User limit",
                        Some(description("Limits the number of users that can connect to this voice channel. Members with Move Members ignore this limit and can move others into full channels.", cx)),
                        Some(limit_control.into_any_element()),
                        Some(limit_below.into_any_element()),
                        cx,
                    )
                    .into_any_element(),
                    row(
                        Some(IconName::SettingsLock),
                        Tone::Good,
                        "End-to-end encryption",
                        Some(description("Voice and screen shares are always sealed on members' devices. Stream preview thumbnails aren't.", cx)),
                        Some(pill(true, Some(IconName::SettingsLock), "Always on", cx).into_any_element()),
                        None,
                        cx,
                    )
                    .into_any_element(),
                ],
                cx,
            ));
        }
        let _ = theme;
        out.into_any_element()
    }
}
