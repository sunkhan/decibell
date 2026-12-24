# Crisp Text 4:4:4 Streaming (Native Client)

Status: design 2026-12-23. Native client (`gpui-client/` + `crates/decibell-core/`).
Zero community/central server or wire-protocol changes required for v1.

## Goals & Decisions (2026-12-23)

Deliver razor-sharp, unsubsampled 4:4:4 chroma screen sharing for coding, text-heavy
work, and art/design streams—solving the colored-text blur (especially thin red/blue
syntax highlighting on dark editor themes) caused by 4:2:0 chroma subsampling.

- **Preset layout (Option A)**: Replace the `Slides` (`Full res · 5 fps`) preset card
  in Go Live with **`Crisp 4:4:4`** (`Full res · 30 fps · 4:4:4`).
  - `5 fps` remains selectable under **Advanced** (keeping `detail` encoding options
    and 60 s periodic keyframes for ultra-low-fps presentations).
  - `Sharp` (`Full res · 30 fps`, 4:2:0) stays as the universal, hardware-accelerated
    full-resolution preset for every GPU and viewer (including AMD hosts and future
    mobile viewers).
- **Advanced toggle**: Expose a **"Full color (4:4:4)"** switch inside Go Live →
  Settings → **Advanced**, so power users can pair 4:4:4 with other resolutions or
  frame rates (e.g., 1080p60 or Source@5fps).
- **Codec**: **HEVC Range Extensions (`rext`, `VideoCodec::H265`)** is the sole 4:4:4
  codec.
  - NVIDIA NVENC (`hevc_nvenc`) and Intel QSV/VAAPI (`hevc_qsv`, `hevc_vaapi` on
    Gen12/Xe/Arc+) support hardware HEVC 4:4:4 encoding.
  - AMD AMF/VAAPI and software SVT-AV1 (`libsvtav1`) do not support 4:4:4 encoding.
  - H.264 `high444p` has no hardware decode anywhere and AV1 hardware encoders are
    4:2:0-only; HEVC RExt keeps the door open for hardware 4:4:4 decode on NVIDIA and
    Intel in Phase 2.
- **Zero GPUI patches**: Both `gpui_windows` (`shaders.hlsl`) and `gpui_wgpu`
  (`shaders.wgsl`) sample `t_y` and `t_cb_cr` in normalized texture coordinates with
  an explicit `chroma_offset`. Allocating `t_cb_cr` at full `(width, height)` with
  `chroma_offset = [0.0, 0.0]` (`chroma_centered = true`) yields pixel-exact 4:4:4
  rendering on DirectX, Vulkan, and OpenGL with zero changes to GPUI.
- **Zero server changes (v1)**: Standard HEVC RExt bitstreams travel over the existing
  `VideoCodec::H265` (`3`) path. Viewers detect 4:4:4 directly from the keyframe's
  `hvcC` or Annex B SPS before opening a decoder, so no server rebuild is required.

### Explicit Non-Goals (v1)

- Software 4:4:4 encoding (SVT-AV1 is 4:2:0-only; no software H.264/HEVC encoder per
  standing codec rules).
- Hardware 4:4:4 GPU decode unpack shaders (`DXGI_FORMAT_AYUV` on D3D11VA and 3-plane
  `YUV444P` on NVDEC) in v1 — deferred to Phase 2 if profiling at 4K30/4K60 shows CPU
  HEVC decode overhead warrants it.
- 10-bit / HDR streaming (stays 8-bit 4:4:4 BT.709).

---

## 1. Go Live UX & Presets

### Preset Grid (`gpui-client/crates/decibell-model/src/live/voice/go_live.rs`)

`STREAM_PRESETS` keeps its 2×2 layout:

| Slot | `id` | Label | Spec | Settings |
|---|---|---|---|---|
| 1 | `smooth` | **Smooth** | `1080p · 60 fps` | `P1080`, `60`, `High`, `chroma_444: false` |
| 2 | `sharp` | **Sharp** | `Full res · 30 fps` | `Source`, `30`, `Medium`, `chroma_444: false` |
| 3 | `crisp444` | **Crisp 4:4:4** | `Full res · 30 fps · 4:4:4` | `Source`, `30`, `High`, `chroma_444: true` |
| 4 | `saver` | **Data saver** | `720p · 30 fps` | `P720`, `30`, `Low`, `chroma_444: false` |

- **Blurb for `Crisp 4:4:4`**: *"Your screen's full resolution with full 4:4:4 color at
  30 fps, so colored text, code, and art stay razor-sharp."*
- **Saved-config migration**:
  - `AppSettings` (`crates/decibell-core/src/config.rs`) gains
    `pub stream_chroma_444: Option<bool>` (default `false`).
  - Existing users who previously had `Slides` (`Source · 5 fps · Medium`) saved load
    cleanly as `Custom · Source · 5 fps` without resetting their config.
  - `StreamSettings::preset()` matches on `(resolution, fps, quality, chroma_444)`.
- **Capability gating (`gpui-client/crates/decibell-voice/src/codecs.rs` & `go_live.rs`)**:
  - `Encoders::supports_chroma_444(&self) -> bool`: true when the probe has loaded and
    at least one `EncoderCap` for `VideoCodec::H265` has `chroma_444 == true` (while
    unloaded, defaults to `false` to avoid offering an unsupported mode before probe
    completion; once loaded, updates reactively via the existing `Encoders` observer).
  - If `!encoders.supports_chroma_444()`:
    - The `Crisp 4:4:4` preset card is dimmed (`opacity(0.6)`) with tooltip:
      *"Requires hardware HEVC 4:4:4 encoding (NVIDIA or Intel Xe/Arc GPU)."*
    - The **Full color (4:4:4)** switch in **Advanced** is disabled with the same
      explanation.
    - If `stream_chroma_444` was persisted as `true` (e.g., config copied across
      machines, or GPU/driver changed), `fit_to_encoders` clears `chroma_444` back to
      `false` before starting a stream.
- **Codec interaction when `chroma_444 == true`**:
  - `StreamSettings::start_codecs()` always resolves to `(VideoCodec::H265, VideoCodec::H265)`
    (or `(VideoCodec::H265, VideoCodec::Unknown)`? **Decision: pin `VideoCodec::H265`**
    so the core never silently falls through to 4:2:0 software SVT-AV1 when the user
    explicitly asked for 4:4:4).
  - In **Advanced**, while `Full color (4:4:4)` is on, the Codec selector displays
    `HEVC (4:4:4)` as locked/informational and does not overwrite the user's saved
    `enforced_codec` for 4:2:0 presets.
  - In the stream HUD / stats overlay (`decibell-voice/src/focus.rs`), show a compact
    `4:4:4` tag beside the resolution/codec when the active decoded picture reports
    `chroma_full_res == true` (and on own preview when `chroma_444` is active).

---

## 2. Encoder Probe & Encoding Pipeline (`crates/decibell-core/`)

### 2.1 Capability Model & Probe Cache

- `encoder_backend::EncoderCap` and `api::streaming::NativeEncoderCap` gain:
  ```rust
  #[serde(default)]
  pub chroma_444: bool,
  ```
- Bump `encoder_backend::fingerprint()` prefix from `v1|` to `v2|` so existing
  `encoder_probe.json` caches re-probe once on upgrade.
- In `encoder_probe::run_locked`:
  - After `CodecKind::H265` succeeds on a hardware candidate whose backend can attempt
    4:4:4 (`Backend::Nvenc`, `Backend::Qsv`, `Backend::Vaapi` — skip `Amf` and
    `Software`), run a second 3-frame `640×360` test encode with `chroma_444 = true`.
  - If it succeeds and produces a keyframe packet, set `cap.chroma_444 = true` on the
    `CodecKind::H265` `EncoderCap`. If it fails, log at `debug` level and leave
    `cap.chroma_444 = false` (never failing the 4:2:0 `H265` cap).
  - Overhead: one tiny 640×360 open on the already-warm GPU (~50–120 ms), cached in
    `encoder_probe.json`.

### 2.2 Rate Control, Keyframes & Bitrate

- **Long keyframe interval (`bitrate_preset.rs`)**:
  - `chroma_444` streams use `DETAIL_KEYFRAME_SECS` (60 s) instead of
    `STREAM_KEYFRAME_SECS` (10 s), eliminating periodic keyframe softness pulses on
    still code editors and art canvases. Late joiners and loss recovery still get
    immediate forced IDRs.
- **Auto bitrate (`video_pipeline.rs::optimal_stream_bitrate_kbps`)**:
  - Add a `chroma_444: bool` parameter (or companion helper).
  - 4:4:4 carries 2× the chroma samples of 4:2:0 (3 bytes/px vs. 1.5 bytes/px). Scale
    the target bitrate ceiling by **1.35×** (clamped to the existing maximum ceiling)
    so scrolling text and canvas pans retain full luma + chroma crispness while static
    screens still sit well below the ceiling.
- **NVENC options (`bitrate_preset.rs`)**:
  - Verified against FFmpeg 8 (`libavcodec/nvenc.c`, `libavcodec/nvenc_hevc.c`):
    ```rust
    pub fn chroma_444_opts(encoder_name: &str) -> &'static [(&'static str, &'static str)] {
        match encoder_name {
            "hevc_nvenc" => &[("profile", "rext"), ("rgb_mode", "yuv444")],
            "hevc_qsv" | "hevc_vaapi" => &[("profile", "rext")],
            _ => &[],
        }
    }
    ```
  - All low-latency invariants stay intact (`max_b_frames = 0`, `forced-idr = 1`,
    `zerolatency = 1`, `delay` & `multipass` from `nvenc_sized_opts`, `rate_buffer_bits`).
  - Note on Linux `hevc_nvenc`: keep `("tune", "ll")` and `("slices", "1")` from
    `nvenc_linux_opts`.

### 2.3 Linux Encoder (`crates/decibell-core/src/media/encoder_linux.rs`)

- `EncoderConfig` gains `pub chroma_444: bool`.
- **NVENC (`hevc_nvenc`)**:
  - Input pixel format is already `AV_PIX_FMT_BGRA` (zero-copy borrowed PipeWire SHM
    frame on `InputRoute::CopyBgra`). Adding `profile=rext` + `rgb_mode=yuv444` makes
    NVENC convert `BGRA → YUV 4:4:4` directly on the GPU with zero CPU conversion cost.
- **`build_hevc_hvcc` fix ([encoder_linux.rs:183](file:///c:/Users/sunkh/Desktop/projects/decibell/crates/decibell-core/src/media/encoder_linux.rs#L183))**:
  - Currently hardcodes `hvcc.push(0xFD)` (`chroma_format_idc = 1`, 4:2:0).
  - Update `build_hevc_hvcc` to accept `chroma_444: bool` (or parse `chroma_format_idc`
    from the unescaped SPS RBSP) and emit `0xFF` (`0xFC | 3`) when 4:4:4.
- **VAAPI (`hevc_vaapi`, Intel iHD)**:
  - When `chroma_444 == true`, open `VaapiInput` with `AV_PIX_FMT_VUYX` (4:4:4 packed
    `AYUV`) and `profile=rext`. On drivers that reject `VUYX` (all AMD `radeonsi` and
    pre-Gen12 Intel), `open` returns `Err`, so the probe cleanly leaves `chroma_444 = false`.

### 2.4 Windows Encoder (`crates/decibell-core/src/media/encoder.rs` & `video_processor.rs`)

- `Encoder::open` and `StreamEncoder::open` gain `chroma_444: bool`.
- **NVENC (`hevc_nvenc`)**:
  - Allocate the D3D11VA `AVHWFramesContext` pool with `sw_format = AV_PIX_FMT_BGRA`
    (`DXGI_FORMAT_B8G8R8A8_UNORM`) instead of `AV_PIX_FMT_NV12`.
  - Pass `("profile", "rext")` and `("rgb_mode", "yuv444")` in `opts`.
  - In `send_bgra`:
    - When `in_size == out_size` (the default `Source` resolution): issue a single GPU
      `CopySubresourceRegion` from the captured WGC/DXGI `BGRA` texture directly into
      the pool `BGRA` texture (zero color-space conversion, zero `VideoProcessor` pass).
    - When `in_size != out_size` (e.g., 1080p selected in Advanced): `VideoProcessor`
      blits `BGRA → BGRA` on the GPU.
  - NVENC converts the D3D11 `BGRA` surface to YUV 4:4:4 internally on the GPU.
- **Quick Sync (`hevc_qsv`)**:
  - Allocate the dynamic D3D11VA pool with `sw_format = AV_PIX_FMT_VUYX`
    (`DXGI_FORMAT_AYUV`), blit `BGRA → AYUV` via `VideoProcessor`, derive the QSV frames
    context, and pass `("profile", "rext")`.
  - If the driver/adapter lacks `DXGI_FORMAT_AYUV` or `HEVC RExt`, `open` fails cleanly
    during the probe and `chroma_444` remains `false`.

### 2.5 Core API & Threads

- `StartScreenShareArgs` (`crates/decibell-core/src/api/streaming.rs`),
  `EncoderThreadConfig` (`encoder_thread.rs`), `encoder_thread_linux.rs`, and
  `VideoEngine::start_windows` / `start_linux` (`media/mod.rs`) thread
  `chroma_444: bool` end-to-end.
- When `chroma_444 == true`, `start_plan` excludes `Backend::Software` (never silently
  downgrading a 4:4:4 stream to 4:2:0 SVT-AV1).

---

## 3. Viewer Decode & Full-Resolution 4:4:4 Rendering (`gpui-client/crates/decibell-video/`)

### 3.1 Bitstream Detection & Selector Isolation (No Poisoning of 4:2:0 HEVC)

A hardware decoder (e.g., Vulkan Video, D3D11VA, NVDEC, VAAPI) that rejects an HEVC
4:4:4 stream must **never** cause `Selector::skip(Codec::Hevc, backend)` to disable
hardware decode for ordinary 4:2:0 HEVC streams.

1. **Key-frame 4:4:4 detector (`decibell-video/src/packet.rs`)**:
   - Add pure-Rust `pub(crate) fn is_hevc_444(data: &[u8], description: Option<&[u8]>) -> bool`:
     - **Fast path (`hvcC` description present, Linux streams)**: if `desc.len() >= 17`,
       check `(desc[16] & 0x03) == 3`.
     - **Annex B / HVCC bitstream path (Windows streams & fallback)**: locate the SPS
       NAL unit (NAL type `33`), unescape RBSP (`00 00 03` → `00 00`), parse the fixed
       HEVC SPS header through `profile_tier_level` (handling `max_sub_layers_minus1`
       flags per ITU-T H.265 §7.3.3), read unsigned Exp-Golomb `sps_seq_parameter_set_id`
       and `chroma_format_idc`, and return `chroma_format_idc == 3`.
   - Unit-tested against both real/synthetic 4:2:0 (`chroma_format_idc = 1`) and 4:4:4
     (`chroma_format_idc = 3`) `hvcC` records and Annex B SPS NALs (including RBSP
     emulation prevention bytes and multi-sublayer flags).
2. **Hub integration (`decibell-video/src/hub.rs`)**:
   - When a keyframe arrives for `Codec::Hevc`, compute `let is_444 = is_hevc_444(&frame.data, frame.description.as_deref())`.
   - If `is_444 != stream.target.wide_chroma()`:
     - Update `stream.target.set_wide_chroma(is_444)` and reset the stream's active
       decoder & `denied` mask so switching between 4:4:4 and 4:2:0 streams (e.g.
       streamer restarts stream in a different preset) seamlessly picks the optimal
       decoder.
   - `open_decoder` ([hub.rs:1274](file:///c:/Users/sunkh/Desktop/projects/decibell/gpui-client/crates/decibell-video/src/hub.rs#L1274))
     already skips hardware backends when `stream.target.wide_chroma()` is true without
     touching `hub.selector`.
   - Belt-and-suspenders: gate `hub.selector.skip(...)` in both `open_decoder` and
     `failed` on `!stream.target.wide_chroma()` (matching `!stream.target.deep()`).
   - Add `pub chroma_444: bool` (or `StreamEvent::ChromaFormat { full_res: bool }` /
     counter flag on `StreamStats`) so `decibell-voice` can display the `4:4:4` badge on
     the focused stream HUD and stats popover.

### 3.2 Full-Resolution 4:4:4 Upload Path (Zero GPUI Patches)

Currently, `SoftwareDecoder::hand_over_wide` ([decode.rs:973](file:///c:/Users/sunkh/Desktop/projects/decibell/gpui-client/crates/decibell-video/src/decode.rs#L973))
downsamples 4:4:4 frames back to 4:2:0 via `ChromaDown`. We preserve full chroma:

1. **`SwPicture` (`decibell-video/src/decode.rs`)**:
   - Add `pub chroma_full_res: bool` (default `false` for 4:2:0).
   - Add helper `pub fn chroma_size(&self) -> (u32, u32)` returning `(self.width, self.height)`
     when `chroma_full_res` is true, else `(self.width.div_ceil(2), self.height.div_ceil(2))`.
   - In `SoftwareDecoder::hand_over_wide`:
     - When `wide.shift_w == 0 && wide.shift_h == 0` (**true 4:4:4**: `YUV444P`,
       `YUVJ444P`, `YUV444P10LE`, `YUV444P12LE`): skip `ChromaDown` completely! Pass
       `plane(1, height, width * sample)` and `plane(2, height, width * sample)` straight
       to `SwPicture` with `chroma_full_res: true` and `color.chroma_centered = true`
       (`SurfaceColor.chroma_offset = [0.0, 0.0]`).
     - When `wide.shift_w != 0 || wide.shift_h != 0` (`4:2:2`, `4:4:0` camera files):
       keep the existing `ChromaDown` → 4:2:0 path unchanged.
2. **Windows Uploader & Slots (`decibell-video/src/windows/{slots,upload}.rs`)**:
   - Add `pub chroma_full: bool` to `SlotRing` (`SlotRing::new(..., nv12, chroma_full)`).
   - For software slots (`!nv12`), allocate `chroma_texture` (`DXGI_FORMAT_R8G8_UNORM`)
     at `(width, height)` when `chroma_full == true`, else `(width.div_ceil(2), height.div_ceil(2))`.
   - In `D3d11Uploader::upload_eight_bit`: use `picture.chroma_size()` and reallocate
     `SlotRing` + `chroma_scratch` if `slots.size != (width, height) || slots.chroma_full != picture.chroma_full_res`.
   - Note: `D3d11Uploader::upload_inner` narrows 10/12-bit pictures via `Narrow::picture`;
     update `Narrow` to respect `picture.chroma_size()` and propagate `chroma_full_res`.
3. **Linux Uploaders & Slots (`decibell-video/src/linux/{slots,upload}.rs`)**:
   - Add `pub chroma_full: bool` to Vulkan `SlotRing` and `WgpuUploader`'s slot state.
   - Allocate `chroma` (`VK_FORMAT_R8G8_UNORM` / `R16G16_UNORM` and `wgpu::TextureFormat::Rg8Unorm` / `Rg16Unorm`)
     at `(width, height)` when `chroma_full == true`, else half size.
   - `VulkanUploader` and `WgpuUploader` use `picture.chroma_size()` for staging buffer
     size, row interleaving, and `BufferImageCopy` / `write_texture` extents.
4. **Why GPUI needs zero patches**:
   - `gpui_windows/src/shaders.hlsl` samples `t_surface_y` and `t_surface_cb_cr` with
     normalized UVs and `surface_chroma_offset = [0, 0]`; `uv_min`/`uv_max` clamping
     uses `0.5 / surface_texture_size`, which is exact for `W × H` chroma too.
   - `gpui_wgpu/src/shaders.wgsl` samples `t_y` and `t_cb_cr` at `input.texture_position`
     with `chroma_offset = [0, 0]`.

---

## 4. Verification Plan

1. **Core unit tests (`crates/decibell-core`)**:
   - `bitrate_preset`: `chroma_444_opts` spelling checks against FFmpeg 8 (`profile=rext`,
     `rgb_mode=yuv444`), 60 s GOP for 4:4:4 streams, no duplicate keys.
   - `video_pipeline`: `optimal_stream_bitrate_kbps` 1.35× scaling and clamping for 4:4:4.
   - `encoder_backend`: `fingerprint` v2 bump, `chroma_444` serialization defaults,
     `start_plan` excludes software for 4:4:4.
   - `encoder_linux` (Linux): `build_hevc_hvcc` emits `0xFF` (`chroma_format_idc = 3`)
     for 4:4:4 and `0xFD` for 4:2:0.
2. **Video crate unit tests (`gpui-client/crates/decibell-video`)**:
   - `packet`: `is_hevc_444` unit tests for 4:2:0 vs. 4:4:4 `hvcC` and Annex B SPS (with
     and without RBSP emulation prevention bytes).
   - `decode`: `SoftwareDecoder` emits `chroma_full_res == true` with unsubsampled
     `W × H` U/V planes (e.g., 1 px alternating red/blue stripes survive intact without
     2×2 averaging) and `chroma_centered == true`, while 4:2:2 continues through
     `ChromaDown`.
   - `hub`: a 4:4:4 HEVC stream routes to software without calling `Selector::skip` for
     `Codec::Hevc`, and a subsequent 4:2:0 HEVC stream still opens hardware decode.
3. **Model & Voice UI unit tests (`decibell-model`, `decibell-voice`)**:
   - `go_live`: `STREAM_PRESETS` has `Crisp 4:4:4` in slot 3, config round-trip of
     `stream_chroma_444`, legacy `Slides` config loads cleanly as Custom 5 fps,
     `start_codecs()` pins `H265` when `chroma_444 == true`.
   - `codecs`: `Encoders::supports_chroma_444()` gates the preset card and Advanced
     toggle appropriately.
4. **Hardware / owner verification (Windows & Linux)**:
   - Stream a dark code editor with thin red/blue syntax highlighting on `Sharp` (4:2:0)
     vs. `Crisp 4:4:4` and verify pixel-crisp colored glyphs on the viewer (and own
     preview), smooth 30 fps scrolling, `4:4:4` HUD badge, and low idle/active CPU on
     both streamer and viewer.
   - Verify on an AMD machine (or with `DECIBELL_ENCODER=software`) that `Crisp 4:4:4`
     is cleanly disabled with the tooltip and `Sharp` still streams normally.

---

## 5. Future Phase 2 (Optional)

- **Hardware 4:4:4 decode**: Add a lightweight GPU unpack pass for Windows D3D11VA
  (`DXGI_FORMAT_AYUV` → `R8 + R8G8` slots) and Linux NVDEC (`YUV444P` 3-plane CUDA →
  `R8 + RG8` Vulkan slots), tracked in a separate 4:4:4 capability entry in `Selector`
  so 4:2:0 HEVC remains isolated.
- **Unwatched tile badge**: Add optional `bool chroma_444 = 13` to `VideoStreamInfo`
  and `StartStreamRequest` in `proto/messages.proto` if we want a `4:4:4` pill visible
  on stream tiles before viewers click Watch.
