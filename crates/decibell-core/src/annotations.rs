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

const FLAG_PINNED: u8 = 1 << 0;
const FLAG_FINISHED: u8 = 1 << 1;

impl AnnotationMsg {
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
            TAG_LASER_END => Some(Self::LaserEnd),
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
                let text = std::str::from_utf8(&body[12..12 + len]).ok()?.to_string();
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
            TAG_CLEAR_ALL => Some(Self::ClearAll),
            TAG_PERMISSION_STATE => {
                if body.len() != 1 {
                    return None;
                }
                Some(Self::PermissionState {
                    allowed: body[0] != 0,
                })
            }
            TAG_REQUEST_SYNC => Some(Self::RequestSync),
            _ => None,
        }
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
}
