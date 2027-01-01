//! Zero-copy VideoToolbox hardware decode: FFmpeg's `AV_HWDEVICE_TYPE_VIDEOTOOLBOX` decodes
//! H.264, HEVC, VP9, and AV1 (hardware on M3+) directly into `IOSurface`-backed
//! `CVPixelBuffer`s (`AVFrame.data[3]`), retained and handed directly to GPUI's Metal renderer
//! via `CVMetalTextureCache` with zero GPU->CPU copies and zero intermediate GPU blits.

use std::ffi::{c_int, c_void};
use std::ptr::NonNull;
use std::sync::Arc;

use ffmpeg_sys_next as ff;
use gpui_apple::{MetalSurface, MetalSurfaceBacking, MetalSurfaceFrame, MetalSurfacePlanes};
use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange, kCVReturnSuccess,
};

use super::{GpuDevice, LivePlanes, surface_color};
use crate::codec::{Codec, DecodeBackend};
use crate::decode::{
    DecodeError, DecodeResult, FfDecoder, FrameCx, FrameInfo, LumaRow, PictureDecoder,
};
use crate::hub::StreamTarget;
use crate::packet::Packet;
use crate::stats::Counters;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRetain(cf: *const c_void) -> *const c_void;
}

/// FFmpeg `get_format` callback: select `AV_PIX_FMT_VIDEOTOOLBOX` or fail cleanly so
/// unsupported profiles (e.g. H.264 4:2:2 / 4:4:4 or VP9 profile 1) never silently fall back
/// to software inside the hardware decoder.
unsafe extern "C" fn pick_videotoolbox(
    _context: *mut ff::AVCodecContext,
    formats: *const ff::AVPixelFormat,
) -> ff::AVPixelFormat {
    // SAFETY: `formats` is FFmpeg's `AV_PIX_FMT_NONE`-terminated format list.
    unsafe { crate::decode::pick_format(formats, ff::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX) }
}

pub(crate) struct VideoToolboxDecoder {
    // Drop order: FFmpeg decoder before `GpuDevice` (which owns `AVHWDeviceContext`).
    decoder: FfDecoder,
    /// Recycled `Arc<MetalSurfaceFrame>` slots mutated in place via `Arc::get_mut` when no
    /// longer held by the surface or an in-flight Metal command buffer (0 heap allocations/frame
    /// in steady state).
    frame_pool: Vec<Arc<MetalSurfaceFrame>>,
    last_size: (u32, u32),
    surface: Arc<MetalSurface>,
    _device: Arc<GpuDevice>,
}

impl VideoToolboxDecoder {
    pub fn open(
        device: Arc<GpuDevice>,
        hw_device: *mut ff::AVBufferRef,
        codec: Codec,
        description: Option<&[u8]>,
        target: &StreamTarget,
    ) -> DecodeResult<Self> {
        let decoder = FfDecoder::open(
            codec,
            description,
            Some((hw_device, pick_videotoolbox)),
            1,
            target.reorder(),
        )?;
        Ok(Self {
            decoder,
            frame_pool: Vec::with_capacity(6),
            last_size: (0, 0),
            surface: target.surface.clone(),
            _device: device,
        })
    }

    fn hand_over(&mut self, info: &FrameInfo, cx: &FrameCx<'_>) -> DecodeResult<bool> {
        if info.format != ff::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int {
            return Err(DecodeError::decoder(format!(
                "VideoToolbox returned a non-hardware frame (format {})",
                info.format
            )));
        }
        // Per FFmpeg `libavutil/hwcontext_videotoolbox.h`, `AVFrame.data[3]` is the `CVPixelBufferRef`.
        let raw_ptr = info.data[3];
        if raw_ptr.is_null() {
            return Err(DecodeError::decoder(
                "VideoToolbox returned a frame with a null CVPixelBuffer",
            ));
        }
        // SAFETY: `raw_ptr` is a live `CVPixelBufferRef` owned by `AVFrame` for this call.
        // `CFRetain` increments its refcount so `CFRetained::from_raw` takes our independent ownership.
        let retained = unsafe { CFRetain(raw_ptr.cast()) };
        let Some(non_null) = NonNull::new(retained as *mut CVPixelBuffer) else {
            return Err(DecodeError::decoder("CFRetain returned null"));
        };
        let pixel_buffer = unsafe { CFRetained::from_raw(non_null) };

        let planes = CVPixelBufferGetPlaneCount(&pixel_buffer);
        if planes != 2 {
            return Err(DecodeError::decoder(format!(
                "VideoToolbox returned {planes}-plane pixel buffer (expected bi-planar 4:2:0)"
            )));
        }
        let pixel_format = CVPixelBufferGetPixelFormatType(&pixel_buffer);
        let (is_10bit, fmt_full_range) = match pixel_format {
            f if f == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange => (false, false),
            f if f == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange => (false, true),
            f if f == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange => (true, false),
            f if f == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange => (true, true),
            other => {
                return Err(DecodeError::decoder(format!(
                    "unsupported VideoToolbox pixel format {other:#x} (only 8/10-bit 4:2:0 bi-planar)"
                )));
            }
        };

        let tex_w = CVPixelBufferGetWidth(&pixel_buffer) as u32;
        let tex_h = CVPixelBufferGetHeight(&pixel_buffer) as u32;
        let width = info.width.min(tex_w);
        let height = info.height.min(tex_h);
        if width == 0 || height == 0 {
            return Err(DecodeError::decoder("VideoToolbox returned an empty picture"));
        }

        if self.last_size != (width, height) {
            self.last_size = (width, height);
            cx.counters.set_size(width, height);
            cx.counters.set_chroma_444(false);
        }

        if let Some((row, sender)) = cx.capture.take(height) {
            let luma_row = read_pixel_buffer_luma_row(
                &pixel_buffer,
                width,
                height,
                row,
                is_10bit,
                cx.serial,
            )?;
            let _ = sender.send(luma_row);
        }

        let mut color_info = info.color;
        color_info.depth = if is_10bit { 10 } else { 8 };
        // Respect VideoToolbox's negotiated buffer range if FFmpeg left range unspecified.
        if fmt_full_range {
            color_info.full_range = true;
        }
        let color = surface_color(color_info);

        let planes = MetalSurfacePlanes {
            backing: MetalSurfaceBacking::PixelBuffer(pixel_buffer),
            size: (width, height),
            texture_size: (tex_w, tex_h),
        };
        let frame = if let Some(slot) = self
            .frame_pool
            .iter_mut()
            .find(|slot| Arc::strong_count(slot) == 1)
            && let Some(mut_frame) = Arc::get_mut(slot)
        {
            mut_frame.planes = planes;
            mut_frame.color = color;
            slot.clone()
        } else {
            let created = Arc::new(MetalSurfaceFrame {
                planes,
                color,
                device_registry_id: None,
                in_use: Some(Box::new(LivePlanes::new())),
            });
            if self.frame_pool.len() < 8 {
                self.frame_pool.push(created.clone());
            }
            created
        };
        self.surface.set_frame(frame, cx.serial);
        Ok(true)
    }
}

fn read_pixel_buffer_luma_row(
    pixel_buffer: &CVPixelBuffer,
    width: u32,
    height: u32,
    row: u32,
    is_10bit: bool,
    serial: u64,
) -> DecodeResult<LumaRow> {
    // SAFETY: locking read-only gives direct unified-memory CPU access to plane 0.
    let status =
        unsafe { CVPixelBufferLockBaseAddress(pixel_buffer, CVPixelBufferLockFlags::ReadOnly) };
    if status != kCVReturnSuccess {
        return Err(DecodeError::decoder(format!(
            "CVPixelBufferLockBaseAddress failed: {status}"
        )));
    }
    let result = (|| {
        let base = CVPixelBufferGetBaseAddressOfPlane(pixel_buffer, 0).cast::<u8>();
        if base.is_null() {
            return Err(DecodeError::decoder("CVPixelBuffer plane 0 base address is null"));
        }
        let plane_height = objc2_core_video::CVPixelBufferGetHeightOfPlane(pixel_buffer, 0);
        if row as usize >= plane_height {
            return Err(DecodeError::decoder(format!(
                "CVPixelBuffer luma row {row} out of bounds (plane height {plane_height})"
            )));
        }
        let stride = CVPixelBufferGetBytesPerRowOfPlane(pixel_buffer, 0);
        let sample_bytes = if is_10bit { 2 } else { 1 };
        let row_bytes = width as usize * sample_bytes;
        if stride < row_bytes {
            return Err(DecodeError::decoder(format!(
                "CVPixelBuffer luma stride {stride} smaller than row bytes {row_bytes}"
            )));
        }
        let row_offset = row as usize * stride;
        let mut bytes = Vec::with_capacity(width as usize);
        let src = unsafe { std::slice::from_raw_parts(base.add(row_offset), row_bytes) };
        if is_10bit {
            // `x420` / `xf20` stores 10-bit luma in the high 10 bits of each little-endian `u16`
            // (identical to P010); the top 8 bits are the MSB of each `u16`.
            bytes.extend(
                src.chunks_exact(2)
                    .map(|c| (u16::from_ne_bytes([c[0], c[1]]) >> 8) as u8),
            );
        } else {
            bytes.extend_from_slice(src);
        }
        Ok(LumaRow {
            serial,
            width,
            height,
            row,
            bytes,
        })
    })();
    unsafe {
        CVPixelBufferUnlockBaseAddress(pixel_buffer, CVPixelBufferLockFlags::ReadOnly);
    }
    result
}

impl PictureDecoder for VideoToolboxDecoder {
    fn backend(&self) -> DecodeBackend {
        DecodeBackend::VideoToolbox
    }

    fn decode(
        &mut self,
        packet: Packet,
        keyframe: bool,
        pts: i64,
        cx: &FrameCx<'_>,
    ) -> DecodeResult<u32> {
        self.decoder.send(packet, keyframe, pts)?;
        let mut published = 0;
        while self.decoder.receive()? {
            Counters::frame_decoded(cx.counters, cx.serial);
            if !cx.admit(self.decoder.frame_pts()) {
                self.decoder.unref_frame();
                continue;
            }
            let info = self.decoder.frame_info();
            let handed = self.hand_over(&info, cx);
            self.decoder.unref_frame();
            if handed? {
                published += 1;
            }
        }
        Ok(published)
    }

    fn flush(&mut self) -> bool {
        self.decoder.flush();
        true
    }
}
