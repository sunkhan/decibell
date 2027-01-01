//! The codecs a stream can use, and what this machine can do with each.

/// A stream's codec. The wire's `VideoCodec` (proto/messages.proto) has two H.264 values
/// (hardware- and software-encoded); they are one bitstream to a decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
    /// Files only (attachment playback, [`crate::Timing`]): never a stream's codec, never
    /// advertised, decoded in software.
    Vp8,
    /// Files only, never advertised; decoded on the GPU where a hardware decoder has it
    /// (Vulkan Video, NVDEC, VA-API, D3D11VA), else in software.
    Vp9,
}

impl Codec {
    /// The codecs a stream can use: what is probed and advertised.
    pub const ALL: [Codec; 3] = [Codec::H264, Codec::Hevc, Codec::Av1];
    /// Every codec, those only files use included, in `index` order.
    pub(crate) const EVERY: [Codec; 5] =
        [Codec::H264, Codec::Hevc, Codec::Av1, Codec::Vp8, Codec::Vp9];

    /// Whether the hardware decoders are wired for this codec: the stream codecs, and VP9 (the
    /// commonest WebM codec; files only). VP8 goes straight to software.
    pub fn has_hardware_path(self) -> bool {
        matches!(self, Codec::H264 | Codec::Hevc | Codec::Av1 | Codec::Vp9)
    }

    /// A codec streams use: probed at start-up and advertised ([`Codec::ALL`]). The others are
    /// files' only, and a hardware decoder is tried on their test frame the first time a file
    /// needs it (`probe::file_codec_works`).
    pub fn is_stream_codec(self) -> bool {
        Codec::ALL.contains(&self)
    }

    /// From the wire's `VideoCodec` byte (`StreamFrame::codec`): 1 and 2 H.264, 3 H.265, 4 AV1.
    pub fn from_wire(codec: u8) -> Option<Codec> {
        match codec {
            1 | 2 => Some(Codec::H264),
            3 => Some(Codec::Hevc),
            4 => Some(Codec::Av1),
            _ => None,
        }
    }

    /// The wire value a client advertises decode support with (H.264 as `H264_HW`, as the
    /// renderer's `decoderProbe.ts` does).
    pub fn wire(self) -> u8 {
        match self {
            Codec::H264 => 1,
            Codec::Hevc => 3,
            Codec::Av1 => 4,
            // Not on the wire.
            Codec::Vp8 | Codec::Vp9 => 0,
        }
    }

    /// The name the stats overlay shows (the renderer's `codecLabel`).
    pub fn label(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "H.265",
            Codec::Av1 => "AV1",
            Codec::Vp8 => "VP8",
            Codec::Vp9 => "VP9",
        }
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }

    pub(crate) fn from_index(index: usize) -> Option<Codec> {
        Codec::EVERY.get(index).copied()
    }
}

/// How a stream is (or would be) decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodePath {
    /// On the GPU, into textures the renderer samples: no picture data touches the CPU.
    Hardware,
    /// On the CPU, one upload per picture.
    Software,
}

impl DecodePath {
    pub fn label(self) -> &'static str {
        match self {
            DecodePath::Hardware => "hardware",
            DecodePath::Software => "software",
        }
    }
}

/// The decoder a stream is (or would be) decoded with. The order of the variants is the order
/// they are tried in: `gpui-client/docs/video-design.md` §0.5.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DecodeBackend {
    /// Vulkan Video on the renderer's own device: every vendor's first choice.
    VulkanVideo,
    /// NVIDIA's NVDEC through CUDA, copied on the GPU into the renderer's textures.
    Nvdec,
    /// VA-API (AMD, Intel), its surfaces imported as DMA-BUFs into the renderer's device.
    Vaapi,
    /// Direct3D 11 Video Acceleration on the renderer's own device (Windows: every vendor's
    /// hardware decoder), one GPU copy into the renderer's textures.
    D3d11va,
    /// Apple VideoToolbox hardware decode into zero-copy `IOSurface`-backed `CVPixelBuffer`s
    /// composited directly in GPUI's Metal renderer via `CVMetalTextureCache`.
    VideoToolbox,
    /// FFmpeg's software decoders / dav1d, one upload per picture.
    Software,
}

impl DecodeBackend {
    pub const ALL: [DecodeBackend; 6] = [
        DecodeBackend::VulkanVideo,
        DecodeBackend::Nvdec,
        DecodeBackend::Vaapi,
        DecodeBackend::D3d11va,
        DecodeBackend::VideoToolbox,
        DecodeBackend::Software,
    ];

    pub fn path(self) -> DecodePath {
        match self {
            DecodeBackend::Software => DecodePath::Software,
            _ => DecodePath::Hardware,
        }
    }

    /// Whether this build has the decoder at all (Vulkan Video and VA-API are Linux's,
    /// D3D11VA is Windows', VideoToolbox is macOS', and NVDEC is built on Linux and Windows).
    /// One that is not built fails to open with a reason like any other.
    pub fn built_here(self) -> bool {
        match self {
            DecodeBackend::VulkanVideo | DecodeBackend::Vaapi => cfg!(vk),
            DecodeBackend::Nvdec => cfg!(vk) || cfg!(d3d),
            DecodeBackend::D3d11va => cfg!(d3d),
            DecodeBackend::VideoToolbox => cfg!(metal),
            DecodeBackend::Software => true,
        }
    }

    /// The name `DECIBELL_VIDEO_DECODER` takes and the stats print.
    pub fn label(self) -> &'static str {
        match self {
            DecodeBackend::VulkanVideo => "vulkan",
            DecodeBackend::Nvdec => "nvdec",
            DecodeBackend::Vaapi => "vaapi",
            DecodeBackend::D3d11va => "d3d11va",
            DecodeBackend::VideoToolbox => "videotoolbox",
            DecodeBackend::Software => "software",
        }
    }

    /// What the client shows for this decoder of `codec` (Settings → Codecs, the stats
    /// overlay): "Vulkan Video", "NVDEC", "VA-API", "D3D11VA", "VideoToolbox",
    /// "Software (dav1d)" / "Software (FFmpeg)".
    pub fn display_name(self, codec: Codec) -> &'static str {
        match (self, codec) {
            (DecodeBackend::VulkanVideo, _) => "Vulkan Video",
            (DecodeBackend::Nvdec, _) => "NVDEC",
            (DecodeBackend::Vaapi, _) => "VA-API",
            (DecodeBackend::D3d11va, _) => "D3D11VA",
            (DecodeBackend::VideoToolbox, _) => "VideoToolbox",
            (DecodeBackend::Software, Codec::Av1) => "Software (dav1d)",
            (DecodeBackend::Software, _) => "Software (FFmpeg)",
        }
    }

    pub fn from_label(label: &str) -> Option<DecodeBackend> {
        DecodeBackend::ALL
            .into_iter()
            .find(|backend| backend.label() == label.trim())
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }

    pub(crate) fn from_index(index: usize) -> Option<DecodeBackend> {
        DecodeBackend::ALL.get(index).copied()
    }
}

/// The streamer's encoder backend, parsed from Decibell's in-band keyframe
/// metadata tag (H.264 SEI, HEVC Suffix SEI, or AV1 `OBU_METADATA`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EncodeBackend {
    Nvenc,
    Amf,
    Qsv,
    Vaapi,
    SoftwareSvtAv1,
    VideoToolbox,
}

impl EncodeBackend {
    pub fn from_wire_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Self::Nvenc),
            2 => Some(Self::Amf),
            3 => Some(Self::Qsv),
            4 => Some(Self::Vaapi),
            5 => Some(Self::SoftwareSvtAv1),
            6 => Some(Self::VideoToolbox),
            _ => None,
        }
    }

    pub fn wire_tag(self) -> u8 {
        match self {
            Self::Nvenc => 1,
            Self::Amf => 2,
            Self::Qsv => 3,
            Self::Vaapi => 4,
            Self::SoftwareSvtAv1 => 5,
            Self::VideoToolbox => 6,
        }
    }

    pub fn is_hardware(self) -> bool {
        !matches!(self, Self::SoftwareSvtAv1)
    }

    /// Human-readable path + API for the stream details overlay:
    /// `"Hardware (NVENC)"`, `"Hardware (AMF)"`, `"Hardware (Quick Sync)"`,
    /// `"Hardware (VA-API)"`, `"Hardware (VideoToolbox)"`, `"Software (SVT-AV1)"`.
    pub fn display_path(self) -> &'static str {
        match self {
            Self::Nvenc => "Hardware (NVENC)",
            Self::Amf => "Hardware (AMF)",
            Self::Qsv => "Hardware (Quick Sync)",
            Self::Vaapi => "Hardware (VA-API)",
            Self::VideoToolbox => "Hardware (VideoToolbox)",
            Self::SoftwareSvtAv1 => "Software (SVT-AV1)",
        }
    }
}

/// A decoder that was tried for a codec and is not used: why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedBackend {
    pub codec: Codec,
    pub backend: DecodeBackend,
    pub reason: std::sync::Arc<str>,
}

/// What this machine does with one codec: the answer to "which codecs can this client decode"
/// (the renderer's `probeDecoders`), from the driver and the linked FFmpeg, not from a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodecSupport {
    pub codec: Codec,
    /// `None`: no decoder at all; the client must not advertise the codec.
    pub path: Option<DecodePath>,
    /// The decoder a stream of this codec gets (the first of the order that works).
    pub backend: Option<DecodeBackend>,
    /// The answer comes from decoding a test frame on that decoder ([`crate::VideoHub::probe_capabilities`]),
    /// not only from what the driver and the FFmpeg build list.
    pub probed: bool,
    /// The largest picture the hardware decoder takes (the driver's answer). `None` for
    /// software and where the driver does not say.
    pub max_size: Option<(u32, u32)>,
}

impl CodecSupport {
    pub(crate) fn none(codec: Codec) -> CodecSupport {
        CodecSupport {
            codec,
            path: None,
            backend: None,
            probed: false,
            max_size: None,
        }
    }

    /// `self` when `keep`, else "cannot".
    pub(crate) fn filter(self, keep: bool) -> CodecSupport {
        if keep {
            self
        } else {
            CodecSupport::none(self.codec)
        }
    }
}
