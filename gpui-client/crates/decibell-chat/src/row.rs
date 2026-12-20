//! One message row, laid out once and painted from that layout every frame.
//!
//! [`RowLayout::build`] turns a message and its facts into everything a frame needs: the exact
//! height (Blink's, in 1/64 px), the body's [`RichLayout`], the header's label layouts, the code
//! blocks' geometry and the boxes of the slots. [`RowLayout::paint`] draws it with quads and the
//! text engine's own paint calls: no elements, no layout, no shaping, no allocation.
//! [`RowLayout::hit`] says what is under a point (a caret position, a link, a button).
//!
//! The geometry is `MessageBubble.tsx` / `ReplyPreview.tsx` / `CodeBlock.tsx` / `MathTex.tsx`,
//! class by class; the constants are in [`crate::style`].

use std::rc::Rc;
use std::sync::Arc;

use decibell_attachments::AttachmentKind;
use decibell_highlight::Language;
use decibell_model::chat::{DecryptError, Message, RowFacts};
use decibell_model::regional::{Date, Regional};
use decibell_model::stores::settings::TimeFormat;
use decibell_model::{Model, ServerId, Uid};
use decibell_richtext::{Document, MentionKind, ParseOptions, SpanKind};
use decibell_text::{
    Engine, Formula, Layout, Math, PaintOptions, ResolvedMention, RichContent, RichLayout, RichPaint, RichPos, RichSelection, SlotKind, Wrapping,
};
use decibell_ui::IconName;
use gpui::{
    App, Bounds, BorderStyle, Corners, Edges, Hsla, Pixels, Point, RenderImage, SharedString, TransformationMatrix, Window, fill,
    linear_color_stop, linear_gradient, point, px, quad, size, transparent_black,
};

use crate::media::{MediaBox, MediaBoxKind, SlotSpace, attachment_boxes};
use crate::style::*;

/// A caret somewhere in a row. Parts are ordered as they read: the sender's name, the time, the
/// body (the first two exist only in a row that opens a group).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct RowPos {
    pub part: Part,
    pub pos: RichPos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Part {
    #[default]
    Name,
    Time,
    Body,
}

impl RowPos {
    pub const START: RowPos = RowPos { part: Part::Name, pos: RichPos { block: 0, offset: 0, affinity: decibell_text::Affinity::Downstream } };
    pub const END: RowPos =
        RowPos { part: Part::Body, pos: RichPos { block: u32::MAX, offset: u32::MAX, affinity: decibell_text::Affinity::Upstream } };

    fn at(part: Part, offset: u32) -> RowPos {
        RowPos { part, pos: RichPos { block: 0, offset, ..RichPos::default() } }
    }
}

/// A row action button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowAction {
    QuickReact(u8),
    React,
    Copy,
    Reply,
    Edit,
    Delete,
}

/// What is under the pointer in a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Target {
    /// Row chrome: nothing to click.
    #[default]
    None,
    /// Selectable text (the I-beam).
    Text,
    /// A link in the body (its span index).
    Link(u32),
    /// A user mention (`<@uid>`) in the body: opens the user's profile popup.
    MentionUser(Uid),
    /// An unrevealed inline spoiler in the body (its 1-based group id).
    Spoiler(u16),
    /// The sender's name or avatar: the profile popup (left), the user menu (right).
    Sender,
    /// The quoted line: jump to the parent.
    ReplyLine,
    /// The message's time (the header's, or a grouped row's hover time): the full date and
    /// time as its `title`.
    Time,
    /// A Twemoji in the body (its span index): the emoji info popover.
    Emoji(u32),
    /// The name in the quoted line: the parent author's profile.
    ReplyName,
    Action(RowAction),
    /// A code block's copy button / expand bar / body (its span index).
    CodeCopy(u32),
    CodeToggle(u32),
    CodeBody(u32),
    /// A media placeholder.
    Media,
    /// Inline child thread preview card beneath a starter message.
    ThreadCard,
    /// A reaction pill under the message (index into `RowLayout::reactions_layout`).
    Reaction(u16),
    /// The trailing `+` add-reaction button next to reaction pills.
    AddReaction,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowHit {
    pub target: Target,
    /// The nearest caret, for a selection.
    pub pos: RowPos,
}

/// The replied-to message as the row shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct ReplySpec {
    pub parent: i64,
    /// `None`: the parent was deleted.
    pub author: Option<(Uid, SharedString, SharedString)>,
    pub content: SharedString,
    pub kinds: Arc<[AttachmentKind]>,
}

/// A row drawn as a notice card instead of a message bubble: `DmChatPanel`'s two legacy refusal
/// strings from central (`ErrorCard`: the warning glyph in its circle, the lead in
/// `font-medium text-warning`, then the text). The list source decides
/// ([`crate::ListSource::notice`]).
#[derive(Clone, Debug, PartialEq)]
pub struct RowNotice {
    pub lead: SharedString,
    pub text: SharedString,
}

/// Preview data for a thread card (live metadata + Row 2 author/snippet/activity).
pub struct ThreadPreviewSpec {
    pub name: Option<SharedString>,
    pub message_count: Option<i32>,
    pub archived: Option<bool>,
    pub locked: Option<bool>,
    pub author_uid: Uid,
    pub author_name: SharedString,
    pub author_account: SharedString,
    pub author_color: Hsla,
    pub avatar_color: Hsla,
    pub snippet: SharedString,
    pub has_message: bool,
    pub activity_at: i64,
}

/// What a row is built from, beyond the message: everything the list resolved from the model.
pub struct RowSpec<'a> {
    pub message: &'a Arc<Message>,
    pub facts: RowFacts,
    pub server: Option<ServerId>,
    /// The name as shown (nickname) and the account name (the avatar letter, the colour hash).
    pub display_name: SharedString,
    pub user_name: SharedString,
    pub name_color: Hsla,
    pub avatar_color: Hsla,
    pub reply: Option<ReplySpec>,
    /// (name colour, avatar colour) of the parent's author.
    pub reply_colors: (Hsla, Hsla),
    /// Live preview for a row that carries a thread card / announcement.
    pub thread_preview: Option<ThreadPreviewSpec>,
    /// Bit `n`: the row's `n`-th code block is expanded.
    pub expanded: u64,
    /// A message that is only a media link whose preview resolved to an image hides its text.
    pub text_hidden: bool,
    pub editing: bool,
    /// The height the editor slot reserves while editing.
    pub editor_height: f32,
    pub today: i32,
    pub time_format: TimeFormat,
    pub space: SlotSpace,
    /// Heights of the attachments / inflight / embeds slots when a crate fills them.
    pub slot_heights: [Option<f32>; 3],
    /// Draw the row as a notice card (no avatar, header, actions or slots).
    pub notice: Option<RowNotice>,
    /// True when this message mentions the local user (directly, by role, or @everyone/@here).
    pub mentioned_me: bool,
    /// True when the horizontal `"NEW"` unread divider renders immediately above this row.
    pub unread_divider: bool,
    /// True when the local user may add new reactions (reserves the trailing `+` pill slot).
    pub can_react: bool,
}

/// A fenced code block's box (CodeBlock.tsx).
pub struct CodeBlockLayout {
    pub span: u32,
    /// px from the body's top (the slot's `y`, margins included).
    pub y: f32,
    /// The whole slot's height (margins included).
    pub height: f32,
    /// The top margin: `my-1`, or 0 when it collapsed into the block before it.
    pub margin_top: f32,
    /// The bordered box's width.
    pub width: f32,
    pub lines: usize,
    pub collapsible: bool,
    pub expanded: bool,
    /// The `<pre>`'s box height (padding and a horizontal bar included).
    pub pre_height: f32,
    pub hbar: bool,
    pub vbar: bool,
    pub language: Option<Language>,
    pub label: Rc<Layout>,
    pub foot: Option<Rc<Layout>>,
    pub text: Rc<Layout>,
    pub highlighted: bool,
}

/// A display formula's box (MathTex.tsx).
pub struct MathBlockLayout {
    pub span: u32,
    pub y: f32,
    pub height: f32,
    pub margin_top: f32,
    pub formula: Option<Rc<Math>>,
    /// A TeX error: the source in the error colour.
    pub fallback: Option<Rc<Layout>>,
}

struct ReplyLine {
    avatar_letter: Option<Rc<Layout>>,
    name: Option<Rc<Layout>>,
    snippet: Option<Rc<Layout>>,
    glyph: Option<IconName>,
    name_color: Hsla,
    avatar_color: Hsla,
    author: Uid,
    /// The author's name as shown (a nickname may arrive, or change, later) and their account
    /// name (what that name falls back to).
    shown: SharedString,
    account: SharedString,
    /// x of the name, the snippet and the glyph, from the reply box's left.
    name_x: f32,
    snippet_x: f32,
    glyph_x: f32,
}

enum Body {
    None,
    Rich { layout: Rc<RichLayout>, document: Rc<Document> },
    /// A sealed message this device couldn't open: the lock and one muted line.
    Notice { layout: Rc<Layout> },
    /// The inline editor's reserved box.
    Editor { height: f32 },
    /// A notice card: its box ([x, y, w, h] from the bubble's top) and its paragraph.
    Card { card: [f32; 4], layout: Rc<Layout> },
}

struct ThreadCardLayout {
    /// `[x, y, w, h]` relative to `bubble_y`.
    bounds: [f32; 4],
    archived: bool,
    locked: bool,
    /// True when rendered as a standalone "started a thread" announcement row with gutter icon + spine.
    announcement: bool,
    /// Header sentence parts for announcement rows (`" started a thread: "`, thread name, `"."`).
    header_verb: Option<Rc<Layout>>,
    header_title: Option<Rc<Layout>>,
    header_dot: Option<Rc<Layout>>,
    header_verb_x: f32,
    header_title_x: f32,
    header_dot_x: f32,
    /// Width inserted between the sender name and timestamp on the header line.
    header_extra_w: f32,
    /// Row 1 inside the preview box: bold thread title + accent message count.
    name: Rc<Layout>,
    count: Rc<Layout>,
    count_x: f32,
    row1_h: f32,
    /// Row 2 inside the preview box: mini avatar + author + snippet + relative time.
    preview_uid: Uid,
    preview_shown: SharedString,
    preview_account: SharedString,
    preview_name_color: Hsla,
    preview_avatar_color: Hsla,
    preview_avatar_letter: Option<Rc<Layout>>,
    preview_name: Option<Rc<Layout>>,
    preview_snippet: Option<Rc<Layout>>,
    preview_has_msg: bool,
    preview_time: Option<Rc<Layout>>,
    preview_name_x: f32,
    preview_snippet_x: f32,
    preview_time_x: f32,
    row2_y: f32,
    row2_h: f32,
}

/// Layout of one rendered reaction pill beneath a message (row-local coordinates).
#[derive(Clone)]
pub struct ReactionPillLayout {
    pub emoji: SharedString,
    pub asset: Option<decibell_richtext::EmojiAsset>,
    pub count: i32,
    pub me: bool,
    pub count_layout: Rc<Layout>,
    pub fallback_emoji_layout: Option<Rc<Layout>>,
    /// `[x, y, w, h]` relative to `bubble_y`.
    pub bounds: [f32; 4],
}

/// Active animation parameters for one reaction pill (computed once per frame by `MessageList`).
#[derive(Clone, Default)]
pub struct ReactionPillAnim {
    /// 0..1 pop-in progress (1 = settled).
    pub pop_t: f32,
    /// Scale multiplier for the entire pill (e.g. 0.55 → 1.07 → 1.0).
    pub pill_scale: f32,
    /// Opacity multiplier for the entire pill.
    pub pill_opacity: f32,
    /// Vertical lift in px (e.g. +4 → 0).
    pub pill_offset_y: f32,
    /// Emoji boop scale multiplier (1.0 → 1.32 → 0.94 → 1.0).
    pub emoji_scale: f32,
    /// 0..1 color crossfade progress toward current `me` state.
    pub color_from_me: bool,
    pub color_mix_t: f32,
    /// Accent ripple ring progress (0 = hidden, >0..1 = expanding & fading).
    pub ripple_t: f32,
    /// Count roll progress (None when settled; else `(progress 0..1, direction +1/-1, old count layout)`).
    pub count_roll: Option<(f32, f32, Rc<Layout>)>,
}

/// Exiting pill ghost animating out after a reaction hits count 0 or is cleared.
#[derive(Clone)]
pub struct ExitingReactionGhost {
    pub emoji: SharedString,
    pub asset: Option<decibell_richtext::EmojiAsset>,
    pub count_layout: Rc<Layout>,
    pub fallback_emoji_layout: Option<Rc<Layout>>,
    pub was_me: bool,
    /// `[x, y, w, h]` relative to `bubble_y`.
    pub bounds: [f32; 4],
    /// 0..1 exit progress (0 = just removed, 1 = gone).
    pub progress: f32,
}

/// Per-row reaction animation frame data (empty/zero-cost when idle).
pub struct ReactionAnimFrame<'a> {
    pub pills: &'a [(u16, ReactionPillAnim)],
    pub exiting: &'a [ExitingReactionGhost],
    /// Quick-react emojis (`["👍", "❤️", "😂"]` or newest 3 used).
    pub quick_react: &'a [SharedString; 3],
    pub quick_react_assets: [Option<decibell_richtext::EmojiAsset>; 3],
    /// Pop scale/lift `(scale, offset_y)` for each hovered quick-react button (0..3).
    pub quick_react_pop: [(f32, f32); 3],
}

impl ReactionAnimFrame<'_> {
    pub fn pill(&self, index: u16) -> Option<&ReactionPillAnim> {
        self.pills.iter().find(|(i, _)| *i == index).map(|(_, a)| a)
    }
}

/// See the module doc.
pub struct RowLayout {
    pub height: f32,
    pub message: Arc<Message>,
    pub facts: RowFacts,
    pub grouped: bool,
    /// The sender's name as the row shows it (a nickname may arrive, or change, later).
    pub shown_name: SharedString,
    /// The bubble's top (under the day divider) and the content column's left.
    pub(crate) bubble_y: f32,
    content_x: f32,
    content_width: f32,
    divider: Option<Rc<Layout>>,
    unread_divider: Option<Rc<Layout>>,
    unread_divider_y: f32,
    mentioned_me: bool,
    reply: Option<ReplyLine>,
    avatar_letter: Option<Rc<Layout>>,
    avatar_color: Hsla,
    name_color: Hsla,
    name: Option<Rc<Layout>>,
    /// The header's time, or the hover time of a grouped row.
    time: Option<Rc<Layout>>,
    /// The header line: its top and the shared baseline, from the bubble's top.
    header_y: f32,
    header_baseline: f32,
    body: Body,
    body_y: f32,
    pub codes: Vec<CodeBlockLayout>,
    pub maths: Vec<MathBlockLayout>,
    /// Slot tops (attachments, inflight, embeds) from the bubble's top, and their heights.
    slots: [(f32, f32); 3],
    media: Vec<MediaBox>,
    thread_card: Option<ThreadCardLayout>,
    pub reactions_layout: Vec<ReactionPillLayout>,
    pub add_reaction_bounds: Option<[f32; 4]>,
    sender: Uid,
    /// The list draws this row's bubble itself for now (the last row's `fadeUp` entrance, with
    /// an opacity the rows' own paint can't apply): [`Self::paint`] draws only the day divider.
    pub overlaid: std::cell::Cell<bool>,
}

const SLOT_ATTACHMENTS: usize = 0;
const SLOT_INFLIGHT: usize = 1;
const SLOT_EMBEDS: usize = 2;

fn thread_message_count_label(count: i32, archived: bool) -> String {
    let base = match count {
        0 => "No Messages".to_string(),
        1 => "1 Message".to_string(),
        n => format!("{n} Messages"),
    };
    if archived { format!("{base} · Archived") } else { base }
}

fn format_relative_time(ts: i64) -> Option<String> {
    if ts <= 0 {
        return None;
    }
    let secs = if ts > 1_000_000_000_000 { ts / 1000 } else { ts };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    let delta = (now - secs).max(0);
    Some(if delta < 60 {
        "just now".to_string()
    } else if delta < 3600 {
        format!("{}m ago", delta / 60)
    } else if delta < 86_400 {
        format!("{}h ago", delta / 3600)
    } else if delta < 86_400 * 30 {
        format!("{}d ago", delta / 86_400)
    } else {
        format!("{}mo ago", (delta / (86_400 * 30)).max(1))
    })
}

fn darker(color: Hsla) -> Hsla {
    // `color-mix(in srgb, av-N 72%, #000)`.
    let mut rgba: gpui::Rgba = color.into();
    rgba.r *= 0.72;
    rgba.g *= 0.72;
    rgba.b *= 0.72;
    rgba.into()
}

/// The day divider's label (`DAY_FMT`: the renderer's `{ weekday: "long", year, month: "long", day }`):
/// "Saturday, November 7, 2026" in the system's field order, from a yyyymmdd day ("" for 0).
pub fn day_label(day: i32) -> String {
    Date::from_day_number(day).map_or_else(String::new, |date| Regional::get().long_date(date))
}

fn decrypt_error_text(error: &DecryptError) -> &'static str {
    match error {
        DecryptError::Locked => "Encrypted message — unlock encryption to read it",
        DecryptError::NoKey => "Encrypted with a previous key — can't be read on this device",
        DecryptError::PeerKey => "Encrypted message — the sender's key isn't available",
        _ => "Encrypted message couldn't be decrypted",
    }
}

fn kind_label(kinds: &[AttachmentKind]) -> String {
    let one = |kind: AttachmentKind| match kind {
        AttachmentKind::Image => "Image",
        AttachmentKind::Video => "Video",
        AttachmentKind::Document => "File",
        AttachmentKind::Audio => "Audio",
    };
    match kinds {
        [only] => one(*only).to_string(),
        [first, rest @ ..] if rest.iter().all(|kind| kind == first) => format!("{} {}s", kinds.len(), one(*first)),
        _ => format!("{} Attachments", kinds.len()),
    }
}

fn kind_glyph(kinds: &[AttachmentKind]) -> IconName {
    match kinds {
        [first, rest @ ..] if rest.iter().all(|kind| kind == first) => match first {
            AttachmentKind::Image => IconName::ChatKindImage,
            AttachmentKind::Video => IconName::ChatKindVideo,
            AttachmentKind::Audio => IconName::ChatKindAudio,
            AttachmentKind::Document => IconName::ChatKindDocument,
        },
        _ => IconName::ChatKindMixed,
    }
}

fn first_letter(name: &str) -> String {
    name.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_else(|| "?".into())
}

/// The names the code block header shows (`langResolved ? lang : "code"`), upper-cased by CSS.
fn code_label(lang: Option<decibell_richtext::Lang>) -> String {
    lang.map_or("CODE".to_string(), |lang| lang.tag().to_uppercase())
}

fn resolve_mention_info(kind: MentionKind, server: Option<ServerId>, cx: &mut App) -> ResolvedMention {
    match kind {
        MentionKind::Everyone => ResolvedMention {
            label: SharedString::new_static("@everyone"),
            color: None,
        },
        MentionKind::Here => ResolvedMention {
            label: SharedString::new_static("@here"),
            color: None,
        },
        MentionKind::User(uid) => {
            if let Some(s) = server {
                decibell_common::want_member(s, uid, cx);
            }
            let fallback: SharedString = format!("user-{uid}").into();
            let name = decibell_common::display_name(server, uid, &fallback, cx);
            ResolvedMention {
                label: format!("@{name}").into(),
                color: None,
            }
        }
        MentionKind::Role(role_id) => {
            let role = server
                .and_then(|s| cx.try_global::<Model>().and_then(|m| m.community(s, cx)))
                .and_then(|c| c.roles.read(cx).get(role_id).cloned());
            match role {
                Some(r) => ResolvedMention {
                    label: format!("@{}", r.name).into(),
                    color: (r.color != 0).then(|| gpui::rgb(r.color as u32).into()),
                },
                None => ResolvedMention {
                    label: SharedString::new_static("@deleted-role"),
                    color: None,
                },
            }
        }
    }
}

fn replace_mentions_text(text: &str, server: Option<ServerId>, cx: &mut App) -> String {
    decibell_richtext::replace_mentions(text, |kind| match kind {
        MentionKind::User(_) | MentionKind::Role(_) => Some(resolve_mention_info(kind, server, cx).label.to_string()),
        MentionKind::Everyone | MentionKind::Here => None,
    })
}

/// Geometry of a hovered row's floating action dock (row-local coordinates).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ActionBar {
    /// Outer frame `[x, y, w, h]` of the floating dock.
    pub bounds: [f32; 4],
    /// Row-local x coordinates of vertical hairlines (up to 2: after reactions, before Delete).
    pub dividers: [Option<f32>; 2],
    buttons: [Option<(RowAction, [f32; 4])>; 8],
    len: usize,
}

impl ActionBar {
    pub fn buttons(&self) -> impl Iterator<Item = (RowAction, [f32; 4])> + '_ {
        self.buttons[..self.len].iter().filter_map(|slot| *slot)
    }

    /// Hit-test `(x, y)` against the floating dock: `None` if outside the dock, `Some(Some(a))`
    /// if on a button, `Some(None)` if on the dock's padding/divider (keeps hover sticky).
    pub fn hit(&self, x: f32, y: f32) -> Option<Option<RowAction>> {
        let [bx, by, bw, bh] = self.bounds;
        if x < bx || x >= bx + bw || y < by || y >= by + bh {
            return None;
        }
        for (action, [ax, ay, aw, ah]) in self.buttons() {
            if x >= ax && x < ax + aw && y >= ay && y < ay + ah {
                return Some(Some(action));
            }
        }
        Some(None)
    }
}

impl RowLayout {
    /// Lays the row out at `width` (the list's content width). `ready` is called on the UI
    /// thread when a code block's colours arrive (the row is then built again; its height does
    /// not change).
    pub fn build(spec: &RowSpec<'_>, width: f32, style: &ChatStyle, engine: &Rc<Engine>, cx: &mut App, ready: &dyn Fn() -> Box<dyn FnOnce(&mut App)>) -> RowLayout {
        let message = spec.message;
        let facts = spec.facts;
        let scale = style.scale;
        let grouped = facts.grouped;
        let content_x = ROW_PAD_LEFT + AVATAR + GUTTER;
        let content_width = (width - content_x - ROW_PAD_RIGHT).max(1.);
        let label = |text: &str, text_style: &decibell_text::TextStyle, wrapping: Wrapping, max: f32| {
            engine.label_layout(text, text_style, wrapping, max, scale)
        };

        let divider = facts.new_day.then(|| label(&day_label(message.day), &style.day, Wrapping::NOWRAP, f32::INFINITY));
        let unread_divider = spec.unread_divider.then(|| label("NEW", &style.day, Wrapping::NOWRAP, f32::INFINITY));
        let mut y = match &divider {
            Some(layout) => DIVIDER_PAD_TOP + layout.height() + DIVIDER_PAD_BOTTOM,
            None if !grouped && spec.notice.is_none() && unread_divider.is_none() => GROUP_MARGIN_TOP,
            None => 0.,
        };
        let unread_divider_y = y;
        if let Some(ud) = &unread_divider {
            y += 6. + ud.height() + 4. + 6.;
        }
        let bubble_y = y;
        y = 0.;

        if let Some(notice) = &spec.notice {
            return Self::card_row(spec, notice, divider, unread_divider, unread_divider_y, bubble_y, width, style, engine);
        }

        // The quoted line (only a row that opens a group has one: a reply never groups).
        let mut reply = None;
        if let (Some(spec_reply), false) = (&spec.reply, grouped) {
            let mut line = ReplyLine {
                avatar_letter: None,
                name: None,
                snippet: None,
                glyph: None,
                name_color: spec.reply_colors.0,
                avatar_color: spec.reply_colors.1,
                author: 0,
                shown: SharedString::default(),
                account: SharedString::default(),
                name_x: REPLY_AVATAR + REPLY_GAP,
                snippet_x: 0.,
                glyph_x: 0.,
            };
            let mut x = REPLY_AVATAR + REPLY_GAP;
            match &spec_reply.author {
                Some((uid, shown, account)) => {
                    line.author = *uid;
                    line.shown = shown.clone();
                    line.account = account.clone();
                    line.avatar_letter = Some(label(&first_letter(account), &style.reply_avatar_letter, Wrapping::NOWRAP, f32::INFINITY));
                    let name = label(shown, &style.reply_name, Wrapping::TRUNCATE, REPLY_NAME_MAX.min(content_width - x));
                    x += name.width() + REPLY_GAP;
                    line.name = Some(name);
                    let has_text = !spec_reply.content.trim().is_empty();
                    let glyph = (!spec_reply.kinds.is_empty()).then(|| kind_glyph(&spec_reply.kinds));
                    let room = (content_width - x - if glyph.is_some() { ACTION_GLYPH + REPLY_GAP } else { 0. }).max(1.);
                    let text = if has_text {
                        // The preview form: one line, markup gone, block content flattened.
                        let document = decibell_richtext::plain::preview(&spec_reply.content);
                        let raw = decibell_richtext::plain::as_displayed(&document, &spec_reply.content).replace('\n', " ");
                        Some(replace_mentions_text(&raw, spec.server, cx))
                    } else if glyph.is_some() {
                        Some(kind_label(&spec_reply.kinds))
                    } else {
                        None
                    };
                    line.snippet_x = x;
                    if let Some(text) = text {
                        let snippet = label(&text, &style.reply, Wrapping::TRUNCATE, room);
                        x += snippet.width() + REPLY_GAP;
                        line.snippet = Some(snippet);
                    }
                    line.glyph = glyph;
                    line.glyph_x = x;
                }
                None => {
                    line.snippet_x = x;
                    line.snippet = Some(label("Original message was deleted", &style.reply, Wrapping::TRUNCATE, (content_width - x).max(1.)));
                }
            }
            reply = Some(line);
        }

        let pad_top = if grouped { GROUPED_PAD_Y } else { ROW_PAD_TOP };
        y += pad_top;
        if reply.is_some() {
            y += style.reply_line + REPLY_MARGIN_BOTTOM;
        }
        let flex_top = y;

        // The header (`flex items-baseline gap-2`): the tallest ascent and descent set the line.
        let (mut name, mut time, mut avatar_letter) = (None, None, None);
        let (mut header_baseline, mut header_height) = (0.0f32, 0.0f32);
        if grouped {
            if let Some(secs) = message.timestamp {
                // `formatClockCompact`: the clock without AM / PM.
                let clock = Regional::get().clock_compact(secs, spec.time_format);
                time = Some(label(&clock, &style.hover_time, Wrapping::NOWRAP, f32::INFINITY));
            }
        } else {
            let name_layout = label(&spec.display_name, &style.name, Wrapping::NOWRAP, f32::INFINITY);
            // `formatTimestamp`: the time today, "Yesterday, at …", else the short date and the time.
            let stamp = message.timestamp.map(|secs| Regional::get().message_stamp(secs, spec.today, spec.time_format)).unwrap_or_default();
            let time_layout = label(&stamp, &style.time, Wrapping::NOWRAP, f32::INFINITY);
            header_baseline = name_layout.first_baseline().max(time_layout.first_baseline());
            let below = (name_layout.height() - name_layout.first_baseline()).max(time_layout.height() - time_layout.first_baseline());
            header_height = layout_unit(header_baseline + below);
            avatar_letter = Some(label(&first_letter(&spec.user_name), &style.avatar_letter, Wrapping::NOWRAP, f32::INFINITY));
            name = Some(name_layout);
            time = Some(time_layout);
        }

        // The content column.
        let mut cy = header_height;
        let mut codes = Vec::new();
        let mut maths = Vec::new();
        let mut body_y = 0.;
        let mut trailing_margin = 0.;
        let body = if spec.editing {
            cy += EDITOR_MARGIN_TOP;
            body_y = cy;
            cy += spec.editor_height;
            Body::Editor { height: spec.editor_height }
        } else if let Some(error) = &message.decrypt_error {
            if !grouped {
                cy += BODY_MARGIN_TOP;
            }
            body_y = cy;
            // `flex items-center gap-1.5`: a 12 px lock, then the line.
            let layout = label(decrypt_error_text(error), &style.notice, Wrapping::NORMAL, (content_width - 18.).max(1.));
            cy += layout.height().max(12.);
            Body::Notice { layout }
        } else if message.content.is_empty() || spec.text_hidden {
            Body::None
        } else {
            if !grouped {
                cy += BODY_MARGIN_TOP;
            }
            body_y = cy;
            let document = Rc::new(decibell_richtext::parse(&message.content, &ParseOptions::default()));
            let source: &str = &message.content;
            // Code blocks and display formulas first: the body's layout asks for their heights.
            let mut code_index = 0u32;
            // Two blocks in a row: their `my-1` margins collapse into one (CSS), so the second
            // one has no top margin of its own.
            let mut after_block = false;
            for (index, span) in document.spans().iter().enumerate() {
                let text = document.text(source, span);
                let margin_top = if after_block { 0. } else { CODE_MARGIN_Y };
                match span.kind {
                    SpanKind::CodeBlock { lang } => {
                        let expanded = spec.expanded >> code_index.min(63) & 1 == 1;
                        code_index += 1;
                        codes.push(code_block(index as u32, text, lang, expanded, margin_top, content_width, style, engine, cx, ready));
                    }
                    SpanKind::DisplayMath => maths.push(math_block(index as u32, text, margin_top, content_width, style, engine)),
                    _ => {}
                }
                after_block = span.is_block();
            }
            let rich_style = if message.pending { &style.rich_pending } else { &style.rich };
            // Pre-resolve any mentions in this message before laying out (zero alloc for messages
            // without mentions).
            let mut resolved_mentions: Vec<(MentionKind, ResolvedMention)> = Vec::new();
            for span in document.spans() {
                if let SpanKind::Mention(kind) = span.kind
                    && !resolved_mentions.iter().any(|(k, _)| *k == kind)
                {
                    resolved_mentions.push((kind, resolve_mention_info(kind, spec.server, cx)));
                }
            }
            let key = {
                use std::hash::{Hash, Hasher};
                let mut hasher = decibell_text::KeyHasher::default();
                message.content.as_ref().hash(&mut hasher);
                spec.expanded.hash(&mut hasher);
                hasher.finish()
            };
            let resolver = |kind: MentionKind| -> ResolvedMention {
                resolved_mentions
                    .iter()
                    .find(|(k, _)| *k == kind)
                    .map(|(_, m)| m.clone())
                    .unwrap_or_else(|| ResolvedMention {
                        label: SharedString::new_static("@unknown"),
                        color: None,
                    })
            };
            let layout = engine.rich_layout_with_mentions(
                key,
                RichContent { document: &document, source, edited: facts.edited },
                rich_style,
                content_width,
                scale,
                (!resolved_mentions.is_empty()).then_some(&resolver as &dyn Fn(MentionKind) -> ResolvedMention),
                &mut |span, kind, _| match kind {
                    SlotKind::Code => codes.iter().find(|code| code.span == span).map_or(0., |code| code.height),
                    SlotKind::Math => maths.iter().find(|math| math.span == span).map_or(0., |math| math.height),
                },
            );
            for slot in layout.slots() {
                match slot.kind {
                    SlotKind::Code => codes.iter_mut().filter(|code| code.span == slot.span).for_each(|code| code.y = slot.y),
                    SlotKind::Math => maths.iter_mut().filter(|math| math.span == slot.span).for_each(|math| math.y = slot.y),
                }
            }
            // A block last in the body: its bottom margin collapses with the top margin of what
            // follows (the attachment list, the embeds).
            if layout.slots().last().is_some_and(|slot| (slot.y + slot.height - layout.height()).abs() < 0.01) {
                trailing_margin = CODE_MARGIN_Y;
            }
            cy += layout.height();
            Body::Rich { layout, document }
        };

        // The slots under the body.
        let mut media = Vec::new();
        let mut slots = [(0., 0.); 3];
        let space = SlotSpace { width: content_width, ..spec.space };
        let attachments = match spec.slot_heights[SLOT_ATTACHMENTS] {
            Some(height) => height,
            None => attachment_boxes(message, space, &mut media),
        };
        let inflight = spec.slot_heights[SLOT_INFLIGHT].unwrap_or(0.);
        let embeds = if spec.editing { 0. } else { spec.slot_heights[SLOT_EMBEDS].unwrap_or(0.) };
        for (slot, height) in [(SLOT_ATTACHMENTS, attachments), (SLOT_INFLIGHT, inflight), (SLOT_EMBEDS, embeds)] {
            if height > 0. {
                // The first slot under a body that ends in a block overlaps its own top margin.
                cy -= std::mem::take(&mut trailing_margin);
            }
            slots[slot] = (cy, height);
            cy += height;
        }

        let thread_card = if !spec.editing {
            let announcement = message.is_thread_announcement() && !grouped;
            message.thread.as_ref().map(|ts| {
                const CARD_MT: f32 = 6.;
                const PAD_X: f32 = 12.;
                const PAD_Y: f32 = 9.;
                const ROW_GAP: f32 = 5.;
                const ROW1_GAP: f32 = 8.;
                const CHEV_GAP: f32 = 2.;
                const CHEV_SIZE: f32 = 12.;
                const LOCK_GAP: f32 = 4.;
                const LOCK_SIZE: f32 = 11.;
                const ITEM_GAP: f32 = 6.;

                let preview = spec.thread_preview.as_ref();
                let title_text: &str = preview.and_then(|p| p.name.as_deref()).filter(|s| !s.is_empty()).unwrap_or(&ts.name);
                let msg_count = preview.and_then(|p| p.message_count).unwrap_or(ts.message_count);
                let archived = preview.and_then(|p| p.archived).unwrap_or(ts.archived);
                let locked = preview.and_then(|p| p.locked).unwrap_or(ts.locked);

                // Header sentence for standalone announcement rows:
                // `<Author> started a thread: <Thread Name>.  <Timestamp>`
                let (header_verb, header_title, header_dot, header_verb_x, header_title_x, header_dot_x, header_extra_w) =
                    if announcement {
                        const WORD_GAP: f32 = 5.;
                        let name_w = name.as_ref().map_or(0., |n| n.width());
                        let time_w = time.as_ref().map_or(0., |t| t.width());
                        let verb = label("started a thread:", &style.thread_verb, Wrapping::NOWRAP, f32::INFINITY);
                        let dot = label(".", &style.thread_verb, Wrapping::NOWRAP, f32::INFINITY);
                        let title_room = (content_width - name_w - 2. * WORD_GAP - verb.width() - dot.width() - HEADER_GAP - time_w).max(60.);
                        let htitle = label(title_text, &style.name, Wrapping::TRUNCATE, title_room);
                        let vx = content_x + name_w + WORD_GAP;
                        let tx = vx + verb.width() + WORD_GAP;
                        let dx = tx + htitle.width();
                        let extra = WORD_GAP + verb.width() + WORD_GAP + htitle.width() + dot.width();
                        (Some(verb), Some(htitle), Some(dot), vx, tx, dx, extra)
                    } else {
                        (None, None, None, 0., 0., 0., 0.)
                    };

                cy += CARD_MT;
                let max_card_w = content_width.min(460.).max(120.);
                let max_inner = (max_card_w - 2. * PAD_X).max(80.);

                // Row 1: bold thread title + accent blue message count + chevron (+ optional lock).
                let count_str = thread_message_count_label(msg_count, archived);
                let count = label(&count_str, &style.thread_count, Wrapping::NOWRAP, f32::INFINITY);
                let count_trailing = CHEV_GAP + CHEV_SIZE + if locked { LOCK_GAP + LOCK_SIZE } else { 0. };
                let title_max = (max_inner - ROW1_GAP - count.width() - count_trailing).max(48.);
                let card_name = label(title_text, &style.thread_title, Wrapping::TRUNCATE, title_max);
                let count_x = PAD_X + card_name.width() + ROW1_GAP;
                let row1_w = card_name.width() + ROW1_GAP + count.width() + count_trailing;
                let row1_h = card_name.height().max(count.height()).max(CHEV_SIZE);

                // Row 2: 16x16 mini avatar + role-colored author name + snippet + relative time.
                let row2_y = PAD_Y + row1_h + ROW_GAP;
                let row2_h = style.reply_line.max(REPLY_AVATAR);

                let (
                    preview_uid,
                    preview_shown,
                    preview_account,
                    preview_name_color,
                    preview_avatar_color,
                    preview_snippet_text,
                    preview_has_msg,
                    activity_at,
                ) = match preview {
                    Some(p) => (
                        p.author_uid,
                        p.author_name.clone(),
                        p.author_account.clone(),
                        p.author_color,
                        p.avatar_color,
                        p.snippet.clone(),
                        p.has_message,
                        p.activity_at,
                    ),
                    None => (
                        message.sender_uid,
                        spec.display_name.clone(),
                        spec.user_name.clone(),
                        spec.name_color,
                        spec.avatar_color,
                        SharedString::new_static("No messages yet"),
                        false,
                        ts.last_activity_at.max(message.timestamp.unwrap_or(0)),
                    ),
                };

                let preview_time = format_relative_time(activity_at)
                    .map(|rel| label(&rel, &style.time, Wrapping::NOWRAP, f32::INFINITY));
                let time_reserve = preview_time.as_ref().map_or(0., |t| ITEM_GAP + t.width());

                let preview_avatar_letter = (!preview_account.is_empty())
                    .then(|| label(&first_letter(&preview_account), &style.reply_avatar_letter, Wrapping::NOWRAP, f32::INFINITY));

                let mut rx = PAD_X + REPLY_AVATAR + ITEM_GAP;
                let preview_name_x = rx;
                let preview_name = if !preview_shown.is_empty() {
                    let name_cap = 150.0_f32.min((max_inner - REPLY_AVATAR - ITEM_GAP - time_reserve).max(40.));
                    let n = label(&preview_shown, &style.reply_name, Wrapping::TRUNCATE, name_cap);
                    rx += n.width() + ITEM_GAP;
                    Some(n)
                } else {
                    None
                };

                let preview_snippet_x = rx;
                let snippet_room = (PAD_X + max_inner - rx - time_reserve).max(36.);
                let preview_snippet = if !preview_snippet_text.is_empty() {
                    let s = label(&preview_snippet_text, &style.reply, Wrapping::TRUNCATE, snippet_room);
                    rx += s.width();
                    Some(s)
                } else {
                    None
                };
                let preview_time_x = rx + if preview_snippet.is_some() || preview_name.is_some() { ITEM_GAP } else { 0. };
                let row2_w = (preview_time_x - PAD_X) + preview_time.as_ref().map_or(0., |t| t.width());

                let min_card_w = 210.0_f32.min(max_card_w);
                let card_w = (row1_w.max(row2_w) + 2. * PAD_X).clamp(min_card_w, max_card_w);
                let card_h = layout_unit(row2_y + row2_h + PAD_Y);
                let bounds = [content_x, flex_top + cy, card_w, card_h];
                cy += card_h;

                ThreadCardLayout {
                    bounds,
                    archived,
                    locked,
                    announcement,
                    header_verb,
                    header_title,
                    header_dot,
                    header_verb_x,
                    header_title_x,
                    header_dot_x,
                    header_extra_w,
                    name: card_name,
                    count,
                    count_x,
                    row1_h,
                    preview_uid,
                    preview_shown,
                    preview_account,
                    preview_name_color,
                    preview_avatar_color,
                    preview_avatar_letter,
                    preview_name,
                    preview_snippet,
                    preview_has_msg,
                    preview_time,
                    preview_name_x,
                    preview_snippet_x,
                    preview_time_x,
                    row2_y,
                    row2_h,
                }
            })
        } else {
            None
        };

        let is_announcement = thread_card.as_ref().is_some_and(|card| card.announcement);

        // Wrapped reaction pills beneath the message body / media / thread card.
        let mut reactions_layout: Vec<ReactionPillLayout> = Vec::new();
        let mut add_reaction_bounds: Option<[f32; 4]> = None;
        if !message.reactions.is_empty() && !spec.editing {
            cy += REACTION_MARGIN_TOP;
            let mut rx = 0.0_f32;
            let mut ry = cy;
            let max_w = content_width.max(REACTION_MIN_W);
            let count_style = style.reaction_count;
            let emoji_fallback_style = decibell_text::TextStyle::new(count_style.face.clone(), REACTION_EMOJI_PX * 0.9, style.text_primary).leading(1.0);
            for reaction in message.reactions.iter() {
                let count_str = reaction.count.max(1).to_string();
                let count_layout = engine.label_layout(&count_str, &count_style, Wrapping::NOWRAP, f32::INFINITY, scale);
                let asset = decibell_richtext::emoji::twemoji_asset(&reaction.emoji);
                let fallback_emoji_layout = if asset.is_none() {
                    Some(engine.label_layout(&reaction.emoji, &emoji_fallback_style, Wrapping::NOWRAP, f32::INFINITY, scale))
                } else {
                    None
                };
                let emoji_w = fallback_emoji_layout.as_ref().map_or(REACTION_EMOJI_PX, |l| l.width().max(REACTION_EMOJI_PX));
                let pill_w = (REACTION_PAD_X * 2. + emoji_w + REACTION_INNER_GAP + count_layout.width()).max(REACTION_MIN_W);
                if rx > 0. && rx + pill_w > max_w {
                    rx = 0.;
                    ry += REACTION_PILL_H + REACTION_GAP_Y;
                }
                reactions_layout.push(ReactionPillLayout {
                    emoji: reaction.emoji.clone(),
                    asset,
                    count: reaction.count,
                    me: reaction.me,
                    count_layout,
                    fallback_emoji_layout,
                    bounds: [content_x + rx, flex_top + ry, pill_w, REACTION_PILL_H],
                });
                rx += pill_w + REACTION_GAP_X;
            }
            if spec.can_react {
                if rx > 0. && rx + REACTION_ADD_W > max_w {
                    rx = 0.;
                    ry += REACTION_PILL_H + REACTION_GAP_Y;
                }
                add_reaction_bounds = Some([content_x + rx, flex_top + ry, REACTION_ADD_W, REACTION_PILL_H]);
            }
            cy = ry + REACTION_PILL_H;
        }

        let height = if grouped {
            let gutter = time.as_ref().map_or(0., |time| time.height());
            GROUPED_PAD_Y + cy.max(gutter) + GROUPED_PAD_Y
        } else if is_announcement {
            flex_top + cy + ROW_PAD_BOTTOM
        } else {
            flex_top + cy.max(AVATAR) + ROW_PAD_BOTTOM
        };
        for slot in &mut slots {
            slot.0 += flex_top;
        }

        RowLayout {
            height: layout_unit(bubble_y + height),
            message: message.clone(),
            facts,
            grouped,
            shown_name: spec.display_name.clone(),
            bubble_y,
            content_x,
            content_width,
            divider,
            unread_divider,
            unread_divider_y,
            mentioned_me: spec.mentioned_me,
            reply,
            avatar_letter,
            avatar_color: spec.avatar_color,
            name_color: spec.name_color,
            name,
            time,
            header_y: flex_top,
            header_baseline,
            body,
            body_y: flex_top + body_y,
            codes,
            maths,
            slots,
            media,
            thread_card,
            reactions_layout,
            add_reaction_bounds,
            sender: message.sender_uid,
            overlaid: std::cell::Cell::new(false),
        }
    }

    /// A notice card row (`<div className="pl-4 pr-2 py-1.5"><ErrorCard>…</ErrorCard></div>`):
    /// the card is at most 520 px wide, its paragraph wraps beside the 32 px icon, and the row is
    /// the card plus 6 px above and below (exact, as every row's height).
    fn card_row(
        spec: &RowSpec<'_>,
        notice: &RowNotice,
        divider: Option<Rc<Layout>>,
        unread_divider: Option<Rc<Layout>>,
        unread_divider_y: f32,
        bubble_y: f32,
        width: f32,
        style: &ChatStyle,
        engine: &Rc<Engine>,
    ) -> RowLayout {
        let message = spec.message;
        let card_width = (width - CARD_ROW_PAD_LEFT - CARD_ROW_PAD_RIGHT).clamp(1., CARD_MAX_WIDTH);
        let text_width = (card_width - 2. * CARD_BORDER - 2. * CARD_PAD_X - CARD_ICON - CARD_GAP).max(1.);
        let mut builder = decibell_text::ParagraphBuilder::new(engine, &style.card_text, Wrapping::NORMAL, style.scale);
        builder.text(&notice.lead, &style.card_lead, 0);
        builder.text(&format!(" {}", notice.text), &style.card_text, 1);
        let layout = Rc::new(Layout::new(Rc::new(builder.build()), text_width, engine));
        let inner = layout.height().max(CARD_ICON_MARGIN_TOP + CARD_ICON);
        let card_height = 2. * CARD_BORDER + 2. * CARD_PAD_Y + inner;
        let card = [CARD_ROW_PAD_LEFT, CARD_ROW_PAD_Y, card_width, card_height];
        let content_x = CARD_ROW_PAD_LEFT + CARD_BORDER + CARD_PAD_X + CARD_ICON + CARD_GAP;
        RowLayout {
            height: layout_unit(bubble_y + CARD_ROW_PAD_Y + card_height + CARD_ROW_PAD_Y),
            message: message.clone(),
            facts: spec.facts,
            grouped: false,
            shown_name: spec.display_name.clone(),
            bubble_y,
            content_x,
            content_width: text_width,
            divider,
            unread_divider,
            unread_divider_y,
            mentioned_me: false,
            reply: None,
            avatar_letter: None,
            avatar_color: spec.avatar_color,
            name_color: spec.name_color,
            name: None,
            time: None,
            header_y: 0.,
            header_baseline: 0.,
            body: Body::Card { card, layout },
            body_y: CARD_ROW_PAD_Y + CARD_BORDER + CARD_PAD_Y,
            codes: Vec::new(),
            maths: Vec::new(),
            slots: [(0., 0.); 3],
            media: Vec::new(),
            thread_card: None,
            reactions_layout: Vec::new(),
            add_reaction_bounds: None,
            sender: message.sender_uid,
            overlaid: std::cell::Cell::new(false),
        }
    }

    /// A notice card instead of a message bubble.
    pub fn is_card(&self) -> bool {
        matches!(self.body, Body::Card { .. })
    }

    pub fn sender(&self) -> Uid {
        self.sender
    }

    /// The row's top edge for a jump or a hover: under the day divider.
    pub fn bubble_top(&self) -> f32 {
        self.bubble_y
    }

    pub fn document(&self) -> Option<&Rc<Document>> {
        match &self.body {
            Body::Rich { document, .. } => Some(document),
            _ => None,
        }
    }

    pub fn rich(&self) -> Option<&Rc<RichLayout>> {
        match &self.body {
            Body::Rich { layout, .. } => Some(layout),
            _ => None,
        }
    }

    /// The text the row draws for its day divider and for its time (the header's, or a grouped
    /// row's hover time), as laid out.
    pub fn divider_text(&self) -> Option<&str> {
        self.divider.as_ref().map(|layout| layout.paragraph().text())
    }

    pub fn time_text(&self) -> Option<&str> {
        self.time.as_ref().map(|layout| layout.paragraph().text())
    }

    /// The message's text as the row draws it (`None`: no text: an attachment-only message, a lone
    /// media link whose picture shows instead).
    pub fn body_text(&self) -> Option<String> {
        match &self.body {
            Body::Rich { layout, document } => Some(layout.copy_text(layout.start(), layout.end(), document, &self.message.content)),
            Body::Notice { layout } | Body::Card { layout, .. } => Some(layout.paragraph().text().to_string()),
            Body::None | Body::Editor { .. } => None,
        }
    }

    /// The box of slot `index` (attachments, inflight, embeds) in the row, when it is not empty.
    pub fn slot_bounds(&self, index: usize) -> Option<[f32; 4]> {
        let (y, height) = self.slots[index];
        (height > 0.).then_some([self.content_x, self.bubble_y + y, self.content_width, height])
    }

    /// Row-local points of the `n`-th code block's copy button and (when it collapses) its
    /// Expand / Collapse bar, and whether it is expanded: for pointer-driven tests.
    pub fn code_points(&self, n: usize) -> Option<([f32; 2], Option<[f32; 2]>, bool)> {
        let code = self.codes.get(n)?;
        let [body_x, body_y, ..] = self.body_bounds();
        let [x, y, w, h] = code.copy_bounds();
        let copy = [body_x + x + w / 2., body_y + code.y + y + h / 2.];
        let toggle = code.collapsible.then(|| {
            let (top, bottom) = (code.pre_top() + code.pre_height, code.height - CODE_MARGIN_Y);
            [body_x + code.width / 2., body_y + code.y + (top + bottom) / 2.]
        });
        Some((copy, toggle, code.expanded))
    }

    /// The body's box in the row: [x, y, width, height].
    pub fn body_bounds(&self) -> [f32; 4] {
        let height = self.rich().map_or(0., |layout| layout.height());
        [self.content_x, self.bubble_y + self.body_y, self.content_width, height]
    }

    /// The editor's box while the row is edited.
    pub fn editor_bounds(&self) -> Option<[f32; 4]> {
        match self.body {
            Body::Editor { height } => Some([self.content_x, self.bubble_y + self.body_y, self.content_width, height]),
            _ => None,
        }
    }

    /// Bytes this layout keeps beyond what the text engine's caches own.
    pub fn retained_bytes(&self) -> usize {
        size_of::<RowLayout>()
            + self.codes.capacity() * size_of::<CodeBlockLayout>()
            + self.maths.capacity() * size_of::<MathBlockLayout>()
            + self.media.capacity() * size_of::<MediaBox>()
    }

    fn name_x(&self) -> f32 {
        self.content_x
    }

    /// The time's box `[x, y, w, h]` from the row's top (the header's, or a grouped row's hover
    /// time), for pointer-driven tests.
    pub fn time_bounds(&self) -> Option<[f32; 4]> {
        let time = self.time.as_ref()?;
        let (x, y) = self.time_origin();
        Some([x, y, time.width(), time.height()])
    }

    /// The quoted line's box from the row's top, when it quotes a message that is still there.
    /// The quoted line's box whatever it holds (a deleted parent's "Original message was
    /// deleted" too), and whether it names the parent: for pointer-driven tests.
    pub fn quoted_line(&self) -> Option<([f32; 4], bool)> {
        let reply = self.reply.as_ref()?;
        let end = reply.snippet.as_ref().map_or(reply.snippet_x, |snippet| reply.snippet_x + snippet.width());
        let line_height = self.header_y - ROW_PAD_TOP - REPLY_MARGIN_BOTTOM;
        Some(([self.content_x, self.bubble_y + ROW_PAD_TOP, end, line_height], reply.name.is_some()))
    }

    pub fn reply_line_bounds(&self) -> Option<[f32; 4]> {
        let reply = self.reply.as_ref()?;
        reply.name.as_ref()?;
        let end = reply.glyph_x + if reply.glyph.is_some() { ACTION_GLYPH } else { 0. };
        let line_height = self.header_y - ROW_PAD_TOP - REPLY_MARGIN_BOTTOM;
        Some([self.content_x, self.bubble_y + ROW_PAD_TOP, end, line_height])
    }

    fn time_origin(&self) -> (f32, f32) {
        let Some(time) = &self.time else { return (0., 0.) };
        if self.grouped {
            // `justify-end` in the 38 px gutter, vertically centred in the message bubble.
            let bubble_h = self.height - self.bubble_y;
            (ROW_PAD_LEFT + AVATAR - time.width(), self.bubble_y + (bubble_h - time.height()) / 2.)
        } else {
            let name_width = self.name.as_ref().map_or(0., |name| name.width());
            let extra = self.thread_card.as_ref().map_or(0., |card| card.header_extra_w);
            (self.content_x + name_width + extra + HEADER_GAP, self.bubble_y + self.header_y + self.header_baseline - time.first_baseline())
        }
    }

    fn name_origin(&self) -> (f32, f32) {
        let baseline = self.name.as_ref().map_or(0., |name| name.first_baseline());
        (self.name_x(), self.bubble_y + self.header_y + self.header_baseline - baseline)
    }

    /// Whether this message has copyable text (neither empty nor an undecrypted placeholder).
    pub fn can_copy(&self) -> bool {
        self.message.decrypt_error.is_none() && !self.message.content.is_empty()
    }

    /// The floating hover action dock, straddling the top-right edge of the message bubble
    /// (`bubble_y - ACTION_OVERHANG`, clamped to at least `min_top` so it never clips above the
    /// viewport). `None` when the row has no actions or is an editor / notice card.
    pub fn action_bar(&self, width: f32, can_delete: bool, can_react: bool, min_top: f32) -> Option<ActionBar> {
        if matches!(self.body, Body::Editor { .. } | Body::Card { .. }) {
            return None;
        }
        let show_react = can_react && self.message.is_stored() && !self.message.is_thread_announcement();
        let mut react_group = [None; 4];
        let mut react_len = 0usize;
        if show_react {
            react_group[0] = Some(RowAction::QuickReact(0));
            react_group[1] = Some(RowAction::QuickReact(1));
            react_group[2] = Some(RowAction::QuickReact(2));
            react_group[3] = Some(RowAction::React);
            react_len = 4;
        }
        let mut safe = [None; 3];
        let mut safe_len = 0usize;
        if self.can_copy() {
            safe[safe_len] = Some(RowAction::Copy);
            safe_len += 1;
        }
        if self.facts.can_reply {
            safe[safe_len] = Some(RowAction::Reply);
            safe_len += 1;
        }
        if self.facts.can_edit {
            safe[safe_len] = Some(RowAction::Edit);
            safe_len += 1;
        }
        let total = react_len + safe_len + usize::from(can_delete);
        if total == 0 {
            return None;
        }
        let has_div_1 = react_len > 0 && (safe_len > 0 || can_delete);
        let has_div_2 = safe_len > 0 && can_delete;
        let div_count = usize::from(has_div_1) + usize::from(has_div_2);
        let gaps = react_len.saturating_sub(1) + safe_len.saturating_sub(1);
        let inner_w = total as f32 * ACTION_W
            + gaps as f32 * ACTION_GAP
            + div_count as f32 * (ACTION_DIVIDER_GAP * 2. + ACTION_DIVIDER_W);
        let bar_w = inner_w + 2. * ACTION_BAR_PAD;
        let bar_h = ACTION_BAR_H;
        let bar_x = (width - ACTION_RIGHT - bar_w).max(0.);
        let bar_y = (self.bubble_y - ACTION_OVERHANG).max(min_top);
        let btn_y = bar_y + ACTION_BAR_PAD;

        let mut buttons = [None; 8];
        let mut len = 0usize;
        let mut dividers = [None; 2];
        let mut div_len = 0usize;
        let mut x = bar_x + ACTION_BAR_PAD;
        for (i, action) in react_group[..react_len].iter().flatten().enumerate() {
            if i > 0 {
                x += ACTION_GAP;
            }
            buttons[len] = Some((*action, [x, btn_y, ACTION_W, ACTION_H]));
            len += 1;
            x += ACTION_W;
        }
        if has_div_1 {
            x += ACTION_DIVIDER_GAP;
            dividers[div_len] = Some(x);
            div_len += 1;
            x += ACTION_DIVIDER_W + ACTION_DIVIDER_GAP;
        }
        for (i, action) in safe[..safe_len].iter().flatten().enumerate() {
            if i > 0 {
                x += ACTION_GAP;
            }
            buttons[len] = Some((*action, [x, btn_y, ACTION_W, ACTION_H]));
            len += 1;
            x += ACTION_W;
        }
        if has_div_2 {
            x += ACTION_DIVIDER_GAP;
            dividers[div_len] = Some(x);
            x += ACTION_DIVIDER_W + ACTION_DIVIDER_GAP;
        }
        if can_delete {
            buttons[len] = Some((RowAction::Delete, [x, btn_y, ACTION_W, ACTION_H]));
            len += 1;
        }
        Some(ActionBar { bounds: [bar_x, bar_y, bar_w, bar_h], dividers, buttons, len })
    }

    /// The box (`[x, y, w, h]`, the row's own coordinates) of the element that a [`Target::Sender`]
    /// or [`Target::ReplyName`] hit at (`x`, `y`) fell on: the avatar or the name, the quoted name.
    /// The profile popup opens at its right edge (`MessageBubble`'s / `ReplyPreview`'s
    /// `getBoundingClientRect()` of the clicked element).
    pub fn target_box(&self, target: Target, x: f32, y: f32) -> Option<[f32; 4]> {
        match target {
            Target::Sender => {
                if !self.thread_card.as_ref().is_some_and(|card| card.announcement) {
                    let avatar = [ROW_PAD_LEFT, self.bubble_y + self.header_y, AVATAR, AVATAR];
                    if x >= avatar[0] && x < avatar[0] + avatar[2] && y >= avatar[1] && y < avatar[1] + avatar[3] {
                        return Some(avatar);
                    }
                }
                let name = self.name.as_ref()?;
                let (name_x, name_y) = self.name_origin();
                Some([name_x, name_y, name.width(), name.height()])
            }
            Target::ReplyName => {
                let reply = self.reply.as_ref()?;
                let line = self.header_y - ROW_PAD_TOP - REPLY_MARGIN_BOTTOM;
                let avatar = [self.content_x, self.bubble_y + ROW_PAD_TOP + (line - REPLY_AVATAR) / 2., REPLY_AVATAR, REPLY_AVATAR];
                if x >= avatar[0] && x < avatar[0] + avatar[2] && y >= avatar[1] && y < avatar[1] + avatar[3] {
                    return Some(avatar);
                }
                let name = reply.name.as_ref()?;
                Some([self.content_x + reply.name_x, self.bubble_y + ROW_PAD_TOP, name.width(), line])
            }
            _ => None,
        }
    }

    /// What is at (`x`, `y`) in the row's own coordinates.
    #[allow(clippy::too_many_arguments)]
    pub fn hit(&self, x: f32, y: f32, width: f32, hovered: bool, can_delete: bool, can_react: bool, revealed_spoilers: &[u16]) -> RowHit {
        let inside = |b: [f32; 4]| x >= b[0] && x < b[0] + b[2] && y >= b[1] && y < b[1] + b[3];
        let body_start = RowPos { part: Part::Body, pos: RichPos::default() };
        if hovered
            && let Some(bar) = self.action_bar(width, can_delete, can_react, f32::NEG_INFINITY)
            && let Some(hit) = bar.hit(x, y)
        {
            let target = hit.map_or(Target::None, Target::Action);
            return RowHit { target, pos: body_start };
        }
        if y < self.bubble_y {
            // The day divider or inter-group gap: the selection treats it as the row's start.
            return RowHit { target: Target::None, pos: RowPos::START };
        }
        if let Some(reply) = &self.reply {
            let top = self.bubble_y + ROW_PAD_TOP;
            let line_height = self.header_y - ROW_PAD_TOP - REPLY_MARGIN_BOTTOM;
            if y >= top && y < top + line_height && x >= self.content_x {
                let local = x - self.content_x;
                let end = reply.glyph_x + if reply.glyph.is_some() { ACTION_GLYPH } else { 0. };
                let target = match &reply.name {
                    Some(name) if local < reply.name_x + name.width() && reply.author != 0 => Target::ReplyName,
                    Some(_) if local >= reply.snippet_x && local < end => Target::ReplyLine,
                    _ => Target::None,
                };
                return RowHit { target, pos: RowPos::START };
            }
        }
        if !self.grouped && self.name.is_some() {
            let announcement_card = self.thread_card.as_ref().filter(|card| card.announcement);
            if announcement_card.is_none() {
                let avatar = [ROW_PAD_LEFT, self.bubble_y + self.header_y, AVATAR, AVATAR];
                if inside(avatar) {
                    return RowHit { target: Target::Sender, pos: RowPos::START };
                }
            } else {
                let icon_box = [ROW_PAD_LEFT, self.bubble_y + self.header_y, AVATAR, 22.];
                if inside(icon_box) {
                    return RowHit { target: Target::ThreadCard, pos: RowPos::START };
                }
            }
            if let (Some(name), Some(time)) = (&self.name, &self.time) {
                let (name_x, name_y) = self.name_origin();
                let (time_x, time_y) = self.time_origin();
                let header_bottom = self.bubble_y + self.header_y + name.height().max(time.height());
                if y < header_bottom {
                    if let Some(card) = announcement_card {
                        if x >= name_x && x < name_x + name.width() {
                            let hit = name.hit(x - name_x, y - name_y);
                            return RowHit { target: Target::Sender, pos: RowPos::at(Part::Name, hit.pos.offset) };
                        }
                        if let Some(htitle) = &card.header_title
                            && x >= card.header_title_x
                            && x < card.header_title_x + htitle.width()
                        {
                            return RowHit { target: Target::ThreadCard, pos: RowPos::END };
                        }
                        if x >= time_x && x < time_x + time.width() {
                            let hit = time.hit(x - time_x, y - time_y);
                            return RowHit { target: Target::Time, pos: RowPos::at(Part::Time, hit.pos.offset) };
                        }
                        return RowHit { target: Target::None, pos: RowPos::START };
                    }
                    // Left of the time's start belongs to the name, the rest to the time.
                    return if x < name_x + name.width() + HEADER_GAP / 2. {
                        let hit = name.hit(x - name_x, y - name_y);
                        let over = x >= name_x && x < name_x + name.width();
                        RowHit { target: if over { Target::Sender } else { Target::None }, pos: RowPos::at(Part::Name, hit.pos.offset) }
                    } else {
                        let hit = time.hit(x - time_x, y - time_y);
                        let over = x >= time_x && x < time_x + time.width();
                        RowHit { target: if over { Target::Time } else { Target::None }, pos: RowPos::at(Part::Time, hit.pos.offset) }
                    };
                }
            }
        }
        if self.grouped
            && hovered
            && let Some(time) = &self.time
        {
            // The hover time in the 38 px gutter (`title={formatFullDateTime(…)}`).
            let (time_x, time_y) = self.time_origin();
            if inside([time_x, time_y, time.width(), time.height()]) {
                let pos = match &self.body {
                    Body::Rich { layout, .. } => RowPos { part: Part::Body, pos: layout.hit(x - self.content_x, y - self.bubble_y - self.body_y).pos },
                    _ => RowPos::START,
                };
                return RowHit { target: Target::Time, pos };
            }
        }
        if let Some(card) = &self.thread_card {
            let [cx, cy, cw, ch] = card.bounds;
            if inside([cx, self.bubble_y + cy, cw, ch]) {
                return RowHit { target: Target::ThreadCard, pos: RowPos::END };
            }
        }
        if !self.reactions_layout.is_empty() {
            for (i, pill) in self.reactions_layout.iter().enumerate() {
                let [px_, py_, pw_, ph_] = pill.bounds;
                if inside([px_, self.bubble_y + py_, pw_, ph_]) {
                    return RowHit { target: Target::Reaction(i as u16), pos: RowPos::END };
                }
            }
            if let Some([ax, ay, aw, ah]) = self.add_reaction_bounds
                && inside([ax, self.bubble_y + ay, aw, ah])
            {
                return RowHit { target: Target::AddReaction, pos: RowPos::END };
            }
        }
        for boxed in &self.media {
            let (slot_y, _) = self.slots[SLOT_ATTACHMENTS];
            if inside([self.content_x + boxed.x, self.bubble_y + slot_y + boxed.y, boxed.width, boxed.height]) && boxed.kind != MediaBoxKind::Grid {
                return RowHit { target: Target::Media, pos: RowPos::END };
            }
        }
        match &self.body {
            Body::Rich { layout, .. } => {
                let (local_x, local_y) = (x - self.content_x, y - self.bubble_y - self.body_y);
                let hit = layout.hit(local_x, local_y);
                let pos = RowPos { part: Part::Body, pos: hit.pos };
                let over = local_x >= 0. && local_x < self.content_width && local_y >= 0. && local_y < layout.height();
                if !over {
                    return RowHit { target: Target::None, pos };
                }
                if let Some(slot) = hit.slot {
                    if let Some(code) = self.codes.iter().find(|code| code.span == slot.span) {
                        return RowHit { target: code.target_at(local_x, local_y - code.y), pos };
                    }
                    return RowHit { target: Target::None, pos };
                }
                if let Some(group) = layout.spoiler_at(local_x, local_y, revealed_spoilers) {
                    return RowHit { target: Target::Spoiler(group), pos };
                }
                // An emoji is a button (`Twemoji`'s `onClick`), even inside a link's text.
                let target = match (layout.emoji_at(local_x, local_y), layout.link_at(local_x, local_y), layout.mention_at(local_x, local_y)) {
                    (Some((span, _)), _, _) => Target::Emoji(span),
                    (None, Some(span), _) => Target::Link(span),
                    (None, None, Some((_, MentionKind::User(uid)))) => Target::MentionUser(uid),
                    (None, None, _) if hit.span.is_some() => Target::Text,
                    (None, None, _) => Target::None,
                };
                RowHit { target, pos }
            }
            Body::Notice { .. } | Body::None | Body::Editor { .. } | Body::Card { .. } => {
                RowHit { target: Target::None, pos: if y < self.bubble_y + self.body_y { RowPos::START } else { RowPos::END } }
            }
        }
    }

    /// Clamps a position to this row's real content (a [`RowPos::START`] / [`RowPos::END`]
    /// sentinel, or a part the row doesn't have).
    pub fn resolve(&self, pos: RowPos, toward_end: bool) -> RowPos {
        let body_len = |end: bool| match &self.body {
            Body::Rich { layout, .. } => Some(if end { layout.end() } else { layout.start() }),
            _ => None,
        };
        let has_header = self.name.is_some();
        match pos.part {
            Part::Name | Part::Time if !has_header => match body_len(false) {
                Some(start) => RowPos { part: Part::Body, pos: start },
                None => pos,
            },
            Part::Body => match &self.body {
                Body::Rich { layout, .. } => RowPos { part: Part::Body, pos: pos.pos.min(layout.end()) },
                _ if has_header => {
                    // No body: the end of the time stands for it.
                    let len = self.time.as_ref().map_or(0, |time| time.paragraph().text().len() as u32);
                    RowPos::at(Part::Time, if toward_end || pos.pos.block > 0 { len } else { 0 })
                }
                _ => pos,
            },
            _ => pos,
        }
    }

    /// The word (`count` 2) or the block (`count` 3) around a position: a double / triple click.
    pub fn unit_at(&self, pos: RowPos, count: usize) -> (RowPos, RowPos) {
        let label_unit = |layout: &Rc<Layout>, part: Part| {
            let (from, to) = if count == 2 { layout.word_at(pos.pos.offset) } else { (0, layout.paragraph().text().len() as u32) };
            (RowPos::at(part, from), RowPos::at(part, to))
        };
        match (pos.part, &self.name, &self.time, &self.body) {
            (Part::Name, Some(name), _, _) => label_unit(name, Part::Name),
            (Part::Time, _, Some(time), _) => label_unit(time, Part::Time),
            (Part::Body, _, _, Body::Rich { layout, .. }) => {
                let (from, to) = if count == 2 { layout.word_at(pos.pos) } else { rich_block(layout, pos.pos.block) };
                (RowPos { part: Part::Body, pos: from }, RowPos { part: Part::Body, pos: to })
            }
            _ => (pos, pos),
        }
    }

    /// What a selection from `from` to `to` (both in this row) adds to a copy: what Chromium's
    /// Ctrl+C serialises from the renderer's DOM for the same selection (measured against the
    /// Electron client: see [`CopyText`]). The header's name and time and the body are blocks
    /// of their own; the avatar, the quoted reply line, the day divider and a grouped row's hover
    /// time are `user-select: none` and copy nothing; "(edited)" and the attachments' text come
    /// with the body's end.
    pub fn copy_text(&self, from: RowPos, to: RowPos, out: &mut CopyText) {
        let label_text = |layout: &Rc<Layout>, a: u32, b: u32| -> String {
            let text = layout.paragraph().text();
            let (a, b) = ((a as usize).min(text.len()), (b as usize).min(text.len()));
            text.get(a..b).unwrap_or("").to_string()
        };
        out.newlines(1);
        if let (Some(name), true) = (&self.name, from.part == Part::Name) {
            let end = if to.part == Part::Name { to.pos.offset } else { u32::MAX };
            out.text(&label_text(name, from.pos.offset, end));
            out.newlines(1);
        }
        if let (Some(time), true) = (&self.time, !self.grouped && from.part <= Part::Time && to.part >= Part::Time) {
            let start = if from.part == Part::Time { from.pos.offset } else { 0 };
            let end = if to.part == Part::Time { to.pos.offset } else { u32::MAX };
            out.text(&label_text(time, start, end));
            out.newlines(1);
        }
        match (&self.body, to.part == Part::Body) {
            (Body::Rich { layout, document }, true) => {
                let start = if from.part == Part::Body { from.pos } else { layout.start() };
                let end = to.pos.min(layout.end());
                let text = decibell_richtext::plain::as_copied_range(
                    document,
                    &self.message.content,
                    layout.text_pos(start, document),
                    layout.text_pos(end, document),
                );
                // `<span class="ml-1 select-none">(edited)</span>`: the global `.select-text *`
                // rule (`!important`) makes it selectable after all; its margin is no space.
                let edited = self.facts.edited && end >= layout.end();
                if text.is_empty() {
                    out.text(if edited { "(edited)" } else { "" });
                } else {
                    out.text(&text);
                    if edited {
                        out.append("(edited)");
                    }
                }
            }
            (Body::Notice { layout }, true) => out.text(&label_text(layout, 0, u32::MAX)),
            (Body::Card { layout, .. }, true) => out.text(&label_text(layout, 0, u32::MAX)),
            _ => {}
        }
        // The attachments come with the end of the row (a selection can't end inside them).
        if to >= self.resolve(RowPos::END, true) {
            out.newlines(1);
            attachments_copy(&self.message, out);
        }
    }
}

/// A copy being written: text with the line breaks between blocks held until more text comes
/// (Chromium's `TextIterator` writes a block's closing line break only before what follows it,
/// so a copy never ends in one; a "blank line" is two).
#[derive(Default)]
pub struct CopyText {
    out: String,
    pending: usize,
}

impl CopyText {
    /// At least `count` line breaks before the next text.
    pub fn newlines(&mut self, count: usize) {
        self.pending = self.pending.max(count);
    }

    /// `text` after the held line breaks (nothing for empty text).
    pub fn text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.out.is_empty() {
            self.out.extend(std::iter::repeat_n('\n', self.pending));
        }
        self.pending = 0;
        self.out.push_str(text);
    }

    /// `text` right after what came before, whatever line breaks were held (an inline element).
    pub fn append(&mut self, text: &str) {
        self.pending = 0;
        self.out.push_str(text);
    }

    pub fn finish(self) -> String {
        self.out
    }
}

/// A whole row's copy, what [`RowLayout::copy_text`] adds for a selection over all of it:
/// `header` = (the name as shown, the header's time) of a row that opens a group.
pub fn whole_row_copy(header: Option<(&str, &str)>, message: &Message, edited: bool, out: &mut CopyText) {
    out.newlines(1);
    if let Some((name, time)) = header {
        out.text(name);
        out.newlines(1);
        out.text(time);
        out.newlines(1);
    }
    if message.decrypt_error.is_none() && !message.content.is_empty() {
        let document = decibell_richtext::parse(&message.content, &decibell_richtext::ParseOptions::default());
        let end = decibell_richtext::plain::TextPos { span: document.spans().len(), offset: 0 };
        let text = decibell_richtext::plain::as_copied_range(&document, &message.content, decibell_richtext::plain::TextPos { span: 0, offset: 0 }, end);
        if text.is_empty() {
            out.text(if edited { "(edited)" } else { "" });
        } else {
            out.text(&text);
            if edited {
                out.append("(edited)");
            }
        }
    }
    out.newlines(1);
    attachments_copy(message, out);
}

/// JavaScript's `n.toFixed(1)` (ties round up, as the exact decimal value is compared).
fn to_fixed_1(value: f64) -> String {
    format!("{:.1}", (value * 10.).round() / 10.)
}

/// `formatFileSize` (attachmentHelpers.ts).
pub fn format_file_size(bytes: i64) -> String {
    let bytes = bytes.max(0) as f64;
    if bytes < 1024. {
        format!("{bytes} B")
    } else if bytes < 1024. * 1024. {
        format!("{} KB", to_fixed_1(bytes / 1024.))
    } else if bytes < 1024. * 1024. * 1024. {
        format!("{} MB", to_fixed_1(bytes / 1024. / 1024.))
    } else {
        format!("{} GB", to_fixed_1(bytes / 1024. / 1024. / 1024.))
    }
}

/// `formatDuration`: whole seconds, rounded.
fn format_duration(ms: u32) -> String {
    let total = (ms as f64 / 1000.).round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

/// The audio card's clock (`fmt`: seconds floored).
fn format_clock(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0. {
        return "0:00".into();
    }
    format!("{}:{:02}", (seconds / 60.).floor() as u64, (seconds % 60.).floor() as u64)
}

/// The attachment list's share of a copy (`AttachmentList.tsx` as Chromium serialises it,
/// measured against the Electron client): the pictures and videos first (their `<img alt>` is
/// the file name; a video card shows its name and size), a blank line after them (the download
/// button), then audio cards, documents and purged files in position order.
pub fn attachments_copy(message: &Message, out: &mut CopyText) {
    let mut sorted: Vec<&decibell_model::chat::Attachment> = message.attachments.iter().collect();
    sorted.sort_by_key(|a| a.position);
    let (media, rest): (Vec<_>, Vec<_>) =
        sorted.into_iter().partition(|a| a.purged_at == 0 && matches!(a.kind, AttachmentKind::Image | AttachmentKind::Video));
    for attachment in &media {
        out.newlines(1);
        out.text(&attachment.filename);
        if attachment.kind == AttachmentKind::Video {
            // The caption's name and size (or "Paused at …" once played; not tracked here).
            out.newlines(1);
            out.text(&format_file_size(attachment.size_bytes));
        }
    }
    if !media.is_empty() {
        out.newlines(2);
    }
    for attachment in rest {
        if attachment.purged_at > 0 {
            let name = if attachment.filename.is_empty() { "Attachment" } else { &attachment.filename };
            out.newlines(1);
            out.text(&format!("{name} (deleted by retention policy)"));
            continue;
        }
        match attachment.kind {
            AttachmentKind::Audio => {
                out.newlines(1);
                out.text(&attachment.filename);
                out.newlines(1);
                let size = format_file_size(attachment.size_bytes);
                if attachment.duration_ms > 0 {
                    out.text(&format!("{} · {size}", format_duration(attachment.duration_ms)));
                } else {
                    out.text(&size);
                }
                out.newlines(3);
                out.text(&format!("0:00 / {}", format_clock(attachment.duration_ms as f64 / 1000.)));
                out.newlines(2);
            }
            _ => {
                out.newlines(2);
                out.text(&attachment.filename);
                out.newlines(1);
                out.text(&format_file_size(attachment.size_bytes));
            }
        }
    }
}

/// The start and end of block `block` of a rich layout (a paragraph between code blocks).
fn rich_block(layout: &RichLayout, block: u32) -> (RichPos, RichPos) {
    // Blocks are text layouts and slots in y order: walk both lists together.
    let mut texts = layout.texts().peekable();
    let mut slots = layout.slots().peekable();
    let mut index = 0u32;
    loop {
        let text_first = match (texts.peek(), slots.peek()) {
            (Some((text_y, _)), Some(slot)) => *text_y <= slot.y,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => return (layout.start(), layout.end()),
        };
        let len = if text_first { texts.next().map_or(0, |(_, text)| text.paragraph().text().len() as u32) } else { slots.next().map_or(1, |_| 1) };
        if index == block {
            let at = |offset, affinity| RichPos { block, offset, affinity };
            return (at(0, decibell_text::Affinity::Downstream), at(len, decibell_text::Affinity::Upstream));
        }
        index += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn code_block(
    span: u32,
    code: &str,
    lang: Option<decibell_richtext::Lang>,
    expanded: bool,
    margin_top: f32,
    available: f32,
    style: &ChatStyle,
    engine: &Rc<Engine>,
    cx: &mut App,
    ready: &dyn Fn() -> Box<dyn FnOnce(&mut App)>,
) -> CodeBlockLayout {
    let scale = style.scale;
    let language = lang.and_then(|lang| Language::from_name(lang.grammar()));
    let spans = language.and_then(|language| engine.highlighted(language, code, cx, ready()));
    let text = engine.code_layout(code, spans.as_deref(), &style.code, Wrapping::PRE, f32::INFINITY, scale);
    let lines = code.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let collapsible = lines > CODE_COLLAPSE_LINES;
    let collapsed = collapsible && !expanded;
    let label = engine.label_layout(&code_label(lang), &style.code_label, Wrapping::NOWRAP, f32::INFINITY, scale);
    let foot = collapsible.then(|| {
        let text = if expanded { "COLLAPSE".to_string() } else { format!("EXPAND · {lines} LINES") };
        engine.label_layout(&text, &style.code_foot, Wrapping::NOWRAP, f32::INFINITY, scale)
    });

    let text_height = text.height();
    // A collapsed block scrolls inside `max-h-60`; its bar takes 10 px of the width.
    let mut vbar = collapsed && 2. * CODE_PAD_Y + text_height > CODE_COLLAPSED_MAX;
    let header = CODE_PAD_X + label.width() + 12. + 24. + CODE_PAD_X;
    let fit = |vbar: bool| (text.width() + 2. * CODE_PAD_X + if vbar { BAR } else { 0. }).max(header) + 2. * CODE_BORDER;
    // `w-fit min-w-48 max-w-full`.
    let width = fit(vbar).max(CODE_MIN_WIDTH).min(available);
    let room = |vbar: bool| width - 2. * CODE_BORDER - 2. * CODE_PAD_X - if vbar { BAR } else { 0. };
    let mut hbar = text.width() > room(vbar) + 0.01;
    if collapsed && hbar && !vbar && 2. * CODE_PAD_Y + text_height + BAR > CODE_COLLAPSED_MAX {
        vbar = true;
        hbar = text.width() > room(vbar) + 0.01;
    }
    let natural = 2. * CODE_PAD_Y + text_height + if hbar { BAR } else { 0. };
    let pre_height = if collapsed { natural.min(CODE_COLLAPSED_MAX) } else { natural };
    let foot_height = foot.as_ref().map_or(0., |foot| CODE_BORDER + 2. * CODE_FOOT_PAD_Y + foot.height().max(10.));
    CodeBlockLayout {
        span,
        y: 0.,
        height: layout_unit(margin_top + CODE_MARGIN_Y + 2. * CODE_BORDER + CODE_HEADER + pre_height + foot_height),
        margin_top,
        width,
        lines,
        collapsible,
        expanded,
        pre_height,
        hbar,
        vbar,
        language,
        label,
        foot,
        text,
        highlighted: spans.is_some(),
    }
}

fn math_block(span: u32, tex: &str, margin_top: f32, available: f32, style: &ChatStyle, engine: &Rc<Engine>) -> MathBlockLayout {
    let (formula, fallback, inner) = match engine.formula(tex, true, style.rich.size, style.scale) {
        Formula::Math(math) => {
            // `overflow-x-auto`: a formula wider than the column gets a bar.
            let height = math.height() + if math.width > available + 0.01 { BAR } else { 0. };
            (Some(math), None, height)
        }
        _ => {
            let mut error = style.notice;
            error.color = style.error;
            let layout = engine.label_layout(tex, &error, Wrapping::NORMAL, available, style.scale);
            let height = layout.height();
            (None, Some(layout), height)
        }
    };
    MathBlockLayout { span, y: 0., height: layout_unit(margin_top + MATH_MARGIN_Y + 2. * MATH_PAD_Y + inner), margin_top, formula, fallback }
}

impl CodeBlockLayout {
    /// The copy button's box, from the slot's top-left.
    fn copy_bounds(&self) -> [f32; 4] {
        [self.width - CODE_BORDER - CODE_PAD_X - 24., self.margin_top + CODE_BORDER + 4., 24., 24.]
    }

    fn pre_top(&self) -> f32 {
        self.margin_top + CODE_BORDER + CODE_HEADER
    }

    /// The range the code can scroll inside its box: (horizontal, vertical).
    pub fn scroll_range(&self) -> (f32, f32) {
        let room_x = self.width - 2. * CODE_BORDER - 2. * CODE_PAD_X - if self.vbar { BAR } else { 0. };
        let room_y = self.pre_height - if self.hbar { BAR } else { 0. };
        ((self.text.width() - room_x).max(0.), (2. * CODE_PAD_Y + self.text.height() - room_y).max(0.))
    }

    fn target_at(&self, x: f32, y: f32) -> Target {
        let copy = self.copy_bounds();
        if x >= copy[0] && x < copy[0] + copy[2] && y >= copy[1] && y < copy[1] + copy[3] {
            return Target::CodeCopy(self.span);
        }
        if x >= self.width || y < self.margin_top || y >= self.height - CODE_MARGIN_Y {
            return Target::None;
        }
        let pre_bottom = self.pre_top() + self.pre_height;
        if self.collapsible && y >= pre_bottom {
            return Target::CodeToggle(self.span);
        }
        if y >= self.pre_top() && y < pre_bottom { Target::CodeBody(self.span) } else { Target::None }
    }
}

/// What varies between two paints of the same row.
#[derive(Clone, Copy, Default)]
pub struct RowPaint<'a> {
    /// The pointer is over the row (the wash, the actions, a grouped row's time).
    pub hovered: bool,
    pub target: Target,
    /// The jump flash.
    pub highlighted: bool,
    /// The composer is replying to this row.
    pub reply_target: bool,
    pub can_delete: bool,
    pub can_react: bool,
    pub reactions_anim: Option<&'a ReactionAnimFrame<'a>>,
    /// The selection's share of the row.
    pub selection: Option<(RowPos, RowPos)>,
    /// The code block whose "copied" tick shows.
    pub copied: Option<u32>,
    /// The message copy action's "copied" tick shows.
    pub message_copied: bool,
    /// Scroll offsets (x, y) of the row's code blocks, by span.
    pub code_scroll: &'a [(u32, f32, f32)],
    /// 1-based inline spoiler group ids already revealed in this row.
    pub revealed_spoilers: &'a [u16],
    pub avatar: Option<&'a Arc<RenderImage>>,
    pub reply_avatar: Option<&'a Arc<RenderImage>>,
    pub thread_avatar: Option<&'a Arc<RenderImage>>,
    /// Slots drawn by another crate: skip the placeholders.
    pub slots_filled: bool,
}

/// `Twemoji`'s `hover:opacity-75`: the emoji under the pointer drawn at 75 % over what is under
/// it, as a veil of that background at 25 % over the drawn emoji (the same composite, as the
/// row's wash and the pane under it are flat colours there).
const EMOJI_HOVER_VEIL: f32 = 0.25;

fn rect(origin: Point<Pixels>, b: [f32; 4]) -> Bounds<Pixels> {
    Bounds::new(point(origin.x + px(b[0]), origin.y + px(b[1])), size(px(b[2]), px(b[3])))
}

fn icon(name: IconName, bounds: Bounds<Pixels>, color: Hsla, window: &mut Window, cx: &mut App) {
    // The theme's stroke scale is baked into a path built once per icon (audit 2, B-11).
    let path = decibell_ui::themed_icon_path(name, cx);
    let _ = window.paint_svg(bounds, path, None, TransformationMatrix::unit(), color, cx);
}

fn label_options(color: Hsla, selection: Option<(u32, u32)>, style: &ChatStyle) -> PaintOptions {
    PaintOptions {
        selection,
        selection_background: style.selection,
        selection_color: style.selection_text,
        underline_tag: None,
        color: Some(color),
    }
}

#[allow(clippy::too_many_arguments)]
fn avatar(
    bounds: Bounds<Pixels>,
    radius: Pixels,
    color: Hsla,
    letter: Option<&Rc<Layout>>,
    image: Option<&Arc<RenderImage>>,
    style: &ChatStyle,
    window: &mut Window,
    cx: &mut App,
) {
    if let Some(image) = image {
        let image_bounds = gpui::ObjectFit::Cover.get_bounds(bounds, image.size(0));
        let _ = window.paint_image(bounds, image_bounds, Corners::all(radius), image.clone(), 0, false);
        return;
    }
    let background = linear_gradient(135., linear_color_stop(color, 0.), linear_color_stop(darker(color), 1.));
    window.paint_quad(quad(bounds, Corners::all(radius), background, Edges::default(), transparent_black(), BorderStyle::default()));
    if let Some(letter) = letter {
        let origin = point(
            bounds.origin.x + (bounds.size.width - px(letter.width())) / 2.,
            bounds.origin.y + (bounds.size.height - px(letter.height())) / 2.,
        );
        letter.paint(origin, &label_options(style.av_fg, None, style), window, cx);
    }
}

impl RowLayout {
    /// The quoted line's author: their uid, the name the line shows and their account name (the
    /// name to fall back on), for the list to see whether a nickname change made it stale.
    pub fn reply_author(&self) -> Option<(Uid, &SharedString, &SharedString)> {
        self.reply.as_ref().filter(|line| line.author != 0).map(|line| (line.author, &line.shown, &line.account))
    }

    /// The sender name colour baked into this row (so role changes can invalidate stale rows).
    pub fn name_color(&self) -> Hsla {
        self.name_color
    }

    /// The quoted reply author's name colour baked into this row.
    pub fn reply_name_color(&self) -> Option<Hsla> {
        self.reply.as_ref().map(|line| line.name_color)
    }

    /// The thread card preview author (uid, shown name, account name, name color), if any.
    pub fn thread_preview_author(&self) -> Option<(Uid, &SharedString, &SharedString, Hsla)> {
        self.thread_card
            .as_ref()
            .filter(|card| card.preview_uid != 0)
            .map(|card| (card.preview_uid, &card.preview_shown, &card.preview_account, card.preview_name_color))
    }

    /// Paints the row with its top-left corner at `origin` (a whole device pixel), `width` wide.
    pub fn paint(&self, origin: Point<Pixels>, width: f32, paint: &RowPaint<'_>, style: &ChatStyle, window: &mut Window, cx: &mut App) {
        let scale = style.scale;
        // Boxes sit on whole device pixels, as Blink snaps them; text snaps its own baselines.
        let snap = |value: f32| px((value * scale).round() / scale);
        let at = |x: f32, y: f32| point(origin.x + snap(x), origin.y + snap(y));

        // The day divider: two hairlines and the date between them.
        if let Some(label) = &self.divider {
            let label_width = label.width();
            let line_y = DIVIDER_PAD_TOP + label.height() / 2.;
            let inner = width - ROW_PAD_LEFT - ROW_PAD_RIGHT;
            let side = ((inner - label_width - 2. * DIVIDER_GAP) / 2.).max(0.);
            for x in [ROW_PAD_LEFT, ROW_PAD_LEFT + side + DIVIDER_GAP + label_width + DIVIDER_GAP] {
                window.paint_quad(fill(Bounds::new(at(x, line_y), size(px(side), px(1.))), style.border));
            }
            label.paint(at(ROW_PAD_LEFT + side + DIVIDER_GAP, DIVIDER_PAD_TOP), &label_options(style.text_muted, None, style), window, cx);
        }
        // The `"NEW"` unread divider: a red hairline with a compact red pill badge on the right.
        if let Some(label) = &self.unread_divider {
            let pill_h = label.height() + 4.;
            let pill_w = label.width() + 10.;
            let pill_y = self.unread_divider_y + 6.;
            let line_y = pill_y + pill_h / 2.;
            let pill_x = (width - ROW_PAD_RIGHT - pill_w).max(ROW_PAD_LEFT);
            let line_w = (pill_x - ROW_PAD_LEFT - 4.).max(0.);
            if line_w > 0. {
                window.paint_quad(fill(Bounds::new(at(ROW_PAD_LEFT, line_y), size(px(line_w), px(1.))), style.error));
            }
            let pill = Bounds::new(at(pill_x, pill_y), size(px(pill_w), px(pill_h)));
            window.paint_quad(quad(pill, Corners::all(px(pill_h / 2.)), style.error, Edges::default(), transparent_black(), BorderStyle::default()));
            label.paint(at(pill_x + 5., pill_y + 2.), &label_options(gpui::white(), None, style), window, cx);
        }
        if !self.overlaid.get() {
            self.paint_bubble(origin, width, paint, style, window, cx);
        }
    }

    /// Everything of the row under its day divider (`MessageBubble`; the divider is a sibling
    /// element in the renderer, outside the bubble's entrance animation).
    pub fn paint_bubble(&self, origin: Point<Pixels>, width: f32, paint: &RowPaint<'_>, style: &ChatStyle, window: &mut Window, cx: &mut App) {
        let scale = style.scale;
        let snap = |value: f32| px((value * scale).round() / scale);
        let at = |x: f32, y: f32| point(origin.x + snap(x), origin.y + snap(y));
        let faded = |color: Hsla| if self.message.pending { Hsla { a: color.a * 0.5, ..color } } else { color };

        // The row's wash: jump flash > mention/reply rail > hover.
        let bubble = Bounds::new(at(0., self.bubble_y), size(px(width), px(self.height - self.bubble_y)));
        let railed = paint.reply_target || self.facts.replies_to_me || self.mentioned_me;
        let card = matches!(self.body, Body::Card { .. });
        let wash = if paint.highlighted || railed {
            Some(style.accent_soft)
        } else if paint.hovered && !card {
            // A notice card is no `MessageBubble`: no hover wash.
            Some(style.row_hover)
        } else {
            None
        };
        if let Some(wash) = wash {
            window.paint_quad(quad(bubble, Corners::all(style.radius_lg), wash, Edges::default(), transparent_black(), BorderStyle::default()));
        }
        if railed && !paint.highlighted {
            let rail = Bounds::new(at(0., self.bubble_y + RAIL_INSET_Y), size(px(RAIL_WIDTH), px(self.height - self.bubble_y - 2. * RAIL_INSET_Y)));
            window.paint_quad(quad(rail, Corners::all(px(RAIL_WIDTH / 2.)), style.accent, Edges::default(), transparent_black(), BorderStyle::default()));
        }

        // The quoted line and its spine.
        if let Some(reply) = &self.reply {
            let top = self.bubble_y + ROW_PAD_TOP;
            let line = style.reply_line;
            // From the avatar's centre line up to the line's middle, then right to 4 px short of
            // the mini avatar; it stops 2 px above the avatar.
            let spine_left = self.content_x - (GUTTER + AVATAR / 2. + 1.);
            let spine = Bounds::new(at(spine_left, top + line / 2. - 1.), size(px(GUTTER + AVATAR / 2. + 1. - 4.), px(line / 2. + 1. + 2.)));
            window.paint_quad(quad(
                spine,
                Corners { top_left: style.radius_sm, ..Corners::default() },
                transparent_black(),
                Edges { left: px(2.), top: px(2.), ..Edges::default() },
                style.spine,
                BorderStyle::default(),
            ));
            let hovered = paint.target == Target::ReplyLine;
            let text = if hovered && reply.name.is_some() { style.text_primary } else { style.text_muted };
            let mini = Bounds::new(at(self.content_x, top + (line - REPLY_AVATAR) / 2.), size(px(REPLY_AVATAR), px(REPLY_AVATAR)));
            match &reply.name {
                Some(name) => {
                    avatar(mini, style.reply_avatar_radius, reply.avatar_color, reply.avatar_letter.as_ref(), paint.reply_avatar, style, window, cx);
                    let mut options = label_options(reply.name_color, None, style);
                    if paint.target == Target::ReplyName {
                        options.underline_tag = Some(0);
                    }
                    name.paint(at(self.content_x + reply.name_x, top + (line - name.height()) / 2.), &options, window, cx);
                }
                None => {
                    window.paint_quad(quad(mini, Corners::all(style.reply_avatar_radius), style.surface_active, Edges::default(), transparent_black(), BorderStyle::default()));
                    let glyph = Bounds::new(mini.origin + point(px(3.), px(3.)), size(px(10.), px(10.)));
                    icon(IconName::ChatReplyDeleted, glyph, style.text_muted, window, cx);
                }
            }
            if let Some(snippet) = &reply.snippet {
                snippet.paint(at(self.content_x + reply.snippet_x, top + (line - snippet.height()) / 2.), &label_options(text, None, style), window, cx);
            }
            if let Some(glyph) = reply.glyph {
                let bounds = Bounds::new(at(self.content_x + reply.glyph_x, top + (line - ACTION_GLYPH) / 2.), size(px(ACTION_GLYPH), px(ACTION_GLYPH)));
                icon(glyph, bounds, text, window, cx);
            }
        }

        // Avatar, name, time.
        let selection_in = |part: Part| -> Option<(u32, u32)> {
            let (from, to) = paint.selection?;
            if from.part > part || to.part < part {
                return None;
            }
            Some((if from.part == part { from.pos.offset } else { 0 }, if to.part == part { to.pos.offset } else { u32::MAX }))
        };
        let announcement_card = self.thread_card.as_ref().filter(|card| card.announcement);
        if let Some(name) = &self.name {
            if let Some(card) = announcement_card {
                // Discord-style thread icon in the left gutter aligned with the header line,
                // connected to the preview card below via a curved L-shaped spine.
                let icon_size = 18.;
                let header_h = name.height().max(icon_size);
                let icon_x = ROW_PAD_LEFT + (AVATAR - icon_size) / 2.;
                let icon_y = self.bubble_y + self.header_y + (header_h - icon_size) / 2.;
                let glyph = Bounds::new(at(icon_x, icon_y), size(px(icon_size), px(icon_size)));
                icon(IconName::ChatThread, glyph, faded(style.text_muted), window, cx);

                let [_, ry, _, rh] = card.bounds;
                let spine_x = ROW_PAD_LEFT + AVATAR / 2. - 1.;
                let spine_top = icon_y + icon_size + 3.;
                let card_mid_y = self.bubble_y + ry + rh / 2.;
                let spine_h = (card_mid_y - spine_top).max(6.);
                let spine_w = (self.content_x - 4. - spine_x).max(8.);
                window.paint_quad(quad(
                    Bounds::new(at(spine_x, spine_top), size(snap(spine_w), snap(spine_h))),
                    Corners { bottom_left: px(6.), ..Corners::default() },
                    transparent_black(),
                    Edges { left: px(2.), bottom: px(2.), ..Edges::default() },
                    faded(style.spine),
                    BorderStyle::default(),
                ));
            } else {
                let bounds = Bounds::new(at(ROW_PAD_LEFT, self.bubble_y + self.header_y), size(px(AVATAR), px(AVATAR)));
                avatar(bounds, style.avatar_radius, self.avatar_color, self.avatar_letter.as_ref(), paint.avatar, style, window, cx);
            }
            let (x, y) = self.name_origin();
            let mut options = label_options(faded(self.name_color), selection_in(Part::Name), style);
            if paint.target == Target::Sender {
                options.underline_tag = Some(0);
            }
            name.paint(at(x, y), &options, window, cx);

            if let Some(card) = announcement_card {
                let base_y = self.bubble_y + self.header_y + self.header_baseline;
                if let Some(verb) = &card.header_verb {
                    verb.paint(
                        at(card.header_verb_x, base_y - verb.first_baseline()),
                        &label_options(faded(style.text_muted), None, style),
                        window,
                        cx,
                    );
                }
                if let Some(htitle) = &card.header_title {
                    let mut opts = label_options(faded(style.text_bright), None, style);
                    if paint.target == Target::ThreadCard {
                        opts.underline_tag = Some(0);
                    }
                    htitle.paint(at(card.header_title_x, base_y - htitle.first_baseline()), &opts, window, cx);
                }
                if let Some(dot) = &card.header_dot {
                    dot.paint(
                        at(card.header_dot_x, base_y - dot.first_baseline()),
                        &label_options(faded(style.text_muted), None, style),
                        window,
                        cx,
                    );
                }
            }
        }
        if let Some(time) = &self.time
            && (!self.grouped || paint.hovered)
        {
            let (x, y) = self.time_origin();
            let color = if self.grouped { style.text_muted } else { faded(style.text_muted) };
            time.paint(at(x, y), &label_options(color, if self.grouped { None } else { selection_in(Part::Time) }, style), window, cx);
        }

        if decibell_harness::probes::enabled() {
            // The self-tests read the colours a row hands the painter (`content-pending-faded`): a
            // frame read back from the GPU here captures only scenes with video in them.
            let text = if self.message.pending { style.rich_pending.color } else { style.rich.color };
            let name = self.name.as_ref().map(|_| faded(self.name_color).a);
            let time = self.time.as_ref().filter(|_| !self.grouped).map(|_| faded(style.text_muted).a);
            let key = self.message.nonce.clone().unwrap_or_else(|| self.message.id.to_string().into());
            decibell_harness::probes::text(
                format!("row-paint:{key}"),
                &format!("{} {} {}", name.unwrap_or(-1.), time.unwrap_or(-1.), text.a).into(),
            );
        }

        // The body.
        let body_origin = at(self.content_x, self.bubble_y + self.body_y);
        match &self.body {
            Body::Rich { layout, .. } => {
                let selection = match paint.selection {
                    Some((from, to)) if to.part == Part::Body => {
                        let start = if from.part == Part::Body { from.pos } else { layout.start() };
                        if start == layout.start() && to.pos >= layout.end() { RichSelection::All } else { RichSelection::Range(start, to.pos) }
                    }
                    _ => RichSelection::None,
                };
                let rich = RichPaint {
                    selection,
                    selection_background: style.selection,
                    selection_color: style.selection_text,
                    hovered_link: match paint.target {
                        Target::Link(span) => Some(span),
                        _ => None,
                    },
                    revealed_spoilers: paint.revealed_spoilers,
                    hovered_spoiler: match paint.target {
                        Target::Spoiler(group) => Some(group),
                        _ => None,
                    },
                };
                layout.paint(body_origin, &rich, window, cx);
                if let Target::Emoji(span) = paint.target
                    && let Some([x, y, w, h]) = layout.emoji_box(span)
                {
                    // What is under the emoji: the row's wash (it is hovered) over the pane.
                    let under = match wash {
                        Some(wash) => style.bg_mid.blend(wash),
                        None => style.bg_mid,
                    };
                    let veil = Bounds::new(point(body_origin.x + px(x), body_origin.y + px(y)), size(px(w), px(h)));
                    window.paint_quad(fill(veil, Hsla { a: EMOJI_HOVER_VEIL, ..under }));
                }
                for code in &self.codes {
                    let selected = slot_selected(&selection, layout, code.span);
                    let scroll = paint.code_scroll.iter().find(|(span, ..)| *span == code.span).map_or((0., 0.), |(_, x, y)| (*x, *y));
                    code.paint(point(body_origin.x, body_origin.y + snap(code.y)), paint, selected, scroll, style, window, cx);
                }
                for math in &self.maths {
                    let top = body_origin.y + snap(math.y + math.margin_top + MATH_PAD_Y);
                    let clip = Bounds::new(point(body_origin.x, top), size(px(self.content_width), px(math.height - math.margin_top - MATH_MARGIN_Y - 2. * MATH_PAD_Y)));
                    window.with_content_mask(Some(gpui::ContentMask { bounds: clip }), |window| {
                        if let Some(formula) = &math.formula {
                            formula.paint(point(body_origin.x, top + px(formula.ascent)), self.content_width, &style.math, window, cx);
                        } else if let Some(fallback) = &math.fallback {
                            fallback.paint(point(body_origin.x, top), &PaintOptions::default(), window, cx);
                        }
                    });
                }
            }
            Body::Notice { layout } => {
                let line = layout.height().max(12.);
                let lock = Bounds::new(body_origin + point(px(0.), snap((line - 12.) / 2.)), size(px(12.), px(12.)));
                icon(IconName::ChatLock, lock, style.text_muted, window, cx);
                layout.paint(body_origin + point(px(18.), snap((line - layout.height()) / 2.)), &PaintOptions::default(), window, cx);
            }
            Body::Card { card, layout } => {
                // `rounded-md border border-warning/10 bg-warning/[0.06]`.
                let bounds = Bounds::new(at(card[0], self.bubble_y + card[1]), size(snap(card[2]), snap(card[3])));
                let tint = |alpha: f32| Hsla { a: style.warning.a * alpha, ..style.warning };
                window.paint_quad(quad(bounds, Corners::all(style.radius_md), tint(0.06), Edges::all(px(CARD_BORDER)), tint(0.1), BorderStyle::default()));
                // `mt-px h-8 w-8 rounded-full bg-warning/[0.12]` with the 16 px glyph in it.
                let circle = Bounds::new(
                    at(card[0] + CARD_BORDER + CARD_PAD_X, self.bubble_y + card[1] + CARD_BORDER + CARD_PAD_Y + CARD_ICON_MARGIN_TOP),
                    size(px(CARD_ICON), px(CARD_ICON)),
                );
                window.paint_quad(quad(circle, Corners::all(px(CARD_ICON / 2.)), tint(0.12), Edges::default(), transparent_black(), BorderStyle::default()));
                let glyph = Bounds::new(circle.origin + point(px(8.), px(8.)), size(px(16.), px(16.)));
                icon(IconName::AlertTriangle, glyph, style.warning, window, cx);
                let selection = match paint.selection {
                    Some((_, to)) if to.part == Part::Body => Some((0, u32::MAX)),
                    _ => None,
                };
                let options = PaintOptions { selection, selection_background: style.selection, selection_color: style.selection_text, underline_tag: None, color: None };
                layout.paint(body_origin, &options, window, cx);
            }
            Body::None | Body::Editor { .. } => {}
        }

        // The placeholders of the attachment slot.
        if !paint.slots_filled {
            let (slot_y, _) = self.slots[SLOT_ATTACHMENTS];
            for boxed in &self.media {
                // The download button shows with the row's hover (`opacity-0 group-hover/media`).
                if boxed.kind == MediaBoxKind::Download && !paint.hovered {
                    continue;
                }
                let bounds = Bounds::new(at(self.content_x + boxed.x, self.bubble_y + slot_y + boxed.y), size(px(boxed.width), px(boxed.height)));
                let (radius, background, border) = match boxed.kind {
                    MediaBoxKind::Image => (style.radius_lg, style.bg_secondary, style.border),
                    MediaBoxKind::Grid => (style.radius_md, transparent_black(), style.border_divider),
                    MediaBoxKind::Card => (style.radius_lg, style.bg_light, style.border),
                    MediaBoxKind::Download => (style.radius_sm, style.bg_secondary, style.border),
                };
                // Grid cells are square-cornered inside the grid's rounded frame.
                let in_grid = boxed.kind == MediaBoxKind::Image && self.media.first().is_some_and(|first| first.kind == MediaBoxKind::Grid);
                let (radius, edges) = if in_grid { (px(0.), Edges::default()) } else { (radius, Edges::all(px(1.))) };
                window.paint_quad(quad(bounds, Corners::all(radius), faded(background), edges, border, BorderStyle::default()));
                if boxed.kind == MediaBoxKind::Download {
                    let glyph = Bounds::new(bounds.origin + point(px(8.), px(8.)), size(px(16.), px(16.)));
                    icon(IconName::ViewerDownload, glyph, style.text_muted, window, cx);
                }
            }
        }

        // Discord-style thread preview box (both standalone announcements and inline child threads).
        if let Some(card) = &self.thread_card {
            const PAD_X: f32 = 12.;
            const PAD_Y: f32 = 9.;
            const CHEV_GAP: f32 = 2.;
            const CHEV_SIZE: f32 = 12.;
            const LOCK_GAP: f32 = 4.;
            const LOCK_SIZE: f32 = 11.;

            let [rx, ry, rw, rh] = card.bounds;
            let bounds = Bounds::new(at(rx, self.bubble_y + ry), size(snap(rw), snap(rh)));
            let over = paint.target == Target::ThreadCard;
            let bg = if over { style.bg_light } else { style.bg_secondary };
            let border = if over { style.accent.opacity(0.55) } else { style.border };
            window.paint_quad(quad(
                bounds,
                Corners::all(style.radius_lg),
                faded(bg),
                Edges::all(px(1.)),
                faded(border),
                BorderStyle::default(),
            ));

            // Row 1: bold white thread name + accent-blue message count + chevron (+ optional lock).
            let row1_top = bounds.origin.y + px(PAD_Y);
            let name_y = row1_top + snap((card.row1_h - card.name.height()) / 2.);
            card.name.paint(
                point(bounds.origin.x + px(PAD_X), name_y),
                &PaintOptions {
                    color: Some(faded(style.text_bright)),
                    ..PaintOptions::default()
                },
                window,
                cx,
            );
            let count_color = if card.archived { style.text_muted } else { style.accent_bright };
            let count_y = row1_top + snap((card.row1_h - card.count.height()) / 2.);
            let count_x = bounds.origin.x + snap(card.count_x);
            card.count.paint(
                point(count_x, count_y),
                &PaintOptions {
                    color: Some(faded(count_color)),
                    ..PaintOptions::default()
                },
                window,
                cx,
            );
            let chev_x = count_x + px(card.count.width() + CHEV_GAP);
            let chev_y = row1_top + snap((card.row1_h - CHEV_SIZE) / 2.);
            icon(
                IconName::ChevronRight,
                Bounds::new(point(chev_x, chev_y), size(px(CHEV_SIZE), px(CHEV_SIZE))),
                faded(count_color),
                window,
                cx,
            );
            if card.locked {
                let lock_x = chev_x + px(CHEV_SIZE + LOCK_GAP);
                let lock_y = row1_top + snap((card.row1_h - LOCK_SIZE) / 2.);
                icon(
                    IconName::ChatLock,
                    Bounds::new(point(lock_x, lock_y), size(px(LOCK_SIZE), px(LOCK_SIZE))),
                    faded(style.text_muted),
                    window,
                    cx,
                );
            }

            // Row 2: 16x16 mini avatar + role-colored author name + snippet + relative timestamp.
            let row2_top = bounds.origin.y + snap(card.row2_y);
            let mini = Bounds::new(
                point(bounds.origin.x + px(PAD_X), row2_top + snap((card.row2_h - REPLY_AVATAR) / 2.)),
                size(px(REPLY_AVATAR), px(REPLY_AVATAR)),
            );
            avatar(
                mini,
                style.reply_avatar_radius,
                card.preview_avatar_color,
                card.preview_avatar_letter.as_ref(),
                paint.thread_avatar,
                style,
                window,
                cx,
            );
            if let Some(pname) = &card.preview_name {
                pname.paint(
                    point(bounds.origin.x + snap(card.preview_name_x), row2_top + snap((card.row2_h - pname.height()) / 2.)),
                    &label_options(faded(card.preview_name_color), None, style),
                    window,
                    cx,
                );
            }
            if let Some(snippet) = &card.preview_snippet {
                let snippet_color = if card.preview_has_msg { style.text_primary } else { style.text_muted };
                snippet.paint(
                    point(bounds.origin.x + snap(card.preview_snippet_x), row2_top + snap((card.row2_h - snippet.height()) / 2.)),
                    &label_options(faded(snippet_color), None, style),
                    window,
                    cx,
                );
            }
            if let Some(ptime) = &card.preview_time {
                ptime.paint(
                    point(bounds.origin.x + snap(card.preview_time_x), row2_top + snap((card.row2_h - ptime.height()) / 2.)),
                    &label_options(faded(style.text_muted), None, style),
                    window,
                    cx,
                );
            }
        }

        // Reaction pills below the message + trailing `+` button.
        // Exiting ghost pills are painted by `MessageList::fade_elements` inside GPUI opacity
        // wrappers so Twemoji PNGs, text, and quads fade uniformly without clipping.
        if !self.reactions_layout.is_empty() {
            let emoji_engine = decibell_text::Engine::global(cx);
            let pill_radius = Corners::all(style.radius_md.max(px(6.)));
            let neutral_bg = style.bg_secondary;
            let neutral_hover_bg = style.bg_light;
            let neutral_border = style.border;
            let me_bg = Hsla { a: style.accent.a * 0.16, ..style.accent };
            let me_hover_bg = Hsla { a: style.accent.a * 0.24, ..style.accent };
            let me_border = Hsla { a: style.accent.a * 0.65, ..style.accent };

            let mix = decibell_ui::motion::mix;
            let fade_c = |c: Hsla, a: f32| Hsla { a: c.a * a, ..c };

            for (i, pill) in self.reactions_layout.iter().enumerate() {
                let anim = paint.reactions_anim.and_then(|a| a.pill(i as u16));
                let over = paint.target == Target::Reaction(i as u16);
                let pill_scale = anim.map_or(1., |a| a.pill_scale);
                let pill_opacity = anim.map_or(1., |a| a.pill_opacity);
                let offset_y = anim.map_or(0., |a| a.pill_offset_y);
                let emoji_scale = anim.map_or(1., |a| a.emoji_scale);

                let [bx, by, bw, bh] = pill.bounds;
                let cx_p = bx + bw / 2.;
                let cy_p = self.bubble_y + by + bh / 2. + offset_y;
                let sw = bw * pill_scale;
                let sh = bh * pill_scale;
                let bounds = Bounds::new(at(cx_p - sw / 2., cy_p - sh / 2.), size(px(sw), px(sh)));

                let (base_bg, base_border, base_fg) = if pill.me {
                    (if over { me_hover_bg } else { me_bg }, me_border, style.accent_bright)
                } else {
                    (if over { neutral_hover_bg } else { neutral_bg }, if over { style.border_divider } else { neutral_border }, style.text_secondary)
                };
                let (bg, border, fg) = if let Some(a) = anim
                    && a.color_mix_t < 1.
                {
                    let (old_bg, old_border, old_fg) = if a.color_from_me {
                        (me_bg, me_border, style.accent_bright)
                    } else {
                        (neutral_bg, neutral_border, style.text_secondary)
                    };
                    (mix(old_bg, base_bg, a.color_mix_t), mix(old_border, base_border, a.color_mix_t), mix(old_fg, base_fg, a.color_mix_t))
                } else {
                    (base_bg, base_border, base_fg)
                };

                // Expanding accent ripple ring on local react.
                if let Some(a) = anim
                    && a.ripple_t > 0.
                    && a.ripple_t < 1.
                {
                    let expand = 1. + a.ripple_t * 0.24;
                    let rw = bw * expand;
                    let rh = bh * expand;
                    let r_bounds = Bounds::new(at(cx_p - rw / 2., cy_p - rh / 2.), size(px(rw), px(rh)));
                    let r_alpha = (1. - a.ripple_t) * 0.55;
                    let r_color = Hsla { a: style.accent.a * r_alpha, ..style.accent };
                    window.paint_quad(quad(r_bounds, Corners::all(px(sh * 0.35)), transparent_black(), Edges::all(px(1.5)), r_color, BorderStyle::default()));
                }

                window.paint_quad(quad(bounds, pill_radius, fade_c(bg, pill_opacity), Edges::all(px(1.)), fade_c(border, pill_opacity), BorderStyle::default()));

                // Emoji (Twemoji or system font fallback) with boop pulse.
                let base_emoji_w = pill.fallback_emoji_layout.as_ref().map_or(REACTION_EMOJI_PX, |l| l.width().max(REACTION_EMOJI_PX));
                let esize = REACTION_EMOJI_PX * emoji_scale * pill_scale;
                let ex = bx + REACTION_PAD_X + base_emoji_w / 2.;
                let ey = self.bubble_y + by + bh / 2. + offset_y;
                let e_bounds = Bounds::new(at(ex - esize / 2., ey - esize / 2.), size(px(esize), px(esize)));
                if let Some(asset) = pill.asset {
                    emoji_engine.emoji.paint(asset, e_bounds, window, cx);
                } else if let Some(fl) = &pill.fallback_emoji_layout {
                    let fx = ex - fl.width() / 2.;
                    let fy = ey - fl.height() / 2.;
                    fl.paint(at(fx, fy), &label_options(fade_c(style.text_primary, pill_opacity), None, style), window, cx);
                }

                // Count label with clipped vertical odometer roll when count changes.
                let count_x = bx + REACTION_PAD_X + base_emoji_w + REACTION_INNER_GAP;
                let count_y = self.bubble_y + by + (bh - pill.count_layout.height()) / 2. + offset_y;
                if let Some(a) = anim
                    && let Some((rt, dir, old_layout)) = &a.count_roll
                {
                    let mask_bounds = Bounds::new(
                        at(count_x - 2., self.bubble_y + by + 2. + offset_y),
                        size(px(pill.count_layout.width().max(old_layout.width()) + 4.), px(bh - 4.)),
                    );
                    let travel = 11.;
                    let old_y = count_y - dir * travel * rt;
                    let new_y = count_y + dir * travel * (1. - rt);
                    let old_alpha = (1. - rt) * pill_opacity;
                    let new_alpha = rt * pill_opacity;
                    window.with_content_mask(Some(gpui::ContentMask { bounds: mask_bounds }), |window| {
                        old_layout.paint(at(count_x, old_y), &label_options(fade_c(fg, old_alpha), None, style), window, cx);
                        pill.count_layout.paint(at(count_x, new_y), &label_options(fade_c(fg, new_alpha), None, style), window, cx);
                    });
                } else {
                    pill.count_layout.paint(at(count_x, count_y), &label_options(fade_c(fg, pill_opacity), None, style), window, cx);
                }
            }

            // Trailing `+` add-reaction button (shown when hovering row or when it's itself hovered).
            if paint.hovered
                && let Some([ax, ay, aw, ah]) = self.add_reaction_bounds
            {
                let over = paint.target == Target::AddReaction;
                let bounds = Bounds::new(at(ax, self.bubble_y + ay), size(px(aw), px(ah)));
                let bg = if over { style.bg_light } else { style.bg_secondary };
                let border = if over { style.border_divider } else { style.border };
                window.paint_quad(quad(bounds, pill_radius, bg, Edges::all(px(1.)), border, BorderStyle::default()));
                let g = 14.;
                let glyph = Bounds::new(bounds.origin + point(px((aw - g) / 2.), px((ah - g) / 2.)), size(px(g), px(g)));
                icon(IconName::ChatReact, glyph, if over { style.text_bright } else { style.text_muted }, window, cx);
            }
        }

        // Hover actions are painted in the list's top-most pass (`MessageList::paint_hover_actions`)
        // so the overhanging floating dock always renders above neighbouring rows and media slots.
    }

    /// Paints a single exiting reaction pill shrinking around its center at full alpha; the caller
    /// wraps this in a GPUI `div().opacity(...)` so the pill quad, count text, and Twemoji PNG fade
    /// uniformly as one layer.
    pub fn paint_exiting_reaction_pill(
        origin: Point<Pixels>,
        bubble_y: f32,
        ghost: &ExitingReactionGhost,
        style: &ChatStyle,
        window: &mut Window,
        cx: &mut App,
    ) {
        let emoji_engine = decibell_text::Engine::global(cx);
        let at = |x: f32, y: f32| origin + point(px(x), px(y));
        let pill_radius = Corners::all(style.radius_md.max(px(6.)));
        let (bg, border, fg) = if ghost.was_me {
            (Hsla { a: style.accent.a * 0.16, ..style.accent }, Hsla { a: style.accent.a * 0.65, ..style.accent }, style.accent_bright)
        } else {
            (style.bg_secondary, style.border, style.text_secondary)
        };
        let t = ghost.progress.clamp(0., 1.);
        let g_scale = 1. - 0.45 * t;
        let [bx, by, bw, bh] = ghost.bounds;
        let cx_p = bx + bw / 2.;
        let cy_p = bubble_y + by + bh / 2.;
        let sw = bw * g_scale;
        let sh = bh * g_scale;
        let bounds = Bounds::new(at(cx_p - sw / 2., cy_p - sh / 2.), size(px(sw), px(sh)));
        window.paint_quad(quad(bounds, pill_radius, bg, Edges::all(px(1.)), border, BorderStyle::default()));
        let base_emoji_w = ghost.fallback_emoji_layout.as_ref().map_or(REACTION_EMOJI_PX, |l| l.width().max(REACTION_EMOJI_PX));
        let esize = REACTION_EMOJI_PX * g_scale;
        let ex = bx + REACTION_PAD_X + base_emoji_w / 2.;
        let e_bounds = Bounds::new(at(ex - esize / 2., cy_p - esize / 2.), size(px(esize), px(esize)));
        if let Some(asset) = ghost.asset {
            emoji_engine.emoji.paint(asset, e_bounds, window, cx);
        } else if let Some(fl) = &ghost.fallback_emoji_layout {
            fl.paint(at(ex - fl.width() / 2., cy_p - fl.height() / 2.), &label_options(style.text_primary, None, style), window, cx);
        }
        let count_x = bx + REACTION_PAD_X + base_emoji_w + REACTION_INNER_GAP;
        let count_y = cy_p - ghost.count_layout.height() / 2.;
        ghost.count_layout.paint(at(count_x, count_y), &label_options(fg, None, style), window, cx);
    }

    /// The 3D overhanging floating action dock straddling the hovered message's top-right edge.
    #[allow(clippy::too_many_arguments)]
    pub fn paint_actions(
        &self,
        origin: Point<Pixels>,
        width: f32,
        min_top: f32,
        appear: f32,
        paint: &RowPaint<'_>,
        style: &ChatStyle,
        window: &mut Window,
        cx: &mut App,
    ) {
        if !paint.hovered || appear <= 0. {
            return;
        }
        let Some(bar) = self.action_bar(width, paint.can_delete, paint.can_react, min_top) else { return };
        let alpha = appear.clamp(0., 1.);
        let lift_y = 3. * (1. - alpha);
        let shift = point(origin.x, origin.y + px(lift_y));
        let fade = |c: Hsla| Hsla { a: c.a * alpha, ..c };

        let bar_rect = rect(shift, bar.bounds);
        let bar_radius = Corners::all(style.radius_lg);

        // 3D elevation drop shadow so the dock clearly lifts off the message and previous row.
        let shadows = [
            gpui::BoxShadow {
                color: Hsla { h: 0., s: 0., l: 0., a: 0.72 * alpha },
                offset: point(px(0.), px(8.)),
                blur_radius: px(20.),
                spread_radius: px(-2.),
                inset: false,
            },
            gpui::BoxShadow {
                color: Hsla { h: 0., s: 0., l: 0., a: 0.55 * alpha },
                offset: point(px(0.), px(2.)),
                blur_radius: px(6.),
                spread_radius: px(0.),
                inset: false,
            },
        ];
        window.paint_drop_shadows(bar_rect, bar_radius, &shadows);

        // Elevated dock card + crisp 1 px border.
        let dock_bg = fade(style.bg_lighter);
        let dock_border = fade(Hsla { l: (style.border.l + 0.04).min(1.), ..style.border });
        window.paint_quad(quad(bar_rect, bar_radius, dock_bg, Edges::all(px(1.)), dock_border, BorderStyle::default()));

        // Subtle 1 px inner top specular edge for tactile 3D polish.
        let inset_x = f32::from(style.radius_lg).min(bar.bounds[2] / 4.);
        let specular = Bounds::new(
            point(bar_rect.origin.x + px(inset_x), bar_rect.origin.y + px(1.)),
            size(bar_rect.size.width - px(inset_x * 2.), px(1.)),
        );
        let sheen = Hsla { h: 0., s: 0., l: 1., a: 0.06 * alpha };
        window.paint_quad(fill(specular, sheen));

        // Vertical hairline dividers separating [reactions] | [Copy/Reply/Edit] | [Delete].
        for dx in bar.dividers.into_iter().flatten() {
            let dy = bar.bounds[1] + (bar.bounds[3] - ACTION_DIVIDER_H) / 2.;
            let divider = rect(shift, [dx, dy, ACTION_DIVIDER_W, ACTION_DIVIDER_H]);
            window.paint_quad(fill(divider, fade(style.border_divider)));
        }

        // Action buttons.
        let btn_radius = Corners::all(px(5.));
        let emoji_engine = decibell_text::Engine::global(cx);
        for (action, bounds) in bar.buttons() {
            let over = paint.target == Target::Action(action);
            let button = rect(shift, bounds);
            if over {
                let hover_bg = match action {
                    RowAction::Delete => fade(Hsla { a: style.error.a * 0.14, ..style.error }),
                    _ => fade(style.surface_active),
                };
                window.paint_quad(quad(button, btn_radius, hover_bg, Edges::default(), transparent_black(), BorderStyle::default()));
            }
            if let RowAction::QuickReact(slot) = action {
                let idx = (slot as usize).min(2);
                let (pop_scale, pop_y) = paint.reactions_anim.map_or((if over { 1.15 } else { 1. }, if over { -1. } else { 0. }), |a| a.quick_react_pop[idx]);
                let esize = QUICK_REACT_EMOJI_PX * pop_scale;
                let gx = (ACTION_W - esize) / 2.;
                let gy = (ACTION_H - esize) / 2. + pop_y;
                let glyph = Bounds::new(button.origin + point(px(gx), px(gy)), size(px(esize), px(esize)));
                if let Some(asset) = paint.reactions_anim.and_then(|a| a.quick_react_assets[idx]) {
                    emoji_engine.emoji.paint(asset, glyph, window, cx);
                } else if let Some(em) = paint.reactions_anim.map(|a| &a.quick_react[idx]) {
                    let estyle = decibell_text::TextStyle::new(style.reaction_count.face.clone(), esize * 0.85, style.text_primary).leading(1.0);
                    let layout = emoji_engine.label_layout(em, &estyle, Wrapping::NOWRAP, f32::INFINITY, style.scale);
                    layout.paint(button.origin + point(px((ACTION_W - layout.width()) / 2.), px((ACTION_H - layout.height()) / 2. + pop_y)), &label_options(fade(style.text_primary), None, style), window, cx);
                }
                continue;
            }
            let (name, color) = match action {
                RowAction::QuickReact(_) => unreachable!(),
                RowAction::React => (IconName::ChatReact, if over { style.text_bright } else { style.text_secondary }),
                RowAction::Copy if paint.message_copied => (IconName::ChatCopied, style.success),
                RowAction::Copy => (IconName::ChatCopy, if over { style.text_bright } else { style.text_secondary }),
                RowAction::Reply => (IconName::ChatReply, if over { style.text_bright } else { style.text_secondary }),
                RowAction::Edit => (IconName::ChatEdit, if over { style.text_bright } else { style.text_secondary }),
                RowAction::Delete => (
                    IconName::ChatTrash,
                    if over { style.error } else { Hsla { a: style.error.a * 0.72, ..style.error } },
                ),
            };
            let gx = (ACTION_W - ACTION_ICON) / 2.;
            let gy = (ACTION_H - ACTION_ICON) / 2.;
            let glyph = Bounds::new(button.origin + point(px(gx), px(gy)), size(px(ACTION_ICON), px(ACTION_ICON)));
            icon(name, glyph, fade(color), window, cx);
        }
    }
}

fn slot_selected(selection: &RichSelection, layout: &RichLayout, span: u32) -> bool {
    match selection {
        RichSelection::None => false,
        RichSelection::All => true,
        RichSelection::Range(from, to) => {
            // The slot's block is the `n`-th block; find it by its y among the blocks.
            let Some(slot) = layout.slots().find(|slot| slot.span == span) else { return false };
            let hit = layout.hit(0., slot.y + slot.height / 4.);
            let (start, end) = (RichPos { offset: 0, ..hit.pos }, RichPos { offset: 1, ..hit.pos });
            *from <= start && end <= *to
        }
    }
}

impl CodeBlockLayout {
    #[allow(clippy::too_many_arguments)]
    fn paint(&self, origin: Point<Pixels>, paint: &RowPaint<'_>, selected: bool, scroll: (f32, f32), style: &ChatStyle, window: &mut Window, cx: &mut App) {
        let scale = style.scale;
        let snap = |value: f32| px((value * scale).round() / scale);
        let frame = Bounds::new(point(origin.x, origin.y + px(self.margin_top)), size(px(self.width), snap(self.height - self.margin_top - CODE_MARGIN_Y)));
        window.paint_quad(quad(frame, Corners::all(style.radius_md), style.code_bg, Edges::all(px(CODE_BORDER)), style.border, BorderStyle::default()));
        let inner_x = origin.x + px(CODE_BORDER);
        let inner_width = self.width - 2. * CODE_BORDER;

        // The header: optional elevated header strip, the language, the copy button, a hairline.
        let header_top = origin.y + px(self.margin_top + CODE_BORDER);
        if let Some(header_bg) = style.code_header_bg {
            let header_r = (style.radius_md - px(CODE_BORDER)).max(px(0.));
            let header_corners = Corners { top_left: header_r, top_right: header_r, bottom_right: px(0.), bottom_left: px(0.) };
            let header_bounds = Bounds::new(point(inner_x, header_top), size(px(inner_width), px(CODE_HEADER - 1.)));
            window.paint_quad(quad(header_bounds, header_corners, header_bg, Edges::default(), transparent_black(), BorderStyle::default()));
        }
        let label_y = header_top + px((CODE_HEADER - 1. - self.label.height()) / 2.);
        self.label.paint(point(inner_x + px(CODE_PAD_X), label_y), &label_options(style.accent_bright, None, style), window, cx);
        let copy = rect(origin, self.copy_bounds());
        let over_copy = paint.target == Target::CodeCopy(self.span);
        if over_copy {
            window.paint_quad(quad(copy, Corners::all(style.radius_sm), style.surface_hover, Edges::default(), transparent_black(), BorderStyle::default()));
        }
        let glyph = Bounds::new(copy.origin + point(px(5.), px(5.)), size(px(14.), px(14.)));
        if paint.copied == Some(self.span) {
            icon(IconName::ChatCopied, glyph, style.success, window, cx);
        } else {
            icon(IconName::ChatCopy, glyph, if over_copy { style.text_secondary } else { style.text_muted }, window, cx);
        }
        window.paint_quad(fill(Bounds::new(point(inner_x, header_top + px(CODE_HEADER - 1.)), size(px(inner_width), px(1.))), style.border_divider));

        // The code, clipped to the `<pre>`'s box and moved by its scroll offsets.
        let pre_top = origin.y + px(self.pre_top());
        let (range_x, range_y) = self.scroll_range();
        let (scroll_x, scroll_y) = (scroll.0.clamp(0., range_x), scroll.1.clamp(0., range_y));
        let view_width = inner_width - if self.vbar { BAR } else { 0. };
        let view_height = self.pre_height - if self.hbar { BAR } else { 0. };
        let clip = Bounds::new(point(inner_x, pre_top), size(px(view_width), snap(view_height)));
        window.with_content_mask(Some(gpui::ContentMask { bounds: clip }), |window| {
            let text_origin = point(inner_x + px(CODE_PAD_X - scroll_x), pre_top + px(CODE_PAD_Y - scroll_y));
            let options = PaintOptions {
                selection: selected.then_some((0, u32::MAX)),
                selection_background: style.selection,
                selection_color: style.selection_text,
                ..PaintOptions::default()
            };
            self.text.paint(text_origin, &options, window, cx);
        });
        // The block's own bars (the kit's look: the thumb 2 device px in from each side).
        let inset = 2. / scale;
        if self.hbar && range_x > 0. {
            let track = view_width;
            let thumb = (track * track / (track + range_x)).max(20.).min(track);
            let left = (track - thumb) * scroll_x / range_x;
            let bar = Bounds::new(point(inner_x + px(left), pre_top + px(view_height + inset)), size(px(thumb), px(BAR - 2. * inset)));
            window.paint_quad(fill(bar, style.scrollbar));
        }
        if self.vbar && range_y > 0. {
            let track = view_height;
            let thumb = (track * track / (track + range_y)).max(20.).min(track);
            let top = (track - thumb) * scroll_y / range_y;
            let bar = Bounds::new(point(inner_x + px(view_width + inset), pre_top + px(top)), size(px(BAR - 2. * inset), px(thumb)));
            window.paint_quad(fill(bar, style.scrollbar));
        }

        // The expand bar.
        if let Some(foot) = &self.foot {
            let top = pre_top + snap(self.pre_height);
            let height = CODE_BORDER + 2. * CODE_FOOT_PAD_Y + foot.height().max(10.);
            let over = paint.target == Target::CodeToggle(self.span);
            if over {
                window.paint_quad(fill(Bounds::new(point(inner_x, top + px(1.)), size(px(inner_width), px(height - 1.))), style.surface_hover));
            }
            window.paint_quad(fill(Bounds::new(point(inner_x, top), size(px(inner_width), px(1.))), style.border_divider));
            let color = if over { style.text_secondary } else { style.text_muted };
            // `gap-1.5` between the 10 px chevron and the label, centred.
            let content = 10. + 6. + foot.width();
            let left = inner_x + px((inner_width - content) / 2.);
            let middle = top + px(1. + (height - 1.) / 2.);
            let chevron = Bounds::new(point(left, middle - px(5.)), size(px(10.), px(10.)));
            icon(if self.expanded { IconName::ChatCollapse } else { IconName::ChatExpand }, chevron, color, window, cx);
            foot.paint(point(left + px(16.), middle - px(foot.height() / 2.)), &label_options(color, None, style), window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_kinds_as_the_renderer_writes_them() {
        // Dates and times: `decibell_model::regional`'s tests (against the renderer's strings).
        assert_eq!(day_label(0), "");
        assert_eq!(kind_label(&[AttachmentKind::Image]), "Image");
        assert_eq!(kind_label(&[AttachmentKind::Video, AttachmentKind::Video]), "2 Videos");
        assert_eq!(kind_label(&[AttachmentKind::Video, AttachmentKind::Image, AttachmentKind::Audio]), "3 Attachments");
    }

    fn attachment(id: i64, kind: AttachmentKind, filename: &str, size_bytes: i64, position: i32) -> decibell_model::chat::Attachment {
        decibell_model::chat::Attachment {
            id,
            message_id: 0,
            kind,
            filename: filename.to_string().into(),
            mime: SharedString::default(),
            size_bytes,
            url: SharedString::default(),
            position,
            created_at: 0,
            purged_at: 0,
            width: 0,
            height: 0,
            thumbnail_size_bytes: 0,
            thumbnail_sizes_mask: 0,
            duration_ms: 0,
            placeholder: SharedString::default(),
            encrypted: false,
            key_b64: None,
            chunk_bytes: 0,
        }
    }

    fn with(message: Arc<Message>, attachments: Vec<decibell_model::chat::Attachment>) -> Arc<Message> {
        let mut message = (*message).clone();
        message.attachments = attachments.into();
        Arc::new(message)
    }

    /// A row of a copy: (name, time) of a row that opens a group, the message, "(edited)".
    type CopyRow<'a> = (Option<(&'a str, &'a str)>, Arc<Message>, bool);

    fn copy(rows: &[CopyRow<'_>]) -> String {
        let mut out = CopyText::default();
        for (header, message, edited) in rows {
            whole_row_copy(*header, message, *edited, &mut out);
        }
        out.finish()
    }

    /// The Electron client's clipboard after selecting whole rows and Ctrl+C (Chromium's
    /// `document.execCommand('copy')` over a DOM range from the first row's `.select-text` to the
    /// last's, read back with `wl-paste`), against the local stack's Daily Gaming `#general`
    /// rows 9431–9442: inline code, a picture grid, a code block, a grouped row, nicknames, an
    /// edited reply, a day divider, a jumbo emoji and an inline one.
    #[test]
    fn a_copy_is_what_electrons_clipboard_holds() {
        use crate::testing::message as m;
        let images = with(
            m(9432, 100029, "Nice driver voice selam loud build reboot now what noise tonight server loud lag this leave how patch fps match stream wow when a thanks?", 0),
            vec![attachment(1, AttachmentKind::Image, "photo-22-640x480.jpg", 28_909, 0), attachment(2, AttachmentKind::Image, "photo-11-1280x960.jpg", 64_605, 1)],
        );
        let image = with(m(9437, 100014, "Echo evet lost `--release` how", 0), vec![attachment(3, AttachmentKind::Image, "photo-20-1600x1066.jpg", 106_684, 0)]);
        let long = "No what hayır match server driver it noise stream fps yes selam how sorry echo güncelleme where clip naber server later yes selam frame build channel server queue encoder. Echo works thanks later join thanks fixed lag bitrate quiet wayland broken watch voice when lol game great. Reboot again wow selam wayland nvidia oyun güncelleme where it look lol noise release where clip selam queue fixed loud what sorry update windows queue watch config maç how tonight sonra. Watch win leave wow queue now driver bitrate driver the windows maybe voice yes thanks fine broken great naber server lobby nvidia release this maybe broken thanks works mic wayland sorry güncelleme watch game.";
        let rows = [
            (Some(("carol", "11/12/2026, at 10:21 PM")), m(9431, 3, "How wow `fps=120` how lobby encoder noise ranked now again", 0), false),
            (Some(("rapid.falcon", "11/12/2026, at 10:23 PM")), images, false),
            (Some(("carol", "11/12/2026, at 10:38 PM")), m(9433, 3, "Win why queue frame tamam what:\n```sh\ncargo test --lib\nnpx napi build --platform\n```", 0), false),
            (Some(("dave", "11/12/2026, at 10:38 PM")), m(9434, 4, "Naber today wayland", 0), false),
            (None, m(9435, 4, "Bugün lag", 0), false),
            (Some(("Mert (AFK)", "11/12/2026, at 10:39 PM")), m(9436, 100015, long, 0), false),
            (Some(("Zeynep ✨", "11/12/2026, at 10:40 PM")), image, false),
            (Some(("turbo.quokka", "11/12/2026, at 10:46 PM")), m(9438, 100033, "Yes kanal patch what", 0), true),
            (Some(("erin", "11/13/2026, at 7:46 AM")), m(9439, 5, "🎮😂", 0), false),
            (Some(("shy.quokka94", "11/13/2026, at 7:47 AM")), m(9440, 100028, "A how broken the headset win cool yes tamam selam ok test lag windows driver.", 0), false),
            (Some(("dave", "11/13/2026, at 7:48 AM")), m(9441, 4, "Voice when 🎮", 0), false),
            (Some(("Bobby 🛠", "11/13/2026, at 7:48 AM")), m(9442, 2, "When audio who hayır headset oyun tomorrow server", 0), false),
        ];
        let electron = format!(
            "carol\n11/12/2026, at 10:21 PM\nHow wow fps=120 how lobby encoder noise ranked now again\nrapid.falcon\n11/12/2026, at 10:23 PM\nNice driver voice selam loud build reboot now what noise tonight server loud lag this leave how patch fps match stream wow when a thanks?\nphoto-22-640x480.jpg\nphoto-11-1280x960.jpg\n\ncarol\n11/12/2026, at 10:38 PM\nWin why queue frame tamam what:\nsh\n\ncargo test --lib\nnpx napi build --platform\ndave\n11/12/2026, at 10:38 PM\nNaber today wayland\nBugün lag\nMert (AFK)\n11/12/2026, at 10:39 PM\n{long}\nZeynep ✨\n11/12/2026, at 10:40 PM\nEcho evet lost --release how\nphoto-20-1600x1066.jpg\n\nturbo.quokka\n11/12/2026, at 10:46 PM\nYes kanal patch what(edited)\nerin\n11/13/2026, at 7:46 AM\nshy.quokka94\n11/13/2026, at 7:47 AM\nA how broken the headset win cool yes tamam selam ok test lag windows driver.\ndave\n11/13/2026, at 7:48 AM\nVoice when \nBobby 🛠\n11/13/2026, at 7:48 AM\nWhen audio who hayır headset oyun tomorrow server"
        );
        assert_eq!(copy(&rows), electron);
    }

    /// The same for the stack's `#clips` (all five rows): a picture grid, one picture, two
    /// documents, an audio file and a picture last.
    #[test]
    fn attachments_copy_as_electron_serialises_them() {
        use crate::testing::message as m;
        let rows = [
            (
                Some(("alice", "11:11 AM")),
                with(
                    m(10308, 1, "new clips from last night's session", 0),
                    vec![
                        attachment(1, AttachmentKind::Image, "clip-night-1.jpg", 89_249, 0),
                        attachment(2, AttachmentKind::Image, "clip-night-2.jpg", 68_498, 1),
                        attachment(3, AttachmentKind::Image, "clip-night-3.jpg", 62_560, 2),
                    ],
                ),
                false,
            ),
            (Some(("Bobby 🛠", "11:11 AM")), with(m(10309, 2, "phone screenshot of the scoreboard", 0), vec![attachment(4, AttachmentKind::Image, "phone-screenshot.jpg", 84_139, 0)]), false),
            (
                Some(("carol", "11:11 AM")),
                with(
                    m(10310, 3, "patch notes + my settings export, for anyone asking", 0),
                    vec![attachment(5, AttachmentKind::Document, "patch-notes.txt", 105, 0), attachment(6, AttachmentKind::Document, "settings-export.zip", 301, 1)],
                ),
                false,
            ),
            (Some(("dave", "11:11 AM")), with(m(10311, 4, "mic test, does this sound clipped?", 0), vec![attachment(7, AttachmentKind::Audio, "voice-memo.wav", 132_344, 0)]), false),
            (Some(("erin", "11:11 AM")), with(m(10312, 5, "ultrawide finally works in this game", 0), vec![attachment(8, AttachmentKind::Image, "ultrawide.png", 361_656, 0)]), false),
        ];
        assert_eq!(
            copy(&rows),
            "alice\n11:11 AM\nnew clips from last night's session\nclip-night-1.jpg\nclip-night-2.jpg\nclip-night-3.jpg\n\nBobby 🛠\n11:11 AM\nphone screenshot of the scoreboard\nphone-screenshot.jpg\n\ncarol\n11:11 AM\npatch notes + my settings export, for anyone asking\n\npatch-notes.txt\n105 B\n\nsettings-export.zip\n301 B\ndave\n11:11 AM\nmic test, does this sound clipped?\nvoice-memo.wav\n129.2 KB\n\n\n0:00 / 0:00\n\nerin\n11:11 AM\nultrawide finally works in this game\nultrawide.png"
        );
        assert_eq!(format_file_size(1280), "1.3 KB", "toFixed rounds a tie up");
    }

    #[test]
    fn positions_order_as_they_read() {
        let body = RowPos { part: Part::Body, pos: RichPos::default() };
        assert!(RowPos::START < RowPos::at(Part::Time, 0));
        assert!(RowPos::at(Part::Time, 99) < body);
        assert!(body < RowPos::END);
    }

    #[gpui::test]
    fn action_bar_includes_quick_react_buttons_when_allowed(cx: &mut gpui::TestAppContext) {
        let mut msg_val = (*crate::testing::message(50, 1, "nice!", 1_764_000_000)).clone();
        msg_val.reactions = Arc::from([decibell_model::chat::Reaction {
            emoji: "👍".into(),
            count: 2,
            me: true,
            sample_uids: Arc::from([1, 2]),
        }]);
        let msg = Arc::new(msg_val);
        let engine = cx.update(|cx| decibell_text::Engine::global(cx));
        let style = cx.update(|cx| {
            decibell_ui::Theme::init(cx, Default::default());
            ChatStyle::new(1., cx)
        });
        let spec = RowSpec {
            message: &msg,
            facts: RowFacts { can_reply: true, ..RowFacts::default() },
            server: None,
            display_name: "alice".into(),
            user_name: "alice".into(),
            name_color: style.text_primary,
            avatar_color: style.accent,
            reply: None,
            reply_colors: (style.text_primary, style.accent),
            thread_preview: None,
            expanded: 0,
            text_hidden: false,
            editing: false,
            editor_height: 0.,
            today: 0,
            time_format: TimeFormat::Auto,
            space: SlotSpace { width: 600., view_width: 800., view_height: 600., scale: 1. },
            slot_heights: [None; 3],
            notice: None,
            mentioned_me: false,
            unread_divider: false,
            can_react: true,
        };
        let row = cx.update(|cx| RowLayout::build(&spec, 600., &style, &engine, cx, &|| Box::new(|_| {})));
        assert_eq!(row.reactions_layout.len(), 1);
        assert!(row.add_reaction_bounds.is_some());
        let bar_with_react = row.action_bar(600., false, true, f32::NEG_INFINITY).unwrap();
        let actions: Vec<RowAction> = bar_with_react.buttons().map(|(a, _)| a).collect();
        assert_eq!(
            actions,
            vec![
                RowAction::QuickReact(0),
                RowAction::QuickReact(1),
                RowAction::QuickReact(2),
                RowAction::React,
                RowAction::Copy,
                RowAction::Reply,
            ]
        );
        let bar_without_react = row.action_bar(600., false, false, f32::NEG_INFINITY).unwrap();
        let actions_no_react: Vec<RowAction> = bar_without_react.buttons().map(|(a, _)| a).collect();
        assert_eq!(actions_no_react, vec![RowAction::Copy, RowAction::Reply]);
    }
}
