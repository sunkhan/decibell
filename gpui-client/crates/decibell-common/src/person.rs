//! A person on screen: their avatar (picture or letter) with the presence interest it implies,
//! their name as shown in a community, their status dot and their status message
//! (`components/UserAvatar.tsx`, `hooks/useDisplayName.ts`, `stores/presenceStore.ts`'
//! `usePresence`, `components/StatusMessageText.tsx`).
//!
//! These read the model in `render`; the view that draws them keeps itself current with
//! [`crate::Watch::people`] (names, pictures, statuses and messages of the uids it shows).

use decibell_model::live::presence::DisplayStatus;
use decibell_model::live::presence::avatars::AvatarStatus;
use decibell_model::live::presence::statuses::{ActivityType, StatusMessage, UserActivity};
use decibell_model::stores::community::Role;
use decibell_model::stores::permissions::perm;
use decibell_model::{Model, ServerId, Uid, actions};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, LetterAvatar, Presence, StatusDot};
use gpui::{
    App, Context, Hsla, ImageSource, IntoElement, ObjectFit, RenderOnce, SharedString, Window, div, img, prelude::*,
    px, rgb,
};

/// What people see when nobody named a uid (`"Unknown user"` in the renderer).
pub const UNKNOWN_USER: &str = "Unknown user";

/// The name shown for `uid` (`useUserName`): the current name the servers sent, else `fallback`
/// (the name the caller's record carries), else "Unknown user".
pub fn user_name(uid: Uid, fallback: &SharedString, cx: &App) -> SharedString {
    let name = Model::global(cx).name_of(uid, fallback, cx);
    if name.is_empty() { SharedString::new_static(UNKNOWN_USER) } else { name }
}

/// The name shown for `uid` in a community (`useDisplayName`): their server nickname, else
/// their current name, else `fallback`. `server` none (DMs) skips the nickname. A member the
/// roster hasn't loaded shows their name until a lookup brings the row: call
/// [`want_member`] where such a row is built.
pub fn display_name(server: Option<ServerId>, uid: Uid, fallback: &SharedString, cx: &App) -> SharedString {
    let name = Model::global(cx).display_name(server, uid, fallback, cx);
    if name.is_empty() { SharedString::new_static(UNKNOWN_USER) } else { name }
}

/// Look `uid` up in `server`'s roster when it isn't loaded (`useMemberInterest`): a message author,
/// a voice participant, a profile. Deferred to after the frame, so it can be called while rows
/// are built.
pub fn want_member(server: ServerId, uid: Uid, cx: &mut App) {
    cx.defer(move |cx| {
        if let Some(community) = Model::global(cx).community(server, cx) {
            community.roster.update(cx, |roster, cx| roster.want(uid, cx));
        }
    });
}

/// Keeps a view that shows **one** member's name in a community current, as `useDisplayName` does
/// for each component that calls it: [`NicknameWatch::follow`] looks the member up when the roster
/// hasn't loaded them and notifies the view whenever their nickname there arrives, changes or goes
/// (renames come through [`crate::Watch::people`]). Hold it in the view and call `follow` again when
/// the person or the community changes (a no-op while they are the same). A view that shows many
/// people checks its rows in one roster observer instead (the message list, the audit log).
#[derive(Default)]
pub struct NicknameWatch {
    key: Option<(ServerId, Uid)>,
    _roster: Option<gpui::Subscription>,
}

impl NicknameWatch {
    pub fn follow<V: 'static>(&mut self, server: Option<ServerId>, uid: Uid, cx: &mut Context<V>) {
        let key = server.filter(|_| uid != 0).map(|server| (server, uid));
        if key == self.key {
            return;
        }
        self.key = key;
        self._roster = None;
        let Some((server, uid)) = key else { return };
        want_member(server, uid, cx);
        let Some(community) = Model::global(cx).community(server, cx) else { return };
        let mut nickname = community.roster.read(cx).nickname(uid).cloned();
        // The roster notifies for every delta: only a change of this member's nickname redraws.
        self._roster = Some(cx.observe(&community.roster, move |_, roster, cx| {
            let now = roster.read(cx).nickname(uid).cloned();
            if now != nickname {
                nickname = now;
                cx.notify();
            }
        }));
    }
}

/// Picks the colour of the highest-positioned role with a non-zero colour held by `role_ids`.
pub fn highest_role_color(roles: &[Role], role_ids: &[i64]) -> Option<Hsla> {
    if role_ids.is_empty() {
        return None;
    }
    let top = roles
        .iter()
        .filter(|r| r.color != 0 && role_ids.contains(&r.id))
        .max_by_key(|r| r.position)
        .map(|r| r.color)?;
    role_color(top)
}

/// The colour of `uid`'s highest coloured role in `server`, if any.
pub fn member_role_color(server: ServerId, uid: Uid, cx: &App) -> Option<Hsla> {
    let model = cx.try_global::<Model>()?;
    let community = model.community(server, cx)?;
    let roster = community.roster.read(cx);
    let member = roster.member(uid)?;
    let roles = community.roles.read(cx);
    highest_role_color(roles.list(), &member.role_ids)
}

/// A person's username colour: their highest coloured role in `server`, otherwise white
/// (`color_text_bright`).
pub fn person_name_color(server: Option<ServerId>, uid: Uid, cx: &App) -> Hsla {
    server
        .and_then(|s| member_role_color(s, uid, cx))
        .unwrap_or(cx.theme().color_text_bright)
}

/// A role's colour (`roleColor`, Server Settings): `0xRRGGBB`, `None` for "no colour" (the caller
/// draws its muted token).
pub fn role_color(color: u32) -> Option<Hsla> {
    // A literal by nature: the role's own colour, chosen by its moderators.
    (color != 0).then(|| rgb(color).into())
}

/// `usePresence(uid)`: ourselves as others see us, anyone else from central, the community's
/// online flag standing in until central has answered.
pub fn presence_of(uid: Uid, community_online: bool, cx: &App) -> DisplayStatus {
    let model = Model::global(cx);
    let me = model.auth.read(cx).uid;
    model.live.presence.display(me, uid, community_online, cx)
}

/// The dot for a status (an invisible user is drawn offline, as the renderer's `StatusDot` does).
pub fn dot_presence(status: DisplayStatus) -> Presence {
    match status {
        DisplayStatus::Online => Presence::Online,
        DisplayStatus::Away => Presence::Away,
        DisplayStatus::Dnd => Presence::Dnd,
        DisplayStatus::Offline | DisplayStatus::Invisible => Presence::Offline,
    }
}

/// `useStatusMessage(uid)`: ours always, others' only while they are visible.
pub fn status_message_of(uid: Uid, cx: &App) -> Option<StatusMessage> {
    let model = Model::global(cx);
    let me = model.auth.read(cx).uid;
    model.live.presence.message(me, uid, cx).cloned()
}

/// Primary live activity for `uid`: ours when not invisible, others' while visible.
pub fn activity_of(uid: Uid, cx: &App) -> Option<UserActivity> {
    let model = Model::global(cx);
    let me = model.auth.read(cx).uid;
    model.live.presence.activity(me, uid, cx).cloned()
}

/// All concurrent live activities for `uid` in precedence order (primary first).
pub fn activities_of(uid: Uid, cx: &App) -> Vec<UserActivity> {
    let model = Model::global(cx);
    let me = model.auth.read(cx).uid;
    model.live.presence.activities(me, uid, cx).to_vec()
}

/// Whether `uid` is currently streaming in a channel the local user is allowed to view
/// (or in our active DM call, or our own live stream).
pub fn is_streaming(uid: Uid, cx: &App) -> bool {
    let model = Model::global(cx);
    if uid != 0 && model.auth.read(cx).uid == uid && model.live.voice.own_stream.read(cx).is_live() {
        return true;
    }
    let streams = model.live.voice.streams.read(cx);
    if streams.is_live_in_call(uid) {
        return true;
    }
    streams
        .of_user(uid)
        .is_some_and(|loc| model.channel_permission(loc.server, &loc.channel, perm::VIEW_CHANNEL, cx))
}

/// Icon representing an activity's category.
pub fn activity_icon(kind: ActivityType) -> IconName {
    match kind {
        ActivityType::Playing => IconName::SettingsGamepad,
        ActivityType::Listening => IconName::SettingsMusic,
        ActivityType::Watching => IconName::ActivityWatching,
        ActivityType::Competing => IconName::ActivityCompeting,
    }
}

/// Resolved vector glyph for an activity, honoring any user-chosen `|icon=<kind>` tag
/// carried on `activity.app_id` (for registered software/apps) before falling back to
/// [`activity_icon`].
pub fn activity_glyph(activity: &UserActivity) -> IconName {
    if let Some((_, tag)) = activity.app_id.rsplit_once("|icon=") {
        match tag {
            "app" => return IconName::ActivityApp,
            "code" => return IconName::ActivityCode,
            "creative" => return IconName::ActivityCreative,
            "music" => return IconName::SettingsMusic,
            "game" => return IconName::SettingsGamepad,
            _ => {}
        }
    }
    activity_icon(activity.activity_type)
}

/// Current wall-clock time as Unix seconds.
pub fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Formats an elapsed or total duration in seconds as `MM:SS` or `HH:MM:SS`.
pub fn format_activity_duration(secs: i64) -> String {
    let total = secs.max(0);
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// The avatar's status dot: on a disc of `ring` (the surface behind it), `size` px
/// (`avatar-dot`: 13 px × the list density), at the avatar's bottom-right corner (`-bottom-px
/// -right-px`).
#[derive(Clone, Copy)]
pub struct AvatarDot {
    pub status: DisplayStatus,
    pub ring: Hsla,
    pub size: f32,
    pub ring_width: f32,
}

impl AvatarDot {
    pub fn new(status: DisplayStatus, ring: Hsla, size: f32) -> Self {
        Self { status, ring, size, ring_width: 2.5 }
    }

    pub fn ring_width(mut self, width: f32) -> Self {
        self.ring_width = width;
        self
    }
}

/// Holds a uid in the presence watch set (and fetches its picture) while an avatar showing it is
/// drawn in consecutive frames; released when it stops being drawn.
struct Interest;

impl Interest {
    fn new(uid: Uid, cx: &mut Context<Self>) -> Self {
        cx.defer(move |cx| {
            actions::presence::retain([uid], cx);
            fetch_if_idle(uid, cx);
        });
        cx.on_release(move |_, cx| actions::presence::release([uid], cx)).detach();
        Interest
    }
}

fn fetch_if_idle(uid: Uid, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    let avatars = model.live.presence.avatars.clone();
    if avatars.read(cx).get(uid).is_some_and(|e| e.status == AvatarStatus::Idle) {
        avatars.update(cx, |a, cx| a.fetch_if_needed(uid, cx));
    }
}

/// The self-fetching avatar (`UserAvatar`): the picture when the avatar store has it, the letter
/// avatar meanwhile (loading, missing, failed, unknown). While drawn it keeps the uid in the
/// presence watch set, so central sends the person's status, renames and picture changes, and it
/// asks for a picture whose version is known but not loaded. Optionally with the status dot.
///
/// ```ignore
/// UserAvatar::new(member.uid, &member.username, 34. * row_scale)
///     .dot(AvatarDot::new(presence_of(uid, member.is_online, cx), theme.color_bg_tertiary, 13. * row_scale))
/// ```
///
/// Its element id is `("user-avatar", uid)` under the nearest ancestor with an id: give list rows
/// their own ids. The view drawing it watches [`crate::Watch::people`].
#[derive(IntoElement)]
pub struct UserAvatar {
    uid: Uid,
    name: SharedString,
    size: f32,
    dot: Option<AvatarDot>,
    dimmed: bool,
}

impl UserAvatar {
    /// `name`: the name the caller has for them (the letter until the users store knows the
    /// current one). `size` in px: multiply by the list density where the renderer's row
    /// publishes `--avatar-scale`.
    pub fn new(uid: Uid, name: impl Into<SharedString>, size: f32) -> Self {
        Self { uid, name: name.into(), size, dot: None, dimmed: false }
    }

    pub fn dot(mut self, dot: AvatarDot) -> Self {
        self.dot = Some(dot);
        self
    }

    /// `opacity-[0.62]` on the avatar and its dot (offline members).
    pub fn dimmed(mut self, dimmed: bool) -> Self {
        self.dimmed = dimmed;
        self
    }
}

impl RenderOnce for UserAvatar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let uid = self.uid;
        let size = px(self.size);
        let face = match cx.try_global::<Model>().cloned() {
            Some(model) => {
                let shown = model.name_of(uid, &self.name, cx);
                if uid > 0 {
                    window.use_keyed_state(("user-avatar", uid as u64), cx, |_, cx| Interest::new(uid, cx));
                }
                let entry = model.live.presence.avatars.read(cx).get(uid);
                match entry.map(|e| (e.status, e.image.clone())) {
                    Some((AvatarStatus::Loaded, Some(image))) => {
                        let cache = crate::shared_image_cache(cx);
                        // The letter covers the frames GPUI spends decoding the picture (its
                        // first show, or after the cache dropped it): `img()` alone draws nothing
                        // until the decode ends. Asking the cache here also starts the decode and
                        // redraws this view when it ends; `img` then draws the same entry.
                        let decoded = cache.update(cx, |cache, cx| cache.load_image(&image, window, cx));
                        let ready = matches!(decoded, Some(Ok(_)));
                        if decibell_harness::probes::enabled() {
                            let face = if ready { "picture" } else { "letter" };
                            decibell_harness::probes::text_each(format!("user-avatar:{uid}"), &SharedString::new_static(face));
                        }
                        if ready {
                            img(ImageSource::Image(image))
                                .image_cache(&cache)
                                .size(size)
                                .flex_none()
                                .object_fit(ObjectFit::Cover)
                                .rounded(cx.theme().avatar_radius(size))
                                .into_any_element()
                        } else {
                            LetterAvatar::new(uid, shown, self.size).into_any_element()
                        }
                    }
                    status => {
                        // A version announced since the last fetch: fetch it now that it shows.
                        if matches!(status, Some((AvatarStatus::Idle, _))) {
                            cx.defer(move |cx| fetch_if_idle(uid, cx));
                        }
                        LetterAvatar::new(uid, shown, self.size).into_any_element()
                    }
                }
            }
            None => LetterAvatar::new(uid, self.name, self.size).into_any_element(),
        };
        let Some(dot) = self.dot else {
            return div().flex_none().when(self.dimmed, |this| this.opacity(0.62)).child(face);
        };
        div()
            .relative()
            .flex_none()
            .size(size)
            .when(self.dimmed, |this| this.opacity(0.62))
            .child(face)
            .child(
                div().absolute().bottom(px(-1.)).right(px(-1.)).child(
                    StatusDot::new(dot_presence(dot.status), dot.ring).size(dot.size).ring_width(dot.ring_width),
                ),
            )
    }
}

/// A custom status message (`StatusMessageText`): its emoji, then its text, every emoji drawn as
/// Twemoji (`emoji_size`, default 14 px), on one line cut with "…" whose whole text shows on
/// hover (the renderer's `title`), or wrapped ([`StatusMessageText::wrap`]: the profile cards).
/// The caller gives the line's font, size and colour (`font-meta text-micro text-text-muted` in
/// lists).
#[derive(IntoElement)]
pub struct StatusMessageText {
    message: StatusMessage,
    font: FontRole,
    size: f32,
    line_height: Option<f32>,
    color: Option<Hsla>,
    emoji_size: f32,
    wrap: bool,
}

impl StatusMessageText {
    pub fn new(message: StatusMessage) -> Self {
        Self { message, font: FontRole::Meta, size: 11., line_height: None, color: None, emoji_size: 14., wrap: false }
    }

    pub fn font(mut self, font: FontRole) -> Self {
        self.font = font;
        self
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }

    pub fn line_height(mut self, px: f32) -> Self {
        self.line_height = Some(px);
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    /// The emoji's size, px (`emojiSize`).
    pub fn emoji_size(mut self, px: f32) -> Self {
        self.emoji_size = px;
        self
    }

    /// Wrap instead of truncating to one line (`wrap`: `whitespace-pre-wrap break-words`, no
    /// hover text).
    pub fn wrap(mut self) -> Self {
        self.wrap = true;
        self
    }
}

/// The text a status message reads as: `"<emoji> <text>"`, either part optional.
pub fn status_line(message: &StatusMessage) -> SharedString {
    match (message.emoji.is_empty(), message.text.is_empty()) {
        (false, false) => format!("{} {}", message.emoji, message.text).into(),
        (false, true) => message.emoji.clone(),
        _ => message.text.clone(),
    }
}

impl RenderOnce for StatusMessageText {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut label = Label::new(status_line(&self.message))
            .font(self.font)
            .size(self.size)
            .color(self.color.unwrap_or(cx.theme().color_text_muted))
            .emoji(self.emoji_size);
        label = if self.wrap { label.pre_wrap() } else { label.truncate() };
        if let Some(line_height) = self.line_height {
            label = label.line_height(line_height);
        }
        // A cut line reads in full on hover: the text, as the renderer's `title` (no emoji).
        let title = (!self.wrap && !self.message.text.is_empty()).then(|| self.message.text.clone());
        div()
            .id("status-message")
            .min_w_0()
            .when_some(title, |this, title| this.tooltip(decibell_ui::title_tooltip(title)))
            .child(label)
    }
}

/// Compact single-line activity indicator for member rows, friends, user panel, and DM headers:
/// subtle category icon + muted verb + emphasized activity name (`Playing Elden Ring`).
#[derive(IntoElement)]
pub struct ActivityLine {
    activity: UserActivity,
    font: FontRole,
    size: f32,
    line_height: Option<f32>,
    color: Option<Hsla>,
    icon_size: f32,
}

impl ActivityLine {
    pub fn new(activity: UserActivity) -> Self {
        Self {
            activity,
            font: FontRole::Meta,
            size: 11.,
            line_height: None,
            color: None,
            icon_size: 14.,
        }
    }

    pub fn font(mut self, font: FontRole) -> Self {
        self.font = font;
        self
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }

    pub fn line_height(mut self, px: f32) -> Self {
        self.line_height = Some(px);
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    pub fn icon_size(mut self, px: f32) -> Self {
        self.icon_size = px;
        self
    }
}

impl RenderOnce for ActivityLine {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let (muted, strong, accent) = {
            let theme = cx.theme();
            (self.color.unwrap_or(theme.color_text_muted), theme.color_text_secondary, theme.color_accent)
        };
        let show_verb = self.activity.activity_type != ActivityType::Playing;
        let verb = self.activity.activity_type.verb();
        let mut tip = if show_verb {
            format!("{verb} {}", self.activity.name)
        } else {
            self.activity.name.to_string()
        };
        if !self.activity.details.is_empty() {
            tip.push('\n');
            tip.push_str(&self.activity.details);
        }
        if !self.activity.state.is_empty() {
            tip.push('\n');
            tip.push_str(&self.activity.state);
        }
        let mut name_label = Label::new(self.activity.name.clone())
            .font(self.font)
            .size(self.size)
            .weight(600.)
            .color(strong)
            .truncate();
        if let Some(lh) = self.line_height {
            name_label = name_label.line_height(lh);
        }
        let icon_el = Icon::new(activity_glyph(&self.activity))
            .size(px(self.icon_size))
            .color(accent);
        div()
            .id("activity-line")
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .tooltip(decibell_ui::title_tooltip(tip))
            .child(icon_el)
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .when(show_verb, |this| {
                        let mut verb_label = Label::new(SharedString::from(format!("{verb}\u{a0}")))
                            .font(self.font)
                            .size(self.size)
                            .color(muted)
                            .nowrap();
                        if let Some(lh) = self.line_height {
                            verb_label = verb_label.line_height(lh);
                        }
                        this.child(div().flex_none().child(verb_label))
                    })
                    .child(div().min_w_0().flex_1().child(name_label)),
            )
    }
}

/// Compact activity icon badge with a hover tooltip naming the activity.
/// Draws the category glyph by default (for list rows and user panels); call
/// [`ActivityBadge::show_app_icon`] (voice channel rows) to show the extracted game/app icon.
#[derive(IntoElement)]
pub struct ActivityBadge {
    id: gpui::ElementId,
    activity: UserActivity,
    size: f32,
    glyph_size: f32,
    color: Option<Hsla>,
    show_app_icon: bool,
}

impl ActivityBadge {
    pub fn new(id: impl Into<gpui::ElementId>, activity: UserActivity) -> Self {
        Self {
            id: id.into(),
            activity,
            size: 18.,
            glyph_size: 14.,
            color: None,
            show_app_icon: false,
        }
    }

    /// Size of the extracted game/app icon in px (when [`Self::show_app_icon`] is enabled).
    pub fn size(mut self, px: f32) -> Self {
        self.size = px;
        self
    }

    /// Size of the category glyph in px.
    pub fn glyph_size(mut self, px: f32) -> Self {
        self.glyph_size = px;
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    /// Show the extracted game/app image when available (used in voice channel rows).
    pub fn show_app_icon(mut self) -> Self {
        self.show_app_icon = true;
        self
    }
}

fn activity_tooltip_text(activity: &UserActivity) -> String {
    let mut tip = if activity.activity_type == ActivityType::Playing {
        activity.name.to_string()
    } else {
        format!("{} {}", activity.activity_type.verb(), activity.name)
    };
    if !activity.details.is_empty() {
        tip.push('\n');
        tip.push_str(&activity.details);
    }
    if !activity.state.is_empty() {
        tip.push('\n');
        tip.push_str(&activity.state);
    }
    tip
}

impl RenderOnce for ActivityBadge {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or_else(|| cx.theme().color_accent);
        let tip = activity_tooltip_text(&self.activity);
        let glyph = activity_glyph(&self.activity);
        let radius = if self.size >= 16. { px(4.) } else { px(3.) };
        let icon_el = if self.show_app_icon {
            activity_icon_element(
                self.activity.icon.as_ref(),
                glyph,
                self.glyph_size,
                self.size,
                radius,
                color,
                window,
                cx,
            )
        } else {
            Icon::new(glyph).size(px(self.glyph_size)).color(color).into_any_element()
        };
        let slot = if self.show_app_icon {
            self.size.max(self.glyph_size)
        } else {
            self.glyph_size
        };
        div()
            .id(self.id)
            .size(px(slot))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .tooltip(decibell_ui::title_tooltip(tip))
            .child(icon_el)
    }
}

/// Compact blue broadcast-waves badge for lists and user panels when a user is streaming
/// live in a voice channel or DM call.
#[derive(IntoElement)]
pub struct StreamingBadge {
    id: gpui::ElementId,
    size: f32,
}

impl StreamingBadge {
    pub fn new(id: impl Into<gpui::ElementId>) -> Self {
        Self { id: id.into(), size: 14. }
    }

    pub fn size(mut self, px: f32) -> Self {
        self.size = px;
        self
    }
}

impl RenderOnce for StreamingBadge {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .id(self.id)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .tooltip(decibell_ui::title_tooltip("Streaming"))
            .child(Icon::new(IconName::ActivityStreaming).size(px(self.size)).color(cx.theme().color_accent))
    }
}

/// Compact single-line `"Streaming"` indicator for member rows, friends, user panel, and DM headers
/// when a user is live without a custom status or detected activity.
#[derive(IntoElement)]
pub struct StreamingLine {
    font: FontRole,
    size: f32,
    line_height: Option<f32>,
    icon_size: f32,
}

impl StreamingLine {
    pub fn new() -> Self {
        Self { font: FontRole::Meta, size: 11., line_height: None, icon_size: 14. }
    }

    pub fn font(mut self, font: FontRole) -> Self {
        self.font = font;
        self
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }

    pub fn line_height(mut self, px: f32) -> Self {
        self.line_height = Some(px);
        self
    }

    pub fn icon_size(mut self, px: f32) -> Self {
        self.icon_size = px;
        self
    }
}

impl Default for StreamingLine {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for StreamingLine {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let mut label = Label::new("Streaming")
            .font(self.font)
            .size(self.size)
            .weight(600.)
            .color(theme.color_text_secondary)
            .truncate();
        if let Some(lh) = self.line_height {
            label = label.line_height(lh);
        }
        div()
            .id("streaming-line")
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .tooltip(decibell_ui::title_tooltip("Streaming"))
            .child(Icon::new(IconName::ActivityStreaming).size(px(self.icon_size)).color(theme.color_accent))
            .child(div().min_w_0().flex_1().child(label))
    }
}

/// Renders the activity's extracted game/app icon through the shared GPUI image cache,
/// falling back cleanly to the category glyph while decoding or when no icon is present.
#[allow(clippy::too_many_arguments)]
fn activity_icon_element(
    image: Option<&std::sync::Arc<gpui::Image>>,
    fallback: IconName,
    glyph_size: f32,
    image_size: f32,
    radius: gpui::Pixels,
    glyph_color: Hsla,
    window: &mut Window,
    cx: &mut App,
) -> gpui::AnyElement {
    if let Some(image) = image {
        let cache = crate::shared_image_cache(cx);
        let decoded = cache.update(cx, |cache, cx| cache.load_image(image, window, cx));
        if matches!(decoded, Some(Ok(_))) {
            return img(ImageSource::Image(image.clone()))
                .image_cache(&cache)
                .size(px(image_size))
                .flex_none()
                .object_fit(ObjectFit::Contain)
                .rounded(radius)
                .into_any_element();
        }
    }
    Icon::new(fallback).size(px(glyph_size)).color(glyph_color).into_any_element()
}

/// Rich activity card for profile popups, DM profile sidebars, full profile modals, and the
/// Settings → Activity live preview. Call [`ActivityCard::flush`] when rendering directly inside
/// a hairline-separated container (profile popup / sidebar) without an outer card box.
#[derive(IntoElement)]
pub struct ActivityCard {
    activity: UserActivity,
    now_unix: i64,
    flush: bool,
}

impl ActivityCard {
    pub fn new(activity: UserActivity, now_unix: i64) -> Self {
        Self { activity, now_unix, flush: false }
    }

    /// Render without an outer bordered card container (for hairline-separated popups and sidebars).
    pub fn flush(mut self) -> Self {
        self.flush = true;
        self
    }
}

impl RenderOnce for ActivityCard {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let a = &self.activity;
        let cached_icon = a.icon.as_ref().and_then(|image| {
            let cache = crate::shared_image_cache(cx);
            let decoded = cache.update(cx, |cache, cx| cache.load_image(image, window, cx));
            matches!(decoded, Some(Ok(_))).then(|| (image.clone(), cache))
        });
        let t = cx.theme();
        let is_listening = a.activity_type == ActivityType::Listening;

        let title: SharedString = if is_listening && !a.details.is_empty() {
            a.details.clone()
        } else {
            a.name.clone()
        };
        let line2: Option<SharedString> = if is_listening && !a.details.is_empty() {
            match (a.state.is_empty(), a.large_text.is_empty()) {
                (false, false) => Some(SharedString::from(format!("{} · {}", a.state, a.large_text))),
                (false, true) => Some(a.state.clone()),
                (true, false) => Some(a.large_text.clone()),
                (true, true) => Some(SharedString::from(format!("Listening to {}", a.name))),
            }
        } else if !a.details.is_empty() {
            Some(a.details.clone())
        } else {
            Some(SharedString::new_static(a.activity_type.verb()))
        };
        let line3: Option<SharedString> = if is_listening {
            None
        } else {
            (!a.state.is_empty()).then(|| a.state.clone())
        };

        let has_progress = a.started_at > 0 && a.ends_at > a.started_at;
        let elapsed_secs = if a.started_at > 0 {
            (self.now_unix - a.started_at).max(0)
        } else {
            0
        };

        let progress_el = if has_progress {
            let total = (a.ends_at - a.started_at).max(1);
            let clamped = elapsed_secs.min(total);
            let ratio = (clamped as f32 / total as f32).clamp(0.0, 1.0);
            Some(
                div()
                    .pt_0p5()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .h(px(2.5))
                            .w_full()
                            .overflow_hidden()
                            .rounded_full()
                            .bg(t.color_bg_lighter)
                            .child(div().h_full().w(gpui::relative(ratio)).rounded_full().bg(t.color_accent)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Label::new(format_activity_duration(clamped))
                                    .font(FontRole::Mono)
                                    .tabular()
                                    .size(10.5)
                                    .color(t.color_text_muted),
                            )
                            .child(
                                Label::new(format_activity_duration(total))
                                    .font(FontRole::Mono)
                                    .tabular()
                                    .size(10.5)
                                    .color(t.color_text_muted),
                            ),
                    ),
            )
        } else {
            None
        };

        let elapsed_badge = (!has_progress && a.started_at > 0).then(|| {
            Label::new(format_activity_duration(elapsed_secs))
                .font(FontRole::Mono)
                .tabular()
                .size(11.)
                .color(t.color_text_muted)
                .nowrap()
        });

        let badge = if let Some((image, cache)) = cached_icon {
            div()
                .flex_none()
                .flex()
                .size(px(40.))
                .items_center()
                .justify_center()
                .overflow_hidden()
                .rounded(t.radius_lg)
                .child(
                    img(ImageSource::Image(image))
                        .image_cache(&cache)
                        .size(px(40.))
                        .object_fit(ObjectFit::Contain)
                        .rounded(t.radius_lg),
                )
        } else {
            div()
                .flex_none()
                .flex()
                .size(px(40.))
                .items_center()
                .justify_center()
                .rounded(t.radius_lg)
                .bg(t.color_accent_soft)
                .child(Icon::new(activity_glyph(a)).size(px(19.)).color(t.color_accent_bright))
        };

        div()
            .flex()
            .flex_col()
            .gap_2()
            .when(!self.flush, |this| {
                this.rounded(t.radius_lg)
                    .border_1()
                    .border_color(t.color_border_divider)
                    .bg(t.color_bg_dark)
                    .px_3()
                    .py_2p5()
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(badge)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .min_w_0()
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Label::new(title)
                                                .font(FontRole::Sans)
                                                .size(13.5)
                                                .weight(600.)
                                                .color(t.color_text_bright)
                                                .truncate(),
                                        ),
                                    )
                                    .when_some(elapsed_badge, |row, elapsed| row.child(div().flex_none().child(elapsed))),
                            )
                            .when_some(line2, |this, s| {
                                this.child(Label::new(s).font(FontRole::Sans).size(12.).color(t.color_text_secondary).truncate())
                            })
                            .when_some(line3, |this, s| {
                                this.child(Label::new(s).font(FontRole::Sans).size(11.5).color(t.color_text_muted).truncate())
                            }),
                    ),
            )
            .children(progress_el)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_duration_formats_cleanly() {
        assert_eq!(format_activity_duration(-5), "00:00");
        assert_eq!(format_activity_duration(0), "00:00");
        assert_eq!(format_activity_duration(65), "01:05");
        assert_eq!(format_activity_duration(3661), "01:01:01");
    }

    fn role(id: i64, position: i32, color: u32) -> Role {
        Role {
            id,
            name: format!("role-{id}").into(),
            color,
            position,
            permissions: 0,
            is_default: position == 0,
            manage_each_other: false,
            member_count: 1,
            mentionable: false,
        }
    }

    #[test]
    fn highest_role_color_picks_most_senior_colored_role() {
        let roles = vec![role(3, 30, 0), role(2, 20, 0x3b82f6), role(1, 10, 0xef4444), role(0, 0, 0)];
        // Uncolored role at position 30 is skipped in favor of colored role at position 20.
        assert_eq!(highest_role_color(&roles, &[1, 2, 3]), role_color(0x3b82f6));
        // Only uncolored roles (or no roles): None (caller falls back to white).
        assert_eq!(highest_role_color(&roles, &[3]), None);
        assert_eq!(highest_role_color(&roles, &[]), None);
        // Single colored role: picks its color.
        assert_eq!(highest_role_color(&roles, &[1]), role_color(0xef4444));
    }

    #[gpui::test]
    fn is_streaming_respects_channel_view_permission(cx: &mut gpui::TestAppContext) {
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
            owner_name: "user".into(),
            has_audio: false,
            width: 1920,
            height: 1080,
            fps: 60,
            current_codec: VideoCodec::H264Hw,
            enforced_codec: VideoCodec::Unknown,
            watcher_count: 0,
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
                s.call_started(mk_stream(40), cx);
            });
        });

        cx.update(|cx| {
            assert!(is_streaming(10, cx), "visible voice channel stream is shown");
            assert!(!is_streaming(20, cx), "channel without VIEW_CHANNEL hides streaming status");
            assert!(!is_streaming(30, cx), "unlisted/hidden channel hides streaming status");
            assert!(is_streaming(40, cx), "active DM call stream is shown");
        });
    }
}
