//! Go Live settings (`voiceStore.streamSettings`, `features/voice/goLive/presets.ts`,
//! `loadSettings.ts`' stream block, `streamAudioFilter.ts`).
//!
//! The values live in `Settings` (the core's `config.json`, the `stream_*` fields): this
//! module reads them with validation and defaults ([`StreamSettings::of`]) and writes them
//! back ([`StreamSettings::store`]), so there is no second copy.

use decibell_core::config::AppSettings;

use super::codecs::VideoCodec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamResolution {
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "720p")]
    P720,
    #[serde(rename = "1440p")]
    P1440,
    /// The source's own size (announced as 1440p until capture reports it).
    Source,
}

impl StreamResolution {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "1080p" => Some(Self::P1080),
            "720p" => Some(Self::P720),
            "1440p" => Some(Self::P1440),
            "source" => Some(Self::Source),
            _ => None,
        }
    }

    pub fn as_setting(self) -> &'static str {
        match self {
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P1440 => "1440p",
            Self::Source => "source",
        }
    }

    /// The size asked of the encoder (`resolveDimensions`); "Source" asks for 0×0, the
    /// source's own size within the encoder's ceiling.
    pub fn request_size(self) -> (u32, u32) {
        match self {
            Self::P720 => (1280, 720),
            Self::P1080 => (1920, 1080),
            Self::P1440 => (2560, 1440),
            Self::Source => (0, 0),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Source => "Source",
            other => other.as_setting(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamQuality {
    High,
    Medium,
    Low,
    Custom,
}

impl StreamQuality {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "high" => Some(Self::High),
            "medium" => Some(Self::Medium),
            "low" => Some(Self::Low),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    pub fn as_setting(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
            Self::Custom => "custom",
        }
    }
}

/// How the ticked stream-audio apps are read (`StreamAudioMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamAudioMode {
    /// Only the ticked apps.
    Selected,
    All,
}

impl StreamAudioMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "selected" => Some(Self::Selected),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub fn as_setting(self) -> &'static str {
        match self {
            Self::Selected => "selected",
            Self::All => "all",
        }
    }
}

pub const VALID_FPS: [u32; 5] = [120, 60, 30, 15, 5];
pub const VALID_AUDIO_BITRATES: [u32; 2] = [128, 192];
/// A corrupt config can't balloon the app picker.
pub const MAX_AUDIO_APPS: usize = 256;

/// Canonical app identity, as the core's `normalize_identity`: trimmed, lowercase, no
/// trailing ".exe".
pub fn normalize_app_id(raw: &str) -> String {
    let s = raw.trim().to_lowercase();
    s.strip_suffix(".exe").map(str::to_string).unwrap_or(s)
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamSettings {
    pub resolution: StreamResolution,
    pub fps: u32,
    pub quality: StreamQuality,
    /// When true (default), computes the perceptual sweet-spot ceiling for
    /// `(resolution, fps, codec, saver)` and enables AIMD congestion control
    /// underneath it. When false (Manual), locks to `video_bitrate_kbps` with
    /// AIMD disabled.
    pub auto_bitrate: bool,
    pub video_bitrate_kbps: u32,
    pub share_audio: bool,
    pub include_cursor: bool,
    pub advanced_open: bool,
    pub audio_bitrate_kbps: u32,
    pub audio_mode: StreamAudioMode,
    pub audio_apps: Vec<String>,
    /// Unknown = Auto.
    pub enforced_codec: VideoCodec,
    /// Unsubsampled 4:4:4 chroma mode (`Crisp 4:4:4`, HEVC RExt).
    pub chroma_444: bool,
    /// Allow the community server to buffer this stream for server-side clipping (default ON).
    pub allow_clipping: bool,
}

impl Default for StreamSettings {
    fn default() -> Self {
        StreamSettings {
            resolution: StreamResolution::P1080,
            fps: 60,
            quality: StreamQuality::High,
            auto_bitrate: true,
            video_bitrate_kbps: 10_000,
            share_audio: false,
            include_cursor: true,
            advanced_open: false,
            audio_bitrate_kbps: 128,
            audio_mode: StreamAudioMode::All,
            audio_apps: Vec::new(),
            enforced_codec: VideoCodec::Unknown,
            chroma_444: false,
            allow_clipping: true,
        }
    }
}

impl StreamSettings {
    /// The saved settings, each field whitelist-checked; anything invalid or missing
    /// keeps its default (`loadSettings`).
    pub fn of(s: &AppSettings) -> Self {
        let d = StreamSettings::default();
        let mut apps: Vec<String> = Vec::new();
        for app in s.stream_audio_apps.iter().flatten().map(|a| normalize_app_id(a)) {
            if !app.is_empty() && !apps.contains(&app) {
                apps.push(app);
            }
        }
        apps.truncate(MAX_AUDIO_APPS);
        StreamSettings {
            resolution: s.stream_resolution.as_deref().and_then(StreamResolution::parse).unwrap_or(d.resolution),
            fps: s.stream_fps.filter(|f| VALID_FPS.contains(f)).unwrap_or(d.fps),
            quality: s.stream_quality.as_deref().and_then(StreamQuality::parse).unwrap_or(d.quality),
            auto_bitrate: s.stream_auto_bitrate.unwrap_or(d.auto_bitrate),
            video_bitrate_kbps: s
                .stream_video_bitrate_kbps
                .filter(|b| *b > 0 && *b < 200_000)
                .unwrap_or(d.video_bitrate_kbps),
            share_audio: s.stream_share_audio.unwrap_or(d.share_audio),
            include_cursor: s.stream_include_cursor.unwrap_or(d.include_cursor),
            advanced_open: s.stream_advanced_open.unwrap_or(d.advanced_open),
            audio_bitrate_kbps: s
                .stream_audio_bitrate_kbps
                .filter(|b| VALID_AUDIO_BITRATES.contains(b))
                .unwrap_or(d.audio_bitrate_kbps),
            audio_mode: s.stream_audio_mode.as_deref().and_then(StreamAudioMode::parse).unwrap_or(d.audio_mode),
            audio_apps: if s.stream_audio_apps.is_some() { apps } else { d.audio_apps },
            enforced_codec: s
                .stream_enforced_codec
                .filter(|c| *c <= 4)
                .map(|c| VideoCodec::from_wire(c as i32))
                .unwrap_or(d.enforced_codec),
            chroma_444: s.stream_chroma_444.unwrap_or(d.chroma_444),
            allow_clipping: s.stream_allow_clipping.unwrap_or(d.allow_clipping),
        }
    }

    /// Write these back into the settings blob (`saveSettings`' stream block).
    pub fn store(&self, s: &mut AppSettings) {
        s.stream_resolution = Some(self.resolution.as_setting().to_string());
        s.stream_fps = Some(self.fps);
        s.stream_quality = Some(self.quality.as_setting().to_string());
        s.stream_auto_bitrate = Some(self.auto_bitrate);
        s.stream_video_bitrate_kbps = Some(self.video_bitrate_kbps);
        s.stream_share_audio = Some(self.share_audio);
        s.stream_include_cursor = Some(self.include_cursor);
        s.stream_advanced_open = Some(self.advanced_open);
        s.stream_audio_bitrate_kbps = Some(self.audio_bitrate_kbps);
        s.stream_audio_mode = Some(self.audio_mode.as_setting().to_string());
        s.stream_audio_apps = Some(self.audio_apps.clone());
        s.stream_enforced_codec = Some(self.enforced_codec.wire());
        s.stream_chroma_444 = Some(self.chroma_444);
        s.stream_allow_clipping = Some(self.allow_clipping);
    }

    /// The codec asked of the encoder: H.265 for 4:4:4, else the enforced one, else H.264.
    pub fn start_codec(&self) -> VideoCodec {
        if self.chroma_444 {
            VideoCodec::H265
        } else if self.enforced_codec == VideoCodec::Unknown {
            VideoCodec::H264Hw
        } else {
            self.enforced_codec
        }
    }

    /// `(initial_codec, enforced_codec)` for `start_screen_share`.
    /// When `chroma_444` is enabled, pins `VideoCodec::H265` (HEVC RExt) so the core
    /// never silently downgrades a 4:4:4 stream to 4:2:0 software SVT-AV1.
    pub fn start_codecs(&self, first_probed: Option<VideoCodec>) -> (VideoCodec, VideoCodec) {
        if self.chroma_444 {
            return (VideoCodec::H265, VideoCodec::H265);
        }
        match self.enforced_codec {
            VideoCodec::Unknown => {
                (first_probed.filter(|c| *c != VideoCodec::Unknown).unwrap_or(VideoCodec::H264Hw), VideoCodec::Unknown)
            }
            pinned => (pinned, pinned),
        }
    }

    /// Effective total stream bitrate (kbps) for `codec`: in Auto mode, the
    /// perceptual sweet-spot ceiling for `(resolution, fps, codec, saver)`
    /// (AIMD adapts underneath it, never above); in Manual mode, the exact
    /// `video_bitrate_kbps` chosen on the slider (with AIMD disabled).
    pub fn effective_bitrate_kbps(&self, codec: VideoCodec) -> u32 {
        self.effective_bitrate_kbps_for_size(self.resolution.request_size(), self.fps, codec)
    }

    /// Same as [`Self::effective_bitrate_kbps`], using an explicit resolved
    /// `(width, height)` and `fps` (e.g. carrying a live "Source" stream to
    /// another channel after capture already reported its real dimensions).
    pub fn effective_bitrate_kbps_for_size(&self, (width, height): (u32, u32), fps: u32, codec: VideoCodec) -> u32 {
        if !self.auto_bitrate {
            return self.video_bitrate_kbps;
        }
        let saver = self.quality == StreamQuality::Low;
        decibell_core::media::video_pipeline::optimal_stream_bitrate_kbps_with_chroma(
            width,
            height,
            fps,
            codec.wire(),
            saver,
            self.chroma_444,
        )
    }

    /// Every 5 fps stream (5 fps under Advanced) is encoded for detail.
    pub fn detail(&self) -> bool {
        self.fps == 5
    }

    /// The preset these settings match, if any (the dialog shows "custom" otherwise).
    pub fn preset(&self) -> Option<&'static StreamPreset> {
        STREAM_PRESETS.iter().find(|p| {
            p.resolution == self.resolution
                && p.fps == self.fps
                && p.quality == self.quality
                && p.chroma_444 == self.chroma_444
        })
    }

    /// Ensure `raw_id` (normalized) is present in `audio_apps` (up to [`MAX_AUDIO_APPS`]).
    /// Returns `true` if the list changed.
    pub fn ensure_audio_app(&mut self, raw_id: &str) -> bool {
        let id = normalize_app_id(raw_id);
        if id.is_empty() || self.audio_apps.contains(&id) || self.audio_apps.len() >= MAX_AUDIO_APPS {
            return false;
        }
        self.audio_apps.push(id);
        true
    }

    /// Apply a preset (`presetSettings`).
    pub fn apply_preset(&mut self, p: &StreamPreset) {
        self.resolution = p.resolution;
        self.fps = p.fps;
        self.quality = p.quality;
        self.chroma_444 = p.chroma_444;
        self.video_bitrate_kbps = step_bitrate(p.resolution, p.quality);
    }

    /// "Smooth · 1080p · 60 fps · with sound", beside the Go Live button. `sound`: the
    /// switch is shown and on.
    pub fn summary(&self, sound: bool) -> String {
        let mut parts = vec![match self.preset() {
            Some(p) => format!("{} · {}", p.label, p.spec),
            None if self.chroma_444 => format!("Custom · {} · {} fps · 4:4:4", self.resolution.label(), self.fps),
            None => format!("Custom · {} · {} fps", self.resolution.label(), self.fps),
        }];
        if sound {
            parts.push("with sound".into());
        }
        parts.join(" · ")
    }
}

/// Video bitrate (kbps) of a quality step; 1440p and "Source" get the larger column.
pub fn step_bitrate(resolution: StreamResolution, quality: StreamQuality) -> u32 {
    let big = matches!(resolution, StreamResolution::P1440 | StreamResolution::Source);
    match quality {
        StreamQuality::Low => if big { 6000 } else { 3000 },
        StreamQuality::Medium => if big { 12_000 } else { 6000 },
        _ => if big { 20_000 } else { 10_000 },
    }
}

pub struct StreamPreset {
    pub id: &'static str,
    pub label: &'static str,
    /// The renderer's icon name (`gamepad`, `text`, `crisp444`, `gauge`).
    pub icon: &'static str,
    pub spec: &'static str,
    pub blurb: &'static str,
    pub resolution: StreamResolution,
    pub fps: u32,
    pub quality: StreamQuality,
    pub chroma_444: bool,
}

pub static STREAM_PRESETS: [StreamPreset; 4] = [
    StreamPreset {
        id: "smooth",
        label: "Smooth",
        icon: "gamepad",
        spec: "1080p · 60 fps",
        blurb: "Fluid motion at 1080p and 60 fps. Best for games and video.",
        resolution: StreamResolution::P1080,
        fps: 60,
        quality: StreamQuality::High,
        chroma_444: false,
    },
    StreamPreset {
        id: "sharp",
        label: "Sharp",
        icon: "text",
        spec: "Full res · 30 fps",
        blurb: "Your screen's full resolution at 30 fps. Fast and compatible everywhere.",
        resolution: StreamResolution::Source,
        fps: 30,
        quality: StreamQuality::Medium,
        chroma_444: false,
    },
    StreamPreset {
        id: "crisp444",
        label: "Crisp 4:4:4",
        icon: "crisp444",
        spec: "Full res · 30 fps · 4:4:4",
        blurb: "Your screen's full resolution with full 4:4:4 color at 30 fps, so colored text, code, and art stay razor-sharp.",
        resolution: StreamResolution::Source,
        fps: 30,
        quality: StreamQuality::High,
        chroma_444: true,
    },
    StreamPreset {
        id: "saver",
        label: "Data saver",
        icon: "gauge",
        spec: "720p · 30 fps",
        blurb: "720p at 30 fps, a third of Smooth's bandwidth. For slow connections.",
        resolution: StreamResolution::P720,
        fps: 30,
        quality: StreamQuality::Low,
        chroma_444: false,
    },
];

/// `formatBitrate`.
pub fn format_bitrate(kbps: u32) -> String {
    if kbps < 1000 {
        return format!("{kbps} kbps");
    }
    let mbps = kbps as f64 / 1000.0;
    if kbps.is_multiple_of(1000) { format!("{mbps:.0} Mbps") } else { format!("{mbps:.1} Mbps") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_settings_are_validated_field_by_field() {
        let mut s = AppSettings {
            stream_resolution: Some("4k".into()),
            stream_fps: Some(5),
            stream_quality: Some("medium".into()),
            stream_video_bitrate_kbps: Some(500_000),
            stream_audio_bitrate_kbps: Some(160),
            stream_audio_mode: Some("all_except".into()),
            stream_include_cursor: Some(false),
            stream_advanced_open: Some(true),
            stream_audio_apps: Some(vec![" Firefox.EXE ".into(), "firefox".into(), "".into(), "Spotify".into()]),
            stream_enforced_codec: Some(9),
            ..AppSettings::default()
        };
        let st = StreamSettings::of(&s);
        assert_eq!(st.resolution, StreamResolution::P1080, "unknown → default");
        assert_eq!(st.fps, 5);
        assert_eq!(st.quality, StreamQuality::Medium);
        assert!(st.auto_bitrate, "missing stream_auto_bitrate defaults to true");
        assert_eq!(st.video_bitrate_kbps, 10_000);
        assert_eq!(st.audio_bitrate_kbps, 128);
        assert_eq!(st.audio_mode, StreamAudioMode::All, "removed all_except falls back to All");
        assert!(!st.include_cursor);
        assert!(st.advanced_open);
        assert_eq!(st.audio_apps, ["firefox", "spotify"]);
        assert_eq!(st.enforced_codec, VideoCodec::Unknown);
        assert!(st.detail());
        // Auto-include window audio app.
        let mut st2 = st.clone();
        assert!(st2.ensure_audio_app("Cyberpunk2077.exe"));
        assert!(!st2.ensure_audio_app("cyberpunk2077"));
        assert_eq!(st2.audio_apps, ["firefox", "spotify", "cyberpunk2077"]);
        // Round trip.
        let mut back = StreamSettings::default();
        back.apply_preset(&STREAM_PRESETS[1]);
        back.auto_bitrate = false;
        back.include_cursor = false;
        back.audio_mode = StreamAudioMode::Selected;
        back.store(&mut s);
        let again = StreamSettings::of(&s);
        assert_eq!(again.preset().map(|p| p.id), Some("sharp"));
        assert!(!again.auto_bitrate);
        assert_eq!(again.video_bitrate_kbps, 12_000);
        assert_eq!(again.effective_bitrate_kbps(VideoCodec::Av1), 12_000, "manual mode ignores codec scaling");
        assert!(!again.include_cursor);
        assert_eq!(again.audio_mode, StreamAudioMode::Selected);
        assert_eq!(again.summary(true), "Sharp · Full res · 30 fps · with sound");

        // Auto mode scales ceiling by codec and saver preset.
        let mut auto = StreamSettings::of(&AppSettings::default());
        assert!(auto.auto_bitrate, "fresh install / default config uses Auto bitrate");
        assert_eq!(auto.effective_bitrate_kbps(VideoCodec::H264Hw), 11_000);
        assert_eq!(auto.effective_bitrate_kbps(VideoCodec::H265), 9_700);
        assert_eq!(auto.effective_bitrate_kbps(VideoCodec::Av1), 8_800);
        auto.apply_preset(&STREAM_PRESETS[3]); // Data saver (720p30 Low)
        assert_eq!(auto.effective_bitrate_kbps(VideoCodec::H264Hw), 2_900);
        assert_eq!(auto.effective_bitrate_kbps(VideoCodec::Av1), 2_300);
    }

    #[test]
    fn presets_and_formatting() {
        let mut st = StreamSettings::default();
        assert_eq!(st.preset().map(|p| p.id), Some("smooth"));
        st.fps = 15;
        assert!(st.preset().is_none());
        assert_eq!(st.summary(false), "Custom · 1080p · 15 fps");
        assert_eq!(step_bitrate(StreamResolution::P720, StreamQuality::Low), 3000);
        assert_eq!(step_bitrate(StreamResolution::P1440, StreamQuality::High), 20_000);
        assert_eq!(StreamResolution::parse("1440p"), Some(StreamResolution::P1440));
        assert_eq!(StreamResolution::P1440.request_size(), (2560, 1440));
        assert_eq!(StreamResolution::P1440.label(), "1440p");
        assert_eq!(format_bitrate(800), "800 kbps");
        assert_eq!(format_bitrate(12_000), "12 Mbps");
        assert_eq!(format_bitrate(2_500), "2.5 Mbps");
        assert_eq!(normalize_app_id("  Discord.exe"), "discord");
        assert_eq!(StreamSettings::default().start_codec(), VideoCodec::H264Hw);
    }

    #[test]
    fn auto_leaves_the_codec_to_the_core_and_a_pin_pins_both() {
        // Auto: the first probed codec, unpinned (enforced 0), so the core may fall through to
        // the software encoder (SVT-AV1) and announces what it started on.
        let mut st = StreamSettings::default();
        assert_eq!(st.start_codecs(Some(VideoCodec::H264Hw)), (VideoCodec::H264Hw, VideoCodec::Unknown));
        assert_eq!(st.start_codecs(Some(VideoCodec::Av1)), (VideoCodec::Av1, VideoCodec::Unknown), "software only");
        assert_eq!(st.start_codecs(None), (VideoCodec::H264Hw, VideoCodec::Unknown), "caps not loaded yet");
        assert_eq!(st.start_codecs(None).1.wire(), 0);
        for pinned in [VideoCodec::H264Hw, VideoCodec::H265, VideoCodec::Av1] {
            st.enforced_codec = pinned;
            assert_eq!(st.start_codecs(Some(VideoCodec::H264Hw)), (pinned, pinned));
        }
        // Crisp 4:4:4 always pins HEVC regardless of enforced_codec.
        st.apply_preset(&STREAM_PRESETS[2]);
        assert_eq!(st.preset().map(|p| p.id), Some("crisp444"));
        assert!(st.chroma_444);
        assert_eq!(st.start_codecs(Some(VideoCodec::H264Hw)), (VideoCodec::H265, VideoCodec::H265));
        assert_eq!(st.effective_bitrate_kbps(VideoCodec::H265), 13_100);
    }
}
