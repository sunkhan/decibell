//! [`ForumPane`]: dedicated Forum Channel board plugged into `Slot::Forum`.
//!
//! Features:
//! - Guidelines banner (when `channel.topic` is set)
//! - Search box, Sort toggle (`Recent Activity` / `Newest`), `Active` / `Archived` toggle, and `+ New Post`
//! - Scrollable/wrapping custom colored Tag filter pills
//! - Collapsible inline New Post composer (Title, Body, selectable Tags respecting `moderated` & `require_forum_tag`)
//! - Post cards with Pinned / Locked badges, colored Tag chips, snippet, author, reply count & timestamp
//! - Split View when a post is selected: compact post feed on the left + live post thread (`ChatPane`) on the right
//!   with OP badge, tag pills, Pin / Lock / Archive / Delete controls, and Close (`×`) button.

use std::collections::HashSet;

use decibell_common::{Watch, display_name, person_name_color};
use decibell_model::actions::threads::{self, EditThreadRequest, NewThreadRequest};
use decibell_model::regional::Regional;
use decibell_model::stores::community::{Channel, ChannelKind, ForumTag, Thread};
use decibell_model::stores::permissions::perm;
use decibell_model::{ChannelId, Model, ServerId};
use decibell_text::input::{InputEvent, InputState};
use decibell_ui::{
    ActiveTheme as _, ConfirmModal, ConfirmTone, FontRole, Icon, IconName, Label, ScrollArea, ScrollHandle, TextField,
    title_tooltip,
};
use gpui::{
    AnyElement, AppContext as _, ClickEvent, Context, Entity, Hsla, IntoElement, Render, SharedString, StyleRefinement,
    Subscription, Window, div, prelude::*, px, rgb,
};

use crate::pane::ChatPane;

pub struct ForumPane {
    model: Model,
    channel: Option<(ServerId, ChannelId)>,
    active_post: Option<ChannelId>,
    /// Embedded live chat pane for the open forum post in split view.
    post_chat: Option<(ServerId, ChannelId, Entity<ChatPane>)>,
    /// Search / filter / sort controls.
    search_input: Entity<InputState>,
    selected_tags: HashSet<i64>,
    sort: i32,
    show_archived: bool,
    /// Inline New Post composer state.
    composing: bool,
    post_title: Entity<InputState>,
    post_body: Entity<InputState>,
    post_tags: Vec<i64>,
    focus_post_title: bool,
    /// Delete post confirmation.
    confirm_delete: Option<ChannelId>,
    scroll: ScrollHandle,
    community: Option<(ServerId, [Subscription; 4])>,
    _subs: Vec<Subscription>,
    _watch: Watch,
}

impl ForumPane {
    pub fn for_active_channel(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let search_input = cx.new(|cx| InputState::single_line(window, cx).max_length(128).placeholder("Search or create a post…"));
        let post_title = cx.new(|cx| InputState::single_line(window, cx).max_length(100).placeholder("Post title…"));
        let post_body = cx.new(|cx| InputState::multi_line(window, cx).max_length(4000).placeholder("Write your post…"));

        let mut subs = Vec::new();
        subs.push(cx.subscribe(&search_input, |_, _, e: &InputEvent, cx| {
            if *e == InputEvent::Change {
                cx.notify();
            }
        }));
        subs.push(cx.subscribe(&post_title, |this, _, e: &InputEvent, cx| match e {
            InputEvent::Change => cx.notify(),
            InputEvent::Escape => {
                this.composing = false;
                cx.notify();
            }
            _ => {}
        }));
        subs.push(cx.subscribe(&post_body, |this, _, e: &InputEvent, cx| match e {
            InputEvent::Change => cx.notify(),
            InputEvent::Escape => {
                this.composing = false;
                cx.notify();
            }
            _ => {}
        }));

        subs.push(cx.observe(&model.nav, |this, nav, cx| {
            let nav = nav.read(cx);
            let next_ch = nav.active_channel_key().map(|(s, c)| (s, c.clone()));
            let next_post = nav.active_thread.clone();
            let ch_changed = this.channel != next_ch;
            let post_changed = this.active_post != next_post;
            if ch_changed {
                this.channel = next_ch.clone();
                this.selected_tags.clear();
                this.show_archived = false;
                this.composing = false;
                this.post_tags.clear();
                this.confirm_delete = None;
                this.search_input.update(cx, |s, cx| s.clear(cx));
                if let Some((server, ch_id)) = next_ch {
                    let default_sort = this
                        .model
                        .community(server, cx)
                        .and_then(|c| c.channels.read(cx).get(&ch_id).map(|ch| ch.default_forum_sort))
                        .unwrap_or(0);
                    this.sort = default_sort;
                    threads::list_threads(server, ch_id, false, default_sort, Vec::new(), None, cx);
                }
            }
            if post_changed {
                this.active_post = next_post;
            }
            if ch_changed || post_changed {
                cx.notify();
            }
        }));

        let mut watch = Watch::new();
        watch
            .store(&model.communities, cx)
            .store(&model.users, cx);

        let nav = model.nav.read(cx);
        let channel = nav.active_channel_key().map(|(s, c)| (s, c.clone()));
        let active_post = nav.active_thread.clone();
        let mut sort = 0;
        if let Some((server, ch_id)) = channel.clone() {
            sort = model
                .community(server, cx)
                .and_then(|c| c.channels.read(cx).get(&ch_id).map(|ch| ch.default_forum_sort))
                .unwrap_or(0);
            threads::list_threads(server, ch_id, false, sort, Vec::new(), None, cx);
        }

        Self {
            model,
            channel,
            active_post,
            post_chat: None,
            search_input,
            selected_tags: HashSet::new(),
            sort,
            show_archived: false,
            composing: false,
            post_title,
            post_body,
            post_tags: Vec::new(),
            focus_post_title: false,
            confirm_delete: None,
            scroll: ScrollHandle::new(),
            community: None,
            _subs: subs,
            _watch: watch,
        }
    }

    fn reload_list(&self, cx: &mut Context<Self>) {
        let Some((server, ch_id)) = self.channel.clone() else { return };
        let tags: Vec<i64> = self.selected_tags.iter().copied().collect();
        let query = self.search_input.read(cx).value().trim().to_string();
        threads::list_threads(
            server,
            ch_id,
            self.show_archived,
            self.sort,
            tags,
            (!query.is_empty()).then_some(query),
            cx,
        );
    }

    fn toggle_filter_tag(&mut self, tag_id: i64, cx: &mut Context<Self>) {
        if !self.selected_tags.remove(&tag_id) {
            self.selected_tags.insert(tag_id);
        }
        self.reload_list(cx);
        cx.notify();
    }

    fn toggle_post_tag(&mut self, tag_id: i64, cx: &mut Context<Self>) {
        if let Some(pos) = self.post_tags.iter().position(|t| *t == tag_id) {
            self.post_tags.remove(pos);
        } else if self.post_tags.len() < 5 {
            self.post_tags.push(tag_id);
        }
        cx.notify();
    }

    fn submit_post(&mut self, require_tag: bool, cx: &mut Context<Self>) {
        let Some((server, ch_id)) = self.channel.clone() else { return };
        let title = self.post_title.read(cx).value().trim().to_string();
        let body = self.post_body.read(cx).value().trim().to_string();
        if title.is_empty() || body.is_empty() {
            return;
        }
        if require_tag && self.post_tags.is_empty() {
            return;
        }
        let tags = std::mem::take(&mut self.post_tags);
        self.post_title.update(cx, |s, cx| s.clear(cx));
        self.post_body.update(cx, |s, cx| s.clear(cx));
        self.composing = false;
        threads::create_thread(
            NewThreadRequest {
                server,
                parent_channel: ch_id,
                parent_message_id: None,
                name: title,
                content: Some(body),
                attachment_ids: Vec::new(),
                tag_ids: tags,
                auto_archive_minutes: None,
            },
            cx,
        );
        cx.notify();
    }
}

fn tag_color(tag: &ForumTag, default_accent: Hsla) -> Hsla {
    if tag.color == 0 {
        default_accent
    } else {
        rgb(tag.color).into()
    }
}

fn format_post_time(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let delta = (now - ts).max(0);
    if delta < 60 {
        "just now".into()
    } else if delta < 3600 {
        format!("{}m ago", delta / 60)
    } else if delta < 86400 {
        format!("{}h ago", delta / 3600)
    } else if delta < 86400 * 14 {
        format!("{}d ago", delta / 86400)
    } else {
        decibell_model::regional::local(ts)
            .map(|t| Regional::get().short_date(t.date))
            .unwrap_or_default()
    }
}

impl Render for ForumPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.clone();
        let Some((server, channel_id)) = self.channel.clone() else {
            return div().size_full().bg(cx.theme().color_bg_mid);
        };
        let community = model.community(server, cx);
        if self.community.as_ref().map(|(id, _)| *id) != community.as_ref().map(|c| c.id) {
            self.community = community.as_ref().map(|c| {
                (
                    c.id,
                    [
                        cx.observe(&c.channels, |_, _, cx| cx.notify()),
                        cx.observe(&c.threads, |_, _, cx| cx.notify()),
                        cx.observe(&c.roster, |_, _, cx| cx.notify()),
                        cx.observe(&c.roles, |_, _, cx| cx.notify()),
                    ],
                )
            });
        }
        if std::mem::take(&mut self.focus_post_title) && self.composing {
            let title = self.post_title.clone();
            window.defer(cx, move |window, cx| title.update(cx, |s, cx| s.focus(window, cx)));
        }

        let channel: Option<Channel> = community
            .as_ref()
            .and_then(|c| c.channels.read(cx).get(&channel_id).cloned())
            .filter(|c| c.kind == ChannelKind::Forum);
        let Some(channel) = channel else {
            return div().size_full().bg(cx.theme().color_bg_mid);
        };

        let me = model.auth.read(cx).uid;
        let can_create = model.channel_permission(server, &channel_id, perm::CREATE_PUBLIC_THREADS, cx);
        let can_manage = model.channel_permission(server, &channel_id, perm::MANAGE_THREADS, cx);

        // Keep embedded split-view ChatPane synced to `active_post`.
        let open_post: Option<Thread> = self
            .active_post
            .as_ref()
            .and_then(|pid| community.as_ref().and_then(|c| c.threads.read(cx).get(pid).cloned()))
            .filter(|t| t.parent_channel_id == channel_id);
        match &open_post {
            Some(post) => {
                let needs_new = !self
                    .post_chat
                    .as_ref()
                    .is_some_and(|(s, id, _)| *s == server && *id == post.id);
                if needs_new {
                    let pid = post.id.clone();
                    let pane = cx.new(|cx| ChatPane::new(server, pid.clone(), window, cx));
                    self.post_chat = Some((server, pid, pane));
                }
            }
            None => {
                self.post_chat = None;
            }
        }

        // Gather & client-filter posts.
        let query = self.search_input.read(cx).value().trim().to_lowercase();
        let all_posts: Vec<Thread> = community
            .as_ref()
            .map(|c| {
                c.threads
                    .read(cx)
                    .for_parent(&channel_id, self.show_archived, self.sort)
                    .into_iter()
                    .filter(|t| {
                        if !self.selected_tags.is_empty()
                            && !self.selected_tags.iter().all(|tid| t.tag_ids.contains(tid))
                        {
                            return false;
                        }
                        if !query.is_empty()
                            && !t.name.to_lowercase().contains(&query)
                            && !t.starter_preview.to_lowercase().contains(&query)
                        {
                            return false;
                        }
                        true
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let split = open_post.is_some();
        let theme = cx.theme();
        let (
            bg_mid,
            bg_dark,
            bg_light,
            bg_lighter,
            surface_hover,
            surface_active,
            border,
            border_divider,
            text_bright,
            text_primary,
            text_secondary,
            text_muted,
            accent,
            accent_hover,
            accent_soft,
            accent_bright,
            on_accent,
            warning,
            danger,
            radius_sm,
            radius_md,
            radius_lg,
        ) = (
            theme.color_bg_mid,
            theme.color_bg_dark,
            theme.color_bg_light,
            theme.color_bg_lighter,
            theme.color_surface_hover,
            theme.color_surface_active,
            theme.color_border,
            theme.color_border_divider,
            theme.color_text_bright,
            theme.color_text_primary,
            theme.color_text_secondary,
            theme.color_text_muted,
            theme.color_accent,
            theme.color_accent_hover,
            theme.color_accent_soft,
            theme.color_accent_bright,
            theme.color_on_accent,
            theme.color_warning,
            theme.color_danger,
            theme.radius_sm,
            theme.radius_md,
            theme.radius_lg,
        );

        // ── Top Search + New Post Row (Discord-style full-width bar) ──
        let search_row = div()
            .flex()
            .items_center()
            .gap_2p5()
            .w_full()
            .child(
                div().flex_1().min_w(px(160.)).child(
                    TextField::new("forum-search")
                        .leading_icon(IconName::SettingsSearch)
                        .editor(&self.search_input),
                ),
            )
            .when(can_create, |this| {
                let open = self.composing;
                this.child(
                    div()
                        .id("forum-new-post-btn")
                        .flex()
                        .flex_none()
                        .h_10()
                        .items_center()
                        .gap_1p5()
                        .rounded(radius_md)
                        .bg(if open { surface_active } else { accent })
                        .px_3p5()
                        .cursor_pointer()
                        .hover(move |s| s.bg(if open { surface_hover } else { accent_hover }))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.composing = !this.composing;
                            if this.composing {
                                this.focus_post_title = true;
                            }
                            cx.notify();
                        }))
                        .child(
                            Icon::new(if open { IconName::Close } else { IconName::ChatForum })
                                .size(px(14.))
                                .color(if open { text_primary } else { on_accent }),
                        )
                        .child(
                            Label::new(if open { "Close" } else { "New Post" })
                                .size(13.)
                                .weight(600.)
                                .color(if open { text_primary } else { on_accent })
                                .nowrap(),
                        ),
                )
            });

        // ── Guidelines Banner (if channel.topic set) ──
        let guidelines = (!channel.topic.is_empty() && !split).then(|| {
            div()
                .flex()
                .items_start()
                .gap_2()
                .rounded(radius_md)
                .border_1()
                .border_color(border_divider)
                .bg(bg_dark.opacity(0.6))
                .px_3()
                .py_2()
                .child(Icon::new(IconName::Info).size(px(14.)).color(accent_bright))
                .child(
                    Label::new(channel.topic.clone())
                        .size(12.5)
                        .line_height(18.)
                        .color(text_secondary),
                )
        });

        // ── Filter & Sort Pill Bar (Sort, Active/Archived, Tag Pills) ──
        let filter_bar = {
            let has_filter = !self.selected_tags.is_empty();
            let mut bar = div().flex().flex_wrap().items_center().gap_1p5().w_full();
            bar = bar
                .child(
                    div()
                        .id("forum-sort-toggle")
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_1p5()
                        .rounded_full()
                        .border_1()
                        .border_color(border_divider)
                        .bg(bg_dark)
                        .px_3()
                        .py_1()
                        .cursor_pointer()
                        .hover(move |s| s.bg(surface_hover).border_color(border))
                        .tooltip(title_tooltip("Switch sort order"))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.sort = if this.sort == 0 { 1 } else { 0 };
                            this.reload_list(cx);
                            cx.notify();
                        }))
                        .child(
                            Label::new(if self.sort == 0 { "Sort: Recent" } else { "Sort: Newest" })
                                .size(12.)
                                .weight(500.)
                                .color(text_secondary)
                                .nowrap(),
                        ),
                )
                .child(
                    div()
                        .id("forum-archived-toggle")
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_1()
                        .rounded_full()
                        .border_1()
                        .border_color(if self.show_archived { accent } else { border_divider })
                        .bg(if self.show_archived { accent_soft } else { bg_dark })
                        .px_3()
                        .py_1()
                        .cursor_pointer()
                        .hover(move |s| s.bg(surface_hover).border_color(border))
                        .tooltip(title_tooltip(if self.show_archived { "Showing archived posts" } else { "Show archived posts" }))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.show_archived = !this.show_archived;
                            this.reload_list(cx);
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::ChatArchive)
                                .size(px(12.5))
                                .color(if self.show_archived { accent_bright } else { text_muted }),
                        )
                        .child(
                            Label::new(if self.show_archived { "Archived" } else { "Active" })
                                .size(12.)
                                .weight(500.)
                                .color(if self.show_archived { accent_bright } else { text_secondary })
                                .nowrap(),
                        ),
                );
            if !channel.forum_tags.is_empty() {
                bar = bar.child(div().mx_1().flex_none().h_4().w(px(1.)).bg(border_divider));
                for tag in &channel.forum_tags {
                    let tid = tag.id;
                    let selected = self.selected_tags.contains(&tid);
                    let col = tag_color(tag, accent);
                    bar = bar.child(
                        div()
                            .id(SharedString::from(format!("forum-filter-tag-{tid}")))
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded_full()
                            .border_1()
                            .border_color(if selected { col } else { border_divider })
                            .bg(if selected { col.opacity(0.18) } else { bg_dark })
                            .px_2p5()
                            .py_1()
                            .cursor_pointer()
                            .hover(move |s| s.bg(col.opacity(0.14)).border_color(col.opacity(0.5)))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.toggle_filter_tag(tid, cx)))
                            .child(div().size(px(7.)).rounded_full().bg(col))
                            .child(
                                Label::new(tag.name.clone())
                                    .size(12.)
                                    .weight(if selected { 600. } else { 500. })
                                    .color(if selected { text_bright } else { text_secondary })
                                    .nowrap(),
                            ),
                    );
                }
                bar = bar.child(
                    div()
                        .id("forum-filter-all")
                        .rounded_full()
                        .border_1()
                        .border_color(if !has_filter { accent } else { border_divider })
                        .bg(if !has_filter { accent_soft } else { bg_dark })
                        .px_2p5()
                        .py_1()
                        .cursor_pointer()
                        .hover(move |s| s.bg(surface_hover))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            if !this.selected_tags.is_empty() {
                                this.selected_tags.clear();
                                this.reload_list(cx);
                                cx.notify();
                            }
                        }))
                        .child(
                            Label::new("All")
                                .size(12.)
                                .weight(if !has_filter { 600. } else { 500. })
                                .color(if !has_filter { accent_bright } else { text_muted })
                                .nowrap(),
                        ),
                );
            }
            bar
        };

        // ── Inline New Post Composer ──
        let composer_card = (self.composing && can_create).then(|| {
            let title_ok = !self.post_title.read(cx).value().trim().is_empty();
            let body_ok = !self.post_body.read(cx).value().trim().is_empty();
            let tags_ok = !channel.require_forum_tag || !self.post_tags.is_empty();
            let can_submit = title_ok && body_ok && tags_ok;
            let req_tag = channel.require_forum_tag;

            let available_tags: Vec<&ForumTag> = channel
                .forum_tags
                .iter()
                .filter(|t| !t.moderated || can_manage)
                .collect();

            let mut tag_picker = div().flex().flex_wrap().items_center().gap_1p5();
            for tag in &available_tags {
                let tid = tag.id;
                let picked = self.post_tags.contains(&tid);
                let col = tag_color(tag, accent);
                tag_picker = tag_picker.child(
                    div()
                        .id(SharedString::from(format!("new-post-tag-{tid}")))
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded_full()
                        .border_1()
                        .border_color(if picked { col } else { border_divider })
                        .bg(if picked { col.opacity(0.22) } else { bg_mid })
                        .px_2p5()
                        .py_0p5()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.toggle_post_tag(tid, cx)))
                        .child(div().size(px(7.)).rounded_full().bg(col))
                        .child(
                            Label::new(tag.name.clone())
                                .size(11.5)
                                .weight(if picked { 600. } else { 500. })
                                .color(if picked { text_bright } else { text_secondary }),
                        ),
                );
            }

            div()
                .flex()
                .flex_col()
                .gap_2p5()
                .rounded(radius_lg)
                .border_1()
                .border_color(accent.opacity(0.4))
                .bg(bg_dark)
                .p_3p5()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(Label::new("New Post").size(13.).weight(600.).color(text_bright))
                        .when(req_tag && self.post_tags.is_empty(), |s| {
                            s.child(Label::new("Select at least 1 tag").size(11.5).color(warning))
                        }),
                )
                .child(TextField::new("forum-post-title").editor(&self.post_title))
                .child(TextField::new("forum-post-body").editor(&self.post_body))
                .when(!available_tags.is_empty(), |s| s.child(tag_picker))
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            div()
                                .id("forum-cancel-post")
                                .rounded(radius_sm)
                                .px_3()
                                .py_1p5()
                                .cursor_pointer()
                                .hover(move |s| s.bg(surface_hover))
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.composing = false;
                                    cx.notify();
                                }))
                                .child(Label::new("Cancel").size(12.5).color(text_muted)),
                        )
                        .child(
                            div()
                                .id("forum-submit-post")
                                .rounded(radius_sm)
                                .bg(if can_submit { accent } else { surface_hover })
                                .px_3p5()
                                .py_1p5()
                                .when(can_submit, |s| s.cursor_pointer().hover(move |h| h.bg(accent_hover)))
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.submit_post(req_tag, cx);
                                }))
                                .child(
                                    Label::new("Post")
                                        .size(12.5)
                                        .weight(600.)
                                        .color(if can_submit { on_accent } else { text_muted }),
                                ),
                        ),
                )
        });

        // ── Full-Width Discord-Style Post Cards Feed ──
        let mut cards: Vec<AnyElement> = Vec::with_capacity(all_posts.len() + 1);
        if all_posts.is_empty() {
            cards.push(
                div()
                    .py_12()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::ChatForum).size(px(28.)).color(text_muted))
                    .child(
                        Label::new(if !query.is_empty() || !self.selected_tags.is_empty() {
                            "No posts match your filters"
                        } else if self.show_archived {
                            "No archived posts"
                        } else {
                            "No posts yet — start the first discussion!"
                        })
                        .size(13.5)
                        .color(text_muted),
                    )
                    .into_any_element(),
            );
        } else {
            let has_pinned = all_posts.iter().any(|p| p.pinned);
            let mut emitted_regular_header = false;
            for post in &all_posts {
                if has_pinned && !post.pinned && !emitted_regular_header {
                    emitted_regular_header = true;
                    cards.push(
                        div()
                            .pt_2()
                            .pb_0p5()
                            .child(
                                Label::new("Older Posts")
                                    .font(FontRole::Channel)
                                    .size(12.)
                                    .weight(500.)
                                    .color(text_muted),
                            )
                            .into_any_element(),
                    );
                }
                let pid = post.id.clone();
                let ch_open = channel_id.clone();
                let selected = open_post.as_ref().is_some_and(|p| p.id == post.id);
                let author = display_name(Some(server), post.creator_uid, &post.creator_name, cx);
                let author_color = person_name_color(Some(server), post.creator_uid, cx);
                let time_label = format_post_time(post.last_activity_at.max(post.created_at));
                let preview_line = post.starter_preview.replace('\n', " ");
                let preview_trimmed = preview_line.trim();
                let has_top_badges = post.pinned || post.locked || !post.tag_ids.is_empty();

                let mut top_badges = div().flex().flex_wrap().items_center().gap_1p5();
                if post.pinned {
                    top_badges = top_badges.child(
                        div()
                            .id(SharedString::from(format!("forum-pin-{pid}")))
                            .flex()
                            .size_5()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(accent.opacity(0.22))
                            .tooltip(title_tooltip("Pinned post"))
                            .child(Icon::new(IconName::ChatPin).size(px(11.)).color(accent_bright)),
                    );
                }
                if post.locked {
                    top_badges = top_badges.child(
                        div()
                            .id(SharedString::from(format!("forum-lock-{pid}")))
                            .flex()
                            .size_5()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(warning.opacity(0.18))
                            .tooltip(title_tooltip("Locked post"))
                            .child(Icon::new(IconName::ChatLock).size(px(11.)).color(warning)),
                    );
                }
                for tid in &post.tag_ids {
                    if let Some(ft) = channel.forum_tags.iter().find(|t| t.id == *tid) {
                        let col = tag_color(ft, accent);
                        top_badges = top_badges.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .rounded_full()
                                .border_1()
                                .border_color(col.opacity(0.28))
                                .bg(col.opacity(0.14))
                                .px_2()
                                .py(px(1.5))
                                .child(div().size(px(6.)).rounded_full().bg(col))
                                .child(Label::new(ft.name.clone()).size(11.5).weight(500.).color(text_primary).nowrap()),
                        );
                    }
                }

                let card = div()
                    .id(SharedString::from(format!("forum-post-card-{pid}")))
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .rounded(radius_lg)
                    .border_1()
                    .border_color(if selected { accent } else { border_divider })
                    .bg(if selected { surface_active } else { bg_dark })
                    .px_4()
                    .py_3()
                    .cursor_pointer()
                    .when(!selected, |s| s.hover(move |h| h.bg(bg_light).border_color(border)))
                    .on_click(move |_: &ClickEvent, _, cx| {
                        threads::open_thread(server, ch_open.clone(), pid.clone(), cx);
                    })
                    // Top badges row (Pinned circle / Locked / Tag pills)
                    .when(has_top_badges, |s| s.child(top_badges))
                    // Bold post title
                    .child(
                        Label::new(post.name.clone())
                            .font(FontRole::Display)
                            .size(15.)
                            .weight(600.)
                            .color(text_bright)
                            .truncate(),
                    )
                    // Author: preview snippet (single-line, role-colored author like Discord)
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap_1p5()
                            .min_w_0()
                            .w_full()
                            .child(
                                Label::new(if preview_trimmed.is_empty() {
                                    author.clone()
                                } else {
                                    SharedString::from(format!("{author}:"))
                                })
                                .font(FontRole::Channel)
                                .size(13.)
                                .weight(500.)
                                .color(author_color)
                                .nowrap(),
                            )
                            .when(!preview_trimmed.is_empty(), |s| {
                                s.child(
                                    div().min_w_0().flex_1().child(
                                        Label::new(SharedString::from(preview_trimmed.to_string()))
                                            .size(13.)
                                            .color(text_secondary)
                                            .truncate(),
                                    ),
                                )
                            }),
                    )
                    // Compact left-aligned footer meta (messages, attachments, relative time)
                    .child(
                        div()
                            .mt_0p5()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(Icon::new(IconName::ChatThread).size(px(12.5)).color(text_muted))
                                    .child(
                                        Label::new(post.message_count.to_string())
                                            .font(FontRole::Meta)
                                            .size(12.)
                                            .color(text_muted)
                                            .nowrap(),
                                    ),
                            )
                            .when(post.starter_attachment_count > 0, |s| {
                                s.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(Icon::new(IconName::ComposerAttach).size(px(12.)).color(text_muted))
                                        .child(
                                            Label::new(post.starter_attachment_count.to_string())
                                                .font(FontRole::Meta)
                                                .size(12.)
                                                .color(text_muted)
                                                .nowrap(),
                                        ),
                                )
                            })
                            .when(!time_label.is_empty(), |s| {
                                s.child(
                                    Label::new(format!("·  {time_label}"))
                                        .font(FontRole::Meta)
                                        .size(12.)
                                        .color(text_muted)
                                        .nowrap(),
                                )
                            }),
                    );
                cards.push(card.into_any_element());
            }
        }

        let feed_col = div()
            .flex()
            .flex_col()
            .h_full()
            .map(|this| {
                if split {
                    this.w(px(380.)).flex_none().border_r_1().border_color(border_divider)
                } else {
                    this.flex_1().min_w_0()
                }
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .flex_col()
                    .gap_2p5()
                    .px_4()
                    .pt_3p5()
                    .pb_2p5()
                    .child(search_row)
                    .child(filter_bar)
                    .children(guidelines)
                    .children(composer_card),
            )
            .child(
                ScrollArea::new("forum-feed-scroll")
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .w_full()
                            .px_4()
                            .pt_1()
                            .pb_4()
                            .children(cards),
                    ),
            );

        // ── Split View Right Column: Live Post Reader ──
        let post_reader = open_post.and_then(|post| {
            let (_, _, chat) = self.post_chat.as_ref()?;
            let tid = post.id.clone();
            let is_pinned = post.pinned;
            let is_locked = post.locked;
            let is_archived = post.archived;
            let is_creator = post.creator_uid == me;
            let can_archive = can_manage || (is_creator && !is_locked);
            let op_name = display_name(Some(server), post.creator_uid, &post.creator_name, cx);

            let mut post_tags_el = div().flex().flex_wrap().items_center().gap_1();
            for tag_id in &post.tag_ids {
                if let Some(ft) = channel.forum_tags.iter().find(|t| t.id == *tag_id) {
                    let col = tag_color(ft, accent);
                    post_tags_el = post_tags_el.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .rounded_full()
                            .bg(col.opacity(0.18))
                            .px_2()
                            .py(px(1.5))
                            .child(div().size(px(6.)).rounded_full().bg(col))
                            .child(Label::new(ft.name.clone()).size(11.).weight(500.).color(text_primary)),
                    );
                }
            }

            let icon_btn = |id: &'static str, icon: IconName, tip: &'static str, active_col: Option<Hsla>| {
                div()
                    .id(id)
                    .flex()
                    .size_7()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(radius_sm)
                    .cursor_pointer()
                    .hover(move |s| s.bg(surface_hover))
                    .tooltip(title_tooltip(tip))
                    .child(Icon::new(icon).size(px(15.)).color(active_col.unwrap_or(text_muted)))
            };

            let post_header = div()
                .flex()
                .flex_none()
                .flex_col()
                .gap_1p5()
                .border_b_1()
                .border_color(border_divider)
                .bg(bg_dark)
                .px_4()
                .py_2p5()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .when(is_pinned, |s| {
                                    s.child(Icon::new(IconName::ChatPin).size(px(14.)).color(accent_bright))
                                })
                                .child(
                                    Label::new(post.name.clone())
                                        .font(FontRole::Display)
                                        .size(15.5)
                                        .weight(600.)
                                        .color(text_bright)
                                        .truncate(),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap_1()
                                .when(can_manage, |s| {
                                    let tid_pin = tid.clone();
                                    s.child(
                                        icon_btn(
                                            "post-pin",
                                            IconName::ChatPin,
                                            if is_pinned { "Unpin post" } else { "Pin post" },
                                            is_pinned.then_some(accent_bright),
                                        )
                                        .on_click(move |_: &ClickEvent, _, cx| {
                                            threads::update_thread(
                                                EditThreadRequest {
                                                    server,
                                                    thread_id: tid_pin.clone(),
                                                    name: None,
                                                    archived: None,
                                                    locked: None,
                                                    pinned: Some(!is_pinned),
                                                    auto_archive_minutes: None,
                                                    replace_tags: false,
                                                    tag_ids: Vec::new(),
                                                },
                                                cx,
                                            );
                                        }),
                                    )
                                })
                                .when(can_manage, |s| {
                                    let tid_lock = tid.clone();
                                    s.child(
                                        icon_btn(
                                            "post-lock",
                                            IconName::ChatLock,
                                            if is_locked { "Unlock post" } else { "Lock post" },
                                            is_locked.then_some(warning),
                                        )
                                        .on_click(move |_: &ClickEvent, _, cx| {
                                            threads::update_thread(
                                                EditThreadRequest {
                                                    server,
                                                    thread_id: tid_lock.clone(),
                                                    name: None,
                                                    archived: None,
                                                    locked: Some(!is_locked),
                                                    pinned: None,
                                                    auto_archive_minutes: None,
                                                    replace_tags: false,
                                                    tag_ids: Vec::new(),
                                                },
                                                cx,
                                            );
                                        }),
                                    )
                                })
                                .when(can_archive, |s| {
                                    let tid_arc = tid.clone();
                                    s.child(
                                        icon_btn(
                                            "post-archive",
                                            IconName::ChatArchive,
                                            if is_archived { "Unarchive post" } else { "Archive post" },
                                            is_archived.then_some(accent_bright),
                                        )
                                        .on_click(move |_: &ClickEvent, _, cx| {
                                            threads::update_thread(
                                                EditThreadRequest {
                                                    server,
                                                    thread_id: tid_arc.clone(),
                                                    name: None,
                                                    archived: Some(!is_archived),
                                                    locked: None,
                                                    pinned: None,
                                                    auto_archive_minutes: None,
                                                    replace_tags: false,
                                                    tag_ids: Vec::new(),
                                                },
                                                cx,
                                            );
                                        }),
                                    )
                                })
                                .when(can_archive, |s| {
                                    let tid_del = tid.clone();
                                    s.child(
                                        icon_btn("post-delete", IconName::ChatTrash, "Delete post", Some(danger.opacity(0.85)))
                                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                                this.confirm_delete = Some(tid_del.clone());
                                                cx.notify();
                                            })),
                                    )
                                })
                                .child(
                                    icon_btn("post-close", IconName::Close, "Close post", None)
                                        .on_click(|_: &ClickEvent, _, cx| threads::close_thread(cx)),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .rounded(px(4.))
                                        .bg(accent_soft)
                                        .px_1p5()
                                        .py(px(1.))
                                        .child(Label::new("OP").size(10.).weight(700.).color(accent_bright)),
                                )
                                .child(Label::new(op_name).size(12.).weight(500.).color(text_secondary)),
                        )
                        .when(!post.tag_ids.is_empty(), |s| s.child(post_tags_el)),
                );

            Some(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .bg(bg_mid)
                    .child(post_header)
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .child(chat.clone().cached(StyleRefinement::default().size_full())),
                    ),
            )
        });

        let _ = bg_lighter;
        div()
            .relative()
            .flex()
            .size_full()
            .bg(bg_mid)
            .child(feed_col)
            .children(post_reader)
            .child(
                ConfirmModal::new("delete-forum-post", self.confirm_delete.is_some(), "Delete post", "Delete")
                    .message("Delete this forum post and all its replies? This cannot be undone.")
                    .tone(ConfirmTone::Danger)
                    .on_confirm(cx.listener(move |this, _, _, cx| {
                        if let Some(tid) = this.confirm_delete.take() {
                            threads::delete_thread(server, tid, cx);
                        }
                        cx.notify();
                    }))
                    .on_cancel(cx.listener(|this, _, _, cx| {
                        this.confirm_delete = None;
                        cx.notify();
                    })),
            )
    }
}
