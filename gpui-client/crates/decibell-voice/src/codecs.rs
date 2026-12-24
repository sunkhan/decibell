//! Encode capabilities for Go Live: what the probe found (backend, label, a software encoder's
//! pixel-rate ceiling) and which presets this machine can encode.
//!
//! The caps are the model's (`live.voice.codecs.encoders`: the core's probe with each encoder's
//! backend, label and limits). The native encoder probe opens real encoder sessions, so it never
//! runs at app start: the first time the Go Live dialog opens, or the first voice session starts,
//! [`ensure_caps`] asks the model's one loader (`actions::voice::init_codec_caps`: off the UI
//! thread, one load at a time whoever asks). [`Encoders`] mirrors the model's list for the Go
//! Live views, and can be pinned to a fake answer by tests and screens.

use decibell_model::live::voice::VideoCodec;
use decibell_model::live::voice::go_live::{StreamPreset, StreamResolution, StreamSettings};
use decibell_model::{Model, actions};
use gpui::{App, AppContext as _, Context, Entity, Global};

pub use decibell_model::live::voice::EncoderCap;

#[derive(Default)]
pub struct Encoders {
    pub caps: Vec<EncoderCap>,
    pub loaded: bool,
    /// Set by tests and screens: later probes don't replace these caps.
    pinned: bool,
}

struct Handle(Entity<Encoders>);
impl Global for Handle {}

impl Encoders {
    pub fn global(cx: &mut App) -> Entity<Encoders> {
        if let Some(h) = cx.try_global::<Handle>() {
            return h.0.clone();
        }
        let codecs = cx.try_global::<Model>().map(|m| m.live.voice.codecs.clone());
        let entity = cx.new(|cx: &mut Context<Encoders>| {
            let mut encoders = Encoders::default();
            // The model's probe answer, now and whenever it changes (a refresh).
            if let Some(codecs) = codecs {
                cx.observe(&codecs, |this, codecs, cx| {
                    let codecs = codecs.read(cx);
                    if codecs.loaded && (!this.loaded || this.caps != codecs.encoders) {
                        let caps = codecs.encoders.clone();
                        this.set(caps, cx);
                    }
                })
                .detach();
                let codecs = codecs.read(cx);
                if codecs.loaded && !codecs.encoders.is_empty() {
                    encoders.caps = codecs.encoders.clone();
                    encoders.loaded = true;
                }
            }
            encoders
        });
        cx.set_global(Handle(entity.clone()));
        entity
    }

    pub fn set(&mut self, caps: Vec<EncoderCap>, cx: &mut Context<Self>) {
        if self.pinned {
            return;
        }
        if !self.loaded || self.caps != caps {
            self.caps = caps;
            self.loaded = true;
            cx.notify();
        }
    }

    /// Fix the caps (a test's fake probe answer): later probes don't replace them.
    pub fn pin(&mut self, caps: Vec<EncoderCap>, cx: &mut Context<Self>) {
        self.pinned = false;
        self.set(caps, cx);
        self.pinned = true;
    }

    /// Only software encoders work here (every cap is software): presets above the CPU's ceiling
    /// are greyed out.
    pub fn software_only(&self) -> bool {
        !self.caps.is_empty() && self.caps.iter().all(|c| !c.hardware)
    }

    /// Whether this machine probed a working hardware HEVC 4:4:4 (`rext`) encoder.
    /// Returns `false` until caps finish loading so unsupported GPUs aren't offered 4:4:4.
    pub fn supports_chroma_444(&self) -> bool {
        self.loaded
            && self
                .caps
                .iter()
                .any(|c| c.codec == VideoCodec::H265 && c.hardware && c.chroma_444)
    }

    /// Whether this machine can encode `preset` (checks both pixel-rate ceiling and 4:4:4 support).
    pub fn can_encode_preset(&self, preset: &StreamPreset) -> bool {
        self.can_encode(preset.resolution, preset.fps)
            && (!preset.chroma_444 || self.supports_chroma_444())
    }

    /// Whether this machine can encode `resolution` at `fps` in any probed codec. "Source" is
    /// judged at the 1440p stand-in the renderer used for its pre-flight check.
    pub fn can_encode(&self, resolution: StreamResolution, fps: u32) -> bool {
        if !self.loaded || self.caps.is_empty() {
            return true;
        }
        let (w, h) = match resolution.request_size() {
            (0, 0) => (2560, 1440),
            size => size,
        };
        self.caps.iter().any(|c| {
            let rate = w as u64 * h as u64 * fps as u64;
            c.max_fps >= fps
                && c.max_width >= w
                && c.max_height >= h
                && (c.hardware || c.max_pixel_rate == 0 || rate <= c.max_pixel_rate as u64)
        })
    }

    /// The encoder a stream of `settings` would start on: the first probed for its codec (Auto:
    /// the first cap the probe found, unpinned: `StreamSettings::start_codecs`). An unpinned
    /// codec nothing encodes in hardware falls through to the software encoder, as the core does.
    pub fn planned(&self, settings: &StreamSettings) -> Option<&EncoderCap> {
        let (codec, enforced) = settings.start_codecs(self.caps.first().map(|c| c.codec));
        self.caps.iter().find(|c| c.codec == codec).or_else(|| {
            (enforced == VideoCodec::Unknown).then(|| self.caps.iter().find(|c| !c.hardware)).flatten()
        })
    }

    /// Display label of the planned encoder for `settings`. For Crisp 4:4:4,
    /// prefers `chroma_444_label` so hybrid AMD-primary + NVIDIA/Intel machines
    /// report the actual 4:4:4 backend instead of the 4:2:0 AMF cap's label.
    pub fn planned_label(&self, settings: &StreamSettings) -> Option<gpui::SharedString> {
        let cap = self.planned(settings)?;
        if settings.chroma_444 {
            Some(cap.chroma_444_label.clone().unwrap_or_else(|| cap.label.clone()))
        } else {
            Some(cap.label.clone())
        }
    }

    /// Source at 120 fps on an encoder whose ceiling is 4K: measured not to keep up at 4K120 (a12, D-13).
    pub fn may_not_keep_up(&self, settings: &StreamSettings) -> bool {
        self.loaded
            && settings.resolution == StreamResolution::Source
            && settings.fps == 120
            && self.planned(settings).is_some_and(|c| c.hardware && c.max_width >= 3840 && c.max_height >= 2160)
    }
}

/// Load the codec capabilities when first needed (see the module doc). Any number of callers:
/// the model runs one load and none once they are loaded.
pub fn ensure_caps(cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    {
        let codecs = model.live.voice.codecs.read(cx);
        if codecs.loaded || codecs.refreshing {
            return;
        }
    }
    if !decibell_model::core::is_running() {
        return;
    }
    // The mirror exists before the answer arrives.
    Encoders::global(cx);
    actions::voice::init_codec_caps(false, cx);
}

/// Whether the model's codec store has caps yet (the Advanced codec row lists them).
pub fn model_caps_loaded(cx: &App) -> bool {
    cx.try_global::<Model>().is_some_and(|m| m.live.voice.codecs.read(cx).loaded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(codec: VideoCodec, hardware: bool, rate: u32) -> EncoderCap {
        EncoderCap {
            codec,
            hardware,
            backend: "x".into(),
            label: "x".into(),
            max_width: 3840,
            max_height: 2160,
            max_fps: if hardware { 120 } else { 60 },
            max_pixel_rate: rate,
            chroma_444: hardware && codec == VideoCodec::H265,
            chroma_444_label: None,
        }
    }

    #[test]
    fn software_ceilings_grey_presets_out() {
        let mut e = Encoders::default();
        assert!(e.can_encode(StreamResolution::P1080, 60), "no probe yet: nothing greyed");
        e.caps = vec![cap(VideoCodec::Av1, false, 1920 * 1080 * 30)];
        e.loaded = true;
        assert!(e.software_only());
        assert!(!e.can_encode(StreamResolution::P1080, 60), "Smooth");
        assert!(!e.can_encode(StreamResolution::Source, 30), "Sharp (judged at 1440p)");
        assert!(e.can_encode(StreamResolution::Source, 5), "5 fps detail");
        assert!(!e.supports_chroma_444(), "software SVT-AV1 has no 4:4:4");
        assert!(e.can_encode(StreamResolution::P720, 30), "Data saver");
        assert!(!e.can_encode(StreamResolution::P720, 120), "past the software encoder's fps");
        e.caps.push(cap(VideoCodec::H264Hw, true, 0));
        assert!(!e.software_only());
        assert!(!e.supports_chroma_444(), "H.264 alone has no HEVC 4:4:4");
        assert!(e.can_encode(StreamResolution::P1080, 120));
        e.caps.push(cap(VideoCodec::H265, true, 0));
        assert!(e.supports_chroma_444(), "hardware HEVC with chroma_444 enables 4:4:4");
    }

    #[test]
    fn the_planned_encoder_follows_the_codec() {
        let e = Encoders { caps: vec![cap(VideoCodec::H264Hw, true, 0), cap(VideoCodec::Av1, true, 0)], loaded: true, pinned: false };
        let mut s = StreamSettings::default();
        assert_eq!(e.planned(&s).map(|c| c.codec), Some(VideoCodec::H264Hw));
        s.enforced_codec = VideoCodec::Av1;
        assert_eq!(e.planned(&s).map(|c| c.codec), Some(VideoCodec::Av1));
        s.enforced_codec = VideoCodec::H265;
        assert_eq!(e.planned(&s), None, "an enforced codec nothing encodes");
        // A software-only machine: Auto plans the software encoder (the core falls through to
        // it because Auto sends the codec unpinned).
        let sw = Encoders { caps: vec![cap(VideoCodec::Av1, false, 1920 * 1080 * 30)], loaded: true, pinned: false };
        let auto = StreamSettings::default();
        assert_eq!(sw.planned(&auto).map(|c| (c.codec, c.hardware)), Some((VideoCodec::Av1, false)));
        let h264 = StreamSettings { enforced_codec: VideoCodec::H264Hw, ..StreamSettings::default() };
        assert_eq!(sw.planned(&h264), None, "H.264 pinned: no software H.264 encoder");
    }

    #[test]
    fn the_4k_120_note_follows_the_planned_encoder() {
        let source_120 = StreamSettings { resolution: StreamResolution::Source, fps: 120, ..StreamSettings::default() };

        // Unloaded caps: not shown.
        assert!(!Encoders::default().may_not_keep_up(&source_120));

        // Linux-like caps: H.264 hardware up to 3840×2160 @ 120.
        let linux = Encoders { caps: vec![cap(VideoCodec::H264Hw, true, 0)], loaded: true, pinned: false };
        assert!(linux.may_not_keep_up(&source_120));
        assert!(!linux.may_not_keep_up(&StreamSettings { resolution: StreamResolution::Source, fps: 60, ..StreamSettings::default() }));
        assert!(!linux.may_not_keep_up(&StreamSettings { resolution: StreamResolution::P1080, fps: 120, ..StreamSettings::default() }));
        assert!(!linux.may_not_keep_up(&StreamSettings { resolution: StreamResolution::P720, fps: 120, ..StreamSettings::default() }));

        // Windows-like caps: H.264 capped at 2560×1440 first, HEVC up to 3840×2160.
        let mut h264_1440 = cap(VideoCodec::H264Hw, true, 0);
        h264_1440.max_width = 2560;
        h264_1440.max_height = 1440;
        let windows = Encoders {
            caps: vec![h264_1440, cap(VideoCodec::H265, true, 0)],
            loaded: true,
            pinned: false,
        };
        assert!(!windows.may_not_keep_up(&source_120), "Auto plans H.264 (1440p ceiling)");
        let hevc = StreamSettings { enforced_codec: VideoCodec::H265, ..source_120.clone() };
        assert!(windows.may_not_keep_up(&hevc), "HEVC pinned reaches 4K");

        // Software-only caps: not shown.
        let sw = Encoders { caps: vec![cap(VideoCodec::Av1, false, 1920 * 1080 * 30)], loaded: true, pinned: false };
        assert!(!sw.may_not_keep_up(&source_120));
    }

    #[test]
    fn planned_label_uses_chroma_444_backend_on_hybrid_gpus() {
        let mut hevc = cap(VideoCodec::H265, true, 0);
        hevc.label = "AMF (AMD)".into();
        hevc.chroma_444 = true;
        hevc.chroma_444_label = Some("NVENC (NVIDIA)".into());
        let e = Encoders { caps: vec![hevc], loaded: true, pinned: false };

        let normal = StreamSettings { enforced_codec: VideoCodec::H265, chroma_444: false, ..StreamSettings::default() };
        assert_eq!(e.planned_label(&normal).as_deref(), Some("AMF (AMD)"));

        let crisp = StreamSettings { enforced_codec: VideoCodec::H265, chroma_444: true, ..StreamSettings::default() };
        assert_eq!(e.planned_label(&crisp).as_deref(), Some("NVENC (NVIDIA)"));
    }
}
