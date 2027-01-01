//! Reusable unified-memory Metal texture slots (`MTLStorageModeShared` on Apple Silicon) for
//! software-decoded fallback frames (8-bit and 10/12-bit, 4:2:0 and 4:4:4).
//!
//! Each slot owns one long-lived `Arc<MetalSurfaceFrame>` wrapping its two `MTLTexture`s.
//! The renderer retains the `Arc` inside the Metal command buffer completion handler until GPU
//! sampling finishes, so a slot is free to be overwritten directly via `replaceRegion` (zero
//! staging buffers, zero blit passes) as soon as `Arc::strong_count == 1`.

use std::sync::Arc;

use gpui_apple::{MetalSurfaceBacking, MetalSurfaceFrame, MetalSurfacePlanes, SurfaceColor};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};

use super::{GpuDevice, LivePlanes};
use crate::decode::{DecodeError, DecodeResult};

/// Same ring depth as Linux/Windows: newest published + in-flight GPU frame(s) + spare to write.
pub(crate) const SLOT_COUNT: usize = 5;

pub(crate) struct Slot {
    pub frame: Arc<MetalSurfaceFrame>,
    pub luma: Retained<ProtocolObject<dyn MTLTexture>>,
    pub chroma: Retained<ProtocolObject<dyn MTLTexture>>,
}

// SAFETY: A `Slot` is owned exclusively by one decoder thread (`MetalUploader`), and its
// `MTLTexture` handles are only mutated while `Arc::strong_count(&slot.frame) == 1`.
unsafe impl Send for Slot {}

pub(crate) struct SlotRing {
    pub size: (u32, u32),
    pub chroma_full: bool,
    pub deep: bool,
    slots: Vec<Slot>,
}

fn create_plane_texture(
    device: &GpuDevice,
    format: MTLPixelFormat,
    width: u32,
    height: u32,
) -> DecodeResult<Retained<ProtocolObject<dyn MTLTexture>>> {
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            format,
            width as usize,
            height as usize,
            false,
        )
    };
    descriptor.setUsage(MTLTextureUsage::ShaderRead);
    // Apple Silicon unified memory supports `MTLStorageModeShared` directly for sampled
    // textures (zero staging buffers, zero blit copies).
    let storage = if device.is_unified_memory && device.is_apple_gpu {
        MTLStorageMode::Shared
    } else {
        MTLStorageMode::Managed
    };
    descriptor.setStorageMode(storage);
    device
        .device()
        .newTextureWithDescriptor(&descriptor)
        .ok_or_else(|| DecodeError::decoder("MTLDevice::newTextureWithDescriptor returned nil"))
}

impl SlotRing {
    pub fn new(
        device: &GpuDevice,
        width: u32,
        height: u32,
        chroma_full: bool,
        deep: bool,
        color: SurfaceColor,
    ) -> DecodeResult<Self> {
        if width == 0 || height == 0 {
            return Err(DecodeError::decoder("the decoder returned an empty picture"));
        }
        let (chroma_w, chroma_h) = if chroma_full {
            (width, height)
        } else {
            (width.div_ceil(2), height.div_ceil(2))
        };
        let (luma_fmt, chroma_fmt) = if deep {
            (MTLPixelFormat::R16Unorm, MTLPixelFormat::RG16Unorm)
        } else {
            (MTLPixelFormat::R8Unorm, MTLPixelFormat::RG8Unorm)
        };
        let mut slots = Vec::with_capacity(SLOT_COUNT);
        for _ in 0..SLOT_COUNT {
            let luma = create_plane_texture(device, luma_fmt, width, height)?;
            let chroma = create_plane_texture(device, chroma_fmt, chroma_w, chroma_h)?;
            let planes = MetalSurfacePlanes {
                backing: MetalSurfaceBacking::Textures {
                    luma: luma.clone(),
                    chroma: chroma.clone(),
                },
                size: (width, height),
                texture_size: (width, height),
            };
            let frame = Arc::new(MetalSurfaceFrame {
                planes,
                color,
                device_registry_id: Some(device.registry_id),
                in_use: Some(Box::new(LivePlanes::new())),
            });
            slots.push(Slot {
                frame,
                luma,
                chroma,
            });
        }
        Ok(Self {
            size: (width, height),
            chroma_full,
            deep,
            slots,
        })
    }

    /// Returns a slot not currently held by the surface or an in-flight Metal command buffer,
    /// updating its `SurfaceColor` in place if needed.
    pub fn free(&mut self, color: SurfaceColor) -> Option<&mut Slot> {
        self.slots.iter_mut().find_map(|slot| {
            let frame = Arc::get_mut(&mut slot.frame)?;
            frame.color = color;
            Some(slot)
        })
    }
}
