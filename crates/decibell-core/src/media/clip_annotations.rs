//! Deterministic stream-annotation timeline replay, anti-aliased RGBA software
//! rasterization, and FFmpeg MP4 burn-in for both local and server-side clips.
//!
//! Sharing [`AnnotationTimeline::evaluate_at`] between the GPUI Clip Trimmer's
//! live vector overlay and [`burn_in_annotations_mp4`] guarantees WYSIWYG parity
//! between what users preview and what gets burned into exported MP4s.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::annotations::{AnnotationMsg, StrokeKind, SyncSnapshotShape};
use crate::media::clip::SpeechSpan;
use crate::media::mp4_mux::{self, ClipVideoCodec, OpusAudioTrack, VideoInputFrame};

/// Mirrors `decibell-model::live::voice::annotations` timing constants so clip
/// replay matches the live annotation board 1:1.
pub const LASER_TTL_US: i64 = 1_200_000;
pub const LASER_HOLD_TIMEOUT_US: i64 = 15_000_000;
pub const UNFINISHED_STROKE_TIMEOUT_US: i64 = 15_000_000;
pub const FADE_HOLD_US: i64 = 6_000_000;
pub const FADE_OUT_US: i64 = 1_000_000;
pub const MAX_ITEMS_PER_AUTHOR: usize = 64;
pub const MAX_ITEMS_PER_BOARD: usize = 256;
pub const MAX_LASER_POINTS: usize = 120;
pub const PALETTE_LEN: u8 = 5;

/// Gap threshold (ms) below which adjacent annotation activity merges into one span.
const ACTIVITY_SPAN_MERGE_GAP_MS: u64 = 1200;

/// One recorded stream annotation event relative to a clip's `t = 0` start.
///
/// Events with `pts_us < 0` represent pre-clip board state (e.g. pinned arrows,
/// boxes, or text notes drawn before the clip window started) so replay reproduces
/// drawings that were already on screen at `t = 0`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipAnnotationEvent {
    pub pts_us: i64,
    pub from_uid: i64,
    /// Decoded `AnnotationMsg` binary wire body (tiny, normalized `[0, 1]²`).
    pub body: Vec<u8>,
}

/// Summary of one participant who drew annotations visible in a clip (used by the
/// Clip Trimmer to render per-user annotator toggle chips).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipAnnotatorInfo {
    pub uid: i64,
    pub is_self: bool,
    pub event_count: u32,
    pub spans: Vec<SpeechSpan>,
}

/// Exact sRGB palette matching `decibell-voice::annotations::palette_color`.
pub fn palette_rgb(index: u8) -> (u8, u8, u8) {
    match index % PALETTE_LEN {
        0 => (56, 189, 248),  // Cyan   (#38BDF8)
        1 => (251, 113, 133), // Coral  (#FB7185)
        2 => (251, 191, 36),  // Amber  (#FBBF24)
        3 => (52, 211, 153),  // Emerald(#34D399)
        _ => (192, 132, 252), // Violet (#C084FC)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EvaluatedStroke {
    pub author_uid: i64,
    pub color: u8,
    pub opacity: f32,
    pub kind: StrokeKind,
    pub points: Vec<(f32, f32)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EvaluatedText {
    pub author_uid: i64,
    pub color: u8,
    pub opacity: f32,
    pub u: f32,
    pub v: f32,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EvaluatedLaser {
    pub author_uid: i64,
    pub color: u8,
    /// `(u, v, alpha)` oldest → newest.
    pub points: Vec<(f32, f32, f32)>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EvaluatedAnnotationFrame {
    pub strokes: Vec<EvaluatedStroke>,
    pub texts: Vec<EvaluatedText>,
    pub lasers: Vec<EvaluatedLaser>,
}

impl EvaluatedAnnotationFrame {
    pub fn is_empty(&self) -> bool {
        self.strokes.is_empty() && self.texts.is_empty() && self.lasers.is_empty()
    }
}

#[derive(Clone)]
enum ReplayShape {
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

#[derive(Clone)]
struct ReplayItem {
    id: u32,
    author_uid: i64,
    color: u8,
    pinned: bool,
    finished: bool,
    updated_us: i64,
    shape: ReplayShape,
}

impl ReplayItem {
    fn opacity(&self, now_us: i64) -> f32 {
        let elapsed = (now_us - self.updated_us).max(0);
        if !self.finished {
            return if elapsed >= UNFINISHED_STROKE_TIMEOUT_US { 0.0 } else { 1.0 };
        }
        if self.pinned {
            return 1.0;
        }
        if elapsed <= FADE_HOLD_US {
            1.0
        } else {
            let fade = elapsed - FADE_HOLD_US;
            let t = (fade as f32 / FADE_OUT_US as f32).clamp(0.0, 1.0);
            1.0 - t
        }
    }
}

#[derive(Clone)]
struct ReplayLaser {
    color: u8,
    points: Vec<(f32, f32, i64)>,
    ended_at: Option<i64>,
}

/// Pre-decoded, timestamp-sorted annotation timeline for fast deterministic
/// replay at any playhead timestamp `t_us`.
#[derive(Debug, Clone, Default)]
pub struct AnnotationTimeline {
    events: Vec<(i64, i64, AnnotationMsg)>,
}

impl AnnotationTimeline {
    pub fn from_events(raw: &[ClipAnnotationEvent]) -> Self {
        let mut events: Vec<(i64, i64, AnnotationMsg)> = raw
            .iter()
            .filter_map(|ev| {
                let msg = AnnotationMsg::decode(&ev.body)?;
                if matches!(msg, AnnotationMsg::PermissionState { .. } | AnnotationMsg::RequestSync) {
                    return None;
                }
                Some((ev.pts_us, ev.from_uid, msg))
            })
            .collect();
        events.sort_by_key(|(pts, _, _)| *pts);
        Self { events }
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Replay the annotation board deterministically up to `t_us` (in microseconds
    /// relative to clip start), excluding any items/lasers authored by `hidden_uids`.
    pub fn evaluate_at(&self, t_us: i64, hidden_uids: &HashSet<i64>) -> EvaluatedAnnotationFrame {
        if self.events.is_empty() {
            return EvaluatedAnnotationFrame::default();
        }
        let mut items: Vec<ReplayItem> = Vec::new();
        let mut lasers: HashMap<i64, ReplayLaser> = HashMap::new();

        for (pts_us, from_uid, msg) in &self.events {
            if *pts_us > t_us {
                break;
            }
            let ev_t = *pts_us;
            let author = *from_uid;
            match msg {
                AnnotationMsg::LaserMove { u, v, color } => {
                    let trail = lasers.entry(author).or_insert_with(|| ReplayLaser {
                        color: *color,
                        points: Vec::with_capacity(32),
                        ended_at: None,
                    });
                    trail.color = *color;
                    trail.ended_at = None;
                    trail.points.push((*u, *v, ev_t));
                    if trail.points.len() > MAX_LASER_POINTS {
                        let drop_n = trail.points.len() - MAX_LASER_POINTS;
                        trail.points.drain(..drop_n);
                    }
                }
                AnnotationMsg::LaserEnd => {
                    if let Some(trail) = lasers.get_mut(&author) {
                        trail.ended_at = Some(ev_t);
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
                    if let Some(existing) = items
                        .iter_mut()
                        .find(|it| it.author_uid == author && it.id == *id)
                    {
                        existing.color = *color;
                        existing.pinned = *pinned;
                        existing.finished = *finished;
                        existing.updated_us = ev_t;
                        existing.shape = ReplayShape::Stroke {
                            kind: *kind,
                            points: points.clone(),
                        };
                    } else {
                        items.push(ReplayItem {
                            id: *id,
                            author_uid: author,
                            color: *color,
                            pinned: *pinned,
                            finished: *finished,
                            updated_us: ev_t,
                            shape: ReplayShape::Stroke {
                                kind: *kind,
                                points: points.clone(),
                            },
                        });
                        enforce_item_caps(&mut items, author);
                    }
                }
                AnnotationMsg::StrokeAppend { id, points } => {
                    if let Some(existing) = items
                        .iter_mut()
                        .find(|it| it.author_uid == author && it.id == *id)
                    {
                        if let ReplayShape::Stroke {
                            points: ref mut dst,
                            ..
                        } = existing.shape
                        {
                            for &pt in points {
                                if dst.len() >= crate::annotations::MAX_STROKE_POINTS {
                                    break;
                                }
                                dst.push(pt);
                            }
                            existing.updated_us = ev_t;
                        }
                    }
                }
                AnnotationMsg::TextNote {
                    id,
                    pinned,
                    color,
                    u,
                    v,
                    text,
                } => {
                    if let Some(existing) = items
                        .iter_mut()
                        .find(|it| it.author_uid == author && it.id == *id)
                    {
                        existing.color = *color;
                        existing.pinned = *pinned;
                        existing.finished = true;
                        existing.updated_us = ev_t;
                        existing.shape = ReplayShape::Text {
                            u: *u,
                            v: *v,
                            text: text.clone(),
                        };
                    } else {
                        items.push(ReplayItem {
                            id: *id,
                            author_uid: author,
                            color: *color,
                            pinned: *pinned,
                            finished: true,
                            updated_us: ev_t,
                            shape: ReplayShape::Text {
                                u: *u,
                                v: *v,
                                text: text.clone(),
                            },
                        });
                        enforce_item_caps(&mut items, author);
                    }
                }
                AnnotationMsg::RemoveItem { id } => {
                    items.retain(|it| !(it.id == *id && (it.author_uid == author || author > 0)));
                }
                AnnotationMsg::ClearUser { target_uid } => {
                    let uid = if *target_uid > 0 { *target_uid } else { author };
                    items.retain(|it| it.author_uid != uid);
                    lasers.remove(&uid);
                }
                AnnotationMsg::ClearAll => {
                    items.clear();
                    lasers.clear();
                }
                AnnotationMsg::SyncSnapshot { items: snap_items } => {
                    for s in snap_items {
                        if items
                            .iter()
                            .any(|it| it.author_uid == s.author_uid && it.id == s.id)
                        {
                            continue;
                        }
                        let total_life = FADE_HOLD_US + FADE_OUT_US;
                        let updated_us = if s.pinned {
                            ev_t
                        } else {
                            let rem_us = (s.remaining_ms as i64) * 1000;
                            ev_t - (total_life - rem_us).max(0)
                        };
                        let shape = match &s.shape {
                            SyncSnapshotShape::Stroke { kind, points } => ReplayShape::Stroke {
                                kind: *kind,
                                points: points.clone(),
                            },
                            SyncSnapshotShape::Text { u, v, text } => ReplayShape::Text {
                                u: *u,
                                v: *v,
                                text: text.clone(),
                            },
                        };
                        items.push(ReplayItem {
                            id: s.id,
                            author_uid: s.author_uid,
                            color: s.color,
                            pinned: s.pinned,
                            finished: true,
                            updated_us,
                            shape,
                        });
                        enforce_item_caps(&mut items, s.author_uid);
                    }
                }
                AnnotationMsg::PermissionState { .. } | AnnotationMsg::RequestSync => {}
            }
        }

        let mut out = EvaluatedAnnotationFrame::default();
        for it in items {
            if hidden_uids.contains(&it.author_uid) {
                continue;
            }
            let op = it.opacity(t_us);
            if op <= 0.001 {
                continue;
            }
            match it.shape {
                ReplayShape::Stroke { kind, points } => {
                    if points.len() >= 2 {
                        out.strokes.push(EvaluatedStroke {
                            author_uid: it.author_uid,
                            color: it.color,
                            opacity: op,
                            kind,
                            points,
                        });
                    }
                }
                ReplayShape::Text { u, v, text } => {
                    if !text.is_empty() {
                        out.texts.push(EvaluatedText {
                            author_uid: it.author_uid,
                            color: it.color,
                            opacity: op,
                            u,
                            v,
                            text,
                        });
                    }
                }
            }
        }

        let mut laser_uids: Vec<i64> = lasers.keys().copied().collect();
        laser_uids.sort_unstable();
        for uid in laser_uids {
            if hidden_uids.contains(&uid) {
                continue;
            }
            let Some(trail) = lasers.get(&uid) else { continue };
            let holding = trail.ended_at.is_none();
            let last_idx = trail.points.len().saturating_sub(1);
            let pts: Vec<(f32, f32, f32)> = trail
                .points
                .iter()
                .enumerate()
                .filter_map(|(idx, &(u, v, ts))| {
                    let elapsed = t_us - ts;
                    if elapsed < 0 {
                        return None;
                    }
                    if holding && idx == last_idx && elapsed < LASER_HOLD_TIMEOUT_US {
                        return Some((u, v, 1.0));
                    }
                    if elapsed >= LASER_TTL_US {
                        return None;
                    }
                    let alpha = (1.0 - (elapsed as f32 / LASER_TTL_US as f32)).clamp(0.0, 1.0);
                    Some((u, v, alpha))
                })
                .collect();
            if !pts.is_empty() {
                out.lasers.push(EvaluatedLaser {
                    author_uid: uid,
                    color: trail.color,
                    points: pts,
                });
            }
        }

        out
    }

    /// True if at least one visible stroke, text note, or laser pointer appears
    /// anywhere inside `[start_us, end_us]` (sampled every 250 ms + at every event
    /// timestamp) when excluding `hidden_uids`.
    pub fn has_visible_content_in_range(
        &self,
        start_us: i64,
        end_us: i64,
        hidden_uids: &HashSet<i64>,
    ) -> bool {
        if self.events.is_empty() || end_us < start_us {
            return false;
        }
        // Check endpoints and every 250 ms.
        let mut t = start_us;
        while t <= end_us {
            if !self.evaluate_at(t, hidden_uids).is_empty() {
                return true;
            }
            t += 250_000;
        }
        if !self.evaluate_at(end_us, hidden_uids).is_empty() {
            return true;
        }
        // Also check right at any event timestamp inside the range (catches quick lasers).
        for (pts_us, _, _) in &self.events {
            if *pts_us >= start_us && *pts_us <= end_us {
                if !self.evaluate_at(*pts_us, hidden_uids).is_empty() {
                    return true;
                }
            }
        }
        false
    }
}

fn enforce_item_caps(items: &mut Vec<ReplayItem>, author_uid: i64) {
    let mut author_count = items.iter().filter(|it| it.author_uid == author_uid).count();
    while author_count > MAX_ITEMS_PER_AUTHOR {
        if let Some(pos) = items.iter().position(|it| it.author_uid == author_uid) {
            items.remove(pos);
            author_count -= 1;
        } else {
            break;
        }
    }
    while items.len() > MAX_ITEMS_PER_BOARD {
        items.remove(0);
    }
}

/// Compute per-annotator summaries (including authors of pre-clip pinned shapes
/// that remain visible inside `0..=duration_ms`).
pub fn compute_annotators(
    events: &[ClipAnnotationEvent],
    duration_ms: u64,
    own_uid: i64,
) -> Vec<ClipAnnotatorInfo> {
    if events.is_empty() {
        return Vec::new();
    }
    let timeline = AnnotationTimeline::from_events(events);
    let empty_hidden = HashSet::new();

    // Count authored visual events per UID + sample visibility spans over [0, duration_ms].
    let mut counts: BTreeMap<i64, u32> = BTreeMap::new();
    let mut active_ms: BTreeMap<i64, Vec<u64>> = BTreeMap::new();

    for ev in events {
        let Some(msg) = AnnotationMsg::decode(&ev.body) else { continue };
        match msg {
            AnnotationMsg::LaserMove { .. }
            | AnnotationMsg::StrokeUpdate { .. }
            | AnnotationMsg::StrokeAppend { .. }
            | AnnotationMsg::TextNote { .. } => {
                if ev.from_uid > 0 && ev.pts_us >= 0 {
                    *counts.entry(ev.from_uid).or_insert(0) += 1;
                }
            }
            AnnotationMsg::SyncSnapshot { items } => {
                for it in items {
                    if it.author_uid > 0 {
                        *counts.entry(it.author_uid).or_insert(0) += 1;
                    }
                }
            }
            _ => {}
        }
    }

    // Sample board every 250 ms across [0, duration_ms] so pinned pre-clip authors
    // and active fade spans are detected accurately.
    let step_ms: u64 = 250;
    let mut ms: u64 = 0;
    loop {
        let frame = timeline.evaluate_at((ms as i64) * 1000, &empty_hidden);
        let mut seen_this_tick: HashSet<i64> = HashSet::new();
        for s in &frame.strokes {
            seen_this_tick.insert(s.author_uid);
        }
        for t in &frame.texts {
            seen_this_tick.insert(t.author_uid);
        }
        for l in &frame.lasers {
            seen_this_tick.insert(l.author_uid);
        }
        for uid in seen_this_tick {
            if uid > 0 {
                active_ms.entry(uid).or_default().push(ms);
                counts.entry(uid).or_insert(1);
            }
        }
        if ms >= duration_ms {
            break;
        }
        ms = (ms + step_ms).min(duration_ms);
    }

    let mut out = Vec::with_capacity(active_ms.len());
    for (uid, times) in active_ms {
        let mut spans: Vec<SpeechSpan> = Vec::new();
        for t in times {
            let end = (t + step_ms).min(duration_ms);
            if let Some(last) = spans.last_mut() {
                if t <= last.end_ms + ACTIVITY_SPAN_MERGE_GAP_MS {
                    last.end_ms = last.end_ms.max(end);
                    continue;
                }
            }
            spans.push(SpeechSpan { start_ms: t, end_ms: end });
        }
        out.push(ClipAnnotatorInfo {
            uid,
            is_self: own_uid > 0 && uid == own_uid,
            event_count: counts.get(&uid).copied().unwrap_or(1),
            spans,
        });
    }
    out
}

/// Trim a list of annotation events to `[actual_start_us, actual_end_us]`, shifting
/// timestamps by `-actual_start_us` and preserving pre-clip events (`pts_us < actual_start_us`)
/// so pinned/fading drawings already visible at `actual_start_us` stay intact.
pub fn slice_annotations_for_trim(
    events: &[ClipAnnotationEvent],
    actual_start_us: i64,
    actual_end_us: i64,
    hidden_uids: &HashSet<i64>,
) -> Vec<ClipAnnotationEvent> {
    events
        .iter()
        .filter(|ev| ev.pts_us <= actual_end_us && !hidden_uids.contains(&ev.from_uid))
        .map(|ev| ClipAnnotationEvent {
            pts_us: ev.pts_us - actual_start_us,
            from_uid: ev.from_uid,
            body: ev.body.clone(),
        })
        .collect()
}

// ── Anti-Aliased Pure-Rust Software Rasterizer (RGBA) ────────────────────────────────────────

#[inline]
fn blend_pixel(rgba: &mut [u8], width: usize, x: i32, y: i32, r: u8, g: u8, b: u8, alpha: f32) {
    if alpha <= 0.002 {
        return;
    }
    let a = alpha.clamp(0.0, 1.0);
    let idx = (y as usize * width + x as usize) * 4;
    let inv = 1.0 - a;
    rgba[idx] = (r as f32 * a + rgba[idx] as f32 * inv + 0.5) as u8;
    rgba[idx + 1] = (g as f32 * a + rgba[idx + 1] as f32 * inv + 0.5) as u8;
    rgba[idx + 2] = (b as f32 * a + rgba[idx + 2] as f32 * inv + 0.5) as u8;
    rgba[idx + 3] = 255;
}

/// Anti-aliased capsule (thick line segment with smooth rounded endpoints).
fn draw_aa_segment(
    rgba: &mut [u8],
    w: i32,
    h: i32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    rgb: (u8, u8, u8),
    alpha: f32,
) {
    if alpha <= 0.002 || radius <= 0.0 {
        return;
    }
    let pad = radius + 1.5;
    let min_x = ((x0.min(x1) - pad).floor() as i32).max(0);
    let max_x = ((x0.max(x1) + pad).ceil() as i32).min(w - 1);
    let min_y = ((y0.min(y1) - pad).floor() as i32).max(0);
    let max_y = ((y0.max(y1) + pad).ceil() as i32).min(h - 1);
    if min_x > max_x || min_y > max_y {
        return;
    }
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len_sq = dx * dx + dy * dy;
    let uw = w as usize;

    for y in min_y..=max_y {
        let py = y as f32 + 0.5;
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let t = if len_sq <= 1e-6 {
                0.0
            } else {
                (((px - x0) * dx + (py - y0) * dy) / len_sq).clamp(0.0, 1.0)
            };
            let cx = x0 + t * dx;
            let cy = y0 + t * dy;
            let dist = ((px - cx) * (px - cx) + (py - cy) * (py - cy)).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(rgba, uw, x, y, rgb.0, rgb.1, rgb.2, alpha * cov);
            }
        }
    }
}

/// Anti-aliased filled disc with optional crisp border ring.
fn draw_aa_circle(
    rgba: &mut [u8],
    w: i32,
    h: i32,
    cx: f32,
    cy: f32,
    radius: f32,
    fill_rgb: (u8, u8, u8),
    fill_alpha: f32,
    border_width: f32,
    border_rgb: (u8, u8, u8),
    border_alpha: f32,
) {
    let pad = radius + 1.5;
    let min_x = ((cx - pad).floor() as i32).max(0);
    let max_x = ((cx + pad).ceil() as i32).min(w - 1);
    let min_y = ((cy - pad).floor() as i32).max(0);
    let max_y = ((cy + pad).ceil() as i32).min(h - 1);
    if min_x > max_x || min_y > max_y {
        return;
    }
    let inner_r = (radius - border_width).max(0.0);
    let uw = w as usize;

    for y in min_y..=max_y {
        let dy = (y as f32 + 0.5) - cy;
        for x in min_x..=max_x {
            let dx = (x as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let outer_cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if outer_cov <= 0.0 {
                continue;
            }
            if border_width > 0.0 && border_alpha > 0.002 {
                let inner_cov = (inner_r + 0.5 - dist).clamp(0.0, 1.0);
                let ring_cov = (outer_cov - inner_cov).max(0.0);
                if inner_cov > 0.0 && fill_alpha > 0.002 {
                    blend_pixel(rgba, uw, x, y, fill_rgb.0, fill_rgb.1, fill_rgb.2, fill_alpha * inner_cov);
                }
                if ring_cov > 0.0 {
                    blend_pixel(rgba, uw, x, y, border_rgb.0, border_rgb.1, border_rgb.2, border_alpha * ring_cov);
                }
            } else if fill_alpha > 0.002 {
                blend_pixel(rgba, uw, x, y, fill_rgb.0, fill_rgb.1, fill_rgb.2, fill_alpha * outer_cov);
            }
        }
    }
}

/// Anti-aliased filled triangle (arrowheads).
fn draw_aa_triangle(
    rgba: &mut [u8],
    w: i32,
    h: i32,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    rgb: (u8, u8, u8),
    alpha: f32,
) {
    if alpha <= 0.002 {
        return;
    }
    let min_x = (p0.0.min(p1.0).min(p2.0).floor() as i32 - 1).max(0);
    let max_x = (p0.0.max(p1.0).max(p2.0).ceil() as i32 + 1).min(w - 1);
    let min_y = (p0.1.min(p1.1).min(p2.1).floor() as i32 - 1).max(0);
    let max_y = (p0.1.max(p1.1).max(p2.1).ceil() as i32 + 1).min(h - 1);
    if min_x > max_x || min_y > max_y {
        return;
    }
    // Ensure consistent winding.
    let area = (p1.0 - p0.0) * (p2.1 - p0.1) - (p2.0 - p0.0) * (p1.1 - p0.1);
    if area.abs() < 1e-4 {
        return;
    }
    let sign = if area > 0.0 { 1.0 } else { -1.0 };
    let edges = [(p0, p1), (p1, p2), (p2, p0)];
    let edge_norms: [(f32, f32, f32); 3] = edges.map(|(a, b)| {
        let ex = b.0 - a.0;
        let ey = b.1 - a.1;
        let len = (ex * ex + ey * ey).sqrt().max(1e-5);
        (ex / len, ey / len, sign)
    });
    let uw = w as usize;

    for y in min_y..=max_y {
        let py = y as f32 + 0.5;
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let mut min_signed = f32::INFINITY;
            for (i, &(a, _)) in edges.iter().enumerate() {
                let (ux, uy, s) = edge_norms[i];
                let d = ((px - a.0) * uy - (py - a.1) * ux) * -s;
                if d < min_signed {
                    min_signed = d;
                }
            }
            let cov = (min_signed + 0.5).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(rgba, uw, x, y, rgb.0, rgb.1, rgb.2, alpha * cov);
            }
        }
    }
}

/// Anti-aliased rounded rectangle with translucent fill + crisp border (boxes & text pills).
#[allow(clippy::too_many_arguments)]
fn draw_aa_rounded_rect(
    rgba: &mut [u8],
    w: i32,
    h: i32,
    left: f32,
    top: f32,
    rw: f32,
    rh: f32,
    corner_r: f32,
    fill_rgb: (u8, u8, u8),
    fill_alpha: f32,
    border_w: f32,
    border_rgb: (u8, u8, u8),
    border_alpha: f32,
) {
    if rw < 1.0 || rh < 1.0 {
        return;
    }
    let r = corner_r.min(rw * 0.5).min(rh * 0.5).max(0.0);
    let min_x = ((left - 1.5).floor() as i32).max(0);
    let max_x = ((left + rw + 1.5).ceil() as i32).min(w - 1);
    let min_y = ((top - 1.5).floor() as i32).max(0);
    let max_y = ((top + rh + 1.5).ceil() as i32).min(h - 1);
    if min_x > max_x || min_y > max_y {
        return;
    }
    let cx = left + rw * 0.5;
    let cy = top + rh * 0.5;
    let hx = rw * 0.5 - r;
    let hy = rh * 0.5 - r;
    let uw = w as usize;

    for y in min_y..=max_y {
        let qy = ((y as f32 + 0.5) - cy).abs() - hy;
        for x in min_x..=max_x {
            let qx = ((x as f32 + 0.5) - cx).abs() - hx;
            let out_d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
            let in_d = qx.max(qy).min(0.0);
            let sdf = out_d + in_d - r; // <= 0 inside rounded rect

            let outer_cov = (0.5 - sdf).clamp(0.0, 1.0);
            if outer_cov <= 0.0 {
                continue;
            }
            if border_w > 0.0 && border_alpha > 0.002 {
                let inner_cov = (0.5 - (sdf + border_w)).clamp(0.0, 1.0);
                let ring_cov = (outer_cov - inner_cov).max(0.0);
                if inner_cov > 0.0 && fill_alpha > 0.002 {
                    blend_pixel(rgba, uw, x, y, fill_rgb.0, fill_rgb.1, fill_rgb.2, fill_alpha * inner_cov);
                }
                if ring_cov > 0.0 {
                    blend_pixel(rgba, uw, x, y, border_rgb.0, border_rgb.1, border_rgb.2, border_alpha * ring_cov);
                }
            } else if fill_alpha > 0.002 {
                blend_pixel(rgba, uw, x, y, fill_rgb.0, fill_rgb.1, fill_rgb.2, fill_alpha * outer_cov);
            }
        }
    }
}

/// Compact built-in 5×7 bitmap glyphs for printable ASCII (32..=126) so burned-in
/// `TextNote` callout pills work reliably on every OS with zero external font files.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '"' => [0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00],
        '#' => [0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00],
        '$' => [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
        '%' => [0x19, 0x19, 0x02, 0x04, 0x08, 0x13, 0x13],
        '&' => [0x0C, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0D],
        '\'' => [0x04, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '*' => [0x00, 0x04, 0x15, 0x0E, 0x15, 0x04, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x06],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x06, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        ':' => [0x00, 0x06, 0x06, 0x00, 0x06, 0x06, 0x00],
        ';' => [0x00, 0x06, 0x06, 0x00, 0x06, 0x04, 0x08],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        '?' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
        '@' => [0x0E, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0E],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        '\\' => [0x10, 0x10, 0x08, 0x04, 0x02, 0x01, 0x01],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        '^' => [0x04, 0x0A, 0x11, 0x00, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '`' => [0x08, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        'a' => [0x00, 0x00, 0x0E, 0x01, 0x0F, 0x11, 0x0F],
        'b' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x1E],
        'c' => [0x00, 0x00, 0x0E, 0x10, 0x10, 0x11, 0x0E],
        'd' => [0x01, 0x01, 0x0F, 0x11, 0x11, 0x11, 0x0F],
        'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        'f' => [0x06, 0x08, 0x1E, 0x08, 0x08, 0x08, 0x08],
        'g' => [0x00, 0x0F, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        'h' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x11],
        'i' => [0x04, 0x00, 0x0C, 0x04, 0x04, 0x04, 0x0E],
        'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0C],
        'k' => [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
        'l' => [0x0C, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x15, 0x15],
        'n' => [0x00, 0x00, 0x1E, 0x11, 0x11, 0x11, 0x11],
        'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        'p' => [0x00, 0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10],
        'q' => [0x00, 0x0F, 0x11, 0x11, 0x0F, 0x01, 0x01],
        'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        's' => [0x00, 0x00, 0x0F, 0x10, 0x0E, 0x01, 0x1E],
        't' => [0x08, 0x08, 0x1E, 0x08, 0x08, 0x09, 0x06],
        'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0D],
        'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'w' => [0x00, 0x00, 0x11, 0x11, 0x15, 0x15, 0x0A],
        'x' => [0x00, 0x00, 0x11, 0x0A, 0x04, 0x0A, 0x11],
        'y' => [0x00, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'z' => [0x00, 0x00, 0x1F, 0x02, 0x04, 0x08, 0x1F],
        '{' => [0x02, 0x04, 0x04, 0x08, 0x04, 0x04, 0x02],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '}' => [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
        '~' => [0x00, 0x08, 0x15, 0x02, 0x00, 0x00, 0x00],
        _ => [0x1F, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1F],
    }
}

fn draw_bitmap_text(
    rgba: &mut [u8],
    w: i32,
    h: i32,
    start_x: i32,
    start_y: i32,
    pixel_scale: i32,
    text: &str,
    rgb: (u8, u8, u8),
    alpha: f32,
) {
    let s = pixel_scale.max(1);
    let advance = 6 * s;
    let uw = w as usize;
    for (ci, ch) in text.chars().enumerate() {
        let gx = start_x + (ci as i32) * advance;
        if gx >= w {
            break;
        }
        let rows = glyph_5x7(ch);
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits & (1 << (4 - rx))) == 0 {
                    continue;
                }
                let bx = gx + rx * s;
                let by = start_y + (ry as i32) * s;
                for dy in 0..s {
                    let py = by + dy;
                    if py < 0 || py >= h {
                        continue;
                    }
                    for dx in 0..s {
                        let px = bx + dx;
                        if px >= 0 && px < w {
                            blend_pixel(rgba, uw, px, py, rgb.0, rgb.1, rgb.2, alpha);
                        }
                    }
                }
            }
        }
    }
}

/// Composite an [`EvaluatedAnnotationFrame`] onto an tightly-packed RGBA8 buffer
/// of `(width, height)`. Returns `true` if anything was drawn.
pub fn rasterize_annotations_rgba(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    frame: &EvaluatedAnnotationFrame,
) -> bool {
    if frame.is_empty() || width == 0 || height == 0 {
        return false;
    }
    let expected = (width as usize) * (height as usize) * 4;
    if rgba.len() < expected {
        return false;
    }

    let fw = width as f32;
    let fh = height as f32;
    let iw = width as i32;
    let ih = height as i32;
    // Scale visual thickness gracefully from 320p up to 2160p (720p = 1.0x).
    let scale = (fh / 720.0).clamp(0.55, 3.0);

    // 1. Strokes (Pen, Arrow, Box)
    for st in &frame.strokes {
        let rgb = palette_rgb(st.color);
        let op = st.opacity;
        match st.kind {
            StrokeKind::Pen => {
                if st.points.len() < 2 {
                    continue;
                }
                // Contrast dark halo pass
                for win in st.points.windows(2) {
                    let (x0, y0) = (win[0].0 * fw, win[0].1 * fh);
                    let (x1, y1) = (win[1].0 * fw, win[1].1 * fh);
                    draw_aa_segment(rgba, iw, ih, x0, y0, x1, y1, 2.8 * scale, (0, 0, 0), 0.55 * op);
                }
                // Colored ink pass
                for win in st.points.windows(2) {
                    let (x0, y0) = (win[0].0 * fw, win[0].1 * fh);
                    let (x1, y1) = (win[1].0 * fw, win[1].1 * fh);
                    draw_aa_segment(rgba, iw, ih, x0, y0, x1, y1, 1.55 * scale, rgb, op);
                }
            }
            StrokeKind::Arrow => {
                if st.points.len() < 2 {
                    continue;
                }
                let (x0, y0) = (st.points[0].0 * fw, st.points[0].1 * fh);
                let (x1, y1) = (
                    st.points[st.points.len() - 1].0 * fw,
                    st.points[st.points.len() - 1].1 * fh,
                );
                let dx = x1 - x0;
                let dy = y1 - y0;
                let len = (dx * dx + dy * dy).sqrt();
                if len < 3.0 {
                    continue;
                }
                let ux = dx / len;
                let uy = dy / len;
                let head = (15.0 * scale).min(len * 0.45);
                let wing = head * 0.55;
                let bx = x1 - ux * head;
                let by = y1 - uy * head;
                let px_v = -uy * wing;
                let py_v = ux * wing;

                draw_aa_segment(rgba, iw, ih, x0, y0, bx, by, 2.8 * scale, (0, 0, 0), 0.55 * op);
                draw_aa_segment(rgba, iw, ih, x0, y0, bx, by, 1.55 * scale, rgb, op);
                draw_aa_triangle(
                    rgba,
                    iw,
                    ih,
                    (x1, y1),
                    (bx + px_v, by + py_v),
                    (bx - px_v, by - py_v),
                    rgb,
                    op,
                );
            }
            StrokeKind::Box => {
                if st.points.len() < 2 {
                    continue;
                }
                let (x0, y0) = (st.points[0].0 * fw, st.points[0].1 * fh);
                let (x1, y1) = (
                    st.points[st.points.len() - 1].0 * fw,
                    st.points[st.points.len() - 1].1 * fh,
                );
                let left = x0.min(x1);
                let top = y0.min(y1);
                let rw = (x1 - x0).abs();
                let rh = (y1 - y0).abs();
                draw_aa_rounded_rect(
                    rgba,
                    iw,
                    ih,
                    left,
                    top,
                    rw,
                    rh,
                    5.0 * scale,
                    rgb,
                    0.12 * op,
                    2.6 * scale,
                    rgb,
                    op,
                );
            }
        }
    }

    // 2. Laser comet trails + glowing head dot
    for laser in &frame.lasers {
        let rgb = palette_rgb(laser.color);
        for win in laser.points.windows(2) {
            let (x0, y0, a0) = (win[0].0 * fw, win[0].1 * fh, win[0].2);
            let (x1, y1, a1) = (win[1].0 * fw, win[1].1 * fh, win[1].2);
            let a_mid = (a0 + a1) * 0.5;
            let rad = (0.85 + 1.85 * a_mid) * scale;
            draw_aa_segment(rgba, iw, ih, x0, y0, x1, y1, rad, rgb, a_mid * 0.85);
        }
        if let Some(&(u, v, alpha)) = laser.points.last() {
            let (cx, cy) = (u * fw, v * fh);
            draw_aa_circle(
                rgba,
                iw,
                ih,
                cx,
                cy,
                9.5 * scale,
                rgb,
                0.32 * alpha,
                0.0,
                rgb,
                0.0,
            );
            draw_aa_circle(
                rgba,
                iw,
                ih,
                cx,
                cy,
                4.8 * scale,
                (255, 255, 255),
                alpha,
                2.0 * scale,
                rgb,
                alpha,
            );
        }
    }

    // 3. Text callout pills
    let text_scale = (scale * 1.8).round().clamp(1.0, 5.0) as i32;
    let pad_x = (8.0 * scale).round();
    let pad_y = (5.0 * scale).round();
    for note in &frame.texts {
        let rgb = palette_rgb(note.color);
        let op = note.opacity;
        let char_count = note.text.chars().count().clamp(1, 48);
        let text_w = (char_count as i32 * 6 * text_scale - text_scale).max(1) as f32;
        let text_h = (7 * text_scale) as f32;
        let pill_w = text_w + pad_x * 2.0;
        let pill_h = text_h + pad_y * 2.0;
        let left = (note.u * fw).clamp(8.0, (fw - pill_w - 8.0).max(8.0));
        let top = (note.v * fh).clamp(8.0, (fh - pill_h - 8.0).max(8.0));

        draw_aa_rounded_rect(
            rgba,
            iw,
            ih,
            left,
            top,
            pill_w,
            pill_h,
            6.0 * scale,
            (12, 14, 22),
            0.86 * op,
            (1.4 * scale).max(1.0),
            rgb,
            0.85 * op,
        );
        let shown: String = note.text.chars().take(48).collect();
        draw_bitmap_text(
            rgba,
            iw,
            ih,
            (left + pad_x).round() as i32,
            (top + pad_y).round() as i32,
            text_scale,
            &shown,
            (245, 247, 250),
            0.96 * op,
        );
    }

    true
}

// ── FFmpeg Burn-In Video Export (Windows & Linux) ────────────────────────────────────────────

/// Decode `[start_us, end_us]` from `source_mp4`, burn active annotations onto
/// frames using [`rasterize_annotations_rgba`], re-encode via the best available
/// hardware or software FFmpeg encoder, and mux with `audio_tracks` into `dest_mp4`.
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn burn_in_annotations_mp4(
    source_mp4: &Path,
    dest_mp4: &Path,
    start_us: u64,
    end_us: u64,
    timeline: &AnnotationTimeline,
    hidden_uids: &HashSet<i64>,
    audio_tracks: &[OpusAudioTrack],
) -> Result<(u64, Vec<u64>), String> {
    use ffmpeg_next as ff;
    use ff::software::scaling::{Context as ScaleCtx, Flags as ScaleFlags};

    ff::init().map_err(|e| format!("FFmpeg init failed: {e}"))?;

    let mut ictx = ff::format::input(source_mp4)
        .map_err(|e| format!("Failed to open source clip for annotation burn-in: {e}"))?;
    let stream = ictx
        .streams()
        .best(ff::media::Type::Video)
        .ok_or_else(|| "Source clip has no video stream.".to_string())?;
    let video_stream_idx = stream.index();
    let tb = stream.time_base();
    let avg_fps = {
        let r = stream.avg_frame_rate();
        if r.numerator() > 0 && r.denominator() > 0 {
            (r.numerator() as f64 / r.denominator() as f64).round().clamp(10.0, 120.0) as u32
        } else {
            60
        }
    };

    let dec_ctx = ff::codec::context::Context::from_parameters(stream.parameters())
        .map_err(|e| format!("Decoder context failed: {e}"))?;
    let mut decoder = dec_ctx
        .decoder()
        .video()
        .map_err(|e| format!("Video decoder open failed: {e}"))?;

    let src_w = decoder.width();
    let src_h = decoder.height();
    let enc_w = (src_w & !1).max(64);
    let enc_h = (src_h & !1).max(64);

    // Choose bitrate generously based on resolution & fps so burned-in clips stay crisp.
    let pixels_per_sec = (enc_w as u64) * (enc_h as u64) * (avg_fps as u64);
    let bitrate_kbps = ((pixels_per_sec / 12_000) as u32).clamp(4_000, 32_000);

    let (mut encoder, out_codec, enc_pix, extradata_prefix) =
        open_burn_in_encoder(enc_w, enc_h, avg_fps, bitrate_kbps)?;

    // Seek near start_us if trimming past the beginning.
    if start_us > 100_000 {
        let seek_ts = (start_us as i64).saturating_mul(ff::ffi::AV_TIME_BASE as i64) / 1_000_000;
        let _ = ictx.seek(seek_ts, ..seek_ts);
    }

    let mut to_rgba: Option<(ff::format::Pixel, ScaleCtx)> = None;
    let mut from_rgba = ScaleCtx::get(
        ff::format::Pixel::RGBA,
        enc_w,
        enc_h,
        enc_pix,
        enc_w,
        enc_h,
        ScaleFlags::BILINEAR,
    )
    .map_err(|e| format!("RGBA→encoder scaler failed: {e}"))?;
    let mut direct_scale: Option<(ff::format::Pixel, ScaleCtx)> = None;

    let mut decoded = ff::frame::Video::empty();
    let mut rgba_frame = ff::frame::Video::new(ff::format::Pixel::RGBA, enc_w, enc_h);
    let mut enc_frame = ff::frame::Video::new(enc_pix, enc_w, enc_h);
    let mut packed_rgba = vec![0u8; (enc_w as usize) * (enc_h as usize) * 4];

    let mut encoded_frames: Vec<VideoInputFrame> = Vec::new();
    let mut frame_index: i64 = 0;
    let start_i64 = start_us as i64;
    let end_i64 = end_us as i64;

    let pts_to_us = |pts: i64| -> i64 {
        let num = tb.numerator() as i128;
        let den = tb.denominator().max(1) as i128;
        ((pts as i128) * num * 1_000_000 / den) as i64
    };

    let drain_encoder = |enc: &mut ff::encoder::Video,
                         out: &mut Vec<VideoInputFrame>|
     -> Result<(), String> {
        let mut pkt = ff::Packet::empty();
        loop {
            match enc.receive_packet(&mut pkt) {
                Ok(()) => {
                    let data = pkt.data().unwrap_or(&[]);
                    if data.is_empty() {
                        continue;
                    }
                    let is_key = pkt.is_key();
                    let pts_us = pkt.pts().unwrap_or(0).max(0);
                    let final_bytes: Arc<[u8]> =
                        if is_key && !extradata_prefix.is_empty() && !starts_with_param_set(out_codec, data) {
                            let mut combined = Vec::with_capacity(extradata_prefix.len() + data.len());
                            combined.extend_from_slice(&extradata_prefix);
                            combined.extend_from_slice(data);
                            Arc::from(combined)
                        } else {
                            Arc::from(data)
                        };
                    out.push(VideoInputFrame {
                        pts_us,
                        is_keyframe: is_key,
                        data: final_bytes,
                        description: None,
                    });
                }
                Err(ff::Error::Other { errno }) if errno == ff::error::EAGAIN => break Ok(()),
                Err(ff::Error::Eof) => break Ok(()),
                Err(e) => break Err(format!("Burn-in encode packet failed: {e}")),
            }
        }
    };

    let mut process_decoded = |dec: &ff::frame::Video,
                               enc: &mut ff::encoder::Video,
                               out: &mut Vec<VideoInputFrame>|
     -> Result<bool, String> {
        let raw_pts = dec.pts().or_else(|| dec.timestamp()).unwrap_or(0);
        let frame_us = pts_to_us(raw_pts);
        if frame_us < start_i64 - 5_000 {
            return Ok(true);
        }
        if frame_us > end_i64 + 5_000 {
            return Ok(false);
        }

        let rel_us = (frame_us - start_i64).max(0);
        // Timeline events are relative to the full source clip `t = 0`, so evaluate at `frame_us`.
        let eval = timeline.evaluate_at(frame_us, hidden_uids);
        let src_fmt = dec.format();

        if !eval.is_empty() {
            let need_new = to_rgba.as_ref().is_none_or(|(f, _)| *f != src_fmt);
            if need_new {
                let ctx = ScaleCtx::get(src_fmt, dec.width(), dec.height(), ff::format::Pixel::RGBA, enc_w, enc_h, ScaleFlags::BILINEAR)
                    .map_err(|e| format!("Decoder→RGBA scaler failed: {e}"))?;
                to_rgba = Some((src_fmt, ctx));
            }
            to_rgba.as_mut().unwrap().1.run(dec, &mut rgba_frame)
                .map_err(|e| format!("RGB scale failed: {e}"))?;

            let stride = rgba_frame.stride(0);
            let row_bytes = (enc_w as usize) * 4;
            let src_data = rgba_frame.data(0);
            for y in 0..(enc_h as usize) {
                packed_rgba[y * row_bytes..(y + 1) * row_bytes]
                    .copy_from_slice(&src_data[y * stride..y * stride + row_bytes]);
            }

            rasterize_annotations_rgba(&mut packed_rgba, enc_w, enc_h, &eval);

            let dst_data = rgba_frame.data_mut(0);
            for y in 0..(enc_h as usize) {
                dst_data[y * stride..y * stride + row_bytes]
                    .copy_from_slice(&packed_rgba[y * row_bytes..(y + 1) * row_bytes]);
            }
            from_rgba
                .run(&rgba_frame, &mut enc_frame)
                .map_err(|e| format!("RGBA→YUV scale failed: {e}"))?;
        } else {
            let need_new = direct_scale.as_ref().is_none_or(|(f, _)| *f != src_fmt);
            if need_new {
                let ctx = ScaleCtx::get(src_fmt, dec.width(), dec.height(), enc_pix, enc_w, enc_h, ScaleFlags::BILINEAR)
                    .map_err(|e| format!("Direct YUV scaler failed: {e}"))?;
                direct_scale = Some((src_fmt, ctx));
            }
            direct_scale
                .as_mut()
                .unwrap()
                .1
                .run(dec, &mut enc_frame)
                .map_err(|e| format!("Direct YUV scale failed: {e}"))?;
        }

        enc_frame.set_pts(Some(rel_us));
        enc_frame.set_kind(if frame_index == 0 {
            ff::picture::Type::I
        } else {
            ff::picture::Type::None
        });
        frame_index += 1;
        enc.send_frame(&enc_frame)
            .map_err(|e| format!("Burn-in send_frame failed: {e}"))?;
        drain_encoder(enc, out)?;
        Ok(true)
    };

    let mut stop = false;
    for (st, pkt) in ictx.packets() {
        if st.index() != video_stream_idx {
            continue;
        }
        if decoder.send_packet(&pkt).is_err() {
            continue;
        }
        while decoder.receive_frame(&mut decoded).is_ok() {
            if !process_decoded(&decoded, &mut encoder, &mut encoded_frames)? {
                stop = true;
                break;
            }
        }
        if stop {
            break;
        }
    }
    if !stop {
        let _ = decoder.send_eof();
        while decoder.receive_frame(&mut decoded).is_ok() {
            if !process_decoded(&decoded, &mut encoder, &mut encoded_frames)? {
                break;
            }
        }
    }

    encoder
        .send_eof()
        .map_err(|e| format!("Burn-in encoder EOF failed: {e}"))?;
    drain_encoder(&mut encoder, &mut encoded_frames)?;

    if encoded_frames.is_empty() {
        return Err("Annotation burn-in produced no video frames.".into());
    }
    // Ensure timestamps are monotonic starting at 0.
    let base = encoded_frames[0].pts_us;
    for f in &mut encoded_frames {
        f.pts_us = (f.pts_us - base).max(0);
    }
    let keyframe_ms: Vec<u64> = encoded_frames
        .iter()
        .filter(|f| f.is_keyframe)
        .map(|f| (f.pts_us as u64) / 1000)
        .collect();

    let bytes = mp4_mux::write_mp4(dest_mp4, out_codec, enc_w, enc_h, &encoded_frames, audio_tracks)?;
    Ok((bytes, keyframe_ms))
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn burn_in_annotations_mp4(
    _source_mp4: &Path,
    _dest_mp4: &Path,
    _start_us: u64,
    _end_us: u64,
    _timeline: &AnnotationTimeline,
    _hidden_uids: &HashSet<i64>,
    _audio_tracks: &[OpusAudioTrack],
) -> Result<(u64, Vec<u64>), String> {
    Err("Annotation video burn-in is not yet supported on this platform.".into())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn starts_with_param_set(codec: ClipVideoCodec, data: &[u8]) -> bool {
    if matches!(codec, ClipVideoCodec::Av1) {
        return true;
    }
    let mut i = 0usize;
    let len = data.len();
    while i + 3 < len {
        let sc_len = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if i + 4 < len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            4
        } else {
            i += 1;
            continue;
        };
        let nal_idx = i + sc_len;
        if nal_idx < len {
            let hdr = data[nal_idx];
            match codec {
                ClipVideoCodec::H264 if (hdr & 0x1F) == 7 => return true,
                ClipVideoCodec::Hevc if ((hdr >> 1) & 0x3F) == 33 => return true,
                _ => {}
            }
        }
        i = nal_idx + 1;
    }
    false
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn open_burn_in_encoder(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
) -> Result<(ffmpeg_next::encoder::Video, ClipVideoCodec, ffmpeg_next::format::Pixel, Vec<u8>), String> {
    use ffmpeg_next as ff;

    let candidates: &[(&str, ClipVideoCodec, ff::format::Pixel, &[(&str, &str)])] = &[
        ("h264_nvenc", ClipVideoCodec::H264, ff::format::Pixel::NV12, &[("preset", "p4"), ("rc", "vbr")]),
        ("h264_amf", ClipVideoCodec::H264, ff::format::Pixel::NV12, &[("quality", "speed")]),
        ("h264_qsv", ClipVideoCodec::H264, ff::format::Pixel::NV12, &[("preset", "veryfast")]),
        ("h264_mf", ClipVideoCodec::H264, ff::format::Pixel::NV12, &[]),
        ("hevc_nvenc", ClipVideoCodec::Hevc, ff::format::Pixel::NV12, &[("preset", "p4"), ("rc", "vbr")]),
        ("hevc_amf", ClipVideoCodec::Hevc, ff::format::Pixel::NV12, &[("quality", "speed")]),
        ("hevc_qsv", ClipVideoCodec::Hevc, ff::format::Pixel::NV12, &[("preset", "veryfast")]),
        ("hevc_mf", ClipVideoCodec::Hevc, ff::format::Pixel::NV12, &[]),
        ("libx264", ClipVideoCodec::H264, ff::format::Pixel::YUV420P, &[("preset", "veryfast"), ("crf", "20")]),
        ("libsvtav1", ClipVideoCodec::Av1, ff::format::Pixel::YUV420P, &[("preset", "10"), ("crf", "30")]),
        ("libopenh264", ClipVideoCodec::H264, ff::format::Pixel::YUV420P, &[]),
    ];

    let mut errors = Vec::new();
    for &(name, clip_codec, pix_fmt, extra_opts) in candidates {
        let Some(codec) = ff::encoder::find_by_name(name) else {
            continue;
        };
        let mut ctx = match ff::codec::Context::new_with_codec(codec).encoder().video() {
            Ok(c) => c,
            Err(e) => {
                errors.push(format!("{name}: {e}"));
                continue;
            }
        };
        ctx.set_width(width);
        ctx.set_height(height);
        ctx.set_format(pix_fmt);
        ctx.set_frame_rate(Some(ff::Rational::new(fps as i32, 1)));
        // Microsecond time base matches `VideoInputFrame.pts_us` directly!
        ctx.set_time_base(ff::Rational::new(1, 1_000_000));
        ctx.set_bit_rate((bitrate_kbps as usize) * 1000);
        ctx.set_max_bit_rate((bitrate_kbps as usize) * 1500);
        ctx.set_gop(fps.saturating_mul(2).max(30));
        ctx.set_max_b_frames(0);
        ctx.set_colorspace(ff::color::Space::BT709);
        ctx.set_color_range(ff::color::Range::MPEG);

        let mut opts = ff::Dictionary::new();
        for &(k, v) in extra_opts {
            opts.set(k, v);
        }
        match ctx.open_with(opts) {
            Ok(opened) => {
                // Capture Annex B extradata if the encoder placed SPS/PPS there.
                let extradata = unsafe {
                    let p = opened.as_ptr();
                    if !(*p).extradata.is_null() && (*p).extradata_size > 0 {
                        std::slice::from_raw_parts((*p).extradata, (*p).extradata_size as usize).to_vec()
                    } else {
                        Vec::new()
                    }
                };
                log::info!(
                    "[clips] annotation burn-in encoder: {name} ({width}x{height}@{fps}fps, {bitrate_kbps} kbps)"
                );
                return Ok((opened, clip_codec, pix_fmt, extradata));
            }
            Err(e) => {
                errors.push(format!("{name}: {e}"));
            }
        }
    }

    Err(format!(
        "No usable FFmpeg video encoder found for annotation burn-in ({}).",
        errors.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_replays_strokes_lasers_preclip_pinned_and_per_user_hiding() {
        let evs = vec![
            // Pre-clip pinned box by user 10 (drawn 30 s before clip start)
            ClipAnnotationEvent {
                pts_us: -30_000_000,
                from_uid: 10,
                body: AnnotationMsg::StrokeUpdate {
                    id: 1,
                    kind: StrokeKind::Box,
                    pinned: true,
                    finished: true,
                    color: 0,
                    points: vec![(0.1, 0.1), (0.4, 0.4)],
                }
                .encode(),
            },
            // Pre-clip non-pinned pen by user 10 (drawn 20 s before clip start -> expired by t=0)
            ClipAnnotationEvent {
                pts_us: -20_000_000,
                from_uid: 10,
                body: AnnotationMsg::StrokeUpdate {
                    id: 2,
                    kind: StrokeKind::Pen,
                    pinned: false,
                    finished: true,
                    color: 1,
                    points: vec![(0.2, 0.2), (0.3, 0.3)],
                }
                .encode(),
            },
            // Mid-clip laser + text note by user 20 at t = 1.0 s
            ClipAnnotationEvent {
                pts_us: 1_000_000,
                from_uid: 20,
                body: AnnotationMsg::LaserMove { u: 0.5, v: 0.5, color: 2 }.encode(),
            },
            ClipAnnotationEvent {
                pts_us: 1_100_000,
                from_uid: 20,
                body: AnnotationMsg::TextNote {
                    id: 9,
                    pinned: false,
                    color: 3,
                    u: 0.6,
                    v: 0.2,
                    text: "Nice shot!".into(),
                }
                .encode(),
            },
        ];

        let tl = AnnotationTimeline::from_events(&evs);
        let none_hidden = HashSet::new();

        // At t = 0: only pre-clip pinned box survives; expired non-pinned pen is gone.
        let f0 = tl.evaluate_at(0, &none_hidden);
        assert_eq!(f0.strokes.len(), 1);
        assert_eq!(f0.strokes[0].author_uid, 10);
        assert!(f0.texts.is_empty());
        assert!(f0.lasers.is_empty());

        // At t = 1.2 s: pinned box + user 20 laser + text note all visible.
        let f1 = tl.evaluate_at(1_200_000, &none_hidden);
        assert_eq!(f1.strokes.len(), 1);
        assert_eq!(f1.texts.len(), 1);
        assert_eq!(f1.lasers.len(), 1);

        // Hiding user 10 removes the box while keeping user 20's laser & text!
        let hide_10: HashSet<i64> = [10].into_iter().collect();
        let f1_h = tl.evaluate_at(1_200_000, &hide_10);
        assert!(f1_h.strokes.is_empty());
        assert_eq!(f1_h.texts.len(), 1);
        assert_eq!(f1_h.lasers.len(), 1);

        // At t = 8.5 s: non-pinned text note (created at 1.1s, 6s hold + 1s fade) has faded out.
        let f_late = tl.evaluate_at(8_500_000, &none_hidden);
        assert_eq!(f_late.strokes.len(), 1);
        assert!(f_late.texts.is_empty());

        // Annotator summary finds both user 10 (pre-clip pinned) and user 20!
        let annotators = compute_annotators(&evs, 3000, 10);
        assert_eq!(annotators.len(), 2);
        assert!(annotators.iter().any(|a| a.uid == 10 && a.is_self));
        assert!(annotators.iter().any(|a| a.uid == 20 && !a.is_self));
    }

    #[test]
    fn rasterizer_draws_visible_pixels_for_all_shape_types() {
        let frame = EvaluatedAnnotationFrame {
            strokes: vec![
                EvaluatedStroke {
                    author_uid: 1,
                    color: 0,
                    opacity: 1.0,
                    kind: StrokeKind::Pen,
                    points: vec![(0.1, 0.2), (0.5, 0.2)],
                },
                EvaluatedStroke {
                    author_uid: 1,
                    color: 1,
                    opacity: 1.0,
                    kind: StrokeKind::Arrow,
                    points: vec![(0.2, 0.5), (0.7, 0.5)],
                },
                EvaluatedStroke {
                    author_uid: 1,
                    color: 2,
                    opacity: 1.0,
                    kind: StrokeKind::Box,
                    points: vec![(0.1, 0.6), (0.4, 0.9)],
                },
            ],
            texts: vec![EvaluatedText {
                author_uid: 1,
                color: 3,
                opacity: 1.0,
                u: 0.5,
                v: 0.7,
                text: "HELLO".into(),
            }],
            lasers: vec![EvaluatedLaser {
                author_uid: 1,
                color: 4,
                points: vec![(0.7, 0.2, 0.4), (0.85, 0.25, 1.0)],
            }],
        };
        let mut buf = vec![0u8; 320 * 240 * 4];
        assert!(rasterize_annotations_rgba(&mut buf, 320, 240, &frame));
        let non_black = buf.chunks_exact(4).filter(|p| p[0] > 0 || p[1] > 0 || p[2] > 0).count();
        assert!(non_black > 500, "expected substantial rasterized annotation coverage, got {non_black} pixels");
    }
}
