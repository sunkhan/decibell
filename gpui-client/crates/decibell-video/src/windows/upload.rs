//! Software pictures into textures: maps reusable `D3D11_USAGE_DYNAMIC` upload textures with
//! `D3D11_MAP_WRITE_DISCARD`, interleaves planar chroma and copies luma **without holding the
//! GPUI D3D11 context lock**, then briefly locks to `Unmap` and issue GPU-side `CopyResource`
//! into the free `D3D11_USAGE_DEFAULT` slot textures. This avoids holding GPUI's render lock
//! across 11–25 MB synchronous `UpdateSubresource` copies (especially for 1440p/4K 4:4:4) and
//! removes the intermediate `chroma_scratch` copy.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use gpui_windows::D3d11Surface;
use gpui_windows::windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE_DISCARD,
    D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DYNAMIC, ID3D11Texture2D,
};
use gpui_windows::windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_SAMPLE_DESC,
};

use super::slots::{SlotRing, SlotTextures, read_luma_row};
use super::{GpuDevice, classify, d3d_error, surface_color};
use crate::decode::{
    Chroma, DecodeError, DecodeResult, FrameCx, SwPicture, Uploader, interleave_uv_row,
};

struct DynamicUploadPair {
    luma: ID3D11Texture2D,
    chroma: ID3D11Texture2D,
}

fn dynamic_texture(
    device: &GpuDevice,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
) -> DecodeResult<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe { device.device().CreateTexture2D(&desc, None, Some(&mut tex)) }
        .map_err(|error| d3d_error(device, "CreateTexture2D (dynamic upload)", error))?;
    tex.ok_or_else(|| DecodeError::decoder("CreateTexture2D (dynamic upload) returned no texture"))
}

pub(crate) struct D3d11Uploader {
    slots: Option<SlotRing>,
    /// Reusable `DYNAMIC` upload pair (`R8` + `R8G8`) mapped with `WRITE_DISCARD` so CPU copies
    /// and U/V interleaving happen off the D3D11 context lock.
    upload: Option<DynamicUploadPair>,
    surface: Arc<D3d11Surface>,
    device: Arc<GpuDevice>,
    narrow: crate::decode::Narrow,
}

impl D3d11Uploader {
    pub fn new(device: Arc<GpuDevice>, surface: Arc<D3d11Surface>) -> Self {
        Self {
            slots: None,
            upload: None,
            surface,
            device,
            narrow: Default::default(),
        }
    }

    fn upload_inner(&mut self, picture: &SwPicture<'_>, cx: &FrameCx<'_>) -> DecodeResult<bool> {
        // A 10 / 12-bit picture (a file): its 8 most significant bits, the slots here being
        // 8-bit.
        let mut narrow = std::mem::take(&mut self.narrow);
        let narrowed;
        let picture = if picture.sample_bytes() == 2 {
            narrowed = narrow.picture(picture);
            &narrowed
        } else {
            picture
        };
        let uploaded = self.upload_eight_bit(picture, cx);
        self.narrow = narrow;
        uploaded
    }

    fn upload_eight_bit(&mut self, picture: &SwPicture<'_>, cx: &FrameCx<'_>) -> DecodeResult<bool> {
        let (width, height) = (picture.width, picture.height);
        let chroma_full = picture.chroma_full_res;
        let (chroma_width, chroma_height) = picture.chroma_size();
        let color = surface_color(picture.color);
        if self
            .slots
            .as_ref()
            .is_none_or(|slots| slots.size != (width, height) || slots.chroma_full != chroma_full)
        {
            self.slots = None;
            self.upload = None;
            let new_slots = SlotRing::new(&self.device, width, height, color, false, chroma_full)?;
            let luma = dynamic_texture(&self.device, DXGI_FORMAT_R8_UNORM, width, height)?;
            let chroma =
                dynamic_texture(&self.device, DXGI_FORMAT_R8G8_UNORM, chroma_width, chroma_height)?;
            self.slots = Some(new_slots);
            self.upload = Some(DynamicUploadPair { luma, chroma });
        }
        let Some(slot) = self.slots.as_mut().and_then(|slots| slots.free(color)) else {
            cx.counters.no_slot.fetch_add(1, Ordering::Relaxed);
            return Ok(false);
        };
        let SlotTextures::Planes { luma, chroma } = &slot.textures else {
            return Err(DecodeError::decoder("a software slot without plane textures"));
        };
        let Some(upload) = self.upload.as_ref() else {
            return Err(DecodeError::decoder("software upload textures missing"));
        };

        let luma_row = width as usize;
        let chroma_row = chroma_width as usize * 2;
        let half = chroma_width as usize;

        // Validate every source plane length before mapping so no error path can leave a
        // texture mapped.
        let luma_needed = picture.luma.stride * (height as usize - 1) + luma_row;
        if picture.luma.bytes.len() < luma_needed {
            return Err(DecodeError::decoder(
                "the decoder returned a picture smaller than its size",
            ));
        }
        match &picture.chroma {
            Chroma::Interleaved(plane) => {
                let needed = plane.stride * (chroma_height as usize - 1) + chroma_row;
                if plane.bytes.len() < needed {
                    return Err(DecodeError::decoder(
                        "the decoder returned a picture smaller than its size",
                    ));
                }
            }
            Chroma::Planar(u, v) => {
                let u_needed = u.stride * (chroma_height as usize - 1) + half;
                let v_needed = v.stride * (chroma_height as usize - 1) + half;
                if u.bytes.len() < u_needed || v.bytes.len() < v_needed {
                    return Err(DecodeError::decoder(
                        "the decoder returned a picture smaller than its size",
                    ));
                }
            }
        }

        // 1. Brief lock: discard-map both private dynamic upload textures (O(1), never stalls GPU).
        let (luma_map, chroma_map) = {
            let _held = self.device.lock();
            let context = self.device.context();
            let mut luma_map = D3D11_MAPPED_SUBRESOURCE::default();
            let mut chroma_map = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                context
                    .Map(
                        &upload.luma,
                        0,
                        D3D11_MAP_WRITE_DISCARD,
                        0,
                        Some(&mut luma_map),
                    )
                    .map_err(|error| d3d_error(&self.device, "Map (luma)", error))?;
                if let Err(error) = context.Map(
                    &upload.chroma,
                    0,
                    D3D11_MAP_WRITE_DISCARD,
                    0,
                    Some(&mut chroma_map),
                ) {
                    context.Unmap(&upload.luma, 0);
                    return Err(d3d_error(&self.device, "Map (chroma)", error));
                }
            }
            (luma_map, chroma_map)
        };

        // 2. Unlocked: copy luma & interleave chroma straight into the mapped upload memory while
        //    GPUI's render thread runs unblocked.
        let luma_pitch = luma_map.RowPitch as usize;
        let chroma_pitch = chroma_map.RowPitch as usize;
        if luma_pitch < luma_row
            || chroma_pitch < chroma_row
            || luma_map.pData.is_null()
            || chroma_map.pData.is_null()
        {
            let _held = self.device.lock();
            let context = self.device.context();
            unsafe {
                context.Unmap(&upload.luma, 0);
                context.Unmap(&upload.chroma, 0);
            }
            return Err(DecodeError::decoder(
                "Map returned an invalid pitch or null pointer for upload textures",
            ));
        }
        // Safety: D3D11 `Map` guarantees `RowPitch * (rows - 1) + row_bytes` bytes are
        // mapped and writable (the trailing `RowPitch - row_bytes` padding after the final
        // row is not guaranteed backed by valid memory).
        let luma_mapped_len = luma_pitch * (height as usize - 1) + luma_row;
        let chroma_mapped_len = chroma_pitch * (chroma_height as usize - 1) + chroma_row;
        unsafe {
            let luma_dst =
                std::slice::from_raw_parts_mut(luma_map.pData.cast::<u8>(), luma_mapped_len);
            if picture.luma.stride == luma_pitch && luma_pitch == luma_row {
                let bytes = luma_row * height as usize;
                luma_dst[..bytes].copy_from_slice(&picture.luma.bytes[..bytes]);
            } else {
                for y in 0..height as usize {
                    let dst = &mut luma_dst[y * luma_pitch..y * luma_pitch + luma_row];
                    dst.copy_from_slice(picture.luma.row(y, luma_row));
                }
            }

            let chroma_dst =
                std::slice::from_raw_parts_mut(chroma_map.pData.cast::<u8>(), chroma_mapped_len);
            match &picture.chroma {
                Chroma::Interleaved(plane) => {
                    if plane.stride == chroma_pitch && chroma_pitch == chroma_row {
                        let bytes = chroma_row * chroma_height as usize;
                        chroma_dst[..bytes].copy_from_slice(&plane.bytes[..bytes]);
                    } else {
                        for y in 0..chroma_height as usize {
                            let dst =
                                &mut chroma_dst[y * chroma_pitch..y * chroma_pitch + chroma_row];
                            dst.copy_from_slice(plane.row(y, chroma_row));
                        }
                    }
                }
                Chroma::Planar(u, v) => {
                    for y in 0..chroma_height as usize {
                        let dst =
                            &mut chroma_dst[y * chroma_pitch..y * chroma_pitch + chroma_row];
                        interleave_uv_row(dst, u.row(y, half), v.row(y, half));
                    }
                }
            }
        }

        // 3. Brief lock: unmap and queue fast GPU-side DMA into the slot's default textures.
        {
            let _held = self.device.lock();
            let context = self.device.context();
            unsafe {
                context.Unmap(&upload.luma, 0);
                context.Unmap(&upload.chroma, 0);
                context.CopyResource(luma, &upload.luma);
                context.CopyResource(chroma, &upload.chroma);
            }
        }
        if self.device.lost() {
            return Err(DecodeError::device_lost(
                "the renderer's GPU device was removed",
            ));
        }
        if let Some((row, sender)) = cx.capture.take(height) {
            let _ = sender.send(read_luma_row(
                &self.device,
                slot,
                width,
                height,
                row,
                cx.serial,
            )?);
        }
        self.surface.set_frame(slot.frame.clone(), cx.serial);
        Ok(true)
    }
}

impl Uploader for D3d11Uploader {
    fn upload(&mut self, picture: &SwPicture<'_>, cx: &FrameCx<'_>) -> DecodeResult<bool> {
        if self.device.lost() {
            return Err(DecodeError::device_lost(
                "the renderer's GPU device was removed",
            ));
        }
        self.upload_inner(picture, cx)
            .map_err(|error| classify(&self.device, error))
    }
}
