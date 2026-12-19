//! Reactions Inspector modal: displays emoji tabs on the left and the members who reacted
//! on the right, with moderator controls (`PERM_MANAGE_REACTIONS`) to remove an individual user's
//! reaction, clear one emoji, or clear all reactions on the message.

use std::rc::Rc;

use decibell_common::{UserAvatar, display_name};
use decibell_model::chat::{MessageSlice, ReactionUserGroup};
use decibell_model::{ServerId, Uid};
use decibell_ui::{ActiveTheme as _, Button, CloseRequest, DismissEvent, Icon, IconName, Label, Modal, ScrollArea, ScrollHandle, dialog_card};
use gpui::{
    ClickEvent, Context, Entity, EventEmitter, IntoElement, Render, SharedString, Subscription, Task, Window, canvas, div, prelude::*, px,
};

use crate::source::ListSource;

pub struct ReactionsModal {
    source: Rc<dyn ListSource>,
    slice: Entity<MessageSlice>,
    message_id: i64,
    server: Option<ServerId>,
    selected_emoji: SharedString,
    groups: Vec<ReactionUserGroup>,
    loading: bool,
    failed: bool,
    scroll_tabs: ScrollHandle,
    scroll_users: ScrollHandle,
    _fetch: Option<Task<()>>,
    _sub: Subscription,
}

impl EventEmitter<DismissEvent> for ReactionsModal {}

impl ReactionsModal {
    pub fn new(
        source: Rc<dyn ListSource>,
        slice: Entity<MessageSlice>,
        message_id: i64,
        initial_emoji: SharedString,
        cx: &mut Context<Self>,
    ) -> Self {
        let server = source.server();
        let sub = cx.observe(&slice, |this, slice, cx| {
            // Re-sync live removals against the message's current reactions.
            let current = slice.read(cx).rows().iter().find(|m| m.id == this.message_id).map(|m| m.reactions.clone());
            let Some(current) = current else {
                this.groups.clear();
                cx.emit(DismissEvent);
                return;
            };
            if current.is_empty() {
                this.groups.clear();
                cx.emit(DismissEvent);
                return;
            }
            this.groups.retain(|g| current.iter().any(|r| r.emoji == g.emoji));
            for g in &mut this.groups {
                if let Some(r) = current.iter().find(|r| r.emoji == g.emoji) {
                    g.total_count = r.count;
                    if g.users.len() > r.count as usize {
                        // Reload exact user list when a remote removal trimmed it.
                        this.reload(cx);
                        return;
                    }
                }
            }
            if !this.groups.iter().any(|g| g.emoji == this.selected_emoji) {
                this.selected_emoji = current[0].emoji.clone();
            }
            cx.notify();
        });

        let mut modal = Self {
            source,
            slice,
            message_id,
            server,
            selected_emoji: initial_emoji,
            groups: Vec::new(),
            loading: true,
            failed: false,
            scroll_tabs: ScrollHandle::new(),
            scroll_users: ScrollHandle::new(),
            _fetch: None,
            _sub: sub,
        };
        modal.reload(cx);
        modal
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let message_id = self.message_id;
        let Some(task) = self.source.fetch_reaction_users(message_id, SharedString::default(), cx) else {
            self.loading = false;
            self.failed = true;
            cx.notify();
            return;
        };
        self.loading = true;
        self.failed = false;
        self._fetch = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Some(list) if list.success => {
                        this.groups = list.groups;
                        if this.groups.is_empty() {
                            cx.emit(DismissEvent);
                            return;
                        }
                        if !this.groups.iter().any(|g| g.emoji == this.selected_emoji) {
                            this.selected_emoji = this.groups[0].emoji.clone();
                        }
                    }
                    _ => {
                        this.failed = true;
                    }
                }
                cx.notify();
            });
        }));
    }

    fn emoji_glyph(emoji: &SharedString, size_px: f32) -> gpui::AnyElement {
        let asset = decibell_richtext::emoji::twemoji_asset(emoji);
        let fallback = emoji.clone();
        match asset {
            Some(asset) => canvas(|_, _, _| {}, move |bounds, _, window, cx| {
                decibell_text::Engine::global(cx).emoji.paint(asset, bounds, window, cx);
            })
            .size(px(size_px))
            .flex_none()
            .into_any_element(),
            None => Label::new(fallback).size(size_px * 0.9).line_height(size_px).nowrap().into_any_element(),
        }
    }

    fn remove_user(&mut self, emoji: SharedString, uid: Uid, cx: &mut Context<Self>) {
        if let Some(g) = self.groups.iter_mut().find(|g| g.emoji == emoji) {
            g.users.retain(|u| u.uid != uid);
            g.total_count = (g.total_count - 1).max(0);
        }
        self.source.remove_reaction(self.message_id, emoji, Some(uid), cx);
        cx.notify();
    }

    fn remove_emoji(&mut self, emoji: SharedString, cx: &mut Context<Self>) {
        self.groups.retain(|g| g.emoji != emoji);
        self.source.remove_reaction(self.message_id, emoji, None, cx);
        if self.groups.is_empty() {
            cx.emit(DismissEvent);
        } else if !self.groups.iter().any(|g| g.emoji == self.selected_emoji) {
            self.selected_emoji = self.groups[0].emoji.clone();
        }
        cx.notify();
    }

    fn clear_all(&mut self, cx: &mut Context<Self>) {
        self.source.remove_reaction(self.message_id, SharedString::default(), None, cx);
        self.groups.clear();
        cx.emit(DismissEvent);
    }
}

impl Render for ReactionsModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let can_manage = self.source.can_manage_reactions(cx);
        let active_group = self.groups.iter().find(|g| g.emoji == self.selected_emoji).cloned();

        let tabs = div()
            .w(px(96.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_secondary)
            .p_2()
            .child(
                ScrollArea::new("rx-modal-tabs").track_scroll(&self.scroll_tabs).child(
                    div().flex().flex_col().gap_1().children(self.groups.iter().map(|g| {
                        let selected = g.emoji == self.selected_emoji;
                        let emoji = g.emoji.clone();
                        div()
                            .id(SharedString::from(format!("rx-tab-{}", g.emoji)))
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_2()
                            .py_1p5()
                            .rounded(theme.radius_md)
                            .cursor_pointer()
                            .when(selected, |this| this.bg(theme.color_surface_active))
                            .when(!selected, |this| this.hover(|s| s.bg(theme.color_surface_hover)))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.selected_emoji = emoji.clone();
                                cx.notify();
                            }))
                            .child(Self::emoji_glyph(&g.emoji, 18.))
                            .child(
                                Label::new(g.total_count.to_string())
                                    .size(12.5)
                                    .weight(600.)
                                    .color(if selected { theme.color_text_bright } else { theme.color_text_secondary })
                                    .nowrap(),
                            )
                    })),
                ),
            );

        let right_content = if self.loading {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(Label::new("Loading reactions…").size(13.).color(theme.color_text_muted))
                .into_any_element()
        } else if self.failed {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Label::new("Couldn't load reactions.").size(13.).color(theme.color_text_muted))
                .child(
                    Button::new("rx-retry", "Retry")
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.reload(cx))),
                )
                .into_any_element()
        } else if let Some(group) = active_group {
            let emoji_for_clear = group.emoji.clone();
            let header = div()
                .flex()
                .items_center()
                .justify_between()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(theme.color_border_divider)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(Self::emoji_glyph(&group.emoji, 18.))
                        .child(
                            Label::new(format!("{} reaction{}", group.total_count, if group.total_count == 1 { "" } else { "s" }))
                                .size(13.)
                                .weight(600.)
                                .color(theme.color_text_primary),
                        ),
                )
                .when(can_manage, |this| {
                    this.child(
                        div()
                            .id("rx-remove-emoji-all")
                            .px_2()
                            .py_1()
                            .rounded(theme.radius_sm)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.color_error.opacity(0.14)))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.remove_emoji(emoji_for_clear.clone(), cx);
                            }))
                            .child(Label::new("Remove all").size(12.).weight(500.).color(theme.color_error)),
                    )
                });

            let rows = {
                group
                    .users
                    .iter()
                    .map(|u| {
                        let shown = display_name(self.server, u.uid, &u.username, cx);
                        let account = if u.username.is_empty() { shown.clone() } else { u.username.clone() };
                        let emoji_del = group.emoji.clone();
                        let uid = u.uid;
                        div()
                            .id(SharedString::from(format!("rx-user-{}-{}", group.emoji, uid)))
                            .group("rx-user-row")
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_3()
                            .py_1p5()
                            .rounded(theme.radius_sm)
                            .hover(|s| s.bg(theme.color_surface_hover))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2p5()
                                    .min_w_0()
                                    .child(UserAvatar::new(uid, account, 26.))
                                    .child(Label::new(shown).size(13.5).color(theme.color_text_primary).truncate()),
                            )
                            .when(can_manage, |this| {
                                this.child(
                                    div()
                                        .id(SharedString::from(format!("rx-rm-{}-{}", group.emoji, uid)))
                                        .p_1()
                                        .rounded(theme.radius_sm)
                                        .cursor_pointer()
                                        .opacity(0.)
                                        .group_hover("rx-user-row", |s| s.opacity(1.))
                                        .hover(|s| s.bg(theme.color_error.opacity(0.16)))
                                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                            this.remove_user(emoji_del.clone(), uid, cx);
                                        }))
                                        .child(Icon::new(IconName::Close).size(px(14.)).color(theme.color_error)),
                                )
                            })
                    })
                    .collect::<Vec<_>>()
            };

            div()
                .flex_1()
                .flex()
                .flex_col()
                .min_h_0()
                .child(header)
                .child(
                    div().flex_1().min_h_0().p_2().child(
                        ScrollArea::new("rx-modal-users").track_scroll(&self.scroll_users)
                            .child(div().flex().flex_col().gap_0p5().children(rows)),
                    ),
                )
                .into_any_element()
        } else {
            div().flex_1().into_any_element()
        };

        let _ = &self.slice;

        let body = div()
            .flex()
            .h(px(340.))
            .border_t_1()
            .border_b_1()
            .border_color(theme.color_border_divider)
            .child(tabs)
            .child(right_content);

        let footer = div()
            .flex()
            .items_center()
            .justify_between()
            .px_4()
            .py_3()
            .child(
                div().when(can_manage && !self.groups.is_empty(), |this| {
                    this.child(
                        div()
                            .id("rx-clear-all-btn")
                            .px_3()
                            .py_1p5()
                            .rounded(theme.radius_sm)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.color_error.opacity(0.14)))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.clear_all(cx)))
                            .child(Label::new("Clear all reactions").size(12.5).weight(600.).color(theme.color_error)),
                    )
                }),
            )
            .child(
                Button::new("rx-close", "Close").on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(DismissEvent))),
            );

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(theme.color_border_divider)
            .child(Label::new("Reactions").size(15.).weight(600.).color(theme.color_text_primary))
            .child(
                div()
                    .id("rx-modal-close-x")
                    .p_1()
                    .rounded(theme.radius_sm)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.color_surface_hover))
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(DismissEvent)))
                    .child(Icon::new(IconName::Close).size(px(16.)).color(theme.color_text_muted)),
            );

        let card = dialog_card(480., cx)
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(header)
            .child(body)
            .child(footer);

        Modal::new("reactions-modal", true)
            .on_close(cx.listener(|_, _: &CloseRequest, _, cx| cx.emit(DismissEvent)))
            .child(card)
    }
}
