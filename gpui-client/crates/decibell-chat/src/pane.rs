//! [`ChatPane`]: a server text channel's chat (`ChatPanel.tsx` without its composer): the
//! message list, what stands in for it while there is nothing to list (loading, retry, the
//! welcome banner), the composer slot under it, and the delete confirmation.
//!
//! The pane observes exactly what it draws: its slice's flags, the channel cache's events
//! (re-sync, outside jumps) and, when it follows the navigation, the active channel.

use std::rc::Rc;
use std::time::{Duration, Instant};

use decibell_model::chat::{CacheEvent, MessageSlice};
use decibell_model::stores::community::ChannelKind;
use decibell_model::stores::navigation::NavEvent;
use decibell_model::stores::typing::{TypingChanged, TypingTarget, format_typing_label};
use decibell_model::{ChannelId, Model, ServerId, actions};
use decibell_ui::motion::{self, Transition};
use decibell_ui::{ActiveTheme as _, Button, ConfirmModal, ConfirmTone, FontRole, Icon, IconName, Label};
use gpui::{
    Animation, AnimationExt as _, App, AppContext as _, ClickEvent, Context, Entity, IntoElement, Render, SharedString, StyleRefinement, Subscription, Task, Window, canvas, div,
    prelude::*, px,
};

use crate::list::{ListEvent, MessageList};
use crate::media::slots;
use crate::source::ChannelSource;

/// The composer card at rest (`COMPOSER_REST_PX`): media is sized against the pane less this.
const COMPOSER_REST: f32 = 70.;

/// The list of the chat pane that was shown last (the live scroll benchmark drives it).
pub(crate) struct ShownList(pub gpui::WeakEntity<MessageList>);

impl gpui::Global for ShownList {}

/// The chat pane that showed a channel last (self-tests read its delete confirmation).
pub(crate) struct ShownPane(pub gpui::WeakEntity<ChatPane>);

impl gpui::Global for ShownPane {}

struct Shown {
    server: ServerId,
    channel: ChannelId,
    slice: Entity<MessageSlice>,
    list: Entity<MessageList>,
    composer: Option<crate::media::ComposerParts>,
    /// The registered welcome banner, built the first time this channel shows empty.
    welcome: Option<gpui::AnyView>,
    /// The newest-page load got no answer: Retry shows.
    failed: bool,
    /// The list reported it rests at its live bottom (`ListEvent::AtBottom`).
    list_bottom: bool,
    /// The list is currently shown (`Body::List`).
    list_shown: bool,
    /// Whether this channel is currently being read (open + focused + at bottom).
    reading: bool,
    /// Last message id already marked read in this reading session.
    last_marked_id: i64,
    _load: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// "Loading history…" stays blank this long, then fades up (`animate-[fadeUp_0.3s_ease_0.3s_both]`:
/// most pages land within the delay and the pane goes straight from blank to the channel).
const LOADING_DELAY: Duration = Duration::from_millis(300);
const LOADING_FADE: Transition = Transition::new(300, motion::EASE);
const LOADING_LIFT: f32 = 6.;

/// What stands in the list's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body {
    /// The newest page hasn't come yet (or a load runs with nothing to show).
    Loading,
    /// The newest page got no answer: "Couldn't load messages." and Retry.
    Failed,
    /// Nobody wrote here yet.
    Welcome,
    List,
}

pub struct ChatPane {
    shown: Option<Shown>,
    /// Whether the window currently has focus.
    focused: bool,
    /// The message whose deletion waits for a confirmation.
    confirm_delete: Option<i64>,
    /// While the loading state lasts: its 300 ms delay, then whether the text shows.
    loading_timer: Option<Task<()>>,
    loading_shown: bool,
    _subscriptions: Vec<Subscription>,
}

impl ChatPane {
    /// A pane on one channel.
    pub fn new(server: ServerId, channel: ChannelId, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focused = decibell_harness::focus::window_focused(window, cx);
        let mut pane = Self {
            shown: None,
            focused,
            confirm_delete: None,
            loading_timer: None,
            loading_shown: false,
            _subscriptions: Vec::new(),
        };
        pane.watch_window_focus(window, cx);
        pane.watch_cache(cx);
        pane.show(Some((server, channel)), window, cx);
        pane
    }

    /// The pane the shell puts in `Slot::Chat`: it shows the navigation's active text channel
    /// (or active thread when viewing a text-channel thread) and follows it.
    pub fn for_active_channel(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let focused = decibell_harness::focus::window_focused(window, cx);
        let mut pane = Self {
            shown: None,
            focused,
            confirm_delete: None,
            loading_timer: None,
            loading_shown: false,
            _subscriptions: Vec::new(),
        };
        pane.watch_window_focus(window, cx);
        pane.watch_cache(cx);
        pane._subscriptions.push(cx.subscribe_in(&model.nav, window, |this, nav, event: &NavEvent, window, cx| {
            let NavEvent::ChannelActivated { .. } = event;
            let active = nav.read(cx).active_stream_key().map(|(server, channel)| (server, channel.clone()));
            this.show(active, window, cx);
        }));
        let active = model.nav.read(cx).active_stream_key().map(|(server, channel)| (server, channel.clone()));
        pane.show(active, window, cx);
        pane
    }

    fn watch_window_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._subscriptions.extend(decibell_harness::focus::observe_window_focus(window, cx, |this: &mut Self, window, cx| {
            let focused = decibell_harness::focus::window_focused(window, cx);
            if focused != this.focused {
                this.focused = focused;
                this.update_reading(cx);
            }
        }));
        cx.on_release(|this, cx| {
            if let Some(old) = this.shown.take() {
                let model = Model::global(cx).clone();
                model.read_state.update(cx, |rs, cx| {
                    rs.set_reading(old.server, old.channel.clone(), false);
                    rs.clear_divider_if_read(old.server, &old.channel, cx);
                });
            }
        })
        .detach();
    }

    fn watch_cache(&mut self, cx: &mut Context<Self>) {
        let Some(model) = cx.try_global::<Model>().cloned() else { return };
        self._subscriptions.push(cx.subscribe(&model.chat.channels, |this, _, event: &CacheEvent, cx| match event {
            CacheEvent::Resync(server) => {
                // The channel on screen catches up after its community reconnected.
                if let Some(shown) = this.shown.as_ref().filter(|shown| shown.server == *server) {
                    let at_bottom = shown.list.read(cx).at_bottom();
                    actions::chat::resync_displayed(shown.server, shown.channel.clone(), at_bottom, cx);
                }
            }
            CacheEvent::JumpRequested => this.take_jump(cx),
        }));
    }

    pub fn list(&self) -> Option<&Entity<MessageList>> {
        self.shown.as_ref().map(|shown| &shown.list)
    }

    /// The message whose delete confirmation is open.
    pub fn confirming_delete(&self) -> Option<i64> {
        self.confirm_delete
    }

    /// What the pane shows in the list's place (`ChatPanel.tsx`'s conditions):
    /// - loading while the newest page isn't in and hasn't failed, or a load runs with no rows;
    /// - Retry when that page failed and there are no rows or the page never came (live rows that
    ///   arrived meanwhile don't hide the failure);
    /// - the welcome banner with no rows; else the list.
    pub fn body(&self, cx: &App) -> Option<Body> {
        let shown = self.shown.as_ref()?;
        let slice = shown.slice.read(cx);
        Some(body_of(slice.rows().len(), slice.fetched, slice.loading, shown.failed))
    }

    /// Whether "Loading history…" is drawn now (after its delay).
    pub fn loading_text_shown(&self) -> bool {
        self.loading_shown
    }

    /// Starts the loading text's delay when the pane enters the loading state, and forgets it when
    /// it leaves (each wait starts blank).
    fn follow_loading(&mut self, cx: &mut Context<Self>) {
        let loading = self.body(cx) == Some(Body::Loading);
        if !loading {
            self.loading_timer = None;
            self.loading_shown = false;
            return;
        }
        if self.loading_timer.is_none() && !self.loading_shown {
            self.loading_timer = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(LOADING_DELAY).await;
                let _ = this.update(cx, |this, cx| {
                    this.loading_timer = None;
                    this.loading_shown = true;
                    cx.notify();
                });
            }));
        }
    }

    fn show(&mut self, target: Option<(ServerId, ChannelId)>, window: &mut Window, cx: &mut Context<Self>) {
        if let (Some(shown), Some((server, channel))) = (&self.shown, &target)
            && shown.server == *server
            && shown.channel == *channel
        {
            return;
        }
        self.confirm_delete = None;
        self.loading_timer = None;
        self.loading_shown = false;
        // Dropping the old list saves its position in its slice; also close out its reading state.
        let model = Model::global(cx).clone();
        if let Some(old) = self.shown.take() {
            model.read_state.update(cx, |rs, cx| {
                rs.set_reading(old.server, old.channel.clone(), false);
                rs.clear_divider_if_read(old.server, &old.channel, cx);
            });
        }
        let Some((server, channel)) = target else {
            model.chat.channels.update(cx, |cache, _| cache.set_displayed(None));
            cx.notify();
            return;
        };
        model.read_state.update(cx, |rs, cx| rs.on_channel_opened(server, &channel, cx));
        model.chat.channels.update(cx, |cache, _| cache.set_displayed(Some((server, channel.clone()))));
        let source = Rc::new(ChannelSource { server, channel: channel.clone() });
        let list = cx.new(|cx| MessageList::new(source.clone(), cx));
        let slice = crate::source::ListSource::slice(&*source, cx);
        let typing_target = TypingTarget::Channel(server, channel.clone());
        let mut subscriptions = vec![
            // The flags that pick loading / retry / welcome / the list.
            cx.observe(&slice, |this, _, cx| {
                this.take_jump(cx);
                this.follow_loading(cx);
                this.update_reading(cx);
                this.maybe_mark_read(cx);
                cx.notify();
            }),
            cx.subscribe(&list, |this, list, event: &ListEvent, cx| this.list_event(&list, event, cx)),
            cx.subscribe(&model.typing, move |_, _, event: &TypingChanged, cx| {
                if event.0 == typing_target {
                    cx.notify();
                }
            }),
        ];
        if let Some(comm) = model.community(server, cx) {
            subscriptions.push(cx.observe(&comm.threads, |_, _, cx| cx.notify()));
        }
        let composer = slots(cx).composer.clone().map(|build| build(server, channel.clone(), &list, window, cx));
        // First visit: the newest page (shared with any other caller; `false`: no answer).
        let load = actions::chat::open_channel(server, channel.clone(), cx).map(|load| {
            cx.spawn(async move |this, cx| {
                let ok = load.await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(shown) = this.shown.as_mut().filter(|shown| shown.server == server) {
                        shown.failed = !ok;
                        this.follow_loading(cx);
                        this.update_reading(cx);
                        cx.notify();
                    }
                });
            })
        });
        cx.set_global(ShownList(list.downgrade()));
        cx.set_global(ShownPane(cx.entity().downgrade()));
        self.shown = Some(Shown {
            server,
            channel,
            slice,
            list,
            composer,
            welcome: None,
            failed: false,
            list_bottom: false,
            list_shown: false,
            reading: false,
            last_marked_id: 0,
            _load: load,
            _subscriptions: subscriptions,
        });
        self.take_jump(cx);
        self.follow_loading(cx);
        self.update_reading(cx);
        cx.notify();
    }

    fn update_reading(&mut self, cx: &mut Context<Self>) {
        let body = self.body(cx);
        let Some(shown) = self.shown.as_mut() else { return };
        let list_shown = body == Some(Body::List);
        if list_shown != shown.list_shown {
            shown.list_shown = list_shown;
            if !list_shown {
                shown.list_bottom = false;
                shown.list.update(cx, |list, _| list.retell_bottom());
            }
        }
        // Empty channels (Body::Welcome) are also "at bottom" once focused + fetched.
        let reading = self.focused && ((list_shown && shown.list_bottom) || body == Some(Body::Welcome));
        if reading == shown.reading {
            return;
        }
        shown.reading = reading;
        let server = shown.server;
        let channel = shown.channel.clone();
        let read_state = Model::global(cx).read_state.clone();
        read_state.update(cx, |rs, _| rs.set_reading(server, channel, reading));
        if reading {
            self.maybe_mark_read(cx);
        }
    }

    fn maybe_mark_read(&mut self, cx: &mut Context<Self>) {
        let Some(shown) = self.shown.as_mut() else { return };
        if !shown.reading {
            return;
        }
        let latest = shown
            .slice
            .read(cx)
            .rows()
            .iter()
            .rev()
            .find(|m| m.id > 0 && !m.pending)
            .map(|m| m.id)
            .unwrap_or(0);
        let model = Model::global(cx);
        let rs_latest = model
            .read_state
            .read(cx)
            .get(shown.server, &shown.channel)
            .map(|s| s.last_message_id)
            .unwrap_or(0);
        let target_id = latest.max(rs_latest);
        let is_unread = model.read_state.read(cx).is_channel_unread(shown.server, &shown.channel)
            || model.read_state.read(cx).channel_mention_count(shown.server, &shown.channel) > 0;
        if target_id > 0 && (target_id > shown.last_marked_id || is_unread) {
            shown.last_marked_id = target_id;
            let server = shown.server;
            let channel = shown.channel.clone();
            cx.defer(move |cx| {
                actions::notifications::mark_channel_read(server, channel, target_id, true, cx);
            });
        }
    }

    /// A jump asked for from outside (the Transfers panel, search): run it once this channel's
    /// first page is in.
    fn take_jump(&mut self, cx: &mut Context<Self>) {
        let Some(shown) = &self.shown else { return };
        if !shown.slice.read(cx).fetched {
            return;
        }
        let model = Model::global(cx).clone();
        let (server, channel) = (shown.server, shown.channel.clone());
        let id = model.chat.channels.update(cx, |cache, _| cache.take_jump_request(server, &channel, Instant::now()));
        if let Some(id) = id {
            shown.list.update(cx, |list, cx| list.jump_to_message(id, cx));
        }
    }

    fn list_event(&mut self, list: &Entity<MessageList>, event: &ListEvent, cx: &mut Context<Self>) {
        match event {
            ListEvent::Reply(id) => list.update(cx, |list, cx| list.set_reply_target(Some(*id), cx)),
            ListEvent::OpenThread(thread_id) => {
                if let Some(shown) = &self.shown {
                    actions::threads::open_thread(shown.server, shown.channel.clone(), thread_id.clone(), cx);
                }
            }
            ListEvent::Delete { id, skip_confirm: true } => self.delete(*id, cx),
            ListEvent::Delete { id, .. } => {
                self.confirm_delete = Some(*id);
                cx.notify();
            }
            ListEvent::OpenLink(url) => decibell_ui::open_external(url, cx),
            ListEvent::AtBottom(at_bottom) => {
                if let Some(shown) = self.shown.as_mut()
                    && shown.list_bottom != *at_bottom
                {
                    shown.list_bottom = *at_bottom;
                    self.update_reading(cx);
                }
            }
            // The image viewer is the attachments crate's.
            ListEvent::OpenMedia(_) => {}
        }
    }

    fn delete(&mut self, id: i64, cx: &mut Context<Self>) {
        if let Some(shown) = &self.shown {
            actions::chat::delete_message(shown.server, shown.channel.clone(), id, cx);
        }
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        let Some(shown) = self.shown.as_mut() else { return };
        shown.failed = false;
        let (server, load) = (shown.server, actions::chat::load_latest(shown.server, shown.channel.clone(), cx));
        shown._load = Some(cx.spawn(async move |this, cx| {
            let ok = load.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(shown) = this.shown.as_mut().filter(|shown| shown.server == server) {
                    shown.failed = !ok;
                    this.follow_loading(cx);
                    cx.notify();
                }
            });
        }));
        self.follow_loading(cx);
        cx.notify();
    }
}

/// `ChatPanel.tsx`: `awaitingFirstPage || (loading && messages.length === 0)` → loading;
/// `(messages.length === 0 || !firstPageIn) && failedKey === activeKey` → Retry; no rows → the
/// welcome; else the list.
fn body_of(rows: usize, fetched: bool, loading: bool, failed: bool) -> Body {
    let awaiting_first_page = !fetched && !failed;
    if awaiting_first_page || (loading && rows == 0) {
        Body::Loading
    } else if (rows == 0 || !fetched) && failed {
        Body::Failed
    } else if rows == 0 {
        Body::Welcome
    } else {
        Body::List
    }
}

fn centered() -> gpui::Div {
    div().flex_1().flex().flex_col().items_center().justify_center()
}

/// `WelcomeState`: the banner of a channel or thread nobody wrote in yet.
fn welcome(server: ServerId, channel: &ChannelId, cx: &mut Context<ChatPane>) -> impl IntoElement + use<> {
    let model = Model::global(cx).clone();
    if let Some(thread) = model.community(server, cx).and_then(|c| c.threads.read(cx).get(channel).cloned()) {
        let theme = cx.theme();
        return centered().child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .max_w(px(420.))
                .child(
                    div()
                        .size(px(64.))
                        .mb_4()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(theme.radius_xl)
                        .bg(theme.color_accent_soft)
                        .child(Icon::new(IconName::ChatThread).size(px(28.)).color(theme.color_accent_bright)),
                )
                .child(
                    div().mb_2().child(
                        Label::new(thread.name)
                            .font(FontRole::Display)
                            .size(22.)
                            .weight(700.)
                            .color(theme.color_text_bright),
                    ),
                )
                .child(
                    Label::new("Send a message below to start the conversation in this thread.")
                        .size(13.5)
                        .line_height(21.)
                        .color(theme.color_text_muted),
                ),
        );
    }
    let name = model
        .community(server, cx)
        .and_then(|community| community.channels.read(cx).get(channel).map(|channel| channel.name.clone()))
        .unwrap_or_else(|| channel.to_string().into());
    // `canCreateInvite || canManageInvites` / `canManageChannel || canManageChannelRoles`.
    use decibell_model::stores::permissions::perm as perms;
    let can = |bits: &[u64], cx: &App| bits.iter().any(|bit| model.channel_permission(server, channel, *bit, cx));
    let invite = can(&[perms::CREATE_INVITE, perms::MANAGE_INVITES], cx);
    let manage = can(&[perms::MANAGE_CHANNELS, perms::MANAGE_ROLES], cx);
    let theme = cx.theme();
    let button = |id: &'static str, icon: IconName, label: &'static str, primary: bool| {
        let (background, hover, text) = if primary {
            (theme.color_accent, theme.color_accent_hover, theme.color_on_accent)
        } else {
            (theme.color_bg_light, theme.color_bg_lighter, theme.color_text_muted)
        };
        // `.welcome-btn`: `padding: 9px 16px; gap: 7px; radius-md; 13px / 500`.
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(7.))
            .px_4()
            .py(px(9.))
            .rounded(theme.radius_md)
            .bg(background)
            .hover(move |style| style.bg(hover))
            .cursor_pointer()
            .child(Icon::new(icon).size(px(15.)).color(text))
            .child(Label::new(label).size(13.).weight(500.).color(text).nowrap())
    };
    let channel_id = channel.clone();
    centered().child(
        div()
            .flex()
            .flex_col()
            .items_center()
            .max_w(px(420.))
            .child(
                // `.welcome-icon-wrap`: a 72 px tile with the hash.
                div()
                    .size(px(72.))
                    .mb_5()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(theme.radius_xl)
                    .bg(theme.color_accent_soft)
                    .child(Label::new("#").font(FontRole::Display).size(34.).weight(700.).color(theme.color_accent_bright)),
            )
            .child(div().mb_2().child(Label::new(format!("Welcome to #{name}")).font(FontRole::Display).size(26.).weight(700.).tracking(-0.01).nowrap()))
            .child(
                div().mb(px(28.)).child(
                    Label::new(format!("This is the start of the #{name} channel. Invite your squad and get the conversation going."))
                        .size(14.)
                        .line_height(14. * 1.6)
                        .color(theme.color_text_muted),
                ),
            )
            .when(invite || manage, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_center()
                        .gap(px(10.))
                        .when(invite, |this| {
                            this.child(button("welcome-invite", IconName::LucideUserPlus, "Invite friends", true).on_click(move |_, _, cx| {
                                let model = Model::global(cx).clone();
                                model.overlays.update(cx, |overlays, cx| overlays.open_modal("invite-friends", cx));
                            }))
                        })
                        .when(manage, |this| {
                            this.child(button("welcome-manage", IconName::LucideSettings, "Manage channel", false).on_click(move |_, _, cx| {
                                let model = Model::global(cx).clone();
                                model.overlays.update(cx, |overlays, cx| overlays.open_channel_settings(channel_id.clone(), cx));
                            }))
                        })
                )
            }),
    )
}

impl Render for ChatPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (background, muted) = {
            let theme = cx.theme();
            (theme.color_bg_mid, theme.color_text_muted)
        };
        // A registered welcome banner, built the first time this channel shows empty.
        if let Some(shown) = self.shown.as_mut()
            && shown.welcome.is_none()
            && let Some(build) = slots(cx).welcome.clone()
        {
            let is_thread = Model::global(cx)
                .community(shown.server, cx)
                .is_some_and(|c| c.threads.read(cx).get(&shown.channel).is_some());
            let empty = {
                let slice = shown.slice.read(cx);
                slice.rows().is_empty() && slice.fetched && !slice.loading
            };
            if empty && !shown.failed && !is_thread {
                shown.welcome = Some(build(shown.server, shown.channel.clone(), window, cx));
            }
        }
        let root = div().size_full().min_w_0().flex().flex_col().bg(background);
        let Some(shown) = &self.shown else {
            return root.child(centered().child(Label::new("Pick a channel.").size(14.).color(muted)));
        };
        let state = self.body(cx).unwrap_or(Body::Loading);
        // The pane's size is what media is scaled against (`chatViewSize`).
        let view_size = shown.list.read(cx).view_size_cell();
        let probe = canvas(
            move |bounds, _, _| {
                let (width, height) = (f32::from(bounds.size.width).round(), f32::from(bounds.size.height).round());
                view_size.set((width, (height - COMPOSER_REST).max(0.)));
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let body = match state {
            Body::Loading if !self.loading_shown => centered().into_any_element(),
            Body::Loading => {
                // Each wait fades in from blank: the transition's state goes with the text (GPUI
                // drops an element's state in the first frame that doesn't draw it), and a channel
                // switch restarts the delay.
                let t = motion::transition_from(window, cx, "loading-history", 0., 1., LOADING_FADE);
                centered()
                    .child(
                        div()
                            .relative()
                            .top(px(LOADING_LIFT * (1. - t)))
                            .opacity(t)
                            .child(Label::new("Loading history…").size(14.).color(muted)),
                    )
                    .into_any_element()
            }
            Body::Failed => centered()
                .gap_3()
                .child(Label::new("Couldn't load messages.").size(14.).color(muted))
                .child(Button::new("retry-history", "Retry").probe("retry-history").on_click(cx.listener(|this, _, _, cx| this.retry(cx))))
                .into_any_element(),
            Body::Welcome => match &shown.welcome {
                Some(view) => centered().child(view.clone()).into_any_element(),
                None => welcome(shown.server, &shown.channel, cx).into_any_element(),
            },
            Body::List => {
                div().flex_1().min_h_0().child(shown.list.clone().cached(StyleRefinement::default().size_full())).into_any_element()
            }
        };
        let confirm = self.confirm_delete;
        // Contextual thread banners (starter message preview, unjoined peek notice, locked notice).
        let thread_banners = {
            let model = Model::global(cx);
            let comm = model.community(shown.server, cx);
            let thread = comm.as_ref().and_then(|c| c.threads.read(cx).get(&shown.channel).cloned());
            let is_forum_post = thread.as_ref().is_some_and(|th| {
                comm.as_ref()
                    .and_then(|c| c.channels.read(cx).get(&th.parent_channel_id))
                    .is_some_and(|ch| ch.kind == ChannelKind::Forum)
            });
            thread.map(|th| {
                let theme = cx.theme();
                let server = shown.server;
                let tid = th.id.clone();
                let mut stack = div().flex().flex_col().flex_none();
                if th.parent_message_id > 0 && !th.parent_message_preview.is_empty() {
                    let sender: SharedString = if th.parent_message_sender.is_empty() {
                        "Original message".into()
                    } else {
                        th.parent_message_sender.clone()
                    };
                    stack = stack.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .border_b_1()
                            .border_color(theme.color_border_divider)
                            .bg(theme.color_bg_dark.opacity(0.55))
                            .px_4()
                            .py_2()
                            .child(Icon::new(IconName::ChatReply).size(px(13.)).color(theme.color_text_muted))
                            .child(Label::new(sender).size(12.).weight(600.).color(theme.color_text_secondary).nowrap())
                            .child(
                                div().min_w_0().flex_1().child(
                                    Label::new(th.parent_message_preview.clone())
                                        .size(12.)
                                        .color(theme.color_text_muted)
                                        .truncate(),
                                ),
                            ),
                    );
                }
                if !th.joined && !is_forum_post && !th.archived {
                    stack = stack.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .border_b_1()
                            .border_color(theme.color_border_divider)
                            .bg(theme.color_accent_soft.opacity(0.45))
                            .px_4()
                            .py_1p5()
                            .child(
                                Label::new("You're viewing this thread — send a message or join to keep it in your sidebar.")
                                    .size(12.)
                                    .color(theme.color_text_secondary),
                            )
                            .child(
                                div()
                                    .id("thread-peek-join")
                                    .rounded(theme.radius_sm)
                                    .bg(theme.color_accent)
                                    .px_2p5()
                                    .py_0p5()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.color_accent_hover))
                                    .child(Label::new("Join Thread").size(11.5).weight(600.).color(theme.color_on_accent))
                                    .on_click(move |_: &ClickEvent, _, cx| {
                                        actions::threads::join_thread(server, tid.clone(), cx);
                                    }),
                            ),
                    );
                }
                if th.locked || th.archived {
                    let msg = if th.locked {
                        "This thread is locked. Only moderators can send messages."
                    } else {
                        "This thread is archived. Send a message to unarchive it."
                    };
                    stack = stack.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .border_b_1()
                            .border_color(theme.color_border_divider)
                            .bg(theme.color_bg_light.opacity(0.6))
                            .px_4()
                            .py_1p5()
                            .child(
                                Icon::new(if th.locked { IconName::ChatLock } else { IconName::ChatArchive })
                                    .size(px(13.))
                                    .color(theme.color_text_muted),
                            )
                            .child(Label::new(msg).size(12.).color(theme.color_text_muted)),
                    );
                }
                stack
            })
        };
        // "Type anywhere to compose": a key that reaches the pane (with no text field or popup
        // taking it) goes to the composer (`useTypeToFocusComposer`).
        let type_to_focus = self
            .confirm_delete
            .is_none()
            .then(|| shown.composer.as_ref().map(|composer| composer.type_to_focus.clone()))
            .flatten();
        let typing_strip = {
            let model = Model::global(cx);
            let target = TypingTarget::Channel(shown.server, shown.channel.clone());
            let typers = model.typing.read(cx).typers(&target, Instant::now());
            let names: Vec<SharedString> = typers
                .iter()
                .map(|(uid, username)| decibell_common::display_name(Some(shown.server), *uid, username, cx))
                .collect();
            format_typing_label(&names).map(|label| {
                let theme = cx.theme();
                let accent = theme.color_text_muted;
                let dots = (0usize..3).map(|i| {
                    let phase = i as f32 * 0.25;
                    div()
                        .size(px(4.))
                        .rounded_full()
                        .bg(accent)
                        .with_animation(
                            ("typing-dot", i),
                            Animation::new(Duration::from_millis(900)).repeat(),
                            move |el, delta| {
                                let t = ((delta + phase) % 1.0) * std::f32::consts::TAU;
                                let op = 0.3 + 0.7 * (0.5 - 0.5 * t.cos());
                                el.opacity(op)
                            },
                        )
                });
                div()
                    .flex_none()
                    .h(px(20.))
                    .px_4()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().flex().items_center().gap(px(2.5)).children(dots))
                    .child(Label::new(label).size(11.5).color(theme.color_text_muted).nowrap())
            })
        };
        root.relative()
            .when_some(type_to_focus, |root, hook| {
                root.on_key_down(move |event, window, cx| {
                    if hook(event, window, cx) {
                        cx.stop_propagation();
                    }
                })
            })
            .child(probe)
            .children(thread_banners)
            .child(div().flex_1().min_h_0().flex().flex_col().overflow_hidden().child(body))
            .children(typing_strip)
            .children(shown.composer.as_ref().map(|composer| composer.view.clone()))
            .child(
                ConfirmModal::new("delete-message", confirm.is_some(), "Delete message", "Delete")
                    .message("Delete this message? This cannot be undone.")
                    .child(decibell_ui::delete_message_tip(cx))
                    .tone(ConfirmTone::Danger)
                    .on_confirm(cx.listener(|this, _, _, cx| {
                        if let Some(id) = this.confirm_delete.take() {
                            this.delete(id, cx);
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

#[cfg(test)]
mod body_tests {
    use super::{Body, body_of};

    #[test]
    fn what_stands_in_the_lists_place() {
        // (rows, fetched, loading, failed)
        assert_eq!(body_of(0, false, false, false), Body::Loading, "the frame before the load starts");
        assert_eq!(body_of(0, false, true, false), Body::Loading);
        assert_eq!(body_of(3, false, true, false), Body::Loading, "live rows before the first page: still waiting for it");
        assert_eq!(body_of(0, true, true, false), Body::Loading, "a reload with nothing to show");
        assert_eq!(body_of(5, true, true, false), Body::List, "a page loading above rows");
        assert_eq!(body_of(0, false, false, true), Body::Failed);
        assert_eq!(body_of(4, false, false, true), Body::Failed, "live rows don't hide a first page that never came");
        assert_eq!(body_of(0, true, false, true), Body::Failed);
        assert_eq!(body_of(4, true, false, true), Body::List, "a later failure with the page in keeps the list");
        assert_eq!(body_of(0, true, false, false), Body::Welcome);
        assert_eq!(body_of(2, true, false, false), Body::List);
    }
}
