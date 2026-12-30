//! The DM profile sidebar: replaces the Friends rail beside an open DM conversation with a
//! Discord-inspired `300 px` profile panel for the active DM peer.
//!
//! Matches [`crate::profile::ProfilePopup`]'s visual language: clean rectangular `88 px` banner
//! (ready for future custom banners), overlapping `72 px` avatar with presence dot (no redundant
//! `"Online"` status text), quick action strip (Voice Call, Friend status/action, More menu),
//! recessed custom status chip, `VIEW_CHANNEL`-gated 16:9 live stream preview, full activity
//! cards, live E2EE / Privacy card with one-click Verify, collapsible Mutual Servers list, and a
//! pinned `"View Full Profile"` footer.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use decibell_common::{
    ActivityCard, BoundsCell, StatusMessageText, UserAvatar, Watch, activities_of, dot_presence, now_unix_secs,
    open_user_menu, presence_of, status_message_of, user_name,
};
use decibell_model::live::calls::CallStatus;
use decibell_model::live::e2ee::E2eeStatus;
use decibell_model::live::friends::{FriendAction, FriendStatus};
use decibell_model::live::presence::ActivitiesChanged;
use decibell_model::live::voice::codecs::can_watch;
use decibell_model::live::voice::streams::{StreamLocation, StreamsChanged};
use decibell_model::stores::navigation::ActiveView;
use decibell_model::stores::permissions::perm;
use decibell_model::{ChannelId, Model, ServerId, Uid, actions};
use decibell_ui::identity::{avatar_color, person_slot};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, ScrollArea, StatusDot, title_tooltip};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, ClickEvent, Context, ImageSource, IntoElement, ObjectFit, Render,
    SharedString, Subscription, Task, Window, div, img, linear_color_stop, linear_gradient, point, prelude::*, px,
};

use crate::e2ee::{PeerInfo, PeerInfoChanged, PeerInfos, current_key};
use crate::profile::{ProfileTab, open_profile};
use crate::ui::{lock_glyph, person_gradient};

pub const PROFILE_SIDEBAR_WIDTH: f32 = 300.;

const THUMBNAIL_INTERVAL: Duration = Duration::from_secs(15);

/// Returns `peer`'s active community stream ONLY when the current user holds `VIEW_CHANNEL` on
/// that voice channel. Mirrors [`crate::profile::ProfilePopup`]'s permission gate so private
/// channel streams never leak into the DM profile sidebar.
fn visible_stream_of_peer(peer: Uid, cx: &App) -> Option<StreamLocation> {
    let model = Model::global(cx);
    model
        .live
        .voice
        .streams
        .read(cx)
        .of_user(peer)
        .filter(|s| model.channel_permission(s.server, &s.channel, perm::VIEW_CHANNEL, cx))
        .cloned()
}

/// Two-character uppercase monogram for a server without a custom picture.
fn server_monogram(name: &str) -> SharedString {
    let words: Vec<&str> = name.split_whitespace().filter(|w| !w.is_empty()).collect();
    let tag: String = if words.len() >= 2 {
        words
            .iter()
            .take(2)
            .filter_map(|w| w.chars().next())
            .flat_map(char::to_uppercase)
            .collect()
    } else {
        name.chars().take(2).flat_map(char::to_uppercase).collect()
    };
    if tag.is_empty() { SharedString::new_static("?") } else { SharedString::from(tag) }
}

pub struct DmProfileSidebar {
    peer: Uid,
    servers_open: bool,
    thumbnail: Option<Arc<gpui::Image>>,
    thumbnail_task: Option<Task<()>>,
    polled: Option<(ServerId, ChannelId)>,
    activity_timer: Option<Task<()>>,
    more_bounds: BoundsCell,
    /// Decoded server pictures keyed by `(version, decoded)` for Mutual Servers rows.
    server_pictures: HashMap<ServerId, (SharedString, Option<Arc<gpui::Image>>)>,
    asked_pictures: HashMap<ServerId, SharedString>,
    roster_subs: Vec<Subscription>,
    _watch: Watch,
    _subscriptions: Vec<Subscription>,
}

impl DmProfileSidebar {
    pub fn new(peer: Uid, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch
            .people(cx, move |_, uid| uid == peer)
            .store(&model.live.friends, cx)
            .store(&model.live.calls, cx)
            .store(&model.live.e2ee, cx)
            .store(&model.servers, cx)
            .event(&model.live.voice.streams, cx, |_, _: &StreamsChanged| true)
            .store(&model.live.voice.codecs, cx);

        let peer_infos = PeerInfos::entity(cx);
        let subscriptions = vec![
            cx.observe(&model.communities, |this, _, cx| {
                this.follow_rosters(cx);
                cx.notify();
            }),
            cx.subscribe(&model.live.voice.streams, |this, _, _: &StreamsChanged, cx| this.follow_stream(cx)),
            cx.subscribe(&model.live.presence.activities, move |this, _, changed: &ActivitiesChanged, cx| {
                if changed.0.contains(&peer) {
                    this.follow_activity_timer(cx);
                }
            }),
            cx.observe(&model.live.e2ee, move |_, _, cx| {
                PeerInfos::want(peer, cx);
                cx.notify();
            }),
            cx.subscribe(&peer_infos, move |_, _, event: &PeerInfoChanged, cx| {
                if event.0 == peer {
                    cx.notify();
                }
            }),
        ];

        let mut this = Self {
            peer,
            servers_open: true,
            thumbnail: None,
            thumbnail_task: None,
            polled: None,
            activity_timer: None,
            more_bounds: BoundsCell::new(),
            server_pictures: HashMap::new(),
            asked_pictures: HashMap::new(),
            roster_subs: Vec::new(),
            _watch: watch,
            _subscriptions: subscriptions,
        };
        if model.live.e2ee.read(cx).status == E2eeStatus::Ready {
            PeerInfos::want(peer, cx);
        }
        this.follow_rosters(cx);
        this.follow_stream(cx);
        this.follow_activity_timer(cx);
        cx.on_release(|this, cx| {
            if let Some(old) = this.thumbnail.take() {
                decibell_common::evict_cached_image(&old, cx);
            }
            for (_, (_, img)) in this.server_pictures.drain() {
                if let Some(img) = img {
                    decibell_common::evict_cached_image(&img, cx);
                }
            }
        })
        .detach();
        this
    }

    fn follow_rosters(&mut self, cx: &mut Context<Self>) {
        self.roster_subs.clear();
        let model = Model::global(cx).clone();
        let ids: Vec<ServerId> = model.communities.read(cx).ids().collect();
        for id in ids {
            if let Some(community) = model.community(id, cx) {
                self.roster_subs.push(cx.observe(&community.roster, |_, _, cx| cx.notify()));
                self.roster_subs.push(cx.observe(&community.channels, |this, _, cx| {
                    // Channel permission changes can reveal or hide a peer's stream.
                    this.follow_stream(cx);
                    cx.notify();
                }));
            }
        }
    }

    fn follow_activity_timer(&mut self, cx: &mut Context<Self>) {
        let needs_tick = activities_of(self.peer, cx).iter().any(|a| a.started_at > 0);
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

    fn follow_stream(&mut self, cx: &mut Context<Self>) {
        let Some((server, channel)) = visible_stream_of_peer(self.peer, cx).map(|s| (s.server, s.channel)) else {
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
        self.polled = at;
        let peer = self.peer;
        self.thumbnail_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let (tx, rx) = futures::channel::oneshot::channel();
                cx.update(|cx| actions::voice::fetch_stream_thumbnail(server, peer, cx, move |jpeg, _| drop(tx.send(jpeg))));
                if let Ok(Some(image)) =
                    rx.await.map(|jpeg| jpeg.and_then(|jpeg| decibell_model::network_picture::image(gpui::ImageFormat::Jpeg, jpeg)))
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

    fn server_picture(&mut self, server: ServerId, version: &SharedString, cx: &mut Context<Self>) -> Option<Arc<gpui::Image>> {
        if version.is_empty() {
            return None;
        }
        let model = Model::global(cx).clone();
        let data = model.servers.read(cx).picture(server).cloned();
        let Some(data) = data else {
            if self.asked_pictures.get(&server) != Some(version) {
                self.asked_pictures.insert(server, version.clone());
                cx.defer(move |cx| actions::servers::fetch_server_picture(server, cx));
            }
            return None;
        };
        if let Some((cached_ver, img)) = self.server_pictures.get(&server)
            && cached_ver == version
        {
            return img.clone();
        }
        let decoded = decibell_shell::decode_data_url(&data);
        if let Some((_, Some(old))) = self.server_pictures.insert(server, (version.clone(), decoded.clone())) {
            decibell_common::evict_cached_image(&old, cx);
        }
        decoded
    }

    fn join_and_watch(uid: Uid, server: ServerId, channel: ChannelId, cx: &mut App) {
        let model = Model::global(cx).clone();
        let connected = model.live.voice.session.read(cx).is_connected_to(server, &channel);
        if !connected {
            if let Err(msg) = actions::voice::check_voice_join(&model, server, &channel, cx) {
                model.toasts.update(cx, |t, cx| t.error(msg, None, cx));
                return;
            }
        }
        if model.nav.read(cx).active_server != Some(server) {
            actions::servers::open_server(server, cx);
        }
        model.nav.update(cx, |nav, cx| nav.set_active_view(ActiveView::Voice, cx));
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

    fn stream_card(&self, name: &SharedString, cx: &mut Context<Self>) -> Option<AnyElement> {
        let location = visible_stream_of_peer(self.peer, cx)?;
        let model = Model::global(cx).clone();
        let channel_name = model
            .community(location.server, cx)
            .and_then(|c| c.channels.read(cx).get(&location.channel).map(|ch| ch.name.clone()))
            .unwrap_or_else(|| "voice".into());
        let watchable = can_watch(&location.info, &model.live.voice.codecs.read(cx).decode);
        let can = watchable.is_ok();
        let tip: SharedString = match &watchable {
            Ok(()) => "Watch stream".into(),
            Err(reason) => reason.clone(),
        };
        let watchers = location.info.watcher_count;
        let gradient = person_gradient(self.peer, name, cx);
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
        let (peer, server, channel) = (self.peer, location.server, location.channel);
        let bottom_scrim = linear_gradient(
            180.,
            linear_color_stop(gpui::black().opacity(0.0), 0.),
            linear_color_stop(gpui::black().opacity(0.82), 1.),
        );
        let stream_inner = (radius_lg - px(1.)).max(px(0.));
        Some(
            div()
                .id("dm-profile-stream")
                .group("dm-profile-stream")
                .relative()
                .w_full()
                .h(px((PROFILE_SIDEBAR_WIDTH - 32.) * 9. / 16.))
                .overflow_hidden()
                .rounded(radius_lg)
                .border_1()
                .border_color(divider)
                .tooltip(title_tooltip(tip))
                .when(!can, |this| this.opacity(0.5).cursor_not_allowed())
                .when(can, |this| {
                    this.cursor_pointer().on_click(move |_: &ClickEvent, _, cx| {
                        DmProfileSidebar::join_and_watch(peer, server, channel.clone(), cx)
                    })
                })
                .child({
                    let placeholder = div().absolute().inset_0().rounded(stream_inner).bg(gradient);
                    if self.thumbnail.is_none() && !cx.reduce_motion() {
                        placeholder
                            .with_animation(
                                ("dm-profile-stream-pulse", peer as u64),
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
                            .rounded(stream_inner)
                    })
                })
                .child(
                    div()
                        .absolute()
                        .top_2p5()
                        .left_2p5()
                        .right_2p5()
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
                                .border_color(gpui::white().opacity(0.08))
                                .bg(gpui::black().opacity(0.68))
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
                        .rounded_b(stream_inner)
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
                            this.child(Label::new("Watch stream").size(11.).weight(500.).color(gpui::white().opacity(0.80)))
                        }),
                )
                .when(can, |this| {
                    this.child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded(stream_inner)
                            .flex()
                            .items_center()
                            .justify_center()
                            .invisible()
                            .group_hover("dm-profile-stream", |s| s.visible().bg(gpui::black().opacity(0.50)))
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

    fn privacy_card(&self, status: E2eeStatus, info: Option<&PeerInfo>, cx: &App) -> Option<AnyElement> {
        if status == E2eeStatus::Unavailable || (status == E2eeStatus::Ready && info.is_none()) {
            return None;
        }
        let on = status == E2eeStatus::Ready && info.is_some_and(|i| i.has_keys);
        let missing = status == E2eeStatus::Ready && info.is_some_and(|i| !i.has_keys && i.pinned);
        let (title, sub) = if on {
            ("End-to-End Encrypted", "Only you two can read messages")
        } else if missing {
            ("Keys Missing", "Encryption keys unavailable")
        } else {
            match status {
                E2eeStatus::Locked => ("Encryption Locked", "Unlock in Settings → Privacy"),
                E2eeStatus::NotSetUp => ("Not Encrypted", "Enable E2EE in Settings → Privacy"),
                _ => ("Not Encrypted", "Peer hasn't enabled E2EE yet"),
            }
        };
        let t = cx.theme();
        let color = if on {
            t.color_success
        } else if missing {
            t.color_warning
        } else {
            t.color_text_muted
        };
        let peer = self.peer;
        Some(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2p5()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .size_7()
                                .items_center()
                                .justify_center()
                                .rounded(t.radius_md)
                                .bg(color.opacity(0.12))
                                .child(if on || missing {
                                    lock_glyph(14., color).into_any_element()
                                } else {
                                    Icon::new(IconName::HomeLockOpen).size(px(14.)).color(color).into_any_element()
                                }),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(1.))
                                .child(Label::new(title).size(12.5).weight(600.).color(t.color_text_bright).truncate())
                                .child(Label::new(sub).size(11.5).color(t.color_text_muted).truncate()),
                        ),
                )
                .child(
                    div()
                        .id("dm-profile-verify")
                        .flex_none()
                        .cursor_pointer()
                        .px_1p5()
                        .py_0p5()
                        .rounded(t.radius_sm)
                        .tooltip(title_tooltip("Inspect safety number & encryption keys"))
                        .hover({
                            let hover = t.color_surface_hover;
                            move |s| s.bg(hover)
                        })
                        .on_click(move |_: &ClickEvent, _, cx| {
                            open_profile(peer, None, ProfileTab::Privacy, cx);
                        })
                        .child(Label::new("Verify").size(11.5).weight(500.).color(t.color_accent)),
                )
                .into_any_element(),
        )
    }

    fn mutual_servers_card(&mut self, username: &SharedString, cx: &mut Context<Self>) -> Option<AnyElement> {
        let model = Model::global(cx).clone();
        let servers = model.servers.read(cx).servers().to_vec();
        let mut mutual: Vec<(ServerId, SharedString, Option<SharedString>, SharedString)> = Vec::new();
        for srv in servers {
            let Some(community) = model.community(srv.id, cx) else { continue };
            let Some(member) = community.roster.read(cx).member(self.peer).cloned() else { continue };
            let nick = (!member.nickname.is_empty() && member.nickname != *username).then_some(member.nickname);
            let version = SharedString::from(model.servers.read(cx).picture_version(srv.id).to_owned());
            mutual.push((srv.id, srv.name, nick, version));
        }
        if mutual.is_empty() {
            return None;
        }
        let count = mutual.len();
        let open = self.servers_open;
        let mut rows: Vec<AnyElement> = Vec::new();
        if open {
            let cache = decibell_common::shared_image_cache(cx);
            for (srv_id, srv_name, nick, version) in mutual {
                let decoded = self.server_picture(srv_id, &version, cx);
                let t = cx.theme();
                let tile_bg = avatar_color(t, person_slot(i64::from(srv_id.central().unwrap_or(0)), &srv_name));
                let (av_fg, primary, muted, row_hover, radius_md) =
                    (t.color_av_fg, t.color_text_primary, t.color_text_muted, t.color_surface_hover, t.radius_md);
                let icon_el: AnyElement = if let Some(image) = decoded {
                    img(ImageSource::Image(image))
                        .image_cache(&cache)
                        .size_7()
                        .flex_none()
                        .object_fit(ObjectFit::Cover)
                        .rounded(radius_md)
                        .into_any_element()
                } else {
                    div()
                        .flex_none()
                        .flex()
                        .size_7()
                        .items_center()
                        .justify_center()
                        .rounded(radius_md)
                        .bg(tile_bg)
                        .child(Label::new(server_monogram(&srv_name)).size(11.).weight(600.).color(av_fg))
                        .into_any_element()
                };
                rows.push(
                    div()
                        .id(SharedString::from(format!("dm-mutual-server-{}", srv_id.wire())))
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .rounded(radius_md)
                        .px_2()
                        .py_1p5()
                        .cursor_pointer()
                        .hover(move |s| s.bg(row_hover))
                        .on_click(move |_: &ClickEvent, _, cx| actions::servers::open_server(srv_id, cx))
                        .child(icon_el)
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .child(Label::new(srv_name).size(12.5).weight(500.).color(primary).truncate())
                                .when_some(nick, |this, nick| {
                                    this.child(Label::new(nick).size(11.).color(muted).truncate())
                                }),
                        )
                        .into_any_element(),
                );
            }
        }
        let t = cx.theme();
        let (secondary, muted, hover, radius_md) = (
            t.color_text_secondary,
            t.color_text_muted,
            t.color_surface_hover,
            t.radius_md,
        );
        let chevron = if open { IconName::SettingsChevronDown } else { IconName::ChevronRight };
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .id("dm-profile-mutual-toggle")
                        .flex()
                        .items_center()
                        .justify_between()
                        .rounded(radius_md)
                        .px_1()
                        .py_1()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.servers_open = !this.servers_open;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    Label::new("MUTUAL SERVERS")
                                        .font(FontRole::Section)
                                        .size(10.5)
                                        .weight(600.)
                                        .tracking(0.07)
                                        .color(secondary),
                                )
                                .child(Label::new(SharedString::from(count.to_string())).font(FontRole::Mono).size(10.5).color(muted)),
                        )
                        .child(Icon::new(chevron).size(px(14.)).color(muted)),
                )
                .when(open, |this| {
                    this.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .children(rows),
                    )
                })
                .into_any_element(),
        )
    }
}

impl Render for DmProfileSidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let peer = self.peer;
        let fallback = model
            .dm
            .list
            .read(cx)
            .get(peer)
            .map(|c| c.username.clone())
            .unwrap_or_else(|| SharedString::new_static(decibell_common::UNKNOWN_USER));
        let name = user_name(peer, &fallback, cx);
        let presence = presence_of(peer, false, cx);
        let online = presence.is_online();
        let message = status_message_of(peer, cx);
        let activities = activities_of(peer, cx);
        let friend_status = model.live.friends.read(cx).get(peer).map(|f| f.status);
        let (call_status, call_signaling) = {
            let calls = model.live.calls.read(cx);
            (calls.status, calls.call_signaling)
        };
        let e2ee_status = model.live.e2ee.read(cx).status;
        let peer_info = PeerInfos::entity(cx).read(cx).get(peer, current_key(peer, cx)).cloned();

        let stream = self.stream_card(&name, cx);
        let privacy = self.privacy_card(e2ee_status, peer_info.as_ref(), cx);
        let mutual_servers = self.mutual_servers_card(&name, cx);

        let gradient = person_gradient(peer, &name, cx);
        let idle = call_status == CallStatus::Idle;
        let call_disabled = !online || !call_signaling || !idle;
        let call_tip: SharedString = if !call_signaling {
            "Calls aren't available on this server yet".into()
        } else if !online {
            format!("{name} is offline").into()
        } else if !idle {
            "Already in a call".into()
        } else {
            "Start a voice call".into()
        };

        let t = cx.theme();
        let (
            bg_dark,
            border,
            divider,
            primary,
            bright,
            secondary,
            accent_bright,
            success,
            surface_hover,
            radius_sm,
            radius_md,
        ) = (
            t.color_bg_dark,
            t.color_border,
            t.color_border_divider,
            t.color_text_primary,
            t.color_text_bright,
            t.color_text_secondary,
            t.color_accent_bright,
            t.color_success,
            t.color_surface_hover,
            t.radius_sm,
            t.radius_md,
        );
        let avatar_radius = t.avatar_radius(px(64.));

        let pill_icon = |id: &'static str, icon: IconName, tip: SharedString, icon_color: gpui::Hsla, disabled: bool| {
            div()
                .id(id)
                .flex()
                .flex_none()
                .size_6()
                .items_center()
                .justify_center()
                .rounded(radius_sm)
                .text_color(icon_color)
                .tooltip(title_tooltip(tip))
                .map(|this| {
                    if disabled {
                        this.opacity(0.4).cursor_not_allowed()
                    } else {
                        this.cursor_pointer()
                            .hover(|s| s.bg(gpui::white().opacity(0.12)).text_color(gpui::white()))
                    }
                })
                .child(Icon::new(icon).size(px(14.)))
        };

        let friend_btn: Option<AnyElement> = match friend_status {
            Some(FriendStatus::Online | FriendStatus::Offline) => Some(
                pill_icon("dm-profile-friend", IconName::SettingsUserCheck, "Friends".into(), success, false)
                    .on_click(move |_: &ClickEvent, _, cx| open_profile(peer, None, ProfileTab::Profile, cx))
                    .into_any_element(),
            ),
            Some(FriendStatus::PendingIncoming) => {
                let target_name = name.clone();
                Some(
                    div()
                        .id("dm-profile-friend")
                        .flex()
                        .flex_none()
                        .h_6()
                        .items_center()
                        .gap_1()
                        .rounded(radius_sm)
                        .px_1p5()
                        .text_color(accent_bright)
                        .cursor_pointer()
                        .tooltip(title_tooltip("Accept friend request"))
                        .hover(|s| s.bg(gpui::white().opacity(0.12)))
                        .on_click(move |_: &ClickEvent, _, cx| actions::friends::act(FriendAction::Accept, peer, target_name.clone(), cx))
                        .child(Icon::new(IconName::SettingsUserCheck).size(px(13.)))
                        .child(Label::new("Accept").size(11.).weight(500.))
                        .into_any_element(),
                )
            }
            Some(FriendStatus::PendingOutgoing) => Some(
                pill_icon(
                    "dm-profile-friend",
                    IconName::SettingsUserPlus,
                    "Friend request sent".into(),
                    gpui::white().opacity(0.45),
                    true,
                )
                .into_any_element(),
            ),
            Some(FriendStatus::Blocked) => None,
            None => {
                let target_name = name.clone();
                Some(
                    pill_icon("dm-profile-friend", IconName::SettingsUserPlus, "Add friend".into(), gpui::white().opacity(0.85), false)
                        .on_click(move |_: &ClickEvent, _, cx| actions::friends::act(FriendAction::Add, peer, target_name.clone(), cx))
                        .into_any_element(),
                )
            }
        };

        let more_bounds = self.more_bounds.clone();
        let now = now_unix_secs();
        let banner_fade = linear_gradient(
            180.,
            linear_color_stop(bg_dark.opacity(0.0), 0.25),
            linear_color_stop(bg_dark, 1.0),
        );

        let mut sections: Vec<AnyElement> = Vec::new();
        if let Some(stream) = stream {
            sections.push(stream);
        }
        if !activities.is_empty() {
            sections.push(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(activities.into_iter().map(|act| ActivityCard::new(act, now).flush()))
                    .into_any_element(),
            );
        }
        if let Some(privacy) = privacy {
            sections.push(privacy);
        }
        if let Some(mutual) = mutual_servers {
            sections.push(mutual);
        }
        let mut separated_sections: Vec<AnyElement> = Vec::new();
        for (idx, section) in sections.into_iter().enumerate() {
            if idx > 0 {
                separated_sections.push(div().h(px(1.)).bg(divider).into_any_element());
            }
            separated_sections.push(section);
        }
        let has_sections = !separated_sections.is_empty();

        div()
            .id(("dm-profile-sidebar", peer as u64))
            .flex()
            .flex_col()
            .w(px(PROFILE_SIDEBAR_WIDTH))
            .h_full()
            .border_l_1()
            .border_color(border)
            .bg(bg_dark)
            .child(
                ScrollArea::new(("dm-profile-scroll", peer as u64))
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            // Slim 72 px banner melting smoothly into the sidebar surface + floating action pill.
                            .child(
                                div()
                                    .relative()
                                    .flex_none()
                                    .h(px(72.))
                                    .bg(gradient)
                                    .child(div().absolute().inset_0().bg(banner_fade))
                                    .child(
                                        div()
                                            .absolute()
                                            .top_2p5()
                                            .right_3()
                                            .flex()
                                            .items_center()
                                            .gap_0p5()
                                            .rounded(radius_md)
                                            .border_1()
                                            .border_color(gpui::white().opacity(0.10))
                                            .bg(gpui::black().opacity(0.58))
                                            .p_0p5()
                                            .child(
                                                pill_icon("dm-profile-call", IconName::ShellPhone, call_tip, gpui::white().opacity(0.85), call_disabled)
                                                    .when(!call_disabled, |this| {
                                                        this.on_click(move |_: &ClickEvent, _, cx| actions::calls::start_call(peer, cx))
                                                    }),
                                            )
                                            .children(friend_btn)
                                            .child(
                                                pill_icon("dm-profile-more", IconName::HomeFriendMore, "More actions".into(), gpui::white().opacity(0.85), false)
                                                    .relative()
                                                    .child(more_bounds.probe())
                                                    .on_click(move |_: &ClickEvent, _, cx| {
                                                        cx.stop_propagation();
                                                        let r = more_bounds.get();
                                                        let at = point((r.right() - px(220.)).max(px(8.)), r.bottom() + px(6.));
                                                        open_user_menu(peer, at, None, cx);
                                                    }),
                                            ),
                                    ),
                            )
                            // Clean overlapping 64 px avatar.
                            .child(
                                div()
                                    .relative()
                                    .flex_none()
                                    .px_4()
                                    .mt(px(-34.))
                                    .flex()
                                    .items_end()
                                    .child(
                                        div()
                                            .id("dm-profile-avatar")
                                            .group("dm-profile-avatar")
                                            .p(px(3.))
                                            .rounded(avatar_radius + px(3.))
                                            .bg(bg_dark)
                                            .cursor_pointer()
                                            .tooltip(title_tooltip("View full profile"))
                                            .on_click(move |_: &ClickEvent, _, cx| open_profile(peer, None, ProfileTab::Profile, cx))
                                            .child(
                                                div()
                                                    .relative()
                                                    .size(px(64.))
                                                    .child(UserAvatar::new(peer, name.clone(), 64.))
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
                                                            .group_hover("dm-profile-avatar", |s| s.visible())
                                                            .child(Label::new("VIEW").size(9.).line_height(11.).weight(600.).tracking(0.06).color(gpui::white()))
                                                            .child(Label::new("PROFILE").size(9.).line_height(11.).weight(600.).tracking(0.06).color(gpui::white())),
                                                    )
                                                    .child(
                                                        div()
                                                            .absolute()
                                                            .bottom(px(-2.))
                                                            .right(px(-2.))
                                                            .child(StatusDot::new(dot_presence(presence), bg_dark).size(17.).ring_width(2.5)),
                                                    ),
                                            ),
                                    ),
                            )
                            // Identity block: clean display name + borderless custom status.
                            .child(
                                div()
                                    .flex_none()
                                    .px_4()
                                    .pt_2p5()
                                    .pb_3p5()
                                    .flex()
                                    .flex_col()
                                    .gap_2p5()
                                    .child(
                                        div()
                                            .id("dm-profile-name")
                                            .cursor_pointer()
                                            .on_click(move |_: &ClickEvent, _, cx| open_profile(peer, None, ProfileTab::Profile, cx))
                                            .child(
                                                Label::new(name.clone())
                                                    .font(FontRole::Display)
                                                    .size(17.)
                                                    .weight(600.)
                                                    .color(bright)
                                                    .truncate(),
                                            ),
                                    )
                                    .when_some(message, |this, message| {
                                        this.child(
                                            StatusMessageText::new(message)
                                                .font(FontRole::Sans)
                                                .size(13.)
                                                .line_height(13. * 1.4)
                                                .color(primary)
                                                .emoji_size(16.)
                                                .wrap(),
                                        )
                                    }),
                            )
                            // Hairline-separated sections: stream, flush activities, privacy, mutual servers.
                            .when(has_sections, |this| {
                                this.child(div().flex_none().mx_4().h(px(1.)).bg(divider)).child(
                                    div()
                                        .px_4()
                                        .py_3p5()
                                        .flex()
                                        .flex_col()
                                        .gap_3p5()
                                        .children(separated_sections),
                                )
                            }),
                    ),
            )
            // Quiet pinned bottom CTA.
            .child(
                div()
                    .flex_none()
                    .px_3p5()
                    .py_2p5()
                    .border_t_1()
                    .border_color(divider)
                    .bg(bg_dark)
                    .child(
                        div()
                            .id("dm-profile-view-full")
                            .flex()
                            .h_8()
                            .w_full()
                            .items_center()
                            .justify_center()
                            .gap_1p5()
                            .rounded(radius_md)
                            .text_color(secondary)
                            .cursor_pointer()
                            .hover(move |s| s.bg(surface_hover).text_color(bright))
                            .on_click(move |_: &ClickEvent, _, cx| open_profile(peer, None, ProfileTab::Profile, cx))
                            .child(Icon::new(IconName::SettingsUser).size(px(13.)))
                            .child(Label::new("View Full Profile").size(12.).weight(500.)),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_monogram_extracts_clean_initials() {
        assert_eq!(server_monogram("Decibell HQ"), "DH");
        assert_eq!(server_monogram("Rust"), "RU");
        assert_eq!(server_monogram("  a   b  c "), "AB");
        assert_eq!(server_monogram(""), "?");
    }

    #[gpui::test]
    fn visible_stream_of_peer_enforces_view_channel_permission(cx: &mut gpui::TestAppContext) {
        use decibell_model::live::voice::codecs::VideoCodec;
        use decibell_model::live::voice::streams::StreamInfo;
        use decibell_model::stores::community::{Channel, ChannelKind};

        let model = cx.update(|cx| Model::init(cx, None));
        let server = ServerId::from_central(1);
        let mk_channel = |id: &str, perms: u64| Channel {
            id: id.to_owned().into(),
            name: id.to_owned().into(),
            kind: ChannelKind::Voice,
            voice_bitrate_kbps: 0,
            voice_user_limit: 0,
            retention_days_text: 0,
            retention_days_image: 0,
            retention_days_video: 0,
            retention_days_document: 0,
            retention_days_audio: 0,
            my_permissions: perms,
            slowmode_seconds: 0,
            encrypted: false,
            permissions_synced: false,
            category_sync: false,
            topic: "".into(),
            forum_tags: vec![],
            default_auto_archive_minutes: 0,
            default_forum_sort: 0,
            require_forum_tag: false,
            last_message_id: 0,
        };
        let mk_stream = |owner: Uid| StreamInfo {
            stream_id: format!("{owner}_screen").into(),
            owner_uid: owner,
            owner_name: "peer".into(),
            has_audio: false,
            width: 1920,
            height: 1080,
            fps: 60,
            current_codec: VideoCodec::H264Hw,
            enforced_codec: VideoCodec::Unknown,
            watcher_count: 2,
            takeover_enabled: false,
            takeover_friends_only: false,
            annotations_enabled: true,
            annotations_friends_only: false,
            clippable: false,
            source_app: SharedString::default(),
        };

        cx.update(|cx| {
            let community = model.communities.update(cx, |c, cx| c.ensure(server, cx));
            community.channels.update(cx, |ch, cx| {
                ch.upsert(mk_channel("public-vc", perm::VIEW_CHANNEL | perm::CONNECT_VOICE), cx);
                ch.upsert(mk_channel("private-vc", 0), cx);
            });
            model.live.voice.streams.update(cx, |s, cx| {
                s.apply((server, "public-vc".into()), vec![mk_stream(10)], cx);
                s.apply((server, "private-vc".into()), vec![mk_stream(20)], cx);
                s.apply((server, "unlisted-vc".into()), vec![mk_stream(30)], cx);
            });
        });

        cx.update(|cx| {
            assert!(visible_stream_of_peer(10, cx).is_some(), "stream in visible channel is shown");
            assert!(visible_stream_of_peer(20, cx).is_none(), "stream in channel without VIEW_CHANNEL is hidden");
            assert!(visible_stream_of_peer(30, cx).is_none(), "stream in unknown/unlisted channel is hidden");
        });
    }
}
