//! Live stream annotation boards (laser pointers, freehand strokes, arrows,
//! highlight boxes, and text callouts) keyed by stream owner UID.
//!
//! Zero idle cost: this store owns no background timers. Views only request
//! animation frames while a stream board has an active laser trail or a
//! non-pinned fading item (`StreamAnnotationBoard::has_animating`).

use std::collections::HashMap;
use std::time::{Duration, Instant};

pub use decibell_core::annotations::{
    AnnotationMsg, MAX_STROKE_POINTS, MAX_TEXT_BYTES, SYNC_CHUNK_COMMUNITY_BYTES,
    SYNC_CHUNK_P2P_BYTES, SYNC_CHUNK_TARGET_BYTES, StrokeKind, SyncSnapshotItem, SyncSnapshotShape,
    pack_sync_snapshots,
};
use gpui::{App, Context, Task};

use super::streams::StreamInfo;
use crate::ids::Uid;

/// Duration a laser pointer sample remains visible in the comet trail.
pub const LASER_TTL: Duration = Duration::from_millis(1200);
/// Safety timeout for a held laser dot if a remote sender disconnects mid-hold.
pub const LASER_HOLD_TIMEOUT: Duration = Duration::from_secs(15);
/// Safety timeout for an unfinished stroke (`finished: false`) if a remote sender
/// disconnects or drops mid-drag — prevents orphaned strokes from pinning vsync forever.
pub const UNFINISHED_STROKE_TIMEOUT: Duration = Duration::from_secs(15);
/// Duration a non-pinned stroke/callout stays at full opacity before fading.
pub const FADE_HOLD: Duration = Duration::from_secs(6);
/// Smooth fade-out duration after `FADE_HOLD`.
pub const FADE_OUT: Duration = Duration::from_secs(1);
/// Hard cap on active items per author per stream (oldest dropped first).
pub const MAX_ITEMS_PER_AUTHOR: usize = 64;
/// Hard cap on total active items per stream board across all authors.
pub const MAX_ITEMS_PER_BOARD: usize = 256;
/// Maximum laser samples retained per author trail.
pub const MAX_LASER_POINTS: usize = 120;
/// Minimum interval between `RequestSync` snapshot replies to the same watcher UID
/// (prevents sync amplification from malicious or buggy watchers).
pub const SYNC_COOLDOWN: Duration = Duration::from_secs(4);
/// Number of selectable swatches in the annotation color palette.
pub const PALETTE_LEN: usize = 5;

/// Deterministic high-contrast default color index for any participant.
pub fn default_color_for_uid(uid: Uid) -> u8 {
    (uid.unsigned_abs() % PALETTE_LEN as u64) as u8
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnnotationTool {
    #[default]
    Laser,
    Pen,
    Arrow,
    Box,
    Text,
}

#[derive(Clone, Debug)]
pub struct LaserTrail {
    pub color: u8,
    pub points: Vec<(f32, f32, Instant)>,
    pub ended_at: Option<Instant>,
}

impl LaserTrail {
    pub fn latest(&self) -> Option<(f32, f32, Instant)> {
        self.points.last().copied()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum AnnotationShape {
    Stroke {
        kind: StrokeKind,
        points: Vec<(f32, f32)>,
    },
    Text {
        u: f32,
        v: f32,
        text: String,
    },
}

#[derive(Clone, Debug)]
pub struct AnnotationItem {
    pub id: u32,
    pub author_uid: Uid,
    pub color: u8,
    pub pinned: bool,
    pub finished: bool,
    pub created_at: Instant,
    pub updated_at: Instant,
    pub shape: AnnotationShape,
}

impl AnnotationItem {
    /// Current opacity in `[0.0, 1.0]` (`0.0` means expired and ready to prune).
    pub fn opacity(&self, now: Instant) -> f32 {
        if !self.finished {
            return if now.saturating_duration_since(self.updated_at) >= UNFINISHED_STROKE_TIMEOUT {
                0.0
            } else {
                1.0
            };
        }
        if self.pinned {
            return 1.0;
        }
        let elapsed = now.saturating_duration_since(self.updated_at);
        if elapsed <= FADE_HOLD {
            1.0
        } else {
            let fade = elapsed - FADE_HOLD;
            let t = (fade.as_secs_f32() / FADE_OUT.as_secs_f32()).clamp(0.0, 1.0);
            1.0 - t
        }
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        self.opacity(now) <= 0.001
    }
}

#[derive(Default, Clone, Debug)]
pub struct StreamAnnotationBoard {
    pub lasers: HashMap<Uid, LaserTrail>,
    pub items: Vec<AnnotationItem>,
    /// True when the stream owner explicitly blocked us from annotating.
    pub blocked_by_host: bool,
    /// Local viewer eye-toggle: hide all annotations on this stream locally.
    pub hidden_locally: bool,
}

impl StreamAnnotationBoard {
    /// Remove expired laser trail samples and fully faded items. Returns `true`
    /// if anything was pruned.
    pub fn prune(&mut self, now: Instant) -> bool {
        let mut changed = false;
        self.lasers.retain(|_, trail| {
            let before = trail.points.len();
            let holding = trail.ended_at.is_none();
            let last_held = if holding {
                trail
                    .points
                    .last()
                    .copied()
                    .filter(|&(_, _, ts)| now.saturating_duration_since(ts) < LASER_HOLD_TIMEOUT)
            } else {
                None
            };
            trail
                .points
                .retain(|&(_, _, ts)| now.saturating_duration_since(ts) < LASER_TTL);
            if trail.points.is_empty()
                && let Some(pt) = last_held
            {
                // Keep the head dot alive while the sender is actively holding LMB stationary.
                trail.points.push(pt);
            }
            if trail.points.len() != before {
                changed = true;
            }
            if trail.points.is_empty() {
                changed = true;
                false
            } else {
                true
            }
        });
        let before = self.items.len();
        self.items.retain(|it| !it.is_expired(now));
        if self.items.len() != before {
            changed = true;
        }
        changed
    }

    /// True ONLY while visual pixels are actively changing frame-to-frame:
    /// - A laser trail with >1 sample (comet fading) or released (`ended_at.is_some()`).
    /// - A finished, non-pinned item currently inside its 1 s `FADE_OUT` window.
    ///
    /// Static items sitting in their 6 s `FADE_HOLD` or a stationary held laser dot do NOT
    /// spin vsync — they wake cleanly via [`Self::next_wakeup`] and the one-shot store timer.
    pub fn needs_vsync(&self, now: Instant) -> bool {
        let laser_animating = self.lasers.values().any(|trail| {
            trail.points.len() > 1 || trail.ended_at.is_some()
        });
        if laser_animating {
            return true;
        }
        self.items.iter().any(|it| {
            if !it.finished || it.pinned {
                return false;
            }
            let elapsed = now.saturating_duration_since(it.updated_at);
            elapsed >= FADE_HOLD && elapsed < FADE_HOLD + FADE_OUT
        })
    }

    /// Earliest future instant when static board state transitions (start of fade-out or
    /// item/laser expiry), so the store can schedule a single one-shot wakeup timer with
    /// zero idle CPU/GPU cost and keep non-canvas observers (e.g. Dock "Clear all") accurate.
    pub fn next_wakeup(&self, now: Instant) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        let mut consider = |t: Instant| {
            earliest = Some(earliest.map_or(t, |e| e.min(t)));
        };

        for trail in self.lasers.values() {
            if let Some(&(_, _, last_ts)) = trail.points.last() {
                if trail.ended_at.is_some() {
                    consider(last_ts + LASER_TTL);
                } else if trail.points.len() > 1 {
                    if let Some(&(_, _, first_ts)) = trail.points.first() {
                        consider(first_ts + LASER_TTL);
                    }
                } else {
                    consider(last_ts + LASER_HOLD_TIMEOUT);
                }
            }
        }

        for it in &self.items {
            if !it.finished {
                consider(it.updated_at + UNFINISHED_STROKE_TIMEOUT);
            } else if !it.pinned {
                let fade_start = it.updated_at + FADE_HOLD;
                let fade_end = fade_start + FADE_OUT;
                if now < fade_start {
                    consider(fade_start);
                } else {
                    consider(fade_end);
                }
            }
        }

        earliest
    }

    /// Backwards-compatible alias for [`Self::needs_vsync`].
    pub fn has_animating(&self) -> bool {
        self.needs_vsync(Instant::now())
    }

    pub fn is_empty(&self) -> bool {
        self.lasers.is_empty() && self.items.is_empty()
    }
}

pub struct Annotations {
    boards: HashMap<Uid, StreamAnnotationBoard>,
    /// True while the local user has annotation mode toggled ON for the focused stream.
    pub active: bool,
    /// Active drawing/pointing tool.
    pub tool: AnnotationTool,
    /// False = auto-fade (~6 s); True = pin until cleared.
    pub pinned: bool,
    /// Optional swatch override (`None` = deterministic per-UID color).
    pub color_override: Option<u8>,
    next_item_id: u32,
    /// Per-(stream_owner, watcher) `RequestSync` cooldown timestamps on the stream host.
    sync_cooldowns: HashMap<(Uid, Uid), Instant>,
    /// Per-(stream_owner, watcher) denial reply cooldown timestamps so blocked/unauthorized
    /// watchers cannot trigger reply amplification on the host.
    deny_cooldowns: HashMap<(Uid, Uid), Instant>,
    /// Coalesced trailing-edge `ClearUser` timers for community `Friends Only` denials that
    /// arrive during `deny_cooldowns`, ensuring non-friend pinned marks never linger on other watchers.
    trailing_deny_clears: HashMap<(Uid, Uid), Task<()>>,
    /// Single one-shot viewer `RequestSync` retry timers per watched stream (cancelled immediately
    /// when `PermissionState` or `SyncSnapshot` arrives, or on unwatch/stream end).
    sync_retry_tasks: HashMap<Uid, Task<()>>,
    /// Single one-shot wakeup timer for the earliest fade-start or expiry across all boards.
    expiry_deadline: Option<Instant>,
    _expiry_timer: Option<Task<()>>,
}

impl Default for Annotations {
    fn default() -> Self {
        Self {
            boards: HashMap::new(),
            active: false,
            tool: AnnotationTool::Laser,
            pinned: false,
            color_override: None,
            next_item_id: 1,
            sync_cooldowns: HashMap::new(),
            deny_cooldowns: HashMap::new(),
            trailing_deny_clears: HashMap::new(),
            sync_retry_tasks: HashMap::new(),
            expiry_deadline: None,
            _expiry_timer: None,
        }
    }
}

impl Annotations {
    pub fn alloc_id(&mut self) -> u32 {
        let id = self.next_item_id;
        self.next_item_id = self.next_item_id.wrapping_add(1).max(1);
        id
    }

    pub fn active_color(&self, me: Uid) -> u8 {
        self.color_override.unwrap_or_else(|| default_color_for_uid(me)) % PALETTE_LEN as u8
    }

    pub fn board(&self, owner: Uid) -> Option<&StreamAnnotationBoard> {
        self.boards.get(&owner)
    }

    pub fn board_mut(&mut self, owner: Uid) -> &mut StreamAnnotationBoard {
        self.boards.entry(owner).or_default()
    }

    pub fn is_blocked_by_host(&self, owner: Uid) -> bool {
        self.boards.get(&owner).is_some_and(|b| b.blocked_by_host)
    }

    pub fn is_hidden_locally(&self, owner: Uid) -> bool {
        self.boards.get(&owner).is_some_and(|b| b.hidden_locally)
    }

    /// Whether `me` is allowed to annotate `info`'s stream right now.
    pub fn can_annotate(&self, info: &StreamInfo, me: Uid, is_friend: bool) -> bool {
        if me <= 0 {
            return false;
        }
        if info.owner_uid == me {
            return true;
        }
        info.annotations_enabled
            && (!info.annotations_friends_only || is_friend)
            && !self.is_blocked_by_host(info.owner_uid)
    }

    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active != active {
            self.active = active;
            cx.notify();
        }
    }

    pub fn toggle_active(&mut self, cx: &mut Context<Self>) {
        self.active = !self.active;
        cx.notify();
    }

    pub fn set_tool(&mut self, tool: AnnotationTool, cx: &mut Context<Self>) {
        if self.tool != tool {
            self.tool = tool;
            cx.notify();
        }
    }

    pub fn toggle_pinned(&mut self, cx: &mut Context<Self>) {
        self.pinned = !self.pinned;
        cx.notify();
    }

    pub fn set_color(&mut self, color: u8, cx: &mut Context<Self>) {
        let clamped = color % PALETTE_LEN as u8;
        if self.color_override != Some(clamped) {
            self.color_override = Some(clamped);
            cx.notify();
        }
    }

    pub fn toggle_hidden(&mut self, owner: Uid, cx: &mut Context<Self>) {
        let board = self.board_mut(owner);
        board.hidden_locally = !board.hidden_locally;
        cx.notify();
    }

    /// Exit annotation mode cleanly if the local user lost permission for `focused`.
    pub fn enforce_permission(&mut self, focused: Option<&StreamInfo>, me: Uid, is_friend: bool, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        let allowed = focused.is_some_and(|info| self.can_annotate(info, me, is_friend));
        if !allowed {
            self.active = false;
            cx.notify();
        }
    }

    pub fn set_blocked_by_host(&mut self, owner: Uid, blocked: bool, focused: Option<Uid>, cx: &mut Context<Self>) {
        let board = self.board_mut(owner);
        let mut changed = board.blocked_by_host != blocked;
        board.blocked_by_host = blocked;
        if blocked && focused == Some(owner) && self.active {
            self.active = false;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// Apply a local or verified inbound annotation message onto `stream_owner`'s board.
    pub fn apply(
        &mut self,
        stream_owner: Uid,
        from_uid: Uid,
        msg: &AnnotationMsg,
        now: Instant,
        focused: Option<Uid>,
        cx: &mut Context<Self>,
    ) {
        let is_owner = from_uid == stream_owner;
        match msg {
            AnnotationMsg::LaserMove { u, v, color } => {
                let board = self.board_mut(stream_owner);
                let trail = board.lasers.entry(from_uid).or_insert_with(|| LaserTrail {
                    color: *color % PALETTE_LEN as u8,
                    points: Vec::with_capacity(16),
                    ended_at: None,
                });
                trail.color = *color % PALETTE_LEN as u8;
                trail.ended_at = None;
                trail.points.push((*u, *v, now));
                if trail.points.len() > MAX_LASER_POINTS {
                    let drop_n = trail.points.len() - MAX_LASER_POINTS;
                    trail.points.drain(..drop_n);
                }
                cx.notify();
            }
            AnnotationMsg::LaserEnd => {
                if let Some(board) = self.boards.get_mut(&stream_owner)
                    && let Some(trail) = board.lasers.get_mut(&from_uid)
                {
                    trail.ended_at = Some(now);
                    // Refresh the head timestamp on release so a stationary held dot
                    // fades out smoothly over LASER_TTL instead of snapping away.
                    if let Some(last) = trail.points.last_mut()
                        && now.saturating_duration_since(last.2) >= LASER_TTL
                    {
                        last.2 = now;
                    }
                    cx.notify();
                }
            }
            AnnotationMsg::StrokeUpdate {
                id,
                kind,
                pinned,
                finished,
                color,
                points,
            } => {
                if points.is_empty() {
                    return;
                }
                let board = self.board_mut(stream_owner);
                let c = *color % PALETTE_LEN as u8;
                let pts = points.iter().copied().take(MAX_STROKE_POINTS).collect();
                if let Some(existing) = board
                    .items
                    .iter_mut()
                    .find(|it| it.id == *id && it.author_uid == from_uid)
                {
                    // Never allow an out-of-order in-flight `finished: false` packet to
                    // overwrite a finalized stroke's geometry or refresh its expiry timestamp.
                    if existing.finished && !*finished {
                        return;
                    }
                    existing.color = c;
                    existing.pinned = *pinned;
                    existing.finished = existing.finished || *finished;
                    existing.updated_at = now;
                    existing.shape = AnnotationShape::Stroke {
                        kind: *kind,
                        points: pts,
                    };
                } else {
                    enforce_author_cap(&mut board.items, from_uid);
                    board.items.push(AnnotationItem {
                        id: *id,
                        author_uid: from_uid,
                        color: c,
                        pinned: *pinned,
                        finished: *finished,
                        created_at: now,
                        updated_at: now,
                        shape: AnnotationShape::Stroke {
                            kind: *kind,
                            points: pts,
                        },
                    });
                }
                cx.notify();
            }
            AnnotationMsg::TextNote {
                id,
                pinned,
                color,
                u,
                v,
                text,
            } => {
                let sanitized = decibell_core::annotations::sanitize_text_note(text);
                let trimmed = sanitized.trim();
                if trimmed.is_empty() {
                    return;
                }
                let board = self.board_mut(stream_owner);
                let c = *color % PALETTE_LEN as u8;
                if let Some(existing) = board
                    .items
                    .iter_mut()
                    .find(|it| it.id == *id && it.author_uid == from_uid)
                {
                    existing.color = c;
                    existing.pinned = *pinned;
                    existing.finished = true;
                    existing.updated_at = now;
                    existing.shape = AnnotationShape::Text {
                        u: *u,
                        v: *v,
                        text: trimmed.to_string(),
                    };
                } else {
                    enforce_author_cap(&mut board.items, from_uid);
                    board.items.push(AnnotationItem {
                        id: *id,
                        author_uid: from_uid,
                        color: c,
                        pinned: *pinned,
                        finished: true,
                        created_at: now,
                        updated_at: now,
                        shape: AnnotationShape::Text {
                            u: *u,
                            v: *v,
                            text: trimmed.to_string(),
                        },
                    });
                }
                cx.notify();
            }
            AnnotationMsg::RemoveItem { id } => {
                if let Some(board) = self.boards.get_mut(&stream_owner) {
                    let before = board.items.len();
                    // Always key item removal strictly by `(author_uid, id)`: each client's
                    // `next_item_id` starts at 1, so matching `is_owner` without `author_uid`
                    // would delete other viewers' items sharing the same sequential ID.
                    board
                        .items
                        .retain(|it| !(it.id == *id && it.author_uid == from_uid));
                    if board.items.len() != before {
                        cx.notify();
                    }
                }
            }
            AnnotationMsg::ClearUser { target_uid } => {
                if !is_owner && *target_uid != from_uid {
                    return;
                }
                if let Some(board) = self.boards.get_mut(&stream_owner) {
                    let had_laser = board.lasers.remove(target_uid).is_some();
                    let before = board.items.len();
                    board.items.retain(|it| it.author_uid != *target_uid);
                    if had_laser || board.items.len() != before {
                        cx.notify();
                    }
                }
            }
            AnnotationMsg::ClearAll => {
                if !is_owner {
                    return;
                }
                if let Some(board) = self.boards.get_mut(&stream_owner)
                    && (!board.lasers.is_empty() || !board.items.is_empty())
                {
                    board.lasers.clear();
                    board.items.clear();
                    cx.notify();
                }
            }
            AnnotationMsg::PermissionState { allowed } => {
                if !is_owner {
                    return;
                }
                self.sync_retry_tasks.remove(&stream_owner);
                self.set_blocked_by_host(stream_owner, !*allowed, focused, cx);
            }
            AnnotationMsg::RequestSync => {}
            AnnotationMsg::StrokeAppend { id, points } => {
                if points.is_empty() {
                    return;
                }
                if let Some(board) = self.boards.get_mut(&stream_owner)
                    && let Some(existing) = board
                        .items
                        .iter_mut()
                        .find(|it| it.id == *id && it.author_uid == from_uid && !it.finished)
                    && let AnnotationShape::Stroke {
                        points: existing_pts,
                        ..
                    } = &mut existing.shape
                {
                    let room = MAX_STROKE_POINTS.saturating_sub(existing_pts.len());
                    if room > 0 {
                        existing_pts.extend(points.iter().copied().take(room));
                        existing.updated_at = now;
                        cx.notify();
                    }
                }
            }
            AnnotationMsg::SyncSnapshot { items } => {
                if !is_owner || items.is_empty() {
                    return;
                }
                self.sync_retry_tasks.remove(&stream_owner);
                let total_life = FADE_HOLD + FADE_OUT;
                let board = self.board_mut(stream_owner);
                let mut changed = false;
                for item in items {
                    if item.author_uid <= 0 {
                        continue;
                    }
                    if !item.pinned && item.remaining_ms == 0 {
                        continue;
                    }
                    let shape = match &item.shape {
                        SyncSnapshotShape::Stroke { kind, points } => {
                            if points.is_empty() {
                                continue;
                            }
                            AnnotationShape::Stroke {
                                kind: *kind,
                                points: points.iter().copied().take(MAX_STROKE_POINTS).collect(),
                            }
                        }
                        SyncSnapshotShape::Text { u, v, text } => {
                            let sanitized = decibell_core::annotations::sanitize_text_note(text);
                            let trimmed = sanitized.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            AnnotationShape::Text {
                                u: *u,
                                v: *v,
                                text: trimmed.to_string(),
                            }
                        }
                    };
                    let updated_at = if item.pinned {
                        now
                    } else {
                        let rem = Duration::from_millis(item.remaining_ms as u64).min(total_life);
                        let elapsed = total_life.saturating_sub(rem);
                        now.checked_sub(elapsed).unwrap_or(now)
                    };
                    let c = item.color % PALETTE_LEN as u8;
                    if let Some(existing) = board
                        .items
                        .iter_mut()
                        .find(|it| it.id == item.id && it.author_uid == item.author_uid)
                    {
                        existing.color = c;
                        existing.pinned = item.pinned;
                        existing.finished = true;
                        existing.updated_at = updated_at;
                        existing.shape = shape;
                    } else {
                        enforce_author_cap(&mut board.items, item.author_uid);
                        board.items.push(AnnotationItem {
                            id: item.id,
                            author_uid: item.author_uid,
                            color: c,
                            pinned: item.pinned,
                            finished: true,
                            created_at: updated_at,
                            updated_at,
                            shape,
                        });
                    }
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            }
        }
        self.arm_expiry_timer(now, cx);
    }

    /// Schedule (or cancel) the single one-shot wakeup timer for the earliest fade-start or
    /// expiry deadline across all boards. Zero timers run when all boards are idle/pinned.
    fn arm_expiry_timer(&mut self, now: Instant, cx: &mut Context<Self>) {
        let next = self
            .boards
            .values()
            .filter_map(|b| b.next_wakeup(now))
            .min();
        let Some(deadline) = next else {
            self.expiry_deadline = None;
            self._expiry_timer = None;
            return;
        };
        let fire_at = deadline.max(now) + Duration::from_millis(16);
        // Avoid respawning an already-pending timer on 30–80 Hz laser/stroke ticks (even
        // when `deadline <= now` during an active fade, preventing timer starvation).
        if let Some(cur) = self.expiry_deadline
            && self._expiry_timer.is_some()
            && cur <= fire_at
            && cur > now
        {
            return;
        }
        self.expiry_deadline = Some(fire_at);
        let delay = fire_at.saturating_duration_since(now);
        self._expiry_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |this, cx| {
                this.expiry_deadline = None;
                this._expiry_timer = None;
                let now = Instant::now();
                let mut any_changed = false;
                let mut any_fade_started = false;
                for board in this.boards.values_mut() {
                    if board.prune(now) {
                        any_changed = true;
                    }
                    if board.needs_vsync(now) {
                        any_fade_started = true;
                    }
                }
                if any_changed || any_fade_started {
                    cx.notify();
                }
                this.arm_expiry_timer(now, cx);
            });
        }));
    }

    /// Undo the newest item authored by `author_uid` on `stream_owner`'s board.
    pub fn undo_last_by(&mut self, stream_owner: Uid, author_uid: Uid, cx: &mut Context<Self>) -> Option<u32> {
        let board = self.boards.get_mut(&stream_owner)?;
        let pos = board.items.iter().rposition(|it| it.author_uid == author_uid)?;
        let removed = board.items.remove(pos);
        self.arm_expiry_timer(Instant::now(), cx);
        cx.notify();
        Some(removed.id)
    }

    /// Prune expired items/lasers on `owner`'s board during a paint pass.
    pub fn prune(&mut self, owner: Uid, now: Instant) -> bool {
        self.boards.get_mut(&owner).is_some_and(|b| b.prune(now))
    }

    /// True when `owner`'s stream currently has at least one non-expired item or laser.
    pub fn has_marks(&self, owner: Uid, now: Instant) -> bool {
        let Some(board) = self.boards.get(&owner) else {
            return false;
        };
        let has_item = board.items.iter().any(|it| !it.is_expired(now));
        let has_laser = board.lasers.values().any(|trail| {
            let holding = trail.ended_at.is_none();
            trail.points.iter().enumerate().any(|(idx, &(_, _, ts))| {
                let elapsed = now.saturating_duration_since(ts);
                elapsed < LASER_TTL
                    || (holding && idx + 1 == trail.points.len() && elapsed < LASER_HOLD_TIMEOUT)
            })
        });
        has_item || has_laser
    }

    /// Enforce a per-(stream_owner, watcher) cooldown on host `RequestSync` replies so a
    /// spamming watcher cannot trigger repeated board snapshot floods.
    pub fn allow_sync_reply(&mut self, owner: Uid, requester: Uid, now: Instant) -> bool {
        let key = (owner, requester);
        if let Some(&last) = self.sync_cooldowns.get(&key)
            && now.saturating_duration_since(last) < SYNC_COOLDOWN
        {
            return false;
        }
        if self.sync_cooldowns.len() >= 256 {
            self.sync_cooldowns
                .retain(|_, &mut t| now.saturating_duration_since(t) < SYNC_COOLDOWN);
        }
        self.sync_cooldowns.insert(key, now);
        true
    }

    /// Enforce a per-(stream_owner, watcher) cooldown on host denial/revocation replies
    /// (`PermissionState { allowed: false }` + `ClearUser`) so blocked or non-friend
    /// watchers cannot amplify host outbound traffic.
    pub fn allow_deny_reply(&mut self, owner: Uid, requester: Uid, now: Instant) -> bool {
        let key = (owner, requester);
        if let Some(&last) = self.deny_cooldowns.get(&key)
            && now.saturating_duration_since(last) < SYNC_COOLDOWN
        {
            return false;
        }
        if self.deny_cooldowns.len() >= 256 {
            self.deny_cooldowns
                .retain(|_, &mut t| now.saturating_duration_since(t) < SYNC_COOLDOWN);
        }
        self.deny_cooldowns.insert(key, now);
        true
    }

    /// Remaining cooldown duration for `(owner, requester)` inside `deny_cooldowns`.
    pub fn deny_cooldown_remaining(
        &self,
        owner: Uid,
        requester: Uid,
        now: Instant,
    ) -> Option<Duration> {
        let &last = self.deny_cooldowns.get(&(owner, requester))?;
        SYNC_COOLDOWN.checked_sub(now.saturating_duration_since(last))
    }

    /// Cancel any pending trailing-edge `ClearUser` timer for `(owner, requester)` (e.g. when
    /// the host explicitly blocks `requester` and sends an immediate `ClearUser`).
    pub fn cancel_trailing_deny_clear(&mut self, owner: Uid, requester: Uid) {
        self.trailing_deny_clears.remove(&(owner, requester));
    }

    /// Arm a single coalesced trailing-edge timer for `(owner, requester)` to emit one final
    /// `ClearUser` after `deny_cooldowns` expires, closing the leading-edge cooldown bypass
    /// on community `Friends Only` streams without exceeding the rate limit.
    /// `on_fire` returns `true` when it actually dispatched a `ClearUser`, refreshing
    /// `deny_cooldowns` only on an actual broadcast.
    pub fn arm_trailing_deny_clear(
        &mut self,
        owner: Uid,
        requester: Uid,
        delay: Duration,
        on_fire: impl FnOnce(&mut App) -> bool + 'static,
        cx: &mut Context<Self>,
    ) {
        let key = (owner, requester);
        if self.trailing_deny_clears.contains_key(&key) || self.trailing_deny_clears.len() >= 64 {
            return;
        }
        let wait = delay.max(Duration::from_millis(50));
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let still_present = this
                .update(cx, |a, _| a.trailing_deny_clears.remove(&key).is_some())
                .unwrap_or(false);
            if still_present {
                let dispatched = cx.update(|cx| on_fire(cx));
                if dispatched {
                    let _ = this.update(cx, |a, _| {
                        a.deny_cooldowns.insert(key, Instant::now());
                    });
                }
            }
        });
        self.trailing_deny_clears.insert(key, task);
    }

    /// Arm a single one-shot viewer `RequestSync` retry for `owner` in case the initial
    /// sync request hit the host's `SYNC_COOLDOWN` on rapid unwatch+re-watch or dropped on UDP.
    /// Automatically cancelled as soon as `PermissionState` or `SyncSnapshot` arrives.
    pub fn arm_sync_retry(
        &mut self,
        owner: Uid,
        delay: Duration,
        on_fire: impl FnOnce(&mut App) + 'static,
        cx: &mut Context<Self>,
    ) {
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let still_pending = this
                .update(cx, |a, _| a.sync_retry_tasks.remove(&owner).is_some())
                .unwrap_or(false);
            if still_pending {
                let _ = cx.update(|cx| on_fire(cx));
            }
        });
        self.sync_retry_tasks.insert(owner, task);
    }

    /// Pack all currently visible finished items on `owner`'s board (authored by
    /// the host or any viewer, both pinned and still-visible non-pinned) into
    /// [`AnnotationMsg::SyncSnapshot`] chunks sized for the active transport
    /// (`SYNC_CHUNK_P2P_BYTES` in DM calls, `SYNC_CHUNK_COMMUNITY_BYTES` in voice channels).
    pub fn sync_messages(
        &mut self,
        owner: Uid,
        now: Instant,
        max_body_bytes: usize,
    ) -> Vec<AnnotationMsg> {
        let Some(board) = self.boards.get_mut(&owner) else {
            return Vec::new();
        };
        board.prune(now);
        let total_life = FADE_HOLD + FADE_OUT;
        let items: Vec<SyncSnapshotItem> = board
            .items
            .iter()
            .filter(|it| it.finished && !it.is_expired(now))
            .filter_map(|it| {
                let remaining_ms = if it.pinned {
                    0
                } else {
                    let elapsed = now.saturating_duration_since(it.updated_at);
                    let rem = total_life.saturating_sub(elapsed).as_millis();
                    let clamped = rem.min(u16::MAX as u128) as u16;
                    if clamped == 0 {
                        return None;
                    }
                    clamped
                };
                let shape = match &it.shape {
                    AnnotationShape::Stroke { kind, points } => SyncSnapshotShape::Stroke {
                        kind: *kind,
                        points: points.clone(),
                    },
                    AnnotationShape::Text { u, v, text } => SyncSnapshotShape::Text {
                        u: *u,
                        v: *v,
                        text: text.clone(),
                    },
                };
                Some(SyncSnapshotItem {
                    author_uid: it.author_uid,
                    id: it.id,
                    color: it.color,
                    pinned: it.pinned,
                    remaining_ms,
                    shape,
                })
            })
            .collect();
        pack_sync_snapshots(items, max_body_bytes)
    }

    /// Clear a watched stream's rendered marks and lasers on local unwatch while preserving
    /// `blocked_by_host` / `hidden_locally` flags in case the user quickly re-watches the
    /// same live stream within the host's `SYNC_COOLDOWN`.
    pub fn clear_stream_content(&mut self, owner: Uid, focused: Option<Uid>, cx: &mut Context<Self>) {
        self.sync_retry_tasks.remove(&owner);
        let mut had = false;
        if let Some(board) = self.boards.get_mut(&owner) {
            had = !board.items.is_empty() || !board.lasers.is_empty();
            board.items.clear();
            board.lasers.clear();
            if !board.blocked_by_host && !board.hidden_locally {
                self.boards.remove(&owner);
            }
        }
        let deactivated = focused == Some(owner) && self.active;
        if deactivated {
            self.active = false;
        }
        if had {
            self.arm_expiry_timer(Instant::now(), cx);
        }
        if had || deactivated {
            cx.notify();
        }
    }

    pub fn clear_stream(&mut self, owner: Uid, focused: Option<Uid>, cx: &mut Context<Self>) {
        let had = self.boards.remove(&owner).is_some();
        self.sync_cooldowns.retain(|&(o, _), _| o != owner);
        self.deny_cooldowns.retain(|&(o, _), _| o != owner);
        self.trailing_deny_clears.retain(|&(o, _), _| o != owner);
        self.sync_retry_tasks.remove(&owner);
        let deactivated = focused == Some(owner) && self.active;
        if deactivated {
            self.active = false;
        }
        if had {
            self.arm_expiry_timer(Instant::now(), cx);
        }
        if had || deactivated {
            cx.notify();
        }
    }

    /// Drop every board except `keep_owner` (used when carrying our own stream across a
    /// manual voice channel switch so old channel boards don't leak into the new channel).
    /// Unconditionally resets host sync/deny cooldowns and trailing-edge timers so old
    /// channel activity cannot fire spurious clears or delay syncs in the new channel.
    pub fn clear_except(&mut self, keep_owner: Uid, cx: &mut Context<Self>) {
        let before_boards = self.boards.len();
        self.boards.retain(|&o, _| o == keep_owner);
        self.sync_cooldowns.clear();
        self.deny_cooldowns.clear();
        self.trailing_deny_clears.clear();
        self.sync_retry_tasks.retain(|&o, _| o == keep_owner);
        let deactivated = std::mem::replace(&mut self.active, false);
        let changed = self.boards.len() != before_boards || deactivated;
        if changed {
            self.arm_expiry_timer(Instant::now(), cx);
            cx.notify();
        }
    }

    pub fn clear_all(&mut self, cx: &mut Context<Self>) {
        if !self.boards.is_empty()
            || self.active
            || !self.sync_cooldowns.is_empty()
            || !self.deny_cooldowns.is_empty()
            || !self.trailing_deny_clears.is_empty()
            || !self.sync_retry_tasks.is_empty()
        {
            self.boards.clear();
            self.sync_cooldowns.clear();
            self.deny_cooldowns.clear();
            self.trailing_deny_clears.clear();
            self.sync_retry_tasks.clear();
            self.active = false;
            self.expiry_deadline = None;
            self._expiry_timer = None;
            cx.notify();
        }
    }
}

fn enforce_author_cap(items: &mut Vec<AnnotationItem>, author_uid: Uid) {
    let count = items.iter().filter(|it| it.author_uid == author_uid).count();
    if count >= MAX_ITEMS_PER_AUTHOR
        && let Some(oldest) = items.iter().position(|it| it.author_uid == author_uid)
    {
        items.remove(oldest);
    }
    if items.len() >= MAX_ITEMS_PER_BOARD {
        items.remove(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::voice::codecs::VideoCodec;

    fn stream_info(owner: Uid, enabled: bool, friends_only: bool) -> StreamInfo {
        StreamInfo {
            stream_id: format!("{owner}_screen").into(),
            owner_uid: owner,
            owner_name: "host".into(),
            has_audio: false,
            width: 1920,
            height: 1080,
            fps: 30,
            current_codec: VideoCodec::H265,
            enforced_codec: VideoCodec::Unknown,
            watcher_count: 1,
            takeover_enabled: false,
            takeover_friends_only: false,
            annotations_enabled: enabled,
            annotations_friends_only: friends_only,
            clippable: false,
            source_app: Default::default(),
        }
    }

    #[test]
    fn can_annotate_respects_enabled_friends_only_and_host_block() {
        let mut store = Annotations::default();
        let open = stream_info(10, true, false);
        assert!(store.can_annotate(&open, 20, false));
        assert!(store.can_annotate(&open, 10, false), "host can always annotate own stream");

        let friends_only = stream_info(10, true, true);
        assert!(!store.can_annotate(&friends_only, 20, false));
        assert!(store.can_annotate(&friends_only, 20, true));

        let disabled = stream_info(10, false, false);
        assert!(!store.can_annotate(&disabled, 20, true));
        assert!(store.can_annotate(&disabled, 10, false), "host still allowed when viewers disabled");

        store.board_mut(10).blocked_by_host = true;
        assert!(!store.can_annotate(&open, 20, true), "host block overrides everyone/friends");
        assert!(store.can_annotate(&open, 10, false));
    }

    #[test]
    fn needs_vsync_is_false_during_fade_hold_and_true_during_fade_out() {
        let t0 = Instant::now();
        let mut board = StreamAnnotationBoard::default();
        board.items.push(AnnotationItem {
            id: 1,
            author_uid: 10,
            color: 0,
            pinned: false,
            finished: true,
            created_at: t0,
            updated_at: t0,
            shape: AnnotationShape::Text { u: 0.5, v: 0.5, text: "hi".into() },
        });
        // During the 6 s FADE_HOLD: 0 vsync frames needed, next_wakeup points to t0 + FADE_HOLD.
        assert!(!board.needs_vsync(t0 + Duration::from_secs(2)));
        assert_eq!(board.next_wakeup(t0 + Duration::from_secs(2)), Some(t0 + FADE_HOLD));
        // During the 1 s FADE_OUT: vsync active, next_wakeup points to expiry.
        assert!(board.needs_vsync(t0 + FADE_HOLD + Duration::from_millis(200)));
        assert_eq!(
            board.next_wakeup(t0 + FADE_HOLD + Duration::from_millis(200)),
            Some(t0 + FADE_HOLD + FADE_OUT)
        );
        // Stationary single-point held laser dot does not spin vsync either.
        board.items.clear();
        board.lasers.insert(
            20,
            LaserTrail { color: 1, points: vec![(0.3, 0.3, t0)], ended_at: None },
        );
        assert!(!board.needs_vsync(t0 + Duration::from_millis(500)));
        assert_eq!(board.next_wakeup(t0), Some(t0 + LASER_HOLD_TIMEOUT));
        // Moving trail (> 1 point) or released laser animates smoothly.
        board.lasers.get_mut(&20).unwrap().points.push((0.4, 0.4, t0 + Duration::from_millis(50)));
        assert!(board.needs_vsync(t0 + Duration::from_millis(100)));
    }

    #[test]
    fn non_pinned_items_hold_then_fade_and_pinned_stay() {
        let t0 = Instant::now();
        let fading = AnnotationItem {
            id: 1,
            author_uid: 7,
            color: 0,
            pinned: false,
            finished: true,
            created_at: t0,
            updated_at: t0,
            shape: AnnotationShape::Text { u: 0.5, v: 0.5, text: "hi".into() },
        };
        assert_eq!(fading.opacity(t0 + Duration::from_secs(3)), 1.0);
        let mid = fading.opacity(t0 + FADE_HOLD + Duration::from_millis(500));
        assert!(mid > 0.4 && mid < 0.6, "mid fade {mid}");
        assert!(fading.is_expired(t0 + FADE_HOLD + FADE_OUT + Duration::from_millis(10)));

        let pinned = AnnotationItem { pinned: true, ..fading };
        assert_eq!(pinned.opacity(t0 + Duration::from_secs(3600)), 1.0);
    }

    #[test]
    fn stationary_laser_holds_until_end_then_fades() {
        let t0 = Instant::now();
        let mut board = StreamAnnotationBoard::default();
        board.lasers.insert(
            7,
            LaserTrail {
                color: 1,
                points: vec![(0.2, 0.2, t0), (0.4, 0.4, t0 + Duration::from_millis(200))],
                ended_at: None,
            },
        );
        // Past LASER_TTL while still holding: old tail point pruned, head point stays alive.
        assert!(board.prune(t0 + LASER_TTL + Duration::from_secs(2)));
        let trail = board.lasers.get(&7).expect("held laser dot stays alive");
        assert_eq!(trail.points.len(), 1);
        assert_eq!((trail.points[0].0, trail.points[0].1), (0.4, 0.4));

        // Safety timeout eventually clears orphaned held lasers.
        assert!(board.prune(t0 + LASER_HOLD_TIMEOUT + Duration::from_secs(1)));
        assert!(board.lasers.is_empty());
    }

    #[test]
    fn sync_messages_packs_snapshots_preserving_authors_and_fade_time() {
        let t0 = Instant::now();
        let mut store = Annotations::default();
        let board = store.board_mut(10);
        // Host item (id = 1) and viewer item (also id = 1), plus a fading item.
        board.items.push(AnnotationItem {
            id: 1,
            author_uid: 10,
            color: 0,
            pinned: true,
            finished: true,
            created_at: t0,
            updated_at: t0,
            shape: AnnotationShape::Text { u: 0.1, v: 0.1, text: "host".into() },
        });
        board.items.push(AnnotationItem {
            id: 1,
            author_uid: 22,
            color: 2,
            pinned: true,
            finished: true,
            created_at: t0,
            updated_at: t0,
            shape: AnnotationShape::Text { u: 0.5, v: 0.5, text: "viewer".into() },
        });
        board.items.push(AnnotationItem {
            id: 2,
            author_uid: 33,
            color: 3,
            pinned: false,
            finished: true,
            created_at: t0,
            updated_at: t0,
            shape: AnnotationShape::Stroke {
                kind: StrokeKind::Arrow,
                points: vec![(0.2, 0.2), (0.8, 0.8)],
            },
        });

        let synced = store.sync_messages(10, t0 + Duration::from_secs(2), SYNC_CHUNK_P2P_BYTES);
        assert_eq!(synced.len(), 1, "3 small items pack into 1 SyncSnapshot chunk");
        let AnnotationMsg::SyncSnapshot { items } = &synced[0] else {
            panic!("expected SyncSnapshot");
        };
        assert_eq!(items.len(), 3);
        assert_eq!((items[0].author_uid, items[0].id, items[0].remaining_ms), (10, 1, 0));
        assert_eq!((items[1].author_uid, items[1].id, items[1].remaining_ms), (22, 1, 0));
        // Fading item started at t0, total life = 7000 ms, queried at t0 + 2000 ms -> 5000 ms left.
        assert_eq!((items[2].author_uid, items[2].id), (33, 2));
        assert!((items[2].remaining_ms as i32 - 5000).abs() <= 20);

        // Idempotent across repeated sync requests at the same timestamp.
        assert_eq!(
            store.sync_messages(10, t0 + Duration::from_secs(2), SYNC_CHUNK_P2P_BYTES),
            synced
        );
        // After FADE_HOLD + FADE_OUT, only the two pinned items remain.
        let after_fade = store.sync_messages(
            10,
            t0 + FADE_HOLD + FADE_OUT + Duration::from_secs(1),
            SYNC_CHUNK_COMMUNITY_BYTES,
        );
        assert_eq!(after_fade.len(), 1);
        let AnnotationMsg::SyncSnapshot { items: pinned_only } = &after_fade[0] else {
            panic!("expected SyncSnapshot");
        };
        assert_eq!(pinned_only.len(), 2);

        // Per-(owner, watcher) RequestSync cooldown blocks repeat syncs for SYNC_COOLDOWN.
        assert!(store.allow_sync_reply(10, 44, t0));
        assert!(!store.allow_sync_reply(10, 44, t0 + Duration::from_secs(1)));
        assert!(store.allow_sync_reply(10, 55, t0 + Duration::from_secs(1)));
        assert!(store.allow_sync_reply(10, 44, t0 + SYNC_COOLDOWN));
    }

    #[test]
    fn unfinished_stroke_expires_and_board_cap_enforced() {
        let t0 = Instant::now();
        let mut board = StreamAnnotationBoard::default();
        board.items.push(AnnotationItem {
            id: 1,
            author_uid: 22,
            color: 0,
            pinned: false,
            finished: false,
            created_at: t0,
            updated_at: t0,
            shape: AnnotationShape::Stroke {
                kind: StrokeKind::Pen,
                points: vec![(0.1, 0.1), (0.2, 0.2)],
            },
        });
        assert!(!board.items[0].is_expired(t0 + Duration::from_secs(5)));
        assert!(board.items[0].is_expired(t0 + UNFINISHED_STROKE_TIMEOUT));
        assert!(board.prune(t0 + UNFINISHED_STROKE_TIMEOUT));
        assert!(board.items.is_empty());

        for uid in 1..=10i64 {
            for id in 1..=40u32 {
                enforce_author_cap(&mut board.items, uid);
                board.items.push(AnnotationItem {
                    id,
                    author_uid: uid,
                    color: 0,
                    pinned: true,
                    finished: true,
                    created_at: t0,
                    updated_at: t0,
                    shape: AnnotationShape::Text { u: 0.5, v: 0.5, text: "x".into() },
                });
            }
        }
        assert_eq!(board.items.len(), MAX_ITEMS_PER_BOARD);
    }
}
