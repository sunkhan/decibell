//! Per-encoder option strings for low-latency screen-share encoding.
//! Values from the design spec §6 — kept as plain data so the
//! encoder.rs initialization code stays small.
//!
//! Every name AND value here is checked against the FFmpeg n8.0.1 option
//! tables (libavcodec/nvenc_{h264,hevc,av1}.c, amfenc_{h264,hevc,av1}.c).
//! Two failure modes to keep in mind when editing:
//!  - an unknown option NAME is silently left unconsumed by avcodec_open2
//!    (e.g. NVENC spells it `forced-idr`, AMF/QSV `forced_idr` — the wrong
//!    spelling does nothing at all);
//!  - an invalid VALUE fails avcodec_open2, and the stream falls back to
//!    the renderer's WebCodecs path.
//!
//! Not cfg(windows) only so the tests below run on every platform; the
//! Windows encoder uses `preset_for` / `dynamic_opts`, the Linux encoder
//! `vaapi_opts`, and both `detail_opts` and `software_opts`.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

pub struct PresetOptions {
    /// Key/value pairs forwarded to AVDictionary at avcodec_open2 time.
    pub opts: &'static [(&'static str, &'static str)],
}

/// Overrides for a 5 fps stream (`detail`: 5 fps under Advanced),
/// laid over `preset_for` here and over the Linux encoder's own options: each
/// encoder's quality preset in place of its fastest. At 5 fps a frame has
/// 200 ms to encode; zero B-frames and the low-latency rate control stay.
pub fn detail_opts(encoder_name: &str) -> &'static [(&'static str, &'static str)] {
    match encoder_name {
        "h264_nvenc" | "hevc_nvenc" | "av1_nvenc" => &[("preset", "p7"), ("tune", "hq")],
        "h264_amf" | "hevc_amf" | "av1_amf" => &[("quality", "quality")],
        // qsvenc.h "preset": TargetUsage 1 (best quality) .. 7 (speed).
        "h264_qsv" | "hevc_qsv" | "av1_qsv" => &[("preset", "slower")],
        // VAAPI has no portable quality knob (compression_level means a
        // different scale per driver): the driver's default stays. Software
        // picks its preset in `software_opts`.
        _ => &[],
    }
}

/// Overrides for an unsubsampled 4:4:4 chroma stream (`Crisp 4:4:4`, HEVC
/// Range Extensions), laid over `preset_for` / `nvenc_linux_opts` / `vaapi_opts`:
///  - `hevc_nvenc`: `profile=rext` + `rgb_mode=yuv444` (FFmpeg 8
///    `libavcodec/nvenc_hevc.c` / `nvenc.c`: converts packed `BGRA` input
///    directly to YUV 4:4:4 on the GPU instead of downsampling to 4:2:0) +
///    `slices=4` so viewers' `FF_THREAD_SLICE` software HEVC decoder decodes
///    4 slices in parallel across CPU cores with zero added latency (overrides
///    Linux's 4:2:0 Chromium-compat `slices=1`).
///  - `hevc_qsv` / `hevc_vaapi`: `profile=rext` (paired with `AV_PIX_FMT_VUYX`
///    / `DXGI_FORMAT_AYUV` 4:4:4 input surfaces on Intel Gen12/Xe/Arc+).
/// Every other encoder (AMF, H.264, AV1, software) returns empty.
pub fn chroma_444_opts(encoder_name: &str) -> &'static [(&'static str, &'static str)] {
    match encoder_name {
        "hevc_nvenc" => &[("profile", "rext"), ("rgb_mode", "yuv444"), ("slices", "4")],
        "hevc_qsv" | "hevc_vaapi" => &[("profile", "rext")],
        _ => &[],
    }
}

/// Seconds between a stream's periodic keyframes (5 fps `detail` streams:
/// `DETAIL_KEYFRAME_SECS`), on both OSes. It was 2 s on Linux and 4 s on
/// Windows. A keyframe has to fit the rate-control buffer, so on a still
/// screen of text it comes out far coarser than the picture the frames
/// before it had built up, and the picture needs about half a second to
/// recover: measured on a still 720p document at 3 Mbps, 52 dB before the
/// keyframe, 19 to 24 dB on it, 48 dB again 0.6 s later
/// (docs/superpowers/specs/2026-11-26-encoders-every-vendor-design.md,
/// "Quality"). Every 2 s that is a visible pulse. Nobody waits for a
/// periodic keyframe: a viewer who joins or loses a frame asks for one and
/// asks again every 0.5 to 1 s until it comes (video_receiver.rs), and a
/// forced keyframe is the very next frame. This is the safety net under
/// that path.
pub const STREAM_KEYFRAME_SECS: u32 = 10;

/// Periodic keyframe interval for high-FPS clippable / Live Rewind streams
/// (including `Crisp 4:4:4` at ≥30 fps). Bounds worst-case exact-seek
/// decode-and-skip to 4 s (~240 frames @ 60 fps, ~150–300 ms on GPU) while
/// aligning cleanly with the community server's 2 s DVR segments.
pub const CLIPPABLE_KEYFRAME_SECS: u32 = 4;

/// A `detail` stream's keyframe interval. Every keyframe briefly softens a
/// still slide (it has to fit the rate-control buffer, while the frames
/// before it had refined the picture), and the usual 2 to 4 s made that a
/// pulse. A viewer joining or losing packets asks for a keyframe anyway;
/// this is only the safety net.
pub const DETAIL_KEYFRAME_SECS: u32 = 60;

/// Resolve the periodic IDR keyframe interval in seconds for a screen share.
///
/// - `detail` (5 fps): always 60 s (at 5 fps that is at most 300 frames, fast to seek,
///   and prevents periodic softening on static slides/text).
/// - `!detail && clippable_gop` (including `Crisp 4:4:4` ≥30 fps): 4 s for snappy Live Rewind.
/// - `!detail && !clippable_gop`: 60 s for `chroma_444`, 10 s otherwise.
pub const fn stream_keyframe_secs(detail: bool, chroma_444: bool, clippable_gop: bool) -> u32 {
    if detail {
        DETAIL_KEYFRAME_SECS
    } else if clippable_gop {
        CLIPPABLE_KEYFRAME_SECS
    } else if chroma_444 {
        DETAIL_KEYFRAME_SECS
    } else {
        STREAM_KEYFRAME_SECS
    }
}

/// What every NVENC stream is opened with, whatever the codec and the OS
/// (libavcodec/nvenc.c and nvenc_{h264,hevc,av1}.c, FFmpeg 8.0 / 8.1; each
/// measured on an RTX 4080, design record "Quality"):
///
///  - `forced-idr=1`: a forced keyframe (pict_type = I) is otherwise a
///    non-IDR intra frame (NV_ENC_PIC_FLAG_FORCEINTRA) that a watcher
///    cannot join on.
///  - `zerolatency=1`: no reordering delay in the driver (there are no
///    B-frames to reorder; stated so a preset cannot bring one in).
///
/// `delay` and `multipass` come from `nvenc_sized_opts` (they depend on
/// the stream's size) and `rc` from `nvenc_rc`.
const NVENC_STREAM: [(&str, &str); 2] = [("forced-idr", "1"), ("zerolatency", "1")];

/// The pixel rate (width × height × fps) of 1080p60.
const PIXEL_RATE_1080P60: u64 = 1920 * 1080 * 60;

/// NVENC's `delay`: how many frames FFmpeg queues before it hands a
/// packet back (nvenc.c `output_ready`: a packet is released once `delay`
/// frames are in the encoder). Its default is the surface count less one,
/// 3: every stream ran **two frames late**, 67 ms at 30 fps, 33 ms at
/// 60 fps and 400 ms at 5 fps, on both OSes.
///
///  - `0` up to 1080p60's pixel rate (every preset on a screen up to
///    1440p): the packet comes back from the call that sent its frame.
///    It also leaves no room for a look-ahead: a `detail` stream's
///    `preset=p7 tune=hq` brought h264_nvenc a 28-frame one, over five
///    seconds at 5 fps (FFmpeg now logs "Lookahead not enabled" when such
///    a stream opens).
///    That call then waits for the upload and the encode instead of
///    returning when the frame is queued: on Linux (BGRA frames copied
///    from the capture) it measured 2.4 ms at 720p, 6.5 ms at 1080p,
///    10 ms at 1440p and 28 ms at 4K (queued: 1 ms at 720p, 4 ms at
///    1440p, 14 ms at 4K).
///  - `2` above it: one frame late (17 ms at 60 fps), and the call returns
///    as soon as the frame is queued. Past 1080p60 the waiting call would
///    take more than half the frame interval, and at 1440p120 or 4K60 more
///    than all of it: the stream would lose frames to save a frame of
///    delay.
pub fn nvenc_delay(width: u32, height: u32, fps: u32) -> &'static str {
    if width as u64 * height as u64 * fps as u64 <= PIXEL_RATE_1080P60 {
        "0"
    } else {
        "2"
    }
}

/// NVENC's `preset` by pixel rate: `p5` up to 4K30 (covers 720p, 1080p60,
/// 1080p120, 1440p60, and 4K30 for cleaner macroblock/CTU decisions on both
/// Windows and Linux), dropping to `p4` above 4K30 (4K60, 1440p120, 4K120)
/// so high-pixel-rate streams keep extra encoder headroom.
pub fn nvenc_preset(width: u32, height: u32, fps: u32) -> &'static str {
    let pixel_rate = width as u64 * height as u64 * fps as u64;
    if pixel_rate <= 3840 * 2160 * 30 {
        "p5"
    } else {
        "p4"
    }
}

/// The NVENC options that follow the stream's size, for both OSes.
pub fn nvenc_sized_opts(width: u32, height: u32, fps: u32) -> [(&'static str, &'static str); 3] {
    [
        ("preset", nvenc_preset(width, height, fps)),
        ("delay", nvenc_delay(width, height, fps)),
        ("multipass", nvenc_multipass(width, height, fps)),
    ]
}

/// Zero-latency spatial adaptive quantization options for NVENC.
///
/// Spatial AQ operates strictly within the current frame (0 frames of delay)
/// and shifts bits from complex/noisy regions into flat/low-contrast surfaces
/// (dark scenes, UI gradients, shadows, text backgrounds) where 8-bit 4:2:0
/// banding and blocking are most visible.
///
/// Option spellings match FFmpeg 8.x `libavcodec/nvenc_{h264,hevc,av1}.c`:
/// `h264_nvenc` and `av1_nvenc` spell it `spatial-aq`, while `hevc_nvenc`
/// spells it `spatial_aq`; all three use `aq-strength`.
pub fn nvenc_aq_opts(encoder_name: &str) -> &'static [(&'static str, &'static str)] {
    match encoder_name {
        "h264_nvenc" | "av1_nvenc" => &[("spatial-aq", "1"), ("aq-strength", "8")],
        "hevc_nvenc" => &[("spatial_aq", "1"), ("aq-strength", "8")],
        _ => &[],
    }
}

/// NVENC's `multipass` for a stream: a first pass over each frame before
/// it is coded, inside the same encode call (no frame is held back).
/// Single-pass low-delay rate control has to guess a frame's size: it
/// overshot the buffer on keyframes (HEVC 67 KB and AV1 126 KB into a
/// 50 KB buffer) and then starved the frames after them, left HEVC at 56
/// to 88% of its bitrate on scrolling text, and ran AV1 21 to 29% over on
/// noisy video. With the first pass all three stay within 2% of the
/// target and keyframes fit the buffer.
///
///  - `fullres` up to 4K30's pixel rate (1440p60 is just under it): the
///    first pass at full size. It costs NVENC time, not delay: the
///    encoder's utilisation on an RTX 4080 went from 15% to 20% at 1440p60
///    (about 0.8 ms a frame more).
///  - `qres` above that, up to 4K60: a quarter-size first pass, for the
///    sizes where an older or smaller GPU has the least time to spare.
///  - `disabled` beyond 4K60.
pub fn nvenc_multipass(width: u32, height: u32, fps: u32) -> &'static str {
    let pixel_rate = width as u64 * height as u64 * fps as u64;
    if pixel_rate <= 3840 * 2160 * 30 {
        "fullres"
    } else if pixel_rate <= 3840 * 2160 * 60 {
        "qres"
    } else {
        "disabled"
    }
}

/// NVENC rate control per codec. HEVC and AV1: `cbr`. H.264: `vbr`, which
/// with the peak equal to the target (`rc_max_rate == bit_rate`) and the
/// same buffer is the same constraint without the padding: h264_nvenc in
/// CBR fills every frame up to the bitrate with filler NAL units (FFmpeg
/// always asks it for HRD timing SEI), so a still screen uploaded its
/// whole bitrate in stuffing: 11 KB of filler in every 12.5 KB frame at
/// 3 Mbps. On moving content the two modes measured the same bitrate and
/// quality; HEVC's CBR output is bit-identical to its VBR already.
fn nvenc_rc(encoder_name: &str) -> &'static str {
    if encoder_name == "h264_nvenc" {
        "vbr"
    } else {
        "cbr"
    }
}

/// The rate-control buffer (VBV / HRD) an encoder is opened with, in bits:
/// `encode_util::vbv_bits` (four frames, at most 400 ms), and for hardware
/// H.264 and HEVC encoders at least 133 ms (four frames at 30 fps). Four
/// frames at 60 fps is only 67 ms, which squeezes keyframes and scene cuts
/// hard (1.4 to 1.9 dB whole-stream loss measured on 1080p60 text at 10 Mbps).
///
/// Not AV1: with more than four frames of buffer `av1_nvenc`'s two-pass rate
/// control ran 61% over its bitrate on noisy 1080p60 video (19% at 4K60);
/// at four frames it holds within 2%. Software SVT-AV1 also keeps four frames.
pub fn rate_buffer_bits(encoder_name: &str, bitrate_kbps: u32, fps: u32) -> i32 {
    let frames = super::encode_util::vbv_bits(bitrate_kbps, fps);
    match encoder_name {
        "h264_nvenc"
        | "hevc_nvenc"
        | "h264_amf"
        | "hevc_amf"
        | "h264_qsv"
        | "hevc_qsv"
        | "h264_vaapi"
        | "hevc_vaapi" => {
            let floor = (bitrate_kbps as u64 * 1000 * 2 / 15).min(i32::MAX as u64) as i32;
            frames.max(floor)
        }
        _ => frames,
    }
}

/// The Linux encoder's NVENC options (BGRA in; `encoder_linux.rs`).
///  - `preset`: `nvenc_preset` (`p5` up to 4K30, `p4` above).
///  - Spatial AQ: `nvenc_aq_opts` (0-latency perceptual quality improvement).
///  - HEVC: `tune=ll slices=1`. With `tune=ull` Chromium's WebCodecs
///    decoder rendered only the top-left quarter of the picture; H.264 and
///    AV1 stay on `ull`.
pub fn nvenc_linux_opts(encoder_name: &str, width: u32, height: u32, fps: u32) -> Vec<(&'static str, &'static str)> {
    let mut opts = vec![
        ("preset", nvenc_preset(width, height, fps)),
        ("rc", nvenc_rc(encoder_name)),
    ];
    let delay = nvenc_delay(width, height, fps);
    opts.extend([
        ("delay", delay),
        ("multipass", nvenc_multipass(width, height, fps)),
        // FFmpeg's default allocates 4+ pinned host BGRA surfaces + CUDA NV12 surfaces +
        // bitstream buffers (~50–75 MiB extra at 1080p–1440p). `delay=0` (<= 1080p60) needs
        // 2 surfaces; `delay=2` (> 1080p60) keeps one async frame in flight with 3 surfaces.
        ("surfaces", if delay == "0" { "2" } else { "3" }),
    ]);
    if encoder_name == "hevc_nvenc" {
        opts.extend([("tune", "ll"), ("slices", "1")]);
    } else {
        opts.push(("tune", "ull"));
    }
    opts.extend(nvenc_aq_opts(encoder_name));
    opts.extend(NVENC_STREAM);
    opts
}

pub fn preset_for(encoder_name: &str) -> PresetOptions {
    match encoder_name {
        // NVENC on Windows (D3D11 NV12 in). `NVENC_STREAM`, `nvenc_rc`, and
        // `nvenc_aq_opts` spelled out (a test keeps them in step with Linux):
        // forced-idr=1, zerolatency=1, spatial AQ enabled (0-frame delay);
        // rc=vbr for H.264 (no filler), cbr for the others. `preset`, `delay`,
        // and `multipass` are laid over these by `nvenc_sized_opts`.
        // SPS/PPS repeat on every IDR without GLOBAL_HEADER (repeatSPSPPS).
        "h264_nvenc" => PresetOptions {
            opts: &[
                ("preset", "p5"),
                ("tune", "ull"),
                ("rc", "vbr"),
                ("b_ref_mode", "disabled"),
                ("spatial-aq", "1"),
                ("aq-strength", "8"),
                ("forced-idr", "1"),
                ("zerolatency", "1"),
            ],
        },
        "hevc_nvenc" => PresetOptions {
            opts: &[
                ("preset", "p5"),
                ("tune", "ull"),
                ("rc", "cbr"),
                ("b_ref_mode", "disabled"),
                ("spatial_aq", "1"),
                ("aq-strength", "8"),
                ("forced-idr", "1"),
                ("zerolatency", "1"),
            ],
        },
        // NVENC repeats the AV1 sequence header on every keyframe
        // unconditionally (repeatSeqHdr = 1).
        "av1_nvenc" => PresetOptions {
            opts: &[
                ("preset", "p5"),
                ("tune", "ull"),
                ("rc", "cbr"),
                ("spatial-aq", "1"),
                ("aq-strength", "8"),
                ("forced-idr", "1"),
                ("zerolatency", "1"),
            ],
        },
        // AMF, common to all three:
        //  - usage=lowlatency, NOT ultralowlatency: AMF Init fails with ULL
        //    on pre-RDNA parts (AMF issue #410).
        //  - quality=balanced: noticeably cleaner than `speed` on 1080p60+
        //    while staying well within VCN real-time budgets.
        //  - forced_idr=1: the default (0) turns a forced keyframe into a
        //    plain I (AV1: intra-only) frame that amfenc doesn't flag as key.
        //  - frame skipping off: rate-control skips can starve amfenc's
        //    hwsurfaces accounting and spin it in its blocking loop.
        "h264_amf" => PresetOptions {
            opts: &[
                ("usage", "lowlatency"),
                ("quality", "balanced"),
                ("rc", "cbr"),
                ("enforce_hrd", "true"),
                ("forced_idr", "1"),
                // AMF_VIDEO_ENCODER_LOWLATENCY_MODE (bool).
                ("latency", "1"),
                ("frame_skipping", "0"),
            ],
        },
        "hevc_amf" => PresetOptions {
            opts: &[
                ("usage", "lowlatency"),
                ("quality", "balanced"),
                ("rc", "cbr"),
                ("enforce_hrd", "true"),
                ("forced_idr", "1"),
                // AMF_VIDEO_ENCODER_HEVC_LOWLATENCY_MODE (bool).
                ("latency", "1"),
                ("skip_frame", "0"),
                // VPS/SPS/PPS in front of every IDR (default: none).
                ("header_insertion_mode", "idr"),
            ],
        },
        "av1_amf" => PresetOptions {
            opts: &[
                ("usage", "lowlatency"),
                ("quality", "balanced"),
                ("rc", "cbr"),
                ("enforce_hrd", "true"),
                ("forced_idr", "1"),
                // AMF_VIDEO_ENCODER_AV1_ENCODING_LATENCY_MODE (enum, not bool).
                ("latency", "lowest_latency"),
                ("skip_frame", "0"),
                // Sequence header on every key frame (KEY_FRAME_ALIGNED).
                ("header_insertion_mode", "frame"),
            ],
        },
        // Quick Sync (libavcodec/qsvenc.h QSV_COMMON_OPTS, qsvenc_{h264,hevc,
        // av1}.c; names checked against n8.0.1 and 8.1.3).
        //  - preset=fast (TargetUsage 5): noticeably cleaner than veryfast
        //    (TU 7) on 1080p60 while staying well within real-time budgets.
        //  - async_depth=1: the default (4) lets the runtime hold four
        //    frames before the first packet comes out.
        //  - forced_idr=1: a forced keyframe (pict_type I) is an IDR.
        //  - scenario=displayremoting: hint for screen content.
        //  - h264 only: look_ahead=0 (default is on, which buffers frames).
        "h264_qsv" => PresetOptions {
            opts: &[
                ("preset", "fast"),
                ("async_depth", "1"),
                ("forced_idr", "1"),
                ("scenario", "displayremoting"),
                ("look_ahead", "0"),
            ],
        },
        "hevc_qsv" | "av1_qsv" => PresetOptions {
            opts: &[
                ("preset", "fast"),
                ("async_depth", "1"),
                ("forced_idr", "1"),
                ("scenario", "displayremoting"),
            ],
        },
        _ => PresetOptions { opts: &[] },
    }
}

/// VAAPI encoder options, the same for h264_vaapi / hevc_vaapi / av1_vaapi
/// (libavcodec/vaapi_encode.h VAAPI_ENCODE_COMMON_OPTIONS, hw_base_encode.h
/// HW_BASE_ENCODE_COMMON_OPTIONS; checked against FFmpeg 8.0 and 8.1.3).
/// NOT verified on AMD or Intel hardware (tools/verify-encoders.md).
///
///  - async_depth=1: with the default (2) hw_base_encode.c's receive_packet
///    returns EAGAIN until two frames are queued, i.e. one frame of latency.
///  - idr_interval=0: every GOP's I frame is an IDR (the default, stated).
///  - B-frames are off through `max_b_frames = 0` (b_depth follows it).
///  - low_power is left at 0: vaapi_encode.c then accepts VAEntrypointEncSlice
///    or EncSliceLP, whichever the driver has (radeonsi: EncSlice only;
///    newer Intel, Arc / Meteor Lake: EncSliceLP only), where low_power=1
///    would insist on EncSliceLP and fail on AMD.
///  - A forced keyframe needs no option: pict_type I on the input frame is a
///    forced IDR (hw_base_encode.c).
///  - Parameter sets: vaapi_encode.c writes the packed sequence header
///    (SPS/PPS, VPS, the AV1 sequence header) with every IDR when the driver
///    takes packed headers (iHD, recent radeonsi); a driver that
///    does not writes its own with every IDR. The encoder's H.264 / HEVC
///    caches cover a keyframe that still arrives without.
///  - The bitrate cannot change while the encoder runs (vaapi_encode reads
///    it at init only), as with NVENC on Linux.
pub fn vaapi_opts() -> &'static [(&'static str, &'static str)] {
    &[("async_depth", "1"), ("idr_interval", "0")]
}

/// `rc_mode` values the VAAPI open tries in order (None = let FFmpeg pick:
/// CBR / VBR / CQP by what the driver lists). CBR is what the presets mean;
/// radeonsi lists CQP / CBR / VBR and iHD CQP / CBR / VBR / ICQ / QVBR, so the
/// first normally opens. Intel generations whose low-power encoder needs HuC
/// firmware for CBR fail it without, and get VBR capped at the target.
pub const VAAPI_RC_LADDER: [Option<&str>; 3] = [Some("CBR"), Some("VBR"), None];

/// Options for the software encoder (FFmpeg's libsvtav1, SVT-AV1 4.x): a
/// low-delay, screen-content configuration. Every choice here was measured
/// (docs/superpowers/specs/2026-11-26-encoders-every-vendor-design.md §6).
///
/// libsvtav1.c takes the rest from the codec context: CBR because
/// `rc_max_rate == bit_rate`, the keyframe distance from `gop_size`, the
/// buffer from `rc_buffer_size`, and a key frame for an input frame whose
/// pict_type is I (SVT-AV1 4.x honours that in low-delay mode without any
/// flag. Only 4.2 was run: FFmpeg's libsvtav1.c says earlier versions
/// take no keyframe requests, so the build is to use 4.0 or later, and the
/// harness's forced-keyframe check tells if one does not).
///
///  - pred-struct=1: low delay. Frames come out in order, and SVT-AV1's
///    packet call then blocks until the frame just sent is encoded
///    (enc_handle.c svt_av1_enc_get_packet), so a frame's packet is back
///    when the encode call returns, as with a hardware encoder.
///  - NOT rtc=1. SVT-AV1's real-time mode is tuned for camera video: on a
///    page of text it measured 9 dB PSNR-Y worse at the same preset and
///    bitrate, cost more CPU, and undershot the bitrate by a sixth.
///  - scm=1: screen-content tools (palette, intra block copy) on. They
///    are the difference between preset 8 (near lossless text at 4 Mbps)
///    and the faster presets, where SVT-AV1 drops them.
///  - lookahead=0, enable-tf=0: nothing that holds frames back or blends
///    them.
///  - No `lp`: SVT-AV1 picks its parallelism from the core count.
///  - The sequence header is in band on every key frame (SVT-AV1 writes one
///    at the start of each key frame's temporal unit), so no description is
///    sent.
pub fn software_opts(width: u32, height: u32, fps: u32, logical_cpus: usize, detail: bool) -> Vec<(&'static str, String)> {
    use super::encoder_backend::software_preset;
    // DECIBELL_SVT_PRESET overrides the measured choice, for measuring it
    // again (encoder_harness::software_measurements).
    let preset = std::env::var("DECIBELL_SVT_PRESET")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|p| (4..=13).contains(p))
        .unwrap_or_else(|| software_preset(width, height, fps, logical_cpus, detail));
    let mut params = "pred-struct=1:scm=1:lookahead=0:enable-tf=0".to_string();
    // DECIBELL_SVT_PARAMS: extra `key=value:…` appended (a later key wins),
    // for trying settings without a rebuild.
    if let Ok(extra) = std::env::var("DECIBELL_SVT_PARAMS") {
        if !extra.trim().is_empty() {
            params.push(':');
            params.push_str(extra.trim());
        }
    }
    vec![("preset", preset.to_string()), ("svtav1-params", params)]
}

/// `key=value:key=value` from a development environment variable (empty
/// when unset): options laid over an encoder's block to measure a setting
/// without a rebuild. Never set by the clients.
pub fn env_overrides(var: &str) -> Vec<(String, String)> {
    let Ok(text) = std::env::var(var) else {
        return Vec::new();
    };
    text.split(':')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .filter(|(k, _)| !k.is_empty())
        .collect()
}

/// h264_amf's `header_spacing` option range is -1..=1000; a larger value
/// makes avcodec_open2 fail outright.
const AMF_MAX_HEADER_SPACING: u32 = 1000;

/// Options whose value depends on the session (GOP length), applied after
/// `preset_for`.
pub fn dynamic_opts(encoder_name: &str, gop: u32) -> Vec<(&'static str, String)> {
    match encoder_name {
        // SPS/PPS every `gop` frames — i.e. on the periodic IDRs. Forced
        // IDRs get them from forced_idr (amfenc sets INSERT_SPS/PPS on those
        // frames); anything that still slips through is patched by
        // Encoder::for_each_packet.
        "h264_amf" => vec![(
            "header_spacing",
            gop.clamp(1, AMF_MAX_HEADER_SPACING).to_string(),
        )],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(name: &str, key: &str, value: &str) -> bool {
        preset_for(name).opts.iter().any(|(k, v)| *k == key && *v == value)
    }

    #[test]
    fn nvenc_h264_uses_p5_preset_and_spatial_aq() {
        assert!(has("h264_nvenc", "preset", "p5"));
        assert!(has("h264_nvenc", "spatial-aq", "1"));
        assert!(has("hevc_nvenc", "spatial_aq", "1"));
        assert!(has("av1_nvenc", "spatial-aq", "1"));
    }

    fn linux_hevc() -> Vec<(&'static str, &'static str)> {
        nvenc_linux_opts("hevc_nvenc", 1920, 1080, 30)
    }

    #[test]
    fn nvenc_holds_no_frame_up_to_1080p60_and_one_above() {
        // Data saver, 1080p30, Smooth, Sharp on a 1440p screen, Slides.
        for (w, h, fps) in [(1280, 720, 30), (1920, 1080, 30), (1920, 1080, 60), (2560, 1440, 30), (3840, 2160, 5)] {
            assert_eq!(nvenc_delay(w, h, fps), "0", "{w}x{h}@{fps}");
        }
        // Where the waiting call would not fit: one frame, never the
        // default's two.
        for (w, h, fps) in [(2560, 1440, 60), (3840, 2160, 30), (2560, 1440, 120), (3840, 2160, 60), (1920, 1080, 120)] {
            assert_eq!(nvenc_delay(w, h, fps), "2", "{w}x{h}@{fps}");
        }
        assert_eq!(
            nvenc_sized_opts(1280, 720, 30),
            [("preset", "p5"), ("delay", "0"), ("multipass", "fullres")]
        );
        assert_eq!(
            nvenc_sized_opts(2560, 1440, 120),
            [("preset", "p4"), ("delay", "2"), ("multipass", "qres")]
        );
    }

    #[test]
    fn nvenc_first_pass_follows_the_pixel_rate() {
        // Every preset: Data saver, Smooth, Sharp and Slides on a 1440p or
        // 4K screen.
        assert_eq!(nvenc_multipass(1280, 720, 30), "fullres");
        assert_eq!(nvenc_multipass(1920, 1080, 60), "fullres");
        assert_eq!(nvenc_multipass(2560, 1440, 30), "fullres");
        assert_eq!(nvenc_multipass(2560, 1440, 60), "fullres");
        assert_eq!(nvenc_multipass(3840, 2160, 30), "fullres");
        assert_eq!(nvenc_multipass(3840, 2160, 5), "fullres");
        assert_eq!(nvenc_multipass(1920, 1080, 120), "fullres");
        // Advanced, past 4K30's pixel rate.
        assert_eq!(nvenc_multipass(2560, 1440, 120), "qres");
        assert_eq!(nvenc_multipass(3840, 2160, 60), "qres");
        assert_eq!(nvenc_multipass(3840, 2160, 120), "disabled");
    }

    #[test]
    fn nvenc_streams_share_their_rate_and_latency_rules_on_both_oses() {
        for name in ["h264_nvenc", "hevc_nvenc", "av1_nvenc"] {
            let linux = nvenc_linux_opts(name, 1920, 1080, 60);
            assert!(linux.contains(&("multipass", "fullres")), "{name}");
            assert!(linux.contains(&("delay", "0")), "{name}");
            assert!(linux.contains(&("surfaces", "2")), "{name}");
            let linux_1440p60 = nvenc_linux_opts(name, 2560, 1440, 60);
            assert!(linux_1440p60.contains(&("delay", "2")), "{name} 1440p60");
            assert!(linux_1440p60.contains(&("surfaces", "3")), "{name} 1440p60");
            for (k, v) in NVENC_STREAM.into_iter().chain([("rc", nvenc_rc(name))]) {
                assert!(has(name, k, v), "{name} on Windows: {k}={v}");
                assert!(linux.contains(&(k, v)), "{name} on Linux: {k}={v}");
            }
            // One value per key.
            for (i, (k, _)) in linux.iter().enumerate() {
                assert!(!linux[i + 1..].iter().any(|(k2, _)| k2 == k), "{name}: duplicate {k}");
            }
            // Nothing that looks ahead or reorders.
            for opts in [linux.as_slice(), preset_for(name).opts] {
                assert!(!opts.iter().any(|(k, _)| matches!(*k, "rc-lookahead" | "bf" | "temporal-aq")), "{name}");
            }
        }
        // H.264 in CBR pads every frame with filler up to the bitrate.
        assert_eq!(nvenc_rc("h264_nvenc"), "vbr");
        assert_eq!(nvenc_rc("hevc_nvenc"), "cbr");
        assert_eq!(nvenc_rc("av1_nvenc"), "cbr");
        // HEVC on Linux keeps the tuning Chromium decodes whole.
        assert!(linux_hevc().contains(&("tune", "ll")));
        assert!(linux_hevc().contains(&("slices", "1")));
    }

    #[test]
    fn nvenc_option_names_are_spelled_as_ffmpeg_spells_them() {
        // An unknown name is silently ignored by avcodec_open2: these are
        // the spellings in libavcodec/nvenc_{h264,hevc,av1}.c.
        const KNOWN: [&str; 13] = [
            "preset",
            "tune",
            "rc",
            "b_ref_mode",
            "spatial-aq",
            "spatial_aq",
            "aq-strength",
            "delay",
            "multipass",
            "surfaces",
            "forced-idr",
            "zerolatency",
            "slices",
        ];
        for name in ["h264_nvenc", "hevc_nvenc", "av1_nvenc"] {
            for (k, _) in preset_for(name).opts.iter().chain(nvenc_linux_opts(name, 1280, 720, 30).iter()) {
                assert!(KNOWN.contains(k), "{name}: {k}");
            }
        }
        // b_ref_mode is an H.264 / HEVC B-frame option here; av1_nvenc's
        // tiles are `tile-columns` / `tile-rows` (the underscore spelling
        // did nothing).
        assert!(!preset_for("av1_nvenc").opts.iter().any(|(k, _)| k.starts_with("tile")));
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn every_hardware_option_key_exists_in_linked_ffmpeg() {
        use std::ffi::CString;
        let _ = ffmpeg_next::init();
        let encoders = [
            "h264_nvenc", "hevc_nvenc", "av1_nvenc",
            "h264_amf", "hevc_amf", "av1_amf",
            "h264_qsv", "hevc_qsv", "av1_qsv",
        ];
        for name in encoders {
            let cname = CString::new(name).unwrap();
            let codec = unsafe { ffmpeg_next::sys::avcodec_find_encoder_by_name(cname.as_ptr()) };
            if codec.is_null() {
                continue;
            }
            let priv_class = unsafe { (*codec).priv_class };
            assert!(!priv_class.is_null(), "{name} has no priv_class");
            let mut keys: Vec<&str> = preset_for(name).opts.iter().map(|(k, _)| *k).collect();
            if name.contains("nvenc") {
                keys.extend(nvenc_sized_opts(1920, 1080, 60).iter().map(|(k, _)| *k));
                keys.extend(nvenc_linux_opts(name, 1920, 1080, 60).iter().map(|(k, _)| *k));
            }
            keys.extend(detail_opts(name).iter().map(|(k, _)| *k));
            keys.extend(chroma_444_opts(name).iter().map(|(k, _)| *k));
            let codec_class = unsafe { ffmpeg_next::sys::avcodec_get_class() };
            for key in keys {
                let ckey = CString::new(key).unwrap();
                let priv_opt = unsafe {
                    ffmpeg_next::sys::av_opt_find(
                        &priv_class as *const _ as *mut std::ffi::c_void,
                        ckey.as_ptr(),
                        std::ptr::null(),
                        0,
                        ffmpeg_next::sys::AV_OPT_SEARCH_FAKE_OBJ,
                    )
                };
                let ctx_opt = unsafe {
                    ffmpeg_next::sys::av_opt_find(
                        &codec_class as *const _ as *mut std::ffi::c_void,
                        ckey.as_ptr(),
                        std::ptr::null(),
                        0,
                        ffmpeg_next::sys::AV_OPT_SEARCH_FAKE_OBJ,
                    )
                };
                assert!(
                    !priv_opt.is_null() || !ctx_opt.is_null(),
                    "FFmpeg encoder `{name}` does not recognize option `{key}`"
                );
            }
        }
    }

    #[test]
    fn hw_h264_and_hevc_get_133_ms_of_buffer_at_high_frame_rates() {
        use super::super::encode_util::vbv_bits;
        for name in [
            "h264_nvenc", "hevc_nvenc", "h264_amf", "hevc_amf",
            "h264_qsv", "hevc_qsv", "h264_vaapi", "hevc_vaapi",
        ] {
            // 60 and 120 fps: 133 ms (four frames would be 67 and 33 ms).
            assert_eq!(rate_buffer_bits(name, 10_000, 60), 1_333_333, "{name}");
            assert_eq!(rate_buffer_bits(name, 10_000, 120), 1_333_333, "{name}");
            // 30 fps and below: the four frames / 400 ms they always had.
            for fps in [30, 20, 15, 10, 5] {
                assert_eq!(rate_buffer_bits(name, 12_000, fps), vbv_bits(12_000, fps), "{name} at {fps}");
            }
        }
        // AV1 (two-pass rate control overshoots with more than four frames)
        // and software SVT-AV1 stay at four frames.
        for name in ["av1_nvenc", "av1_amf", "av1_qsv", "av1_vaapi", "libsvtav1"] {
            for fps in [120, 60, 30, 5] {
                assert_eq!(rate_buffer_bits(name, 10_000, fps), vbv_bits(10_000, fps), "{name} at {fps}");
            }
        }
    }

    #[test]
    fn nvenc_forces_idr_with_hyphenated_name() {
        for name in ["h264_nvenc", "hevc_nvenc", "av1_nvenc"] {
            assert!(has(name, "forced-idr", "1"), "{name}");
            // The underscore spelling is not an NVENC option (silently ignored).
            assert!(!preset_for(name).opts.iter().any(|(k, _)| *k == "forced_idr"), "{name}");
        }
    }

    #[test]
    fn amf_uses_lowlatency_not_ultralowlatency() {
        for name in ["h264_amf", "hevc_amf", "av1_amf"] {
            assert!(has(name, "usage", "lowlatency"), "{name}");
            assert!(!has(name, "usage", "ultralowlatency"), "{name}");
        }
    }

    #[test]
    fn amf_forces_idr_with_underscore_name() {
        for name in ["h264_amf", "hevc_amf", "av1_amf"] {
            assert!(has(name, "forced_idr", "1"), "{name}");
        }
    }

    #[test]
    fn amf_low_latency_and_no_frame_skipping() {
        assert!(has("h264_amf", "latency", "1"));
        assert!(has("h264_amf", "frame_skipping", "0"));
        assert!(has("hevc_amf", "latency", "1"));
        assert!(has("hevc_amf", "skip_frame", "0"));
        assert!(has("av1_amf", "latency", "lowest_latency"));
        assert!(has("av1_amf", "skip_frame", "0"));
    }

    #[test]
    fn amf_repeats_headers_on_keyframes() {
        assert!(has("hevc_amf", "header_insertion_mode", "idr"));
        assert!(has("av1_amf", "header_insertion_mode", "frame"));
        // H.264 uses header_spacing (dynamic), not header_insertion_mode.
        assert!(!preset_for("h264_amf").opts.iter().any(|(k, _)| *k == "header_insertion_mode"));
    }

    #[test]
    fn h264_amf_header_spacing_follows_gop_within_range() {
        assert_eq!(dynamic_opts("h264_amf", 240), vec![("header_spacing", "240".to_string())]);
        assert_eq!(dynamic_opts("h264_amf", 5000), vec![("header_spacing", "1000".to_string())]);
        assert_eq!(dynamic_opts("h264_amf", 0), vec![("header_spacing", "1".to_string())]);
        assert!(dynamic_opts("hevc_amf", 240).is_empty());
        assert!(dynamic_opts("h264_nvenc", 240).is_empty());
    }

    #[test]
    fn no_duplicate_keys() {
        for name in [
            "h264_nvenc", "hevc_nvenc", "av1_nvenc", "h264_amf", "hevc_amf", "av1_amf", "h264_qsv", "hevc_qsv",
            "av1_qsv",
        ] {
            let opts = preset_for(name).opts;
            for (i, (k, _)) in opts.iter().enumerate() {
                assert!(!opts[i + 1..].iter().any(|(k2, _)| k2 == k), "{name}: duplicate {k}");
            }
        }
    }

    #[test]
    fn qsv_is_low_latency_and_leaves_low_power_to_the_runtime() {
        for name in ["h264_qsv", "hevc_qsv", "av1_qsv"] {
            assert!(has(name, "async_depth", "1"), "{name}");
            assert!(has(name, "forced_idr", "1"), "{name}");
            assert!(has(name, "scenario", "displayremoting"), "{name}");
            // Forcing low_power=1 fails where VDEnc lacks the codec.
            assert!(!preset_for(name).opts.iter().any(|(k, _)| *k == "low_power"), "{name}");
            assert_eq!(detail_opts(name), &[("preset", "slower")], "{name}");
        }
        // look_ahead is an h264_qsv option only.
        assert!(has("h264_qsv", "look_ahead", "0"));
        assert!(!preset_for("hevc_qsv").opts.iter().any(|(k, _)| *k == "look_ahead"));
    }

    #[test]
    fn vaapi_is_low_latency_and_tries_cbr_first() {
        assert!(vaapi_opts().contains(&("async_depth", "1")));
        assert!(vaapi_opts().contains(&("idr_interval", "0")));
        // low_power=1 would refuse AMD (EncSlice only).
        assert!(!vaapi_opts().iter().any(|(k, _)| *k == "low_power"));
        assert_eq!(VAAPI_RC_LADDER, [Some("CBR"), Some("VBR"), None]);
        assert!(detail_opts("h264_vaapi").is_empty());
    }

    #[test]
    fn software_is_low_delay_screen_content_and_not_rtc() {
        let opts = software_opts(1920, 1080, 30, 8, false);
        let get = |k: &str| opts.iter().find(|(key, _)| *key == k).map(|(_, v)| v.clone()).unwrap();
        let preset: u32 = get("preset").parse().unwrap();
        assert!((8..=12).contains(&preset));
        if std::env::var_os("DECIBELL_SVT_PARAMS").is_none() {
            let params = get("svtav1-params");
            assert_eq!(params, "pred-struct=1:scm=1:lookahead=0:enable-tf=0");
            // Measured: the real-time mode is worse on text in every respect.
            assert!(!params.contains("rtc"));
        }
        // Slides: the quality preset.
        if std::env::var_os("DECIBELL_SVT_PRESET").is_none() {
            assert_eq!(software_opts(1920, 1080, 5, 8, true)[0], ("preset", "8".to_string()));
        }
    }

    #[test]
    fn unknown_encoder_empty_opts() {
        assert!(preset_for("unknown_x").opts.is_empty());
        assert!(dynamic_opts("unknown_x", 240).is_empty());
    }

    #[test]
    fn detail_uses_the_quality_presets_and_keeps_low_latency() {
        for name in ["h264_nvenc", "hevc_nvenc", "av1_nvenc"] {
            assert_eq!(detail_opts(name), &[("preset", "p7"), ("tune", "hq")], "{name}");
            // Overrides only: the B-frame and IDR rules underneath stay.
            assert!(preset_for(name).opts.iter().any(|(k, v)| *k == "forced-idr" && *v == "1"));
        }
        for name in ["h264_amf", "hevc_amf", "av1_amf"] {
            assert_eq!(detail_opts(name), &[("quality", "quality")], "{name}");
        }
        assert!(detail_opts("libx264").is_empty());
    }

    #[test]
    fn periodic_keyframes_are_the_safety_net() {
        assert_eq!(STREAM_KEYFRAME_SECS, 10);
        assert_eq!(CLIPPABLE_KEYFRAME_SECS, 4);
        assert!(DETAIL_KEYFRAME_SECS >= STREAM_KEYFRAME_SECS);
        // 5 fps Detail always keeps 60 s GOP even when clippable.
        assert_eq!(stream_keyframe_secs(true, false, true), DETAIL_KEYFRAME_SECS);
        assert_eq!(stream_keyframe_secs(true, true, true), DETAIL_KEYFRAME_SECS);
        // High-FPS clippable streams (including 4:4:4) use 4 s GOP for Live Rewind.
        assert_eq!(stream_keyframe_secs(false, false, true), CLIPPABLE_KEYFRAME_SECS);
        assert_eq!(stream_keyframe_secs(false, true, true), CLIPPABLE_KEYFRAME_SECS);
        // Non-clippable streams keep existing 10 s / 60 s cadence.
        assert_eq!(stream_keyframe_secs(false, false, false), STREAM_KEYFRAME_SECS);
        assert_eq!(stream_keyframe_secs(false, true, false), DETAIL_KEYFRAME_SECS);
    }

    #[test]
    fn chroma_444_opts_use_verified_ffmpeg_8_rext_and_rgb_mode_spellings() {
        assert_eq!(
            chroma_444_opts("hevc_nvenc"),
            &[("profile", "rext"), ("rgb_mode", "yuv444"), ("slices", "4")]
        );
        assert_eq!(chroma_444_opts("hevc_qsv"), &[("profile", "rext")]);
        assert_eq!(chroma_444_opts("hevc_vaapi"), &[("profile", "rext")]);
        for name in ["h264_nvenc", "av1_nvenc", "hevc_amf", "h264_qsv", "av1_qsv", "h264_vaapi", "libsvtav1"] {
            assert!(chroma_444_opts(name).is_empty(), "{name} should not claim 4:4:4 opts");
        }
        // No unintended collision with base HEVC preset keys on Windows or Linux
        // (`slices=4` intentionally overrides Linux's 4:2:0 `slices=1` for parallel SW decode).
        let win_keys: Vec<&str> = preset_for("hevc_nvenc").opts.iter().map(|(k, _)| *k).collect();
        let lin_keys: Vec<&str> = nvenc_linux_opts("hevc_nvenc", 2560, 1440, 30).iter().map(|(k, _)| *k).collect();
        for (k, _) in chroma_444_opts("hevc_nvenc") {
            assert!(!win_keys.contains(k), "Windows hevc_nvenc duplicate key {k}");
            if *k != "slices" {
                assert!(!lin_keys.contains(k), "Linux hevc_nvenc duplicate key {k}");
            }
        }
    }
}
