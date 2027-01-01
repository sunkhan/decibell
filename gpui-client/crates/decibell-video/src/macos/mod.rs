//! macOS Apple Silicon video backend: VideoToolbox hardware decode into zero-copy
//! `IOSurface`-backed `CVPixelBuffer`s composited directly in GPUI's Metal renderer via
//! `CVMetalTextureCache`, with ARM64-SIMD software decode (`libdav1d` / FFmpeg) uploading
//! straight into reusable `MTLStorageModeShared` unified-memory textures (zero staging blits).

mod slots;
mod upload;
mod videotoolbox;

use std::ptr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use ffmpeg_sys_next as ff;
use gpui_apple::MetalSurface;
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{MTLDevice, MTLGPUFamily};
use parking_lot::Mutex;

use crate::codec::{Codec, CodecSupport, DecodeBackend, DecodePath};
use crate::decode::{
    Backend, ColorInfo, DecodeError, DecodeResult, Matrix, PictureDecoder, SoftwareDecoder,
    Transfer, av_error, software_support,
};
use crate::hub::StreamTarget;
use crate::select::Order;

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    fn VTIsHardwareDecodeSupported(codec_type: u32) -> u8;
}

/// FFmpeg's `AV_HWDEVICE_TYPE_VIDEOTOOLBOX` device context.
struct HwDevice(*mut ff::AVBufferRef);

// SAFETY: an `AVBufferRef` to a hardware device context is designed to be shared across threads.
unsafe impl Send for HwDevice {}
unsafe impl Sync for HwDevice {}

impl Drop for HwDevice {
    fn drop(&mut self) {
        // SAFETY: our reference from `av_hwdevice_ctx_create`.
        unsafe { ff::av_buffer_unref(&mut self.0) };
    }
}

/// The renderer's Metal device as the decoders use it, plus the lazily initialized FFmpeg
/// VideoToolbox hardware device context.
pub(crate) struct GpuDevice {
    hw: OnceLock<Result<HwDevice, String>>,
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    pub registry_id: u64,
    pub is_apple_gpu: bool,
    pub is_unified_memory: bool,
}

// SAFETY: `MTLDevice` is thread-safe for creating textures and querying properties.
unsafe impl Send for GpuDevice {}
unsafe impl Sync for GpuDevice {}

impl GpuDevice {
    fn new(device: Retained<ProtocolObject<dyn MTLDevice>>) -> Arc<Self> {
        let registry_id = device.registryID();
        let is_apple_gpu = device.supportsFamily(MTLGPUFamily::Apple1);
        let is_unified_memory = device.hasUnifiedMemory();
        Arc::new(Self {
            hw: OnceLock::new(),
            device,
            registry_id,
            is_apple_gpu,
            is_unified_memory,
        })
    }

    pub fn device(&self) -> &ProtocolObject<dyn MTLDevice> {
        &self.device
    }

    pub fn lost(&self) -> bool {
        gpui_apple::shared_device().is_none_or(|current| current.registryID() != self.registry_id)
    }

    /// FFmpeg's VideoToolbox device context, created lazily on first hardware decode.
    pub fn hw_device(&self) -> DecodeResult<*mut ff::AVBufferRef> {
        let made = self.hw.get_or_init(|| {
            let mut buffer: *mut ff::AVBufferRef = ptr::null_mut();
            // SAFETY: FFmpeg allocates and initializes a VideoToolbox hwdevice context with default options.
            let ret = unsafe {
                ff::av_hwdevice_ctx_create(
                    &mut buffer,
                    ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
                    ptr::null(),
                    ptr::null_mut(),
                    0,
                )
            };
            if ret < 0 || buffer.is_null() {
                if !buffer.is_null() {
                    unsafe { ff::av_buffer_unref(&mut buffer) };
                }
                return Err(format!(
                    "av_hwdevice_ctx_create(VIDEOTOOLBOX) failed: {}",
                    av_error(ret)
                ));
            }
            log::info!("video: VideoToolbox hardware decode initialized");
            Ok(HwDevice(buffer))
        });
        match made {
            Ok(device) => Ok(device.0),
            Err(message) => Err(DecodeError::decoder(message.clone())),
        }
    }
}

pub(crate) fn surface_color(color: ColorInfo) -> gpui_apple::SurfaceColor {
    gpui_apple::SurfaceColor {
        matrix: match color.matrix {
            Matrix::Bt601 => gpui_apple::SurfaceMatrix::Bt601,
            Matrix::Bt709 => gpui_apple::SurfaceMatrix::Bt709,
            Matrix::Bt2020 => gpui_apple::SurfaceMatrix::Bt2020,
        },
        full_range: color.full_range,
        chroma_offset: if color.chroma_centered {
            [0.0, 0.0]
        } else {
            [0.25, 0.0]
        },
        depth: color.depth,
        transfer: match color.transfer {
            Transfer::Sdr => gpui_apple::SurfaceTransfer::Sdr,
            Transfer::Pq => gpui_apple::SurfaceTransfer::Pq,
            Transfer::Hlg => gpui_apple::SurfaceTransfer::Hlg,
            Transfer::Bt2020Sdr => gpui_apple::SurfaceTransfer::Bt2020Sdr,
        },
    }
}

/// Live plane textures / `CVPixelBuffer` surfaces alive in the process (2 per picture).
pub(crate) static LIVE_PLANES: AtomicI64 = AtomicI64::new(0);

/// Counts two live planes until the last reference to its `MetalSurfaceFrame` drops.
pub(crate) struct LivePlanes;

impl LivePlanes {
    pub fn new() -> Self {
        LIVE_PLANES.fetch_add(2, Ordering::Relaxed);
        Self
    }
}

impl Drop for LivePlanes {
    fn drop(&mut self) {
        LIVE_PLANES.fetch_sub(2, Ordering::Relaxed);
    }
}

fn vt_codec_fourcc(codec: Codec) -> Option<u32> {
    match codec {
        Codec::H264 => Some(u32::from_be_bytes(*b"avc1")),
        Codec::Hevc => Some(u32::from_be_bytes(*b"hvc1")),
        Codec::Vp9 => Some(u32::from_be_bytes(*b"vp09")),
        Codec::Av1 => Some(u32::from_be_bytes(*b"av01")),
        Codec::Vp8 => None,
    }
}

fn vt_codec_supported(codec: Codec) -> Result<(), String> {
    let Some(fourcc) = vt_codec_fourcc(codec) else {
        return Err(format!("{} has no VideoToolbox hardware decoder", codec.label()));
    };
    // SAFETY: CoreVideo/VideoToolbox C query taking a CMVideoCodecType FourCC.
    let supported = unsafe { VTIsHardwareDecodeSupported(fourcc) } != 0;
    if supported {
        Ok(())
    } else {
        Err(format!(
            "VideoToolbox reports no hardware decoder for {} on this Mac",
            codec.label()
        ))
    }
}

pub(crate) struct MacosBackend {
    device: Mutex<Weak<GpuDevice>>,
}

impl MacosBackend {
    pub fn new() -> Self {
        Self {
            device: Mutex::new(Weak::new()),
        }
    }

    fn device(&self) -> DecodeResult<Arc<GpuDevice>> {
        let metal = gpui_apple::shared_device()
            .ok_or_else(|| DecodeError::device_lost("the renderer has no Metal device yet"))?;
        let registry_id = metal.registryID();
        let mut cached = self.device.lock();
        if let Some(device) = cached.upgrade()
            && device.registry_id == registry_id
        {
            return Ok(device);
        }
        let device = GpuDevice::new(metal);
        *cached = Arc::downgrade(&device);
        Ok(device)
    }
}

impl Backend for MacosBackend {
    fn order(&self) -> Order {
        if gpui_apple::shared_device().is_some() {
            Order::new(&[DecodeBackend::VideoToolbox, DecodeBackend::Software])
        } else {
            Order::SOFTWARE
        }
    }

    fn open(
        &self,
        backend: DecodeBackend,
        codec: Codec,
        description: Option<&[u8]>,
        target: &StreamTarget,
    ) -> DecodeResult<Box<dyn PictureDecoder>> {
        let device = self.device()?;
        match backend {
            DecodeBackend::VideoToolbox => {
                if target.chroma_444() {
                    return Err(DecodeError::decoder(format!(
                        "{} 4:4:4 / wide-chroma is decoded in software on macOS",
                        codec.label()
                    )));
                }
                vt_codec_supported(codec).map_err(DecodeError::decoder)?;
                let hw_device = device.hw_device()?;
                Ok(Box::new(videotoolbox::VideoToolboxDecoder::open(
                    device,
                    hw_device,
                    codec,
                    description,
                    target,
                )?))
            }
            DecodeBackend::Software => {
                let uploader = upload::MetalUploader::new(device, target.surface.clone());
                Ok(Box::new(SoftwareDecoder::open(
                    codec,
                    description,
                    Box::new(uploader),
                    target.reorder(),
                )?))
            }
            DecodeBackend::VulkanVideo
            | DecodeBackend::Nvdec
            | DecodeBackend::Vaapi
            | DecodeBackend::D3d11va => Err(DecodeError::decoder(format!(
                "{} decode is not built for this platform",
                backend.label()
            ))),
        }
    }

    fn ready(&self) -> bool {
        gpui_apple::shared_device().is_some()
    }

    fn simulate_device_loss(&self) {}

    fn support(&self, backend: DecodeBackend, codec: Codec) -> CodecSupport {
        match backend {
            DecodeBackend::Software => software_support(codec),
            DecodeBackend::VideoToolbox => {
                let listed = gpui_apple::shared_device().is_some()
                    && vt_codec_supported(codec).is_ok();
                CodecSupport {
                    codec,
                    path: Some(DecodePath::Hardware),
                    backend: Some(backend),
                    probed: false,
                    max_size: None,
                }
                .filter(listed)
            }
            DecodeBackend::VulkanVideo
            | DecodeBackend::Nvdec
            | DecodeBackend::Vaapi
            | DecodeBackend::D3d11va => CodecSupport::none(codec),
        }
    }

    fn device_key(&self) -> Option<String> {
        let device = gpui_apple::shared_device()?;
        Some(format!("{} Metal {:x}", device.name(), device.registryID()))
    }

    fn deep_planes(&self) -> bool {
        true
    }

    fn live_textures(&self) -> i64 {
        LIVE_PLANES.load(Ordering::Relaxed)
    }

    fn collect(&self) {}
}

/// Uploads an RGBA8 picture as BT.709 limited-range 4:2:0 into a [`crate::Still`] on the
/// renderer's shared Metal device.
pub(crate) fn still_from_rgba(width: u32, height: u32, rgba: &[u8]) -> Option<crate::Still> {
    use crate::decode::{CaptureCell, Chroma, FrameCx, Plane, SwPicture, Uploader};
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return None;
    }
    let metal = gpui_apple::shared_device()?;
    let device = GpuDevice::new(metal);
    let rgb = |x: usize, y: usize| {
        let p = &rgba[(y * w + x) * 4..];
        [p[0] as f32 / 255., p[1] as f32 / 255., p[2] as f32 / 255.]
    };
    let luma_of = |[r, g, b]: [f32; 3]| 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let code = |value: f32| value.round().clamp(0., 255.) as u8;
    let mut luma = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            luma[y * w + x] = code(16. + 219. * luma_of(rgb(x, y)));
        }
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let (mut u, mut v) = (vec![0u8; cw * ch], vec![0u8; cw * ch]);
    for cy in 0..ch {
        for cx in 0..cw {
            let mut sum = [0f32; 3];
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let c = rgb((cx * 2 + dx).min(w - 1), (cy * 2 + dy).min(h - 1));
                for (sum, c) in sum.iter_mut().zip(c) {
                    *sum += c / 4.;
                }
            }
            let y = luma_of(sum);
            u[cy * cw + cx] = code(128. + 224. * (sum[2] - y) / 1.8556);
            v[cy * cw + cx] = code(128. + 224. * (sum[0] - y) / 1.5748);
        }
    }
    let picture = SwPicture {
        width,
        height,
        color: ColorInfo {
            matrix: Matrix::Bt709,
            full_range: false,
            chroma_centered: true,
            depth: 8,
            transfer: Transfer::Sdr,
        },
        high_bits: false,
        chroma_full_res: false,
        luma: Plane { bytes: &luma, stride: w },
        chroma: Chroma::Planar(
            Plane { bytes: &u, stride: cw },
            Plane { bytes: &v, stride: cw },
        ),
    };
    let surface = MetalSurface::new();
    let mut uploader = upload::MetalUploader::new(device, surface.clone());
    let (counters, capture) = (crate::stats::Counters::new(), CaptureCell::default());
    let cx = FrameCx {
        counters: &counters,
        serial: 1,
        capture: &capture,
        timing: None,
    };
    uploader.upload(&picture, &cx).ok()?.then_some(())?;
    Some(crate::Still {
        surface,
        size: (width, height),
    })
}
