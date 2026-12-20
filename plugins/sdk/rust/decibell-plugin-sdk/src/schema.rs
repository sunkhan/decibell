//! Declarative overlay schema and host event types matching `decibell_v1`.

use serde::{Deserialize, Serialize};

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
    FrameNormalized {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    },
    PanoramaHeightAnchored {
        ref_height: f32,
        origin: AnchorOrigin,
        dx: f32,
        dy: f32,
        w: f32,
        h: f32,
    },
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InspectorPanel {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub body: Vec<Widget>,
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
