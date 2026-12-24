//! Live stream annotation boards (laser pointers, freehand strokes, arrows,
//! highlight boxes, and text callouts) keyed by stream owner UID.
//!
//! Zero idle cost: this store owns no background timers. Views only request
//! animation frames while a stream board has an active laser trail or a
//! non-pinned fading item (`StreamAnnotationBoard::has_animating`).

use std::collections::HashMap;
use std::time::{Duration, Instant};

pub use decibell_core::annotations::{AnnotationMsg, MAX_STROKE_POINTS, MAX_TEXT_BYTES, StrokeKind};
use gpui::Context;

use super::streams::StreamInfo;
use crate::ids::Uid;

/// Duration a laser pointer sample remains visible in the comet trail.
pub const LASER_TTL: Duration = Duration::from_millis(1200);
/// Safety timeout for a held laser dot if a remote sender disconnects mid-hold.
pub const LASER_HOLD_TIMEOUT: Duration = Duration::from_secs(15);
/// Duration a non-pinned stroke/callout stays at full opacity before fading.
pub const FADE_HOLD: Duration = Duration::from_secs(6);
/// Smooth fade-out duration after `FADE_HOLD`.
pub const FADE_OUT: Duration = Duration::from_secs(1);
/// Hard cap on active items per author per stream (oldest dropped first).
pub const MAX_ITEMS_PER_AUTHOR: usize = 64;
/// Maximum laser samples retained per author trail.
pub const MAX_LASER_POINTS: usize = 120;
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
        if self.pinned || !self.finished {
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

    /// True iff any element on this board is actively animating (laser trail or
    /// non-pinned item counting down / fading out).
    pub fn has_animating(&self) -> bool {
        !self.lasers.is_empty() || self.items.iter().any(|it| !it.pinned)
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
                    existing.color = c;
                    existing.pinned = *pinned;
                    existing.finished = *finished;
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
                let trimmed = text.trim();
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
                    board
                        .items
                        .retain(|it| !(it.id == *id && (is_owner || it.author_uid == from_uid)));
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
                self.set_blocked_by_host(stream_owner, !*allowed, focused, cx);
            }
            AnnotationMsg::RequestSync => {}
        }
    }

    /// Undo the newest item authored by `author_uid` on `stream_owner`'s board.
    pub fn undo_last_by(&mut self, stream_owner: Uid, author_uid: Uid, cx: &mut Context<Self>) -> Option<u32> {
        let board = self.boards.get_mut(&stream_owner)?;
        let pos = board.items.iter().rposition(|it| it.author_uid == author_uid)?;
        let removed = board.items.remove(pos);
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

    /// Collect all currently visible finished items on `owner`'s board (authored by
    /// the host or any viewer, both pinned and still-visible non-pinned) for
    /// late-joiner sync. Viewer-authored items receive deterministic synthetic IDs
    /// so items from different authors with the same local `id` never collide when
    /// relayed by the host, while repeated sync requests stay idempotent.
    pub fn sync_messages(&mut self, owner: Uid, now: Instant) -> Vec<AnnotationMsg> {
        let Some(board) = self.boards.get_mut(&owner) else {
            return Vec::new();
        };
        board.prune(now);
        board
            .items
            .iter()
            .filter(|it| it.finished && !it.is_expired(now))
            .map(|it| {
                let wire_id = sync_wire_id(owner, it.author_uid, it.id);
                match &it.shape {
                    AnnotationShape::Stroke { kind, points } => AnnotationMsg::StrokeUpdate {
                        id: wire_id,
                        kind: *kind,
                        pinned: it.pinned,
                        finished: true,
                        color: it.color,
                        points: points.clone(),
                    },
                    AnnotationShape::Text { u, v, text } => AnnotationMsg::TextNote {
                        id: wire_id,
                        pinned: it.pinned,
                        color: it.color,
                        u: *u,
                        v: *v,
                        text: text.clone(),
                    },
                }
            })
            .collect()
    }

    pub fn clear_stream(&mut self, owner: Uid, focused: Option<Uid>, cx: &mut Context<Self>) {
        let had = self.boards.remove(&owner).is_some();
        let deactivated = focused == Some(owner) && self.active;
        if deactivated {
            self.active = false;
        }
        if had || deactivated {
            cx.notify();
        }
    }

    pub fn clear_all(&mut self, cx: &mut Context<Self>) {
        if !self.boards.is_empty() || self.active {
            self.boards.clear();
            self.active = false;
            cx.notify();
        }
    }
}

fn sync_wire_id(owner: Uid, author: Uid, id: u32) -> u32 {
    if author == owner {
        id
    } else {
        let mixed = (author as u32).wrapping_mul(0x9E37_79B1) ^ id.rotate_left(13);
        0x8000_0000 | (mixed & 0x7FFF_FFFF)
    }
}

fn enforce_author_cap(items: &mut Vec<AnnotationItem>, author_uid: Uid) {
    let count = items.iter().filter(|it| it.author_uid == author_uid).count();
    if count >= MAX_ITEMS_PER_AUTHOR
        && let Some(oldest) = items.iter().position(|it| it.author_uid == author_uid)
    {
        items.remove(oldest);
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
    fn sync_messages_includes_all_authors_and_avoids_id_collisions() {
        let t0 = Instant::now();
        let mut store = Annotations::default();
        let board = store.board_mut(10);
        // Host item (id = 1) and viewer item (also id = 1), plus an expired item.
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

        let synced = store.sync_messages(10, t0 + Duration::from_secs(1));
        assert_eq!(synced.len(), 3, "host, viewer pinned, and still-visible non-pinned all sync");
        let ids: Vec<u32> = synced
            .iter()
            .map(|m| match m {
                AnnotationMsg::TextNote { id, .. } | AnnotationMsg::StrokeUpdate { id, .. } => *id,
                _ => 0,
            })
            .collect();
        assert_eq!(ids[0], 1, "host item keeps its original id");
        assert_ne!(ids[0], ids[1], "viewer item with same local id must not collide with host");
        assert_ne!(ids[1], ids[2], "distinct viewer items get distinct wire ids");
        // Idempotent across repeated sync requests.
        assert_eq!(store.sync_messages(10, t0 + Duration::from_secs(1)), synced);
        // After FADE_HOLD + FADE_OUT, only the two pinned items remain.
        let after_fade = store.sync_messages(10, t0 + FADE_HOLD + FADE_OUT + Duration::from_secs(1));
        assert_eq!(after_fade.len(), 2);
    }
}
