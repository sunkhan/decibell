//! Declarative overlay scene, widget vocabulary, and ABI event/request types.
//!
//! Plugins never emit HTML, CSS, or pixels: they publish immutable JSON
//! `OverlayScene` / `OverlayCard` structures that GPUI renders natively with
//! Decibell's active theme.

use serde::{Deserialize, Serialize};

use crate::error::PluginError;

pub const MAX_HITBOXES: usize = 128;
pub const MAX_WIDGET_DEPTH: usize = 12;
pub const MAX_WIDGETS_PER_CONTAINER: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginRole {
    Streamer,
    Viewer,
    Both,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginInitContext {
    pub role: PluginRole,
    pub locale: String,
    #[serde(default)]
    pub stream_id: Option<String>,
    #[serde(default)]
    pub frame_size: Option<(u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostEvent {
    HttpIngest {
        path: String,
        body: String,
    },
    SidebandMessage {
        from_uid: i64,
        stream_id: String,
        seq: u64,
        is_snapshot: bool,
        body_b64: String,
    },
    StreamContextChanged {
        streaming: bool,
        watching_stream_id: Option<String>,
        frame_size: Option<(u32, u32)>,
    },
    HttpResponse {
        req_id: i64,
        status: u16,
        #[serde(default)]
        body_b64: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
    Action {
        id: String,
    },
    SteamConfigResult {
        path: String,
        ok: bool,
        #[serde(default)]
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    Primary,
    Muted,
    Accent,
    Positive,
    Warning,
    Danger,
    Gold,
    Mana,
    Cooldown,
    Scepter,
    Shard,
    Facet,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusBadge {
    pub label: String,
    pub tone: Tone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnchorOrigin {
    BottomCenter,
    TopCenter,
    TopLeft,
    TopRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Anchor {
    /// Coordinates normalized directly to `[0.0, 1.0]` of the decoded video frame.
    FrameNormalized { x: f32, y: f32, w: f32, h: f32 },
    /// Height-anchored HUD coordinates (matches Valve Panorama UI scaling across
    /// 16:9, 16:10, 21:9, and 4:3 without plugins knowing the viewer viewport).
    PanoramaHeightAnchored {
        ref_height: f32,
        origin: AnchorOrigin,
        dx: f32,
        dy: f32,
        w: f32,
        h: f32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NormalizedRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl NormalizedRect {
    #[inline]
    pub fn contains(&self, u: f32, v: f32) -> bool {
        u >= self.x && u <= self.x + self.w && v >= self.y && v <= self.y + self.h
    }
}

impl Anchor {
    /// Resolves this anchor into `[0.0, 1.0]` frame coordinates for a frame of
    /// dimensions `(frame_w, frame_h)`.
    pub fn resolve(&self, frame_w: f32, frame_h: f32) -> NormalizedRect {
        if frame_w <= 0.0 || frame_h <= 0.0 {
            return NormalizedRect {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 0.0,
            };
        }
        match *self {
            Anchor::FrameNormalized { x, y, w, h } => NormalizedRect { x, y, w, h },
            Anchor::PanoramaHeightAnchored {
                ref_height,
                origin,
                dx,
                dy,
                w,
                h,
            } => {
                let scale = if ref_height > 0.0 {
                    frame_h / ref_height
                } else {
                    1.0
                };
                let (ox, oy) = match origin {
                    AnchorOrigin::BottomCenter => (frame_w * 0.5, frame_h),
                    AnchorOrigin::TopCenter => (frame_w * 0.5, 0.0),
                    AnchorOrigin::TopLeft => (0.0, 0.0),
                    AnchorOrigin::TopRight => (frame_w, 0.0),
                };
                NormalizedRect {
                    x: (ox + dx * scale) / frame_w,
                    y: (oy + dy * scale) / frame_h,
                    w: (w * scale) / frame_w,
                    h: (h * scale) / frame_h,
                }
            }
        }
    }

    fn validate(&self) -> Result<(), PluginError> {
        match *self {
            Anchor::FrameNormalized { x, y, w, h } => {
                if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() {
                    return Err(PluginError::Manifest("hitbox coords must be finite".into()));
                }
                if w <= 0.0 || h <= 0.0 {
                    return Err(PluginError::Manifest("hitbox w/h must be > 0".into()));
                }
            }
            Anchor::PanoramaHeightAnchored {
                ref_height,
                dx,
                dy,
                w,
                h,
                ..
            } => {
                if !ref_height.is_finite()
                    || ref_height <= 0.0
                    || !dx.is_finite()
                    || !dy.is_finite()
                    || !w.is_finite()
                    || !h.is_finite()
                {
                    return Err(PluginError::Manifest(
                        "panorama anchor coords must be finite with ref_height > 0".into(),
                    ));
                }
                if w <= 0.0 || h <= 0.0 {
                    return Err(PluginError::Manifest("hitbox w/h must be > 0".into()));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatIcon {
    Mana,
    Cooldown,
    Gold,
    Health,
    Charges,
    CastRange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatItem {
    pub icon: StatIcon,
    pub spans: Vec<RichSpan>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RichSpan {
    pub text: String,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub dim: bool,
    #[serde(default)]
    pub tone: Option<Tone>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Widget {
    VStack {
        #[serde(default)]
        gap: f32,
        #[serde(default)]
        children: Vec<Widget>,
    },
    HStack {
        #[serde(default)]
        gap: f32,
        #[serde(default)]
        children: Vec<Widget>,
    },
    Panel {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        badge: Option<StatusBadge>,
        #[serde(default)]
        tone: Option<Tone>,
        #[serde(default)]
        recessed: bool,
        #[serde(default)]
        children: Vec<Widget>,
    },
    Header {
        title: String,
        #[serde(default)]
        subtitle: Option<String>,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        tone: Option<Tone>,
        #[serde(default)]
        badge: Option<StatusBadge>,
    },
    Text {
        content: String,
        #[serde(default)]
        tone: Option<Tone>,
        #[serde(default)]
        bold: bool,
        #[serde(default)]
        italic: bool,
        #[serde(default)]
        dim: bool,
    },
    RichText {
        spans: Vec<RichSpan>,
    },
    KeyValue {
        label: String,
        value: String,
        #[serde(default)]
        tone: Option<Tone>,
    },
    ChoiceRow {
        center_label: String,
        left: String,
        right: String,
        #[serde(default)]
        left_active: bool,
        #[serde(default)]
        right_active: bool,
    },
    StatRow {
        items: Vec<StatItem>,
    },
    TagRow {
        tags: Vec<StatusBadge>,
    },
    ProgressBar {
        value: f32,
        max: f32,
        tone: Tone,
    },
    Divider,
    IconRef {
        path: String,
        #[serde(default = "default_icon_size")]
        size: u32,
    },
}

fn default_icon_size() -> u32 {
    32
}

fn validate_widgets(widgets: &[Widget], depth: usize, count: &mut usize) -> Result<(), PluginError> {
    if depth > MAX_WIDGET_DEPTH {
        return Err(PluginError::Manifest(format!(
            "widget tree exceeds max depth {MAX_WIDGET_DEPTH}"
        )));
    }
    for w in widgets {
        *count += 1;
        if *count > MAX_WIDGETS_PER_CONTAINER {
            return Err(PluginError::Manifest(format!(
                "widget tree exceeds max node count {MAX_WIDGETS_PER_CONTAINER}"
            )));
        }
        match w {
            Widget::VStack { children, gap } | Widget::HStack { children, gap } => {
                if !gap.is_finite() || *gap < 0.0 {
                    return Err(PluginError::Manifest("stack gap must be finite >= 0".into()));
                }
                validate_widgets(children, depth + 1, count)?;
            }
            Widget::Panel { children, .. } => {
                validate_widgets(children, depth + 1, count)?;
            }
            Widget::ProgressBar { value, max, .. } => {
                if !value.is_finite() || !max.is_finite() || *max <= 0.0 {
                    return Err(PluginError::Manifest(
                        "progress bar requires finite value and max > 0".into(),
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlayCard {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub badge: Option<StatusBadge>,
    #[serde(default)]
    pub accent: Option<Tone>,
    #[serde(default)]
    pub header_meta: Option<StatItem>,
    #[serde(default)]
    pub body: Vec<Widget>,
}

impl OverlayCard {
    pub fn validate(&self) -> Result<(), PluginError> {
        let mut count = 0usize;
        validate_widgets(&self.body, 0, &mut count)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InspectorPanel {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub body: Vec<Widget>,
}

impl InspectorPanel {
    pub fn validate(&self) -> Result<(), PluginError> {
        let mut count = 0usize;
        validate_widgets(&self.body, 0, &mut count)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hitbox {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    pub anchor: Anchor,
    #[serde(default)]
    pub layer: i32,
    #[serde(default)]
    pub card: Option<OverlayCard>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationMeta {
    pub mode: String,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OverlayScene {
    #[serde(default)]
    pub status_badge: Option<StatusBadge>,
    #[serde(default)]
    pub calibration: Option<CalibrationMeta>,
    #[serde(default)]
    pub hitboxes: Vec<Hitbox>,
    #[serde(default)]
    pub inspector_panel: Option<InspectorPanel>,
}

impl OverlayScene {
    pub fn validate(&self) -> Result<(), PluginError> {
        if self.hitboxes.len() > MAX_HITBOXES {
            return Err(PluginError::Manifest(format!(
                "overlay scene exceeds max hitboxes ({MAX_HITBOXES})"
            )));
        }
        for hb in &self.hitboxes {
            if hb.id.is_empty() || hb.id.len() > 128 {
                return Err(PluginError::Manifest("hitbox id must be 1..=128 bytes".into()));
            }
            hb.anchor.validate()?;
            if let Some(card) = &hb.card {
                card.validate()?;
            }
        }
        if let Some(panel) = &self.inspector_panel {
            panel.validate()?;
        }
        Ok(())
    }

    /// Pure-Rust hit-test returning the highest-layer hitbox containing `(u, v)`.
    pub fn hit_test(&self, u: f32, v: f32, frame_w: f32, frame_h: f32) -> Option<&Hitbox> {
        self.hitboxes
            .iter()
            .filter(|hb| hb.anchor.resolve(frame_w, frame_h).contains(u, v))
            .max_by_key(|hb| hb.layer)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SteamConfigOp {
    Write { content: String },
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteamConfigRequestPayload {
    pub app_id: u32,
    pub relative_path: String,
    #[serde(flatten)]
    pub op: SteamConfigOp,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panorama_anchor_scales_across_aspect_ratios() {
        let anchor = Anchor::PanoramaHeightAnchored {
            ref_height: 1080.0,
            origin: AnchorOrigin::BottomCenter,
            dx: -186.0,
            dy: -108.0,
            w: 64.0,
            h: 64.0,
        };
        let r16_9 = anchor.resolve(1920.0, 1080.0);
        let r21_9 = anchor.resolve(2560.0, 1080.0);
        let r16_10 = anchor.resolve(1920.0, 1200.0);

        // Height-relative vertical placement matches identically across aspect ratios.
        assert!((r16_9.y - r21_9.y).abs() < 1e-5);
        assert!((r16_9.y - r16_10.y).abs() < 1e-5);
        assert!((r16_9.h - r21_9.h).abs() < 1e-5);
        // Horizontal width is narrower in normalized coords on 21:9 (HUD stays center-anchored).
        assert!(r21_9.w < r16_9.w);
        assert!(r21_9.x > r16_9.x);
    }

    #[test]
    fn hit_test_picks_highest_layer() {
        let scene = OverlayScene {
            hitboxes: vec![
                Hitbox {
                    id: "base".into(),
                    label: None,
                    anchor: Anchor::FrameNormalized { x: 0.1, y: 0.1, w: 0.5, h: 0.5 },
                    layer: 0,
                    card: None,
                },
                Hitbox {
                    id: "top".into(),
                    label: None,
                    anchor: Anchor::FrameNormalized { x: 0.2, y: 0.2, w: 0.2, h: 0.2 },
                    layer: 5,
                    card: None,
                },
            ],
            ..Default::default()
        };
        assert_eq!(scene.hit_test(0.25, 0.25, 1920.0, 1080.0).unwrap().id, "top");
        assert_eq!(scene.hit_test(0.15, 0.15, 1920.0, 1080.0).unwrap().id, "base");
        assert!(scene.hit_test(0.9, 0.9, 1920.0, 1080.0).is_none());
    }

    #[test]
    fn rejects_excessive_widget_depth() {
        let mut w = Widget::Text {
            content: "leaf".into(),
            tone: None,
            bold: false,
            italic: false,
            dim: false,
        };
        for _ in 0..=MAX_WIDGET_DEPTH + 1 {
            w = Widget::VStack {
                gap: 2.0,
                children: vec![w],
            };
        }
        let card = OverlayCard {
            title: "deep".into(),
            subtitle: None,
            badge: None,
            accent: None,
            header_meta: None,
            body: vec![w],
        };
        assert!(card.validate().is_err());
    }
}
