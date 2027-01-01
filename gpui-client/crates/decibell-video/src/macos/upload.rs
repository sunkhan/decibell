//! Software-decoded picture upload directly into Apple Silicon `MTLStorageModeShared` Metal
//! textures via `replaceRegion` (zero staging buffers, zero blit passes, zero render-thread
//! locks). Supports 8-bit (`R8Unorm` + `RG8Unorm`) and 10/12-bit (`R16Unorm` + `RG16Unorm`),
//! 4:2:0 and 4:4:4, using ARM64 NEON chroma interleaving.

use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use gpui_apple::MetalSurface;
use objc2_metal::{MTLOrigin, MTLRegion, MTLSize, MTLTexture};

use super::slots::SlotRing;
use super::{GpuDevice, surface_color};
use crate::decode::{
    Chroma, DecodeError, DecodeResult, FrameCx, LumaRow, SwPicture, Uploader, interleave_uv_row,
};

pub(crate) struct MetalUploader {
    slots: Option<SlotRing>,
    /// Reusable packed scratch for chroma interleaving (and 16-bit high-bit shift for 10/12-bit).
    luma_scratch: Vec<u16>,
    chroma_scratch_8: Vec<u8>,
    chroma_scratch_16: Vec<u16>,
    surface: Arc<MetalSurface>,
    device: Arc<GpuDevice>,
}

impl MetalUploader {
    pub fn new(device: Arc<GpuDevice>, surface: Arc<MetalSurface>) -> Self {
        Self {
            slots: None,
            luma_scratch: Vec::new(),
            chroma_scratch_8: Vec::new(),
            chroma_scratch_16: Vec::new(),
            surface,
            device,
        }
    }

    fn upload_inner(&mut self, picture: &SwPicture<'_>, cx: &FrameCx<'_>) -> DecodeResult<bool> {
        let (width, height) = (picture.width, picture.height);
        let chroma_full = picture.chroma_full_res;
        let deep = picture.sample_bytes() == 2;
        let (chroma_w, chroma_h) = picture.chroma_size();
        let color = surface_color(picture.color);

        if self.slots.as_ref().is_none_or(|slots| {
            slots.size != (width, height)
                || slots.chroma_full != chroma_full
                || slots.deep != deep
        }) {
            self.slots = None;
            self.slots = Some(SlotRing::new(
                &self.device,
                width,
                height,
                chroma_full,
                deep,
                color,
            )?);
            cx.counters.set_size(width, height);
            cx.counters.set_chroma_444(chroma_full);
        }

        let Some(slot) = self.slots.as_mut().and_then(|slots| slots.free(color)) else {
            cx.counters.no_slot.fetch_add(1, Ordering::Relaxed);
            return Ok(false);
        };

        let sample_bytes = picture.sample_bytes();
        let luma_row_bytes = width as usize * sample_bytes;
        let chroma_row_bytes = chroma_w as usize * 2 * sample_bytes;
        let luma_needed = picture.luma.stride * (height as usize - 1) + luma_row_bytes;
        if picture.luma.stride < luma_row_bytes || picture.luma.bytes.len() < luma_needed {
            return Err(DecodeError::decoder(
                "the decoder returned a picture smaller than its size",
            ));
        }

        let luma_region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: width as usize,
                height: height as usize,
                depth: 1,
            },
        };
        let chroma_region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: chroma_w as usize,
                height: chroma_h as usize,
                depth: 1,
            },
        };

        if !deep {
            // 8-bit luma: upload directly from decoder plane (`replaceRegion` accepts source stride).
            if let Some(src) = NonNull::new(picture.luma.bytes.as_ptr() as *mut std::ffi::c_void) {
                unsafe {
                    slot.luma.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                        luma_region,
                        0,
                        src,
                        picture.luma.stride,
                    );
                }
            }
            // 8-bit chroma: direct upload if already NV12 interleaved, else NEON interleave into
            // reusable scratch buffer.
            match &picture.chroma {
                Chroma::Interleaved(plane) => {
                    let needed = plane.stride * (chroma_h as usize - 1) + chroma_row_bytes;
                    if plane.stride < chroma_row_bytes || plane.bytes.len() < needed {
                        return Err(DecodeError::decoder(
                            "the decoder returned a chroma plane smaller than its size",
                        ));
                    }
                    if let Some(src) = NonNull::new(plane.bytes.as_ptr() as *mut std::ffi::c_void) {
                        unsafe {
                            slot.chroma.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                                chroma_region,
                                0,
                                src,
                                plane.stride,
                            );
                        }
                    }
                }
                Chroma::Planar(u, v) => {
                    let half = chroma_w as usize;
                    let u_needed = u.stride * (chroma_h as usize - 1) + half;
                    let v_needed = v.stride * (chroma_h as usize - 1) + half;
                    if u.stride < half
                        || v.stride < half
                        || u.bytes.len() < u_needed
                        || v.bytes.len() < v_needed
                    {
                        return Err(DecodeError::decoder(
                            "the decoder returned a planar chroma plane smaller than its size",
                        ));
                    }
                    let total = chroma_row_bytes * chroma_h as usize;
                    if self.chroma_scratch_8.len() < total {
                        self.chroma_scratch_8.resize(total, 0);
                    }
                    for y in 0..chroma_h as usize {
                        let dst = &mut self.chroma_scratch_8
                            [y * chroma_row_bytes..(y + 1) * chroma_row_bytes];
                        interleave_uv_row(dst, u.row(y, half), v.row(y, half));
                    }
                    if let Some(src) =
                        NonNull::new(self.chroma_scratch_8.as_ptr() as *mut std::ffi::c_void)
                    {
                        unsafe {
                            slot.chroma.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                                chroma_region,
                                0,
                                src,
                                chroma_row_bytes,
                            );
                        }
                    }
                }
            }
        } else {
            // 10/12-bit: shift samples into the high bits of `u16` (P010 layout) unless the
            // decoder already placed them there (`picture.high_bits`).
            let shift = if picture.high_bits {
                0u32
            } else {
                16u32.saturating_sub(picture.color.depth.clamp(8, 16) as u32)
            };
            if shift == 0 {
                if let Some(src) =
                    NonNull::new(picture.luma.bytes.as_ptr() as *mut std::ffi::c_void)
                {
                    unsafe {
                        slot.luma.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                            luma_region,
                            0,
                            src,
                            picture.luma.stride,
                        );
                    }
                }
            } else {
                let count = width as usize * height as usize;
                if self.luma_scratch.len() < count {
                    self.luma_scratch.resize(count, 0);
                }
                for y in 0..height as usize {
                    let src_bytes = picture.luma.row(y, luma_row_bytes);
                    let dst_row = &mut self.luma_scratch[y * width as usize..(y + 1) * width as usize];
                    for (dst, chunk) in dst_row.iter_mut().zip(src_bytes.chunks_exact(2)) {
                        *dst = u16::from_ne_bytes([chunk[0], chunk[1]]) << shift;
                    }
                }
                if let Some(src) =
                    NonNull::new(self.luma_scratch.as_ptr() as *mut std::ffi::c_void)
                {
                    unsafe {
                        slot.luma.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                            luma_region,
                            0,
                            src,
                            luma_row_bytes,
                        );
                    }
                }
            }

            match &picture.chroma {
                Chroma::Interleaved(plane) => {
                    let needed = plane.stride * (chroma_h as usize - 1) + chroma_row_bytes;
                    if plane.stride < chroma_row_bytes || plane.bytes.len() < needed {
                        return Err(DecodeError::decoder(
                            "the decoder returned a 16-bit chroma plane smaller than its size",
                        ));
                    }
                    if shift == 0 {
                        if let Some(src) =
                            NonNull::new(plane.bytes.as_ptr() as *mut std::ffi::c_void)
                        {
                            unsafe {
                                slot.chroma.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                                    chroma_region,
                                    0,
                                    src,
                                    plane.stride,
                                );
                            }
                        }
                    } else {
                        let count = chroma_w as usize * 2 * chroma_h as usize;
                        if self.chroma_scratch_16.len() < count {
                            self.chroma_scratch_16.resize(count, 0);
                        }
                        for y in 0..chroma_h as usize {
                            let src_bytes = plane.row(y, chroma_row_bytes);
                            let dst_row = &mut self.chroma_scratch_16
                                [y * chroma_w as usize * 2..(y + 1) * chroma_w as usize * 2];
                            for (dst, chunk) in dst_row.iter_mut().zip(src_bytes.chunks_exact(2)) {
                                *dst = u16::from_ne_bytes([chunk[0], chunk[1]]) << shift;
                            }
                        }
                        if let Some(src) =
                            NonNull::new(self.chroma_scratch_16.as_ptr() as *mut std::ffi::c_void)
                        {
                            unsafe {
                                slot.chroma.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                                    chroma_region,
                                    0,
                                    src,
                                    chroma_row_bytes,
                                );
                            }
                        }
                    }
                }
                Chroma::Planar(u, v) => {
                    let plane_row_bytes = chroma_w as usize * 2;
                    let u_needed = u.stride * (chroma_h as usize - 1) + plane_row_bytes;
                    let v_needed = v.stride * (chroma_h as usize - 1) + plane_row_bytes;
                    if u.stride < plane_row_bytes
                        || v.stride < plane_row_bytes
                        || u.bytes.len() < u_needed
                        || v.bytes.len() < v_needed
                    {
                        return Err(DecodeError::decoder(
                            "the decoder returned a 16-bit planar chroma plane smaller than its size",
                        ));
                    }
                    let count = chroma_w as usize * 2 * chroma_h as usize;
                    if self.chroma_scratch_16.len() < count {
                        self.chroma_scratch_16.resize(count, 0);
                    }
                    for y in 0..chroma_h as usize {
                        let u_bytes = u.row(y, plane_row_bytes);
                        let v_bytes = v.row(y, plane_row_bytes);
                        let dst_row = &mut self.chroma_scratch_16
                            [y * chroma_w as usize * 2..(y + 1) * chroma_w as usize * 2];
                        for (x, (uc, vc)) in u_bytes
                            .chunks_exact(2)
                            .zip(v_bytes.chunks_exact(2))
                            .enumerate()
                        {
                            dst_row[x * 2] = u16::from_ne_bytes([uc[0], uc[1]]) << shift;
                            dst_row[x * 2 + 1] = u16::from_ne_bytes([vc[0], vc[1]]) << shift;
                        }
                    }
                    if let Some(src) =
                        NonNull::new(self.chroma_scratch_16.as_ptr() as *mut std::ffi::c_void)
                    {
                        unsafe {
                            slot.chroma.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                                chroma_region,
                                0,
                                src,
                                chroma_row_bytes,
                            );
                        }
                    }
                }
            }
        }

        if let Some((row, sender)) = cx.capture.take(height) {
            let bytes = if !deep {
                picture.luma.row(row as usize, luma_row_bytes).to_vec()
            } else {
                let shift_down = if picture.high_bits {
                    8u32
                } else {
                    picture.color.depth.saturating_sub(8) as u32
                };
                picture
                    .luma
                    .row(row as usize, luma_row_bytes)
                    .chunks_exact(2)
                    .map(|c| (u16::from_ne_bytes([c[0], c[1]]) >> shift_down) as u8)
                    .collect()
            };
            let _ = sender.send(LumaRow {
                serial: cx.serial,
                width,
                height,
                row,
                bytes,
            });
        }

        if self.device.lost() {
            return Err(DecodeError::device_lost("the Metal device changed"));
        }

        self.surface.set_frame(slot.frame.clone(), cx.serial);
        Ok(true)
    }
}

impl Uploader for MetalUploader {
    fn upload(&mut self, picture: &SwPicture<'_>, cx: &FrameCx<'_>) -> DecodeResult<bool> {
        self.upload_inner(picture, cx)
    }
}
