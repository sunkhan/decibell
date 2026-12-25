//! GPU-side `DXGI_FORMAT_AYUV` -> `R8_UNORM` + `R8G8_UNORM` compute unpack for D3D11VA 4:4:4.
//!
//! FFmpeg's D3D11VA HEVC Main 4:4:4 decoder writes into a `D3D11_BIND_DECODER`-only
//! `DXGI_FORMAT_AYUV` texture array in VRAM. We copy the decoded slice into one reusable
//! `BIND_SHADER_RESOURCE` `AYUV` staging texture inside VRAM and run a 16×16 compute shader
//! that unpacks `[V, U, Y, A]` directly into the free slot's `R8_UNORM` (`Y`) and
//! `R8G8_UNORM` (`U, V`) UAVs — zero CPU readback, zero PCIe bandwidth, zero per-frame
//! allocations.

use gpui_windows::windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use gpui_windows::windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D;
use gpui_windows::windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    ID3D11ComputeShader, ID3D11Device, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11UnorderedAccessView,
};
use gpui_windows::windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_AYUV, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use gpui_windows::windows::core::PCSTR;

use super::{GpuDevice, d3d_error};
use crate::decode::{DecodeError, DecodeResult};

const AYUV_UNPACK_HLSL: &str = r#"
Texture2D<float4> src_ayuv : register(t0);
RWTexture2D<unorm float> dst_y : register(u0);
RWTexture2D<unorm float2> dst_uv : register(u1);

[numthreads(16, 16, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint w, h;
    dst_y.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) {
        return;
    }
    // DXGI_FORMAT_AYUV viewed as DXGI_FORMAT_R8G8B8A8_UNORM:
    //   .r = V (Cr), .g = U (Cb), .b = Y (Luma), .a = A
    // Decibell's full-res 4:4:4 slots expect:
    //   dst_y  = Y            (DXGI_FORMAT_R8_UNORM)
    //   dst_uv = float2(U, V) (DXGI_FORMAT_R8G8_UNORM)
    float4 vuya = src_ayuv.Load(int3(id.xy, 0));
    dst_y[id.xy] = vuya.b;
    dst_uv[id.xy] = float2(vuya.g, vuya.r);
}
"#;

/// Compiles the `AYUV -> R8 + R8G8` compute shader once per Direct3D 11 device.
pub(crate) fn compile_ayuv_shader(device: &ID3D11Device) -> Result<ID3D11ComputeShader, String> {
    let mut code = None;
    let mut errors = None;
    // Safety: valid UTF-8 HLSL bytes and static NUL-terminated entrypoint/target strings.
    let hr = unsafe {
        D3DCompile(
            AYUV_UNPACK_HLSL.as_ptr().cast(),
            AYUV_UNPACK_HLSL.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(c"main".as_ptr().cast()),
            PCSTR(c"cs_5_0".as_ptr().cast()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(err) = hr {
        let detail = errors
            .map(|blob| {
                // Safety: D3DCompile returns a NUL-terminated or byte-bounded ASCII log.
                let bytes = unsafe {
                    std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
                };
                String::from_utf8_lossy(bytes).trim().to_owned()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| err.to_string());
        return Err(format!("compiling AYUV unpack compute shader: {detail}"));
    }
    let blob = code.ok_or_else(|| "D3DCompile returned no shader bytecode".to_owned())?;
    // Safety: `blob` holds valid cs_5_0 bytecode from D3DCompile.
    let bytecode = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    };
    let mut shader = None;
    unsafe { device.CreateComputeShader(bytecode, None, Some(&mut shader)) }
        .map_err(|err| format!("CreateComputeShader (AYUV unpack): {err}"))?;
    shader.ok_or_else(|| "CreateComputeShader returned no shader".to_owned())
}

/// Reusable per-stream VRAM staging texture (`DXGI_FORMAT_AYUV`, `BIND_SHADER_RESOURCE`)
/// and compute pipeline to unpack D3D11VA `AYUV` array slices into `R8 + R8G8` slot UAVs.
pub(crate) struct AyuvUnpacker {
    pub size: (u32, u32),
    staging: ID3D11Texture2D,
    staging_srv: ID3D11ShaderResourceView,
    shader: ID3D11ComputeShader,
}

impl AyuvUnpacker {
    pub fn new(device: &GpuDevice, width: u32, height: u32) -> DecodeResult<Self> {
        let shader = device.ayuv_unpack_shader()?;
        Self::new_with_shader(device.device(), Some(device), shader, width, height)
    }

    fn new_with_shader(
        d3d: &ID3D11Device,
        gpu: Option<&GpuDevice>,
        shader: ID3D11ComputeShader,
        width: u32,
        height: u32,
    ) -> DecodeResult<Self> {
        let map_err = |what: &str, err| match gpu {
            Some(device) => d3d_error(device, what, err),
            None => DecodeError::decoder(format!("{what}: {err}")),
        };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_AYUV,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut staging = None;
        // Safety: valid D3D11_TEXTURE2D_DESC and out pointer.
        unsafe { d3d.CreateTexture2D(&desc, None, Some(&mut staging)) }
            .map_err(|err| map_err("CreateTexture2D (AYUV unpack staging)", err))?;
        let staging = staging
            .ok_or_else(|| DecodeError::decoder("CreateTexture2D (AYUV staging) returned no texture"))?;

        let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut staging_srv = None;
        // Safety: DXGI_FORMAT_AYUV viewed as DXGI_FORMAT_R8G8B8A8_UNORM (D3D11 video format rule).
        unsafe { d3d.CreateShaderResourceView(&staging, Some(&srv_desc), Some(&mut staging_srv)) }
            .map_err(|err| map_err("CreateShaderResourceView (AYUV as RGBA8)", err))?;
        let staging_srv = staging_srv
            .ok_or_else(|| DecodeError::decoder("CreateShaderResourceView (AYUV) returned no view"))?;

        Ok(Self {
            size: (width, height),
            staging,
            staging_srv,
            shader,
        })
    }

    /// Copies `source[slice]`'s top-left `(width, height)` into our `AYUV` SRV texture and
    /// dispatches the unpack shader into `luma_uav` (`R8_UNORM`) and `chroma_uav` (`R8G8_UNORM`).
    ///
    /// Runs entirely on the shared immediate context under `device.lock()` and unbinds all CS
    /// resources before returning so GPUI's graphics pipeline sees zero UAV/SRV hazards.
    pub fn unpack(
        &self,
        device: &GpuDevice,
        source: &ID3D11Texture2D,
        slice: u32,
        luma_uav: &ID3D11UnorderedAccessView,
        chroma_uav: &ID3D11UnorderedAccessView,
    ) {
        let _held = device.lock();
        self.unpack_on_context(device.context(), source, slice, luma_uav, chroma_uav);
    }

    fn unpack_on_context(
        &self,
        ctx: &gpui_windows::windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
        source: &ID3D11Texture2D,
        slice: u32,
        luma_uav: &ID3D11UnorderedAccessView,
        chroma_uav: &ID3D11UnorderedAccessView,
    ) {
        let (width, height) = self.size;
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: width,
            bottom: height,
            back: 1,
        };
        let srvs = [Some(self.staging_srv.clone())];
        let uavs = [Some(luma_uav.clone()), Some(chroma_uav.clone())];
        let no_uavs: [Option<ID3D11UnorderedAccessView>; 2] = [None, None];
        let no_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
        // Safety: all resources belong to the same device; `region` fits inside `source[slice]`
        // (verified by caller) and matches `self.staging` and the destination UAV dimensions.
        unsafe {
            ctx.CopySubresourceRegion(&self.staging, 0, 0, 0, 0, source, slice, Some(&region));
            ctx.CSSetShader(&self.shader, None);
            ctx.CSSetShaderResources(0, Some(&srvs));
            ctx.CSSetUnorderedAccessViews(0, 2, Some(uavs.as_ptr()), None);
            ctx.Dispatch(width.div_ceil(16), height.div_ceil(16), 1);
            // Unbind before releasing the immediate context so GPUI can sample the slot SRVs
            // without a UAV/SRV simultaneous-binding hazard.
            ctx.CSSetUnorderedAccessViews(0, 2, Some(no_uavs.as_ptr()), None);
            ctx.CSSetShaderResources(0, Some(&no_srvs));
            ctx.CSSetShader(None, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_windows::windows::Win32::Foundation::HMODULE;
    use gpui_windows::windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
    };
    use gpui_windows::windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_UNORDERED_ACCESS, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_FLAG,
        D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEX2D_UAV,
        D3D11_UAV_DIMENSION_TEXTURE2D, D3D11_UNORDERED_ACCESS_VIEW_DESC,
        D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_STAGING, D3D11CreateDevice,
        ID3D11DeviceContext,
    };
    use gpui_windows::windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    };

    fn create_test_device() -> (ID3D11Device, ID3D11DeviceContext) {
        let levels = [D3D_FEATURE_LEVEL_11_0];
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let mut dev = None;
            let mut ctx = None;
            let res = unsafe {
                D3D11CreateDevice(
                    None,
                    driver,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_FLAG(0),
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
            };
            if res.is_ok()
                && let (Some(d), Some(c)) = (dev, ctx)
            {
                return (d, c);
            }
        }
        panic!("could not create a D3D11 hardware or WARP device for testing");
    }

    fn make_uav_tex(
        d3d: &ID3D11Device,
        format: DXGI_FORMAT,
        width: u32,
        height: u32,
    ) -> (ID3D11Texture2D, ID3D11UnorderedAccessView) {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_UNORDERED_ACCESS).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe { d3d.CreateTexture2D(&desc, None, Some(&mut tex)) }.expect("CreateTexture2D UAV");
        let tex = tex.unwrap();
        let uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: format,
            ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
            },
        };
        let mut uav = None;
        unsafe { d3d.CreateUnorderedAccessView(&tex, Some(&uav_desc), Some(&mut uav)) }
            .expect("CreateUnorderedAccessView");
        (tex, uav.unwrap())
    }

    fn readback(
        d3d: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        format: DXGI_FORMAT,
        width: u32,
        height: u32,
        bpp: usize,
    ) -> Vec<u8> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        unsafe { d3d.CreateTexture2D(&desc, None, Some(&mut staging)) }.expect("staging");
        let staging = staging.unwrap();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let mut out = vec![0u8; width as usize * height as usize * bpp];
        unsafe {
            ctx.CopyResource(&staging, src);
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("Map");
            let pitch = mapped.RowPitch as usize;
            let row_bytes = width as usize * bpp;
            for y in 0..height as usize {
                let src_row = std::slice::from_raw_parts(
                    mapped.pData.cast::<u8>().add(y * pitch),
                    row_bytes,
                );
                out[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
            }
            ctx.Unmap(&staging, 0);
        }
        out
    }

    #[test]
    fn ayuv_compute_unpack_is_bit_exact_on_odd_coded_array_slice() {
        let (d3d, ctx) = create_test_device();
        let shader = compile_ayuv_shader(&d3d).expect("compile AYUV compute shader");
        // Non-16-multiple cropped picture inside a larger 2-slice coded AYUV array texture.
        let (width, height) = (35u32, 27u32);
        let (coded_w, coded_h) = (64u32, 32u32);

        let unpacker = match AyuvUnpacker::new_with_shader(&d3d, None, shader, width, height) {
            Ok(u) => u,
            Err(err) => {
                // Some minimal virtual adapters don't support DXGI_FORMAT_AYUV textures.
                eprintln!("skipping AYUV GPU unpack test (adapter unsupported): {err}");
                return;
            }
        };

        let src_desc = D3D11_TEXTURE2D_DESC {
            Width: coded_w,
            Height: coded_h,
            MipLevels: 1,
            ArraySize: 2,
            Format: DXGI_FORMAT_AYUV,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut src_tex = None;
        unsafe { d3d.CreateTexture2D(&src_desc, None, Some(&mut src_tex)) }
            .expect("CreateTexture2D AYUV array");
        let src_tex = src_tex.unwrap();

        // Fill slice 1 with known [V, U, Y, A] bytes at every (x, y).
        let mut slice1 = vec![0u8; coded_w as usize * coded_h as usize * 4];
        for y in 0..coded_h as usize {
            for x in 0..coded_w as usize {
                let off = (y * coded_w as usize + x) * 4;
                let y_val = ((x * 7 + y * 11) & 0xFF) as u8;
                let u_val = ((x * 5 + y * 13 + 41) & 0xFF) as u8;
                let v_val = ((x * 3 + y * 17 + 97) & 0xFF) as u8;
                slice1[off] = v_val; // R = V
                slice1[off + 1] = u_val; // G = U
                slice1[off + 2] = y_val; // B = Y
                slice1[off + 3] = 255; // A
            }
        }
        unsafe {
            ctx.UpdateSubresource(
                &src_tex,
                1, // array slice 1
                None,
                slice1.as_ptr().cast(),
                coded_w * 4,
                0,
            );
        }

        let (luma_tex, luma_uav) = make_uav_tex(&d3d, DXGI_FORMAT_R8_UNORM, width, height);
        let (chroma_tex, chroma_uav) = make_uav_tex(&d3d, DXGI_FORMAT_R8G8_UNORM, width, height);

        unpacker.unpack_on_context(&ctx, &src_tex, 1, &luma_uav, &chroma_uav);

        let got_y = readback(&d3d, &ctx, &luma_tex, DXGI_FORMAT_R8_UNORM, width, height, 1);
        let got_uv = readback(&d3d, &ctx, &chroma_tex, DXGI_FORMAT_R8G8_UNORM, width, height, 2);

        for y in 0..height as usize {
            for x in 0..width as usize {
                let expected_y = ((x * 7 + y * 11) & 0xFF) as u8;
                let expected_u = ((x * 5 + y * 13 + 41) & 0xFF) as u8;
                let expected_v = ((x * 3 + y * 17 + 97) & 0xFF) as u8;
                let idx = y * width as usize + x;
                assert_eq!(got_y[idx], expected_y, "Y mismatch at ({x},{y})");
                assert_eq!(got_uv[idx * 2], expected_u, "U mismatch at ({x},{y})");
                assert_eq!(got_uv[idx * 2 + 1], expected_v, "V mismatch at ({x},{y})");
            }
        }
    }

    #[test]
    fn driver_hevc_444_profile_query_succeeds_without_error_or_reports_reason() {
        let (d3d, _ctx) = create_test_device();
        match super::super::driver_decodes_hevc_444(&d3d) {
            Ok(()) => eprintln!("GPU supports D3D11VA HEVC 4:4:4 AYUV decode"),
            Err(reason) => {
                assert!(!reason.is_empty());
                eprintln!("GPU does not list D3D11VA HEVC 4:4:4 AYUV: {reason}");
            }
        }
    }
}
