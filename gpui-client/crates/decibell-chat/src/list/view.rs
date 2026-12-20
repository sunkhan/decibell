//! [`MessageList`]: the view that owns one list's state. Its `render` returns one custom
//! element ([`super::element::ListElement`]) plus the few overlays it shows itself (the
//! jump-to-present pill, a hover action's tooltip, the last row's entrance); everything per
//! frame happens in that element's
//! `prepaint` / `paint`, which call back into the methods here.
//!
//! What a frame does while only the offset changes: read the animator's position, binary-search
//! the first visible row, paint each visible row from its cached [`RowLayout`]. No layout, no
//! shaping, no allocation of ours (the design is in `gpui-client/CONVENTIONS.md`, "Chat").

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use decibell_common::{display_name, person_name_color, user_name, want_member};
use decibell_model::chat::{Changes, MessageSlice, RowKey, RowOp, ScrollPosition};
use decibell_model::live::presence::avatars::AvatarsChanged;
use decibell_model::stores::settings::TimeFormat;
use decibell_model::stores::users::NamesChanged;
use decibell_model::{Model, Uid, actions};
use decibell_text::Engine;
use decibell_ui::identity::{avatar_color, person_slot};
use decibell_ui::scroll::{LINE_STEP_PX, ScrollAnimator, ScrollKind};
use decibell_ui::motion::{self, Transition};
use decibell_ui::{ActiveTheme as _, ContextMenu, DismissEvent, FontRole, Icon, IconName, Label, MenuEntry, MenuItem, Placed, Placement as LayerPlacement, title_tooltip};
use gpui::{
    AnyTooltip, AnyView, App, Bounds, ClickEvent, ClipboardItem, ContentMask, Context, DispatchPhase, Entity, EventEmitter, FocusHandle, Hitbox, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, ScrollDelta, ScrollEvent,
    SharedString, Subscription, Task, Window, canvas, div, fill, point, prelude::*, px, size,
};

use super::core::{ListCore, NEAR_PX, OVERDRAW_PX, Placement, RETAIN_PX, Side};
use super::element::ListElement;
use crate::media::{SlotSpace, slot_epoch, slots};
use crate::reactions_modal::ReactionsModal;
use crate::row::{ExitingReactionGhost, ReactionPillAnim, ReplySpec, RowAction, RowLayout, RowPos, RowSpec, Target, ThreadPreviewSpec};
use crate::source::{Jump, ListSource};
use crate::style::{BAR, ChatStyle};

/// Rows further than this above the live bottom surface the pill (`JUMP_PILL_ROWS`).
const JUMP_PILL_ROWS: usize = 20;
/// The jump landing's slide (`SLIDE_PX`, `SLIDE_MS`, ease-out).
const SLIDE_PX: f32 = 28.;
const SLIDE: Duration = Duration::from_millis(260);
/// How long a jump target stays highlighted, and a code block's "copied" tick shows.
const FLASH: Duration = Duration::from_millis(1600);
const COPIED: Duration = Duration::from_millis(1500);
/// The longest one idle slice of background measuring may take.
const SLICE_BUDGET: Duration = Duration::from_micros(1500);
/// `historyRequests.RETRY_DELAY_MS`.
const RETRY_DELAY: Duration = Duration::from_secs(1);
/// How long the pointer rests on a button before its `title` shows (matches GPUI's snappy
/// `DEFAULT_TOOLTIP_SHOW_DELAY`, which `title_tooltip` elsewhere in the app uses).
const TOOLTIP_DELAY: Duration = Duration::from_millis(25);
/// New-message appear animation: the feed glides smoothly upward to make room while the
/// incoming row rises from the bottom edge and fades in.
const APPEAR_DURATION: Duration = Duration::from_millis(220);
const APPEAR_EASE: motion::CubicBezier = motion::CubicBezier::new(0.16, 1.0, 0.3, 1.0);
/// Cap the whole-feed glide so tall images/code blocks don't fly in from far off-screen.
const MAX_APPEAR_SLIDE_PX: f32 = 76.;
/// Minimum local rise for a new row (used when the channel isn't overflowing yet, so older rows
/// stay anchored at the top while the new row still rises gently into place).
const MIN_APPEAR_LIFT_PX: f32 = 14.;
/// Message-delete animation: the deleted bubble dissolves gently to the left with a soft crimson
/// highlight while neighbouring rows glide smoothly to close the vertical gap.
const DELETE_DURATION: Duration = Duration::from_millis(260);
const DELETE_EASE: motion::CubicBezier = motion::CubicBezier::new(0.22, 1.0, 0.36, 1.0);
/// Fraction of `DELETE_DURATION` over which the deleted ghost fades out.
const DELETE_FADE_FRAC: f32 = 0.62;
/// Brief delay before the vertical gap starts collapsing so neighbouring rows never collide with
/// the dissolving ghost.
const DELETE_COLLAPSE_DELAY: f32 = 0.14;
/// Horizontal drift (px) of the dissolving ghost bubble.
const DELETE_SLIDE_X_PX: f32 = -14.;
/// Cap the per-delete neighbouring shift so huge deleted code/media rows don't fly across the screen.
const MAX_DELETE_SHIFT_PX: f32 = 180.;
/// The pill's entrance (`animate-[fadeUp_0.18s_ease_both]`).
const PILL_LIFT_PX: f32 = 6.;
const PILL_IN: Transition = Transition::new(180, motion::EASE);

/// One newly-appended row fading/rising into place.
#[derive(Clone)]
struct Appearing {
    key: RowKey,
    /// Preserved across optimistic-bubble → stored-echo replacement so our own messages never
    /// blink or restart their entrance when the server confirms them.
    nonce: Option<SharedString>,
    start: Instant,
    /// Extra local upward lift (px) on top of the feed glide (non-zero when the feed shifted by
    /// less than `MIN_APPEAR_LIFT_PX`, e.g. in a short non-overflowing channel).
    extra_lift: f32,
}

/// One visible row that was just deleted: keeps its cached layout as a dissolving ghost while
/// neighbouring rows glide smoothly to close its gap.
struct Deleting {
    layout: Rc<RowLayout>,
    /// Screen-relative Y inside `bounds` right before deletion.
    screen_y: f32,
    width: f32,
    /// First surviving row below the deleted row (`None` if the bottom-most row was deleted).
    split_below_key: Option<RowKey>,
    /// Layout `top` fallback if `split_below_key` itself is deleted while animating.
    split_top: f64,
    /// Initial vertical offset (px) for surviving rows above vs below the deleted row.
    delta_above: f32,
    delta_below: f32,
    start: Instant,
    /// Per-frame cached values updated in `prepare_delete` so `row_origin` does zero work in paint.
    resolved_split: usize,
    cur_above: f32,
    cur_below: f32,
    ghost_opacity: f32,
    fade_t: f32,
}

struct PreDeleteRow {
    key: RowKey,
    nonce: Option<SharedString>,
    layout: Rc<RowLayout>,
    screen_y: f32,
}

/// A hover action's or code button's `title=` tooltip: pending (its delay running) or shown.
struct Tip {
    row: RowKey,
    target: Target,
    label: SharedString,
    /// Where the pointer was when it showed, plus optional anchor bounds of the hovered control.
    at: Option<Point<Pixels>>,
    anchor: Option<Bounds<Pixels>>,
    view: Option<AnyView>,
    _show: Option<Task<()>>,
}

/// `EmojiInfoPopover`: the emoji clicked in a message, what it is, beside it.
pub(super) struct EmojiPopover {
    key: RowKey,
    span: u32,
    emoji: SharedString,
    /// `:id:` of `@emoji-mart/data`, or the emoji itself when it has none.
    title: SharedString,
    asset: Option<decibell_richtext::EmojiAsset>,
    /// The emoji's box in window coordinates when it was clicked.
    anchor: Bounds<Pixels>,
    /// The list's drawn position then: any scroll closes it (the renderer listens for `scroll`
    /// on the whole window, in the capture phase).
    position: f64,
    /// Escape closes it wherever the focus is and whatever takes the key (the renderer's
    /// `keydown` on the document).
    _escape: Subscription,
}

/// Right-click context menu anchored to a message row.
#[derive(Clone)]
struct MessageMenu {
    at: Point<Pixels>,
    key: RowKey,
    id: i64,
    content: Option<SharedString>,
    can_reply: bool,
    thread_id: Option<decibell_model::ChannelId>,
    can_mark_unread: bool,
    can_edit: bool,
    can_delete: bool,
    can_react: bool,
    can_view_reactions: bool,
    can_manage_reactions: bool,
    has_reactions: bool,
}

/// Right-click context menu anchored to a specific reaction pill.
#[derive(Clone)]
struct ReactionMenu {
    at: Point<Pixels>,
    id: i64,
    emoji: SharedString,
    me: bool,
    can_add: bool,
    can_view: bool,
    can_manage: bool,
}

/// Reaction emoji picker overlay opened from a message's `+` button or hover dock.
struct ReactionPickerOverlay {
    message_id: i64,
    anchor: Rc<Cell<Bounds<Pixels>>>,
    view: AnyView,
    position: f64,
    _escape: Subscription,
}

#[derive(Clone)]
struct PillAnimState {
    start: Instant,
    kind: PillAnimKind,
}

#[derive(Clone)]
enum PillAnimKind {
    PopIn { me: bool },
    CountRoll {
        from_count: i32,
        to_count: i32,
        from_layout: Rc<decibell_text::Layout>,
        from_me: bool,
        to_me: bool,
    },
}

#[derive(Clone)]
struct ExitingGhostState {
    key: RowKey,
    emoji: SharedString,
    asset: Option<decibell_richtext::EmojiAsset>,
    count_layout: Rc<decibell_text::Layout>,
    fallback_emoji_layout: Option<Rc<decibell_text::Layout>>,
    was_me: bool,
    bubble_y: f32,
    bounds: [f32; 4],
    start: Instant,
}

/// Smooth vertical collapse when a row's reaction strip shrinks (e.g. removing its last reaction).
struct ReactionCollapse {
    key: RowKey,
    split_below_key: Option<RowKey>,
    split_top: f64,
    delta_above: f32,
    delta_below: f32,
    start: Instant,
    resolved_split: usize,
    cur_above: f32,
    cur_below: f32,
}

struct PreReactionResize {
    key: RowKey,
    screen_y: f32,
    old_height: f32,
    below_key: Option<RowKey>,
    below_screen_y: f32,
}

const REACTION_POP_MS: f32 = 240.;
const REACTION_ROLL_MS: f32 = 200.;
const REACTION_BOOP_MS: f32 = 260.;
const REACTION_RIPPLE_MS: f32 = 320.;
const REACTION_COLOR_MS: f32 = 180.;
const REACTION_EXIT_MS: f32 = 160.;
const REACTION_COLLAPSE_MS: f32 = 220.;
const REACTION_COLLAPSE_DELAY: f32 = 0.25;
const QUICK_REACT_POP_MS: f32 = 140.;
const REACTION_SPRING: motion::CubicBezier = motion::CubicBezier::new(0.34, 1.56, 0.64, 1.0);

/// Above the window's content, as the renderer's portal at `z-50`.
const EMOJI_POPOVER_PRIORITY: usize = 2;

/// What a part of a row says on hover (`title=`), as the renderer writes it: the buttons, the
/// quoted line ("Jump to message", its name included: the title is the line's button's), and the
/// message's time (`formatFullDateTime`, through the regional formats).
fn title_of(
    target: Target,
    message: &decibell_model::chat::Message,
    time_format: TimeFormat,
    quick_react: &[SharedString; 3],
    server: Option<decibell_model::ServerId>,
    cx: &App,
) -> Option<SharedString> {
    Some(match target {
        Target::Action(RowAction::QuickReact(i)) => {
            let emoji = &quick_react[(i as usize).min(2)];
            format!("React with {emoji}").into()
        }
        Target::Action(RowAction::React) | Target::AddReaction => SharedString::new_static("Add Reaction"),
        Target::Action(RowAction::Copy) => SharedString::new_static("Copy message"),
        Target::Action(RowAction::Reply) => SharedString::new_static("Reply"),
        Target::Action(RowAction::Edit) => SharedString::new_static("Edit message"),
        Target::Action(RowAction::Delete) => SharedString::new_static("Delete message (Shift+click to skip confirmation)"),
        Target::Reaction(i) => {
            let r = message.reactions.get(i as usize)?;
            let model = cx.try_global::<Model>();
            let own_uid = model.map_or(0, |m| m.auth.read(cx).uid);
            let mut names: Vec<String> = Vec::with_capacity(r.sample_uids.len());
            for &uid in r.sample_uids.iter() {
                if uid == own_uid && own_uid > 0 {
                    names.push("You".to_string());
                } else if model.is_some() {
                    let fallback = SharedString::default();
                    let n = display_name(server, uid, &fallback, cx);
                    if !n.is_empty() {
                        names.push(n.to_string());
                    }
                }
            }
            let others = (r.count as usize).saturating_sub(names.len());
            let who = match (names.as_slice(), others) {
                ([], 0) => format!("{} user{}", r.count, if r.count == 1 { "" } else { "s" }),
                ([], n) => format!("{n} user{}", if n == 1 { "" } else { "s" }),
                ([a], 0) => a.clone(),
                ([a, b], 0) => format!("{a} and {b}"),
                (list, 0) => format!("{}, and {}", list[..list.len() - 1].join(", "), list[list.len() - 1]),
                (list, 1) => format!("{}, and 1 other", list.join(", ")),
                (list, n) => format!("{}, and {n} others", list.join(", ")),
            };
            format!("{who} reacted with {}", r.emoji).into()
        }
        Target::ThreadCard => SharedString::new_static("Open thread"),
        Target::CodeCopy(_) => SharedString::new_static("Copy code"),
        Target::ReplyLine => SharedString::new_static("Jump to message"),
        Target::Time => decibell_model::regional::Regional::get().full_date_time(message.timestamp?, time_format).into(),
        _ => return None,
    })
}

/// What the list asks of its owner.
#[derive(Clone, Debug, PartialEq)]
pub enum ListEvent {
    /// The reply arrow on a message: the composer's reply target.
    Reply(i64),
    /// Open an existing child thread from its inline preview card.
    OpenThread(decibell_model::ChannelId),
    /// The trash on a message (`skip_confirm`: Shift was held).
    Delete { id: i64, skip_confirm: bool },
    /// A link was clicked (not an invite: those open the join confirmation themselves), as
    /// `external_link_target` lets it out: http(s), at most 2048 characters, normalised.
    OpenLink(String),
    /// A media placeholder was clicked (the viewer's, once attachments are drawn).
    OpenMedia(i64),
    /// Whether the list now rests **at the live bottom**: scrolled to the end of its rows
    /// (within `AT_BOTTOM_PX`) with nothing newer outside the loaded window (not windowed).
    /// Emitted after a drawn frame, only when the answer changed (the first frame always
    /// says), so it doesn't flap: measuring and pages keep a view at the bottom there (the
    /// anchor rule), a page above changes nothing, and a scroll animation says `true` once it
    /// arrives. A list that isn't drawn (hidden, not built yet) says nothing. The DM pane reads
    /// it for "being read" (CONVENTIONS, Home).
    AtBottom(bool),
}

/// One end of the selection: a row and a caret in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caret {
    pub key: RowKey,
    /// The row's index when last looked up (verified against `key` before use).
    pub index: usize,
    pub pos: RowPos,
}

#[derive(Clone, Debug, PartialEq)]
enum Drag {
    None,
    /// Selecting text.
    Select,
    /// Holding left-click on an external link before dragging past the OS drag threshold.
    Link { url: String, start: Point<Pixels> },
    /// Dragging the scrollbar thumb: the grab offset inside the thumb.
    Bar(f32),
}

/// What the last frame drew: for hit-testing between frames.
#[derive(Clone, Copy, Debug, Default)]
pub struct Drawn {
    /// The scroll position, on whole device pixels.
    pub position: f64,
    pub first: usize,
    pub last: usize,
    /// The jump slide's offset, px.
    pub slide: f32,
    /// The animator's position for this frame, before snapping.
    pub exact: f64,
}

/// Per-frame counters for the benchmark and the self-tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct ListStats {
    /// Rows laid out since the list was made (cold layouts and re-measures).
    pub layouts: u64,
    /// µs of the last frame's prepaint (measuring included) and paint.
    pub prepaint_us: u32,
    pub paint_us: u32,
    pub frames: u64,
    /// µs of deferred work (pages, trims) and measuring slices since the last frame.
    pub between_us: u32,
}

pub struct MessageList {
    pub(super) source: Rc<dyn ListSource>,
    pub(super) slice: Entity<MessageSlice>,
    pub(super) core: ListCore,
    pub(super) style: Option<Rc<ChatStyle>>,
    style_stamp: (usize, u32, u32, u32),
    /// The width rows are laid out for (the bounds less the scrollbar and the right padding).
    pub(super) width: f32,
    /// Padding inside the scroll box on the right, between the rows and the scrollbar (the DM
    /// list's `className="pr-4"`; 0 for a channel).
    pad_right: f32,
    pub(super) bounds: Bounds<Pixels>,
    /// The pane's size (the renderer's `chatViewSize`); zero: the list's own bounds.
    view_size: Rc<Cell<(f32, f32)>>,
    placement: Placement,
    pub(super) focus: FocusHandle,
    pub(super) hover: Option<(usize, Target)>,
    /// Row index and start time of the current hovered row (drives the floating dock's 110 ms pop-up).
    pub(super) hover_started: Option<(usize, Instant)>,
    pub(super) selection: Option<(Caret, Caret)>,
    drag: Drag,
    pressed: Option<(RowKey, Target)>,
    pub(super) highlighted: Option<i64>,
    highlight_task: Option<Task<()>>,
    pub(super) reply_target: Option<i64>,
    pub(super) editing: Option<i64>,
    pub(super) copied: Option<(RowKey, u32)>,
    copied_task: Option<Task<()>>,
    pub(super) copied_message: Option<RowKey>,
    copied_message_task: Option<Task<()>>,
    /// Scroll offsets of code blocks that were scrolled: (row, span, x, y).
    pub(super) code_scroll: Vec<(RowKey, u32, f32, f32)>,
    /// 1-based inline spoiler group ids revealed per message row.
    pub(super) revealed_spoilers: HashMap<RowKey, Vec<u16>>,
    tip: Option<Tip>,
    pub(super) emoji_popover: Option<EmojiPopover>,
    /// Popovers opened so far (the self-tests: one that opened and closed at once).
    emoji_popover_opens: u32,
    message_menu: Option<MessageMenu>,
    reaction_menu: Option<ReactionMenu>,
    reaction_picker: Option<ReactionPickerOverlay>,
    reactions_modal: Option<(Entity<ReactionsModal>, Subscription)>,
    quick_react_emojis: [SharedString; 3],
    quick_react_assets: [Option<decibell_richtext::EmojiAsset>; 3],
    pill_anims: HashMap<(RowKey, SharedString), PillAnimState>,
    exiting_reactions: Vec<ExitingGhostState>,
    reaction_collapses: Vec<ReactionCollapse>,
    hover_quick_react: Option<(RowKey, u8, Instant)>,
    /// A press on a button hides its tooltip until the pointer leaves it (Chromium's).
    tip_suppressed: Option<(RowKey, Target)>,
    /// Rows currently fading/rising in at the tail of the list.
    appearing: Vec<Appearing>,
    /// Rows that were just deleted and are dissolving while neighbouring rows close their gap.
    deleting: Vec<Deleting>,
    /// Whole-feed upward glide when new rows arrive while pinned at the bottom: `(start, from_px)`.
    feed_slide: Option<(Instant, f32)>,
    /// Smoothly scrolling to the absolute bottom (re-aimed if newly measured rows shift `max`).
    auto_scroll_bottom: bool,
    pending_jump: Option<i64>,
    pending_slide_from: Option<f32>,
    jump_task: Option<Task<()>>,
    slide: Option<(Instant, f32)>,
    pill: bool,
    /// The last [`ListEvent::AtBottom`] emitted (`None` before the first drawn frame).
    told_bottom: Option<bool>,
    asked_older: i64,
    asked_newer: i64,
    retry: Option<Task<()>>,
    measuring: Option<Task<()>>,
    after_frame: bool,
    pub(super) drawn: Drawn,
    /// Senders whose presence and picture the visible rows keep watched.
    retained: Vec<Uid>,
    senders_scratch: Vec<Uid>,
    last_frame: Option<Instant>,
    pointer: Point<Pixels>,
    today: i32,
    /// The wall clock, unix seconds (tests inject theirs: [`Self::set_clock`]).
    clock: fn() -> i64,
    /// Fires at the next local midnight: "today" moves on and the stamps are built again (a
    /// list left open past midnight would label yesterday's messages with a bare time).
    midnight: Option<Task<()>>,
    /// The window's activation (registered at the first render, where the window is known): an
    /// activation after the date changed re-reads it (audit 2, B-13).
    activation: Option<Subscription>,
    time_format: TimeFormat,
    pub stats: ListStats,
    copy_sink: Option<Rc<std::cell::RefCell<Option<String>>>>,
    last_input: Option<Instant>,
    pub(super) bench: Option<crate::bench::Recording>,
    /// What the slots were last told is near the viewport: (near rows, visible rows, the
    /// slice revision) — see [`crate::RowSlot::near`].
    near_told: (usize, usize, usize, usize, u64),
    /// This view's entity: what the slots notify when something they draw arrived.
    list_id: gpui::EntityId,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ListEvent> for MessageList {}

/// A future that lets the main thread's other work (input, frames) run once.
struct YieldNow(bool);

impl Future for YieldNow {
    type Output = ();
    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        if self.0 {
            return std::task::Poll::Ready(());
        }
        self.0 = true;
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    }
}

fn ease_out(t: f32) -> f32 {
    // CSS `ease-out`: cubic-bezier(0, 0, 0.58, 1).
    decibell_ui::motion::CubicBezier::new(0., 0., 0.58, 1.).y(t as f64) as f32
}

impl MessageList {
    pub fn new(source: Rc<dyn ListSource>, cx: &mut Context<Self>) -> Self {
        let slice = source.slice(cx);
        let saved = slice.read(cx).scroll();
        let placement = match saved {
            Some(ScrollPosition { at_bottom: false, anchor_id, offset }) if anchor_id > 0 => Placement::Restore { id: anchor_id, offset },
            _ => Placement::Bottom,
        };
        let mut subscriptions = vec![cx.observe(&slice, |this, slice, cx| {
            // A slice that emptied (the only message deleted) makes the pane stop drawing the
            // list (the empty channel's banner stands in its place), so no frame would apply the
            // change: apply it now, or the list keeps the deleted rows (`row`, `visible_ids`) and
            // what its slots were told is near.
            if slice.read(cx).rows().is_empty() && !this.core.is_empty() {
                let now = Self::now(cx);
                this.sync(now, cx);
            }
            cx.notify()
        })];
        if let Some(model) = cx.try_global::<Model>().cloned() {
            // Names and the clock format are baked into row layouts: build those rows again.
            subscriptions.push(cx.subscribe(&model.users, |this, _, changed: &NamesChanged, cx| {
                if this.invalidate_where(|uid| changed.0.contains(&uid)) {
                    cx.notify();
                }
            }));
            if let (Some(server), Some(channel)) = (source.server(), source.channel().cloned()) {
                subscriptions.push(cx.subscribe(&model.read_state, move |this, _, ev: &decibell_model::stores::read_state::ReadStateEvent, cx| {
                    let affects = match ev {
                        decibell_model::stores::read_state::ReadStateEvent::ChannelChanged(s, c) => {
                            *s == server && *c == channel
                        }
                        decibell_model::stores::read_state::ReadStateEvent::ServerChanged(s) => *s == server,
                        decibell_model::stores::read_state::ReadStateEvent::Reset => true,
                    };
                    if affects {
                        this.invalidate_where(|_| true);
                        cx.notify();
                    }
                }));
            }
            subscriptions.push(cx.subscribe(&model.live.presence.avatars, |this, _, changed: &AvatarsChanged, cx| {
                if changed.0.iter().any(|uid| this.retained.contains(uid)) {
                    cx.notify();
                }
            }));
            subscriptions.push(cx.observe(&model.settings, |this, settings, cx| {
                let format = settings.read(cx).time_format();
                if format != this.time_format {
                    this.time_format = format;
                    this.invalidate_where(|_| true);
                    cx.notify();
                }
            }));
        }
        // Nicknames and role colours live in the community's roster and roles: only rows whose
        // shown name or name colour really changed (the author's or the quoted reply's) are built again.
        if let Some(server) = source.server()
            && let Some(community) = cx.try_global::<Model>().cloned().and_then(|model| model.community(server, cx))
        {
            let refresh_members = move |this: &mut MessageList, cx: &mut Context<MessageList>| {
                let mut any = false;
                for entry in &mut this.core.entries {
                    let stale = entry.layout.as_ref().is_some_and(|layout| {
                        entry.message.content.contains("<@")
                            || (!layout.grouped
                                && (display_name(Some(server), entry.message.sender_uid, &entry.message.sender, cx) != layout.shown_name
                                    || person_name_color(Some(server), entry.message.sender_uid, cx) != layout.name_color()))
                            || layout.reply_author().is_some_and(|(uid, shown, account)| {
                                display_name(Some(server), uid, account, cx) != *shown
                                    || layout.reply_name_color().is_some_and(|c| c != person_name_color(Some(server), uid, cx))
                            })
                            || layout.thread_preview_author().is_some_and(|(uid, shown, account, color)| {
                                display_name(Some(server), uid, account, cx) != *shown
                                    || color != person_name_color(Some(server), uid, cx)
                            })
                    });
                    if stale {
                        entry.invalidate();
                        any = true;
                    }
                }
                if any {
                    this.core.inexact = this.core.entries.iter().filter(|entry| !entry.exact).count();
                    cx.notify();
                }
            };
            subscriptions.push(cx.observe(&community.roster, move |this, _, cx| refresh_members(this, cx)));
            subscriptions.push(cx.observe(&community.roles, move |this, _, cx| refresh_members(this, cx)));
            subscriptions.push(cx.observe(&community.threads, |this, _, cx| {
                let mut any = false;
                for entry in &mut this.core.entries {
                    if entry.message.thread.is_some() {
                        entry.invalidate();
                        any = true;
                    }
                }
                if any {
                    this.core.inexact = this.core.entries.iter().filter(|entry| !entry.exact).count();
                    cx.notify();
                }
            }));
        }
        let epoch = slot_epoch(cx);
        subscriptions.push(cx.observe(&epoch, |this, _, cx| {
            this.invalidate_where(|_| true);
            cx.notify();
        }));
        let time_format = cx.try_global::<Model>().map_or(TimeFormat::Auto, |model| model.settings.read(cx).time_format());
        let quick_react_emojis = cx
            .try_global::<Model>()
            .map_or_else(
                || decibell_model::stores::layout::DEFAULT_QUICK_REACT_EMOJIS.map(SharedString::new_static),
                |model| model.layout.read(cx).quick_react_emojis(),
            );
        let quick_react_assets = quick_react_emojis.each_ref().map(|e| decibell_richtext::emoji::twemoji_asset(e));
        if let Some(model) = cx.try_global::<Model>() {
            let layout = model.layout.clone();
            subscriptions.push(cx.subscribe(&layout, |this, layout, event: &decibell_model::stores::layout::LayoutEvent, cx| {
                if *event == decibell_model::stores::layout::LayoutEvent::Reactions {
                    let next = layout.read(cx).quick_react_emojis();
                    let assets = next.each_ref().map(|e| decibell_richtext::emoji::twemoji_asset(e));
                    this.quick_react_emojis = next;
                    this.quick_react_assets = assets;
                    cx.notify();
                }
            }));
        }
        cx.on_release(|this, cx| this.leave(cx)).detach();
        // The midnight timer runs on the monotonic clock, which stops while the machine sleeps: a
        // laptop suspended across midnight would wake with yesterday as "today" until the timer's
        // remaining awake time ran out (audit 2, B-13). Waking re-reads the date and re-arms.
        {
            let list = cx.weak_entity();
            subscriptions.push(cx.on_system_wake(move |cx| {
                let _ = list.update(cx, |this, cx| this.system_woke(cx));
            }));
        }
        let mut this = Self {
            source,
            slice,
            core: ListCore::starting(placement == Placement::Bottom),
            style: None,
            style_stamp: (usize::MAX, 0, 0, 0),
            width: 0.,
            pad_right: 0.,
            bounds: Bounds::default(),
            view_size: Rc::new(Cell::new((0., 0.))),
            placement,
            focus: cx.focus_handle(),
            hover: None,
            hover_started: None,
            selection: None,
            drag: Drag::None,
            pressed: None,
            highlighted: None,
            highlight_task: None,
            reply_target: None,
            editing: None,
            copied: None,
            copied_task: None,
            copied_message: None,
            copied_message_task: None,
            code_scroll: Vec::new(),
            revealed_spoilers: HashMap::new(),
            tip: None,
            emoji_popover: None,
            emoji_popover_opens: 0,
            message_menu: None,
            reaction_menu: None,
            reaction_picker: None,
            reactions_modal: None,
            quick_react_emojis,
            quick_react_assets,
            pill_anims: HashMap::new(),
            exiting_reactions: Vec::new(),
            reaction_collapses: Vec::new(),
            hover_quick_react: None,
            tip_suppressed: None,
            appearing: Vec::new(),
            deleting: Vec::new(),
            feed_slide: None,
            auto_scroll_bottom: false,
            pending_jump: None,
            pending_slide_from: None,
            jump_task: None,
            slide: None,
            pill: false,
            told_bottom: None,
            asked_older: 0,
            asked_newer: 0,
            retry: None,
            measuring: None,
            after_frame: false,
            drawn: Drawn::default(),
            retained: Vec::new(),
            senders_scratch: Vec::new(),
            last_frame: None,
            pointer: Point::default(),
            today: decibell_model::chat::time::local_day(chrono_now()),
            clock: chrono_now,
            midnight: None,
            activation: None,
            time_format,
            stats: ListStats::default(),
            copy_sink: None,
            last_input: None,
            bench: None,
            near_told: (0, 0, 0, 0, u64::MAX),
            list_id: cx.entity_id(),
            _subscriptions: subscriptions,
        };
        this.arm_midnight(cx);
        this
    }

    /// Padding on the right of the rows, inside the scroll box (the scrollbar stays at the
    /// edge): the DM list's `pr-4` is 16.
    pub fn with_right_padding(mut self, px: f32) -> Self {
        self.pad_right = px.max(0.);
        self
    }

    /// The cell the pane writes its size into (the renderer's `chatViewSize`: media is scaled
    /// against the pane, not the list, so a growing composer resizes nothing).
    pub fn view_size_cell(&self) -> Rc<Cell<(f32, f32)>> {
        self.view_size.clone()
    }

    /// Pins "today" for the header times (screens and tests: the clock must not show).
    pub fn set_today(&mut self, day: i32, cx: &mut Context<Self>) {
        if self.today != day {
            self.today = day;
            self.invalidate_where(|_| true);
            cx.notify();
        }
    }

    /// The day the stamps are relative to (yyyymmdd).
    pub fn today(&self) -> i32 {
        self.today
    }

    /// Tests: the wall clock the list reads (unix seconds): "today" and the midnight timer
    /// follow it from now on.
    pub fn set_clock(&mut self, clock: fn() -> i64, cx: &mut Context<Self>) {
        self.clock = clock;
        self.set_today(decibell_model::chat::time::local_day(clock()), cx);
        self.arm_midnight(cx);
    }

    /// The machine woke from sleep: the date as the wall clock has it now, and the midnight timer
    /// armed again from the wall clock (the old one lost the time asleep).
    pub fn system_woke(&mut self, cx: &mut Context<Self>) {
        let day = decibell_model::chat::time::local_day((self.clock)());
        self.set_today(day, cx);
        self.arm_midnight(cx);
    }

    /// The window became active: if the date moved on meanwhile (a wake the platform didn't
    /// report, a clock that was set), "today" follows and the timer is armed again. Nothing
    /// else: an activation on the same day costs one clock read.
    pub fn window_activated(&mut self, cx: &mut Context<Self>) {
        let day = decibell_model::chat::time::local_day((self.clock)());
        if day != self.today {
            self.set_today(day, cx);
            self.arm_midnight(cx);
        }
    }

    /// The one timer of a list at rest: the next local midnight, when the stamps' "today" moves
    /// on (`message_stamp`: today's messages show a bare time, yesterday's "Yesterday, at …").
    /// It re-arms itself for the next day; an early wake (a DST day) only re-arms.
    fn arm_midnight(&mut self, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let wait = decibell_model::regional::next_local_midnight(now).map_or(86_400, |midnight| (midnight - now).max(1));
        self.midnight = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(wait as u64)).await;
            let _ = this.update(cx, |this, cx| {
                let day = decibell_model::chat::time::local_day((this.clock)());
                this.set_today(day, cx);
                this.arm_midnight(cx);
            });
        }));
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// The message the composer is replying to (its row shows the rail).
    pub fn reply_target(&self) -> Option<i64> {
        self.reply_target
    }

    /// The window position of the middle of row `id`'s quoted line's text, whatever it holds,
    /// and whether it names the parent (a deleted parent's line doesn't): for pointer-driven
    /// tests.
    pub fn quoted_line_point(&self, id: i64) -> Option<(Point<Pixels>, bool)> {
        let index = self.core.index_of_id(id)?;
        let ([x, y, w, h], named) = self.core.entries[index].layout.as_ref()?.quoted_line()?;
        let row_y = self.row_screen_y(id)?;
        Some((point(self.bounds.left() + px(x + w * 0.75), self.bounds.top() + px(row_y + y + h / 2.)), named))
    }

    /// The composer is replying to this message (its row shows the rail).
    pub fn set_reply_target(&mut self, id: Option<i64>, cx: &mut Context<Self>) {
        if self.reply_target != id {
            self.reply_target = id;
            cx.notify();
        }
    }

    fn windowed(&self, cx: &App) -> bool {
        self.slice.read(cx).list_windowed()
    }

    fn now(cx: &App) -> Instant {
        cx.background_executor().now()
    }

    /// Leaving the channel: the slice remembers where we were; the watched senders are let go.
    fn leave(&mut self, cx: &mut App) {
        let scale = self.style.as_ref().map_or(1., |style| style.scale as f64);
        let (at_bottom, anchor_id, offset) = self.core.position(Self::now(cx), scale);
        self.slice.update(cx, |slice, _| slice.set_scroll(ScrollPosition { at_bottom, anchor_id, offset }));
        if !self.retained.is_empty() {
            actions::presence::release(std::mem::take(&mut self.retained), cx);
        }
        // The slots let go of what they fetched for this list's rows.
        let list = self.list_id;
        let (server, space) = (self.source.server(), self.slot_space());
        for provider in near_providers(cx) {
            provider.near(list, server, space, &[], 0..0, cx);
        }
    }

    fn invalidate_where(&mut self, mut sender: impl FnMut(Uid) -> bool) -> bool {
        let mut any = false;
        for entry in &mut self.core.entries {
            let reply = entry.message.reply.as_ref().map_or(0, |reply| reply.sender_uid);
            let mentions_match = !entry.message.mentioned_uids.is_empty()
                && entry.message.mentioned_uids.iter().any(|&uid| sender(uid));
            if sender(entry.message.sender_uid) || (reply != 0 && sender(reply)) || mentions_match {
                entry.invalidate();
                any = true;
            }
        }
        if any {
            self.core.inexact = self.core.entries.iter().filter(|entry| !entry.exact).count();
        }
        any
    }

    // ── Bringing the entries in step with the slice ───────────────────────────────────────────

    /// Applies what the slice logged since the last frame. Returns whether rows changed.
    fn sync(&mut self, now: Instant, cx: &mut Context<Self>) -> bool {
        let slice = self.slice.read(cx);
        let revision = slice.revision();
        let first = self.core.seen == 0 && self.core.is_empty();
        if revision == self.core.seen && !first {
            return false;
        }
        let pinned = !slice.list_windowed();
        // A jump lands on the first commit whose rows hold its target.
        if let Some(id) = self.pending_jump
            && slice.find(id).is_some()
        {
            self.placement = Placement::Center { id };
        }
        let placement = self.placement.clone();
        // Diff reactions on existing rows before applying updates so local & remote toggles animate cleanly.
        let prev_reactions: HashMap<i64, (RowKey, Arc<[decibell_model::chat::Reaction]>, Option<Rc<RowLayout>>)> =
            if !first && !cx.reduce_motion() {
                let mut map = HashMap::new();
                if let Changes::Ops(ops) = slice.changes_since(self.core.seen) {
                    for op in ops {
                        if let RowOp::Update { at } = *op
                            && let Some(entry) = self.core.entries.get(at as usize)
                            && entry.message.id > 0
                        {
                            map.insert(entry.message.id, (entry.key.clone(), entry.message.reactions.clone(), entry.layout.clone()));
                        }
                    }
                }
                map
            } else {
                HashMap::new()
            };
        match slice.changes_since(self.core.seen) {
            Changes::Ops(ops) if !first => self.core.apply(slice.rows(), slice.facts(), Some(ops), &placement, pinned, now),
            _ => self.core.apply(slice.rows(), slice.facts(), None, &placement, pinned, now),
        }
        if !prev_reactions.is_empty() {
            for (msg_id, (key, old_rx, old_layout)) in prev_reactions {
                let Some(idx) = self.core.index_of_id(msg_id) else { continue };
                let new_rx = &self.core.entries[idx].message.reactions;
                if old_rx.as_ref() == new_rx.as_ref() {
                    continue;
                }
                // Detect newly added & changed reactions.
                for r in new_rx.iter() {
                    match old_rx.iter().find(|o| o.emoji == r.emoji) {
                        None => {
                            self.exiting_reactions.retain(|g| !(g.key == key && g.emoji == r.emoji));
                            self.pill_anims.insert(
                                (key.clone(), r.emoji.clone()),
                                PillAnimState { start: now, kind: PillAnimKind::PopIn { me: r.me } },
                            );
                        }
                        Some(old) if old.count != r.count || old.me != r.me => {
                            let from_layout = old_layout
                                .as_ref()
                                .and_then(|l| l.reactions_layout.iter().find(|p| p.emoji == r.emoji).map(|p| p.count_layout.clone()));
                            if let Some(from_layout) = from_layout {
                                self.pill_anims.insert(
                                    (key.clone(), r.emoji.clone()),
                                    PillAnimState {
                                        start: now,
                                        kind: PillAnimKind::CountRoll {
                                            from_count: old.count,
                                            to_count: r.count,
                                            from_layout,
                                            from_me: old.me,
                                            to_me: r.me,
                                        },
                                    },
                                );
                            }
                        }
                        Some(_) => {}
                    }
                }
                // Detect removed reactions → exiting ghost pills.
                if let Some(layout) = old_layout {
                    for old_pill in &layout.reactions_layout {
                        if !new_rx.iter().any(|r| r.emoji == old_pill.emoji) {
                            self.pill_anims.remove(&(key.clone(), old_pill.emoji.clone()));
                            self.exiting_reactions.push(ExitingGhostState {
                                key: key.clone(),
                                emoji: old_pill.emoji.clone(),
                                asset: old_pill.asset,
                                count_layout: old_pill.count_layout.clone(),
                                fallback_emoji_layout: old_pill.fallback_emoji_layout.clone(),
                                was_me: old_pill.me,
                                bubble_y: layout.bubble_y,
                                bounds: old_pill.bounds,
                                start: now,
                            });
                        }
                    }
                }
            }
        }
        self.core.seen = revision;
        if matches!(placement, Placement::Bottom) {
            self.core.at_bottom = true;
        }
        // The paging guards are per boundary: new rows, new boundary.
        self.asked_older = 0;
        self.asked_newer = 0;
        self.relocate_selection();
        self.hover = None;
        self.hover_started = None;
        self.code_scroll.retain(|(key, ..)| self.core.entries.iter().any(|entry| &entry.key == key));
        true
    }

    fn relocate_selection(&mut self) {
        let Some((mut anchor, mut focus)) = self.selection.take() else { return };
        for caret in [&mut anchor, &mut focus] {
            if self.core.entries.get(caret.index).is_none_or(|entry| entry.key != caret.key) {
                match self.core.index_of(&caret.key) {
                    Some(index) => caret.index = index,
                    // The row left the slice (a trim far away, a delete): the selection is gone.
                    None => return,
                }
            }
        }
        self.selection = Some((anchor, focus));
    }

    // ── Measuring ──────────────────────────────────────────────────────────────────────────────

    pub(super) fn slot_space(&self) -> SlotSpace {
        let (view_width, view_height) = match self.view_size.get() {
            (w, h) if w > 0. => (w, h),
            // No pane told us: the list's own box is the view (`COMPOSER_REST_PX` is the pane's).
            _ => (f32::from(self.bounds.size.width).round(), f32::from(self.bounds.size.height).round()),
        };
        SlotSpace { width: self.width, view_width, view_height, scale: self.style.as_ref().map_or(1., |style| style.scale) }
    }

    /// Lays row `index` out (its height becomes exact).
    fn build_row(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(style) = self.style.clone() else { return };
        let engine = Engine::global(cx);
        let server = self.source.server();
        let entry = &self.core.entries[index];
        let message = entry.message.clone();
        let (facts, expanded) = (entry.facts, entry.expanded);
        let shown = display_name(server, message.sender_uid, &message.sender, cx);
        let account = user_name(message.sender_uid, &message.sender, cx);
        if let (Some(server), false) = (server, facts.grouped) {
            want_member(server, message.sender_uid, cx);
        }
        let reply = message.reply.as_ref().map(|reply| {
            // The parent as loaded wins over the preview the message carries (an edit shows).
            let slice = self.slice.read(cx);
            let (uid, sender, content, kinds) = match slice.find(reply.id) {
                Some(parent) => (
                    parent.sender_uid,
                    parent.sender.clone(),
                    parent.content.clone(),
                    parent.attachments.iter().map(|attachment| attachment.kind).collect::<Arc<[_]>>(),
                ),
                None => (reply.sender_uid, reply.sender.clone(), reply.content.clone(), reply.attachment_kinds.clone()),
            };
            if let (Some(server), false) = (server, sender.is_empty() || facts.grouped) {
                want_member(server, uid, cx);
            }
            let author = (!sender.is_empty()).then(|| (uid, display_name(server, uid, &sender, cx), user_name(uid, &sender, cx)));
            ReplySpec { parent: reply.id, author, content, kinds }
        });
        let colors = |uid: Uid, name: &str, cx: &App| (person_name_color(server, uid, cx), avatar_color(cx.theme(), person_slot(uid, name)));
        let (name_color, av_color) = colors(message.sender_uid, &account, cx);
        let reply_colors = match reply.as_ref().and_then(|reply| reply.author.as_ref()) {
            Some((uid, _, account)) => colors(*uid, account, cx),
            None => (name_color, av_color),
        };
        let thread_preview = message.thread.as_ref().map(|ts| {
            let model = cx.try_global::<Model>().cloned();
            let thread_info = server
                .and_then(|s| model.as_ref().and_then(|m| m.community(s, cx)))
                .and_then(|comm| comm.threads.read(cx).get(&ts.id).cloned());
            let live_last = server
                .and_then(|s| model.as_ref().and_then(|m| m.chat.channels.read(cx).get(s, &ts.id).cloned()))
                .and_then(|slice| slice.read(cx).rows().iter().rev().find(|r| !r.is_thread_announcement()).cloned());
            let base_count = thread_info.as_ref().map(|t| t.message_count).unwrap_or(ts.message_count);
            let live_count = if live_last.is_some() { base_count.max(1) } else { base_count };
            let fallback_time = thread_info
                .as_ref()
                .map(|t| t.last_activity_at.max(t.created_at))
                .unwrap_or(ts.last_activity_at)
                .max(message.timestamp.unwrap_or(0));

            let (author_uid, raw_sender, snippet, has_message, activity_at) = if let Some(last) = live_last {
                let text = if last.decrypt_error.is_some() {
                    "[Encrypted message]".to_string()
                } else if !last.content.trim().is_empty() {
                    let doc = decibell_richtext::plain::preview(&last.content);
                    decibell_richtext::plain::as_displayed(&doc, &last.content).replace('\n', " ")
                } else if !last.attachments.is_empty() {
                    "[Attachment]".to_string()
                } else {
                    String::new()
                };
                (
                    last.sender_uid,
                    last.sender.clone(),
                    SharedString::from(text),
                    true,
                    last.timestamp.unwrap_or(fallback_time),
                )
            } else if let Some(th) = thread_info.as_ref().filter(|t| !t.starter_preview.trim().is_empty()) {
                let doc = decibell_richtext::plain::preview(&th.starter_preview);
                let text = decibell_richtext::plain::as_displayed(&doc, &th.starter_preview).replace('\n', " ");
                (
                    if th.creator_uid > 0 { th.creator_uid } else { message.sender_uid },
                    if !th.creator_name.is_empty() { th.creator_name.clone() } else { message.sender.clone() },
                    SharedString::from(text),
                    true,
                    fallback_time,
                )
            } else if live_count > 0 {
                let (uid, raw) = match thread_info.as_ref() {
                    Some(th) if th.creator_uid > 0 => (th.creator_uid, th.creator_name.clone()),
                    _ => (message.sender_uid, message.sender.clone()),
                };
                (uid, raw, SharedString::new_static("Click to view messages"), false, fallback_time)
            } else {
                (message.sender_uid, message.sender.clone(), SharedString::new_static("No messages yet"), false, fallback_time)
            };

            if let Some(s) = server
                && author_uid > 0
            {
                want_member(s, author_uid, cx);
            }
            let p_shown = display_name(server, author_uid, &raw_sender, cx);
            let p_account = user_name(author_uid, &raw_sender, cx);
            let (p_name_color, p_avatar_color) = colors(author_uid, &p_account, cx);
            ThreadPreviewSpec {
                name: thread_info.as_ref().map(|t| t.name.clone()),
                message_count: Some(live_count),
                archived: thread_info.as_ref().map(|t| t.archived),
                locked: thread_info.as_ref().map(|t| t.locked),
                author_uid,
                author_name: p_shown,
                author_account: p_account,
                author_color: p_name_color,
                avatar_color: p_avatar_color,
                snippet,
                has_message,
                activity_at,
            }
        });
        let editing = self.editing == Some(message.id) && message.id > 0;
        let space = self.slot_space();
        let registry = slots(cx);
        let (attachments, inflight, embeds, editor, text_hidden) = (
            registry.attachments.clone(),
            registry.inflight.clone(),
            registry.embeds.clone(),
            registry.editor.clone(),
            registry.text_hidden.clone(),
        );
        let slot_height = |slot: &Option<Rc<dyn crate::media::RowSlot>>, cx: &App| slot.as_ref().map(|slot| slot.height(&message, server, space, cx));
        let editor_height = match (&editor, editing) {
            (Some(editor), true) => editor.height(&message, space.width, space.scale, cx),
            (None, true) => crate::list::element::placeholder_editor_height(&style),
            _ => 0.,
        };
        let mentioned_me = server.is_some_and(|s| {
            let Some(model) = cx.try_global::<Model>() else { return false };
            let my_uid = model.auth.read(cx).uid;
            if my_uid == 0 || message.sender_uid == my_uid {
                return false;
            }
            let my_roles: Rc<[i64]> = model
                .community(s, cx)
                .and_then(|c| c.roster.read(cx).member(my_uid).map(|m| m.role_ids.clone()))
                .unwrap_or_else(|| Rc::from([]));
            let hit = decibell_model::stores::notifications::match_message_mentions(
                message.encrypted,
                &message.content,
                my_uid,
                &my_roles,
                message.reply.as_ref().map_or(0, |r| r.sender_uid),
                message.mentions_everyone,
                &message.mentioned_uids,
                &message.mentioned_role_ids,
            );
            hit.direct_or_reply || hit.role || hit.everyone
        });
        let unread_divider = if message.id > 0 && !message.pending {
            self.source.unread_divider_after(cx).is_some_and(|after| {
                message.id > after
                    && (index == 0
                        || self.core.entries[..index]
                            .iter()
                            .rev()
                            .find(|e| e.message.id > 0 && !e.message.pending)
                            .is_none_or(|prev| prev.message.id <= after))
            })
        } else {
            false
        };
        let spec = RowSpec {
            message: &message,
            facts,
            server,
            display_name: shown,
            user_name: account,
            name_color,
            avatar_color: av_color,
            reply,
            reply_colors,
            thread_preview,
            expanded,
            text_hidden: !editing && text_hidden.is_some_and(|hidden| hidden(&message, server, cx)),
            editing,
            editor_height,
            today: self.today,
            time_format: self.time_format,
            space,
            slot_heights: [slot_height(&attachments, cx), slot_height(&inflight, cx), slot_height(&embeds, cx)],
            notice: if editing { None } else { self.source.notice(&message, cx) },
            mentioned_me,
            unread_divider,
            can_react: self.source.can_add_reactions(cx),
        };
        let view = cx.weak_entity();
        let ready = move || -> Box<dyn FnOnce(&mut App)> {
            let view = view.clone();
            Box::new(move |cx| {
                let _ = view.update(cx, |this, cx| this.code_highlighted(cx));
            })
        };
        let layout = RowLayout::build(&spec, self.width, &style, &engine, cx, &ready);
        let entry = &mut self.core.entries[index];
        entry.height = layout.height;
        entry.exact = true;
        entry.layout = Some(Rc::new(layout));
        self.stats.layouts += 1;
    }

    /// A code block's colours arrived: its row is built again (same height, new paint).
    fn code_highlighted(&mut self, cx: &mut Context<Self>) {
        for entry in &mut self.core.entries {
            if entry.layout.as_ref().is_some_and(|layout| layout.codes.iter().any(|code| !code.highlighted && code.language.is_some())) {
                entry.layout = None;
            }
        }
        cx.notify();
    }

    /// Measures every row in and around the viewport, until the viewport's rows are stable.
    fn measure_visible(&mut self, now: Instant, cx: &mut Context<Self>) {
        let pinned = !self.windowed(cx);
        for _ in 0..8 {
            let position = self.core.scroller.position(now);
            let range = self.core.rows_between(position - OVERDRAW_PX, position + self.core.viewport_height + OVERDRAW_PX);
            let mut heights = false;
            for index in range {
                let entry = &self.core.entries[index];
                if entry.exact && entry.layout.is_some() {
                    continue;
                }
                let (was, known) = (entry.height, entry.exact);
                self.build_row(index, cx);
                heights |= !known || self.core.entries[index].height != was;
            }
            if !heights {
                break;
            }
            self.core.heights_changed(pinned, now);
            self.place(now);
        }
    }

    /// Re-applies a placement that depends on heights (a centred jump target, the bottom).
    fn place(&mut self, now: Instant) {
        match self.placement {
            Placement::Center { id } => self.core.center(id),
            Placement::Restore { id, offset } => self.core.restore(id, offset, now),
            Placement::Bottom => {
                let (_, max) = self.core.scroller.range();
                self.core.scroller.jump_to(max);
            }
            _ => {}
        }
    }

    /// One idle slice: the unmeasured rows nearest the viewport first. Returns whether more remain.
    fn measure_slice(&mut self, cx: &mut Context<Self>) -> bool {
        let started = Instant::now();
        let now = Self::now(cx);
        let pinned = !self.windowed(cx);
        let Some((anchor, _)) = self.core.anchor(now) else {
            self.measuring = None;
            return false;
        };
        let len = self.core.len();
        let mut measured = false;
        // Outward from the anchor: below it first (the way a reader of history scrolls back down
        // matters less than the page that just arrived above, but both are a few slices).
        let mut step = 0usize;
        let mut exhausted = false;
        while started.elapsed() < SLICE_BUDGET {
            let (below, above) = (anchor + step, anchor.checked_sub(step + 1));
            if below >= len && above.is_none() {
                exhausted = true;
                break;
            }
            for index in [Some(below).filter(|index| *index < len), above].into_iter().flatten() {
                if !self.core.entries[index].exact {
                    self.build_row(index, cx);
                    // A far row keeps only its height: its layout is rebuilt if it scrolls in.
                    self.core.entries[index].layout = None;
                    measured = true;
                }
            }
            step += 1;
        }
        if measured {
            self.core.heights_changed(pinned, now);
        } else if exhausted {
            self.core.inexact = 0;
        }
        self.stats.between_us += started.elapsed().as_micros() as u32;
        if self.core.inexact > 0 {
            return true;
        }
        self.measuring = None;
        // The range settled: one frame for the scrollbar, and the edges / trims look again.
        cx.notify();
        false
    }

    fn schedule_measuring(&mut self, cx: &mut Context<Self>) {
        if self.measuring.is_some() || self.core.inexact == 0 {
            return;
        }
        self.measuring = Some(cx.spawn(async move |this, cx| {
            loop {
                YieldNow(false).await;
                if !this.update(cx, |this, cx| this.measure_slice(cx)).unwrap_or(false) {
                    break;
                }
            }
        }));
    }

    // ── The frame (called by the element) ─────────────────────────────────────────────────────

    /// Everything that must be true before painting: the style, the rows in step with the
    /// slice, the visible rows measured, the position.
    pub(super) fn frame_prepaint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let started = Instant::now();
        let now = Self::now(cx);
        let scale = window.scale_factor();
        let stamp = {
            let theme = cx.theme();
            (theme.id.index(), theme.scaled.text_body.to_bits(), theme.scaled.list_row_avatar_scale.to_bits(), scale.to_bits())
        };
        if stamp != self.style_stamp {
            self.style_stamp = stamp;
            self.style = Some(ChatStyle::new(scale, cx));
            self.deleting.clear();
            self.invalidate_where(|_| true);
        }
        self.bounds = bounds;
        let prev_placement_hold = matches!(self.placement, Placement::Hold);
        let prev_was_bottom = self.core.at_bottom;
        let prev_last = self.core.entries.last().map(|entry| entry.key.clone()).map(|key| {
            let idx = self.core.len() - 1;
            let top = self.core.top(idx);
            let scroll = self.core.scroller.position(now);
            (key, top - scroll)
        });
        let prev_feed_slide = self.feed_slide_offset(now);
        let prev_jump_slide = self.jump_slide_offset(now);

        // Snapshot visible rows ONLY on the frame a delete splice arrives (zero allocations on
        // normal frames) so we can dissolve the deleted bubble and smoothly collapse its gap.
        let pre_delete: Vec<PreDeleteRow> = if prev_placement_hold && !cx.reduce_motion() && self.drawn.last > self.drawn.first {
            let has_delete = matches!(
                self.slice.read(cx).changes_since(self.core.seen),
                Changes::Ops(ops) if ops.iter().any(|op| matches!(op, RowOp::Splice { removed, inserted: 0, .. } if *removed > 0))
            );
            if has_delete {
                let prev_scroll = self.core.scroller.position(now);
                let prev_base_slide = prev_jump_slide + prev_feed_slide;
                (self.drawn.first..self.drawn.last.min(self.core.len()))
                    .filter_map(|i| {
                        let entry = &self.core.entries[i];
                        let layout = entry.layout.clone()?;
                        let screen_y = (self.core.top(i) - prev_scroll) as f32 + prev_base_slide + self.delete_offset_for_index_at(i, now);
                        Some(PreDeleteRow {
                            key: entry.key.clone(),
                            nonce: entry.message.nonce.clone(),
                            layout,
                            screen_y,
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        let pre_reaction_resize: Vec<PreReactionResize> =
            if prev_placement_hold && !cx.reduce_motion() && self.drawn.last > self.drawn.first {
                let slice_ref = self.slice.read(cx);
                if let Changes::Ops(ops) = slice_ref.changes_since(self.core.seen) {
                    let prev_scroll = self.core.scroller.position(now);
                    let prev_base_slide = prev_jump_slide + prev_feed_slide;
                    let first = self.drawn.first;
                    let last = self.drawn.last.min(self.core.len());
                    let mut out = Vec::new();
                    for op in ops {
                        if let RowOp::Update { at } = *op {
                            let i = at as usize;
                            if i >= first
                                && i < last
                                && let Some(entry) = self.core.entries.get(i)
                                && !entry.message.reactions.is_empty()
                                && let Some(layout) = &entry.layout
                            {
                                let screen_y = (self.core.top(i) - prev_scroll) as f32 + prev_base_slide + self.delete_offset_for_index_at(i, now);
                                let (below_key, below_screen_y) = if i + 1 < self.core.len() {
                                    let b_y = (self.core.top(i + 1) - prev_scroll) as f32 + prev_base_slide + self.delete_offset_for_index_at(i + 1, now);
                                    (Some(self.core.entries[i + 1].key.clone()), b_y)
                                } else {
                                    (None, 0.)
                                };
                                out.push(PreReactionResize {
                                    key: entry.key.clone(),
                                    screen_y,
                                    old_height: layout.height,
                                    below_key,
                                    below_screen_y,
                                });
                            }
                        }
                    }
                    out
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };

        let changed = self.sync(now, cx);
        let pinned = !self.windowed(cx);

        // The bar takes its width from the rows while the content overflows (a classic bar).
        let height = f32::from(bounds.size.height) as f64;
        let full = f32::from(bounds.size.width);
        let overflowing = self.core.content_height() > height + 0.5;
        let width = (full - if overflowing { BAR } else { 0. } - self.pad_right).max(1.);
        if width != self.width {
            self.width = width;
            self.deleting.clear();
            self.reaction_collapses.clear();
            self.exiting_reactions.clear();
            self.pill_anims.clear();
            self.invalidate_where(|_| true);
        }
        self.core.set_viewport(height, pinned, now);
        self.autoscroll(now);
        if let Some(bench) = &mut self.bench {
            // The benchmark's drive: a constant speed, applied per frame like a touchpad's deltas.
            let delta = bench.frame_started(self.stats.layouts);
            self.core.scroller.precise(now, -delta);
            window.request_animation_frame();
        }
        self.measure_visible(now, cx);
        if self.core.content_height() > height + 0.5 && !overflowing && self.width == (full - self.pad_right).max(1.) {
            // Measuring made it overflow: the rows get the narrower width in this same frame.
            self.width = (full - BAR - self.pad_right).max(1.);
            self.deleting.clear();
            self.reaction_collapses.clear();
            self.exiting_reactions.clear();
            self.pill_anims.clear();
            self.invalidate_where(|_| true);
            self.measure_visible(now, cx);
        }

        // Visible rows removed by a delete splice: keep each removed row as a dissolving ghost and
        // smoothly glide neighbouring rows from their exact previous pixel to close the gap.
        if changed && !pre_delete.is_empty() && matches!(self.placement, Placement::Hold) && !cx.reduce_motion() {
            let new_scroll = self.core.scroller.position(now);
            let cur_base_slide = self.jump_slide_offset(now) + self.feed_slide_offset(now);
            for (k, row) in pre_delete.iter().enumerate() {
                let still_present = self.core.index_of(&row.key).is_some()
                    || row
                        .nonce
                        .as_ref()
                        .is_some_and(|n| self.core.entries.iter().any(|e| e.message.nonce.as_ref() == Some(n)));
                if still_present {
                    continue;
                }
                let above = pre_delete[..k]
                    .iter()
                    .rev()
                    .find_map(|r| self.core.index_of(&r.key).map(|idx| (idx, r.screen_y)));
                let below = pre_delete[k + 1..]
                    .iter()
                    .find_map(|r| self.core.index_of(&r.key).map(|idx| (idx, r.key.clone(), r.screen_y)));
                let delta_above = match above {
                    Some((idx, old_y)) => {
                        let cur_y = (self.core.top(idx) - new_scroll) as f32 + cur_base_slide + self.delete_offset_for_index_at(idx, now);
                        let delta = (old_y - cur_y).clamp(-MAX_DELETE_SHIFT_PX, MAX_DELETE_SHIFT_PX);
                        if delta.abs() > 0.5 { delta } else { 0. }
                    }
                    None => 0.,
                };
                let delta_below = match &below {
                    Some((idx, _, old_y)) => {
                        let cur_y = (self.core.top(*idx) - new_scroll) as f32 + cur_base_slide + self.delete_offset_for_index_at(*idx, now);
                        let delta = (old_y - cur_y).clamp(-MAX_DELETE_SHIFT_PX, MAX_DELETE_SHIFT_PX);
                        if delta.abs() > 0.5 { delta } else { 0. }
                    }
                    None => 0.,
                };
                let (split_below_key, split_top, resolved_split) = match below {
                    Some((idx, key, _)) => (Some(key), self.core.top(idx), idx),
                    None => (None, f64::INFINITY, self.core.len()),
                };
                self.deleting.push(Deleting {
                    layout: row.layout.clone(),
                    screen_y: row.screen_y,
                    width: self.width,
                    split_below_key,
                    split_top,
                    delta_above,
                    delta_below,
                    start: now,
                    resolved_split,
                    cur_above: delta_above,
                    cur_below: delta_below,
                    ghost_opacity: 1.,
                    fade_t: 0.,
                });
            }
        }

        // Rows whose reaction strip shrank on this frame: hold neighbouring rows at their exact
        // previous pixel while the pill dissolves, then smoothly glide them closed.
        if changed && !pre_reaction_resize.is_empty() && matches!(self.placement, Placement::Hold) && !cx.reduce_motion() {
            let new_scroll = self.core.scroller.position(now);
            let cur_base_slide = self.jump_slide_offset(now) + self.feed_slide_offset(now);
            for r in &pre_reaction_resize {
                let Some(idx) = self.core.index_of(&r.key) else { continue };
                let Some(new_height) = self.core.entries[idx].layout.as_ref().map(|l| l.height) else { continue };
                if new_height > r.old_height + 0.5 {
                    self.reaction_collapses.retain(|c| c.key != r.key);
                } else if new_height < r.old_height - 0.5
                    && self.exiting_reactions.iter().any(|g| g.key == r.key && g.start == now)
                {
                    self.reaction_collapses.retain(|c| c.key != r.key);
                    let cur_y = (self.core.top(idx) - new_scroll) as f32 + cur_base_slide + self.delete_offset_for_index_at(idx, now);
                    let raw_above = (r.screen_y - cur_y).clamp(-MAX_DELETE_SHIFT_PX, MAX_DELETE_SHIFT_PX);
                    let delta_above = if raw_above.abs() > 0.5 { raw_above } else { 0. };
                    let below = r.below_key.as_ref().and_then(|bk| self.core.index_of(bk).map(|bidx| (bidx, bk.clone(), r.below_screen_y)));
                    let delta_below = match &below {
                        Some((bidx, _, old_y)) => {
                            let cur_by = (self.core.top(*bidx) - new_scroll) as f32 + cur_base_slide + self.delete_offset_for_index_at(*bidx, now);
                            let delta = (old_y - cur_by).clamp(-MAX_DELETE_SHIFT_PX, MAX_DELETE_SHIFT_PX);
                            if delta.abs() > 0.5 { delta } else { 0. }
                        }
                        None => 0.,
                    };
                    let (split_below_key, split_top, resolved_split) = match below {
                        Some((bidx, bk, _)) => (Some(bk), self.core.top(bidx), bidx),
                        None => (None, f64::INFINITY, self.core.len()),
                    };
                    if delta_above != 0. || delta_below != 0. {
                        self.reaction_collapses.push(ReactionCollapse {
                            key: r.key.clone(),
                            split_below_key,
                            split_top,
                            delta_above,
                            delta_below,
                            start: now,
                            resolved_split,
                            cur_above: delta_above,
                            cur_below: delta_below,
                        });
                    }
                }
            }
        }

        // New rows appended at the tail while pinned at the bottom: glide the feed smoothly upward
        // from its exact previous pixel while the incoming row(s) rise and fade in.
        if changed && prev_placement_hold && matches!(self.placement, Placement::Hold) && prev_was_bottom && pinned && !cx.reduce_motion() {
            if let Some((prev_key, prev_screen_y)) = &prev_last
                && let Some(prev_idx) = self.core.index_of(prev_key)
                && prev_idx + 1 < self.core.len()
            {
                let new_screen_y = self.core.top(prev_idx) - self.core.scroller.position(now);
                let scroll_delta = (*prev_screen_y - new_screen_y).max(0.) as f32;
                let slide_from = (prev_feed_slide + scroll_delta).min(MAX_APPEAR_SLIDE_PX);
                if slide_from > 0.5 {
                    self.feed_slide = Some((now, slide_from));
                }
                let extra_lift = (MIN_APPEAR_LIFT_PX - scroll_delta).max(0.);
                for entry in &self.core.entries[prev_idx + 1..] {
                    if !self.appearing.iter().any(|a| a.key == entry.key) {
                        self.appearing.push(Appearing {
                            key: entry.key.clone(),
                            nonce: entry.message.nonce.clone(),
                            start: now,
                            extra_lift,
                        });
                    }
                }
            }
        }

        // Smooth scroll to the exact bottom (re-aimed if newly appended/measured rows shift `max`).
        if self.auto_scroll_bottom {
            if self.windowed(cx) {
                self.auto_scroll_bottom = false;
            } else {
                let (_, max) = self.core.scroller.range();
                let delta = max - self.core.scroller.target();
                if delta.abs() > 0.5 {
                    self.core.scroller.input(now, delta, ScrollKind::Key);
                } else if !self.core.scroller.is_animating() {
                    self.core.scroller.jump_to(max);
                    self.auto_scroll_bottom = false;
                }
            }
        }

        // A placement holds until its rows are measured; then the anchor rule takes over.
        if !matches!(self.placement, Placement::Hold) && !self.core.is_empty() {
            if let Placement::Center { id } = self.placement
                && self.pending_jump == Some(id)
            {
                self.landed(id, now, cx);
            }
            self.placement = Placement::Hold;
        }

        self.prepare_appear(now, window);
        let (delete_min_shift, delete_max_shift) = self.prepare_delete(now, window);

        let edges = self.core.edges(now);
        let position = self.core.scroller.position(now);
        let snapped = self.core.snap(position, scale as f64);
        let jump_slide = match self.slide {
            Some((start, from)) => {
                let t = now.saturating_duration_since(start).as_secs_f32() / SLIDE.as_secs_f32();
                if t >= 1. {
                    self.slide = None;
                    0.
                } else {
                    from * (1. - ease_out(t))
                }
            }
            None => 0.,
        };
        let feed_slide = match self.feed_slide {
            Some((start, from)) => {
                let t = now.saturating_duration_since(start).as_secs_f32() / APPEAR_DURATION.as_secs_f32();
                if t >= 1. {
                    self.feed_slide = None;
                    0.
                } else {
                    let value = from * (1. - APPEAR_EASE.y(t as f64) as f32);
                    if value.abs() < 0.25 / scale {
                        self.feed_slide = None;
                        0.
                    } else {
                        value
                    }
                }
            }
            None => 0.,
        };
        let slide = jump_slide + feed_slide;
        let visible_top = snapped - (slide + delete_max_shift).max(0.) as f64;
        let visible_bottom = snapped + height - (slide + delete_min_shift).min(0.) as f64;
        let range = self.core.rows_between(visible_top, visible_bottom);
        let moved = range.start != self.drawn.first || range.end != self.drawn.last || changed;
        self.drawn = Drawn { position: snapped, first: range.start, last: range.end, slide, exact: position };
        if moved {
            self.watch_senders(cx);
        }
        self.tell_near(snapped, height, range.clone(), cx);
        if self.core.scroller.is_animating()
            || self.auto_scroll_bottom
            || self.slide.is_some()
            || self.feed_slide.is_some()
            || !self.appearing.is_empty()
            || !self.deleting.is_empty()
            || self.drag == Drag::Select && self.autoscrolling()
        {
            window.request_animation_frame();
        }
        self.last_frame = Some(now);

        // What needs the model (paging, trims, the pill) runs after the frame, and only when
        // there is something to do: a plain scroll frame defers nothing.
        let windowed = !pinned;
        let pill = windowed || (!self.core.at_bottom && self.core.len().saturating_sub(1).saturating_sub(range.end.saturating_sub(1)) > JUMP_PILL_ROWS);
        let live_bottom = self.core.at_bottom && !windowed;
        if self.told_bottom != Some(live_bottom) {
            self.told_bottom = Some(live_bottom);
            cx.emit(ListEvent::AtBottom(live_bottom));
        }
        let slice = self.slice.read(cx);
        let want_older = edges.near_top && slice.fetched && slice.has_more_before && slice.oldest_stored_id() != self.asked_older && slice.oldest_stored_id() != 0;
        let want_newer = edges.near_bottom && slice.has_more_after && !slice.resyncing && slice.newest_stored_id() != self.asked_newer && slice.newest_stored_id() != 0;
        let overflow = self.core.len() > super::core::MAX_ROWS && self.core.inexact == 0;
        if (want_older || want_newer || overflow || pill != self.pill || self.core.inexact > 0) && !self.after_frame {
            self.after_frame = true;
            cx.defer_in(window, |this, _, cx| this.frame_done(cx));
        }
        self.stats.prepaint_us = started.elapsed().as_micros() as u32;
        self.stats.frames += 1;
    }

    /// After a frame that found work: pages, trims, the pill, background measuring.
    fn frame_done(&mut self, cx: &mut Context<Self>) {
        self.after_frame = false;
        let started = Instant::now();
        let now = Self::now(cx);
        self.schedule_measuring(cx);
        let edges = self.core.edges(now);
        let (fetched, has_before, has_after, resyncing, oldest, newest, windowed) = {
            let slice = self.slice.read(cx);
            (slice.fetched, slice.has_more_before, slice.has_more_after, slice.resyncing, slice.oldest_stored_id(), slice.newest_stored_id(), slice.list_windowed())
        };
        let source = self.source.clone();
        if edges.near_top && fetched && has_before && oldest != 0 && oldest != self.asked_older {
            self.asked_older = oldest;
            let task = source.load_older(cx);
            self.watch_page(task, true, cx);
        }
        if edges.near_bottom && has_after && !resyncing && newest != 0 && newest != self.asked_newer {
            self.asked_newer = newest;
            let task = source.load_newer(cx);
            self.watch_page(task, false, cx);
        }
        if let Some((side, keep)) = self.core.overflow(now) {
            self.slice.update(cx, |slice, cx| match side {
                Side::Tail => slice.trim_tail(keep, cx),
                Side::Head => slice.trim_head(keep, cx),
            });
        }
        let last = self.drawn.last.saturating_sub(1);
        let pill = windowed || (!self.core.at_bottom && self.core.len().saturating_sub(1).saturating_sub(last) > JUMP_PILL_ROWS);
        if pill != self.pill {
            self.pill = pill;
            cx.notify();
        }
        self.stats.between_us += started.elapsed().as_micros() as u32;
    }

    /// A page request that gets no answer: the same boundary may be asked again, and the
    /// edges are looked at once more shortly (someone resting at the edge isn't left waiting).
    fn watch_page(&mut self, task: Option<Task<Option<bool>>>, older: bool, cx: &mut Context<Self>) {
        let Some(task) = task else { return };
        self.retry = Some(cx.spawn(async move |this, cx| {
            if task.await != Some(false) {
                return;
            }
            cx.background_executor().timer(RETRY_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                if older { this.asked_older = 0 } else { this.asked_newer = 0 }
                cx.notify();
            });
        }));
    }

    /// Keeps the senders on screen in the presence watch set (their pictures, renames and
    /// statuses arrive while they show): what a drawn `UserAvatar` does for itself.
    fn watch_senders(&mut self, cx: &mut Context<Self>) {
        // Into a buffer kept across frames: the usual answer is "the same people", with no
        // allocation on the way to it.
        let mut now = std::mem::take(&mut self.senders_scratch);
        now.clear();
        for entry in &self.core.entries[self.drawn.first.min(self.core.len())..self.drawn.last.min(self.core.len())] {
            let uid = entry.message.sender_uid;
            if uid > 0 && !entry.facts.grouped && !now.contains(&uid) {
                now.push(uid);
            }
            let reply_uid = entry
                .layout
                .as_ref()
                .and_then(|layout| layout.reply_author().map(|(uid, ..)| uid))
                .or_else(|| entry.message.reply.as_ref().map(|reply| reply.sender_uid))
                .unwrap_or(0);
            if reply_uid > 0 && !entry.facts.grouped && !now.contains(&reply_uid) {
                now.push(reply_uid);
            }
            let thread_uid = entry
                .layout
                .as_ref()
                .and_then(|layout| layout.thread_preview_author().map(|(uid, ..)| uid))
                .unwrap_or(0);
            if thread_uid > 0 && !now.contains(&thread_uid) {
                now.push(thread_uid);
            }
        }
        if now.iter().all(|uid| self.retained.contains(uid)) && now.len() == self.retained.len() {
            self.senders_scratch = now;
            return;
        }
        let added: Vec<Uid> = now.iter().copied().filter(|uid| !self.retained.contains(uid)).collect();
        let gone: Vec<Uid> = self.retained.iter().copied().filter(|uid| !now.contains(uid)).collect();
        self.senders_scratch = std::mem::replace(&mut self.retained, now);
        cx.defer(move |cx| {
            if !added.is_empty() {
                actions::presence::retain(added.iter().copied(), cx);
                if let Some(model) = cx.try_global::<Model>().cloned() {
                    model.live.presence.avatars.update(cx, |avatars, cx| added.iter().for_each(|uid| avatars.fetch_if_needed(*uid, cx)));
                }
            }
            if !gone.is_empty() {
                actions::presence::release(gone, cx);
            }
        });
    }

    /// The rows within `NEAR_PX` of the viewport (the renderer mounts rows that far ahead, and
    /// their pictures start loading then) changed, or which of them are visible: the slots are
    /// told after the frame. A plain scroll frame within the same rows costs a comparison.
    fn tell_near(&mut self, position: f64, height: f64, visible: std::ops::Range<usize>, cx: &mut Context<Self>) {
        let near = self.core.rows_between(position - NEAR_PX, position + height + NEAR_PX);
        let told = (near.start, near.end, visible.start, visible.end, self.core.seen);
        if told == self.near_told {
            return;
        }
        self.near_told = told;
        let providers = near_providers(cx);
        if providers.is_empty() {
            return;
        }
        let messages: Vec<Arc<decibell_model::chat::Message>> = self.core.entries[near.clone()].iter().map(|entry| entry.message.clone()).collect();
        let visible = visible.start.saturating_sub(near.start)..visible.end.saturating_sub(near.start).min(messages.len());
        let (list, server, space) = (self.list_id, self.source.server(), self.slot_space());
        cx.defer(move |cx| {
            for provider in providers {
                provider.near(list, server, space, &messages, visible.clone(), cx);
            }
        });
    }

    /// Drops the layouts of rows far from the viewport (their heights stay exact). Called when
    /// a scroll comes to rest.
    pub(super) fn release_far_layouts(&mut self) {
        let (top, bottom) = (self.drawn.position - RETAIN_PX, self.drawn.position + self.core.viewport_height + RETAIN_PX);
        let keep = self.core.rows_between(top, bottom);
        for (index, entry) in self.core.entries.iter_mut().enumerate() {
            if !keep.contains(&index) && entry.exact {
                entry.layout = None;
            }
        }
    }

    // ── Jumps ──────────────────────────────────────────────────────────────────────────────────

    /// Jump to a message and flash it (`jumpToMessage`): now if it is loaded, else on the
    /// commit that brings the window around it.
    pub fn jump_to_message(&mut self, id: i64, cx: &mut Context<Self>) {
        let (_, anchor, _) = self.core.position(Self::now(cx), 1.);
        // Travel direction: towards an older row slides down into place, a newer one up.
        let from = if anchor > 0 && id > anchor { SLIDE_PX } else { -SLIDE_PX };
        self.pending_jump = Some(id);
        self.pending_slide_from = None;
        self.slide = None;
        self.auto_scroll_bottom = false;
        self.clear_appear();
        self.jump_task = None;
        let source = self.source.clone();
        match source.jump_to_message(id, cx) {
            Jump::Loaded => {
                self.placement = Placement::Center { id };
                self.pending_slide_from = Some(from);
                // Its row and the ones around it are measured in the next frame, then centred.
                self.core.center(id);
            }
            Jump::Fetching(task) => {
                self.pending_slide_from = Some(from);
                self.jump_task = Some(cx.spawn(async move |this, cx| {
                    if task.await != Some(true) {
                        let _ = this.update(cx, |this, _| {
                            if this.pending_jump == Some(id) {
                                this.pending_jump = None;
                                this.pending_slide_from = None;
                            }
                        });
                    }
                }));
            }
            Jump::Waiting => self.pending_slide_from = Some(from),
            Jump::Refused => self.pending_jump = None,
        }
        cx.notify();
    }

    fn landed(&mut self, id: i64, now: Instant, cx: &mut Context<Self>) {
        self.pending_jump = None;
        self.clear_appear();
        if let Some(from) = self.pending_slide_from.take() {
            self.slide = (!cx.reduce_motion()).then_some((now, from));
        }
        self.flash(id, cx);
        let source = self.source.clone();
        cx.defer(move |cx| source.jump_landed(cx));
    }

    fn flash(&mut self, id: i64, cx: &mut Context<Self>) {
        self.highlighted = Some(id);
        self.highlight_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FLASH).await;
            let _ = this.update(cx, |this, cx| {
                this.highlighted = None;
                cx.notify();
            });
        }));
    }

    /// Whether the list's slice is currently windowed (older history detached from the present).
    pub fn shows_windowed(&self, cx: &App) -> bool {
        self.windowed(cx)
    }

    /// Smoothly scrolls to the absolute bottom of a contiguous list, re-aiming as newly appended
    /// or unmeasured bottom rows settle so it always lands at the exact bottom.
    pub fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        if !self.windowed(cx) {
            self.auto_scroll_bottom = true;
            cx.notify();
        }
    }

    /// "Jump to present": the bottom when the history below is contiguous, else the newest page.
    pub fn jump_to_present(&mut self, cx: &mut Context<Self>) {
        if self.windowed(cx) {
            self.pending_jump = None;
            self.auto_scroll_bottom = false;
            self.clear_appear();
            self.pending_slide_from = None;
            self.placement = Placement::Bottom;
            let source = self.source.clone();
            source.jump_to_present(cx);
        } else {
            self.auto_scroll_bottom = true;
        }
        cx.notify();
    }

    /// The saved position as it would be written on leaving: (at bottom, anchor id, offset).
    pub fn position(&mut self, cx: &App) -> (bool, i64, f32) {
        let scale = self.style.as_ref().map_or(1., |style| style.scale as f64);
        self.core.position(Self::now(cx), scale)
    }

    /// The message flashing after a jump landed on it (for 1.6 s), if any.
    pub fn highlighted(&self) -> Option<i64> {
        self.highlighted
    }

    /// A jump waits for its target's page.
    pub fn jump_pending(&self) -> bool {
        self.pending_jump.is_some()
    }

    /// Screen y (px from the list's top, on device pixels) of row `id`, for the self-tests.
    /// Row `index`'s top as drawn, from the list's top (the jump slide included).
    fn row_y_at(&self, index: usize) -> Option<f32> {
        let scale = self.style.as_ref()?.scale as f64;
        (index < self.core.len()).then(|| (((self.core.top(index) * scale).round() - (self.drawn.position * scale).round()) / scale) as f32 + self.drawn.slide)
    }

    pub fn row_screen_y(&self, id: i64) -> Option<f32> {
        let index = self.core.index_of_id(id)?;
        let scale = self.style.as_ref()?.scale as f64;
        Some((((self.core.top(index) * scale).round() - (self.drawn.position * scale).round()) / scale) as f32)
    }

    /// (row id, top in content px relative to the first row, height) of every row: the dump
    /// compared with the Electron client's `offsetTop`s. Rows not yet measured are measured.
    pub fn row_tops(&mut self, cx: &mut Context<Self>) -> Vec<(i64, f64, f32)> {
        for index in 0..self.core.len() {
            if !self.core.entries[index].exact {
                self.build_row(index, cx);
                self.core.entries[index].layout = None;
            }
        }
        self.core.heights_changed(false, Self::now(cx));
        let first = if self.core.is_empty() { 0. } else { self.core.top(0) };
        (0..self.core.len()).map(|index| (self.core.entries[index].message.id, self.core.top(index) - first, self.core.entries[index].height)).collect()
    }

    /// Where the list was last drawn, in window coordinates.
    pub fn bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }

    /// The position the last frame drew (on device pixels) and that frame's time.
    pub fn drawn(&self) -> (f64, Option<Instant>) {
        (self.drawn.position, self.last_frame)
    }

    /// The animator's position at the last frame, before it was put on a device pixel.
    pub fn drawn_exact(&self) -> f64 {
        self.drawn.exact
    }

    /// The time the last wheel or key step was given to the animator.
    pub fn last_input(&self) -> Option<Instant> {
        self.last_input
    }

    /// Copies go to the returned cell instead of the system clipboard (tests must leave the
    /// user's clipboard alone).
    pub fn capture_copies(&mut self) -> Rc<std::cell::RefCell<Option<String>>> {
        let cell = Rc::new(std::cell::RefCell::new(None));
        self.copy_sink = Some(cell.clone());
        cell
    }

    fn copy(&self, text: String, cx: &mut App) {
        match &self.copy_sink {
            Some(sink) => *sink.borrow_mut() = Some(text),
            None => cx.write_to_clipboard(ClipboardItem::new_string(text)),
        }
    }

    /// Ids of the rows the last frame drew, top to bottom.
    pub fn visible_ids(&self) -> Vec<i64> {
        self.core.entries[self.drawn.first.min(self.core.len())..self.drawn.last.min(self.core.len())].iter().map(|entry| entry.message.id).collect()
    }

    /// What row `id` draws as its day divider and its time (the header's, or a grouped row's hover
    /// time), built now if it isn't laid out: the `regional` self-test reads them.
    pub fn row_labels(&mut self, id: i64, cx: &mut Context<Self>) -> Option<(Option<String>, Option<String>)> {
        let index = self.core.index_of_id(id)?;
        let built = self.core.entries[index].layout.is_none();
        if built {
            self.build_row(index, cx);
        }
        let layout = self.core.entries[index].layout.as_ref()?;
        let labels = (layout.divider_text().map(str::to_string), layout.time_text().map(str::to_string));
        if built {
            // As `row_tops`: the row is measured now; its layout is built again when it shows.
            self.core.entries[index].layout = None;
            self.core.heights_changed(false, Self::now(cx));
        }
        Some(labels)
    }

    /// The text row `id` draws (`None`: none), built now if it isn't laid out (the self-tests: a
    /// lone media link hides its URL).
    pub fn row_body_text(&mut self, id: i64, cx: &mut Context<Self>) -> Option<Option<String>> {
        let index = self.core.index_of_id(id)?;
        let built = self.core.entries[index].layout.is_none();
        if built {
            self.build_row(index, cx);
        }
        let text = self.core.entries[index].layout.as_ref()?.body_text();
        if built {
            self.core.entries[index].layout = None;
            self.core.heights_changed(false, Self::now(cx));
        }
        Some(text)
    }

    /// The names row `id` draws as laid out now: its sender's (a grouped row's too) and its quoted
    /// reply's author's, when it has one (the self-tests: a nickname change reaches both).
    pub fn shown_names(&self, id: i64) -> Option<(SharedString, Option<SharedString>)> {
        let layout = self.core.entries[self.core.index_of_id(id)?].layout.as_ref()?;
        Some((layout.shown_name.clone(), layout.reply_author().map(|(_, shown, _)| shown.clone())))
    }

    /// Ids of every row the list holds, oldest first.
    pub fn row_ids(&self) -> Vec<i64> {
        self.core.entries.iter().map(|entry| entry.message.id).collect()
    }

    /// A row's message and facts.
    pub fn row(&self, id: i64) -> Option<(Arc<decibell_model::chat::Message>, decibell_model::chat::RowFacts)> {
        let entry = &self.core.entries[self.core.index_of_id(id)?];
        Some((entry.message.clone(), entry.facts))
    }

    /// Drives the list at a constant speed (px/s, + = into history) from its own frames and
    /// records every frame, until [`Self::end_bench`]: the scroll benchmark.
    pub fn begin_bench(&mut self, speed: f64, cx: &mut Context<Self>) {
        self.bench = Some(crate::bench::Recording::new(speed));
        cx.notify();
    }

    pub fn end_bench(&mut self) -> Option<crate::bench::Recording> {
        self.bench.take()
    }

    /// Window points of row `id`'s `n`-th code block: its copy button, its Expand / Collapse bar
    /// (when it collapses), and whether it is expanded.
    pub fn code_points(&self, id: i64, n: usize) -> Option<(Point<Pixels>, Option<Point<Pixels>>, bool)> {
        let index = self.core.index_of_id(id)?;
        let (copy, toggle, expanded) = self.core.entries[index].layout.as_ref()?.code_points(n)?;
        let row_y = self.row_screen_y(id)?;
        let at = |[x, y]: [f32; 2]| point(self.bounds.left() + px(x), self.bounds.top() + px(row_y + y));
        Some((at(copy), toggle.map(at), expanded))
    }

    /// What a press at `position` would hit: (row id, the target), for a self-test that says why
    /// a click did nothing.
    pub fn target_at(&self, position: Point<Pixels>, cx: &App) -> Option<(i64, String)> {
        let (index, hit) = self.hit(position, cx)?;
        Some((self.core.entries[index].message.id, format!("{:?}", hit.target)))
    }

    /// Whether a code block's "copied" tick shows.
    pub fn code_copied(&self) -> bool {
        self.copied.is_some()
    }

    /// A row's exact height, once measured.
    pub fn row_height(&self, id: i64) -> Option<f32> {
        let entry = &self.core.entries[self.core.index_of_id(id)?];
        entry.exact.then_some(entry.height)
    }

    /// The window position of a caret in row `id`'s body text (`fraction` of the way through
    /// its first line), for pointer-driven tests.
    pub fn body_point(&self, id: i64, fraction: f32) -> Option<Point<Pixels>> {
        let index = self.core.index_of_id(id)?;
        let layout = self.core.entries[index].layout.as_ref()?;
        let rich = layout.rich()?;
        let [x, y, ..] = layout.body_bounds();
        let (_, first) = rich.texts().next()?;
        let line = first.line(0)?;
        let row_y = self.row_screen_y(id)?;
        Some(point(self.bounds.left() + px(x + line.width * fraction), self.bounds.top() + px(row_y + y + line.height / 2.)))
    }

    /// The window bounds of row `id`'s sender name, or of its quoted reply's name (`quoted`), for
    /// pointer-driven tests (the profile popup opens 8 px right of the clicked element).
    pub fn name_bounds(&self, id: i64, quoted: bool) -> Option<Bounds<Pixels>> {
        let layout = self.core.entries[self.core.index_of_id(id)?].layout.as_ref()?;
        let target = if quoted { Target::ReplyName } else { Target::Sender };
        // A point outside the avatar: the name's box.
        let [x, y, w, h] = layout.target_box(target, -1., -1.)?;
        let row_y = self.row_screen_y(id)? + self.drawn.slide;
        Some(Bounds::new(point(self.bounds.left() + px(x), self.bounds.top() + px(row_y + y)), gpui::size(px(w), px(h))))
    }

    /// The window position of the middle of row `id`'s hover action (shown while the row is
    /// hovered), for pointer-driven tests.
    pub fn action_point(&self, id: i64, action: RowAction, cx: &App) -> Option<Point<Pixels>> {
        let index = self.core.index_of_id(id)?;
        let layout = self.core.entries[index].layout.as_ref()?;
        let row_y = self.row_screen_y(id)?;
        let min_top = 4. - (row_y + self.drawn.slide);
        let bar = layout.action_bar(self.width, self.can_delete(index, cx), self.source.can_add_reactions(cx), min_top)?;
        let (_, [x, y, w, h]) = bar.buttons().find(|(a, _)| *a == action)?;
        Some(point(self.bounds.left() + px(x + w / 2.), self.bounds.top() + px(row_y + self.drawn.slide + y + h / 2.)))
    }

    /// The window position of a point on the first link in row `id`'s body (where a click opens
    /// it), for pointer-driven tests: the body is searched with the list's own hit test.
    pub fn link_point(&self, id: i64, cx: &App) -> Option<Point<Pixels>> {
        let index = self.core.index_of_id(id)?;
        let layout = self.core.entries[index].layout.as_ref()?;
        let [bx, by, bw, bh] = layout.body_bounds();
        let row_y = self.row_screen_y(id)?;
        let mut y = by + 1.;
        while y < by + bh {
            let mut x = bx + 1.;
            while x < bx + bw {
                let at = point(self.bounds.left() + px(x), self.bounds.top() + px(row_y + y));
                if let Some((hit_index, hit)) = self.hit(at, cx)
                    && hit_index == index
                    && matches!(hit.target, Target::Link(_))
                {
                    return Some(at);
                }
                x += 2.;
            }
            y += 3.;
        }
        None
    }

    /// The window position of the middle of row `id`'s time, for pointer-driven tests.
    pub fn time_point(&self, id: i64) -> Option<Point<Pixels>> {
        let index = self.core.index_of_id(id)?;
        let [x, y, w, h] = self.core.entries[index].layout.as_ref()?.time_bounds()?;
        let row_y = self.row_screen_y(id)?;
        Some(point(self.bounds.left() + px(x + w / 2.), self.bounds.top() + px(row_y + y + h / 2.)))
    }

    /// The window position of a point on row `id`'s quoted line, past its name (where a click
    /// jumps), for pointer-driven tests.
    pub fn reply_line_point(&self, id: i64) -> Option<Point<Pixels>> {
        let index = self.core.index_of_id(id)?;
        let [x, y, w, h] = self.core.entries[index].layout.as_ref()?.reply_line_bounds()?;
        let row_y = self.row_screen_y(id)?;
        Some(point(self.bounds.left() + px(x + w - 4.), self.bounds.top() + px(row_y + y + h / 2.)))
    }

    /// The `title=` tooltip showing now.
    pub fn tooltip(&self) -> Option<SharedString> {
        self.tip.as_ref().filter(|tip| tip.at.is_some()).map(|tip| tip.label.clone())
    }

    /// The row whose entrance is running, by id.
    pub fn fading(&self, cx: &App) -> Option<i64> {
        let now = Self::now(cx);
        self.appearing
            .iter()
            .rev()
            .find_map(|a| self.appearing_state(now, a).map(|(index, ..)| self.core.entries[index].message.id))
    }

    pub fn scroll_range(&self) -> (f64, f64) {
        self.core.scroller.range()
    }

    pub fn scroll_position(&mut self, cx: &App) -> f64 {
        self.core.scroller.position(Self::now(cx))
    }

    pub fn is_animating(&self) -> bool {
        self.core.scroller.is_animating()
    }

    pub fn rows_unmeasured(&self) -> usize {
        self.core.inexact
    }

    pub fn row_count(&self) -> usize {
        self.core.len()
    }

    pub fn shows_pill(&self) -> bool {
        self.pill
    }

    pub fn at_bottom(&self) -> bool {
        self.core.at_bottom
    }

    /// The last [`ListEvent::AtBottom`] this list emitted (`None` before its first frame).
    pub fn at_live_bottom(&self) -> Option<bool> {
        self.told_bottom
    }

    /// The owner hid the list (it isn't drawn): the next drawn frame says again where it rests
    /// ([`ListEvent::AtBottom`]), changed or not.
    pub fn retell_bottom(&mut self) {
        self.told_bottom = None;
    }

    /// Bytes the list keeps for its rows beyond the text engine's caches, and how many rows
    /// hold a layout.
    pub fn retained(&self) -> (usize, usize) {
        let layouts = self.core.entries.iter().filter_map(|entry| entry.layout.as_ref());
        let bytes: usize = layouts.clone().map(|layout| layout.retained_bytes()).sum();
        (bytes + self.core.entries.capacity() * size_of::<super::core::Entry>(), layouts.count())
    }

    /// Scrolls by `delta` px at once (a precise delta: the benchmark's constant-speed drive).
    pub fn scroll_by_precise(&mut self, delta: f64, cx: &mut Context<Self>) {
        self.core.scroller.precise(Self::now(cx), delta);
        cx.notify();
    }

    // ── Pointer ────────────────────────────────────────────────────────────────────────────────

    /// The row under a window position and the point in that row's coordinates. Clamps to the
    /// nearest row for a point above or below the rows (a drag that left the list).
    fn locate(&self, position: Point<Pixels>) -> Option<(usize, f32, f32)> {
        if self.core.is_empty() {
            return None;
        }
        let scale = self.style.as_ref()?.scale as f64;
        let y = f32::from(position.y - self.bounds.top()) - self.drawn.slide;
        let content_y = self.drawn.position + y as f64;
        let index = self.core.row_at(content_y);
        let row_top = ((self.core.top(index) * scale).round() - (self.drawn.position * scale).round()) / scale;
        Some((index, f32::from(position.x - self.bounds.left()), y - row_top as f32))
    }

    fn can_delete(&self, index: usize, cx: &App) -> bool {
        self.core.entries[index].facts.can_delete(self.source.can_delete_others(cx))
    }

    fn row_top_in_viewport(&self, index: usize) -> Option<f32> {
        let scale = self.style.as_ref()?.scale as f64;
        let row_top = ((self.core.top(index) * scale).round() - (self.drawn.position * scale).round()) / scale;
        Some(row_top as f32 + self.drawn.slide + self.row_delete_offset(index))
    }

    /// Sticky overhang hit-test for the currently hovered row's floating action dock, so gliding
    /// up from the message onto the protruding dock never drops hover onto the row above.
    fn hit_hovered_action_bar(&self, position: Point<Pixels>, cx: &App) -> Option<(usize, Target)> {
        let (index, _) = self.hover?;
        let layout = self.core.entries.get(index)?.layout.as_ref()?;
        let row_top = self.row_top_in_viewport(index)?;
        let x = f32::from(position.x - self.bounds.left());
        let y = f32::from(position.y - self.bounds.top()) - row_top;
        let min_top = 4. - row_top;
        let bar = layout.action_bar(self.width, self.can_delete(index, cx), self.source.can_add_reactions(cx), min_top)?;
        let hit = bar.hit(x, y)?;
        Some((index, hit.map_or(Target::None, Target::Action)))
    }

    pub(super) fn revealed_spoilers_for(&self, key: &RowKey) -> &[u16] {
        if self.revealed_spoilers.is_empty() {
            return &[];
        }
        self.revealed_spoilers.get(key).map_or(&[], Vec::as_slice)
    }

    fn hit(&self, position: Point<Pixels>, cx: &App) -> Option<(usize, crate::row::RowHit)> {
        if let Some((index, target)) = self.hit_hovered_action_bar(position, cx) {
            return Some((index, crate::row::RowHit { target, pos: RowPos { part: crate::row::Part::Body, pos: decibell_text::RichPos::default() } }));
        }
        let (index, x, y) = self.locate(position)?;
        let entry = &self.core.entries[index];
        let layout = entry.layout.as_ref()?;
        let hovered = self.hover.is_some_and(|(row, _)| row == index);
        let revealed = self.revealed_spoilers_for(&entry.key);
        Some((index, layout.hit(x, y, self.width, hovered, self.can_delete(index, cx), self.source.can_add_reactions(cx), revealed)))
    }

    fn caret(&self, position: Point<Pixels>, cx: &App) -> Option<Caret> {
        let (index, hit) = self.hit(position, cx)?;
        Some(Caret { key: self.core.entries[index].key.clone(), index, pos: hit.pos })
    }

    fn in_bar(&self, position: Point<Pixels>) -> bool {
        self.core.content_height() > self.core.viewport_height + 0.5 && position.x >= self.bounds.right() - px(BAR) && self.bounds.contains(&position)
    }

    /// The hover target under the pointer; a frame only when it changed.
    pub(super) fn update_hover(&mut self, position: Point<Pixels>, inside: bool, cx: &mut Context<Self>) -> bool {
        self.pointer = position;
        let hover = if inside && !self.in_bar(position) {
            self.hit_hovered_action_bar(position, cx).or_else(|| {
                // First which row (the actions exist only on the hovered one), then what in it.
                self.locate(position).and_then(|(index, x, y)| {
                    let entry = &self.core.entries[index];
                    let layout = entry.layout.as_ref()?;
                    let revealed = self.revealed_spoilers_for(&entry.key);
                    (y >= layout.bubble_top()).then(|| (index, layout.hit(x, y, self.width, true, self.can_delete(index, cx), self.source.can_add_reactions(cx), revealed).target))
                })
            })
        } else {
            None
        };
        if hover == self.hover {
            return false;
        }
        let prev_row = self.hover.map(|(row, _)| row);
        let next_row = hover.map(|(row, _)| row);
        if next_row != prev_row {
            self.hover_started = next_row.map(|row| (row, cx.background_executor().now()));
        }
        if let Some((row, Target::Action(RowAction::QuickReact(slot)))) = hover {
            let key = self.core.entries.get(row).map(|e| e.key.clone());
            if let Some(key) = key {
                let same = self.hover_quick_react.as_ref().is_some_and(|(k, s, _)| k == &key && *s == slot);
                if !same {
                    self.hover_quick_react = Some((key, slot, cx.background_executor().now()));
                }
            }
        } else {
            self.hover_quick_react = None;
        }
        self.hover = hover;
        self.retarget_tip(cx);
        true
    }

    fn tip_anchor(&self, index: usize, target: Target, cx: &App) -> Option<Bounds<Pixels>> {
        let entry = self.core.entries.get(index)?;
        let layout = entry.layout.as_ref()?;
        let scale = self.style.as_ref()?.scale as f64;
        let row_y = (((self.core.top(index) * scale).round() - (self.drawn.position * scale).round()) / scale) as f32 + self.drawn.slide;
        let box_in_row = match target {
            Target::Action(action) => {
                let min_top = 4. - row_y;
                let bar = layout.action_bar(self.width, self.can_delete(index, cx), self.source.can_add_reactions(cx), min_top)?;
                bar.buttons().find(|(a, _)| *a == action).map(|(_, b)| b)?
            }
            Target::Reaction(i) => layout.reactions_layout.get(i as usize)?.bounds,
            Target::AddReaction => layout.add_reaction_bounds?,
            Target::Time => layout.time_bounds()?,
            _ => return None,
        };
        Some(Bounds::new(
            point(self.bounds.left() + px(box_in_row[0]), self.bounds.top() + px(row_y + box_in_row[1])),
            size(px(box_in_row[2]), px(box_in_row[3])),
        ))
    }

    /// The hover moved to another button (or off one): the pending or shown tooltip goes, and a
    /// new one waits its delay.
    fn retarget_tip(&mut self, cx: &mut Context<Self>) {
        let want = self.hover.and_then(|(index, target)| {
            let entry = self.core.entries.get(index)?;
            let label = title_of(target, &entry.message, self.time_format, &self.quick_react_emojis, self.source.server(), cx)?;
            let anchor = self.tip_anchor(index, target, cx);
            Some((entry.key.clone(), target, label, anchor))
        });
        let same = |tip: &Tip| want.as_ref().is_some_and(|(row, target, ..)| &tip.row == row && tip.target == *target);
        if self.tip.as_ref().is_some_and(same) {
            return;
        }
        if self.tip.take().is_some_and(|tip| tip.at.is_some()) {
            cx.notify();
        }
        let Some((row, target, label, anchor)) = want else {
            self.tip_suppressed = None;
            return;
        };
        if self.tip_suppressed.as_ref().is_some_and(|(r, t)| r == &row && *t == target) {
            return;
        }
        self.tip_suppressed = None;
        let show = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOOLTIP_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                let pointer = this.pointer;
                if let Some(tip) = &mut this.tip {
                    tip.at = Some(pointer);
                    cx.notify();
                }
            });
        });
        self.tip = Some(Tip { row, target, label, at: None, anchor, view: None, _show: Some(show) });
    }

    fn jump_slide_offset(&self, now: Instant) -> f32 {
        let Some((start, from)) = self.slide else { return 0. };
        let t = now.saturating_duration_since(start).as_secs_f32() / SLIDE.as_secs_f32();
        if t >= 1. { 0. } else { from * (1. - ease_out(t)) }
    }

    fn feed_slide_offset(&self, now: Instant) -> f32 {
        let Some((start, from)) = self.feed_slide else { return 0. };
        let t = now.saturating_duration_since(start).as_secs_f32() / APPEAR_DURATION.as_secs_f32();
        if t >= 1. { 0. } else { from * (1. - APPEAR_EASE.y(t as f64) as f32) }
    }

    fn clear_appear(&mut self) {
        self.feed_slide = None;
        self.deleting.clear();
        self.reaction_collapses.clear();
        self.exiting_reactions.clear();
        self.pill_anims.clear();
        for a in std::mem::take(&mut self.appearing) {
            if let Some(index) = self.resolve_appearing_index(&a)
                && let Some(layout) = self.core.entries[index].layout.as_ref()
            {
                layout.overlaid.set(false);
            }
        }
    }

    /// Vertical collapse offset (px) for row `index` at `now` (used while building new delete
    /// snapshots before `prepare_delete` caches this frame's values).
    fn delete_offset_for_index_at(&self, index: usize, now: Instant) -> f32 {
        if self.deleting.is_empty() && self.reaction_collapses.is_empty() {
            return 0.;
        }
        let mut sum = 0.;
        for d in &self.deleting {
            let t = now.saturating_duration_since(d.start).as_secs_f32() / DELETE_DURATION.as_secs_f32();
            if t >= 1. {
                continue;
            }
            let collapse_t = ((t - DELETE_COLLAPSE_DELAY) / (1. - DELETE_COLLAPSE_DELAY)).clamp(0., 1.);
            let remaining = 1. - DELETE_EASE.y(collapse_t as f64) as f32;
            let split = self.resolve_delete_split(d);
            sum += if index < split { d.delta_above * remaining } else { d.delta_below * remaining };
        }
        for c in &self.reaction_collapses {
            let t = now.saturating_duration_since(c.start).as_secs_f32() * 1000. / REACTION_COLLAPSE_MS;
            if t >= 1. {
                continue;
            }
            let collapse_t = ((t - REACTION_COLLAPSE_DELAY) / (1. - REACTION_COLLAPSE_DELAY)).clamp(0., 1.);
            let remaining = 1. - motion::EASE_OUT.y(collapse_t as f64) as f32;
            let split = self.resolve_collapse_split(c.split_below_key.as_ref(), c.split_top);
            sum += if index < split { c.delta_above * remaining } else { c.delta_below * remaining };
        }
        sum
    }

    fn resolve_collapse_split(&self, split_below_key: Option<&RowKey>, split_top: f64) -> usize {
        if let Some(key) = split_below_key
            && let Some(idx) = self.core.index_of(key)
        {
            return idx;
        }
        if !split_top.is_finite() {
            return self.core.len();
        }
        self.core.rows_between(split_top, split_top + 1.).start.min(self.core.len())
    }

    fn resolve_delete_split(&self, d: &Deleting) -> usize {
        self.resolve_collapse_split(d.split_below_key.as_ref(), d.split_top)
    }

    /// Fast per-row vertical collapse offset (px) using values cached by [`Self::prepare_delete`].
    pub(super) fn row_delete_offset(&self, index: usize) -> f32 {
        if self.deleting.is_empty() && self.reaction_collapses.is_empty() {
            return 0.;
        }
        let mut sum = 0.;
        for d in &self.deleting {
            sum += if index < d.resolved_split { d.cur_above } else { d.cur_below };
        }
        for c in &self.reaction_collapses {
            sum += if index < c.resolved_split { c.cur_above } else { c.cur_below };
        }
        sum
    }

    /// Prunes expired delete & reaction-collapse animations and caches this frame's collapse
    /// offsets & ghost opacities. Returns `(min_shift, max_shift)` so the visible row range covers
    /// rows gliding into view.
    fn prepare_delete(&mut self, now: Instant, window: &mut Window) -> (f32, f32) {
        if self.deleting.is_empty() && self.reaction_collapses.is_empty() {
            return (0., 0.);
        }
        let mut kept = Vec::with_capacity(self.deleting.len());
        let (mut min_shift, mut max_shift) = (0f32, 0f32);
        for mut d in std::mem::take(&mut self.deleting) {
            let t = now.saturating_duration_since(d.start).as_secs_f32() / DELETE_DURATION.as_secs_f32();
            if t >= 1. {
                continue;
            }
            let collapse_t = ((t - DELETE_COLLAPSE_DELAY) / (1. - DELETE_COLLAPSE_DELAY)).clamp(0., 1.);
            let remaining = 1. - DELETE_EASE.y(collapse_t as f64) as f32;
            let fade_t = (t / DELETE_FADE_FRAC).min(1.);
            let fade_eased = DELETE_EASE.y(fade_t as f64) as f32;
            d.resolved_split = self.resolve_delete_split(&d);
            d.cur_above = d.delta_above * remaining;
            d.cur_below = d.delta_below * remaining;
            d.fade_t = fade_eased;
            d.ghost_opacity = (1. - fade_eased).clamp(0., 1.);
            min_shift += d.cur_above.min(d.cur_below).min(0.);
            max_shift += d.cur_above.max(d.cur_below).max(0.);
            kept.push(d);
        }
        self.deleting = kept;
        let mut kept_c = Vec::with_capacity(self.reaction_collapses.len());
        for mut c in std::mem::take(&mut self.reaction_collapses) {
            let t = now.saturating_duration_since(c.start).as_secs_f32() * 1000. / REACTION_COLLAPSE_MS;
            if t >= 1. {
                continue;
            }
            let collapse_t = ((t - REACTION_COLLAPSE_DELAY) / (1. - REACTION_COLLAPSE_DELAY)).clamp(0., 1.);
            let remaining = 1. - motion::EASE_OUT.y(collapse_t as f64) as f32;
            c.resolved_split = self.resolve_collapse_split(c.split_below_key.as_ref(), c.split_top);
            c.cur_above = c.delta_above * remaining;
            c.cur_below = c.delta_below * remaining;
            min_shift += c.cur_above.min(c.cur_below).min(0.);
            max_shift += c.cur_above.max(c.cur_below).max(0.);
            kept_c.push(c);
        }
        self.reaction_collapses = kept_c;
        if !self.deleting.is_empty() || !self.reaction_collapses.is_empty() {
            window.request_animation_frame();
        }
        (min_shift, max_shift)
    }

    /// Active deleting ghost overlays that still have visible opacity: `(index, opacity)`.
    pub(super) fn deleting_ghosts(&self) -> Vec<(usize, f32)> {
        if self.deleting.is_empty() {
            return Vec::new();
        }
        self.deleting
            .iter()
            .enumerate()
            .filter_map(|(i, d)| (d.ghost_opacity > 0.005).then_some((i, d.ghost_opacity)))
            .collect()
    }

    /// Paints one dissolving deleted row's bubble inside its opacity wrapper (clipped to viewport).
    pub(super) fn paint_deleting_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(style) = self.style.clone() else { return };
        let Some(d) = self.deleting.get(index) else { return };
        let layout = d.layout.clone();
        let fade = d.fade_t;
        let width = d.width;
        let screen_y = d.screen_y;
        let origin = point(
            self.bounds.left() + px(DELETE_SLIDE_X_PX * fade),
            self.bounds.top() + px(screen_y - 3. * fade),
        );
        let avatars = cx.try_global::<decibell_model::Model>().map(|model| model.live.presence.avatars.clone());
        let image_cache = avatars.as_ref().map(|_| decibell_common::shared_image_cache(cx));
        let load_avatar = |uid: Uid, window: &mut Window, cx: &mut Context<Self>| {
            let (Some(avatars), Some(image_cache)) = (&avatars, &image_cache) else { return None };
            avatars
                .read(cx)
                .image(uid)
                .cloned()
                .and_then(|image| image_cache.update(cx, |cache, cx| cache.load_image(&image, window, cx)).and_then(Result::ok))
        };
        let avatar = if !layout.grouped { load_avatar(layout.sender(), window, cx) } else { None };
        let reply_avatar = layout.reply_author().and_then(|(uid, ..)| load_avatar(uid, window, cx));
        let thread_avatar = layout.thread_preview_author().and_then(|(uid, ..)| load_avatar(uid, window, cx));
        let paint = crate::row::RowPaint {
            avatar: avatar.as_ref(),
            reply_avatar: reply_avatar.as_ref(),
            thread_avatar: thread_avatar.as_ref(),
            slots_filled: true,
            can_react: false,
            reactions_anim: None,
            ..crate::row::RowPaint::default()
        };
        let bubble_y = layout.bubble_top();
        let bubble_h = (layout.height - bubble_y).max(0.);
        let wash_alpha = (1. - fade).max(0.);
        window.with_content_mask(Some(ContentMask { bounds: self.bounds }), |window| {
            // Subtle crimson wash + 2 px accent rail on the dissolving message bubble.
            if bubble_h > 0. {
                let bubble_box = Bounds::new(point(origin.x, origin.y + px(bubble_y)), size(px(width), px(bubble_h)));
                window.paint_quad(fill(bubble_box, style.error.opacity(0.14 * wash_alpha)));
                let rail = Bounds::new(
                    point(origin.x, origin.y + px(bubble_y + 4.)),
                    size(px(2.), px((bubble_h - 8.).max(0.))),
                );
                window.paint_quad(fill(rail, style.error.opacity(0.75 * wash_alpha)));
            }
            layout.paint_bubble(origin, width, &paint, &style, window, cx);
        });
    }

    fn resolve_appearing_index(&self, a: &Appearing) -> Option<usize> {
        self.core.index_of(&a.key).or_else(|| {
            let nonce = a.nonce.as_ref()?;
            self.core.entries.iter().rposition(|entry| entry.message.nonce.as_ref() == Some(nonce))
        })
    }

    /// `(index, opacity, extra_lift)` for an active appearing row, or `None` once finished.
    fn appearing_state(&self, now: Instant, a: &Appearing) -> Option<(usize, f32, f32)> {
        let t = now.saturating_duration_since(a.start).as_secs_f32() / APPEAR_DURATION.as_secs_f32();
        if t >= 1. {
            return None;
        }
        let index = self.resolve_appearing_index(a)?;
        let lift_eased = APPEAR_EASE.y(t as f64) as f32;
        let opacity_t = (t / 0.72).min(1.);
        let opacity = APPEAR_EASE.y(opacity_t as f64) as f32;
        Some((index, opacity, a.extra_lift * (1. - lift_eased)))
    }

    /// Active appearing rows in index order: `(index, opacity, extra_lift)`.
    pub(super) fn appearing_rows(&self, now: Instant) -> Vec<(usize, f32, f32)> {
        if self.appearing.is_empty() {
            return Vec::new();
        }
        self.appearing.iter().filter_map(|a| self.appearing_state(now, a)).collect()
    }

    /// `(opacity, extra_lift)` if row `index` is currently fading/rising in.
    pub(super) fn appearing_for_row(&self, index: usize, now: Instant) -> Option<(f32, f32)> {
        if self.appearing.is_empty() {
            return None;
        }
        self.appearing
            .iter()
            .find_map(|a| self.appearing_state(now, a).filter(|(i, ..)| *i == index).map(|(_, opacity, lift)| (opacity, lift)))
    }

    /// Before a frame: mark active appearing rows as overlaid so they paint with opacity in the
    /// appear overlay pass, and clear finished ones.
    fn prepare_appear(&mut self, now: Instant, window: &mut Window) {
        if self.appearing.is_empty() {
            return;
        }
        let mut kept = Vec::with_capacity(self.appearing.len());
        for mut a in std::mem::take(&mut self.appearing) {
            let index = self.resolve_appearing_index(&a);
            let running = now.saturating_duration_since(a.start) < APPEAR_DURATION && index.is_some();
            if let Some(index) = index {
                if let Some(layout) = self.core.entries[index].layout.as_ref() {
                    layout.overlaid.set(running);
                }
                if running {
                    // Follow optimistic-bubble → stored-echo key transition seamlessly.
                    a.key = self.core.entries[index].key.clone();
                    kept.push(a);
                }
            }
        }
        self.appearing = kept;
        if !self.appearing.is_empty() {
            window.request_animation_frame();
        }
    }

    /// Paints one appearing row's bubble inside its opacity wrapper (clipped to the viewport).
    pub(super) fn paint_appearing_row(&mut self, index: usize, extra_lift: f32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(style) = self.style.clone() else { return };
        let Some(entry) = self.core.entries.get(index) else { return };
        let Some(layout) = entry.layout.clone() else { return };
        if !layout.overlaid.get() {
            return;
        }
        let scale = style.scale;
        let device = (self.core.top(index) * scale as f64).round() - (self.drawn.position * scale as f64).round();
        let origin = point(self.bounds.left(), self.bounds.top() + px(device as f32 / scale + self.drawn.slide + extra_lift));
        let hover = self.hover.filter(|(row, _)| *row == index);
        let can_delete_others = self.source.can_delete_others(cx);
        let slots_filled = cx.try_global::<crate::media::ChatSlots>().is_some_and(|slots| slots.attachments.is_some());
        let avatars = cx.try_global::<decibell_model::Model>().map(|model| model.live.presence.avatars.clone());
        let image_cache = avatars.as_ref().map(|_| decibell_common::shared_image_cache(cx));
        let load_avatar = |uid: Uid, window: &mut Window, cx: &mut Context<Self>| {
            let (Some(avatars), Some(image_cache)) = (&avatars, &image_cache) else { return None };
            avatars
                .read(cx)
                .image(uid)
                .cloned()
                .and_then(|image| image_cache.update(cx, |cache, cx| cache.load_image(&image, window, cx)).and_then(Result::ok))
        };
        let avatar = if !layout.grouped { load_avatar(layout.sender(), window, cx) } else { None };
        let reply_avatar = layout.reply_author().and_then(|(uid, ..)| load_avatar(uid, window, cx));
        let thread_avatar = layout.thread_preview_author().and_then(|(uid, ..)| load_avatar(uid, window, cx));
        let paint = crate::row::RowPaint {
            hovered: hover.is_some(),
            target: hover.map_or(Target::None, |(_, target)| target),
            highlighted: self.highlighted == Some(entry.message.id) && entry.message.id > 0,
            reply_target: self.reply_target == Some(entry.message.id) && entry.message.id > 0,
            can_delete: entry.facts.can_delete(can_delete_others),
            can_react: self.source.can_add_reactions(cx),
            reactions_anim: None,
            selection: self.selection_in(index),
            copied: self.copied.as_ref().filter(|(key, _)| key == &entry.key).map(|(_, span)| *span),
            message_copied: false,
            code_scroll: &[],
            revealed_spoilers: self.revealed_spoilers_for(&entry.key),
            avatar: avatar.as_ref(),
            reply_avatar: reply_avatar.as_ref(),
            thread_avatar: thread_avatar.as_ref(),
            slots_filled,
        };
        let width = self.width;
        window.with_content_mask(Some(ContentMask { bounds: self.bounds }), |window| layout.paint_bubble(origin, width, &paint, &style, window, cx));
    }

    pub(super) fn mouse_move(&mut self, event: &MouseMoveEvent, hitbox: &Hitbox, window: &mut Window, cx: &mut Context<Self>) {
        match self.drag.clone() {
            Drag::Bar(grab) => {
                let geometry = super::element::BarGeometry::of(self);
                let thumb_top = f32::from(event.position.y - self.bounds.top()) - grab;
                let (min, max) = self.core.scroller.range();
                self.auto_scroll_bottom = false;
                self.core.scroller.jump_to(min + geometry.position_for(thumb_top) as f64 * (max - min));
                cx.notify();
            }
            Drag::Select if event.pressed_button == Some(MouseButton::Left) => {
                self.pointer = event.position;
                if self.extend_selection(event.position, cx) || self.autoscrolling() {
                    cx.notify();
                }
            }
            Drag::Select => self.drag = Drag::None,
            Drag::Link { url, start } if event.pressed_button == Some(MouseButton::Left) => {
                let dx = f32::from(event.position.x - start.x);
                let dy = f32::from(event.position.y - start.y);
                if dx * dx + dy * dy >= 36. {
                    self.drag = Drag::None;
                    self.pressed = None;
                    window.release_pointer();
                    if !window.start_external_url_drag(&url, None) {
                        self.drag = Drag::Select;
                        window.capture_pointer(hitbox.id);
                        self.pointer = event.position;
                        if self.extend_selection(event.position, cx) {
                            cx.notify();
                        }
                    } else {
                        cx.notify();
                    }
                }
            }
            Drag::Link { .. } => {
                self.drag = Drag::None;
                window.release_pointer();
            }
            Drag::None => {
                if self.update_hover(event.position, hitbox.is_hovered(window), cx) {
                    cx.notify();
                }
            }
        }
    }

    fn extend_selection(&mut self, position: Point<Pixels>, cx: &App) -> bool {
        // Past the top or bottom edge the caret is the first / last visible row's nearest.
        let clamped = point(position.x, position.y.clamp(self.bounds.top(), self.bounds.bottom() - px(1.)));
        let (Some((anchor, focus)), Some(caret)) = (self.selection.clone(), self.caret(clamped, cx)) else { return false };
        if caret == focus {
            return false;
        }
        self.selection = Some((anchor, caret));
        true
    }

    fn autoscrolling(&self) -> bool {
        self.drag == Drag::Select && (self.pointer.y < self.bounds.top() || self.pointer.y > self.bounds.bottom())
    }

    /// A drag past an edge scrolls, faster the further out (Chromium's autoscroll).
    fn autoscroll(&mut self, now: Instant) {
        if !self.autoscrolling() {
            return;
        }
        let Some(last) = self.last_frame else { return };
        let out = if self.pointer.y < self.bounds.top() { f32::from(self.pointer.y - self.bounds.top()) } else { f32::from(self.pointer.y - self.bounds.bottom()) };
        // 15 px/s for every px outside, at least 120 px/s, at most two viewports a second.
        let speed = (out.abs() * 15.).clamp(120., 2. * self.core.viewport_height as f32) * out.signum();
        let dt = now.saturating_duration_since(last).as_secs_f32().min(0.05);
        self.auto_scroll_bottom = false;
        self.core.scroller.precise(now, (speed * dt) as f64);
    }

    pub(super) fn after_autoscroll(&mut self, cx: &mut Context<Self>) {
        if self.autoscrolling() {
            let pointer = self.pointer;
            self.extend_selection(pointer, cx);
        }
    }

    pub(super) fn mouse_down(&mut self, event: &MouseDownEvent, hitbox: &Hitbox, window: &mut Window, cx: &mut Context<Self>) {
        if !hitbox.is_hovered(window) {
            return;
        }
        // A press hides a button's tooltip until the pointer leaves the button.
        if let Some(tip) = self.tip.take() {
            if tip.at.is_some() {
                cx.notify();
            }
            self.tip_suppressed = Some((tip.row, tip.target));
        }
        if event.button == MouseButton::Right {
            return self.context_menu(event.position, cx);
        }
        if event.button != MouseButton::Left {
            return;
        }
        if !self.focus.is_focused(window) {
            self.focus.focus(window, cx);
        }
        if self.in_bar(event.position) {
            return self.bar_press(event.position, cx);
        }
        let Some((index, hit)) = self.hit(event.position, cx) else { return };
        let key = self.core.entries[index].key.clone();
        let caret = Caret { key: key.clone(), index, pos: hit.pos };
        self.pressed = Some((key, hit.target));
        let unit = |this: &Self, count: usize| {
            let layout = this.core.entries[index].layout.as_ref()?;
            let (from, to) = layout.unit_at(layout.resolve(hit.pos, false), count);
            Some((Caret { pos: from, ..caret.clone() }, Caret { pos: to, ..caret.clone() }))
        };
        // A press on a button (a hover action, a code block's copy or expand bar) is a click, Shift
        // held or not: Shift+click on the trash deletes without asking even with a caret left in
        // the list, where it would otherwise extend the selection and never click.
        if matches!(hit.target, Target::Spoiler(_)) {
            self.selection = None;
            self.drag = Drag::None;
            cx.notify();
            return;
        }
        let button = matches!(hit.target, Target::Action(_) | Target::CodeCopy(_) | Target::CodeToggle(_) | Target::ThreadCard);
        self.selection = match event.click_count {
            2 => unit(self, 2),
            3 => unit(self, 3),
            _ if event.modifiers.shift && !button => match self.selection.take() {
                Some((anchor, _)) => Some((anchor, caret)),
                None => Some((caret.clone(), caret)),
            },
            _ => Some((caret.clone(), caret)),
        };
        if event.click_count == 1 {
            let drag_url = if !event.modifiers.shift && !event.modifiers.alt
                && let Target::Link(span_idx) = hit.target
            {
                let entry = &self.core.entries[index];
                entry.layout.as_ref().and_then(|layout| {
                    let doc = layout.document()?;
                    let span = doc.spans().get(span_idx as usize)?;
                    if matches!(span.kind, decibell_richtext::SpanKind::Link { invite: true, .. }) {
                        return None;
                    }
                    let raw = doc.text(&entry.message.content, span);
                    decibell_unfurl::links::external_link_target(raw)
                })
            } else {
                None
            };
            self.drag = match drag_url {
                Some(url) => Drag::Link { url, start: event.position },
                None => Drag::Select,
            };
            window.capture_pointer(hitbox.id);
        }
        cx.notify();
    }

    pub(super) fn mouse_up(&mut self, event: &MouseUpEvent, hitbox: &Hitbox, window: &mut Window, cx: &mut Context<Self>) {
        if event.button != MouseButton::Left {
            return;
        }
        if self.drag != Drag::None {
            window.release_pointer();
        }
        self.drag = Drag::None;
        let Some((key, target)) = self.pressed.take() else { return };
        // A click: released on what was pressed, with nothing selected by the way. The
        // collapsed caret stays: a later Shift+click extends from it, as in Chromium.
        let collapsed = self.selection.as_ref().is_none_or(|(anchor, focus)| anchor == focus);
        if !collapsed || !hitbox.is_hovered(window) {
            return;
        }
        let Some((index, hit)) = self.hit(event.position, cx) else { return };
        if self.core.entries[index].key != key || hit.target != target {
            return;
        }
        self.activate(index, target, event, window, cx);
    }

    fn activate(&mut self, index: usize, target: Target, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let entry = &self.core.entries[index];
        let (message, key) = (entry.message.clone(), entry.key.clone());
        let Some(layout) = entry.layout.clone() else { return };
        let server = self.source.server();
        match target {
            Target::Spoiler(group) => {
                let revealed = self.revealed_spoilers.entry(key).or_default();
                if !revealed.contains(&group) {
                    revealed.push(group);
                }
                self.update_hover(event.position, true, cx);
                cx.notify();
            }
            Target::Link(span) => {
                let Some(document) = layout.document() else { return };
                let Some(span) = document.spans().get(span as usize) else { return };
                let url = document.text(&message.content, span).to_string();
                if matches!(span.kind, decibell_richtext::SpanKind::Link { invite: true, .. }) {
                    // An invite opens the join confirmation, never a browser.
                    actions::servers::open_invite_link(&url, cx);
                } else if let Some(target) = decibell_unfurl::links::external_link_target(&url) {
                    // Main's `decibell:shell:openExternal`: http(s) of at most 2048 characters, as
                    // the URL parser writes it; anything else is dropped.
                    cx.emit(ListEvent::OpenLink(target));
                }
            }
            Target::MentionUser(uid) => {
                if uid != 0 {
                    decibell_common::open_profile_at(uid, point(event.position.x + px(8.), event.position.y), server, cx);
                }
            }
            Target::Sender | Target::ReplyName => {
                let uid = match target {
                    Target::Sender => message.sender_uid,
                    _ => layout.reply_author().map_or_else(|| message.reply.as_ref().map_or(0, |reply| reply.sender_uid), |(uid, ..)| uid),
                };
                if uid == 0 {
                    return;
                }
                // `{ x: rect.right + 8, y: rect.top }` of the clicked element (the avatar, the
                // name, the quoted name), as `MessageBubble` / `ReplyPreview` open it.
                let at = self
                    .locate(event.position)
                    .filter(|(row, _, _)| *row == index)
                    .and_then(|(_, x, y)| layout.target_box(target, x, y).map(|b| (x, y, b)))
                    .map(|(x, y, b)| point(event.position.x - px(x) + px(b[0] + b[2] + 8.), event.position.y - px(y) + px(b[1])))
                    .unwrap_or(point(event.position.x + px(8.), event.position.y));
                decibell_common::open_profile_at(uid, at, server, cx);
            }
            Target::ReplyLine => {
                if let Some(reply) = &message.reply {
                    self.jump_to_message(reply.id, cx);
                }
            }
            Target::Action(RowAction::QuickReact(slot)) => {
                let emoji = self.quick_react_emojis[(slot as usize).min(2)].clone();
                if message.is_stored() {
                    self.source.toggle_reaction(message.id, emoji, cx);
                }
            }
            Target::Action(RowAction::React) => {
                if message.is_stored() {
                    let anchor = self.tip_anchor(index, Target::Action(RowAction::React), cx).unwrap_or_else(|| {
                        Bounds::new(event.position, gpui::size(px(28.), px(28.)))
                    });
                    self.open_reaction_picker(message.id, anchor, window, cx);
                }
            }
            Target::AddReaction => {
                if message.is_stored() {
                    let anchor = self.tip_anchor(index, Target::AddReaction, cx).unwrap_or_else(|| {
                        Bounds::new(event.position, gpui::size(px(30.), px(26.)))
                    });
                    self.open_reaction_picker(message.id, anchor, window, cx);
                }
            }
            Target::Reaction(i) => {
                if message.is_stored()
                    && let Some(r) = message.reactions.get(i as usize)
                    && (r.me || self.source.can_add_reactions(cx))
                {
                    self.source.toggle_reaction(message.id, r.emoji.clone(), cx);
                }
            }
            Target::Action(RowAction::Copy) => {
                if message.decrypt_error.is_none() && !message.content.is_empty() {
                    self.copy_message(key, message.content.to_string(), cx);
                }
            }
            Target::Action(RowAction::Reply) => cx.emit(ListEvent::Reply(message.id)),
            Target::ThreadCard => {
                if let Some(ts) = &message.thread {
                    cx.emit(ListEvent::OpenThread(ts.id.clone()));
                }
            }
            Target::Action(RowAction::Edit) => self.start_edit(message.id, cx),
            Target::Action(RowAction::Delete) => cx.emit(ListEvent::Delete { id: message.id, skip_confirm: event.modifiers.shift }),
            Target::CodeCopy(span) => {
                if let Some(document) = layout.document()
                    && let Some(code) = document.spans().get(span as usize)
                {
                    self.copy(document.text(&message.content, code).to_string(), cx);
                    self.copied = Some((key, span));
                    self.copied_task = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(COPIED).await;
                        let _ = this.update(cx, |this, cx| {
                            this.copied = None;
                            cx.notify();
                        });
                    }));
                    cx.notify();
                }
            }
            Target::CodeToggle(span) => {
                // The `n`-th code block of the row.
                if let Some(nth) = layout.codes.iter().position(|code| code.span == span) {
                    let entry = &mut self.core.entries[index];
                    entry.expanded ^= 1 << nth.min(63);
                    let was_exact = entry.invalidate();
                    self.code_scroll.retain(|(row, at, ..)| !(row == &key && *at == span));
                    if was_exact {
                        self.core.inexact += 1;
                    }
                    cx.notify();
                }
            }
            Target::Media => cx.emit(ListEvent::OpenMedia(message.id)),
            Target::Emoji(span) => {
                // A second click on the same emoji closes it (`prev.anchor === anchor ? null`).
                if self.emoji_popover.as_ref().is_some_and(|open| open.key == key && open.span == span) {
                    self.close_emoji_popover(cx);
                    return;
                }
                let (Some(document), Some([bx, by, bw, bh]), Some(row_y)) =
                    (layout.document(), layout.rich().and_then(|rich| rich.emoji_box(span)), self.row_y_at(index))
                else {
                    return;
                };
                let Some(span_ref) = document.spans().get(span as usize) else { return };
                let emoji = document.text(&message.content, span_ref).to_string();
                let [body_x, body_y, ..] = layout.body_bounds();
                let anchor = Bounds::new(
                    point(self.bounds.left() + px(body_x + bx), self.bounds.top() + px(row_y + body_y + by)),
                    gpui::size(px(bw), px(bh)),
                );
                let title: SharedString = match decibell_richtext::emoji::shortcode_of(&emoji) {
                    Some(id) => format!(":{id}:").into(),
                    None => emoji.clone().into(),
                };
                let asset = decibell_richtext::emoji::twemoji_asset(&emoji);
                // Before anything handles the key: whatever is focused may take Escape itself
                // (the list clears its caret, the composer its reply), as the renderer's document
                // listener sees it all the same.
                let list = cx.entity().downgrade();
                let escape = cx.intercept_keystrokes(move |event, _, cx| {
                    if event.keystroke.key == "escape" {
                        let list = list.clone();
                        cx.defer(move |cx| {
                            let _ = list.update(cx, |list, cx| list.close_emoji_popover(cx));
                        });
                    }
                });
                self.emoji_popover_opens += 1;
                self.emoji_popover =
                    Some(EmojiPopover { key, span, emoji: emoji.into(), title, asset, anchor, position: self.drawn.position, _escape: escape });
                cx.notify();
            }
            _ => {}
        }
    }

    /// Whether an inline message popover or context menu is currently open over the list.
    pub fn has_open_popover(&self) -> bool {
        self.emoji_popover.is_some()
            || self.message_menu.is_some()
            || self.reaction_menu.is_some()
            || self.reaction_picker.is_some()
            || self.reactions_modal.is_some()
    }

    pub(super) fn quick_react_emojis(&self) -> &[SharedString; 3] {
        &self.quick_react_emojis
    }

    /// Compute active quick-react hover pop state for `paint_actions`.
    pub(super) fn build_hover_reaction_frame(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &App,
    ) -> (Vec<(u16, ReactionPillAnim)>, Vec<ExitingReactionGhost>, [Option<decibell_richtext::EmojiAsset>; 3], [(f32, f32); 3]) {
        let mut pop = [(1.0_f32, 0.0_f32); 3];
        if let Some((ref key, slot, started)) = self.hover_quick_react
            && let Some(entry) = self.core.entries.get(index)
            && &entry.key == key
        {
            let i = (slot as usize).min(2);
            if cx.reduce_motion() {
                pop[i] = (1.18, -1.5);
            } else {
                let elapsed = cx.background_executor().now().saturating_duration_since(started).as_secs_f32() * 1000.;
                if elapsed < QUICK_REACT_POP_MS {
                    let t = (elapsed / QUICK_REACT_POP_MS).clamp(0., 1.);
                    let eased = REACTION_SPRING.y(t as f64) as f32;
                    pop[i] = (1. + 0.24 * eased, -1.5 * eased);
                    window.request_animation_frame();
                } else {
                    pop[i] = (1.24, -1.5);
                }
            }
        }
        (Vec::new(), Vec::new(), self.quick_react_assets, pop)
    }

    /// Prunes expired exiting reaction pills and returns active `(index, opacity)` pairs to paint
    /// inside GPUI opacity wrappers so Twemoji PNGs, text, and quads fade uniformly.
    pub(super) fn exiting_reaction_ghosts(&mut self, now: Instant, window: &mut Window) -> Vec<(usize, f32)> {
        if self.exiting_reactions.is_empty() {
            return Vec::new();
        }
        self.exiting_reactions.retain(|g| now.saturating_duration_since(g.start).as_secs_f32() * 1000. < REACTION_EXIT_MS);
        if self.exiting_reactions.is_empty() {
            return Vec::new();
        }
        window.request_animation_frame();
        self.exiting_reactions
            .iter()
            .enumerate()
            .filter_map(|(i, g)| {
                let t = (now.saturating_duration_since(g.start).as_secs_f32() * 1000. / REACTION_EXIT_MS).clamp(0., 1.);
                let opacity = (1. - motion::EASE_OUT.y(t as f64) as f32).clamp(0., 1.);
                (opacity > 0.005).then_some((i, opacity))
            })
            .collect()
    }

    /// Paints one exiting reaction pill anchored to its row's current gliding position.
    pub(super) fn paint_exiting_reaction(&mut self, ghost_idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(style) = self.style.clone() else { return };
        let Some(g) = self.exiting_reactions.get(ghost_idx) else { return };
        let Some(row_idx) = self.core.index_of(&g.key) else { return };
        let now = cx.background_executor().now();
        let t = (now.saturating_duration_since(g.start).as_secs_f32() * 1000. / REACTION_EXIT_MS).clamp(0., 1.);
        let ghost = ExitingReactionGhost {
            emoji: g.emoji.clone(),
            asset: g.asset,
            count_layout: g.count_layout.clone(),
            fallback_emoji_layout: g.fallback_emoji_layout.clone(),
            was_me: g.was_me,
            bounds: g.bounds,
            progress: motion::EASE_OUT.y(t as f64) as f32,
        };
        let bubble_y = g.bubble_y;
        let origin = self.row_origin(row_idx, self.bounds, style.scale);
        let clip = self.bounds;
        window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
            RowLayout::paint_exiting_reaction_pill(origin, bubble_y, &ghost, &style, window, cx);
        });
    }

    /// Compute active reaction pill animations for row `index`.
    /// Returns `None` when idle (zero heap allocations on normal frames!).
    pub(super) fn build_row_reaction_frame(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &App,
    ) -> Option<(Vec<(u16, ReactionPillAnim)>, Vec<ExitingReactionGhost>, [Option<decibell_richtext::EmojiAsset>; 3], [(f32, f32); 3])> {
        if self.pill_anims.is_empty() {
            return None;
        }
        let now = cx.background_executor().now();
        let entry = self.core.entries.get(index)?;
        let key = &entry.key;
        let layout = entry.layout.as_ref()?;
        let max_pill_ms = REACTION_POP_MS.max(REACTION_ROLL_MS).max(REACTION_BOOP_MS).max(REACTION_RIPPLE_MS).max(REACTION_COLOR_MS);

        // Prune completed animations lazily.
        self.pill_anims.retain(|_, a| now.saturating_duration_since(a.start).as_secs_f32() * 1000. < max_pill_ms);

        let mut pills: Vec<(u16, ReactionPillAnim)> = Vec::new();
        for (pi, pill) in layout.reactions_layout.iter().enumerate() {
            let Some(anim) = self.pill_anims.get(&(key.clone(), pill.emoji.clone())) else { continue };
            let ms = now.saturating_duration_since(anim.start).as_secs_f32() * 1000.;
            match &anim.kind {
                PillAnimKind::PopIn { me } => {
                    if ms < REACTION_POP_MS || (*me && ms < REACTION_RIPPLE_MS) {
                        let pt = (ms / REACTION_POP_MS).clamp(0., 1.);
                        let spring = REACTION_SPRING.y(pt as f64) as f32;
                        let ease_out = motion::EASE_OUT.y(pt as f64) as f32;
                        let ripple_t = if *me { (ms / REACTION_RIPPLE_MS).clamp(0., 1.) } else { 0. };
                        pills.push((
                            pi as u16,
                            ReactionPillAnim {
                                pop_t: pt,
                                pill_scale: 0.55 + 0.45 * spring,
                                pill_opacity: ease_out,
                                pill_offset_y: 4. * (1. - ease_out),
                                emoji_scale: 0.8 + 0.2 * spring,
                                color_from_me: *me,
                                color_mix_t: 1.,
                                ripple_t,
                                count_roll: None,
                            },
                        ));
                    }
                }
                PillAnimKind::CountRoll { from_count, to_count, from_layout, from_me, to_me } => {
                    let dir = if to_count >= from_count { 1.0_f32 } else { -1.0_f32 };
                    let rt = (ms / REACTION_ROLL_MS).clamp(0., 1.);
                    let bt = (ms / REACTION_BOOP_MS).clamp(0., 1.);
                    // Smooth emoji boop curve: 1.0 → 1.32 → 0.94 → 1.0
                    let emoji_scale = if bt < 0.38 {
                        let u = bt / 0.38;
                        1. + 0.32 * motion::EASE_OUT.y(u as f64) as f32
                    } else if bt < 0.72 {
                        let u = (bt - 0.38) / 0.34;
                        1.32 - 0.38 * motion::EASE_IN_OUT.y(u as f64) as f32
                    } else {
                        let u = (bt - 0.72) / 0.28;
                        0.94 + 0.06 * motion::EASE_OUT.y(u as f64) as f32
                    };
                    let color_mix_t = motion::EASE_OUT.y((ms / REACTION_COLOR_MS).clamp(0., 1.) as f64) as f32;
                    let ripple_t = if *to_me && !*from_me { (ms / REACTION_RIPPLE_MS).clamp(0., 1.) } else { 0. };
                    let count_roll = (rt < 1.).then(|| (motion::EASE_OUT.y(rt as f64) as f32, dir, from_layout.clone()));
                    pills.push((
                        pi as u16,
                        ReactionPillAnim {
                            pop_t: 1.,
                            pill_scale: 1.,
                            pill_opacity: 1.,
                            pill_offset_y: 0.,
                            emoji_scale,
                            color_from_me: *from_me,
                            color_mix_t,
                            ripple_t,
                            count_roll,
                        },
                    ));
                }
            }
        }

        if pills.is_empty() {
            return None;
        }
        window.request_animation_frame();
        Some((pills, Vec::new(), self.quick_react_assets, [(1., 0.); 3]))
    }

    pub(super) fn open_reaction_picker(&mut self, message_id: i64, anchor_bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(builder) = cx.try_global::<crate::media::ChatSlots>().and_then(|s| s.emoji_picker.clone()) else {
            return;
        };
        self.message_menu = None;
        self.reaction_menu = None;
        self.emoji_popover = None;
        let anchor = Rc::new(Cell::new(anchor_bounds));
        let list_pick = cx.entity().downgrade();
        let on_pick: Rc<dyn Fn(SharedString, &mut Window, &mut App)> = Rc::new(move |emoji, _, cx| {
            let _ = list_pick.update(cx, |list, cx| {
                list.source.toggle_reaction(message_id, emoji, cx);
                list.reaction_picker = None;
                cx.notify();
            });
        });
        let list_close = cx.entity().downgrade();
        let on_close: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new(move |_, cx| {
            let _ = list_close.update(cx, |list, cx| {
                if list.reaction_picker.take().is_some() {
                    cx.notify();
                }
            });
        });
        let view = builder(on_pick, on_close, anchor.clone(), window, cx);
        let list_esc = cx.entity().downgrade();
        let escape = cx.intercept_keystrokes(move |event, _, cx| {
            if event.keystroke.key == "escape" {
                let _ = list_esc.update(cx, |list, cx| {
                    if list.reaction_picker.take().is_some() {
                        cx.notify();
                    }
                });
            }
        });
        self.reaction_picker = Some(ReactionPickerOverlay { message_id, anchor, view, position: self.drawn.position, _escape: escape });
        cx.notify();
    }

    pub(super) fn open_reactions_modal(&mut self, message_id: i64, initial_emoji: SharedString, cx: &mut Context<Self>) {
        if !self.source.can_view_reaction_users() || message_id <= 0 {
            return;
        }
        self.message_menu = None;
        self.reaction_menu = None;
        self.reaction_picker = None;
        let source = self.source.clone();
        let slice = self.slice.clone();
        let modal = cx.new(|cx| ReactionsModal::new(source, slice, message_id, initial_emoji, cx));
        let sub = cx.subscribe(&modal, |this, _, _: &DismissEvent, cx| {
            this.reactions_modal = None;
            cx.notify();
        });
        self.reactions_modal = Some((modal, sub));
        cx.notify();
    }

    /// Closes the emoji info popover (a press outside it, Escape, a scroll).
    pub fn close_emoji_popover(&mut self, cx: &mut Context<Self>) {
        if self.emoji_popover.take().is_some() {
            cx.notify();
        }
    }

    /// Popovers opened so far.
    pub fn emoji_popover_opens(&self) -> u32 {
        self.emoji_popover_opens
    }

    /// The emoji whose info popover is open: (its message, the emoji, what the popover names it).
    pub fn emoji_popover(&self) -> Option<(i64, SharedString, SharedString)> {
        let open = self.emoji_popover.as_ref()?;
        let index = self.core.index_of(&open.key)?;
        Some((self.core.entries[index].message.id, open.emoji.clone(), open.title.clone()))
    }

    /// The text of row `id`'s time as drawn.
    pub fn time_text(&self, id: i64) -> Option<String> {
        let index = self.core.index_of_id(id)?;
        self.core.entries[index].layout.as_ref()?.time_text().map(str::to_string)
    }

    /// The window position of the middle of the `n`-th Twemoji drawn in row `id`'s body, for
    /// pointer-driven tests.
    pub fn emoji_point(&self, id: i64, n: usize) -> Option<Point<Pixels>> {
        let index = self.core.index_of_id(id)?;
        let layout = self.core.entries[index].layout.as_ref()?;
        let rich = layout.rich()?;
        let document = layout.document()?;
        let span = document
            .spans()
            .iter()
            .enumerate()
            .filter(|(_, span)| matches!(span.kind, decibell_richtext::SpanKind::Emoji { .. }))
            .filter_map(|(at, _)| rich.emoji_box(at as u32).map(|b| (at, b)))
            .nth(n)?;
        let [x, y, w, h] = span.1;
        let [body_x, body_y, ..] = layout.body_bounds();
        let row_y = self.row_screen_y(id)?;
        Some(point(self.bounds.left() + px(body_x + x + w / 2.), self.bounds.top() + px(row_y + body_y + y + h / 2.)))
    }

    /// A right click: the sender's user menu on the name or the avatar (`MessageBubble`'s
    /// `handleSenderContextMenu`); the renderer has no other menu on a message (the browser's own
    /// is suppressed), so elsewhere nothing happens.
    fn copy_message(&mut self, key: RowKey, content: String, cx: &mut Context<Self>) {
        self.copy(content, cx);
        self.copied_message = Some(key);
        self.copied_message_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED).await;
            let _ = this.update(cx, |this, cx| {
                this.copied_message = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn context_menu(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some((index, hit)) = self.hit(position, cx) else { return };
        let entry = &self.core.entries[index];
        if hit.target == Target::Sender && entry.message.sender_uid != 0 {
            if self.message_menu.take().is_some() || self.reaction_menu.take().is_some() {
                cx.notify();
            }
            decibell_common::open_user_menu(entry.message.sender_uid, position, self.source.server(), cx);
            return;
        }
        if let Target::Reaction(i) = hit.target
            && entry.message.is_stored()
            && let Some(r) = entry.message.reactions.get(i as usize)
        {
            self.emoji_popover = None;
            self.message_menu = None;
            self.reaction_picker = None;
            self.reaction_menu = Some(ReactionMenu {
                at: position,
                id: entry.message.id,
                emoji: r.emoji.clone(),
                me: r.me,
                can_add: self.source.can_add_reactions(cx),
                can_view: self.source.can_view_reaction_users(),
                can_manage: self.source.can_manage_reactions(cx),
            });
            cx.notify();
            return;
        }
        let Some((_, _, y)) = self.locate(position).filter(|(row, ..)| *row == index) else { return };
        let Some(layout) = entry.layout.as_ref() else { return };
        if y < layout.bubble_top() || layout.is_card() || self.editing == Some(entry.message.id) {
            return;
        }
        let content = layout.can_copy().then(|| entry.message.content.clone());
        let can_reply = entry.facts.can_reply;
        let thread_id = entry.message.thread.as_ref().map(|t| t.id.clone());
        let can_mark_unread = self.source.can_mark_unread() && entry.message.id > 0 && !entry.message.pending;
        let can_edit = entry.facts.can_edit;
        let can_delete = self.can_delete(index, cx);
        let can_react = self.source.can_add_reactions(cx) && entry.message.is_stored() && !entry.message.is_thread_announcement();
        let has_reactions = !entry.message.reactions.is_empty();
        let can_view_reactions = has_reactions && self.source.can_view_reaction_users();
        let can_manage_reactions = has_reactions && self.source.can_manage_reactions(cx);
        if content.is_none()
            && !can_reply
            && thread_id.is_none()
            && !can_mark_unread
            && !can_edit
            && !can_delete
            && !can_react
            && !can_view_reactions
            && !can_manage_reactions
        {
            return;
        }
        self.emoji_popover = None;
        self.reaction_menu = None;
        self.message_menu = Some(MessageMenu {
            at: position,
            key: entry.key.clone(),
            id: entry.message.id,
            content,
            can_reply,
            thread_id,
            can_mark_unread,
            can_edit,
            can_delete,
            can_react,
            can_view_reactions,
            can_manage_reactions,
            has_reactions,
        });
        cx.notify();
    }

    pub(super) fn scroll_wheel(&mut self, event: &ScrollEvent, hitbox: &Hitbox, window: &mut Window, cx: &mut Context<Self>) {
        if !hitbox.should_handle_scroll(window) {
            return;
        }
        let now = Self::now(cx);
        let (delta_x, delta, precise) = match event.delta {
            ScrollDelta::Lines(lines) => (ScrollAnimator::lines_to_px(lines.x), ScrollAnimator::lines_to_px(lines.y), false),
            ScrollDelta::Pixels(pixels) => (-(f32::from(pixels.x) as f64), -(f32::from(pixels.y) as f64), true),
        };
        // A code block under the pointer scrolls first; at its end the wheel chains to the list
        // (the renderer leaves `overscroll-behavior` at auto for exactly that).
        if self.scroll_code(event.position, delta_x as f32, delta as f32, event.modifiers.shift, cx) {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if delta == 0. || !self.core.scroller.can_scroll(delta) {
            return;
        }
        self.auto_scroll_bottom = false;
        self.last_input = Some(now);
        if precise {
            self.core.scroller.precise(now, delta);
        } else {
            self.core.scroller.input(now, delta, ScrollKind::Wheel);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn scroll_code(&mut self, position: Point<Pixels>, dx: f32, dy: f32, shift: bool, cx: &App) -> bool {
        let Some((index, hit)) = self.hit(position, cx) else { return false };
        let Target::CodeBody(span) = hit.target else { return false };
        let entry = &self.core.entries[index];
        let Some(code) = entry.layout.as_ref().and_then(|layout| layout.codes.iter().find(|code| code.span == span)) else { return false };
        let (range_x, range_y) = code.scroll_range();
        // Shift turns the wheel sideways, as in Chromium.
        let (dx, dy) = if shift { (dy, 0.) } else { (dx, dy) };
        let key = entry.key.clone();
        let at = self.code_scroll.iter().position(|(row, s, ..)| row == &key && *s == span);
        let (x, y) = at.map_or((0., 0.), |at| (self.code_scroll[at].2, self.code_scroll[at].3));
        let (new_x, new_y) = ((x + dx).clamp(0., range_x), (y + dy).clamp(0., range_y));
        if new_x == x && new_y == y {
            return false;
        }
        match at {
            Some(at) => self.code_scroll[at] = (key, span, new_x, new_y),
            None => self.code_scroll.push((key, span, new_x, new_y)),
        }
        true
    }

    fn bar_press(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let geometry = super::element::BarGeometry::of(self);
        let y = f32::from(position.y - self.bounds.top());
        let now = Self::now(cx);
        let page = ScrollAnimator::page_step(self.core.viewport_height);
        self.auto_scroll_bottom = false;
        if y >= geometry.thumb_top && y < geometry.thumb_top + geometry.thumb_len {
            self.drag = Drag::Bar(y - geometry.thumb_top);
        } else {
            // The arrows step a line, the track a page, animated like a key.
            let delta = if y < geometry.track_top {
                -LINE_STEP_PX
            } else if y >= geometry.track_top + geometry.track_len {
                LINE_STEP_PX
            } else if y < geometry.thumb_top {
                -page
            } else {
                page
            };
            self.core.scroller.input(now, delta, ScrollKind::Key);
        }
        cx.notify();
    }

    // ── Keys, copy ─────────────────────────────────────────────────────────────────────────────

    /// The list's keys (docs/wheel-scroll.md §4): ArrowDown, PageUp / PageDown, Home / End
    /// scroll; ArrowUp and Space are the composer's. Ctrl+C copies the selection.
    pub(super) fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        if (modifiers.control || modifiers.platform) && keystroke.key == "c" {
            if let Some(text) = self.selected_text(cx).filter(|text| !text.is_empty()) {
                self.copy(text, cx);
                cx.stop_propagation();
            }
            return;
        }
        if keystroke.key == "escape" {
            if self.editing.is_some() {
                self.cancel_edit(cx);
                cx.stop_propagation();
            } else if self.selection.take().is_some() {
                cx.notify();
                cx.stop_propagation();
            }
            return;
        }
        if modifiers.control || modifiers.alt || modifiers.platform {
            return;
        }
        let page = ScrollAnimator::page_step(self.core.viewport_height);
        let target = self.core.scroller.target();
        let (min, max) = self.core.scroller.range();
        let delta = match (keystroke.key.as_str(), modifiers.shift) {
            ("down", false) => LINE_STEP_PX,
            ("pagedown", _) => page,
            ("pageup", _) => -page,
            ("home", false) => min - target,
            ("end", false) => max - target,
            _ => return,
        };
        let now = Self::now(cx);
        self.auto_scroll_bottom = false;
        self.last_input = Some(now);
        self.core.scroller.input(now, delta, ScrollKind::Key);
        cx.stop_propagation();
        cx.notify();
    }

    /// The selection's share of row `index`, as the row paints it.
    pub(super) fn selection_in(&self, index: usize) -> Option<(RowPos, RowPos)> {
        let (anchor, focus) = self.selection.as_ref()?;
        let (from, to) = if (anchor.index, anchor.pos) <= (focus.index, focus.pos) { (anchor, focus) } else { (focus, anchor) };
        if index < from.index || index > to.index || (from.index == to.index && from.pos == to.pos) {
            return None;
        }
        let layout = self.core.entries[index].layout.as_ref()?;
        let start = layout.resolve(if index == from.index { from.pos } else { RowPos::START }, false);
        let end = layout.resolve(if index == to.index { to.pos } else { RowPos::END }, true);
        (start < end).then_some((start, end))
    }

    /// What Ctrl+C puts on the clipboard: what the Electron client's copy of the same selection
    /// gives, a row after the other (`RowLayout::copy_text`).
    pub fn selected_text(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let (anchor, focus) = self.selection.clone()?;
        let (from, to) = if (anchor.index, anchor.pos) <= (focus.index, focus.pos) { (anchor, focus) } else { (focus, anchor) };
        let mut out = crate::row::CopyText::default();
        for index in from.index..=to.index.min(self.core.len().saturating_sub(1)) {
            // A row scrolled far away has no layout any more: its text comes from the model.
            let dropped = self.core.entries[index].layout.is_none();
            if dropped {
                self.build_row(index, cx);
            }
            if let Some(layout) = self.core.entries[index].layout.clone() {
                let start = layout.resolve(if index == from.index { from.pos } else { RowPos::START }, false);
                let end = layout.resolve(if index == to.index { to.pos } else { RowPos::END }, true);
                if start < end {
                    layout.copy_text(start, end, &mut out);
                }
            }
            if dropped {
                self.core.entries[index].layout = None;
            }
        }
        Some(out.finish())
    }

    /// Selects from `from` to `to` (row ids with a caret each): the self-tests' way in.
    pub fn select(&mut self, from: (i64, RowPos), to: (i64, RowPos), cx: &mut Context<Self>) {
        let caret = |this: &Self, (id, pos): (i64, RowPos)| {
            let index = this.core.index_of_id(id)?;
            Some(Caret { key: this.core.entries[index].key.clone(), index, pos })
        };
        self.selection = caret(self, from).zip(caret(self, to));
        cx.notify();
    }

    pub fn has_selection(&self) -> bool {
        self.selection.as_ref().is_some_and(|(anchor, focus)| anchor != focus)
    }

    // ── Editing ────────────────────────────────────────────────────────────────────────────────

    pub fn start_edit(&mut self, id: i64, cx: &mut Context<Self>) {
        self.set_editing(Some(id), cx);
    }

    pub fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        self.set_editing(None, cx);
    }

    /// Saves an edit (the editor slot's `submit`). An empty (trimmed) edit ends edit mode and
    /// triggers the delete action ([`ListEvent::Delete`], with confirmation). Otherwise edit mode
    /// ends once the edit went out; one that can't go out keeps it, the editor showing why
    /// (audit 2, A-9): the returned task says which. `None`: nothing to send, edit mode ended.
    pub fn submit_edit(&mut self, text: &str, cx: &mut Context<Self>) -> Option<crate::EditSent> {
        let id = self.editing?;
        let text = text.trim();
        if text.is_empty() {
            self.set_editing(None, cx);
            cx.emit(ListEvent::Delete { id, skip_confirm: false });
            return None;
        }
        let Some(sent) = self.source.clone().edit(id, text, cx) else {
            self.set_editing(None, cx);
            return None;
        };
        Some(cx.spawn(async move |this, cx| {
            let result = sent.await;
            if result.is_ok() {
                let _ = this.update(cx, |list, cx| {
                    if list.editing == Some(id) {
                        list.set_editing(None, cx);
                    }
                });
            }
            result
        }))
    }

    fn set_editing(&mut self, id: Option<i64>, cx: &mut Context<Self>) {
        if self.editing == id {
            return;
        }
        for changed in [self.editing, id].into_iter().flatten() {
            if let Some(index) = self.core.index_of_id(changed)
                && self.core.entries[index].invalidate()
            {
                self.core.inexact += 1;
            }
        }
        self.editing = id;
        cx.notify();
    }

    pub fn editing(&self) -> Option<i64> {
        self.editing
    }

    fn pill(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        // `animate-[fadeUp_0.18s_ease_both]` as it appears (each time: the element state goes
        // with the pill).
        let t = motion::transition_from(window, cx, "jump-pill-in", 0., 1., PILL_IN);
        let theme = cx.theme();
        // ChatPanel's pill: the accent button idiom with the float shadow, `bottom-3 right-4`.
        div()
            .id("jump-to-present")
            .absolute()
            .bottom(px(12. - PILL_LIFT_PX * (1. - t)))
            .right_4()
            .opacity(t)
            .flex()
            .items_center()
            .gap_1p5()
            .px_4()
            .py_2()
            .rounded(theme.radius_sm)
            .bg(theme.color_accent)
            .hover(|style| style.bg(theme.color_accent_hover))
            .shadow(theme.shadow_float.clone())
            .cursor_pointer()
            .occlude()
            .child(Label::new("Jump to present").font(FontRole::Sans).size(13.).weight(600.).color(theme.color_on_accent).nowrap())
            .child(Icon::new(IconName::ChatJumpPresent).size(px(14.)).color(theme.color_on_accent))
            .on_click(cx.listener(|this, _, _, cx| this.jump_to_present(cx)))
    }
}

/// The registered row slots (each is told which rows are near the viewport).
fn near_providers(cx: &mut App) -> Vec<Rc<dyn crate::media::RowSlot>> {
    let registry = slots(cx);
    [registry.attachments.clone(), registry.inflight.clone(), registry.embeds.clone()].into_iter().flatten().collect()
}

fn chrono_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs() as i64)
}

impl Render for MessageList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.activation.is_none() {
            self.activation = Some(cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.window_activated(cx);
                }
            }));
        }
        let pill = self.pill.then(|| self.pill(window, cx));
        // The tooltip of the button under the pointer, through GPUI's tooltip layer (drawn at the
        // pointer, over everything), as `.tooltip(title_tooltip(…))` shows it on an element.
        let tip = self.tip.as_mut().and_then(|tip| {
            let at = tip.at?;
            let anchor = tip.anchor;
            let view = tip.view.get_or_insert_with(|| title_tooltip(tip.label.clone())(window, cx)).clone();
            Some(canvas(
                move |_, window, _| {
                    window.set_tooltip(AnyTooltip {
                        view,
                        mouse_position: at,
                        anchor_bounds: anchor,
                        check_visible_and_update: std::rc::Rc::new(|_, _, _| true),
                    });
                },
                |_, _, _, _| {},
            ))
        });
        // The emoji info popover; any scroll since it opened closes it.
        if self.emoji_popover.as_ref().is_some_and(|open| open.position != self.drawn.position || self.core.index_of(&open.key).is_none()) {
            self.emoji_popover = None;
        }
        let emoji_popover = self.emoji_popover.as_ref().map(|open| {
            let theme = cx.theme();
            let list = cx.entity().downgrade();
            let anchor = open.anchor;
            let asset = open.asset;
            let emoji = open.emoji.clone();
            // `Twemoji emoji={…} size={36}` (the characters when no drawing exists).
            let glyph = match asset {
                Some(asset) => canvas(|_, _, _| {}, move |bounds, _, window, cx| {
                    decibell_text::Engine::global(cx).emoji.paint(asset, bounds, window, cx);
                })
                .size(px(36.))
                .flex_none()
                .into_any_element(),
                None => Label::new(emoji).size(36.).line_height(36.).into_any_element(),
            };
            // A press outside it (not on the emoji: that click toggles it) or a wheel anywhere
            // closes it.
            let listeners = canvas(|_, _, _| {}, move |card, _, window, _| {
                let (outside, wheel) = (list.clone(), list.clone());
                window.on_mouse_event(move |event: &MouseDownEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble && !card.contains(&event.position) && !anchor.contains(&event.position) {
                        let _ = outside.update(cx, |list, cx| list.close_emoji_popover(cx));
                    }
                });
                window.on_mouse_event(move |_: &ScrollEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = wheel.update(cx, |list, cx| list.close_emoji_popover(cx));
                    }
                });
            })
            .absolute()
            .inset_0();
            // `min-w-[180px] overflow-hidden rounded-lg border border-border bg-bg-light shadow-float`.
            let card = div()
                .id("emoji-info")
                .occlude()
                .relative()
                .min_w(px(180.))
                .overflow_hidden()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.color_border)
                .bg(theme.color_bg_light)
                .shadow(theme.shadow_float.clone())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .border_b_1()
                        .border_color(theme.color_border_divider)
                        .px_4()
                        .py_3()
                        .child(glyph)
                        .child(Label::new(open.title.clone()).size(13.).weight(500.).color(theme.color_text_primary).nowrap()),
                )
                .child(div().px_4().py_2().child(Label::new("Default").size(11.).color(theme.color_text_muted)))
                .child(listeners);
            decibell_ui::layer(EMOJI_POPOVER_PRIORITY, Placed::new(LayerPlacement::Beside { anchor, gap: px(8.) }).child(card))
        });
        let message_menu = self.message_menu.clone().map(|open| {
            let mut menu = ContextMenu::new("message-menu", open.at)
                .width(px(184.))
                .on_dismiss(cx.listener(|this, _: &DismissEvent, _, cx| {
                    this.message_menu = None;
                    cx.notify();
                }));
            let mut has_safe = false;
            if let Some(content) = open.content {
                let key = open.key.clone();
                menu = menu.entry(MenuItem::new("Copy Message").icon(IconName::ChatCopy).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.copy_message(key.clone(), content.to_string(), cx);
                    },
                )));
                has_safe = true;
            }
            if open.can_reply {
                let id = open.id;
                menu = menu.entry(MenuItem::new("Reply").icon(IconName::ChatReply).on_click(cx.listener(
                    move |_, _: &ClickEvent, _, cx| {
                        cx.emit(ListEvent::Reply(id));
                    },
                )));
                has_safe = true;
            }
            if let Some(tid) = open.thread_id.clone() {
                menu = menu.entry(MenuItem::new("Open Thread").icon(IconName::ChatThread).on_click(cx.listener(
                    move |_, _: &ClickEvent, _, cx| {
                        cx.emit(ListEvent::OpenThread(tid.clone()));
                    },
                )));
                has_safe = true;
            }
            if open.can_mark_unread {
                let id = open.id;
                menu = menu.entry(MenuItem::new("Mark as Unread").on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.source.mark_unread(id, cx);
                    },
                )));
                has_safe = true;
            }
            if open.can_react {
                let id = open.id;
                let anchor_pos = open.at;
                menu = menu.entry(MenuItem::new("Add Reaction").icon(IconName::ChatReact).on_click(cx.listener(
                    move |this, _: &ClickEvent, window, cx| {
                        this.open_reaction_picker(id, Bounds::new(anchor_pos, gpui::size(px(28.), px(28.))), window, cx);
                    },
                )));
                has_safe = true;
            }
            if open.can_view_reactions {
                let id = open.id;
                menu = menu.entry(MenuItem::new("Reactions").on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.open_reactions_modal(id, SharedString::default(), cx);
                    },
                )));
                has_safe = true;
            }
            if open.can_edit {
                let id = open.id;
                menu = menu.entry(MenuItem::new("Edit Message").icon(IconName::ChatEdit).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.start_edit(id, cx);
                    },
                )));
                has_safe = true;
            }
            let _ = open.has_reactions;
            if open.can_manage_reactions || open.can_delete {
                if has_safe {
                    menu = menu.entry(MenuEntry::Separator);
                }
            }
            if open.can_manage_reactions {
                let id = open.id;
                menu = menu.entry(MenuItem::new("Remove All Reactions").danger().on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.source.remove_reaction(id, SharedString::default(), None, cx);
                    },
                )));
            }
            if open.can_delete {
                let id = open.id;
                menu = menu.entry(MenuItem::new("Delete Message").icon(IconName::ChatTrash).danger().on_click(cx.listener(
                    move |_, event: &ClickEvent, _, cx| {
                        cx.emit(ListEvent::Delete { id, skip_confirm: event.modifiers().shift });
                    },
                )));
            }
            menu
        });
        let reaction_menu = self.reaction_menu.clone().map(|open| {
            let mut menu = ContextMenu::new("reaction-menu", open.at)
                .width(px(210.))
                .on_dismiss(cx.listener(|this, _: &DismissEvent, _, cx| {
                    this.reaction_menu = None;
                    cx.notify();
                }));
            let mut has_safe = false;
            if open.can_view {
                let (id, emoji) = (open.id, open.emoji.clone());
                menu = menu.entry(MenuItem::new("View Reactions").on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.open_reactions_modal(id, emoji.clone(), cx);
                    },
                )));
                has_safe = true;
            }
            if open.me {
                let (id, emoji) = (open.id, open.emoji.clone());
                menu = menu.entry(MenuItem::new("Remove Reaction").on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.source.toggle_reaction(id, emoji.clone(), cx);
                    },
                )));
                has_safe = true;
            } else if open.can_add {
                let (id, emoji) = (open.id, open.emoji.clone());
                menu = menu.entry(MenuItem::new("Add Reaction").icon(IconName::ChatReact).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.source.toggle_reaction(id, emoji.clone(), cx);
                    },
                )));
                has_safe = true;
            }
            if open.can_manage {
                if has_safe {
                    menu = menu.entry(MenuEntry::Separator);
                }
                let (id, emoji) = (open.id, open.emoji.clone());
                let clear_one_label: SharedString = format!("Remove All {} Reactions", open.emoji).into();
                menu = menu.entry(MenuItem::new(clear_one_label).danger().on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.source.remove_reaction(id, emoji.clone(), None, cx);
                    },
                )));
                let id_all = open.id;
                menu = menu.entry(MenuItem::new("Remove All Reactions").danger().on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.source.remove_reaction(id_all, SharedString::default(), None, cx);
                    },
                )));
            }
            menu
        });
        if self.reaction_picker.as_ref().is_some_and(|open| open.position != self.drawn.position) {
            self.reaction_picker = None;
        }
        let reaction_picker = self.reaction_picker.as_ref().map(|open| {
            let _ = open.message_id;
            let anchor = open.anchor.get();
            let view = open.view.clone();
            decibell_ui::layer(
                EMOJI_POPOVER_PRIORITY,
                Placed::new(LayerPlacement::Beside { anchor, gap: px(6.) }).child(div().w(px(352.)).h(px(420.)).occlude().child(view)),
            )
        });
        let reactions_modal = self.reactions_modal.as_ref().map(|(modal, _)| modal.clone());
        div()
            .size_full()
            .relative()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .child(ListElement::new(cx.entity()))
            .children(pill)
            .children(tip)
            .children(emoji_popover)
            .children(message_menu)
            .children(reaction_menu)
            .children(reaction_picker)
            .children(reactions_modal)
    }
}

#[cfg(test)]
mod midnight_tests {
    //! "Today" follows the clock past midnight: one timer for the next local midnight, on the
    //! test executor's clock with an injected wall clock.

    use std::rc::Rc;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::time::Duration;

    use decibell_model::chat::MessageSlice;
    use decibell_model::chat::slice::SliceKind;
    use decibell_model::{ServerId, regional};
    use gpui::{App, AppContext as _, Entity, Task, TestAppContext};

    use crate::source::{Jump, ListSource};
    use crate::MessageList;

    struct Source(Entity<MessageSlice>);

    impl ListSource for Source {
        fn slice(&self, _: &mut App) -> Entity<MessageSlice> {
            self.0.clone()
        }
        fn server(&self) -> Option<ServerId> {
            None
        }
        fn load_older(&self, _: &mut App) -> Option<Task<Option<bool>>> {
            None
        }
        fn load_newer(&self, _: &mut App) -> Option<Task<Option<bool>>> {
            None
        }
        fn jump_to_present(&self, _: &mut App) {}
        fn jump_to_message(&self, _: i64, _: &mut App) -> Jump {
            Jump::Refused
        }
        fn jump_landed(&self, _: &mut App) {}
        fn can_delete_others(&self, _: &App) -> bool {
            false
        }
        fn edit(&self, _: i64, _: &str, _: &mut App) -> Option<crate::EditSent> {
            None
        }
        fn delete(&self, _: i64, _: &mut App) {}
    }

    static NOW: AtomicI64 = AtomicI64::new(0);

    fn now() -> i64 {
        NOW.load(Ordering::Relaxed)
    }

    #[gpui::test]
    fn today_moves_on_at_the_next_local_midnight(cx: &mut TestAppContext) {
        // 30 s before a local midnight, in this machine's zone.
        let midnight = regional::next_local_midnight(1_764_000_000).expect("a midnight");
        NOW.store(midnight - 30, Ordering::Relaxed);
        let before = decibell_model::chat::time::local_day(midnight - 30);
        let after = decibell_model::chat::time::local_day(midnight + 1);
        assert_ne!(before, after);
        let slice = cx.new(|_| MessageSlice::new(SliceKind::Dm { peer: 2 }, 1, false));
        let list = cx.new(|cx| MessageList::new(Rc::new(Source(slice)), cx));
        list.update(cx, |list, cx| list.set_clock(now, cx));
        assert_eq!(list.read_with(cx, |list, _| list.today()), before);
        // Not before midnight…
        NOW.store(midnight - 1, Ordering::Relaxed);
        cx.executor().advance_clock(Duration::from_secs(29));
        cx.run_until_parked();
        assert_eq!(list.read_with(cx, |list, _| list.today()), before);
        // …then the stamps' day is the new one, and the timer is armed for the next midnight.
        NOW.store(midnight + 1, Ordering::Relaxed);
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert_eq!(list.read_with(cx, |list, _| list.today()), after);
        let next = regional::next_local_midnight(midnight + 1).expect("the next one");
        NOW.store(next + 1, Ordering::Relaxed);
        cx.executor().advance_clock(Duration::from_secs((next - midnight) as u64 + 1));
        cx.run_until_parked();
        assert_eq!(list.read_with(cx, |list, _| list.today()), decibell_model::chat::time::local_day(next + 1));
    }

    /// The wake test's own wall clock: the tests of this module run side by side.
    static WAKE_NOW: AtomicI64 = AtomicI64::new(0);

    fn wake_now() -> i64 {
        WAKE_NOW.load(Ordering::Relaxed)
    }

    /// Audit 2, B-13: suspended at 22:00, woken at 08:00 the next day. The monotonic clock the
    /// timer runs on stood still meanwhile, so the timer still has two hours to go: without the
    /// wake, "today" stays yesterday (yesterday's messages with a bare time). The wake re-reads the
    /// date and re-arms the timer from the wall clock; a window activation after the date moved
    /// on does the same.
    #[gpui::test]
    fn a_wake_or_an_activation_after_midnight_moves_today_on(cx: &mut TestAppContext) {
        let midnight = regional::next_local_midnight(1_764_000_000).expect("a midnight");
        let evening = midnight - 2 * 3600;
        let morning = midnight + 8 * 3600;
        let (yesterday, today) = (decibell_model::chat::time::local_day(evening), decibell_model::chat::time::local_day(morning));
        WAKE_NOW.store(evening, Ordering::Relaxed);
        let slice = cx.new(|_| MessageSlice::new(SliceKind::Dm { peer: 2 }, 1, false));
        let list = cx.new(|cx| MessageList::new(Rc::new(Source(slice)), cx));
        list.update(cx, |list, cx| list.set_clock(wake_now, cx));
        // Asleep across midnight: the wall clock jumps, the timer's clock doesn't.
        WAKE_NOW.store(morning, Ordering::Relaxed);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(list.read_with(cx, |list, _| list.today()), yesterday, "the old timer alone: still yesterday");
        list.update(cx, |list, cx| list.system_woke(cx));
        assert_eq!(list.read_with(cx, |list, _| list.today()), today);
        // Re-armed from the wall clock: the next midnight comes 16 h of awake time later, not
        // when the old timer's two hours run out.
        let next = regional::next_local_midnight(morning).expect("the next one");
        WAKE_NOW.store(midnight + 2 * 3600 + 5, Ordering::Relaxed);
        cx.executor().advance_clock(Duration::from_secs(2 * 3600 + 5));
        cx.run_until_parked();
        assert_eq!(list.read_with(cx, |list, _| list.today()), today);
        WAKE_NOW.store(next + 1, Ordering::Relaxed);
        cx.executor().advance_clock(Duration::from_secs((next - (midnight + 2 * 3600 + 5)) as u64 + 1));
        cx.run_until_parked();
        assert_eq!(list.read_with(cx, |list, _| list.today()), decibell_model::chat::time::local_day(next + 1));

        // An activation on the same day changes nothing; one after the date moved on follows it.
        let day = list.read_with(cx, |list, _| list.today());
        list.update(cx, |list, cx| list.window_activated(cx));
        assert_eq!(list.read_with(cx, |list, _| list.today()), day);
        let later = regional::next_local_midnight(next + 1).expect("another") + 60;
        WAKE_NOW.store(later, Ordering::Relaxed);
        list.update(cx, |list, cx| list.window_activated(cx));
        assert_eq!(list.read_with(cx, |list, _| list.today()), decibell_model::chat::time::local_day(later));
    }

    /// A source whose edits come back with `outcome` (none: nothing to send).
    struct Editing(Entity<MessageSlice>, std::cell::RefCell<Option<Result<(), gpui::SharedString>>>);

    impl ListSource for Editing {
        fn slice(&self, _: &mut App) -> Entity<MessageSlice> {
            self.0.clone()
        }
        fn server(&self) -> Option<ServerId> {
            None
        }
        fn load_older(&self, _: &mut App) -> Option<Task<Option<bool>>> {
            None
        }
        fn load_newer(&self, _: &mut App) -> Option<Task<Option<bool>>> {
            None
        }
        fn jump_to_present(&self, _: &mut App) {}
        fn jump_to_message(&self, _: i64, _: &mut App) -> Jump {
            Jump::Refused
        }
        fn jump_landed(&self, _: &mut App) {}
        fn can_delete_others(&self, _: &App) -> bool {
            false
        }
        fn edit(&self, _: i64, _: &str, _: &mut App) -> Option<crate::EditSent> {
            self.1.borrow().clone().map(Task::ready)
        }
        fn delete(&self, _: i64, _: &mut App) {}
    }

    /// What an edit's task came back with, once everything ran.
    fn finish(sent: crate::EditSent, cx: &mut TestAppContext) -> Option<Result<(), gpui::SharedString>> {
        let out: Rc<std::cell::RefCell<Option<Result<(), gpui::SharedString>>>> = Rc::default();
        let into = out.clone();
        cx.update(|cx| cx.spawn(async move |_| *into.borrow_mut() = Some(sent.await)).detach());
        cx.run_until_parked();
        out.borrow_mut().take()
    }

    /// Audit 2, A-9: an edit that can't go out keeps edit mode (the editor shows why); one that
    /// went out, or has nothing to send, ends it.
    #[gpui::test]
    fn an_edit_that_cannot_go_out_keeps_edit_mode(cx: &mut TestAppContext) {
        let slice = cx.new(|_| MessageSlice::new(SliceKind::Dm { peer: 2 }, 1, false));
        let source = Rc::new(Editing(slice, std::cell::RefCell::new(Some(Err("Not connected to central server".into())))));
        let list = cx.new(|cx| MessageList::new(source.clone(), cx));
        list.update(cx, |list, cx| list.start_edit(7, cx));
        let sent = list.update(cx, |list, cx| list.submit_edit("new text", cx)).expect("an edit on its way");
        let outcome = finish(sent, cx);
        assert_eq!(outcome, Some(Err("Not connected to central server".into())));
        assert_eq!(list.read_with(cx, |list, _| list.editing()), Some(7), "the editor stays open");
        // Sent this time: edit mode ends.
        *source.1.borrow_mut() = Some(Ok(()));
        let sent = list.update(cx, |list, cx| list.submit_edit("new text", cx)).expect("an edit on its way");
        assert_eq!(finish(sent, cx), Some(Ok(())));
        assert_eq!(list.read_with(cx, |list, _| list.editing()), None);
        // Nothing to send (the text didn't change): ends at once.
        *source.1.borrow_mut() = None;
        list.update(cx, |list, cx| list.start_edit(7, cx));
        assert!(list.update(cx, |list, cx| list.submit_edit("same", cx)).is_none());
        assert_eq!(list.read_with(cx, |list, _| list.editing()), None);
    }

    #[gpui::test]
    fn editing_to_empty_triggers_delete(cx: &mut TestAppContext) {
        let slice = cx.new(|_| MessageSlice::new(SliceKind::Dm { peer: 2 }, 1, false));
        let source = Rc::new(Editing(slice, std::cell::RefCell::new(Some(Ok(())))));
        let list = cx.new(|cx| MessageList::new(source, cx));
        let deleted: Rc<std::cell::RefCell<Vec<(i64, bool)>>> = Rc::default();
        let seen = deleted.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&list, move |_, event: &super::ListEvent, _| {
                if let super::ListEvent::Delete { id, skip_confirm } = *event {
                    seen.borrow_mut().push((id, skip_confirm));
                }
            })
        });
        list.update(cx, |list, cx| list.start_edit(7, cx));
        assert!(list.update(cx, |list, cx| list.submit_edit("   \n\t ", cx)).is_none());
        assert_eq!(list.read_with(cx, |list, _| list.editing()), None);
        assert_eq!(*deleted.borrow(), vec![(7, false)]);
    }
}
