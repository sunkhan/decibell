//! The anchored profile popout (`UserProfilePopup.tsx`): identity (the banner, the avatar that
//! opens the full profile, name / nickname, status, custom status), the live stream the person
//! runs on a community we're in, their roles in the community it was opened from, and the
//! quick-DM field. 300 px, placed at the anchor and kept 16 px inside the window
//! ([`crate::place::Clamped`]). A press outside or Escape closes it.
//!
//! It draws over everything while open: a transparent layer covers the window, so a press
//! outside the card closes it without reaching what is underneath (the renderer's `fixed
//! inset-0` container).

use std::sync::Arc;
use std::time::Duration;

use decibell_common::{
    ActivityCard, BoundsCell, StatusMessageText, UserAvatar, Watch, activities_of, dot_presence, now_unix_secs,
    open_user_menu, presence_of, status_message_of, want_member,
};
use decibell_model::live::friends::{FriendAction, FriendStatus};
use decibell_model::live::presence::ActivitiesChanged;
use decibell_model::live::voice::codecs::can_watch;
use decibell_model::live::voice::streams::StreamsChanged;
use decibell_model::stores::navigation::ActiveView;
use decibell_model::stores::overlays::{PopupSide, UserPopup};
use decibell_model::{Model, ServerId, Uid, actions};
use decibell_text::input::{InputEvent, InputState, TextInput};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, StatusDot, TextField, title_tooltip};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, AppContext as _, ClickEvent, Context, Entity, FocusHandle,
    Focusable as _, ImageSource, IntoElement, KeyDownEvent, MouseDownEvent, ObjectFit, Render, SharedString,
    Subscription, Task, Window, div, img, linear_color_stop, linear_gradient, point, prelude::*, px,
};

use super::role_chips;
use crate::place::Clamped;
use crate::ui::person_gradient;

pub const POPUP_WIDTH: f32 = 320.;
/// The streamer refreshes its poster every 15 s (`THUMBNAIL_INTERVAL_MS`): polling faster only
/// downloads the same picture again.
const THUMBNAIL_INTERVAL: Duration = Duration::from_secs(15);

pub struct ProfilePopup {
    open: Option<UserPopup>,
    /// Counts openings: keys the entrance and the field's state.
    opened: u64,
    input: Entity<InputState>,
    sending: bool,
    thumbnail: Option<Arc<gpui::Image>>,
    /// Re-fetches the poster while the popup shows a live person.
    thumbnail_task: Option<Task<()>>,
    /// 1 s ticker for elapsed / progress bar ONLY while open and showing an activity with `started_at > 0`.
    activity_timer: Option<Task<()>>,
    /// Where the polled stream is (a stream that moves to another channel or community is
    /// polled there anew: `UserProfilePopup`'s effect on `streamEntry`).
    polled: Option<(ServerId, decibell_model::ChannelId)>,
    /// The name in the quick DM's placeholder ("Message @name": renames and a looked-up member
    /// row follow, as `useUserName` does).
    placeholder_name: SharedString,
    focus: FocusHandle,
    /// Anchor bounds of the header "More" button so the user menu opens neatly beneath it.
    more_bounds: BoundsCell,
    /// The open person's community entities (roster, roles), re-subscribed per opening.
    community: Vec<Subscription>,
    _watch: Watch,
    _subscriptions: Vec<Subscription>,
}

impl ProfilePopup {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let input = cx.new(|cx| InputState::single_line(window, cx));
        let mut watch = Watch::new();
        watch
            .people(cx, |this: &ProfilePopup, uid| this.open.as_ref().is_some_and(|o| o.uid == uid))
            .store_if(&model.live.friends, cx, |this: &mut ProfilePopup, _, _| this.open.is_some())
            .event(&model.live.voice.streams, cx, |this: &mut ProfilePopup, _: &StreamsChanged| this.open.is_some())
            .store_if(&model.live.voice.codecs, cx, |this: &mut ProfilePopup, _, _| this.open.is_some());
        let subscriptions = vec![
            cx.observe_in(&model.overlays, window, |this, overlays, window, cx| {
                let next = overlays.read(cx).profile_popup.clone();
                if next != this.open {
                    this.opened_changed(next, window, cx);
                }
            }),
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Submit => this.send(cx),
                InputEvent::Escape => this.close(window, cx),
                InputEvent::Change | InputEvent::Focus | InputEvent::Blur => cx.notify(),
                _ => {}
            }),
            // A stream starting or stopping while open: the poster follows.
            cx.subscribe(&model.live.voice.streams, |this, _, _: &StreamsChanged, cx| this.follow_stream(cx)),
            // A rename: the placeholder follows.
            cx.subscribe(&model.users, |this, _, changed: &decibell_model::stores::users::NamesChanged, cx| {
                if this.open.as_ref().is_some_and(|o| changed.0.contains(&o.uid)) {
                    this.follow_name(cx);
                }
            }),
            // Activity updates: arm/disarm the elapsed timer only while open and needed.
            cx.subscribe(&model.live.presence.activities, |this, _, changed: &ActivitiesChanged, cx| {
                if this.open.as_ref().is_some_and(|o| changed.0.contains(&o.uid)) {
                    this.follow_activity_timer(cx);
                }
            }),
            cx.observe(&model.live.presence.own, |this, _, cx| {
                if this.open.is_some() {
                    this.follow_activity_timer(cx);
                }
            }),
        ];
        let mut this = Self {
            open: None,
            opened: 0,
            input,
            sending: false,
            thumbnail: None,
            thumbnail_task: None,
            activity_timer: None,
            polled: None,
            placeholder_name: SharedString::default(),
            focus: cx.focus_handle(),
            more_bounds: BoundsCell::default(),
            community: Vec::new(),
            _watch: watch,
            _subscriptions: subscriptions,
        };
        if let Some(open) = model.overlays.read(cx).profile_popup.clone() {
            this.opened_changed(Some(open), window, cx);
        }
        let entity = cx.entity();
        crate::hooks::remember(&entity, cx);
        cx.on_release(|this, cx| {
            if let Some(old) = this.thumbnail.take() {
                decibell_common::evict_cached_image(&old, cx);
            }
        })
        .detach();
        this
    }

    fn opened_changed(&mut self, next: Option<UserPopup>, window: &mut Window, cx: &mut Context<Self>) {
        self.open = next;
        self.opened += 1;
        self.sending = false;
        if let Some(old) = self.thumbnail.take() {
            decibell_common::evict_cached_image(&old, cx);
        }
        self.thumbnail_task = None;
        self.activity_timer = None;
        self.polled = None;
        self.placeholder_name = SharedString::default();
        self.community.clear();
        self.input.update(cx, |state, cx| {
            state.set_disabled(false, cx);
            state.clear(cx);
        });
        if let Some(open) = self.open.clone() {
            let model = Model::global(cx).clone();
            self.follow_name(cx);
            if let Some(server) = open.server
                && let Some(community) = model.community(server, cx)
            {
                if community.roster.read(cx).member(open.uid).is_none() {
                    want_member(server, open.uid, cx);
                }
                // The member row: roles, nickname, and the name the placeholder falls back on.
                self.community.push(cx.observe(&community.roster, |this, _, cx| {
                    this.follow_name(cx);
                    cx.notify();
                }));
                self.community.push(cx.observe(&community.roles, |_, _, cx| cx.notify()));
            }
            // The quick-DM field takes focus as the popup opens; without one the card does
            // (Escape then reaches it).
            let own = model.auth.read(cx).uid;
            if open.uid > 0 && open.uid != own {
                self.input.update(cx, |state, cx| state.focus(window, cx));
            } else {
                window.focus(&self.focus, cx);
            }
            self.follow_stream(cx);
            self.follow_activity_timer(cx);
        }
        cx.notify();
    }

    fn follow_activity_timer(&mut self, cx: &mut Context<Self>) {
        let needs_tick = self
            .open
            .as_ref()
            .is_some_and(|o| activities_of(o.uid, cx).iter().any(|a| a.started_at > 0));
        if !needs_tick {
            self.activity_timer = None;
            return;
        }
        if self.activity_timer.is_some() {
            return;
        }
        self.activity_timer = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        }));
    }

    fn close(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let overlays = Model::global(cx).overlays.clone();
        overlays.update(cx, |o, cx| o.close_profile_popup(cx));
    }

    /// The quick DM's placeholder names the person as the popup does now.
    /// The name in the quick DM's placeholder ("Message @name"), as last set.
    pub fn placeholder_name(&self) -> &SharedString {
        &self.placeholder_name
    }

    fn follow_name(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.open.clone() else { return };
        let name = popup_name(&open, cx);
        if name != self.placeholder_name {
            self.placeholder_name = name.clone();
            self.input.update(cx, |state, cx| state.set_placeholder(format!("Message @{name}"), cx));
        }
    }

    /// Poll the poster while the person streams (the renderer's interval), stop otherwise; a
    /// stream that moved is polled where it is now, from a blank poster.
    fn follow_stream(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.open.clone() else { return };
        let model = Model::global(cx).clone();
        let Some((server, channel)) = model
            .live
            .voice
            .streams
            .read(cx)
            .of_user(open.uid)
            .filter(|s| model.channel_permission(s.server, &s.channel, decibell_model::stores::permissions::perm::VIEW_CHANNEL, cx))
            .map(|s| (s.server, s.channel.clone()))
        else {
            self.thumbnail_task = None;
            self.polled = None;
            if let Some(old) = self.thumbnail.take() {
                decibell_common::evict_cached_image(&old, cx);
                cx.notify();
            }
            return;
        };
        let at = Some((server, channel));
        if self.thumbnail_task.is_some() && self.polled == at {
            return;
        }
        if self.polled.is_some()
            && let Some(old) = self.thumbnail.take()
        {
            decibell_common::evict_cached_image(&old, cx);
            cx.notify();
        }
        // The self-tests read where the poster is polled from.
        crate::hooks::record("profile-popup-polled", || at.iter().map(|(_, channel)| channel.to_string()).collect());
        self.polled = at;
        let uid = open.uid;
        self.thumbnail_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let (tx, rx) = futures::channel::oneshot::channel();
                cx.update(|cx| actions::voice::fetch_stream_thumbnail(server, uid, cx, move |jpeg, _| drop(tx.send(jpeg))));
                // Empty: the placeholder stays; the next tick tries again.
                // Over the caps (audit 2, B-16): as an empty answer.
                if let Ok(Some(image)) = rx.await.map(|jpeg| jpeg.and_then(|jpeg| decibell_model::network_picture::image(gpui::ImageFormat::Jpeg, jpeg)))
                    && this
                        .update(cx, |this, cx| {
                            if let Some(old) = this.thumbnail.replace(image) {
                                decibell_common::evict_cached_image(&old, cx);
                            }
                            cx.notify();
                        })
                        .is_err()
                {
                    return;
                }
                cx.background_executor().timer(THUMBNAIL_INTERVAL).await;
            }
        }));
    }

    /// The quick DM (`handleSend`): sent as the renderer sends it, with no bubble (central's echo
    /// lands in the conversation, whatever it shows: scrolled back in history too), the field
    /// disabled meanwhile. Sent: the field clears, the popup closes and the conversation opens.
    /// Refused (encryption locked with a pinned peer, central gone): the popup stays open with
    /// the text, the field usable again.
    fn send(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.open.clone() else { return };
        let text = self.input.read(cx).value().trim().to_string();
        if text.is_empty() || self.sending {
            return;
        }
        self.sending = true;
        self.input.update(cx, |state, cx| state.set_disabled(true, cx));
        cx.notify();
        let name = popup_name(&open, cx);
        let opened = self.opened;
        let sent = actions::dm::send_quick(open.uid, name.clone(), &text, cx);
        cx.spawn(async move |this, cx| {
            let result = sent.await;
            let _ = this.update(cx, |this, cx| {
                let still_open = this.opened == opened;
                match result {
                    Ok(()) => {
                        if still_open {
                            this.input.update(cx, |state, cx| state.clear(cx));
                            let overlays = Model::global(cx).overlays.clone();
                            overlays.update(cx, |o, cx| o.close_profile_popup(cx));
                        }
                        actions::dm::open_dm(open.uid, name, cx);
                    }
                    Err(e) => {
                        log::error!("DM send failed: {e}");
                        if still_open {
                            this.sending = false;
                            this.input.update(cx, |state, cx| state.set_disabled(false, cx));
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    /// The quick DM is on its way (tests).
    pub fn sending(&self) -> bool {
        self.sending
    }

    /// The quick-DM field's text (tests).
    pub fn quick_dm_text(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    /// The live preview's click: open the stream's community, join its channel, watch it large.
    fn join_and_watch(uid: Uid, server: ServerId, channel: decibell_model::ChannelId, cx: &mut App) {
        let model = Model::global(cx).clone();
        model.overlays.update(cx, |o, cx| o.close_profile_popup(cx));
        if model.nav.read(cx).active_server != Some(server) {
            actions::servers::open_server(server, cx);
        }
        model.nav.update(cx, |nav, cx| nav.set_active_view(ActiveView::Voice, cx));
        let connected = model.live.voice.session.read(cx).is_connected_to(server, &channel);
        if connected {
            actions::voice::focus_stream(uid, cx);
            return;
        }
        let join = actions::voice::join_voice_channel(server, channel, cx);
        cx.spawn(async move |cx| match join.await {
            Ok(()) => cx.update(|cx| actions::voice::focus_stream(uid, cx)),
            Err(e) => log::error!("Join + watch failed: {e}"),
        })
        .detach();
    }

    fn stream_section(&self, uid: Uid, name: &SharedString, cx: &mut Context<Self>) -> Option<AnyElement> {
        let model = Model::global(cx).clone();
        let location = model
            .live
            .voice
            .streams
            .read(cx)
            .of_user(uid)
            .filter(|s| model.channel_permission(s.server, &s.channel, decibell_model::stores::permissions::perm::VIEW_CHANNEL, cx))
            .cloned()?;
        let channel_name = model
            .community(location.server, cx)
            .and_then(|c| c.channels.read(cx).get(&location.channel).map(|ch| ch.name.clone()))
            .unwrap_or_else(|| "voice".into());
        let watchable = can_watch(&location.info, &model.live.voice.codecs.read(cx).decode);
        let can = watchable.is_ok();
        let title: SharedString = match &watchable {
            Ok(()) => "Watch stream".into(),
            Err(reason) => reason.clone(),
        };
        let spec: Option<SharedString> = (location.info.height > 0 && location.info.fps > 0)
            .then(|| SharedString::from(format!("{}p · {} fps", location.info.height, location.info.fps)));
        let watchers = location.info.watcher_count;
        let gradient = person_gradient(uid, name, cx);
        let t = cx.theme();
        let (divider, live, accent, accent_bright, on_accent, radius_sm, radius_md, radius_lg) = (
            t.color_border_divider,
            t.color_live,
            t.color_accent,
            t.color_accent_bright,
            t.color_on_accent,
            t.radius_sm,
            t.radius_md,
            t.radius_lg,
        );
        let (server, channel) = (location.server, location.channel.clone());
        crate::hooks::record("profile-popup-stream", || vec![format!("#{channel_name}"), title.to_string()]);
        let bottom_scrim = linear_gradient(
            180.,
            linear_color_stop(gpui::black().opacity(0.0), 0.),
            linear_color_stop(gpui::black().opacity(0.82), 1.),
        );
        Some(
            div()
                .id("popup-stream")
                .group("popup-stream")
                .relative()
                .children(decibell_shell::probes::probe("popup-stream"))
                .w_full()
                // `aspect-video` on the 288 px inner column.
                .h(px((POPUP_WIDTH - 32.) * 9. / 16.))
                .overflow_hidden()
                .rounded(radius_lg)
                .border_1()
                .border_color(divider)
                .tooltip(title_tooltip(title))
                .when(!can, |this| this.opacity(0.5).cursor_not_allowed())
                .when(can, |this| {
                    this.cursor_pointer().on_click(move |_: &ClickEvent, _, cx| {
                        ProfilePopup::join_and_watch(uid, server, channel.clone(), cx)
                    })
                })
                .child({
                    let placeholder = div().absolute().inset_0().bg(gradient);
                    if self.thumbnail.is_none() && !cx.reduce_motion() {
                        placeholder
                            .with_animation(
                                ("popup-stream-pulse", self.opened),
                                Animation::new(Duration::from_secs(2)).repeat(),
                                |el, t| {
                                    let e = decibell_ui::motion::CubicBezier::new(0.4, 0., 0.6, 1.)
                                        .y(f64::from(if t < 0.5 { t * 2. } else { 2. - t * 2. })) as f32;
                                    el.opacity(1. - 0.5 * e)
                                },
                            )
                            .into_any_element()
                    } else {
                        placeholder.into_any_element()
                    }
                })
                .children({
                    let image_cache = self.thumbnail.as_ref().map(|_| decibell_common::shared_image_cache(cx));
                    self.thumbnail.clone().zip(image_cache).map(|(image, cache)| {
                        img(ImageSource::Image(image))
                            .image_cache(&cache)
                            .absolute()
                            .inset_0()
                            .size_full()
                            .object_fit(ObjectFit::Cover)
                    })
                })
                // Top overlay pills: LIVE + #channel on the left, resolution/fps on the right.
                .child(
                    div()
                        .absolute()
                        .top_2p5()
                        .left_2p5()
                        .right_2p5()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex_none()
                                        .rounded(radius_sm)
                                        .bg(live)
                                        .px_1p5()
                                        .py(px(2.))
                                        .child(Label::new("LIVE").size(10.).weight(700.).tracking(0.06).color(gpui::white())),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .rounded(radius_sm)
                                        .border_1()
                                        .border_color(gpui::white().opacity(0.10))
                                        .bg(gpui::black().opacity(0.72))
                                        .px_2()
                                        .py(px(2.))
                                        .child(
                                            Label::new(SharedString::from(format!("#{channel_name}")))
                                                .size(11.)
                                                .weight(500.)
                                                .color(gpui::white())
                                                .truncate(),
                                        ),
                                ),
                        )
                        .when_some(spec, |this, spec| {
                            this.child(
                                div()
                                    .flex_none()
                                    .rounded(radius_sm)
                                    .bg(gpui::black().opacity(0.72))
                                    .px_1p5()
                                    .py(px(2.))
                                    .child(Label::new(spec).font(FontRole::Mono).size(10.).color(gpui::white().opacity(0.9))),
                            )
                        }),
                )
                // Bottom metadata strip over a soft dark scrim.
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .h(px(40.))
                        .px_2p5()
                        .pb_2()
                        .flex()
                        .items_end()
                        .justify_between()
                        .bg(bottom_scrim)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .when(watchers > 0, |this| {
                                    this.child(Icon::new(IconName::ActivityStreaming).size(px(13.)).color(accent_bright))
                                        .child(
                                            Label::new(SharedString::from(format!("{watchers} watching")))
                                                .size(11.)
                                                .weight(500.)
                                                .color(accent_bright),
                                        )
                                }),
                        )
                        .when(can, |this| {
                            this.child(Label::new("Click to watch").size(11.).weight(500.).color(gpui::white().opacity(0.85)))
                        }),
                )
                // Hover CTA button.
                .when(can, |this| {
                    this.child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .invisible()
                            .group_hover("popup-stream", |s| s.visible().bg(gpui::black().opacity(0.50)))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .rounded(radius_md)
                                    .bg(accent)
                                    .px_3()
                                    .py_1p5()
                                    .child(Icon::new(IconName::ContentPlay).size(px(12.)).color(on_accent))
                                    .child(Label::new("Watch Stream").size(12.).weight(600.).color(on_accent)),
                            ),
                    )
                })
                .into_any_element(),
        )
    }
}

/// The name the popup shows and messages: the users store's, the member row's as the fallback.
fn popup_name(open: &UserPopup, cx: &App) -> SharedString {
    let model = Model::global(cx);
    let fallback = open
        .server
        .and_then(|s| model.community(s, cx))
        .and_then(|c| c.roster.read(cx).member(open.uid).map(|m| m.username.clone()))
        .unwrap_or_else(|| SharedString::new_static(decibell_common::UNKNOWN_USER));
    decibell_common::user_name(open.uid, &fallback, cx)
}

impl Render for ProfilePopup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(open) = self.open.clone() else { return div().into_any_element() };
        let model = Model::global(cx).clone();
        let uid = open.uid;
        let own = model.auth.read(cx).uid;
        let is_own = uid == own;
        let (member, roles) = match open.server.and_then(|s| model.community(s, cx)) {
            Some(c) => (c.roster.read(cx).member(uid).cloned(), c.roles.read(cx).list().to_vec()),
            None => (None, Vec::new()),
        };
        let friend_status = (!is_own && uid > 0)
            .then(|| model.live.friends.read(cx).get(uid).map(|f| f.status))
            .flatten();
        let name = popup_name(&open, cx);
        let nickname = member.as_ref().map(|m| m.nickname.clone()).filter(|n| !n.is_empty());
        let display_name = nickname.clone().unwrap_or_else(|| name.clone());
        let joined_label = member
            .as_ref()
            .filter(|m| m.joined_at > 0)
            .map(|m| SharedString::from(format!("Joined {}", crate::fmt::short_date(m.joined_at))));
        let presence = presence_of(uid, member.as_ref().is_some_and(|m| m.is_online), cx);
        let message = status_message_of(uid, cx);
        let activities = activities_of(uid, cx);
        let stream = self.stream_section(uid, &name, cx);
        let is_live = stream.is_some();

        crate::hooks::record("profile-popup-roles", || {
            let held = member.as_ref().map_or(Vec::new(), |m| m.role_ids.to_vec());
            let mut labels: Vec<String> = held
                .iter()
                .filter_map(|id| roles.iter().find(|r| r.id == *id).map(|r| r.name.to_string()))
                .collect();
            if member.as_ref().is_some_and(|m| m.is_owner) {
                labels.insert(0, "Owner".into());
            }
            labels
        });
        let chips = open.server.map(|_| {
            role_chips(
                &roles,
                member.as_ref().map_or(&[][..], |m| &m.role_ids[..]),
                member.as_ref().is_some_and(|m| m.is_owner),
                cx,
            )
        });

        let gradient = person_gradient(uid, &name, cx);
        let server = open.server;
        let sending = self.sending;
        let has_draft = !self.input.read(cx).value().trim().is_empty();
        let input_focus = self.input.read(cx).focus_handle(cx);
        let input_focused = input_focus.is_focused(window);
        let input_style = TextField::input_style(FontRole::Sans, 12., 1.25, cx);

        let t = cx.theme();
        let (
            bg_dark,
            bg_light,
            bg_lighter,
            bg_input,
            border,
            divider,
            primary,
            bright,
            secondary,
            muted,
            faint,
            accent,
            accent_bright,
            accent_soft,
            on_accent,
            success,
            live_color,
            surface_hover,
            radius_sm,
            radius_md,
            radius_lg,
            radius_xl,
        ) = (
            t.color_bg_dark,
            t.color_bg_light,
            t.color_bg_lighter,
            t.color_bg_input,
            t.color_border,
            t.color_border_divider,
            t.color_text_primary,
            t.color_text_bright,
            t.color_text_secondary,
            t.color_text_muted,
            t.color_text_faint,
            t.color_accent,
            t.color_accent_bright,
            t.color_accent_soft,
            t.color_on_accent,
            t.color_success,
            t.color_live,
            t.color_surface_hover,
            t.radius_sm,
            t.radius_md,
            t.radius_lg,
            t.radius_xl,
        );
        let avatar_radius = t.avatar_radius(px(68.));
        let shadow = t.shadow_modal.clone();
        let shadow_ring = t.shadow_ring.clone();

        // Compact header action button helper (28×28 ghost/surface icon button).
        let icon_action = |id: &'static str, icon: IconName, tip: &'static str, icon_color: gpui::Hsla| {
            div()
                .id(id)
                .flex()
                .flex_none()
                .size_7()
                .items_center()
                .justify_center()
                .rounded(radius_md)
                .border_1()
                .border_color(border)
                .bg(bg_lighter)
                .text_color(icon_color)
                .cursor_pointer()
                .tooltip(title_tooltip(tip))
                .hover(move |s| s.bg(surface_hover).border_color(accent.opacity(0.40)).text_color(bright))
                .child(Icon::new(icon).size(px(14.)))
        };

        let header_actions: AnyElement = if is_own {
            div()
                .id("popup-own-profile")
                .flex()
                .flex_none()
                .h_7()
                .items_center()
                .gap_1p5()
                .rounded(radius_md)
                .border_1()
                .border_color(border)
                .bg(bg_lighter)
                .px_2p5()
                .text_color(secondary)
                .cursor_pointer()
                .tooltip(title_tooltip("View full profile"))
                .hover(move |s| s.bg(surface_hover).border_color(accent.opacity(0.40)).text_color(bright))
                .on_click(move |_: &ClickEvent, _, cx| {
                    let overlays = Model::global(cx).overlays.clone();
                    overlays.update(cx, |o, cx| o.open_user_profile(uid, server, cx));
                })
                .child(Icon::new(IconName::SettingsUser).size(px(13.)))
                .child(Label::new("Profile").size(12.).weight(500.))
                .into_any_element()
        } else if uid > 0 {
            let friend_btn: Option<AnyElement> = match friend_status {
                Some(FriendStatus::Online | FriendStatus::Offline) => Some(
                    icon_action("popup-action-friend", IconName::SettingsUserCheck, "Friends", success)
                        .on_click(move |_: &ClickEvent, _, cx| {
                            let overlays = Model::global(cx).overlays.clone();
                            overlays.update(cx, |o, cx| o.open_user_profile(uid, server, cx));
                        })
                        .into_any_element(),
                ),
                Some(FriendStatus::PendingIncoming) => {
                    let target_name = name.clone();
                    Some(
                        icon_action("popup-action-friend", IconName::SettingsUserCheck, "Accept friend request", accent_bright)
                            .on_click(move |_: &ClickEvent, _, cx| {
                                actions::friends::act(FriendAction::Accept, uid, target_name.clone(), cx);
                            })
                            .into_any_element(),
                    )
                }
                Some(FriendStatus::PendingOutgoing) => Some(
                    div()
                        .id("popup-action-friend")
                        .flex()
                        .flex_none()
                        .size_7()
                        .items_center()
                        .justify_center()
                        .rounded(radius_md)
                        .border_1()
                        .border_color(divider)
                        .bg(bg_lighter)
                        .text_color(muted)
                        .opacity(0.65)
                        .tooltip(title_tooltip("Friend request sent"))
                        .child(Icon::new(IconName::SettingsUserPlus).size(px(14.)))
                        .into_any_element(),
                ),
                Some(FriendStatus::Blocked) => None,
                None => {
                    let target_name = name.clone();
                    Some(
                        icon_action("popup-action-friend", IconName::SettingsUserPlus, "Add friend", secondary)
                            .on_click(move |_: &ClickEvent, _, cx| {
                                actions::friends::act(FriendAction::Add, uid, target_name.clone(), cx);
                            })
                            .into_any_element(),
                    )
                }
            };
            let more_bounds = self.more_bounds.clone();
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    icon_action("popup-action-profile", IconName::SettingsUser, "View full profile", secondary).on_click(
                        move |_: &ClickEvent, _, cx| {
                            let overlays = Model::global(cx).overlays.clone();
                            overlays.update(cx, |o, cx| o.open_user_profile(uid, server, cx));
                        },
                    ),
                )
                .children(friend_btn)
                .child(
                    icon_action("popup-action-more", IconName::HomeFriendMore, "More actions", secondary)
                        .relative()
                        .child(more_bounds.probe())
                        .on_click(move |_: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            let r = more_bounds.get();
                            let at = point((r.right() - px(220.)).max(px(8.)), r.bottom() + px(6.));
                            let overlays = Model::global(cx).overlays.clone();
                            overlays.update(cx, |o, cx| o.close_profile_popup(cx));
                            open_user_menu(uid, at, server, cx);
                        }),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let now = now_unix_secs();
        let has_body_content = stream.is_some() || !activities.is_empty() || chips.is_some();

        let quick_dm_footer = (uid > 0 && !is_own).then(|| {
            let input_border = if input_focused { accent } else { border };
            let send_bg = if has_draft { Some(accent) } else { None };
            let send_fg = if has_draft { on_accent } else { faint };
            div()
                .flex_none()
                .px_3p5()
                .py_3()
                .bg(bg_dark)
                .border_t_1()
                .border_color(divider)
                .when(sending, |this| this.opacity(0.5))
                .child(
                    div()
                        .id(("popup-dm", self.opened))
                        .track_focus(&input_focus)
                        .relative()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .w_full()
                        .min_w_0()
                        .rounded(radius_lg)
                        .border_1()
                        .border_color(input_border)
                        .bg(bg_input)
                        .pl_3()
                        .pr_1p5()
                        .py_1()
                        .cursor_text()
                        .when(input_focused, |this| this.shadow(shadow_ring.clone()))
                        .children(decibell_shell::probes::probe("popup-dm"))
                        .child(div().flex_1().min_w_0().py_1().child(TextInput::new(&self.input, input_style)))
                        .child(
                            div()
                                .id("popup-dm-send")
                                .flex_none()
                                .flex()
                                .size_7()
                                .items_center()
                                .justify_center()
                                .rounded(radius_md)
                                .when_some(send_bg, |this, bg| this.bg(bg))
                                .text_color(send_fg)
                                .when(has_draft && !sending, |this| {
                                    this.cursor_pointer()
                                        .tooltip(title_tooltip("Send message (Enter)"))
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.send(cx)))
                                })
                                .child(Icon::new(IconName::HomeSend).size(px(14.))),
                        ),
                )
        });

        let card = div()
            .id(("profile-popup", self.opened))
            .occlude()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| {
                if e.keystroke.key == "escape" {
                    this.close(window, cx);
                }
            }))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .relative()
            .flex()
            .flex_col()
            .w(px(POPUP_WIDTH))
            .max_h(window.viewport_size().height - px(32.))
            .overflow_hidden()
            .rounded(radius_xl)
            .border_1()
            .border_color(border)
            .bg(bg_light)
            .shadow(shadow)
            // Clean banner (ready for future custom user banners, no bottom fade wash).
            .child(
                div()
                    .relative()
                    .flex_none()
                    .h(px(76.))
                    .bg(gradient)
                    .when(is_live, |this| {
                        this.child(
                            div()
                                .absolute()
                                .top_2p5()
                                .right_3()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .rounded(radius_sm)
                                .bg(live_color)
                                .px_2()
                                .py(px(2.))
                                .child(div().size_1p5().rounded_full().bg(gpui::white()))
                                .child(Label::new("LIVE").size(10.).weight(700.).tracking(0.06).color(gpui::white())),
                        )
                    }),
            )
            // Overlapping avatar + quick action strip.
            .child(
                div()
                    .relative()
                    .flex_none()
                    .px_4()
                    .mt(px(-36.))
                    .flex()
                    .items_end()
                    .justify_between()
                    .child(
                        div()
                            .id("popup-avatar")
                            .group("popup-avatar")
                            .children(decibell_shell::probes::probe("popup-avatar"))
                            .p_1()
                            .rounded(avatar_radius + px(4.))
                            .bg(bg_light)
                            .cursor_pointer()
                            .tooltip(title_tooltip("View full profile"))
                            .on_click(move |_: &ClickEvent, _, cx| {
                                let overlays = Model::global(cx).overlays.clone();
                                overlays.update(cx, |o, cx| o.open_user_profile(uid, server, cx));
                            })
                            .child(
                                div()
                                    .relative()
                                    .size(px(68.))
                                    .child(UserAvatar::new(uid, name.clone(), 68.))
                                    .child(
                                        div()
                                            .absolute()
                                            .inset_0()
                                            .flex()
                                            .flex_col()
                                            .items_center()
                                            .justify_center()
                                            .rounded(avatar_radius)
                                            .bg(gpui::black().opacity(0.60))
                                            .invisible()
                                            .group_hover("popup-avatar", |s| s.visible())
                                            .child(Label::new("VIEW").size(9.).line_height(11.).weight(600.).tracking(0.06).color(gpui::white()))
                                            .child(Label::new("PROFILE").size(9.).line_height(11.).weight(600.).tracking(0.06).color(gpui::white())),
                                    )
                                    .child(
                                        div()
                                            .absolute()
                                            .bottom(px(-2.))
                                            .right(px(-2.))
                                            .child(StatusDot::new(dot_presence(presence), bg_light).size(17.).ring_width(3.)),
                                    ),
                            ),
                    )
                    .child(div().pb_1().child(header_actions)),
            )
            // Identity block: display name, compact @handle + joined meta line (status dot on avatar suffices), custom status chip.
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .pt_2p5()
                    .pb_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .min_w_0()
                                    .child(
                                        Label::new(display_name)
                                            .font(FontRole::Display)
                                            .size(17.)
                                            .weight(600.)
                                            .color(bright)
                                            .truncate(),
                                    )
                                    .when(is_own, |this| {
                                        this.child(
                                            div()
                                                .flex_none()
                                                .rounded(radius_sm)
                                                .bg(accent_soft)
                                                .px_1p5()
                                                .py(px(1.))
                                                .child(Label::new("You").size(10.).weight(600.).color(accent_bright)),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        Label::new(SharedString::from(format!("@{name}")))
                                            .font(FontRole::Mono)
                                            .size(11.5)
                                            .color(secondary),
                                    )
                                    .when_some(joined_label, |this, joined| {
                                        this.child(Label::new("·").size(11.5).color(faint))
                                            .child(Label::new(joined).size(11.5).color(muted))
                                    }),
                            ),
                    )
                    .when_some(message, |this, message| {
                        this.child(
                            div()
                                .rounded(radius_md)
                                .border_1()
                                .border_color(divider)
                                .bg(bg_lighter)
                                .px_2p5()
                                .py_2()
                                .child(
                                    StatusMessageText::new(message)
                                        .font(FontRole::Sans)
                                        .size(12.5)
                                        .line_height(12.5 * 1.38)
                                        .color(primary)
                                        .emoji_size(16.)
                                        .wrap(),
                                ),
                        )
                    }),
            )
            // Scrollable middle stack: stream preview, activity cards, and tinted role chips.
            .when(has_body_content, |this| {
                this.child(
                    div()
                        .id("popup-body")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .px_4()
                        .pb_4()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .children(stream)
                        .when(!activities.is_empty(), |this| {
                            this.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .children(activities.into_iter().map(|act| ActivityCard::new(act, now))),
                            )
                        })
                        .when_some(chips, |this, chips| {
                            this.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        Label::new("ROLES")
                                            .font(FontRole::Section)
                                            .size(10.)
                                            .weight(600.)
                                            .tracking(0.08)
                                            .color(muted),
                                    )
                                    .child(chips),
                            )
                        }),
                )
            })
            // Docked quick-DM footer.
            .children(quick_dm_footer);
        let slide_x = match open.side {
            PopupSide::Right => -12.,
            PopupSide::Left => 12.,
        };
        let entrance: AnyElement = if cx.reduce_motion() {
            card.into_any_element()
        } else {
            // Smooth directional slide out from the anchor side + subtle lift + opacity fade.
            // Wrapped in a stationary `div()` inside `Clamped` below so `Clamped::prepaint`
            // positions the wrapper and does not cancel the card's animated `left`/`top` offset.
            const EASE_OUT: decibell_ui::motion::CubicBezier = decibell_ui::motion::CubicBezier::new(0.16, 1.0, 0.3, 1.0);
            card.with_animation(
                ("profile-popup-in", self.opened),
                Animation::new(Duration::from_millis(180)).with_easing(EASE_OUT.easing()),
                move |card, t| card.opacity(t).left(px(slide_x * (1. - t))).top(px(4. * (1. - t))),
            )
            .into_any_element()
        };
        let anchor = point(px(open.anchor.x), px(open.anchor.y));
        decibell_ui::layer(
            5,
            div()
                .id("profile-popup-layer")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, window, cx| this.close(window, cx)))
                .on_mouse_down(gpui::MouseButton::Right, cx.listener(|this, _: &MouseDownEvent, window, cx| this.close(window, cx)))
                .child(Clamped::new(anchor, open.side, open.flip_x).child(div().child(entrance))),
        )
        .into_any_element()
    }
}
