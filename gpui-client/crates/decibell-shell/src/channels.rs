//! The server-mode sidebar (`features/channels/ServerChannelsSidebar.tsx`,
//! `features/voice/VoiceParticipantList.tsx`, `features/servers/ServerActionsDropdown.tsx`): the
//! community's header and menu, then one flat ordered list — uncategorized channels, then
//! category blocks (collapsible) — of text channels and voice channels with who is in them.
//!
//! Kept current by keyed events: a voice roster change in another community, a speaking flip of
//! someone not shown, a roster delta that changes no permission or nickname shown here: none
//! re-render it.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use decibell_common::{
    ActivityBadge, BoundsCell, PopupSide, UserAvatar, Watch, display_name, open_profile_beside_panel, open_user_menu,
};
use decibell_core::api;
use decibell_model::live::presence::UserActivity;
use decibell_model::live::voice::gain;
use decibell_model::live::voice::rosters::{VoiceRosterEvent, VoiceUserState};
use decibell_model::live::voice::speaking::{SoundboardPlayingChanged, SpeakingChanged, WhisperingChanged};
use decibell_model::live::voice::streams::StreamsChanged;
use decibell_model::live::voice::whisper::WhisperTargetChanged;
use decibell_model::stores::community::{Channel, ChannelKind, Community};
use decibell_model::stores::navigation::ActiveView;
use decibell_model::stores::notifications::{NotificationKey, NotificationLevel, NotificationSettingsEvent, unix_now_secs};
use decibell_model::stores::overlays::modal;
use decibell_model::stores::permissions::{Hierarchy, has_bits, perm};
use decibell_model::stores::read_state::ReadStateEvent;
use decibell_model::{ChannelId, Model, ServerId, Uid, actions, call::call_or_toast};
use decibell_ui::{
    ActiveTheme as _, ConfirmModal, ConfirmTone, ContextMenu, DismissEvent, FontRole, Icon, IconName, Label, MenuEntry,
    MenuItem, ScrollArea, ScrollHandle, title_tooltip,
};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, Bounds, ClickEvent, Context, DragMoveEvent, ElementId, Entity,
    ExternalPaths, Hsla, IntoElement, MouseButton, MouseDownEvent, Pixels, Point, Render, SharedString, Subscription,
    Task, Window, canvas, div, point, prelude::*, px,
};

use crate::ink::Ink;
use crate::notif_menu::{NotifMenuExpand, append_level_entries, append_mute_entries, mention_pill};
use crate::requests::{ShellRequests, SidebarMenu, create_channel};
use crate::sidebar::{ResizeDrag, resize_handle, sidebar_frame};
use crate::slots::{ChannelMenuTarget, ChannelReorder, channel_menu_extensions, channel_reorder};
use crate::user_panel::PanelHeight;

/// A voice member being dragged onto another voice channel (`memberDrag.ts`).
#[derive(Clone)]
pub struct MemberDrag {
    server: ServerId,
    from: ChannelId,
    uid: Uid,
    name: SharedString,
}

impl MemberDrag {
    /// `isTarget`: another voice channel of the same community.
    fn lands_on(&self, server: ServerId, channel: &str) -> bool {
        self.server == server && &*self.from != channel
    }
}

/// `canMoveMember`: never ourselves or the community's owner; MOVE_MEMBERS in the member's channel
/// unless we own the community; and the hierarchy (above them, or a peer whose highest role lets
/// its members manage each other). A row that fails this isn't draggable: a refused drag never
/// starts (the server checks again).
pub fn can_move_member(
    me: Uid,
    owner: Uid,
    uid: Uid,
    move_members_in_channel: bool,
    hierarchy: &decibell_model::stores::permissions::Hierarchy,
) -> bool {
    if me <= 0 || uid <= 0 || uid == me || uid == owner {
        return false;
    }
    if owner != me && !move_members_in_channel {
        return false;
    }
    hierarchy.can_manage(uid)
}

/// What the sidebar shows of the stores it doesn't redraw for wholesale.
#[derive(Default, PartialEq)]
struct Shown {
    /// The local user's permissions that gate entries here.
    manage_channels: bool,
    invite: bool,
    /// Nicknames of the people in the voice lists.
    nicknames: Vec<(Uid, SharedString)>,
    /// The people in the voice lists the hierarchy lets us move (a role change redraws).
    manageable: Vec<Uid>,
}

/// Per-member animation tracking in voice channel lists: join entrance, FLIP stream-reorder glide,
/// and smooth frequency dim/undim transitions.
#[derive(Clone)]
struct VoiceMemberAnim {
    join_seq: u64,
    float_seq: u64,
    float_from_y: f32,
    float_glow: bool,
    freq_seq: u64,
    freq_from_dim: bool,
    other_freq: bool,
    index: usize,
    live: bool,
    username: SharedString,
    name: SharedString,
}

/// Snapshot of a member who just left a voice channel, held briefly so their row fades and collapses out.
#[derive(Clone)]
struct LeavingVoiceMember {
    channel: ChannelId,
    uid: Uid,
    username: SharedString,
    name: SharedString,
    index: usize,
    seq: u64,
    started: Instant,
}

/// Duration of the voice-member leave animation in the channel sidebar.
const LEAVE_DURATION: Duration = Duration::from_millis(260);

pub struct ChannelSidebar {
    model: Model,
    nav: (ActiveView, Option<ServerId>, Option<ChannelId>, Option<ChannelId>),
    collapsed: HashSet<ChannelId>,
    server_menu: bool,
    context_menu: Option<(Point<Pixels>, ChannelMenuTarget)>,
    thread_menu: Option<(Point<Pixels>, ServerId, ChannelId)>,
    menu_expand: NotifMenuExpand,
    delete: Option<(ChannelId, SharedString, bool)>,
    delete_thread: Option<(ServerId, ChannelId, SharedString)>,
    shown: Shown,
    /// People drawn in the voice lists (keyed events filter on them).
    people: HashSet<Uid>,
    /// Whose speaking ring this sidebar draws: the connected channel's participants.
    speakers: HashSet<Uid>,
    /// Last community whose voice rosters were seeded (switching servers seeds without animating).
    voice_roster_server: Option<ServerId>,
    /// Present `(channel, uid)` -> join & stream-float animation tracking.
    voice_members: HashMap<(ChannelId, Uid), VoiceMemberAnim>,
    /// Recently departed voice channel members animating out in place.
    leaving_voice_members: Vec<LeavingVoiceMember>,
    /// One-shot cleanup timer that removes finished leaving ghosts and repaints.
    leave_cleanup: Option<Task<()>>,
    join_seq: u64,
    scroll: ScrollHandle,
    header_bounds: BoundsCell,
    sidebar_bounds: BoundsCell,
    list_bounds: BoundsCell,
    /// Window bounds of text channels eligible for file drag-and-drop (updated each render).
    file_drop_bounds: Rc<RefCell<HashMap<ChannelId, Bounds<Pixels>>>>,
    panel: Entity<PanelHeight>,
    resize: ResizeDrag,
    /// The active community's own subscriptions (replaced when it changes).
    community: Option<(ServerId, Vec<Subscription>)>,
    /// Drag to reorder, when a feature registered it (`slots::ChannelReorder`).
    reorder: Option<Rc<dyn ChannelReorder>>,
    /// A voice member is being dragged (the channels it may land on pulse): set as the drag
    /// starts, cleared when its ghost goes (a drop anywhere, or a release over nothing).
    member_drag: Option<MemberDrag>,
    /// Short delay before opening a streaming voice member's profile popup on single-click so a
    /// double-click isn't swallowed by the popup's backdrop and instead joins + watches the stream.
    pending_voice_profile: Option<Task<()>>,
    /// 1-second refresh timer, active only while at least one visible voice channel on the active
    /// server has members (zero wakeups at rest).
    voice_timer_tick: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    _watch: Watch,
}

impl ChannelSidebar {
    pub fn new(panel: Entity<PanelHeight>, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let voice = model.live.voice.clone();
        let mut watch = Watch::new();
        watch
            .store_if(&model.nav, cx, |this, nav, _| {
                let next = (nav.active_view, nav.active_server, nav.active_channel.clone(), nav.active_thread.clone());
                std::mem::replace(&mut this.nav, next.clone()) != next
            })
            .store(&model.communities, cx)
            .store(&model.servers, cx)
            .store(&model.settings, cx)
            .store(&model.chat.drag, cx)
            .store(&panel, cx)
            .store_if(&model.layout, cx, |this, layout, _| this.resize.width_changed(layout.prefs().sidebar_width as f32))
            .store(&voice.session, cx)
            .store(&voice.participants, cx)
            .event(&voice.rosters, cx, |this, e: &VoiceRosterEvent| {
                let VoiceRosterEvent::Changed(keys) = e;
                keys.iter().any(|(server, _)| Some(*server) == this.nav.1)
            })
            .event(&voice.streams, cx, |this, e: &StreamsChanged| {
                e.key.as_ref().is_some_and(|(server, _)| Some(*server) == this.nav.1)
            })
            .event(&voice.speaking, cx, |this, e: &SpeakingChanged| this.speakers.contains(&e.uid))
            .event(&voice.speaking, cx, |this, e: &SoundboardPlayingChanged| this.speakers.contains(&e.uid))
            .event(&voice.speaking, cx, |this, e: &WhisperingChanged| this.speakers.contains(&e.uid))
            .event(&voice.whisper_list, cx, |this, e: &WhisperTargetChanged| this.speakers.contains(&e.uid))
            .event(&model.read_state, cx, |this, e: &ReadStateEvent| match e {
                ReadStateEvent::ChannelChanged(s, _) | ReadStateEvent::ServerChanged(s) => Some(*s) == this.nav.1,
                ReadStateEvent::Reset => true,
            })
            .event(&model.notifications, cx, |this, e: &NotificationSettingsEvent| match e {
                NotificationSettingsEvent::Loaded => true,
                NotificationSettingsEvent::Changed(NotificationKey::Global) => true,
                NotificationSettingsEvent::Changed(NotificationKey::Server(s))
                | NotificationSettingsEvent::Changed(NotificationKey::Channel(s, _)) => Some(*s) == this.nav.1,
                NotificationSettingsEvent::Changed(NotificationKey::Dm(_)) => false,
            })
            .people(cx, |this, uid| this.people.contains(&uid));
        let nav = model.nav.read(cx);
        let nav = (nav.active_view, nav.active_server, nav.active_channel.clone(), nav.active_thread.clone());
        let width = model.layout.read(cx).prefs().sidebar_width as f32;
        let reorder = channel_reorder(cx);
        let mut subscriptions = Vec::new();
        if let Some(reorder) = &reorder {
            let weak = cx.weak_entity();
            subscriptions.push(reorder.subscribe(
                Box::new(move |cx| {
                    let _ = weak.update(cx, |_, cx| cx.notify());
                }),
                cx,
            ));
        }
        // A menu asked for from outside (the screens): taken now and whenever one is asked for.
        let requests = ShellRequests::entity(cx);
        subscriptions.push(cx.observe(&requests, |this: &mut Self, requests, cx| this.take_menu_request(&requests, cx)));
        let mut this = Self {
            model,
            nav,
            collapsed: HashSet::new(),
            server_menu: false,
            context_menu: None,
            thread_menu: None,
            menu_expand: NotifMenuExpand::default(),
            delete: None,
            delete_thread: None,
            shown: Shown::default(),
            people: HashSet::new(),
            speakers: HashSet::new(),
            voice_roster_server: None,
            voice_members: HashMap::new(),
            leaving_voice_members: Vec::new(),
            leave_cleanup: None,
            join_seq: 0,
            scroll: ScrollHandle::new(),
            header_bounds: BoundsCell::new(),
            sidebar_bounds: BoundsCell::new(),
            list_bounds: BoundsCell::new(),
            file_drop_bounds: Rc::default(),
            panel,
            resize: ResizeDrag::new(width),
            community: None,
            reorder,
            member_drag: None,
            pending_voice_profile: None,
            voice_timer_tick: None,
            _subscriptions: subscriptions,
            _watch: watch,
        };
        this.take_menu_request(&requests, cx);
        this
    }

    fn take_menu_request(&mut self, requests: &Entity<ShellRequests>, cx: &mut Context<Self>) {
        let Some(menu) = requests.update(cx, |r, _| r.sidebar_menu.take()) else { return };
        match menu {
            SidebarMenu::Server => {
                self.server_menu = true;
                self.context_menu = None;
            }
            SidebarMenu::Channel(at, target) => self.context_menu = Some((at, target)),
        }
        cx.notify();
    }

    /// Follow the active community's own entities (its channels, meta, roster) while it is shown.
    fn follow(&mut self, community: Option<&Community>, cx: &mut Context<Self>) {
        let id = community.map(|c| c.id);
        if self.community.as_ref().map(|(id, _)| *id) == id {
            return;
        }
        self.community = community.map(|c| {
            let subscriptions = vec![
                cx.observe(&c.channels, |_, _, cx| cx.notify()),
                cx.observe(&c.threads, |_, _, cx| cx.notify()),
                cx.observe(&c.clips, |_, _, cx| cx.notify()),
                // The owner and the roles decide who can be moved: the shown state follows.
                cx.observe(&c.meta, |this, _, cx| {
                    this.shown = this.compute_shown(cx);
                    cx.notify()
                }),
                cx.observe(&c.roles, |this, _, cx| {
                    this.shown = this.compute_shown(cx);
                    cx.notify()
                }),
                // Every presence flip of every member: redraw only when a permission or a
                // nickname shown here moved.
                cx.observe(&c.roster, |this, _, cx| {
                    let shown = this.compute_shown(cx);
                    if shown != this.shown {
                        this.shown = shown;
                        cx.notify();
                    }
                }),
            ];
            (c.id, subscriptions)
        });
        self.shown = self.compute_shown(cx);
    }

    fn compute_shown(&self, cx: &App) -> Shown {
        let Some(server) = self.nav.1 else { return Shown::default() };
        let model = &self.model;
        let mut nicknames: Vec<(Uid, SharedString)> = Vec::new();
        let mut manageable: Vec<Uid> = Vec::new();
        if let Some(community) = model.community(server, cx) {
            let roster = community.roster.read(cx);
            let me = model.auth.read(cx).uid;
            let owner = community.meta.read(cx).owner;
            let roles = community.roles.read(cx);
            let hierarchy = Hierarchy::new(me, owner, roles.list(), Some(roster.members()));
            for uid in &self.people {
                if let Some(nick) = roster.nickname(*uid) {
                    nicknames.push((*uid, nick.clone()));
                }
                if can_move_member(me, owner, *uid, true, &hierarchy) {
                    manageable.push(*uid);
                }
            }
        }
        nicknames.sort();
        manageable.sort();
        Shown {
            manage_channels: model.has_permission(server, perm::MANAGE_CHANNELS, cx),
            invite: model.has_permission(server, perm::CREATE_INVITE, cx)
                || model.has_permission(server, perm::MANAGE_INVITES, cx),
            nicknames,
            manageable,
        }
    }

    fn toggle_category(&mut self, id: ChannelId, cx: &mut Context<Self>) {
        if !self.collapsed.remove(&id) {
            self.collapsed.insert(id);
        }
        cx.notify();
    }

    fn open_context_menu(&mut self, at: Point<Pixels>, target: ChannelMenuTarget, cx: &mut Context<Self>) {
        self.context_menu = Some((at, target));
        self.thread_menu = None;
        self.server_menu = false;
        self.menu_expand = NotifMenuExpand::default();
        cx.notify();
    }

    fn open_thread_menu(&mut self, at: Point<Pixels>, server: ServerId, thread_id: ChannelId, cx: &mut Context<Self>) {
        self.thread_menu = Some((at, server, thread_id));
        self.context_menu = None;
        self.server_menu = false;
        self.menu_expand = NotifMenuExpand::default();
        cx.notify();
    }

    fn has_active_voice_timer(&self, cx: &App) -> bool {
        let Some(server) = self.nav.1 else { return false };
        if self.nav.0 != ActiveView::Server && self.nav.0 != ActiveView::Voice {
            return false;
        }
        let Some(community) = self.model.community(server, cx) else { return false };
        let rosters = self.model.live.voice.rosters.read(cx);
        community.channels.read(cx).list().iter().any(|c| {
            c.kind == ChannelKind::Voice
                && rosters.channel(&(server, c.id.clone())).is_some_and(|v| !v.roster.is_empty() && v.active_since.is_some())
        })
    }

    /// Run a 1-second tick only while at least one visible voice channel has an active timer.
    fn sync_voice_timer(&mut self, active: bool, cx: &mut Context<Self>) {
        if !active {
            self.voice_timer_tick = None;
            return;
        }
        if self.voice_timer_tick.is_some() {
            return;
        }
        self.voice_timer_tick = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let keep = this
                    .update(cx, |this, cx| {
                        let still_active = this.has_active_voice_timer(cx);
                        if still_active {
                            cx.notify();
                        } else {
                            this.voice_timer_tick = None;
                        }
                        still_active
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
    }

    fn close_menus(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() | self.thread_menu.take().is_some() | std::mem::take(&mut self.server_menu) {
            self.menu_expand = NotifMenuExpand::default();
            cx.notify();
        }
    }
}

/// `list-row` metrics of the channel list (`--list-row-pad-y: 7px; --list-row-pad-x: 10px;
/// --list-row-gap: 8px`) at the list density.
fn channel_row(id: impl Into<gpui::ElementId>, scale: f32, t: &Ink) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .relative()
        .flex()
        .w_full()
        .items_center()
        .py(px(7. * scale))
        .px(px(10. * scale))
        .gap(px(8. * scale))
        .rounded(t.radius_sm)
        .cursor_pointer()
}

/// The `.channel-icon` slot: a square of 1.45 em of the row's text size, the `#` set at that
/// size (weight 500, line-height 1), the speaker at 0.82 em of it.
fn channel_icon(text_size: f32, color: Hsla, kind: ChannelKind) -> AnyElement {
    let slot = (text_size * 1.45).round();
    let inner = match kind {
        ChannelKind::Voice => Icon::new(IconName::SettingsSpeaker).size(px(slot * 0.82)).color(color).into_any_element(),
        ChannelKind::Forum => Icon::new(IconName::ChatForum).size(px(slot * 0.84)).color(color).into_any_element(),
        _ => Label::new("#").font(FontRole::Channel).size(slot).line_height(slot).weight(500.).color(color).into_any_element(),
    };
    div().flex().flex_none().size(px(slot)).items_center().justify_center().child(inner).into_any_element()
}

/// A participant's badges: LIVE, muted by us, server mute / deafen / no speak, deafened / muted,
/// and their current activity icon at the right end.
fn participant_badges(
    uid: Uid,
    live: bool,
    local_mute: bool,
    state: VoiceUserState,
    activity: Option<UserActivity>,
    t: &Ink,
) -> impl IntoElement + use<> {
    let server_badge = (state.server_muted || state.server_deafened || state.suppressed).then(|| {
        let (text, title, color) = if state.server_deafened {
            ("SRV DEAF", "Server deafened by a moderator", t.color_error)
        } else if !state.server_muted && state.suppressed {
            ("NO SPEAK", "Can't speak in this channel", t.color_warning)
        } else {
            ("SRV MUTE", "Server muted by a moderator", t.color_error)
        };
        div()
            .id(title)
            .flex()
            .flex_none()
            .h(px(16.))
            .items_center()
            .rounded(t.radius_sm)
            .border_1()
            .border_color(color.opacity(0.28))
            .bg(color.opacity(0.10))
            .px(px(5.))
            .tooltip(title_tooltip(title))
            .child(
                Label::new(text)
                    .font(FontRole::Meta)
                    .size(9.)
                    .line_height(9.)
                    .weight(600.)
                    .tracking(0.05)
                    .color(color)
                    .nowrap(),
            )
    });
    div()
        .ml_auto()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .when(local_mute, |this| {
            this.child(
                div()
                    .id("muted-by-you")
                    .tooltip(title_tooltip("Muted by you"))
                    .child(Icon::new(IconName::VoiceLocalMute).size(px(13.5)).color(t.color_accent)),
            )
        })
        .children(server_badge)
        .when(state.muted || state.deafened, |this| {
            this.child(Icon::new(IconName::VoiceMute).size(px(13.5)).color(t.color_error))
        })
        .when(state.deafened, |this| {
            this.child(Icon::new(IconName::VoiceDeafen).size(px(13.5)).color(t.color_error))
        })
        .when(live, |this| {
            this.child(
                div()
                    .id(("voice-live", uid as u64))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(3.5))
                    .h(px(15.))
                    .rounded(t.radius_sm)
                    .bg(t.color_live)
                    .px(px(4.5))
                    .tooltip(title_tooltip("Streaming live — double-click to watch"))
                    .child(div().size(px(4.5)).flex_none().rounded_full().bg(gpui::white()))
                    .child(
                        Label::new("LIVE")
                            .font(FontRole::Meta)
                            .size(9.)
                            .line_height(9.)
                            .weight(700.)
                            .tracking(0.06)
                            .color(gpui::white()),
                    ),
            )
        })
        .when_some(activity, |this, act| {
            this.child(ActivityBadge::new(("voice-act", uid as u64), act).show_app_icon().size(18.).glyph_size(15.))
        })
}

/// A member dropped on a voice channel's row or list: moved there (`memberDropHandlers.onDrop`).
fn member_drop(server: ServerId, target: ChannelId) -> impl Fn(&MemberDrag, &mut Window, &mut App) + 'static {
    move |drag: &MemberDrag, _, cx| {
        log::info!("[memberDrag] {} dropped on {target} (from {})", drag.uid, drag.from);
        if drag.lands_on(server, &target) {
            actions::voice::drag_move_member(server, drag.uid, target.clone(), cx);
        }
    }
}

/// Contained breathing drop-target highlight for channel rows (both voice-member drags and file
/// drags): a crisp 1 px border, a breathing 2 px left accent rail, a subtle left-to-right ambient
/// sheen, and an inset-only glow so neighboring channel labels stay sharp and readable.
fn drop_pulse(id: impl Into<ElementId>, accent: Hsla, radius: Pixels) -> impl IntoElement {
    use gpui::{Animation, AnimationExt as _, linear_color_stop, linear_gradient};
    div()
        .absolute()
        .inset_0()
        .rounded(radius)
        .border_1()
        .border_color(accent.opacity(0.55))
        .bg(linear_gradient(
            90.,
            linear_color_stop(accent.opacity(0.16), 0.),
            linear_color_stop(accent.opacity(0.02), 1.),
        ))
        .shadow(vec![gpui::BoxShadow {
            color: accent.opacity(0.22),
            offset: point(px(0.), px(0.)),
            blur_radius: px(6.),
            spread_radius: px(0.),
            inset: true,
        }])
        .child(
            div()
                .absolute()
                .left_0()
                .top(px(5.))
                .bottom(px(5.))
                .w(px(2.))
                .rounded_full()
                .bg(accent),
        )
        .with_animation(
            id,
            Animation::new(std::time::Duration::from_millis(1800)).repeat(),
            |el, delta| {
                // Smooth breath 0.42 → 1.0 → 0.42 without washing out the label.
                let half = if delta < 0.5 { delta * 2. } else { (1. - delta) * 2. };
                el.opacity(0.42 + 0.58 * decibell_ui::motion::EASE_IN_OUT.y(half as f64) as f32)
            },
        )
}

/// What the drag of a voice member shows under the pointer: a lifted copy of their row entry.
struct DragGhost {
    uid: Uid,
    username: SharedString,
    name: SharedString,
    is_speaking: bool,
    is_soundboard: bool,
    is_whispering: bool,
    live: bool,
    local_mute: bool,
    state: VoiceUserState,
    activity: Option<UserActivity>,
    width: Pixels,
}

impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = crate::ink::base(cx);
        let text_member = cx.theme().scaled.text_member;
        let border = decibell_ui::motion::mix(t.color_border, t.color_text_bright, 0.14);
        let ghost_ring = if self.is_whispering {
            Some(t.color_whisper)
        } else if self.is_soundboard {
            Some(t.color_soundboard)
        } else if self.is_speaking {
            Some(t.color_success)
        } else {
            None
        };
        div()
            .w(self.width)
            .flex()
            .items_center()
            .gap(px(7.))
            .rounded(t.radius_sm)
            .bg(t.color_bg_secondary)
            .border_1()
            .border_color(border)
            .px(px(5.))
            .py(px(2.5))
            .opacity(0.95)
            .shadow(cx.theme().shadow_float.clone())
            .child(
                div()
                    .flex_none()
                    .rounded(cx.theme().avatar_radius(px(20.)))
                    .when_some(ghost_ring, |this, ring_col| {
                        this.shadow(vec![
                            gpui::BoxShadow {
                                color: ring_col,
                                offset: point(px(0.), px(0.)),
                                blur_radius: px(0.),
                                spread_radius: px(2.),
                                inset: false,
                            },
                            gpui::BoxShadow {
                                color: ring_col,
                                offset: point(px(0.), px(0.)),
                                blur_radius: px(3.),
                                spread_radius: px(0.),
                                inset: false,
                            },
                        ])
                    })
                    .child(UserAvatar::new(self.uid, self.username.clone(), 20.)),
            )
            .child(
                div()
                    .min_w_0()
                    .text_color(ghost_ring.unwrap_or(t.color_text_primary))
                    .child(Label::new(self.name.clone()).font(FontRole::Channel).size(text_member + 0.25).truncate()),
            )
            .child(participant_badges(
                self.uid,
                self.live,
                self.local_mute,
                self.state,
                self.activity.clone(),
                &t,
            ))
    }
}

impl Render for ChannelSidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.clone();
        let t = crate::ink::base(cx);
        let (scale, text_channel, text_member, text_section, text_title, text_micro) = {
            let s = &cx.theme().scaled;
            (s.list_row_avatar_scale, s.text_channel, s.text_member, s.text_section, s.text_title, s.text_micro)
        };
        let (emphasis, tracking_title, tracking_section) = {
            let p = cx.theme().palette;
            (p.font_weight_emphasis, p.tracking_title, p.tracking_section)
        };
        let (view, server, active_channel, active_thread) = self.nav.clone();
        let community = server.and_then(|id| model.community(id, cx));
        self.follow(community.as_ref(), cx);
        let me = model.auth.read(cx).uid;

        let server_name: SharedString = server
            .and_then(|id| {
                community
                    .as_ref()
                    .map(|c| c.meta.read(cx).name.clone())
                    .filter(|n| !n.is_empty())
                    .or_else(|| model.servers.read(cx).get(id).map(|s| s.name.clone()))
            })
            .unwrap_or_else(|| "Server".into());
        // The renderer's test (`servers.some(s => s.id === activeServerId)`) is against the
        // memberships, so a joined community always reads "Public". Mirrored.
        let public = server.is_some_and(|id| model.servers.read(cx).get(id).is_some());

        let channels: Vec<Channel> = community.as_ref().map(|c| c.channels.read(cx).list().to_vec()).unwrap_or_default();
        // The channel a delete confirmation asks about went (deleted by someone else, hidden, or the
        // view left its community): there is nothing left to ask about.
        if self.delete.as_ref().is_some_and(|(id, ..)| !channels.iter().any(|c| c.id == *id)) {
            self.delete = None;
        }
        let context_menu = self
            .context_menu
            .clone()
            .map(|(at, target)| channel_context_menu(at, target, &channels, self.shown.manage_channels, self.menu_expand, cx));
        let mut wanted: Vec<(ServerId, Uid)> = Vec::new();
        // Drag to reorder: rows are draggable for MANAGE_CHANNELS holders (`onListDragStart`).
        let reorder = self.reorder.clone().filter(|_| self.shown.manage_channels && server.is_some());
        if let (Some(reorder), Some(server)) = (&reorder, server) {
            reorder.begin(server, cx);
        }
        let list_scroll = self.scroll.clone();
        // A press that ended a drag is no click.
        let swallowed = {
            let reorder = reorder.clone();
            Rc::new(move |cx: &App| reorder.as_ref().is_some_and(|r| r.swallow_click(cx)))
        };
        let (file_drag_active, file_drag_hovered) = {
            let drag = model.chat.drag.read(cx);
            let hovered = drag
                .hovered
                .as_deref()
                .and_then(|k| k.strip_prefix("channel:"))
                .map(|id| SharedString::from(id.to_string()));
            (drag.active, hovered)
        };
        if file_drag_active && !cx.has_active_drag() {
            let drag = model.chat.drag.clone();
            window.defer(cx, move |_, cx| {
                drag.update(cx, |drag, cx| drag.set_active(false, cx));
            });
        }
        let cxr: &Context<Self> = cx;
        let is_owner = server.is_some_and(|id| model.is_owner(id, cx));
        let manage_channels = self.shown.manage_channels;
        let row_manageable = |c: &Channel| {
            manage_channels
                || (c.my_permissions != 0
                    && (has_bits(c.my_permissions, perm::MANAGE_CHANNELS) || has_bits(c.my_permissions, perm::MANAGE_ROLES)))
        };

        // Voice: the connected channel (only when it is in this community), the rosters, the
        // participants, speaking, streams, local mutes.
        let voice = model.live.voice.clone();
        let connected: Option<ChannelId> = voice
            .session
            .read(cx)
            .connected()
            .filter(|(s, _)| Some(*s) == server)
            .map(|(_, c)| c);
        let rosters = voice.rosters.read(cx);
        let streams = voice.streams.read(cx);
        let speaking = voice.speaking.read(cx);
        let settings = model.settings.read(cx).get().clone();
        let participants = voice.participants.read(cx).list().to_vec();
        let can_move_in = |channel: &str| server.is_some_and(|s| is_owner || model.channel_permission(s, channel, perm::MOVE_MEMBERS, cx));
        // `canMoveMember`'s hierarchy, once per render (the roster, the roles and the owner are
        // observed: `Shown::manageable`).
        let owner = community.as_ref().map_or(0, |c| c.meta.read(cx).owner);
        let roles = community.as_ref().map(|c| c.roles.read(cx).list().to_vec()).unwrap_or_default();
        let roster = community.as_ref().map(|c| c.roster.clone());
        let roster = roster.as_ref().map(|r| r.read(cx));
        let hierarchy = Hierarchy::new(me, owner, &roles, roster.map(|r| r.members()));
        let member_drag = self.member_drag.clone();
        crate::probes::flag("member-drag", member_drag.is_some());
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let timed_out = roster
            .as_ref()
            .and_then(|r| r.member(me))
            .is_some_and(|m| m.timed_out_until > now_secs);
        self.file_drop_bounds.borrow_mut().clear();
        let file_drop_bounds = self.file_drop_bounds.clone();
        let sidebar = cx.weak_entity();

        let mut people = HashSet::new();
        let mut speakers = HashSet::new();
        let now = Instant::now();
        if self.voice_roster_server != server {
            self.voice_members.clear();
            self.leaving_voice_members.clear();
            self.leave_cleanup = None;
            self.voice_roster_server = None;
        }
        let animate_joins = self.voice_roster_server == server && server.is_some();
        let prev_voice_members = std::mem::take(&mut self.voice_members);
        let mut next_voice_members: HashMap<(ChannelId, Uid), VoiceMemberAnim> = HashMap::new();
        let mut leaving_members = std::mem::take(&mut self.leaving_voice_members);
        leaving_members.retain(|m| now.duration_since(m.started) < LEAVE_DURATION + Duration::from_millis(16));
        let mut added_leaving = false;
        let mut join_seq = self.join_seq;
        let reduce_motion = cx.reduce_motion();
        if reduce_motion {
            leaving_members.clear();
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        let timer_now = cx.background_executor().now();
        let mut any_voice_timer = false;
        let my_frequency = voice.session.read(cx).frequency;

        let mut voice_row = |c: &Channel, rows: &mut Vec<AnyElement>| {
            let cx = cxr;
            let Some(server) = server else { return };
            let is_connected = connected.as_deref() == Some(&*c.id);
            let active_voice = is_connected && view == ActiveView::Voice;

            // Who is in it: the live participants when we are, else the community's roster.
            let mut list: Vec<(Uid, SharedString, VoiceUserState)> = if is_connected {
                participants
                    .iter()
                    .map(|p| {
                        let state = if p.uid == me {
                            let s = voice.session.read(cx);
                            VoiceUserState { muted: s.muted, deafened: s.deafened, frequency: s.frequency, ..p.state }
                        } else {
                            p.state
                        };
                        (p.uid, p.name.clone(), state)
                    })
                    .collect()
            } else {
                let key = (server, c.id.clone());
                match rosters.channel(&key) {
                    Some(roster) => roster.roster.iter().map(|uid| (*uid, SharedString::default(), roster.state(*uid))).collect(),
                    None => Vec::new(),
                }
            };
            let user_count = list.len();
            let user_limit = c.voice_user_limit;
            let is_full = user_limit > 0 && user_count >= user_limit as usize;
            let can_bypass_limit = is_owner || has_bits(c.my_permissions, perm::MOVE_MEMBERS);
            let blocked_full = is_full && !is_connected && !can_bypass_limit;
            let timer_text = if user_count > 0 {
                rosters
                    .channel(&(server, c.id.clone()))
                    .and_then(|v| v.active_since)
                    .map(|since| {
                        any_voice_timer = true;
                        format_voice_timer(timer_now.saturating_duration_since(since))
                    })
            } else {
                None
            };
            let has_trailing = timer_text.is_some() || user_limit > 0;

            let (bg, fg, icon, weight) = if active_voice {
                (Some(t.color_surface_active), t.color_text_bright, t.color_accent, 600.)
            } else if is_connected {
                (None, t.color_success, t.color_success, 600.)
            } else if blocked_full {
                (None, t.color_text_muted, t.color_text_muted, 400.)
            } else {
                (None, t.color_text_secondary, t.color_text_muted, 400.)
            };
            let channel_id = c.id.clone();
            let manageable = row_manageable(c);
            let group: SharedString = format!("voice-row-{}", c.id).into();
            let drop_target = c.id.clone();
            // A member dragged from another channel could land here: contained pulse + crisp label.
            let drop_open = member_drag.as_ref().is_some_and(|d| d.lands_on(server, &c.id));
            let (bg, fg, icon) = if drop_open {
                (Some(t.color_accent_soft.opacity(0.14)), t.color_text_primary, t.color_accent)
            } else {
                (bg, fg, icon)
            };
            let row = channel_row(gpui::ElementId::Name(c.id.clone()), scale, &t)
                .group(group.clone())
                .when(blocked_full && !drop_open, |this| this.cursor_not_allowed())
                .when_some(bg, |this, bg| this.bg(bg))
                .when(bg.is_none(), |this| this.hover(|s| s.bg(t.color_surface_hover)))
                .when(active_voice, |this| {
                    this.child(div().absolute().left_0().top(px(4.)).bottom(px(4.)).w(px(2.)).rounded(px(1.)).bg(t.color_accent))
                })
                .when(drop_open, |this| {
                    this.child(drop_pulse(ElementId::Name(format!("voice-drop-pulse-{}", c.id).into()), t.color_accent, t.radius_sm))
                })
                .children(crate::probes::probe(format!("voice:{}", c.id)))
                .when_some(reorder.clone(), |this, reorder| {
                    let (id, list) = (channel_id.clone(), list_scroll.clone());
                    this.children(reorder.row_extras(&c.id, cx)).on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, _, cx| {
                        reorder.press(server, id.clone(), e.position, &list, cx)
                    })
                })
                .on_click({
                    let id = channel_id.clone();
                    let swallowed = swallowed.clone();
                    move |_: &ClickEvent, _, cx| {
                        if !swallowed(cx) {
                            actions::voice::click_voice_channel(server, id.clone(), cx)
                        }
                    }
                })
                .on_mouse_down(MouseButton::Right, cx.listener({
                    let id = channel_id.clone();
                    move |this, e: &MouseDownEvent, _, cx| {
                        if this.shown.manage_channels {
                            cx.stop_propagation();
                            this.open_context_menu(e.position, ChannelMenuTarget::Channel { server, channel: id.clone() }, cx);
                        }
                    }
                }))
                // A voice member dragged here moves them (MOVE_MEMBERS in their channel; the
                // server checks the rest and refuses through `mod_action_responded`).
                .drag_over::<MemberDrag>({
                    let target = drop_target.clone();
                    let (accent, on_accent) = (t.color_accent, t.color_on_accent);
                    move |style, drag: &MemberDrag, _, _| {
                        if drag.lands_on(server, &target) { style.bg(accent).text_color(on_accent) } else { style }
                    }
                })
                .on_drop::<MemberDrag>(member_drop(server, drop_target.clone()))
                .child(channel_icon(text_channel, icon, ChannelKind::Voice))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(fg)
                        .when(!active_voice && !is_connected && !drop_open && !blocked_full, |this| {
                            let primary = t.color_text_primary;
                            this.group_hover(group.clone(), move |s| s.text_color(primary))
                        })
                        .child(
                            Label::new(c.name.clone()).font(FontRole::Channel).size(text_channel).weight(weight).truncate(),
                        ),
                )
                .when(has_trailing, |this| {
                    this.child(
                        div()
                            .ml_auto()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .when(manageable, |this| this.child(settings_gear_inline(&group, channel_id.clone(), &t)))
                            .when_some(timer_text, |this, timer| {
                                this.child(voice_timer_label(&c.id, timer, is_connected, &t))
                            })
                            .when(user_limit > 0, |this| {
                                this.child(voice_limit_badge(&c.id, user_count, user_limit, is_full, can_bypass_limit, &t))
                            }),
                    )
                })
                .when(!has_trailing && manageable, |this| this.child(settings_gear(&group, channel_id.clone(), &t)));
            rows.push(row.into_any_element());

            // Float streaming users to the top of the voice channel list while preserving relative order.
            list.sort_by_key(|(uid, _, _)| !streams.of_user(*uid).is_some_and(|l| l.server == server && l.channel == c.id));
            // Drop leaving ghosts for anyone who rejoined this channel, and record newly departed members.
            let current_uids: HashSet<Uid> = list.iter().map(|(uid, _, _)| *uid).collect();
            leaving_members.retain(|m| m.channel != c.id || !current_uids.contains(&m.uid));
            if animate_joins && !reduce_motion {
                for ((ch, uid), prev) in &prev_voice_members {
                    if ch == &c.id
                        && !current_uids.contains(uid)
                        && !leaving_members.iter().any(|m| m.channel == c.id && m.uid == *uid)
                    {
                        join_seq += 1;
                        leaving_members.push(LeavingVoiceMember {
                            channel: c.id.clone(),
                            uid: *uid,
                            username: prev.username.clone(),
                            name: prev.name.clone(),
                            index: prev.index,
                            seq: join_seq,
                            started: now,
                        });
                        added_leaving = true;
                    }
                }
            }
            let mut leaving_here: Vec<LeavingVoiceMember> =
                leaving_members.iter().filter(|m| m.channel == c.id).cloned().collect();
            leaving_here.sort_by_key(|m| m.index);
            if list.is_empty() && leaving_here.is_empty() {
                return;
            }
            // Only FLIP-glide rows when the channel's member set is unchanged (reordering due to
            // stream start/stop), so joining/leaving rows don't double-offset against height expansion.
            let prev_count = prev_voice_members.keys().filter(|(ch, _)| ch == &c.id).count();
            let same_members = animate_joins
                && prev_count == list.len()
                && list.iter().all(|(uid, _, _)| prev_voice_members.contains_key(&(c.id.clone(), *uid)));
            let movable = can_move_in(&c.id);
            let only_leaving = list.is_empty();
            let mut items = Vec::with_capacity(list.len() + leaving_here.len());
            let whisper_list = voice.whisper_list.read(cx);
            for (index, (uid, fallback, state)) in list.into_iter().enumerate() {
                people.insert(uid);
                let is_speaking = is_connected && speaking.is_speaking(uid);
                let is_soundboard = is_connected && speaking.is_soundboard(uid);
                let is_whispering = is_connected && speaking.is_whispering(uid);
                let is_whisper_target = is_connected && uid != me && whisper_list.contains(uid);
                let member_ring = if is_whispering {
                    Some(t.color_whisper)
                } else if is_soundboard {
                    Some(t.color_soundboard)
                } else if is_speaking {
                    Some(t.color_success)
                } else {
                    None
                };
                if is_connected {
                    speakers.insert(uid);
                }
                let live = streams.of_user(uid).is_some_and(|l| l.server == server && l.channel == c.id);
                let peer_freq = if is_connected && uid == me { my_frequency } else { state.frequency };
                let other_freq = is_connected && uid != me && peer_freq != my_frequency;
                let local_mute = gain::locally_muted(&settings, uid);
                let username = decibell_common::user_name(uid, &fallback, cx);
                let name = display_name(Some(server), uid, &username, cx);
                if model.community(server, cx).is_some_and(|c| c.roster.read(cx).member(uid).is_none()) {
                    wanted.push((server, uid));
                }
                let bounds = BoundsCell::new();
                let group: SharedString = format!("voice-member-{}-{uid}", c.id).into();
                let activity = decibell_common::activity_of(uid, cx);
                let being_dragged = member_drag
                    .as_ref()
                    .is_some_and(|d| d.server == server && d.from == c.id && d.uid == uid);
                let drag = MemberDrag { server, from: c.id.clone(), uid, name: name.clone() };
                let row = div()
                    .id(("voice-member", uid as u64))
                    .group(group.clone())
                    .relative()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .rounded(t.radius_sm)
                    .px_1p5()
                    .py(px(3.5))
                    .when(being_dragged, |this| this.opacity(0.35))
                    .hover(|s| s.bg(t.color_surface_hover))
                    .cursor_pointer()
                    .child(bounds.probe())
                    .children(crate::probes::probe(format!("voice-member:{uid}")))
                    .on_click({
                        let bounds = bounds.clone();
                        let sidebar_bounds = self.sidebar_bounds.clone();
                        let sidebar = sidebar.clone();
                        let channel_id = c.id.clone();
                        move |event: &ClickEvent, _, cx| {
                            if live && event.click_count() >= 2 {
                                let _ = sidebar.update(cx, |this, _| {
                                    this.pending_voice_profile = None;
                                });
                                actions::voice::join_and_watch_stream(uid, server, channel_id.clone(), cx);
                            } else if live && event.click_count() == 1 {
                                let bounds = bounds.clone();
                                let sidebar_bounds = sidebar_bounds.clone();
                                let _ = sidebar.update(cx, |this, cx| {
                                    let task = cx.spawn(async move |this, cx| {
                                        cx.background_executor().timer(Duration::from_millis(220)).await;
                                        let _ = this.update(cx, |this, cx| {
                                            this.pending_voice_profile = None;
                                            open_profile_beside_panel(
                                                uid,
                                                sidebar_bounds.get(),
                                                bounds.get(),
                                                PopupSide::Right,
                                                Some(server),
                                                cx,
                                            );
                                        });
                                    });
                                    this.pending_voice_profile = Some(task);
                                });
                            } else {
                                let _ = sidebar.update(cx, |this, _| {
                                    this.pending_voice_profile = None;
                                });
                                open_profile_beside_panel(uid, sidebar_bounds.get(), bounds.get(), PopupSide::Right, Some(server), cx);
                            }
                        }
                    })
                    .on_mouse_down(MouseButton::Right, {
                        let sidebar = sidebar.clone();
                        move |e: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            let _ = sidebar.update(cx, |this, _| {
                                this.pending_voice_profile = None;
                            });
                            open_user_menu(uid, e.position, Some(server), cx);
                        }
                    })
                    .when(is_connected && uid != me, |this| {
                        this.on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                            cx.stop_propagation();
                            actions::voice::toggle_whisper_target(uid, cx);
                        })
                    })
                    .when(is_whisper_target, |this| {
                        let whisper_col = t.color_whisper;
                        this.child(
                            div()
                                .id(("voice-whisper-marker", uid as u64))
                                .absolute()
                                .left(px(-5.))
                                .top_0()
                                .bottom_0()
                                .my_auto()
                                .w(px(3.))
                                .h(px(14.))
                                .rounded_full()
                                .bg(whisper_col)
                                .shadow(vec![gpui::BoxShadow {
                                    color: whisper_col.opacity(0.6),
                                    offset: point(px(0.), px(0.)),
                                    blur_radius: px(4.),
                                    spread_radius: px(0.),
                                    inset: false,
                                }])
                                .tooltip(title_tooltip("In whisper list (middle-click to remove)")),
                        )
                    })
                    .when(can_move_member(me, owner, uid, movable, &hierarchy), |this| {
                        let sidebar = sidebar.clone();
                        let bounds = bounds.clone();
                        let username = username.clone();
                        let activity = activity.clone();
                        this.on_drag(drag, move |drag: &MemberDrag, _, _, cx| {
                            // The channels it may land on pulse until the ghost goes.
                            log::info!("[memberDrag] {} picked up in {}", drag.uid, drag.from);
                            let _ = sidebar.update(cx, |this, cx| {
                                this.pending_voice_profile = None;
                                this.member_drag = Some(drag.clone());
                                cx.notify();
                            });
                            let row_w = bounds.get().size.width;
                            let width = if row_w > px(0.) { row_w } else { px(208.) };
                            let ghost = DragGhost {
                                uid: drag.uid,
                                username: username.clone(),
                                name: drag.name.clone(),
                                is_speaking,
                                is_soundboard,
                                is_whispering,
                                live,
                                local_mute,
                                state,
                                activity: activity.clone(),
                                width,
                            };
                            let sidebar = sidebar.clone();
                            cx.new(move |cx| {
                                cx.on_release(move |_, cx| {
                                    let _ = sidebar.update(cx, |this, cx| {
                                        if this.member_drag.take().is_some() {
                                            cx.notify();
                                        }
                                    });
                                })
                                .detach();
                                ghost
                            })
                        })
                    })
                    .child(
                        div()
                            .flex_none()
                            .rounded(cx.theme().avatar_radius(px(20.)))
                            // The speaking / soundboard ring flips instantly.
                            .when_some(member_ring, |this, ring_col| {
                                this.shadow(vec![
                                    gpui::BoxShadow {
                                        color: ring_col,
                                        offset: point(px(0.), px(0.)),
                                        blur_radius: px(0.),
                                        spread_radius: px(2.),
                                        inset: false,
                                    },
                                    gpui::BoxShadow {
                                        color: ring_col,
                                        offset: point(px(0.), px(0.)),
                                        blur_radius: px(3.),
                                        spread_radius: px(0.),
                                        inset: false,
                                    },
                                ])
                            })
                            // Not a `.list-row`: the avatar keeps its size at every list density.
                            .child(UserAvatar::new(uid, username.clone(), 20.)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_color(member_ring.unwrap_or(if other_freq {
                                t.color_text_muted
                            } else {
                                t.color_text_secondary
                            }))
                            .when(member_ring.is_none() && !other_freq, |this| {
                                let primary = t.color_text_primary;
                                this.group_hover(group.clone(), move |s| s.text_color(primary))
                            })
                            .child(Label::new(name.clone()).font(FontRole::Channel).size(text_member + 0.25).truncate()),
                    )
                    .when(other_freq, |this| {
                        let accent = t.color_accent;
                        let accent_bright = t.color_accent_bright;
                        let border = t.color_border;
                        let bg = t.color_bg_light;
                        let text_sec = t.color_text_secondary;
                        let tip = format!("Frequency {peer_freq} — click to switch");
                        this.child(
                            div()
                                .id(("voice-member-freq", uid as u64))
                                .flex()
                                .flex_none()
                                .h(px(16.))
                                .min_w(px(16.))
                                .items_center()
                                .justify_center()
                                .rounded(t.radius_sm)
                                .border_1()
                                .border_color(border)
                                .bg(bg)
                                .px(px(4.))
                                .text_color(text_sec)
                                .hover(move |s| {
                                    s.bg(accent.opacity(0.20))
                                        .border_color(accent.opacity(0.55))
                                        .text_color(accent_bright)
                                })
                                .cursor_pointer()
                                .tooltip(title_tooltip(tip))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    actions::voice::set_voice_frequency(peer_freq, cx);
                                })
                                .child(
                                    Label::new(SharedString::from(peer_freq.to_string()))
                                        .font(FontRole::Meta)
                                        .size(10.)
                                        .line_height(10.)
                                        .weight(700.)
                                        .nowrap(),
                                ),
                        )
                    })
                    .child(participant_badges(
                        uid,
                        live,
                        local_mute,
                        state,
                        activity,
                        &t,
                    ));
                let key = (c.id.clone(), uid);
                let anim = if let Some(prev) = prev_voice_members.get(&key) {
                    let (freq_seq, freq_from_dim) = if prev.other_freq != other_freq {
                        join_seq += 1;
                        (join_seq, prev.other_freq)
                    } else {
                        (prev.freq_seq, prev.freq_from_dim)
                    };
                    if same_members && (prev.index != index || (!prev.live && live)) {
                        // Row pitch = 20px avatar + 7px vertical padding + 2px list gap.
                        const ROW_PITCH: f32 = 29.0;
                        join_seq += 1;
                        VoiceMemberAnim {
                            join_seq: 0,
                            float_seq: join_seq,
                            float_from_y: ((prev.index as f32 - index as f32) * ROW_PITCH).clamp(-290., 290.),
                            float_glow: !prev.live && live,
                            freq_seq,
                            freq_from_dim,
                            other_freq,
                            index,
                            live,
                            username: username.clone(),
                            name: name.clone(),
                        }
                    } else {
                        VoiceMemberAnim {
                            freq_seq,
                            freq_from_dim,
                            other_freq,
                            index,
                            live,
                            username: username.clone(),
                            name: name.clone(),
                            ..prev.clone()
                        }
                    }
                } else if animate_joins {
                    join_seq += 1;
                    VoiceMemberAnim {
                        join_seq,
                        float_seq: 0,
                        float_from_y: 0.,
                        float_glow: false,
                        freq_seq: 0,
                        freq_from_dim: false,
                        other_freq,
                        index,
                        live,
                        username: username.clone(),
                        name: name.clone(),
                    }
                } else {
                    VoiceMemberAnim {
                        join_seq: 0,
                        float_seq: 0,
                        float_from_y: 0.,
                        float_glow: false,
                        freq_seq: 0,
                        freq_from_dim: false,
                        other_freq,
                        index,
                        live,
                        username: username.clone(),
                        name: name.clone(),
                    }
                };
                next_voice_members.insert(key, anim.clone());
                const OTHER_FREQ_OPACITY: f32 = 0.45;
                let row_with_freq: AnyElement = if anim.freq_seq > 0 && !reduce_motion {
                    const FREQ_EASE: decibell_ui::motion::CubicBezier =
                        decibell_ui::motion::CubicBezier::new(0.22, 1.0, 0.36, 1.0);
                    let from_op = if anim.freq_from_dim { OTHER_FREQ_OPACITY } else { 1.0 };
                    let to_op = if anim.other_freq { OTHER_FREQ_OPACITY } else { 1.0 };
                    let tuning_in = anim.freq_from_dim && !anim.other_freq;
                    let accent = t.color_accent;
                    let radius = t.radius_sm;
                    div()
                        .relative()
                        .child(row)
                        .with_animation(
                            ("voice-member-freq-fade", anim.freq_seq),
                            Animation::new(Duration::from_millis(240)).with_easing(FREQ_EASE.easing()),
                            move |el, progress| {
                                let op = from_op + (to_op - from_op) * progress;
                                let el = el.opacity(op);
                                if tuning_in && progress < 0.99 {
                                    let inv = 1. - progress;
                                    el.rounded(radius).bg(accent.opacity(0.14 * inv * inv))
                                } else {
                                    el
                                }
                            },
                        )
                        .into_any_element()
                } else if other_freq {
                    div().opacity(OTHER_FREQ_OPACITY).child(row).into_any_element()
                } else {
                    row.into_any_element()
                };
                let item: AnyElement = if anim.float_seq > 0 && !reduce_motion {
                    const FLOAT_EASE: decibell_ui::motion::CubicBezier =
                        decibell_ui::motion::CubicBezier::new(0.22, 1.0, 0.36, 1.0);
                    let from_y = anim.float_from_y;
                    let glow = anim.float_glow;
                    let live_color = t.color_live;
                    let radius = t.radius_sm;
                    div()
                        .relative()
                        .child(row_with_freq)
                        .with_animation(
                            ("voice-member-float", anim.float_seq),
                            Animation::new(Duration::from_millis(340)).with_easing(FLOAT_EASE.easing()),
                            move |el, progress| {
                                let inv = 1. - progress;
                                let el = el.top(px(from_y * inv));
                                if glow && progress < 0.99 {
                                    el.rounded(radius).bg(live_color.opacity(0.18 * inv * inv))
                                } else {
                                    el
                                }
                            },
                        )
                        .into_any_element()
                } else if anim.join_seq > 0 && !reduce_motion {
                    const JOIN_EASE: decibell_ui::motion::CubicBezier =
                        decibell_ui::motion::CubicBezier::new(0.16, 1.0, 0.3, 1.0);
                    let accent = t.color_accent;
                    let radius = t.radius_sm;
                    div()
                        .relative()
                        .child(row_with_freq)
                        .with_animation(
                            ("voice-member-join", anim.join_seq),
                            Animation::new(Duration::from_millis(300)).with_easing(JOIN_EASE.easing()),
                            move |el, progress| {
                                let inv = 1. - progress;
                                let el = el
                                    .opacity(progress)
                                    .left(px(-10. * inv))
                                    .rounded(radius)
                                    .bg(accent.opacity(0.18 * inv * inv));
                                if progress < 0.99 {
                                    el.overflow_hidden().max_h(px(31. * progress))
                                } else {
                                    el
                                }
                            },
                        )
                        .into_any_element()
                } else {
                    row_with_freq
                };
                items.push(item);
            }
            for leaving in leaving_here {
                const LEAVE_EASE: decibell_ui::motion::CubicBezier =
                    decibell_ui::motion::CubicBezier::new(0.4, 0.0, 0.2, 1.0);
                let ghost = div()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .rounded(t.radius_sm)
                    .px_1p5()
                    .py(px(3.5))
                    .child(
                        div()
                            .flex_none()
                            .rounded(cx.theme().avatar_radius(px(20.)))
                            .child(UserAvatar::new(leaving.uid, leaving.username, 20.)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_color(t.color_text_secondary)
                            .child(Label::new(leaving.name).font(FontRole::Channel).size(text_member + 0.25).truncate()),
                    );
                let leaving_el: AnyElement = div()
                    .relative()
                    .child(ghost)
                    .with_animation(
                        ("voice-member-leave", leaving.seq),
                        Animation::new(LEAVE_DURATION).with_easing(LEAVE_EASE.easing()),
                        move |el, progress| {
                            let inv = (1. - progress).max(0.);
                            el.opacity(inv)
                                .left(px(-10. * progress))
                                .overflow_hidden()
                                .max_h(px(29. * inv))
                        },
                    )
                    .into_any_element();
                let pos = leaving.index.min(items.len());
                items.insert(pos, leaving_el);
            }
            // The member list is part of the channel's drop zone (`memberDropHandlers` on the row
            // and its list together).
            let target = c.id.clone();
            rows.push(
                div()
                    .id(gpui::ElementId::Name(format!("voice-list-{}", c.id).into()))
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .when(!only_leaving, |this| this.pb_1())
                    .ml_3()
                    .pl_2()
                    .border_l_1()
                    .border_color(t.color_border_divider)
                    .on_drop::<MemberDrag>(member_drop(server, target))
                    .children(items)
                    .into_any_element(),
            );
        };

        let now_secs = unix_now_secs();
        let read_state = model.read_state.read(cx);
        let notif_settings = model.notifications.read(cx);
        let channel_markers = |srv: ServerId, cid: &ChannelId| -> (bool, bool, i32) {
            let muted = notif_settings.is_channel_muted(srv, cid, now_secs);
            let level = notif_settings.effective_channel_level(srv, cid);
            if muted || level == NotificationLevel::Nothing {
                return (muted, false, 0);
            }
            let unread = read_state.is_channel_unread(srv, cid);
            let mentions = read_state.channel_mention_count(srv, cid);
            (false, unread, mentions)
        };
        // Pre-compute unread dot & mention count aggregation for collapsed categories.
        let mut category_summary: HashMap<ChannelId, (bool, i32)> = HashMap::new();
        if let Some(srv) = server {
            let mut cur_cat: Option<ChannelId> = None;
            for ch in &channels {
                match ch.kind {
                    ChannelKind::Category => cur_cat = Some(ch.id.clone()),
                    ChannelKind::Text | ChannelKind::Forum => {
                        if let Some(cat_id) = &cur_cat {
                            let (_, unread, mentions) = channel_markers(srv, &ch.id);
                            let entry = category_summary.entry(cat_id.clone()).or_default();
                            entry.0 |= unread;
                            entry.1 = entry.1.saturating_add(mentions);
                            if let Some(comm) = &community {
                                for th in comm.threads.read(cx).sidebar_threads(&ch.id, active_thread.as_deref()) {
                                    let (_, th_unread, th_mentions) = channel_markers(srv, &th.id);
                                    entry.0 |= th_unread;
                                    entry.1 = entry.1.saturating_add(th_mentions);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let text_row = |c: &Channel, rows: &mut Vec<AnyElement>| {
            let cx = cxr;
            let Some(server) = server else { return };
            // A text channel is highlighted as active when selected and NOT viewing a child thread;
            // a forum channel stays highlighted even when viewing one of its posts in split view.
            let viewing_child_thread = c.kind == ChannelKind::Text
                && active_channel.as_deref() == Some(&*c.id)
                && active_thread.is_some();
            let active = active_channel.as_deref() == Some(&*c.id) && view == ActiveView::Server && !viewing_child_thread;
            let (is_muted, is_unread, mention_count) = channel_markers(server, &c.id);
            let show_unread = is_unread && !active;
            let group: SharedString = format!("text-row-{}", c.id).into();
            let id = c.id.clone();
            let manageable = row_manageable(c);
            let can_file_drop = c.kind == ChannelKind::Text
                && !timed_out
                && model.channel_permission(server, &c.id, perm::SEND_MESSAGES, cx)
                && model.channel_permission(server, &c.id, perm::ATTACH_FILES, cx);
            let file_drop_open = file_drag_active && can_file_drop;
            let file_drop_over = file_drop_open && file_drag_hovered.as_deref() == Some(&*c.id);
            let drop_bounds_map = file_drop_bounds.clone();
            let drop_bounds_id = id.clone();
            let row = channel_row(gpui::ElementId::Name(c.id.clone()), scale, &t)
                .group(group.clone())
                .map(|this| {
                    if file_drop_over {
                        this.bg(t.color_accent_soft.opacity(0.48))
                            .shadow(vec![
                                gpui::BoxShadow {
                                    color: t.color_accent,
                                    offset: point(px(0.), px(0.)),
                                    blur_radius: px(0.),
                                    spread_radius: px(1.),
                                    inset: true,
                                },
                                gpui::BoxShadow {
                                    color: t.color_accent.opacity(0.32),
                                    offset: point(px(0.), px(0.)),
                                    blur_radius: px(8.),
                                    spread_radius: px(0.),
                                    inset: true,
                                },
                            ])
                            .child(div().absolute().left_0().top(px(4.)).bottom(px(4.)).w(px(2.)).rounded_full().bg(t.color_accent))
                    } else if file_drop_open {
                        this.bg(t.color_accent_soft.opacity(0.14))
                    } else if active {
                        this.bg(t.color_surface_active)
                            .child(div().absolute().left_0().top(px(4.)).bottom(px(4.)).w(px(2.)).rounded(px(1.)).bg(t.color_accent))
                    } else {
                        this.hover(|s| s.bg(t.color_surface_hover))
                            .when(show_unread, |d| {
                                d.child(
                                    div()
                                        .absolute()
                                        .left(px(-3.))
                                        .top(px(11. * scale))
                                        .w(px(4.))
                                        .h(px(7.))
                                        .rounded_full()
                                        .bg(gpui::white()),
                                )
                            })
                    }
                })
                .when(is_muted && !active, |this| this.opacity(0.45))
                .when(file_drop_open && !file_drop_over, |this| {
                    this.child(drop_pulse(ElementId::Name(format!("file-drop-pulse-{}", c.id).into()), t.color_accent, t.radius_sm))
                })
                .when(can_file_drop, |this| {
                    let drop_id = id.clone();
                    this.child(
                        canvas(
                            move |bounds, _, _| {
                                drop_bounds_map.borrow_mut().insert(drop_bounds_id.clone(), bounds);
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .can_drop(|value, _, _| value.downcast_ref::<ExternalPaths>().is_some())
                    .on_drop::<ExternalPaths>(move |paths, _, cx| {
                        let model = Model::global(cx).clone();
                        model.chat.drag.update(cx, |drag, cx| drag.set_active(false, cx));
                        actions::chat::attach_paths(server, drop_id.clone(), paths.paths(), cx);
                        model.nav.update(cx, |nav, cx| {
                            if nav.active_channel.as_ref() != Some(&drop_id) || nav.active_thread.is_some() {
                                nav.set_active_channel(Some(drop_id.clone()), cx);
                            }
                            nav.set_active_view(ActiveView::Server, cx);
                        });
                    })
                })
                .children(crate::probes::probe(format!("channel:{}", c.id)))
                .when_some(reorder.clone(), |this, reorder| {
                    let (id, list) = (id.clone(), list_scroll.clone());
                    this.children(reorder.row_extras(&c.id, cx)).on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, _, cx| {
                        reorder.press(server, id.clone(), e.position, &list, cx)
                    })
                })
                .on_click({
                    let id = id.clone();
                    let swallowed = swallowed.clone();
                    move |_: &ClickEvent, _, cx| {
                        if swallowed(cx) {
                            return;
                        }
                        let nav = Model::global(cx).nav.clone();
                        nav.update(cx, |nav, cx| {
                            if nav.active_channel.as_ref() != Some(&id) || nav.active_thread.is_some() {
                                nav.set_active_channel(Some(id.clone()), cx);
                            }
                            nav.set_active_view(ActiveView::Server, cx);
                        });
                    }
                })
                .on_mouse_down(MouseButton::Right, cx.listener({
                    let id = id.clone();
                    move |this, e: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.open_context_menu(e.position, ChannelMenuTarget::Channel { server, channel: id.clone() }, cx);
                    }
                }))
                .child(channel_icon(
                    text_channel,
                    if file_drop_over {
                        t.color_accent_bright
                    } else if file_drop_open {
                        t.color_accent
                    } else if active {
                        t.color_accent_bright
                    } else if show_unread {
                        t.color_text_primary
                    } else {
                        t.color_text_muted
                    },
                    c.kind,
                ))
                .child(
                    div()
                        .min_w_0()
                        .text_color(if active || file_drop_over || show_unread {
                            t.color_text_bright
                        } else if file_drop_open {
                            t.color_text_primary
                        } else if is_muted {
                            t.color_text_muted
                        } else {
                            t.color_text_secondary
                        })
                        .when(!active && !file_drop_over && !file_drop_open && !show_unread, |this| {
                            let primary = t.color_text_primary;
                            this.group_hover(group.clone(), move |s| s.text_color(primary))
                        })
                        .child(
                            Label::new(c.name.clone())
                                .font(FontRole::Channel)
                                .size(text_channel)
                                .weight(if active || file_drop_over || show_unread { 600. } else { 400. })
                                .truncate(),
                        ),
                )
                .when(is_muted && !file_drop_over, |this| {
                    this.child(
                        Icon::new(IconName::ContentVolumeMuted)
                            .size(px(12.))
                            .color(t.color_text_muted),
                    )
                })
                .when(mention_count > 0 && !file_drop_over, |this| {
                    this.child(div().ml_auto().child(mention_pill(mention_count, t.color_error)))
                })
                .when(file_drop_over, |this| {
                    this.child(
                        div()
                            .ml_auto()
                            .flex_none()
                            .flex()
                            .items_center()
                            .child(Icon::new(IconName::ComposerUpload).size(px(13.)).color(t.color_accent_bright)),
                    )
                })
                .when(c.encrypted && !file_drop_over, |this| {
                    this.child(
                        div()
                            .id("encrypted")
                            .flex_none()
                            .tooltip(title_tooltip("End-to-end encrypted channel"))
                            .child(Icon::new(IconName::ChatLock).size(px(11.)).color(t.color_text_muted)),
                    )
                })
                .when(manageable && !file_drop_open, |this| this.child(settings_gear(&group, id.clone(), &t)));
            rows.push(row.into_any_element());

            // Nested threads under Text channels: joined active threads persist; an unjoined
            // thread being viewed appears ephemerally while open and vanishes once closed.
            if c.kind == ChannelKind::Text {
                if let Some(comm) = &community {
                    let threads = comm.threads.read(cx);
                    let list = threads.sidebar_threads(&c.id, active_thread.as_deref());
                    if !list.is_empty() {
                        let parent_id = c.id.clone();
                        let mut thread_els: Vec<AnyElement> = Vec::with_capacity(list.len());
                        for th in list {
                            let tid = th.id.clone();
                            let th_active = active_thread.as_deref() == Some(&*tid) && view == ActiveView::Server;
                            let (th_muted, th_unread, th_mentions) = channel_markers(server, &tid);
                            let th_show_unread = th_unread && !th_active;
                            let th_joined = th.joined;
                            let th_locked = th.locked;
                            let th_name = th.name.clone();
                            let pid = parent_id.clone();
                            let tid_click = tid.clone();
                            let tid_rclick = tid.clone();
                            let t_row = div()
                                .id(gpui::ElementId::Name(format!("sidebar-thread-{tid}").into()))
                                .relative()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .rounded(t.radius_sm)
                                .px_2()
                                .py(px(5. * scale))
                                .cursor_pointer()
                                .when(th_muted && !th_active, |this| this.opacity(0.45))
                                .map(|this| {
                                    if th_active {
                                        this.bg(t.color_surface_active)
                                            .child(div().absolute().left_0().top(px(3.)).bottom(px(3.)).w(px(2.)).rounded(px(1.)).bg(t.color_accent))
                                    } else {
                                        this.hover(|s| s.bg(t.color_surface_hover))
                                            .when(th_show_unread, |d| {
                                                d.child(
                                                    div()
                                                        .absolute()
                                                        .left(px(-3.))
                                                        .top(px(8. * scale))
                                                        .w(px(3.5))
                                                        .h(px(6.))
                                                        .rounded_full()
                                                        .bg(gpui::white()),
                                                )
                                            })
                                    }
                                })
                                .on_click(move |_: &ClickEvent, _, cx| {
                                    actions::threads::open_thread(server, pid.clone(), tid_click.clone(), cx);
                                })
                                .on_mouse_down(MouseButton::Right, cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.open_thread_menu(e.position, server, tid_rclick.clone(), cx);
                                }))
                                .child(
                                    Icon::new(IconName::ChatThread)
                                        .size(px(13.))
                                        .color(if th_active {
                                            t.color_accent_bright
                                        } else if th_show_unread {
                                            t.color_text_primary
                                        } else {
                                            t.color_text_muted
                                        }),
                                )
                                .child(
                                    div().min_w_0().flex_1().child(
                                        Label::new(th_name)
                                            .font(FontRole::Channel)
                                            .size((text_channel - 1.).max(11.5))
                                            .weight(if th_active || th_show_unread { 600. } else { 400. })
                                            .color(if th_active || th_show_unread {
                                                t.color_text_bright
                                            } else if th_muted {
                                                t.color_text_muted
                                            } else if th_joined {
                                                t.color_text_secondary
                                            } else {
                                                t.color_text_muted
                                            })
                                            .truncate(),
                                    ),
                                )
                                .when(th_muted, |this| {
                                    this.child(Icon::new(IconName::ContentVolumeMuted).size(px(11.)).color(t.color_text_muted))
                                })
                                .when(th_mentions > 0, |this| {
                                    this.child(mention_pill(th_mentions, t.color_error))
                                })
                                .when(!th_joined, |this| {
                                    this.child(
                                        Label::new("Viewing")
                                            .size(9.5)
                                            .weight(500.)
                                            .color(t.color_text_muted),
                                    )
                                })
                                .when(th_locked, |this| {
                                    this.child(Icon::new(IconName::ChatLock).size(px(10.)).color(t.color_text_muted))
                                });
                            thread_els.push(t_row.into_any_element());
                        }
                        rows.push(
                            div()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .ml(px(17.))
                                .pl_2()
                                .py_0p5()
                                .border_l_1()
                                .border_color(t.color_border_divider)
                                .children(thread_els)
                                .into_any_element(),
                        );
                    }
                }
            }
        };

        // Flat Discord-style grouping: a channel belongs to the nearest category above it.
        let mut category: Option<(Channel, bool)> = None;
        for c in &channels {
            match c.kind {
                ChannelKind::Category => {
                    let collapsed = self.collapsed.contains(&c.id);
                    let (cat_unread, cat_mentions) = if collapsed {
                        category_summary.get(&c.id).copied().unwrap_or((false, 0))
                    } else {
                        (false, 0)
                    };
                    category = Some((c.clone(), collapsed));
                    let Some(server) = server else { continue };
                    let group: SharedString = format!("category-{}", c.id).into();
                    let id = c.id.clone();
                    // `mt-3 first:mt-0` on the block: only the list's first child has no margin
                    // (uncategorized channels above it give the first block its margin too).
                    let first_child = rows.is_empty();
                    rows.push(
                        div()
                            .id(gpui::ElementId::Name(c.id.clone()))
                            .group(group.clone())
                            .relative()
                            .children(crate::probes::probe(format!("category:{}", c.id)))
                            .when_some(reorder.clone(), |this, reorder| {
                                let (id, list) = (id.clone(), list_scroll.clone());
                                this.children(reorder.row_extras(&c.id, cx)).on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, _, cx| {
                                    reorder.press(server, id.clone(), e.position, &list, cx)
                                })
                            })
                            .when(!first_child, |this| this.mt_3())
                            .mb_0p5()
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .py_1()
                            .cursor_pointer()
                            .on_click(cx.listener({
                                let id = id.clone();
                                let swallowed = swallowed.clone();
                                move |this, _: &ClickEvent, _, cx| {
                                    if !swallowed(cx) {
                                        this.toggle_category(id.clone(), cx)
                                    }
                                }
                            }))
                            .on_mouse_down(MouseButton::Right, cx.listener({
                                let id = id.clone();
                                move |this, e: &MouseDownEvent, _, cx| {
                                    if this.shown.manage_channels {
                                        cx.stop_propagation();
                                        this.open_context_menu(e.position, ChannelMenuTarget::Category { server, channel: id.clone() }, cx);
                                    }
                                }
                            }))
                            .child(
                                gpui::svg()
                                    .path("icons/settings/chevron-down.svg")
                                    .size(px(10.))
                                    .flex_none()
                                    .text_color(t.color_text_muted)
                                    .with_transformation(gpui::Transformation::rotate(gpui::radians(if collapsed {
                                        -std::f32::consts::FRAC_PI_2
                                    } else {
                                        0.
                                    }))),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .text_color(t.color_text_muted)
                                    .group_hover(group.clone(), {
                                        let c = t.color_text_secondary;
                                        move |s| s.text_color(c)
                                    })
                                    .child(
                                        Label::new(SharedString::from(c.name.to_uppercase()))
                                            .font(FontRole::Section)
                                            .size(text_section)
                                            .line_height(text_section)
                                            .weight(if cat_unread { 600. } else { 500. })
                                            .color(if cat_unread { t.color_text_primary } else { t.color_text_muted })
                                            .tracking(tracking_section)
                                            .truncate(),
                                    ),
                            )
                            .when(cat_unread && cat_mentions == 0, |this| {
                                this.child(div().size(px(6.)).rounded_full().bg(gpui::white()).flex_none())
                            })
                            .when(cat_mentions > 0, |this| {
                                this.child(div().ml_1().child(mention_pill(cat_mentions, t.color_error)))
                            })
                            .when(manage_channels, |this| {
                                this.child(
                                    div()
                                        .id("create-in-category")
                                        .group("create-in-category")
                                        .ml_auto()
                                        .flex()
                                        .flex_none()
                                        .size_4()
                                        .items_center()
                                        .justify_center()
                                        .rounded(t.radius_sm)
                                        .invisible()
                                        .group_hover(group.clone(), |s| s.visible())
                                        .hover(|s| s.bg(t.color_surface_hover))
                                        .tooltip(title_tooltip("Create channel in category"))
                                        .on_click({
                                            let id = id.clone();
                                            move |_: &ClickEvent, _, cx| {
                                                cx.stop_propagation();
                                                create_channel(server, ChannelKind::Text, Some(id.clone()), true, cx);
                                            }
                                        })
                                        .child(Icon::new(IconName::SettingsPlus).size(px(11.)).stroke_width(2.5).color(t.color_text_muted)),
                                )
                            })
                            .into_any_element(),
                    );
                }
                ChannelKind::Voice | ChannelKind::Text | ChannelKind::Forum | ChannelKind::Unknown => {
                    if category.as_ref().is_some_and(|(_, collapsed)| *collapsed) {
                        continue;
                    }
                    if c.kind == ChannelKind::Voice {
                        voice_row(c, &mut rows);
                    } else {
                        text_row(c, &mut rows);
                    }
                }
            }
        }
        drop(voice_row);
        for (server, uid) in wanted {
            decibell_common::want_member(server, uid, cx);
        }
        self.people = people;
        self.speakers = speakers;
        self.voice_members = next_voice_members;
        self.leaving_voice_members = leaving_members;
        self.join_seq = join_seq;
        if added_leaving {
            let weak = cx.weak_entity();
            self.leave_cleanup = Some(cx.spawn(async move |_, cx| {
                cx.background_executor().timer(LEAVE_DURATION + Duration::from_millis(24)).await;
                let _ = weak.update(cx, |this, cx| {
                    let now = Instant::now();
                    this.leaving_voice_members
                        .retain(|m| now.duration_since(m.started) < LEAVE_DURATION + Duration::from_millis(16));
                    if this.leaving_voice_members.is_empty() {
                        this.leave_cleanup = None;
                    }
                    cx.notify();
                });
            }));
        } else if self.leaving_voice_members.is_empty() {
            self.leave_cleanup = None;
        }
        self.sync_voice_timer(any_voice_timer, cx);
        if !channels.is_empty() {
            self.voice_roster_server = server;
        }
        let shown = self.compute_shown(cx);
        if shown != self.shown {
            self.shown = shown;
        }
        let empty = channels.is_empty();

        let menu_open = self.server_menu;
        crate::probes::flag("server-menu-open", menu_open && server.is_some());
        crate::probes::flag("channel-menu-open", self.context_menu.is_some());
        let header = div()
            .relative()
            .flex()
            .flex_none()
            .h(px(crate::HEADER_HEIGHT))
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(t.color_border)
            .px_4()
            .child(self.header_bounds.probe())
            .child(
                div()
                    .id("server-menu-button")
                    .relative()
                    .children(crate::probes::probe("server-menu-button"))
                    .ml(px(-8.))
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_1p5()
                    .rounded(t.radius_md)
                    .px_2()
                    .py_1p5()
                    .when(server.is_some(), |this| {
                        this.cursor_pointer()
                            .hover(|s| s.bg(t.color_surface_hover))
                            .tooltip(title_tooltip("Server options"))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.server_menu = !this.server_menu;
                                this.context_menu = None;
                                cx.notify();
                            }))
                    })
                    .child(
                        Label::new(server_name)
                            .font(FontRole::Display)
                            .size(text_title)
                            .weight(emphasis)
                            .tracking(tracking_title)
                            .color(t.color_text_bright)
                            .truncate(),
                    )
                    .when(server.is_some(), |this| {
                        this.child(
                            gpui::svg()
                                .path("icons/settings/chevron-down.svg")
                                .size(px(12.))
                                .flex_none()
                                .text_color(t.color_text_muted)
                                .with_transformation(gpui::Transformation::rotate(gpui::radians(if menu_open {
                                    std::f32::consts::PI
                                } else {
                                    0.
                                }))),
                        )
                    }),
            )
            .child(
                div()
                    .ml_auto()
                    .rounded(t.radius_sm)
                    .bg(if public { t.color_success.opacity(0.15) } else { t.color_text_muted.opacity(0.15) })
                    .px_1p5()
                    .py_0p5()
                    .child(
                        Label::new(if public { "PUBLIC" } else { "PRIVATE" })
                            .font(FontRole::Meta)
                            .size(text_micro)
                            .line_height(text_micro)
                            .weight(500.)
                            .tracking(0.1)
                            .color(if public { t.color_success } else { t.color_text_secondary }),
                    ),
            )
            .when(menu_open && server.is_some(), |this| {
                this.child(server_menu(server.unwrap(), self.shown.invite, self.header_bounds.clone(), cx))
            });

        let clips_nav_row = server.map(|srv| {
            let clips_active = view == ActiveView::Clips;
            let my_drafts = model
                .community(srv, cx)
                .map(|c| c.clips.read(cx).my_clips.len())
                .unwrap_or(0);
            div()
                .px_2()
                .pt_2()
                .pb_1p5()
                .border_b_1()
                .border_color(t.color_border_divider)
                .child(
                    div()
                        .id("sidebar-server-clips")
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .rounded(t.radius_md)
                        .px_2()
                        .py_1p5()
                        .cursor_pointer()
                        .when(clips_active, |d| d.bg(t.color_surface_active))
                        .when(!clips_active, |d| d.hover(|s| s.bg(t.color_surface_hover)))
                        .on_click(move |_: &ClickEvent, _, cx| {
                            actions::clips::open_server_clips_view(srv, cx);
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .child(
                                    Icon::new(IconName::SettingsFilm)
                                        .size(px(15.))
                                        .color(if clips_active { t.color_accent } else { t.color_text_muted }),
                                )
                                .child(
                                    Label::new("Clips")
                                        .font(FontRole::Channel)
                                        .size(cx.theme().scaled.text_channel)
                                        .weight(if clips_active { 600. } else { 500. })
                                        .color(if clips_active { t.color_text_bright } else { t.color_text_secondary })
                                        .truncate(),
                                ),
                        )
                        .when(my_drafts > 0, |d| {
                            let theme = cx.theme();
                            d.child(
                                div()
                                    .flex_none()
                                    .rounded(t.radius_sm)
                                    .bg(if clips_active { theme.color_accent_mid } else { theme.color_bg_lighter })
                                    .px_1p5()
                                    .child(
                                        Label::new(SharedString::from(my_drafts.to_string()))
                                            .font(FontRole::Meta)
                                            .size(11.)
                                            .weight(600.)
                                            .color(if clips_active { theme.color_accent_bright } else { t.color_text_secondary }),
                                    ),
                            )
                        }),
                )
        });

        let list = div()
            .id("channel-list-area")
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(self.list_bounds.probe())
            .children(clips_nav_row)
            .on_mouse_down(MouseButton::Right, cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                if let Some(server) = server
                    && this.shown.manage_channels
                {
                    this.open_context_menu(e.position, ChannelMenuTarget::Empty { server }, cx);
                }
            }))
            .child(
                ScrollArea::new("channel-list")
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .child(
                        div()
                            .id("channel-list-content")
                            .px_2()
                            .py_2p5()
                            .min_h_full()
                            .children(rows)
                            // `dropBefore === "END"`: the line under the last row.
                            .when_some(reorder.as_ref().and_then(|r| r.end_line(cx)), |this, line| this.child(div().relative().child(line)))
                            .when(empty, |this| {
                                this.child(div().px_2().child(Label::new("No channels").size(12.).color(t.color_text_muted)))
                            }),
                    ),
            );

        let delete = self.delete.clone().map(|(id, name, category)| {
            let server = server.unwrap_or(ServerId::NONE);
            let (title, message): (SharedString, SharedString) = if category {
                (format!("Delete category \"{name}\"?").into(), "Its channels stay and move up to the group above.".into())
            } else {
                (
                    format!("Delete #{name}?").into(),
                    "Every message and attachment in it will be permanently deleted. Cannot be undone.".into(),
                )
            };
            ConfirmModal::new("delete-channel", true, title, "Delete")
                .message(message)
                .tone(ConfirmTone::Danger)
                .on_confirm(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    call_or_toast(
                        cx,
                        "Couldn't delete the channel",
                        api::channels::delete_channel(api::channels::DeleteChannelArgs {
                            server_id: server.wire(),
                            channel_id: id.to_string(),
                        }),
                    );
                    this.delete = None;
                    cx.notify();
                }))
                .on_cancel(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.delete = None;
                    cx.notify();
                }))
        });

        let thread_context_menu = self.thread_menu.clone().and_then(|(at, srv, tid)| {
            let th = self
                .model
                .community(srv, cx)
                .and_then(|c| c.threads.read(cx).get(&tid).cloned())?;
            let me = self.model.auth.read(cx).uid;
            let can_manage = self.model.channel_permission(srv, &th.parent_channel_id, perm::MANAGE_THREADS, cx);
            let is_creator = me > 0 && th.creator_uid == me;
            let can_archive_or_del = can_manage || (is_creator && !th.locked);
            let mut menu = ContextMenu::new("thread-context-menu", at)
                .width(px(210.))
                .sidebar()
                .on_dismiss(cx.listener(|this, _: &DismissEvent, _, cx| this.close_menus(cx)));
            let th_unread = self.model.read_state.read(cx).is_channel_unread(srv, &tid);
            if th_unread {
                let tid_r = tid.clone();
                menu = menu.entry(
                    MenuItem::new("Mark as Read")
                        .icon(IconName::SettingsCheck)
                        .on_click(move |_, _, cx| actions::notifications::mark_channel_read(srv, tid_r.clone(), 0, false, cx)),
                );
            }
            let mut mute_entries = Vec::new();
            let weak_mute = cx.weak_entity();
            append_mute_entries(
                &mut mute_entries,
                NotificationKey::Channel(srv, tid.clone()),
                "Mute Thread",
                "Unmute Thread",
                self.menu_expand.mute,
                Rc::new(move |cx| {
                    let _ = weak_mute.update(cx, |this, cx| {
                        this.menu_expand.mute = !this.menu_expand.mute;
                        cx.notify();
                    });
                }),
                cx,
            );
            menu = menu.entries(mute_entries).entry(MenuEntry::Separator);
            let is_joined = th.joined;
            let tid_j = tid.clone();
            menu = menu.entry(MenuItem::new(if is_joined { "Leave Thread" } else { "Join Thread" }).on_click(move |_, _, cx| {
                if is_joined {
                    actions::threads::leave_thread(srv, tid_j.clone(), cx);
                } else {
                    actions::threads::join_thread(srv, tid_j.clone(), cx);
                }
            }));
            if can_archive_or_del {
                let is_archived = th.archived;
                let tid_a = tid.clone();
                menu = menu.entry(MenuItem::new(if is_archived { "Unarchive Thread" } else { "Archive Thread" }).on_click(move |_, _, cx| {
                    actions::threads::update_thread(
                        actions::threads::EditThreadRequest {
                            server: srv,
                            thread_id: tid_a.clone(),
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
                }));
            }
            if can_manage {
                let is_locked = th.locked;
                let tid_l = tid.clone();
                menu = menu.entry(MenuItem::new(if is_locked { "Unlock Thread" } else { "Lock Thread" }).on_click(move |_, _, cx| {
                    actions::threads::update_thread(
                        actions::threads::EditThreadRequest {
                            server: srv,
                            thread_id: tid_l.clone(),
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
                }));
            }
            if can_archive_or_del {
                let tid_d = tid.clone();
                let name_d = th.name.clone();
                menu = menu
                    .entry(MenuEntry::Separator)
                    .entry(MenuItem::new("Delete Thread").danger().on_click(cx.listener(
                        move |this, _: &ClickEvent, _, cx| {
                            this.delete_thread = Some((srv, tid_d.clone(), name_d.clone()));
                            cx.notify();
                        },
                    )));
            }
            Some(menu)
        });

        let delete_thread = self.delete_thread.clone().map(|(srv, tid, name)| {
            ConfirmModal::new("delete-thread-sidebar", true, format!("Delete thread \"{name}\"?"), "Delete")
                .message("All messages and attachments in this thread will be permanently deleted. Cannot be undone.")
                .tone(ConfirmTone::Danger)
                .on_confirm(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    actions::threads::delete_thread(srv, tid.clone(), cx);
                    this.delete_thread = None;
                    cx.notify();
                }))
                .on_cancel(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.delete_thread = None;
                    cx.notify();
                }))
        });

        sidebar_frame("server-sidebar", self.resize.width(), self.panel.read(cx).list_padding(), &t)
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<crate::sidebar::SidebarResize>, window, cx| {
                this.resize.drag_to(e, window, cx);
            }))
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<ExternalPaths>, _, cx| {
                let pos = e.event.position;
                let hovered = this
                    .list_bounds
                    .get()
                    .contains(&pos)
                    .then(|| {
                        this.file_drop_bounds
                            .borrow()
                            .iter()
                            .find_map(|(id, bounds)| bounds.contains(&pos).then(|| SharedString::from(format!("channel:{id}"))))
                    })
                    .flatten();
                this.model.chat.drag.update(cx, |drag, cx| {
                    drag.set_active(true, cx);
                    if let Some(key) = hovered {
                        drag.set_hovered(Some(key), cx);
                    } else {
                        drag.clear_hovered_prefix("channel:", cx);
                    }
                });
            }))
            .child(self.sidebar_bounds.probe())
            .child(header)
            .child(list)
            .child(resize_handle("server-sidebar-resize", &t))
            .children(context_menu)
            .children(thread_context_menu)
            .children(delete)
            .children(delete_thread)
            .children(reorder.and_then(|r| r.overlay(window, cx)))
    }
}

/// The hover gear of a channel row a member may manage (opens its channel settings).
fn settings_gear(row_group: &SharedString, channel: ChannelId, t: &Ink) -> impl IntoElement + use<> {
    settings_gear_inline(row_group, channel, t).ml_auto()
}

fn settings_gear_inline(row_group: &SharedString, channel: ChannelId, t: &Ink) -> gpui::Stateful<gpui::Div> {
    div()
        .id("channel-gear")
        .group("channel-gear")
        .flex_none()
        .rounded(t.radius_sm)
        .p_0p5()
        .invisible()
        .group_hover(row_group.clone(), |s| s.visible())
        .tooltip(title_tooltip("Channel settings"))
        .on_click(move |_: &ClickEvent, _, cx| {
            cx.stop_propagation();
            let overlays = Model::global(cx).overlays.clone();
            overlays.update(cx, |o, cx| o.open_channel_settings(channel.clone(), cx));
        })
        .child(Icon::new(IconName::SettingsGear).size(px(14.)).color(t.color_text_muted).group_hover("channel-gear", t.color_text_primary))
}

/// Formats a voice channel's consecutive active duration: `MM:SS` under an hour, `HH:MM:SS` at an hour+.
pub(crate) fn format_voice_timer(elapsed: Duration) -> SharedString {
    let total = elapsed.as_secs();
    let secs = total % 60;
    let mins = (total / 60) % 60;
    let hours = total / 3600;
    if hours > 0 {
        format!("{hours:02}:{mins:02}:{secs:02}").into()
    } else {
        format!("{mins:02}:{secs:02}").into()
    }
}

/// The consecutive occupancy timer shown on active voice channels in the sidebar.
fn voice_timer_label(channel_id: &ChannelId, text: SharedString, is_connected: bool, t: &Ink) -> impl IntoElement + use<> {
    let tip: SharedString = format!("Voice active for {text}").into();
    let color = if is_connected { t.color_success } else { t.color_success.opacity(0.85) };
    div()
        .id(gpui::ElementId::Name(format!("voice-timer-{channel_id}").into()))
        .flex_none()
        .flex()
        .items_center()
        .tooltip(title_tooltip(tip))
        .child(
            Label::new(text)
                .font(FontRole::Meta)
                .tabular()
                .size(11.)
                .line_height(13.)
                .weight(500.)
                .color(color),
        )
}

/// The `{current}/{limit}` counter badge on a voice channel with a user limit.
fn voice_limit_badge(
    channel_id: &ChannelId,
    count: usize,
    limit: i32,
    full: bool,
    can_bypass: bool,
    t: &Ink,
) -> impl IntoElement + use<> {
    let text = format!("{count}/{limit}");
    let tip: SharedString = if full && !can_bypass {
        "Channel is full".into()
    } else if full {
        "Channel is full (you can join with Move Members)".into()
    } else {
        format!("{count} / {limit} users").into()
    };
    let (bg, border, fg) = if full {
        (t.color_error.opacity(0.14), t.color_error.opacity(0.32), t.color_error)
    } else {
        (t.color_bg_light, t.color_border_divider, t.color_text_muted)
    };
    div()
        .id(gpui::ElementId::Name(format!("voice-limit-{channel_id}").into()))
        .flex_none()
        .flex()
        .items_center()
        .rounded(t.radius_sm)
        .border_1()
        .border_color(border)
        .bg(bg)
        .px_1p5()
        .py(px(1.))
        .tooltip(title_tooltip(tip))
        .child(
            Label::new(text)
                .font(FontRole::Meta)
                .tabular()
                .size(11.)
                .line_height(13.)
                .weight(600.)
                .color(fg),
        )
}

/// The server menu under the header (`ServerActionsDropdown`): Server Settings, Invites (with
/// CREATE_INVITE or MANAGE_INVITES), Leave Server (not for the owner, who can't leave: audit 2,
/// A-16).
fn server_menu(server: ServerId, can_invite: bool, header: BoundsCell, cx: &Context<ChannelSidebar>) -> impl IntoElement + use<> {
    let t = crate::ink::base(cx);
    let owner = Model::global(cx).is_owner(server, cx);
    let item = |id: &'static str, icon: IconName, label: &'static str, danger: bool| {
        let (fg, fg_hover, bg_hover, icon_color) = if danger {
            (t.color_text_muted, t.color_error, t.color_error.opacity(0.1), t.color_text_muted)
        } else {
            (t.color_text_secondary, t.color_text_primary, t.color_surface_hover, t.color_text_muted)
        };
        div()
            .id(id)
            .group(id)
            .relative()
            .children(crate::probes::probe(id))
            .flex()
            .w_full()
            .items_center()
            .gap_2p5()
            .rounded(t.radius_sm)
            .px_2p5()
            .py(px(9.))
            .text_color(fg)
            .hover(move |s| s.bg(bg_hover).text_color(fg_hover))
            .cursor_pointer()
            .child(Icon::new(icon).size(px(16.)).color(icon_color).group_hover(id, if danger { t.color_error } else { t.color_text_secondary }))
            .child(Label::new(label).size(13.))
    };
    let close = |this: &mut ChannelSidebar, cx: &mut Context<ChannelSidebar>| {
        this.server_menu = false;
        cx.notify();
    };
    decibell_ui::layer(
        2,
        div()
            .id("server-menu")
            .occlude()
            // A press outside closes it; one on the header is the button's (it toggles).
            .on_mouse_down_out(cx.listener(move |this, e: &gpui::MouseDownEvent, _, cx| {
                if !header.get().contains(&e.position) && this.server_menu {
                    this.server_menu = false;
                    cx.notify();
                }
            }))
            .absolute()
            .top_full()
            .left_2()
            .right_2()
            .mt_1p5()
            .rounded(t.radius_md)
            .border_1()
            .border_color(t.color_border)
            .bg(t.color_bg_light)
            .p(px(5.))
            .shadow(cx.theme().shadow_float.clone())
            .child(item("server-menu-mark-read", IconName::SettingsCheck, "Mark Server as Read", false).on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| {
                    close(this, cx);
                    actions::notifications::mark_server_read(server, cx);
                },
            )))
            .child(div().mx_1p5().my_1().h(px(1.)).bg(t.color_border_divider))
            .child(item("server-menu-settings", IconName::ShellServerSettings, "Server Settings", false).on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| {
                    close(this, cx);
                    let overlays = Model::global(cx).overlays.clone();
                    overlays.update(cx, |o, cx| o.open_modal(modal::SERVER_SETTINGS, cx));
                },
            )))
            .when(can_invite, |this| {
                this.child(item("server-menu-invites", IconName::SettingsLink, "Invites", false).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        close(this, cx);
                        let overlays = Model::global(cx).overlays.clone();
                        overlays.update(cx, |o, cx| o.open_modal(modal::INVITE_MANAGE, cx));
                    },
                )))
            })
            .when(!owner, |this| {
                this.child(div().mx_1p5().my_1().h(px(1.)).bg(t.color_border_divider)).child(
                    item("server-menu-leave", IconName::SettingsLogout, "Leave Server", true).on_click(cx.listener(
                        move |this, _: &ClickEvent, _, cx| {
                            close(this, cx);
                            ShellRequests::leave_server(server, cx);
                        },
                    )),
                )
            }),
    )
}

/// The channel list's context menu (MANAGE_CHANNELS): settings and delete on a row, the create
/// actions on the empty area, then what feature crates registered.
fn channel_context_menu(
    at: Point<Pixels>,
    target: ChannelMenuTarget,
    channels: &[Channel],
    manage_channels: bool,
    expand: NotifMenuExpand,
    cx: &mut Context<ChannelSidebar>,
) -> impl IntoElement + use<> {
    // `w-[220px] rounded-md border border-border bg-bg-light p-[5px] shadow-float` with
    // `ContextMenuItem` rows, in the sidebar's DOM: the chrome's palette.
    let mut menu = ContextMenu::new("channel-menu", at)
        .width(px(220.))
        .sidebar()
        .on_dismiss(cx.listener(|this, _: &DismissEvent, _, cx| this.close_menus(cx)));
    match &target {
        ChannelMenuTarget::Empty { server } => {
            let server = *server;
            for (label, kind) in [
                ("Create Text Channel", ChannelKind::Text),
                ("Create Forum Channel", ChannelKind::Forum),
                ("Create Voice Channel", ChannelKind::Voice),
                ("Create Category", ChannelKind::Category),
            ] {
                menu = menu.entry(MenuItem::new(label).on_click(move |_, _, cx| create_channel(server, kind, None, false, cx)));
            }
        }
        ChannelMenuTarget::Channel { server, channel } => {
            let server = *server;
            let ch_info = channels.iter().find(|c| c.id == *channel);
            let name = ch_info.map(|c| c.name.clone()).unwrap_or_default();
            let is_text = ch_info.is_none_or(|c| matches!(c.kind, ChannelKind::Text | ChannelKind::Forum));
            let id = channel.clone();
            let mut entries: Vec<MenuEntry> = Vec::new();
            if is_text {
                let is_unread = Model::global(cx).read_state.read(cx).is_channel_unread(server, &id);
                let id_read = id.clone();
                entries.push(
                    MenuItem::new("Mark as Read")
                        .icon(IconName::SettingsCheck)
                        .disabled(!is_unread)
                        .on_click(move |_, _, cx| actions::notifications::mark_channel_read(server, id_read.clone(), 0, false, cx))
                        .into(),
                );
                entries.push(MenuEntry::Separator);
                let weak_mute = cx.weak_entity();
                append_mute_entries(
                    &mut entries,
                    NotificationKey::Channel(server, id.clone()),
                    "Mute Channel",
                    "Unmute Channel",
                    expand.mute,
                    Rc::new(move |cx| {
                        let _ = weak_mute.update(cx, |this, cx| {
                            this.menu_expand.mute = !this.menu_expand.mute;
                            cx.notify();
                        });
                    }),
                    cx,
                );
                let weak_level = cx.weak_entity();
                append_level_entries(
                    &mut entries,
                    NotificationKey::Channel(server, id.clone()),
                    true,
                    expand.level,
                    Rc::new(move |cx| {
                        let _ = weak_level.update(cx, |this, cx| {
                            this.menu_expand.level = !this.menu_expand.level;
                            cx.notify();
                        });
                    }),
                    cx,
                );
            }
            if manage_channels {
                if !entries.is_empty() {
                    entries.push(MenuEntry::Separator);
                }
                entries.push(
                    MenuItem::new("Channel Settings")
                        .on_click({
                            let id = id.clone();
                            move |_, _, cx| {
                                let overlays = Model::global(cx).overlays.clone();
                                overlays.update(cx, |o, cx| o.open_channel_settings(id.clone(), cx));
                            }
                        })
                        .into(),
                );
                entries.push(
                    MenuItem::new("Delete Channel")
                        .danger()
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.delete = Some((id.clone(), name.clone(), false));
                            cx.notify();
                        }))
                        .into(),
                );
            }
            menu = menu.entries(entries);
        }
        ChannelMenuTarget::Category { channel, .. } => {
            let name = channels.iter().find(|c| c.id == *channel).map(|c| c.name.clone()).unwrap_or_default();
            let id = channel.clone();
            menu = menu
                .entry(MenuItem::new("Category Settings").on_click({
                    let id = id.clone();
                    move |_, _, cx| {
                        let overlays = Model::global(cx).overlays.clone();
                        overlays.update(cx, |o, cx| o.open_channel_settings(id.clone(), cx));
                    }
                }))
                .entry(
                    MenuItem::new("Delete Category").danger().on_click(cx.listener(
                        move |this, _: &ClickEvent, _, cx| {
                            this.delete = Some((id.clone(), name.clone(), true));
                            cx.notify();
                        },
                    )),
                );
        }
    }
    let extensions = channel_menu_extensions(cx);
    let mut extra: Vec<MenuEntry> = Vec::new();
    for extension in extensions {
        extra.extend(extension(&target, cx));
    }
    menu.entries(extra)
}

#[cfg(test)]
mod member_drag_tests {
    use decibell_model::stores::permissions::Hierarchy;

    use super::can_move_member;

    #[test]
    fn a_drag_starts_only_where_can_move_member_allows_it() {
        // We own the community (uid 1): anyone but ourselves, MOVE_MEMBERS or not.
        let owner = Hierarchy::new(1, 1, &[], None);
        assert!(can_move_member(1, 1, 5, false, &owner));
        assert!(!can_move_member(1, 1, 1, true, &owner), "ourselves");
        assert!(!can_move_member(1, 1, 0, true, &owner), "no uid");
        assert!(!can_move_member(0, 1, 5, true, &owner), "signed out");
        // Someone else owns it (uid 9): never the owner; MOVE_MEMBERS in their channel and the
        // hierarchy both needed (with no roles nobody outranks anybody).
        let member = Hierarchy::new(2, 9, &[], None);
        assert!(!can_move_member(2, 9, 9, true, &member), "the owner");
        assert!(!can_move_member(2, 9, 5, false, &member), "no MOVE_MEMBERS");
        assert!(!can_move_member(2, 9, 5, true, &member), "not above them");
    }

    #[test]
    fn voice_timer_formats_mm_ss_and_hh_mm_ss() {
        use std::time::Duration;
        use super::format_voice_timer;
        assert_eq!(format_voice_timer(Duration::from_secs(0)).as_ref(), "00:00");
        assert_eq!(format_voice_timer(Duration::from_secs(5)).as_ref(), "00:05");
        assert_eq!(format_voice_timer(Duration::from_secs(65)).as_ref(), "01:05");
        assert_eq!(format_voice_timer(Duration::from_secs(3599)).as_ref(), "59:59");
        assert_eq!(format_voice_timer(Duration::from_secs(3600)).as_ref(), "01:00:00");
        assert_eq!(format_voice_timer(Duration::from_secs(3661)).as_ref(), "01:01:01");
        assert_eq!(format_voice_timer(Duration::from_secs(360_000)).as_ref(), "100:00:00");
    }
}
