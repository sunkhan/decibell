//! Compact binary wire framing for E2EE live stream annotations.
//!
//! Coordinates are normalized to `[0.0, 1.0]²` in video-frame space and
//! quantized to `u16` (`0..=65535`) so every point takes 4 bytes. All messages
//! are E2EE-sealed under the voice channel's MLS `KeyRing` (`Kind::Annotation`)
//! or the DM call's `PluginCallCrypto` before touching either server.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static HOST_ANNOTATIONS_ENABLED: AtomicBool = AtomicBool::new(true);
static HOST_ANNOTATIONS_FRIENDS_ONLY: AtomicBool = AtomicBool::new(false);

pub fn set_host_policy(enabled: bool, friends_only: bool) {
    HOST_ANNOTATIONS_ENABLED.store(enabled, Ordering::Relaxed);
    HOST_ANNOTATIONS_FRIENDS_ONLY.store(friends_only, Ordering::Relaxed);
}

pub fn host_policy() -> (bool, bool) {
    (
        HOST_ANNOTATIONS_ENABLED.load(Ordering::Relaxed),
        HOST_ANNOTATIONS_FRIENDS_ONLY.load(Ordering::Relaxed),
    )
}

/// Wire format version byte.
pub const WIRE_VERSION: u8 = 1;
/// Hard ceiling on points in a single stroke packet (guards memory & CPU).
pub const MAX_STROKE_POINTS: usize = 256;
/// Hard ceiling on UTF-8 bytes in a text callout.
pub const MAX_TEXT_BYTES: usize = 160;
/// Hard ceiling on items decoded from a single `SyncSnapshot` packet.
pub const MAX_SYNC_ITEMS: usize = 256;
/// Target max encoded body size for each P2P UDP `SyncSnapshot` chunk
/// (fits cleanly inside `ANNOTATION_MAX_BODY = 1200`).
pub const SYNC_CHUNK_P2P_BYTES: usize = 1150;
/// Target max encoded body size for each community TCP `SyncSnapshot` chunk
/// (fits cleanly inside `MAX_SEALED_PAYLOAD = 16384` with MLS overhead).
pub const SYNC_CHUNK_COMMUNITY_BYTES: usize = 15_000;
/// Default conservative chunk target (fits both P2P UDP and community TCP).
pub const SYNC_CHUNK_TARGET_BYTES: usize = SYNC_CHUNK_P2P_BYTES;
/// Hard ceiling on sealed ciphertext bytes (matches server limit).
pub const MAX_SEALED_PAYLOAD: usize = 16_384;

/// Monotonic sequence counter for outbound `StreamAnnotation` packets.
pub fn next_seq() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[inline]
pub fn quantize(v: f32) -> u16 {
    (v.clamp(0.0, 1.0) * 65535.0).round() as u16
}

#[inline]
pub fn dequantize(q: u16) -> f32 {
    q as f32 / 65535.0
}

/// Strip control characters (`\n`, `\r`, `\0`, C0/C1) and Unicode bidi override/isolate
/// controls from untrusted `TextNote` payloads so a peer cannot inject giant multi-line
/// or direction-spoofed callouts.
pub fn sanitize_text_note(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{061C}'
                )
        })
        .collect()
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrokeKind {
    Pen = 0,
    Arrow = 1,
    Box = 2,
}

impl StrokeKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Pen),
            1 => Some(Self::Arrow),
            2 => Some(Self::Box),
            _ => None,
        }
    }
}

/// Shape payload inside a [`SyncSnapshotItem`].
#[derive(Clone, Debug, PartialEq)]
pub enum SyncSnapshotShape {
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

/// One finished board item carried inside [`AnnotationMsg::SyncSnapshot`],
/// preserving original authorship, item ID, and remaining fade lifetime.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncSnapshotItem {
    pub author_uid: i64,
    pub id: u32,
    pub color: u8,
    pub pinned: bool,
    /// Remaining visibility time in milliseconds (`0` when `pinned == true`).
    pub remaining_ms: u16,
    pub shape: SyncSnapshotShape,
}

/// Decoded E2EE live stream annotation message.
#[derive(Clone, Debug, PartialEq)]
pub enum AnnotationMsg {
    /// Live laser pointer sample in normalized frame coordinates.
    LaserMove { u: f32, v: f32, color: u8 },
    /// Sender released or hid their laser pointer.
    LaserEnd,
    /// In-progress or completed stroke (Pen polyline, Arrow `[start, end]`, or Box `[p0, p1]`).
    StrokeUpdate {
        id: u32,
        kind: StrokeKind,
        pinned: bool,
        finished: bool,
        color: u8,
        points: Vec<(f32, f32)>,
    },
    /// Placed text callout anchored at `(u, v)`.
    TextNote {
        id: u32,
        pinned: bool,
        color: u8,
        u: f32,
        v: f32,
        text: String,
    },
    /// Remove a single annotation item by ID (author undo or streamer moderation).
    RemoveItem { id: u32 },
    /// Remove all annotations belonging to `target_uid` (author self-clear or
    /// streamer clearing a blocked/muted viewer).
    ClearUser { target_uid: i64 },
    /// Streamer cleared every annotation on the board.
    ClearAll,
    /// Streamer unicast permission notice to one watcher (true = allowed, false = blocked).
    PermissionState { allowed: bool },
    /// Watcher joined/opened stream and requests pinned snapshot + permission check.
    RequestSync,
    /// Incremental pen point delta appended to an existing unfinished stroke
    /// (far smaller than re-sending the entire polyline every 33 ms).
    StrokeAppend {
        id: u32,
        points: Vec<(f32, f32)>,
    },
    /// Stream-owner batched snapshot for late joiners, preserving original
    /// `(author_uid, id, remaining_ms, pinned, color, shape)`.
    SyncSnapshot {
        items: Vec<SyncSnapshotItem>,
    },
}

const TAG_LASER_MOVE: u8 = 1;
const TAG_LASER_END: u8 = 2;
const TAG_STROKE_UPDATE: u8 = 3;
const TAG_TEXT_NOTE: u8 = 4;
const TAG_REMOVE_ITEM: u8 = 5;
const TAG_CLEAR_USER: u8 = 6;
const TAG_CLEAR_ALL: u8 = 7;
const TAG_PERMISSION_STATE: u8 = 8;
const TAG_REQUEST_SYNC: u8 = 9;
const TAG_STROKE_APPEND: u8 = 10;
const TAG_SYNC_SNAPSHOT: u8 = 11;

const FLAG_PINNED: u8 = 1 << 0;
const FLAG_FINISHED: u8 = 1 << 1;
const SYNC_FLAG_PINNED: u8 = 1 << 0;
const SYNC_FLAG_IS_TEXT: u8 = 1 << 1;

fn truncate_text(text: &str) -> &str {
    if text.len() <= MAX_TEXT_BYTES {
        return text;
    }
    let mut end = MAX_TEXT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn sync_item_encoded_len(item: &SyncSnapshotItem) -> usize {
    // author_uid(8) + id(4) + color(1) + flags(1) + remaining_ms(2) = 16
    16 + match &item.shape {
        SyncSnapshotShape::Stroke { points, .. } => 3 + points.len().min(MAX_STROKE_POINTS) * 4,
        SyncSnapshotShape::Text { text, .. } => 6 + truncate_text(text).len(),
    }
}

/// Pack `items` into one or more [`AnnotationMsg::SyncSnapshot`] chunks whose
/// encoded wire sizes each stay within `max_body_bytes` (e.g. [`SYNC_CHUNK_TARGET_BYTES`]).
pub fn pack_sync_snapshots(
    items: Vec<SyncSnapshotItem>,
    max_body_bytes: usize,
) -> Vec<AnnotationMsg> {
    if items.is_empty() {
        return Vec::new();
    }
    let limit = max_body_bytes.max(4);
    let mut chunks = Vec::new();
    let mut current: Vec<SyncSnapshotItem> = Vec::new();
    let mut cur_bytes: usize = 4; // version(1) + tag(1) + count(2)

    for item in items.into_iter().take(MAX_SYNC_ITEMS) {
        let sz = sync_item_encoded_len(&item);
        if !current.is_empty() && cur_bytes + sz > limit {
            chunks.push(AnnotationMsg::SyncSnapshot {
                items: std::mem::take(&mut current),
            });
            cur_bytes = 4;
        }
        cur_bytes += sz;
        current.push(item);
    }
    if !current.is_empty() {
        chunks.push(AnnotationMsg::SyncSnapshot { items: current });
    }
    chunks
}

impl AnnotationMsg {
    /// True for discrete state transitions that should be reliably delivered
    /// (with lightweight ACK + bounded retry over P2P UDP, and never shed under
    /// outbound queue backpressure). False for high-rate ephemeral updates
    /// (`LaserMove`, unfinished `StrokeUpdate`, and `StrokeAppend` deltas).
    pub fn is_reliable(&self) -> bool {
        !matches!(
            self,
            Self::LaserMove { .. }
                | Self::StrokeUpdate { finished: false, .. }
                | Self::StrokeAppend { .. }
        )
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(WIRE_VERSION);
        match self {
            Self::LaserMove { u, v, color } => {
                out.reserve(6);
                out.push(TAG_LASER_MOVE);
                out.extend_from_slice(&quantize(*u).to_le_bytes());
                out.extend_from_slice(&quantize(*v).to_le_bytes());
                out.push(*color);
            }
            Self::LaserEnd => {
                out.push(TAG_LASER_END);
            }
            Self::StrokeUpdate {
                id,
                kind,
                pinned,
                finished,
                color,
                points,
            } => {
                let count = points.len().min(MAX_STROKE_POINTS);
                out.reserve(10 + count * 4);
                out.push(TAG_STROKE_UPDATE);
                out.extend_from_slice(&id.to_le_bytes());
                out.push(*kind as u8);
                let flags = (if *pinned { FLAG_PINNED } else { 0 })
                    | (if *finished { FLAG_FINISHED } else { 0 });
                out.push(flags);
                out.push(*color);
                out.extend_from_slice(&(count as u16).to_le_bytes());
                for &(u, v) in &points[..count] {
                    out.extend_from_slice(&quantize(u).to_le_bytes());
                    out.extend_from_slice(&quantize(v).to_le_bytes());
                }
            }
            Self::TextNote {
                id,
                pinned,
                color,
                u,
                v,
                text,
            } => {
                let mut truncated = text.as_str();
                if truncated.len() > MAX_TEXT_BYTES {
                    let mut end = MAX_TEXT_BYTES;
                    while end > 0 && !truncated.is_char_boundary(end) {
                        end -= 1;
                    }
                    truncated = &truncated[..end];
                }
                let bytes = truncated.as_bytes();
                out.reserve(13 + bytes.len());
                out.push(TAG_TEXT_NOTE);
                out.extend_from_slice(&id.to_le_bytes());
                out.push(if *pinned { FLAG_PINNED } else { 0 });
                out.push(*color);
                out.extend_from_slice(&quantize(*u).to_le_bytes());
                out.extend_from_slice(&quantize(*v).to_le_bytes());
                out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
                out.extend_from_slice(bytes);
            }
            Self::RemoveItem { id } => {
                out.push(TAG_REMOVE_ITEM);
                out.extend_from_slice(&id.to_le_bytes());
            }
            Self::ClearUser { target_uid } => {
                out.push(TAG_CLEAR_USER);
                out.extend_from_slice(&target_uid.to_le_bytes());
            }
            Self::ClearAll => {
                out.push(TAG_CLEAR_ALL);
            }
            Self::PermissionState { allowed } => {
                out.push(TAG_PERMISSION_STATE);
                out.push(if *allowed { 1 } else { 0 });
            }
            Self::RequestSync => {
                out.push(TAG_REQUEST_SYNC);
            }
            Self::StrokeAppend { id, points } => {
                let count = points.len().min(MAX_STROKE_POINTS);
                out.reserve(7 + count * 4);
                out.push(TAG_STROKE_APPEND);
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(&(count as u16).to_le_bytes());
                for &(u, v) in &points[..count] {
                    out.extend_from_slice(&quantize(u).to_le_bytes());
                    out.extend_from_slice(&quantize(v).to_le_bytes());
                }
            }
            Self::SyncSnapshot { items } => {
                let count = items.len().min(MAX_SYNC_ITEMS);
                let total_est: usize = items[..count].iter().map(sync_item_encoded_len).sum();
                out.reserve(3 + total_est);
                out.push(TAG_SYNC_SNAPSHOT);
                out.extend_from_slice(&(count as u16).to_le_bytes());
                for item in &items[..count] {
                    out.extend_from_slice(&item.author_uid.to_le_bytes());
                    out.extend_from_slice(&item.id.to_le_bytes());
                    out.push(item.color);
                    let is_text = matches!(item.shape, SyncSnapshotShape::Text { .. });
                    let flags = (if item.pinned { SYNC_FLAG_PINNED } else { 0 })
                        | (if is_text { SYNC_FLAG_IS_TEXT } else { 0 });
                    out.push(flags);
                    out.extend_from_slice(&item.remaining_ms.to_le_bytes());
                    match &item.shape {
                        SyncSnapshotShape::Stroke { kind, points } => {
                            let pcount = points.len().min(MAX_STROKE_POINTS);
                            out.push(*kind as u8);
                            out.extend_from_slice(&(pcount as u16).to_le_bytes());
                            for &(u, v) in &points[..pcount] {
                                out.extend_from_slice(&quantize(u).to_le_bytes());
                                out.extend_from_slice(&quantize(v).to_le_bytes());
                            }
                        }
                        SyncSnapshotShape::Text { u, v, text } => {
                            let bytes = truncate_text(text).as_bytes();
                            out.extend_from_slice(&quantize(*u).to_le_bytes());
                            out.extend_from_slice(&quantize(*v).to_le_bytes());
                            out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
                            out.extend_from_slice(bytes);
                        }
                    }
                }
            }
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < 2 || buf[0] != WIRE_VERSION {
            return None;
        }
        let tag = buf[1];
        let body = &buf[2..];
        match tag {
            TAG_LASER_MOVE => {
                if body.len() != 5 {
                    return None;
                }
                let u = dequantize(u16::from_le_bytes([body[0], body[1]]));
                let v = dequantize(u16::from_le_bytes([body[2], body[3]]));
                Some(Self::LaserMove {
                    u,
                    v,
                    color: body[4],
                })
            }
            TAG_LASER_END => {
                if !body.is_empty() {
                    return None;
                }
                Some(Self::LaserEnd)
            }
            TAG_STROKE_UPDATE => {
                if body.len() < 9 {
                    return None;
                }
                let id = u32::from_le_bytes(body[0..4].try_into().ok()?);
                let kind = StrokeKind::from_u8(body[4])?;
                let flags = body[5];
                let color = body[6];
                let count = u16::from_le_bytes([body[7], body[8]]) as usize;
                if count > MAX_STROKE_POINTS || body.len() != 9 + count * 4 {
                    return None;
                }
                let mut points = Vec::with_capacity(count);
                let mut off = 9;
                for _ in 0..count {
                    let u = dequantize(u16::from_le_bytes([body[off], body[off + 1]]));
                    let v = dequantize(u16::from_le_bytes([body[off + 2], body[off + 3]]));
                    points.push((u, v));
                    off += 4;
                }
                Some(Self::StrokeUpdate {
                    id,
                    kind,
                    pinned: (flags & FLAG_PINNED) != 0,
                    finished: (flags & FLAG_FINISHED) != 0,
                    color,
                    points,
                })
            }
            TAG_TEXT_NOTE => {
                if body.len() < 12 {
                    return None;
                }
                let id = u32::from_le_bytes(body[0..4].try_into().ok()?);
                let flags = body[4];
                let color = body[5];
                let u = dequantize(u16::from_le_bytes([body[6], body[7]]));
                let v = dequantize(u16::from_le_bytes([body[8], body[9]]));
                let len = u16::from_le_bytes([body[10], body[11]]) as usize;
                if len > MAX_TEXT_BYTES || body.len() != 12 + len {
                    return None;
                }
                let raw = std::str::from_utf8(&body[12..12 + len]).ok()?;
                let text = sanitize_text_note(raw);
                Some(Self::TextNote {
                    id,
                    pinned: (flags & FLAG_PINNED) != 0,
                    color,
                    u,
                    v,
                    text,
                })
            }
            TAG_REMOVE_ITEM => {
                if body.len() != 4 {
                    return None;
                }
                Some(Self::RemoveItem {
                    id: u32::from_le_bytes(body[0..4].try_into().ok()?),
                })
            }
            TAG_CLEAR_USER => {
                if body.len() != 8 {
                    return None;
                }
                Some(Self::ClearUser {
                    target_uid: i64::from_le_bytes(body[0..8].try_into().ok()?),
                })
            }
            TAG_CLEAR_ALL => {
                if !body.is_empty() {
                    return None;
                }
                Some(Self::ClearAll)
            }
            TAG_PERMISSION_STATE => {
                if body.len() != 1 {
                    return None;
                }
                Some(Self::PermissionState {
                    allowed: body[0] != 0,
                })
            }
            TAG_REQUEST_SYNC => {
                if !body.is_empty() {
                    return None;
                }
                Some(Self::RequestSync)
            }
            TAG_STROKE_APPEND => {
                if body.len() < 6 {
                    return None;
                }
                let id = u32::from_le_bytes(body[0..4].try_into().ok()?);
                let count = u16::from_le_bytes([body[4], body[5]]) as usize;
                if count == 0 || count > MAX_STROKE_POINTS || body.len() != 6 + count * 4 {
                    return None;
                }
                let mut points = Vec::with_capacity(count);
                let mut off = 6;
                for _ in 0..count {
                    let u = dequantize(u16::from_le_bytes([body[off], body[off + 1]]));
                    let v = dequantize(u16::from_le_bytes([body[off + 2], body[off + 3]]));
                    points.push((u, v));
                    off += 4;
                }
                Some(Self::StrokeAppend { id, points })
            }
            TAG_SYNC_SNAPSHOT => {
                if body.len() < 2 {
                    return None;
                }
                let count = u16::from_le_bytes([body[0], body[1]]) as usize;
                if count > MAX_SYNC_ITEMS {
                    return None;
                }
                let mut off = 2;
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    if body.len().saturating_sub(off) < 16 {
                        return None;
                    }
                    let author_uid = i64::from_le_bytes(body[off..off + 8].try_into().ok()?);
                    let id = u32::from_le_bytes(body[off + 8..off + 12].try_into().ok()?);
                    let color = body[off + 12];
                    let flags = body[off + 13];
                    let remaining_ms = u16::from_le_bytes([body[off + 14], body[off + 15]]);
                    off += 16;
                    let pinned = (flags & SYNC_FLAG_PINNED) != 0;
                    let is_text = (flags & SYNC_FLAG_IS_TEXT) != 0;
                    let shape = if is_text {
                        if body.len().saturating_sub(off) < 6 {
                            return None;
                        }
                        let u = dequantize(u16::from_le_bytes([body[off], body[off + 1]]));
                        let v = dequantize(u16::from_le_bytes([body[off + 2], body[off + 3]]));
                        let tlen = u16::from_le_bytes([body[off + 4], body[off + 5]]) as usize;
                        off += 6;
                        if tlen > MAX_TEXT_BYTES || body.len().saturating_sub(off) < tlen {
                            return None;
                        }
                        let raw = std::str::from_utf8(&body[off..off + tlen]).ok()?;
                        off += tlen;
                        SyncSnapshotShape::Text {
                            u,
                            v,
                            text: sanitize_text_note(raw),
                        }
                    } else {
                        if body.len().saturating_sub(off) < 3 {
                            return None;
                        }
                        let kind = StrokeKind::from_u8(body[off])?;
                        let pcount = u16::from_le_bytes([body[off + 1], body[off + 2]]) as usize;
                        off += 3;
                        if pcount == 0
                            || pcount > MAX_STROKE_POINTS
                            || body.len().saturating_sub(off) < pcount * 4
                        {
                            return None;
                        }
                        let mut points = Vec::with_capacity(pcount);
                        for _ in 0..pcount {
                            let u = dequantize(u16::from_le_bytes([body[off], body[off + 1]]));
                            let v = dequantize(u16::from_le_bytes([body[off + 2], body[off + 3]]));
                            points.push((u, v));
                            off += 4;
                        }
                        SyncSnapshotShape::Stroke { kind, points }
                    };
                    items.push(SyncSnapshotItem {
                        author_uid,
                        id,
                        color,
                        pinned,
                        remaining_ms,
                        shape,
                    });
                }
                if off != body.len() {
                    return None;
                }
                Some(Self::SyncSnapshot { items })
            }
            _ => None,
        }
    }
}

/// Fast header inspection of an encoded `AnnotationMsg` body without full decoding:
/// returns `true` for discrete state-changing operations (reliable / non-sheddable)
/// and `false` for ephemeral `LaserMove`, unfinished `StrokeUpdate`, or `StrokeAppend`.
pub fn body_is_reliable(buf: &[u8]) -> bool {
    if buf.len() < 2 || buf[0] != WIRE_VERSION {
        return true;
    }
    match buf[1] {
        TAG_LASER_MOVE | TAG_STROKE_APPEND => false,
        TAG_STROKE_UPDATE => {
            // body = buf[2..]: id(4) + kind(1) + flags(1)
            buf.get(7).is_some_and(|&flags| (flags & FLAG_FINISHED) != 0)
        }
        _ => true,
    }
}

/// True when `buf` is an encoded [`AnnotationMsg::RequestSync`].
pub fn body_is_sync_request(buf: &[u8]) -> bool {
    buf.len() == 2 && buf[0] == WIRE_VERSION && buf[1] == TAG_REQUEST_SYNC
}

/// If `buf` is an encoded [`AnnotationMsg::PermissionState`], returns `Some(allowed)`.
pub fn body_permission_state(buf: &[u8]) -> Option<bool> {
    if buf.len() == 3 && buf[0] == WIRE_VERSION && buf[1] == TAG_PERMISSION_STATE {
        Some(buf[2] != 0)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotation_messages_round_trip_compactly() {
        let cases = vec![
            AnnotationMsg::LaserMove {
                u: 0.25,
                v: 0.75,
                color: 3,
            },
            AnnotationMsg::LaserEnd,
            AnnotationMsg::StrokeUpdate {
                id: 42,
                kind: StrokeKind::Pen,
                pinned: true,
                finished: false,
                color: 2,
                points: vec![(0.0, 0.0), (0.5, 0.5), (1.0, 1.0)],
            },
            AnnotationMsg::StrokeUpdate {
                id: 43,
                kind: StrokeKind::Arrow,
                pinned: false,
                finished: true,
                color: 4,
                points: vec![(0.1, 0.2), (0.8, 0.9)],
            },
            AnnotationMsg::TextNote {
                id: 99,
                pinned: true,
                color: 1,
                u: 0.4,
                v: 0.6,
                text: "check line 42!".into(),
            },
            AnnotationMsg::RemoveItem { id: 99 },
            AnnotationMsg::ClearUser { target_uid: 12345 },
            AnnotationMsg::ClearAll,
            AnnotationMsg::PermissionState { allowed: false },
            AnnotationMsg::RequestSync,
        ];
        for msg in cases {
            let enc = msg.encode();
            let dec = AnnotationMsg::decode(&enc).expect("round-trip decode");
            match (&msg, &dec) {
                (
                    AnnotationMsg::LaserMove {
                        u: u1,
                        v: v1,
                        color: c1,
                    },
                    AnnotationMsg::LaserMove {
                        u: u2,
                        v: v2,
                        color: c2,
                    },
                ) => {
                    assert!((u1 - u2).abs() < 1e-4 && (v1 - v2).abs() < 1e-4);
                    assert_eq!(c1, c2);
                }
                (
                    AnnotationMsg::StrokeUpdate {
                        id: i1,
                        kind: k1,
                        pinned: p1,
                        finished: f1,
                        color: c1,
                        points: pts1,
                    },
                    AnnotationMsg::StrokeUpdate {
                        id: i2,
                        kind: k2,
                        pinned: p2,
                        finished: f2,
                        color: c2,
                        points: pts2,
                    },
                ) => {
                    assert_eq!((i1, k1, p1, f1, c1), (i2, k2, p2, f2, c2));
                    assert_eq!(pts1.len(), pts2.len());
                    for ((a, b), (c, d)) in pts1.iter().zip(pts2.iter()) {
                        assert!((a - c).abs() < 1e-4 && (b - d).abs() < 1e-4);
                    }
                }
                (
                    AnnotationMsg::TextNote {
                        id: i1,
                        pinned: p1,
                        color: c1,
                        u: u1,
                        v: v1,
                        text: t1,
                    },
                    AnnotationMsg::TextNote {
                        id: i2,
                        pinned: p2,
                        color: c2,
                        u: u2,
                        v: v2,
                        text: t2,
                    },
                ) => {
                    assert_eq!((i1, p1, c1, t1), (i2, p2, c2, t2));
                    assert!((u1 - u2).abs() < 1e-4 && (v1 - v2).abs() < 1e-4);
                }
                _ => assert_eq!(msg, dec),
            }
        }
        // Bad version / truncated / over-cap packets are rejected cleanly.
        assert!(AnnotationMsg::decode(&[]).is_none());
        assert!(AnnotationMsg::decode(&[2, TAG_CLEAR_ALL]).is_none());
        assert!(AnnotationMsg::decode(&[WIRE_VERSION, TAG_LASER_MOVE, 0, 1]).is_none());
    }

    #[test]
    fn text_note_strips_control_and_bidi_chars_on_decode() {
        let msg = AnnotationMsg::TextNote {
            id: 7,
            pinned: false,
            color: 1,
            u: 0.5,
            v: 0.5,
            text: "hi\nline2\r\t\u{202E}spoof\u{2066}ok".into(),
        };
        let bytes = msg.encode();
        match AnnotationMsg::decode(&bytes).unwrap() {
            AnnotationMsg::TextNote { text, .. } => assert_eq!(text, "hiline2spoofok"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn stroke_append_and_sync_snapshot_roundtrip_and_chunking() {
        let delta = AnnotationMsg::StrokeAppend {
            id: 77,
            points: vec![(0.1, 0.2), (0.3, 0.4), (0.5, 0.6)],
        };
        assert!(!delta.is_reliable());
        let enc = delta.encode();
        assert!(!body_is_reliable(&enc));
        assert_eq!(enc.len(), 2 + 6 + 3 * 4);
        match AnnotationMsg::decode(&enc).unwrap() {
            AnnotationMsg::StrokeAppend { id, points } => {
                assert_eq!(id, 77);
                assert_eq!(points.len(), 3);
                assert!((points[2].0 - 0.5).abs() < 1e-4 && (points[2].1 - 0.6).abs() < 1e-4);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Pack 40 items into SYNC_CHUNK_TARGET_BYTES chunks (<= 1150 B each).
        let mut items = Vec::new();
        for i in 0..40u32 {
            if i % 2 == 0 {
                items.push(SyncSnapshotItem {
                    author_uid: 100 + i as i64,
                    id: i + 1,
                    color: (i % 5) as u8,
                    pinned: i % 4 == 0,
                    remaining_ms: if i % 4 == 0 { 0 } else { 4200 },
                    shape: SyncSnapshotShape::Stroke {
                        kind: StrokeKind::Pen,
                        points: vec![(0.1, 0.1), (0.2, 0.3), (0.4, 0.5), (0.6, 0.7)],
                    },
                });
            } else {
                items.push(SyncSnapshotItem {
                    author_uid: 200 + i as i64,
                    id: i + 1,
                    color: (i % 5) as u8,
                    pinned: true,
                    remaining_ms: 0,
                    shape: SyncSnapshotShape::Text {
                        u: 0.25,
                        v: 0.75,
                        text: format!("note {i}\nignored"),
                    },
                });
            }
        }
        let chunks = pack_sync_snapshots(items, SYNC_CHUNK_TARGET_BYTES);
        assert!(chunks.len() >= 2 && chunks.len() <= 4, "chunks={}", chunks.len());
        let mut decoded_total = 0;
        for chunk in &chunks {
            assert!(chunk.is_reliable());
            let bytes = chunk.encode();
            assert!(
                bytes.len() <= SYNC_CHUNK_TARGET_BYTES,
                "chunk {} bytes exceeded {}",
                bytes.len(),
                SYNC_CHUNK_TARGET_BYTES
            );
            assert!(body_is_reliable(&bytes));
            match AnnotationMsg::decode(&bytes).unwrap() {
                AnnotationMsg::SyncSnapshot { items } => {
                    for it in &items {
                        if let SyncSnapshotShape::Text { text, .. } = &it.shape {
                            assert!(!text.contains('\n'), "sync text must be sanitized");
                        }
                    }
                    decoded_total += items.len();
                }
                other => panic!("unexpected: {other:?}"),
            }
        }
        assert_eq!(decoded_total, 40);

        // Header inspection helpers for community server routing flags.
        assert!(body_is_sync_request(&AnnotationMsg::RequestSync.encode()));
        assert!(!body_is_sync_request(&AnnotationMsg::ClearAll.encode()));
        assert_eq!(
            body_permission_state(&AnnotationMsg::PermissionState { allowed: false }.encode()),
            Some(false)
        );
        assert_eq!(
            body_permission_state(&AnnotationMsg::PermissionState { allowed: true }.encode()),
            Some(true)
        );
        assert_eq!(body_permission_state(&AnnotationMsg::ClearAll.encode()), None);
    }
}
