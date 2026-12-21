//! A server channel's pane (`MainLayout`'s server branch, `features/chat/ChannelHeader.tsx`):
//! - Text channel: `#channel` + E2EE badge + topic + Threads popover button + members toggle + search,
//!   over `[Chat | MembersList]`.
//! - Text channel thread (full-canvas): `#parent > Thread Name` breadcrumb (clicking `#parent` returns
//!   to the text channel at its preserved scroll position), Join/Joined toggle, Archive/Lock actions,
//!   over `[Chat(thread) | MembersList(joined thread members)]`.
//! - Forum channel: forum icon + name + guidelines summary + search, over full-width `Slot::Forum`.

use decibell_common::{BoundsCell, Watch};
use decibell_model::actions::threads::{self, EditThreadRequest, NewThreadRequest};
use decibell_model::stores::community::{ChannelKind, Thread};
use decibell_model::stores::layout::LayoutEvent;
use decibell_model::stores::permissions::perm;
use decibell_model::{ChannelId, Model, ServerId};
use decibell_text::input::{InputEvent, InputState};
use decibell_ui::motion::{self, CubicBezier, Transition};
use decibell_ui::{
    ActiveTheme as _, ConfirmModal, ConfirmTone, DismissEvent, FontRole, Icon, IconName, Label, Popover, TextField,
    title_tooltip,
};
use gpui::{
    AnyElement, AnyView, App, AppContext as _, ClickEvent, Context, Entity, IntoElement, Render, SharedString,
    StyleRefinement, Subscription, Window, div, point, prelude::*, px,
};

use crate::members::MembersList;
use crate::slots::{PaneHost, Slot};

/// Height of the top workspace header bar across sidebars, channels, DMs, Home, and voice.
pub const HEADER_HEIGHT: f32 = 52.;
/// The members toggle's place and the search box: `w-[244px]`.
pub const SEARCH_BOX_WIDTH: f32 = 244.;

/// Slide animation for right-edge side panels (members list and DM friends rail).
pub const RIGHT_PANEL_SLIDE: Transition = Transition::new(220, CubicBezier::new(0.16, 1.0, 0.3, 1.0));

/// Clips a fixed-width right-hand panel (`MembersList`, `FriendsRail`) to `width * t` so it
/// glides smoothly into and out of the right edge without squishing or reflowing its rows.
pub fn slide_right_panel(width: f32, t: f32, child: AnyElement) -> AnyElement {
    let shown_w = (width * t).round().clamp(0., width);
    div()
        .relative()
        .flex_none()
        .w(px(shown_w))
        .h_full()
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .w(px(width))
                .h_full()
                .opacity(0.2 + 0.8 * t)
                .child(child),
        )
        .into_any_element()
}

pub struct ServerPane {
    model: Model,
    channel: Option<(ServerId, ChannelId)>,
    active_thread: Option<ChannelId>,
    members_panel: bool,
    chat: PaneHost,
    forum: PaneHost,
    right: PaneHost,
    search: PaneHost,
    members: Option<Entity<MembersList>>,
    community: Option<(ServerId, [Subscription; 2])>,
    /// Text-channel header "Threads" popover state.
    threads_popover_open: bool,
    threads_tab_archived: bool,
    creating_thread: bool,
    new_thread_name: Option<(Entity<InputState>, Subscription)>,
    focus_new_thread: bool,
    threads_btn_bounds: BoundsCell,
    confirm_delete_thread: Option<(ServerId, ChannelId, SharedString)>,
    _watch: Watch,
}

impl ServerPane {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch
            .store_if(&model.nav, cx, |this, nav, _| {
                let next_ch = nav.active_channel_key().map(|(s, c)| (s, c.clone()));
                let next_th = nav.active_thread.clone();
                let changed = this.channel != next_ch || this.active_thread != next_th;
                if this.channel != next_ch {
                    this.threads_popover_open = false;
                    this.creating_thread = false;
                }
                this.channel = next_ch;
                this.active_thread = next_th;
                changed
            })
            .store(&model.communities, cx)
            .event(&model.layout, cx, |_, e: &LayoutEvent| *e == LayoutEvent::Panels);
        let nav = model.nav.read(cx);
        let channel = nav.active_channel_key().map(|(s, c)| (s, c.clone()));
        let active_thread = nav.active_thread.clone();
        let members_panel = model.layout.read(cx).prefs().members_panel;
        Self {
            model,
            channel,
            active_thread,
            members_panel,
            chat: PaneHost::default(),
            forum: PaneHost::default(),
            right: PaneHost::default(),
            search: PaneHost::default(),
            members: None,
            community: None,
            threads_popover_open: false,
            threads_tab_archived: false,
            creating_thread: false,
            new_thread_name: None,
            focus_new_thread: false,
            threads_btn_bounds: BoundsCell::new(),
            confirm_delete_thread: None,
            _watch: watch,
        }
    }

    /// The default right panel: the member list while the members panel is on.
    fn members(&mut self, cx: &mut App) -> AnyView {
        self.members.get_or_insert_with(|| cx.new(MembersList::new)).clone().into()
    }

    fn toggle_threads_popover(&mut self, cx: &mut Context<Self>) {
        self.threads_popover_open = !self.threads_popover_open;
        self.creating_thread = false;
        if self.threads_popover_open
            && let Some((server, ch_id)) = self.channel.clone()
        {
            threads::list_threads(server, ch_id, self.threads_tab_archived, 0, Vec::new(), None, cx);
        }
        cx.notify();
    }

    fn set_threads_tab(&mut self, archived: bool, cx: &mut Context<Self>) {
        if self.threads_tab_archived != archived {
            self.threads_tab_archived = archived;
            if let Some((server, ch_id)) = self.channel.clone() {
                threads::list_threads(server, ch_id, archived, 0, Vec::new(), None, cx);
            }
            cx.notify();
        }
    }

    fn start_new_thread_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.creating_thread = true;
        if self.new_thread_name.is_none() {
            let input = cx.new(|cx| {
                InputState::single_line(window, cx)
                    .max_length(100)
                    .placeholder("Thread name…")
            });
            let sub = cx.subscribe(&input, |this, _, e: &InputEvent, cx| match e {
                InputEvent::Change => cx.notify(),
                InputEvent::Submit => this.submit_new_thread(cx),
                InputEvent::Escape => {
                    this.creating_thread = false;
                    cx.notify();
                }
                _ => {}
            });
            self.new_thread_name = Some((input, sub));
        } else if let Some((input, _)) = &self.new_thread_name {
            input.update(cx, |s, cx| s.clear(cx));
        }
        self.focus_new_thread = true;
        cx.notify();
    }

    fn submit_new_thread(&mut self, cx: &mut Context<Self>) {
        let Some((server, ch_id)) = self.channel.clone() else { return };
        let Some((input, _)) = &self.new_thread_name else { return };
        let name = input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        input.update(cx, |s, cx| s.clear(cx));
        self.creating_thread = false;
        self.threads_popover_open = false;
        threads::create_thread(
            NewThreadRequest {
                server,
                parent_channel: ch_id,
                parent_message_id: None,
                name,
                content: None,
                attachment_ids: Vec::new(),
                tag_ids: Vec::new(),
                auto_archive_minutes: None,
            },
            cx,
        );
        cx.notify();
    }
}

impl Render for ServerPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.clone();
        self.members_panel = model.layout.read(cx).prefs().members_panel;
        let community = self.channel.as_ref().and_then(|(s, _)| model.community(*s, cx));
        if self.community.as_ref().map(|(id, _)| *id) != community.as_ref().map(|c| c.id) {
            self.community = community.as_ref().map(|c| {
                (
                    c.id,
                    [
                        cx.observe(&c.channels, |_, _, cx| cx.notify()),
                        cx.observe(&c.threads, |_, _, cx| cx.notify()),
                    ],
                )
            });
        }
        if std::mem::take(&mut self.focus_new_thread)
            && let Some((input, _)) = &self.new_thread_name
        {
            let input = input.clone();
            window.defer(cx, move |window, cx| input.update(cx, |s, cx| s.focus(window, cx)));
        }

        let channel = self
            .channel
            .as_ref()
            .and_then(|(_, id)| community.as_ref().and_then(|c| c.channels.read(cx).get(id).cloned()));
        let is_forum = channel.as_ref().is_some_and(|c| c.kind == ChannelKind::Forum);
        let forum_thread_open = is_forum
            && self.active_thread.as_ref().is_some_and(|tid| {
                community
                    .as_ref()
                    .and_then(|c| c.threads.read(cx).get(tid))
                    .is_some_and(|t| Some(&t.parent_channel_id) == self.channel.as_ref().map(|(_, cid)| cid))
            });
        let active_text_thread: Option<Thread> = if !is_forum {
            self.active_thread
                .as_ref()
                .and_then(|tid| community.as_ref().and_then(|c| c.threads.read(cx).get(tid).cloned()))
        } else {
            None
        };

        let empty = |_: &mut Window, cx: &mut App| -> AnyView { cx.new(|_| Empty).into() };
        let search = self.search.view(Slot::HeaderSearch, window, cx, Some(&empty));

        let main_view = if is_forum {
            self.forum.view(Slot::Forum, window, cx, None)
        } else {
            self.chat.view(Slot::Chat, window, cx, None)
        };

        // Right panel: visible on text channels, text threads, and Forum channels while no forum
        // post is open (opening a forum post slides the members list out so the split post reader
        // gets the right side).
        let show_members = self.members_panel && !forum_thread_open;
        let right: Option<gpui::AnyElement> =
            if !forum_thread_open && crate::slots::pane_builder(cx, Slot::RightPanel).is_some() {
                Some(self.right.view(Slot::RightPanel, window, cx, None).into_any_element())
            } else {
                let t = motion::transition_flag(window, cx, "members-panel-slide", show_members, RIGHT_PANEL_SLIDE);
                if show_members || t > 0. {
                    let members = self
                        .members(cx)
                        .cached(StyleRefinement::default().w(px(crate::members::MEMBERS_WIDTH)).h_full())
                        .into_any_element();
                    Some(slide_right_panel(crate::members::MEMBERS_WIDTH, t, members))
                } else {
                    self.members = None;
                    None
                }
            };

        let theme = cx.theme();
        let me = model.auth.read(cx).uid;

        let header = self.channel.as_ref().map(|(server, id)| {
            let server = *server;
            let name = channel.as_ref().map_or_else(|| id.clone(), |c| c.name.clone());
            let topic = channel.as_ref().map(|c| c.topic.clone()).filter(|t| !t.is_empty());
            decibell_harness::probes::text("channel-header-topic", &topic.clone().unwrap_or_default());
            let encrypted = channel.as_ref().is_some_and(|c| c.encrypted);
            let title = |text: SharedString, color| {
                Label::new(text)
                    .font(FontRole::Display)
                    .size(theme.scaled.text_title)
                    .weight(theme.palette.font_weight_emphasis)
                    .tracking(theme.palette.tracking_title)
                    .color(color)
                    .truncate()
            };
            let visible = self.members_panel;
            let active_threads_count = if !is_forum && active_text_thread.is_none() {
                community.as_ref().map_or(0, |c| c.threads.read(cx).active_count(id))
            } else {
                0
            };

            let mut bar = div()
                .flex()
                .flex_none()
                .h(px(HEADER_HEIGHT))
                .items_center()
                .bg(theme.color_bg_dark)
                .border_b_1()
                .border_color(theme.color_border_divider)
                .pl_4()
                .pr_2();

            if let Some(th) = active_text_thread.clone() {
                // Full-canvas Text Channel Thread breadcrumb header: `#general > Thread Name`
                // Clicking `#general` returns immediately to the text channel at its saved scroll position.
                let tid = th.id.clone();
                let is_joined = th.joined;
                let is_archived = th.archived;
                let is_locked = th.locked;
                let can_manage = model.channel_permission(server, id, perm::MANAGE_THREADS, cx);
                let can_archive = can_manage || (th.creator_uid == me && !th.locked);

                bar = bar
                    .child(
                        div()
                            .id("thread-breadcrumb-parent")
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_1()
                            .rounded(theme.radius_sm)
                            .px_1p5()
                            .py_1()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.color_surface_hover))
                            .tooltip(title_tooltip(format!("Back to #{name}")))
                            .on_click(|_: &ClickEvent, _, cx| threads::close_thread(cx))
                            .child(title("#".into(), theme.color_text_muted))
                            .child(title(name.clone(), theme.color_text_secondary)),
                    )
                    .child(
                        div()
                            .mx_1()
                            .flex_none()
                            .child(Icon::new(IconName::ChevronRight).size(px(14.)).color(theme.color_text_muted)),
                    )
                    .child(
                        div()
                            .mr_1p5()
                            .flex_none()
                            .child(
                                Icon::new(if is_locked { IconName::ChatLock } else { IconName::ChatThread })
                                    .size(px(15.))
                                    .color(theme.color_accent_bright),
                            ),
                    )
                    .child(div().min_w_0().flex_shrink(1.).child(title(th.name.clone(), theme.color_text_bright)))
                    .when(encrypted, |this| {
                        this.child(
                            div()
                                .id("thread-e2ee-badge")
                                .ml_2()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap_1()
                                .rounded(theme.radius_sm)
                                .bg(theme.color_success.opacity(0.15))
                                .px_1p5()
                                .py_0p5()
                                .tooltip(title_tooltip("Inherits parent channel's end-to-end encryption key"))
                                .child(Icon::new(IconName::ChatLock).size(px(10.)).color(theme.color_success))
                                .child(Label::new("E2EE").font(FontRole::Channel).size(10.5).weight(500.).color(theme.color_success)),
                        )
                    })
                    .child(div().flex_1())
                    // Join / Joined toggle button
                    .child({
                        let tid_join = tid.clone();
                        div()
                            .id("thread-header-join")
                            .flex_none()
                            .mr_1p5()
                            .rounded(theme.radius_sm)
                            .border_1()
                            .border_color(if is_joined { theme.color_border_divider } else { theme.color_accent })
                            .bg(if is_joined { theme.color_bg_light } else { theme.color_accent })
                            .px_2p5()
                            .py_1()
                            .cursor_pointer()
                            .hover(|s| {
                                s.bg(if is_joined {
                                    theme.color_surface_hover
                                } else {
                                    theme.color_accent_hover
                                })
                            })
                            .tooltip(title_tooltip(if is_joined {
                                "Leave thread (removes it from your sidebar)"
                            } else {
                                "Join thread (keeps it under the channel in your sidebar)"
                            }))
                            .on_click(move |_: &ClickEvent, _, cx| {
                                if is_joined {
                                    threads::leave_thread(server, tid_join.clone(), cx);
                                } else {
                                    threads::join_thread(server, tid_join.clone(), cx);
                                }
                            })
                            .child(
                                Label::new(if is_joined { "Joined" } else { "Join" })
                                    .size(12.)
                                    .weight(600.)
                                    .color(if is_joined {
                                        theme.color_text_secondary
                                    } else {
                                        theme.color_on_accent
                                    }),
                            )
                    })
                    // Archive / Unarchive
                    .when(can_archive, |this| {
                        let tid_arc = tid.clone();
                        this.child(
                            div()
                                .id("thread-header-archive")
                                .flex_none()
                                .mr_1()
                                .flex()
                                .size_8()
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_sm)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.color_surface_hover))
                                .tooltip(title_tooltip(if is_archived { "Unarchive thread" } else { "Archive thread" }))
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
                                })
                                .child(
                                    Icon::new(IconName::ChatArchive)
                                        .size(px(16.))
                                        .color(if is_archived { theme.color_accent_bright } else { theme.color_text_muted }),
                                ),
                        )
                    })
                    // Lock / Unlock (MANAGE_THREADS)
                    .when(can_manage, |this| {
                        let tid_lock = tid.clone();
                        this.child(
                            div()
                                .id("thread-header-lock")
                                .flex_none()
                                .mr_1()
                                .flex()
                                .size_8()
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_sm)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.color_surface_hover))
                                .tooltip(title_tooltip(if is_locked { "Unlock thread" } else { "Lock thread" }))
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
                                })
                                .child(
                                    Icon::new(IconName::ChatLock)
                                        .size(px(16.))
                                        .color(if is_locked { theme.color_warning } else { theme.color_text_muted }),
                                ),
                        )
                    })
                    // Delete thread (MANAGE_THREADS or creator while unlocked)
                    .when(can_archive, |this| {
                        let tid_del = tid.clone();
                        let th_name_del = th.name.clone();
                        let err_bg = theme.color_error.opacity(0.14);
                        let err_fg = theme.color_error;
                        this.child(
                            div()
                                .id("thread-header-delete")
                                .flex_none()
                                .mr_1()
                                .flex()
                                .size_8()
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_sm)
                                .cursor_pointer()
                                .hover(move |s| s.bg(err_bg))
                                .tooltip(title_tooltip("Delete thread"))
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.confirm_delete_thread = Some((server, tid_del.clone(), th_name_del.clone()));
                                    cx.notify();
                                }))
                                .child(Icon::new(IconName::ChatTrash).size(px(16.)).color(err_fg.opacity(0.82))),
                        )
                    });
            } else {
                // Standard Text or Forum channel header
                bar = bar
                    .child(
                        div().mr_1p5().flex_none().child(if is_forum {
                            Icon::new(IconName::ChatForum)
                                .size(px(17.))
                                .color(theme.color_text_muted)
                                .into_any_element()
                        } else {
                            title("#".into(), theme.color_text_muted).into_any_element()
                        }),
                    )
                    .child(div().min_w_0().flex_shrink(1.).child(title(name, theme.color_text_bright)))
                    .when(encrypted, |this| {
                        this.child(
                            div().ml_2p5().flex().flex_none().items_center().child(
                                div()
                                    .id("channel-encrypted")
                                    .flex()
                                    .flex_none()
                                    .h(px(22.))
                                    .items_center()
                                    .gap(px(5.))
                                    .rounded(theme.radius_md)
                                    .border_1()
                                    .border_color(theme.color_success.opacity(0.28))
                                    .bg(theme.color_success.opacity(0.09))
                                    .px_2()
                                    .tooltip(title_tooltip(
                                        "End-to-end encrypted channel — messages and attachments are sealed on members' devices; the server never holds the keys",
                                    ))
                                    .child(Icon::new(IconName::ChatLock).size(px(11.)).color(theme.color_success))
                                    .child(
                                        Label::new("E2EE")
                                            .font(FontRole::Meta)
                                            .size(11.)
                                            .weight(500.)
                                            .color(theme.color_success)
                                            .nowrap(),
                                    ),
                            ),
                        )
                    })
                    .when_some(topic, |this, topic| {
                        this.child(div().mx_3().flex_none().h_5().w(px(1.)).bg(theme.color_border_divider)).child(
                            div()
                                .id("channel-topic")
                                .mr_3()
                                .flex_1()
                                .flex_basis(px(0.))
                                .min_w_0()
                                .tooltip(title_tooltip(topic.clone()))
                                .child(
                                    Label::new(topic)
                                        .font(FontRole::Channel)
                                        .size(13.)
                                        .tracking(0.)
                                        .color(theme.color_text_muted)
                                        .truncate(),
                                ),
                        )
                    })
                    .when(!is_forum, |this| {
                        let open = self.threads_popover_open;
                        this.child(
                            div()
                                .id("channel-threads-btn")
                                .relative()
                                .ml_auto()
                                .mr_1p5()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap_1p5()
                                .h_8()
                                .px_2()
                                .rounded(theme.radius_sm)
                                .cursor_pointer()
                                .when(open, |s| s.bg(theme.color_surface_active))
                                .when(!open, |s| s.hover(|h| h.bg(theme.color_surface_hover)))
                                .tooltip(title_tooltip("Threads"))
                                .child(self.threads_btn_bounds.probe())
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_threads_popover(cx)))
                                .child(
                                    Icon::new(IconName::ChatThread)
                                        .size(px(16.))
                                        .color(if open { theme.color_accent_bright } else { theme.color_text_muted }),
                                )
                                .when(active_threads_count > 0, |s| {
                                    s.child(
                                        Label::new(active_threads_count.to_string())
                                            .font(FontRole::Meta)
                                            .size(11.5)
                                            .weight(600.)
                                            .color(if open { theme.color_text_bright } else { theme.color_text_muted }),
                                    )
                                }),
                        )
                    });
            }

            if !forum_thread_open {
                bar = bar.child(
                    div()
                        .id("members-toggle")
                        .group("members-toggle")
                        .when(is_forum, |s| s.ml_auto())
                        .flex()
                        .flex_none()
                        .size_8()
                        .items_center()
                        .justify_center()
                        .rounded(theme.radius_sm)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.color_surface_hover))
                        .tooltip(title_tooltip(if visible {
                            if active_text_thread.is_some() { "Hide thread members" } else { "Hide members" }
                        } else if active_text_thread.is_some() {
                            "Show thread members"
                        } else {
                            "Show members"
                        }))
                        .on_click(|_: &ClickEvent, _, cx| {
                            let layout = Model::global(cx).layout.clone();
                            layout.update(cx, |l, cx| l.toggle_members_panel(cx));
                        })
                        .child(
                            Icon::new(IconName::ShellPanel)
                                .size(px(18.))
                                .color(if visible { theme.color_text_bright } else { theme.color_text_muted })
                                .group_hover("members-toggle", theme.color_text_bright),
                        ),
                );
            } else {
                bar = bar.child(div().flex_1());
            }

            bar.child(
                div()
                    .flex_none()
                    .w(px(SEARCH_BOX_WIDTH))
                    .h_full()
                    .ml_4()
                    .child(search.cached(StyleRefinement::default().size_full())),
            )
        });

        // Threads popover anchored under the "Threads" button in text channels.
        let threads_popover = if self.threads_popover_open && !is_forum && active_text_thread.is_none() {
            self.channel.as_ref().map(|(server, ch_id)| {
                let server = *server;
                let ch_id = ch_id.clone();
                let archived = self.threads_tab_archived;
                let list: Vec<Thread> = community
                    .as_ref()
                    .map(|c| {
                        c.threads
                            .read(cx)
                            .for_parent(&ch_id, archived, 0)
                            .into_iter()
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                let can_create = model.channel_permission(server, &ch_id, perm::CREATE_PUBLIC_THREADS, cx);
                let can_manage_ch = model.channel_permission(server, &ch_id, perm::MANAGE_THREADS, cx);
                let b = self.threads_btn_bounds.get();
                let anchor = if b.size.width > px(0.) {
                    point((b.right() - px(340.)).max(px(12.)), b.bottom() + px(6.))
                } else {
                    point(px(300.), px(HEADER_HEIGHT + 6.))
                };

                let tab_btn = |label: &'static str, is_arc: bool, cx: &Context<Self>| {
                    let selected = archived == is_arc;
                    let theme = cx.theme();
                    div()
                        .id(SharedString::from(format!("threads-tab-{label}")))
                        .rounded(theme.radius_sm)
                        .px_2p5()
                        .py_1()
                        .cursor_pointer()
                        .bg(if selected { theme.color_surface_active } else { gpui::transparent_black() })
                        .hover(|s| s.bg(theme.color_surface_hover))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.set_threads_tab(is_arc, cx)))
                        .child(
                            Label::new(label)
                                .size(12.)
                                .weight(if selected { 600. } else { 500. })
                                .color(if selected { theme.color_text_bright } else { theme.color_text_muted }),
                        )
                };

                let mut body = div().flex().flex_col().gap_1().max_h(px(340.)).overflow_hidden();
                if list.is_empty() {
                    body = body.child(
                        div()
                            .py_8()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_1()
                            .child(Icon::new(IconName::ChatThread).size(px(22.)).color(theme.color_text_muted))
                            .child(
                                Label::new(if archived { "No archived threads" } else { "No active threads yet" })
                                    .size(13.)
                                    .color(theme.color_text_muted),
                            ),
                    );
                } else {
                    for th in list {
                        let tid = th.id.clone();
                        let pid = ch_id.clone();
                        let can_del = can_manage_ch || (me > 0 && th.creator_uid == me && !th.locked);
                        let tid_del = tid.clone();
                        let name_del = th.name.clone();
                        let err_bg = theme.color_error.opacity(0.14);
                        let err_fg = theme.color_error;
                        let meta: SharedString = format!(
                            "{} {} · {} {}",
                            th.message_count,
                            if th.message_count == 1 { "reply" } else { "replies" },
                            th.member_count,
                            if th.member_count == 1 { "member" } else { "members" }
                        )
                        .into();
                        body = body.child(
                            div()
                                .id(SharedString::from(format!("popover-thread-{tid}")))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .rounded(theme.radius_md)
                                .border_1()
                                .border_color(theme.color_border_divider)
                                .bg(theme.color_bg_light)
                                .px_3()
                                .py_2()
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.color_surface_hover))
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.threads_popover_open = false;
                                    threads::open_thread(server, pid.clone(), tid.clone(), cx);
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    Icon::new(if th.locked { IconName::ChatLock } else { IconName::ChatThread })
                                                        .size(px(13.))
                                                        .color(theme.color_accent_bright),
                                                )
                                                .child(
                                                    Label::new(th.name)
                                                        .size(13.)
                                                        .weight(600.)
                                                        .color(theme.color_text_primary)
                                                        .truncate(),
                                                ),
                                        )
                                        .child(Label::new(meta).size(11.5).color(theme.color_text_muted)),
                                )
                                .when(th.joined, |s| {
                                    s.child(
                                        div()
                                            .rounded_full()
                                            .bg(theme.color_accent_soft)
                                            .px_2()
                                            .py_0p5()
                                            .child(Label::new("Joined").size(10.5).weight(600.).color(theme.color_accent_bright)),
                                    )
                                })
                                .when(can_del, |s| {
                                    s.child(
                                        div()
                                            .id(SharedString::from(format!("popover-thread-del-{tid_del}")))
                                            .flex_none()
                                            .flex()
                                            .size_6()
                                            .items_center()
                                            .justify_center()
                                            .rounded(theme.radius_sm)
                                            .cursor_pointer()
                                            .hover(move |h| h.bg(err_bg))
                                            .tooltip(title_tooltip("Delete thread"))
                                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                                cx.stop_propagation();
                                                this.threads_popover_open = false;
                                                this.confirm_delete_thread = Some((server, tid_del.clone(), name_del.clone()));
                                                cx.notify();
                                            }))
                                            .child(Icon::new(IconName::ChatTrash).size(px(13.)).color(err_fg.opacity(0.8))),
                                    )
                                }),
                        );
                    }
                }

                let create_row = self.creating_thread.then(|| {
                    self.new_thread_name.as_ref().map(|(input, _)| {
                        let can_go = !input.read(cx).value().trim().is_empty();
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .pb_2()
                            .border_b_1()
                            .border_color(theme.color_border_divider)
                            .child(div().flex_1().child(TextField::new("popover-new-thread").editor(input)))
                            .child(
                                div()
                                    .id("popover-create-thread-go")
                                    .rounded(theme.radius_sm)
                                    .bg(if can_go { theme.color_accent } else { theme.color_surface_hover })
                                    .px_2p5()
                                    .py_1p5()
                                    .when(can_go, |s| s.cursor_pointer())
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.submit_new_thread(cx)))
                                    .child(
                                        Label::new("Create")
                                            .size(12.)
                                            .weight(600.)
                                            .color(if can_go { theme.color_on_accent } else { theme.color_text_muted }),
                                    ),
                            )
                    })
                });

                Popover::new("threads-popover", anchor)
                    .trigger(b)
                    .on_dismiss(cx.listener(|this, _: &DismissEvent, _, cx| {
                        this.threads_popover_open = false;
                        this.creating_thread = false;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .w(px(360.))
                            .rounded(theme.radius_lg)
                            .border_1()
                            .border_color(theme.color_border)
                            .bg(theme.color_bg_dark)
                            .p_3()
                            .shadow(theme.shadow_float.clone())
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(tab_btn("Active", false, cx))
                                            .child(tab_btn("Archived", true, cx)),
                                    )
                                    .when(can_create, |s| {
                                        s.child(
                                            div()
                                                .id("popover-new-thread-btn")
                                                .rounded(theme.radius_sm)
                                                .bg(theme.color_accent)
                                                .px_2p5()
                                                .py_1()
                                                .cursor_pointer()
                                                .hover(|h| h.bg(theme.color_accent_hover))
                                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                                    this.start_new_thread_input(window, cx);
                                                }))
                                                .child(Label::new("+ New").size(12.).weight(600.).color(theme.color_on_accent)),
                                        )
                                    }),
                            )
                            .children(create_row.flatten())
                            .child(body),
                    )
            })
        } else {
            None
        };

        let delete_thread_modal = {
            let pending = self.confirm_delete_thread.clone();
            let title: SharedString = pending
                .as_ref()
                .map(|(_, _, n)| format!("Delete thread \"{n}\"?").into())
                .unwrap_or_else(|| "Delete thread?".into());
            ConfirmModal::new("delete-thread-header", pending.is_some(), title, "Delete")
                .message("All messages and attachments in this thread will be permanently deleted. This cannot be undone.")
                .tone(ConfirmTone::Danger)
                .on_confirm(cx.listener(|this, _: &ClickEvent, _, cx| {
                    if let Some((srv, tid, _)) = this.confirm_delete_thread.take() {
                        threads::delete_thread(srv, tid, cx);
                    }
                    cx.notify();
                }))
                .on_cancel(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.confirm_delete_thread = None;
                    cx.notify();
                }))
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .rounded_r((theme.radius_lg - px(1.)).max(px(0.)))
            .bg(theme.color_bg_mid)
            .children(header)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(main_view.cached(StyleRefinement::default().size_full()))
                            .child(decibell_ui::toast_column("server", px(0.)))
                            .children(crate::probes::probe("toast-area-column")),
                    )
                    .children(right),
            )
            .children(threads_popover)
            .child(delete_thread_modal)
    }
}

/// The search box's place until message search registers it.
struct Empty;

impl Render for Empty {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}
