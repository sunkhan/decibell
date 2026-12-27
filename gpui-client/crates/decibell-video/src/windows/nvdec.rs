//! Windows NVDEC (`AV_PIX_FMT_CUDA` -> D3D11 `R8 + R8G8` via `cuGraphicsD3D11RegisterResource`):
//! zero-copy hardware HEVC 4:4:4 (and optional 4:2:0) decode on NVIDIA GPUs.
//!
//! Upstream FFmpeg 8.0's `hevc` decoder exposes hardware 4:4:4 (`AV_PIX_FMT_YUV444P`) through
//! `"cuda"` (NVDEC) rather than `"d3d11"`. By dynamically loading `nvcuda.dll` at runtime (zero
//! build dependency, zero impact on AMD/Intel machines) and mapping GPUI's `SlotRing` `R8_UNORM`
//! + `R8G8_UNORM` D3D11 textures directly into CUDA via `cuGraphicsD3D11RegisterResource`, the
//! entire 4:4:4 decode + planar U/V interleaving (PTX 6.0 kernel) + plane copy stays inside VRAM
//! with 0% CPU decode and 0 MB/s PCIe upload.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::sync::{Arc, OnceLock};

use ffmpeg_sys_next as ff;
use gpui_windows::D3d11Surface;
use gpui_windows::windows::core::Interface;
use parking_lot::Mutex;

use super::slots::{SlotRing, SlotTextures, read_luma_row};
use super::{GpuDevice, classify, surface_color};
use crate::codec::{Codec, DecodeBackend};
use crate::decode::{DecodeError, DecodeResult, FfDecoder, FrameCx, FrameInfo, PictureDecoder, av_error};
use crate::hub::StreamTarget;
use crate::packet::Packet;
use crate::stats::Counters;

// Minimal kernel32 FFI for dynamic nvcuda.dll loading restricted to System32.
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExA(name: *const c_char, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    fn FreeLibrary(module: *mut c_void) -> c_int;
}

type CuResult = c_int;
type CuDevice = c_int;
type CuContext = *mut c_void;
type CuStream = *mut c_void;
type CuModule = *mut c_void;
type CuFunction = *mut c_void;
type CuArray = *mut c_void;
type CuGraphicsResource = *mut c_void;
type CuDevicePtr = u64;

const CUDA_SUCCESS: CuResult = 0;
const CU_MEMORYTYPE_DEVICE: c_uint = 2;
const CU_MEMORYTYPE_ARRAY: c_uint = 3;
const CU_GRAPHICS_REGISTER_FLAGS_NONE: c_uint = 0;
const CU_GRAPHICS_MAP_RESOURCE_FLAGS_WRITE_DISCARD: c_uint = 2;

/// `AVCUDADeviceContext` from `libavutil/hwcontext_cuda.h` (FFmpeg 8.0).
#[repr(C)]
struct AvCudaDeviceContext {
    cuda_ctx: CuContext,
    stream: CuStream,
    internal: *mut c_void,
}

/// `CUDA_MEMCPY2D_v2` (64-bit).
#[repr(C)]
struct CudaMemcpy2D {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: c_uint,
    src_host: *const c_void,
    src_device: CuDevicePtr,
    src_array: CuArray,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: c_uint,
    dst_host: *mut c_void,
    dst_device: CuDevicePtr,
    dst_array: CuArray,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

impl Default for CudaMemcpy2D {
    fn default() -> Self {
        Self {
            src_x_in_bytes: 0,
            src_y: 0,
            src_memory_type: 0,
            src_host: std::ptr::null(),
            src_device: 0,
            src_array: std::ptr::null_mut(),
            src_pitch: 0,
            dst_x_in_bytes: 0,
            dst_y: 0,
            dst_memory_type: 0,
            dst_host: std::ptr::null_mut(),
            dst_device: 0,
            dst_array: std::ptr::null_mut(),
            dst_pitch: 0,
            width_in_bytes: 0,
            height: 0,
        }
    }
}

/// PTX 6.0 (`sm_50+`) kernel: interleaves planar 8-bit `U` and `V` planes of a `YUV444P`
/// NVDEC CUDA frame into a 256-byte-aligned `RG8` buffer (`byte 0 = U`, `byte 1 = V`) ready
/// for `cuMemcpy2DAsync_v2` into the CUDA-mapped D3D11 `R8G8_UNORM` slot texture.
/// Vectorized 4 pixels/thread (`ld.global.u32` + `prmt.b32` + `st.global.v2.u32`) with a
/// scalar tail for odd widths or unaligned pitches.
const INTERLEAVE_UV_444_PTX: &CStr = c"\
.version 6.0
.target sm_50
.address_size 64
.visible .entry interleave_uv_444(
    .param .u64 u_ptr,
    .param .u32 u_pitch,
    .param .u64 v_ptr,
    .param .u32 v_pitch,
    .param .u64 dst_ptr,
    .param .u32 dst_pitch,
    .param .u32 width,
    .param .u32 height
) {
    .reg .pred %p<6>;
    .reg .b16 %rs<4>;
    .reg .b32 %r<20>;
    .reg .b64 %rd<10>;
    mov.u32 %r0, %ctaid.x;
    mov.u32 %r1, %ntid.x;
    mov.u32 %r2, %tid.x;
    mad.lo.u32 %r3, %r0, %r1, %r2;
    shl.b32 %r3, %r3, 2;
    mov.u32 %r4, %ctaid.y;
    mov.u32 %r5, %ntid.y;
    mov.u32 %r6, %tid.y;
    mad.lo.u32 %r7, %r4, %r5, %r6;
    ld.param.u32 %r8, [width];
    ld.param.u32 %r9, [height];
    setp.ge.u32 %p0, %r3, %r8;
    setp.ge.u32 %p1, %r7, %r9;
    or.pred %p2, %p0, %p1;
    @%p2 bra DONE;
    ld.param.u64 %rd0, [u_ptr];
    ld.param.u32 %r10, [u_pitch];
    mad.wide.u32 %rd1, %r7, %r10, %rd0;
    cvt.u64.u32 %rd2, %r3;
    add.u64 %rd3, %rd1, %rd2;
    ld.param.u64 %rd4, [v_ptr];
    ld.param.u32 %r11, [v_pitch];
    mad.wide.u32 %rd5, %r7, %r11, %rd4;
    add.u64 %rd6, %rd5, %rd2;
    ld.param.u64 %rd7, [dst_ptr];
    ld.param.u32 %r12, [dst_pitch];
    mad.wide.u32 %rd8, %r7, %r12, %rd7;
    shl.b64 %rd9, %rd2, 1;
    add.u64 %rd8, %rd8, %rd9;
    add.u32 %r13, %r3, 4;
    setp.gt.u32 %p3, %r13, %r8;
    @%p3 bra TAIL;
    or.b32 %r14, %r10, %r11;
    and.b32 %r14, %r14, 3;
    and.b32 %r15, %r12, 7;
    or.b32 %r14, %r14, %r15;
    setp.ne.u32 %p4, %r14, 0;
    @%p4 bra TAIL;
    ld.global.u32 %r15, [%rd3];
    ld.global.u32 %r16, [%rd6];
    prmt.b32 %r17, %r15, %r16, 0x5140;
    prmt.b32 %r18, %r15, %r16, 0x7362;
    st.global.v2.u32 [%rd8], {%r17, %r18};
    bra DONE;
TAIL:
    mov.u32 %r19, 0;
LOOP:
    setp.ge.u32 %p5, %r3, %r8;
    @%p5 bra DONE;
    setp.ge.u32 %p5, %r19, 4;
    @%p5 bra DONE;
    ld.global.u8 %rs0, [%rd3];
    ld.global.u8 %rs1, [%rd6];
    shl.b16 %rs2, %rs1, 8;
    or.b16 %rs3, %rs0, %rs2;
    st.global.u16 [%rd8], %rs3;
    add.u64 %rd3, %rd3, 1;
    add.u64 %rd6, %rd6, 1;
    add.u64 %rd8, %rd8, 2;
    add.u32 %r3, %r3, 1;
    add.u32 %r19, %r19, 1;
    bra LOOP;
DONE:
    ret;
}
";

/// Dynamically loaded `nvcuda.dll` driver entry points (loaded once for the process).
struct NvCudaLib {
    _module: *mut c_void,
    cu_init: unsafe extern "system" fn(c_uint) -> CuResult,
    cu_d3d11_get_device: unsafe extern "system" fn(*mut CuDevice, *mut c_void) -> CuResult,
    cu_ctx_push_current: unsafe extern "system" fn(CuContext) -> CuResult,
    cu_ctx_pop_current: unsafe extern "system" fn(*mut CuContext) -> CuResult,
    cu_mem_alloc: unsafe extern "system" fn(*mut CuDevicePtr, usize) -> CuResult,
    cu_mem_free: unsafe extern "system" fn(CuDevicePtr) -> CuResult,
    cu_memcpy_2d_async: unsafe extern "system" fn(*const CudaMemcpy2D, CuStream) -> CuResult,
    cu_stream_synchronize: unsafe extern "system" fn(CuStream) -> CuResult,
    cu_module_load_data: unsafe extern "system" fn(*mut CuModule, *const c_void) -> CuResult,
    cu_module_get_function:
        unsafe extern "system" fn(*mut CuFunction, CuModule, *const c_char) -> CuResult,
    cu_module_unload: unsafe extern "system" fn(CuModule) -> CuResult,
    cu_launch_kernel: unsafe extern "system" fn(
        CuFunction,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        c_uint,
        CuStream,
        *mut *mut c_void,
        *mut *mut c_void,
    ) -> CuResult,
    cu_graphics_d3d11_register_resource:
        unsafe extern "system" fn(*mut CuGraphicsResource, *mut c_void, c_uint) -> CuResult,
    cu_graphics_resource_set_map_flags:
        Option<unsafe extern "system" fn(CuGraphicsResource, c_uint) -> CuResult>,
    cu_graphics_unregister_resource: unsafe extern "system" fn(CuGraphicsResource) -> CuResult,
    cu_graphics_map_resources:
        unsafe extern "system" fn(c_uint, *mut CuGraphicsResource, CuStream) -> CuResult,
    cu_graphics_unmap_resources:
        unsafe extern "system" fn(c_uint, *mut CuGraphicsResource, CuStream) -> CuResult,
    cu_graphics_subresource_get_mapped_array:
        unsafe extern "system" fn(*mut CuArray, CuGraphicsResource, c_uint, c_uint) -> CuResult,
}

// Safety: function pointers into the process-global nvcuda.dll module.
unsafe impl Send for NvCudaLib {}
unsafe impl Sync for NvCudaLib {}

impl NvCudaLib {
    fn load() -> Result<&'static Self, String> {
        static LIB: OnceLock<Result<NvCudaLib, String>> = OnceLock::new();
        LIB.get_or_init(|| unsafe {
            let module = LoadLibraryExA(
                c"nvcuda.dll".as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if module.is_null() {
                return Err("nvcuda.dll could not be loaded (no NVIDIA driver)".into());
            }
            macro_rules! sym {
                ($name:literal) => {{
                    let ptr = GetProcAddress(module, $name.as_ptr());
                    if ptr.is_null() {
                        FreeLibrary(module);
                        return Err(format!(
                            "nvcuda.dll missing symbol {}",
                            $name.to_string_lossy()
                        ));
                    }
                    std::mem::transmute(ptr)
                }};
            }
            let set_map_flags_ptr = {
                let p = GetProcAddress(module, c"cuGraphicsResourceSetMapFlags_v2".as_ptr());
                if p.is_null() {
                    GetProcAddress(module, c"cuGraphicsResourceSetMapFlags".as_ptr())
                } else {
                    p
                }
            };
            let lib = NvCudaLib {
                _module: module,
                cu_init: sym!(c"cuInit"),
                cu_d3d11_get_device: sym!(c"cuD3D11GetDevice"),
                cu_ctx_push_current: sym!(c"cuCtxPushCurrent_v2"),
                cu_ctx_pop_current: sym!(c"cuCtxPopCurrent_v2"),
                cu_mem_alloc: sym!(c"cuMemAlloc_v2"),
                cu_mem_free: sym!(c"cuMemFree_v2"),
                cu_memcpy_2d_async: sym!(c"cuMemcpy2DAsync_v2"),
                cu_stream_synchronize: sym!(c"cuStreamSynchronize"),
                cu_module_load_data: sym!(c"cuModuleLoadData"),
                cu_module_get_function: sym!(c"cuModuleGetFunction"),
                cu_module_unload: sym!(c"cuModuleUnload"),
                cu_launch_kernel: sym!(c"cuLaunchKernel"),
                cu_graphics_d3d11_register_resource: sym!(c"cuGraphicsD3D11RegisterResource"),
                cu_graphics_resource_set_map_flags: (!set_map_flags_ptr.is_null())
                    .then(|| std::mem::transmute(set_map_flags_ptr)),
                cu_graphics_unregister_resource: sym!(c"cuGraphicsUnregisterResource"),
                cu_graphics_map_resources: sym!(c"cuGraphicsMapResources"),
                cu_graphics_unmap_resources: sym!(c"cuGraphicsUnmapResources"),
                cu_graphics_subresource_get_mapped_array: sym!(
                    c"cuGraphicsSubResourceGetMappedArray"
                ),
            };
            let init = (lib.cu_init)(0);
            if init != CUDA_SUCCESS {
                FreeLibrary(module);
                return Err(format!("cuInit failed (CUDA error {init})"));
            }
            Ok(lib)
        })
        .as_ref()
        .map_err(Clone::clone)
    }
}

/// Fast check for whether `nvcuda.dll` is present and initializes cleanly on this Windows host.
pub(crate) fn is_cuda_available() -> bool {
    NvCudaLib::load().is_ok()
}

fn cu_err(what: &str, code: CuResult) -> DecodeError {
    DecodeError::decoder(format!("NVDEC: {what} failed (CUDA error {code})"))
}

struct UvKernel {
    module: CuModule,
    function: CuFunction,
}

// Safety: CUDA module/function handles bound to `WinCudaDevice::ctx`.
unsafe impl Send for UvKernel {}
unsafe impl Sync for UvKernel {}

/// Process-shared CUDA device context matched to GPUI's D3D11 adapter (`IDXGIAdapter`).
/// Kept alive only while at least one Windows NVDEC decoder is open.
pub(crate) struct WinCudaDevice {
    lib: &'static NvCudaLib,
    hw_device: *mut ff::AVBufferRef,
    ctx: CuContext,
    stream: CuStream,
    /// Owning D3D11 device identity (`None` in standalone adapter tests). Prevents reusing a
    /// TDR-poisoned or wrong-adapter CUDA context across device loss or adapter switches.
    d3d_device: Option<gpui_windows::windows::Win32::Graphics::Direct3D11::ID3D11Device>,
    uv_kernel: Mutex<Option<UvKernel>>,
}

// Safety: every call pushes/pops `ctx` for its own duration; CUDA contexts are thread-agile.
unsafe impl Send for WinCudaDevice {}
unsafe impl Sync for WinCudaDevice {}

impl WinCudaDevice {
    pub fn open_for_adapter(
        adapter: *mut c_void,
        d3d_device: Option<gpui_windows::windows::Win32::Graphics::Direct3D11::ID3D11Device>,
    ) -> DecodeResult<Arc<Self>> {
        let lib = NvCudaLib::load().map_err(DecodeError::decoder)?;
        let mut ordinal: CuDevice = -1;
        // Safety: `adapter` is a live `IDXGIAdapter*` from GPUI's `D3d11Devices`.
        let res = unsafe { (lib.cu_d3d11_get_device)(&mut ordinal, adapter) };
        if res != CUDA_SUCCESS || ordinal < 0 {
            return Err(cu_err("cuD3D11GetDevice (adapter not NVIDIA CUDA?)", res));
        }
        let ordinal_c = CString::new(ordinal.to_string()).unwrap();
        let mut hw_device: *mut ff::AVBufferRef = std::ptr::null_mut();
        // Safety: FFmpeg creates the CUDA device context on the exact GPU GPUI renders on.
        let rc = unsafe {
            ff::av_hwdevice_ctx_create(
                &mut hw_device,
                ff::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
                ordinal_c.as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        if rc < 0 || hw_device.is_null() {
            return Err(DecodeError::decoder(format!(
                "NVDEC: av_hwdevice_ctx_create(CUDA #{ordinal}): {}",
                av_error(rc)
            )));
        }
        // Safety: `hw_device` is a valid `AVHWDeviceContext` whose `hwctx` is `AVCUDADeviceContext`.
        let (ctx, stream) = unsafe {
            let hw = (*hw_device).data.cast::<ff::AVHWDeviceContext>();
            let cuda = (*hw).hwctx.cast::<AvCudaDeviceContext>();
            ((*cuda).cuda_ctx, (*cuda).stream)
        };
        log::info!("video: Windows NVDEC CUDA context opened on device #{ordinal}");
        Ok(Arc::new(Self {
            lib,
            hw_device,
            ctx,
            stream,
            d3d_device,
            uv_kernel: Mutex::new(None),
        }))
    }

    pub fn open(device: &GpuDevice) -> DecodeResult<Arc<Self>> {
        Self::open_for_adapter(
            device.devices.adapter.as_raw(),
            Some(device.device().clone()),
        )
    }

    pub fn matches_device(
        &self,
        d3d: &gpui_windows::windows::Win32::Graphics::Direct3D11::ID3D11Device,
    ) -> bool {
        self.d3d_device.as_ref().is_some_and(|owned| owned == d3d)
    }

    /// Blocks (sleeping via `CU_CTX_SCHED_BLOCKING_SYNC`) until every queued CUDA copy and
    /// PTX kernel on `self.stream` has completed. Must be called *after* releasing
    /// `GpuDevice::lock()` and *before* unmapping the decoded CUVID frame (`unref_frame()`).
    pub fn sync_stream(&self) -> DecodeResult<()> {
        let lib = self.lib;
        unsafe {
            let r = (lib.cu_ctx_push_current)(self.ctx);
            if r != CUDA_SUCCESS {
                return Err(cu_err("cuCtxPushCurrent (sync)", r));
            }
            let sync = (lib.cu_stream_synchronize)(self.stream);
            let mut dummy: CuContext = std::ptr::null_mut();
            let _ = (lib.cu_ctx_pop_current)(&mut dummy);
            if sync != CUDA_SUCCESS {
                return Err(cu_err("cuStreamSynchronize", sync));
            }
        }
        Ok(())
    }

    /// Ensures the embedded PTX 4:4:4 UV-interleave kernel is loaded on `self.ctx`.
    /// Caller must already have pushed `self.ctx`.
    unsafe fn ensure_uv_kernel(&self) -> DecodeResult<CuFunction> {
        let mut guard = self.uv_kernel.lock();
        if let Some(ref k) = *guard {
            return Ok(k.function);
        }
        let mut module: CuModule = std::ptr::null_mut();
        let res =
            unsafe { (self.lib.cu_module_load_data)(&mut module, INTERLEAVE_UV_444_PTX.as_ptr().cast()) };
        if res != CUDA_SUCCESS {
            return Err(cu_err("cuModuleLoadData (interleave_uv_444)", res));
        }
        let mut function: CuFunction = std::ptr::null_mut();
        let res = unsafe {
            (self.lib.cu_module_get_function)(&mut function, module, c"interleave_uv_444".as_ptr())
        };
        if res != CUDA_SUCCESS {
            unsafe { (self.lib.cu_module_unload)(module) };
            return Err(cu_err("cuModuleGetFunction (interleave_uv_444)", res));
        }
        *guard = Some(UvKernel { module, function });
        Ok(function)
    }
}

impl Drop for WinCudaDevice {
    fn drop(&mut self) {
        if let Some(k) = self.uv_kernel.get_mut().take() {
            unsafe {
                let mut dummy: CuContext = std::ptr::null_mut();
                if (self.lib.cu_ctx_push_current)(self.ctx) == CUDA_SUCCESS {
                    let _ = (self.lib.cu_module_unload)(k.module);
                    let _ = (self.lib.cu_ctx_pop_current)(&mut dummy);
                }
            }
        }
        // Safety: our reference.
        unsafe { ff::av_buffer_unref(&mut self.hw_device) };
        log::info!("video: Windows NVDEC CUDA context released");
    }
}

/// A `SlotRing` of D3D11 `R8` + `R8G8` textures registered once with CUDA for zero-copy
/// `cuMemcpy2DAsync` / PTX unpack straight into VRAM.
struct WinCudaSlots {
    // Field order is drop order: registered CUDA resources & scratch are freed in `Drop`
    // while `ring` (D3D11 textures), `cuda` (CUDA context), and `device` (context lock)
    // are still alive.
    resources: Vec<[CuGraphicsResource; 2]>,
    uv_scratch: CuDevicePtr,
    uv_pitch: usize,
    ring: SlotRing,
    cuda: Arc<WinCudaDevice>,
    device: Arc<GpuDevice>,
}

// Safety: CUDA handles used by one decoder thread.
unsafe impl Send for WinCudaSlots {}

impl WinCudaSlots {
    fn new(
        device: &Arc<GpuDevice>,
        cuda: &Arc<WinCudaDevice>,
        width: u32,
        height: u32,
        color: gpui_windows::SurfaceColor,
        chroma_full: bool,
    ) -> DecodeResult<Self> {
        let ring = SlotRing::new(device, width, height, color, false, chroma_full)?;
        let mut slots = Self {
            resources: Vec::with_capacity(ring.len()),
            uv_scratch: 0,
            uv_pitch: 0,
            ring,
            cuda: cuda.clone(),
            device: device.clone(),
        };
        let lib = cuda.lib;
        // Compile the 4:4:4 PTX kernel and allocate pure CUDA scratch memory OUTSIDE
        // `device.lock()` so PTX JIT compilation never stalls GPUI's D3D11 render thread.
        if chroma_full {
            // Safety: `cuda.ctx` is live; pure CUDA operations do not touch D3D11.
            unsafe {
                let res = (lib.cu_ctx_push_current)(cuda.ctx);
                if res != CUDA_SUCCESS {
                    return Err(cu_err("cuCtxPushCurrent", res));
                }
                let prep = (|| -> DecodeResult<()> {
                    let _ = cuda.ensure_uv_kernel()?;
                    let pitch = (width as usize * 2).next_multiple_of(256);
                    let mut ptr: CuDevicePtr = 0;
                    let r = (lib.cu_mem_alloc)(&mut ptr, pitch * height as usize);
                    if r != CUDA_SUCCESS {
                        return Err(cu_err("cuMemAlloc (4:4:4 UV scratch)", r));
                    }
                    slots.uv_scratch = ptr;
                    slots.uv_pitch = pitch;
                    Ok(())
                })();
                let mut dummy: CuContext = std::ptr::null_mut();
                let _ = (lib.cu_ctx_pop_current)(&mut dummy);
                prep?;
            }
        }
        let _held = device.lock();
        // Safety: `cuda.ctx` is live; D3D11 textures live in `slots.ring` for the duration of
        // `slots` and are unregistered in `Drop` before `ring` drops.
        unsafe {
            let res = (lib.cu_ctx_push_current)(cuda.ctx);
            if res != CUDA_SUCCESS {
                return Err(cu_err("cuCtxPushCurrent", res));
            }
            let init = (|| -> DecodeResult<()> {
                for slot in slots.ring.slots() {
                    let SlotTextures::Planes { luma, chroma } = &slot.textures else {
                        return Err(DecodeError::decoder("expected plane slot textures for NVDEC"));
                    };
                    let mut luma_res: CuGraphicsResource = std::ptr::null_mut();
                    let r = (lib.cu_graphics_d3d11_register_resource)(
                        &mut luma_res,
                        luma.as_raw(),
                        CU_GRAPHICS_REGISTER_FLAGS_NONE,
                    );
                    if r != CUDA_SUCCESS {
                        return Err(cu_err("cuGraphicsD3D11RegisterResource (luma)", r));
                    }
                    let mut chroma_res: CuGraphicsResource = std::ptr::null_mut();
                    let r = (lib.cu_graphics_d3d11_register_resource)(
                        &mut chroma_res,
                        chroma.as_raw(),
                        CU_GRAPHICS_REGISTER_FLAGS_NONE,
                    );
                    if r != CUDA_SUCCESS {
                        let _ = (lib.cu_graphics_unregister_resource)(luma_res);
                        return Err(cu_err("cuGraphicsD3D11RegisterResource (chroma)", r));
                    }
                    if let Some(set_flags) = lib.cu_graphics_resource_set_map_flags {
                        let _ = set_flags(luma_res, CU_GRAPHICS_MAP_RESOURCE_FLAGS_WRITE_DISCARD);
                        let _ = set_flags(chroma_res, CU_GRAPHICS_MAP_RESOURCE_FLAGS_WRITE_DISCARD);
                    }
                    slots.resources.push([luma_res, chroma_res]);
                }
                Ok(())
            })();
            let mut dummy: CuContext = std::ptr::null_mut();
            let _ = (lib.cu_ctx_pop_current)(&mut dummy);
            init?;
        }
        Ok(slots)
    }
}

impl Drop for WinCudaSlots {
    fn drop(&mut self) {
        let lib = self.cuda.lib;
        // Wait for any queued work on `cuda.stream` before touching D3D11 interop, then hold
        // the shared D3D11 immediate context lock around `cuGraphicsUnregisterResource` so
        // GPUI's main render thread cannot race D3D11 interop teardown.
        let _ = self.cuda.sync_stream();
        let _held = self.device.lock();
        unsafe {
            let mut dummy: CuContext = std::ptr::null_mut();
            if (lib.cu_ctx_push_current)(self.cuda.ctx) != CUDA_SUCCESS {
                return;
            }
            for pair in &mut self.resources {
                for res in pair.iter_mut() {
                    if !res.is_null() {
                        let _ = (lib.cu_graphics_unregister_resource)(*res);
                        *res = std::ptr::null_mut();
                    }
                }
            }
            if self.uv_scratch != 0 {
                let _ = (lib.cu_mem_free)(self.uv_scratch);
                self.uv_scratch = 0;
            }
            let _ = (lib.cu_ctx_pop_current)(&mut dummy);
        }
    }
}

unsafe extern "C" fn pick_cuda(
    _context: *mut ff::AVCodecContext,
    formats: *const ff::AVPixelFormat,
) -> ff::AVPixelFormat {
    // Safety: FFmpeg's list.
    unsafe { crate::decode::pick_format(formats, ff::AVPixelFormat::AV_PIX_FMT_CUDA) }
}

pub(crate) struct WinNvdecDecoder {
    // Field order is drop order: FFmpeg decoder (cuvid) first, then CUDA-registered slots,
    // then CUDA device context, then GPUI D3D11 device last.
    decoder: FfDecoder,
    slots: Option<WinCudaSlots>,
    surface: Arc<D3d11Surface>,
    cuda: Arc<WinCudaDevice>,
    device: Arc<GpuDevice>,
}

impl WinNvdecDecoder {
    pub fn open(
        device: Arc<GpuDevice>,
        cuda: Arc<WinCudaDevice>,
        codec: Codec,
        description: Option<&[u8]>,
        target: &StreamTarget,
    ) -> DecodeResult<Self> {
        if target.deep() {
            return Err(DecodeError::decoder(
                "10-bit pictures are not handed over by Windows NVDEC yet (software decodes them)",
            ));
        }
        let decoder = FfDecoder::open(
            codec,
            description,
            Some((cuda.hw_device, pick_cuda)),
            1,
            target.reorder(),
        )?;
        Ok(Self {
            decoder,
            slots: None,
            surface: target.surface.clone(),
            cuda,
            device,
        })
    }

    fn hand_over(&mut self, info: &FrameInfo, cx: &FrameCx<'_>) -> DecodeResult<bool> {
        if info.format != ff::AVPixelFormat::AV_PIX_FMT_CUDA as c_int {
            return Err(DecodeError::decoder(format!(
                "the NVDEC decoder returned a software frame (format {})",
                info.format
            )));
        }
        let is_444 = info.sw_format == ff::AVPixelFormat::AV_PIX_FMT_YUV444P as c_int;
        let is_nv12 = info.sw_format == ff::AVPixelFormat::AV_PIX_FMT_NV12 as c_int;
        if !is_444 && !is_nv12 {
            return Err(DecodeError::decoder(format!(
                "NVDEC unsupported picture format {} (only 8-bit 4:2:0 NV12 and 4:4:4 YUV444P)",
                info.sw_format
            )));
        }
        let (width, height) = (info.width, info.height);
        let nv12_chroma_bytes = width.div_ceil(2) * 2;
        let missing = if is_444 {
            info.data[0].is_null()
                || info.data[1].is_null()
                || info.data[2].is_null()
                || info.linesize[0] <= 0
                || info.linesize[1] <= 0
                || info.linesize[2] <= 0
                || (info.linesize[0] as u32) < width
                || (info.linesize[1] as u32) < width
                || (info.linesize[2] as u32) < width
        } else {
            info.data[0].is_null()
                || info.data[1].is_null()
                || info.linesize[0] <= 0
                || info.linesize[1] <= 0
                || (info.linesize[0] as u32) < width
                || (info.linesize[1] as u32) < nv12_chroma_bytes
        };
        if width == 0 || height == 0 || missing {
            return Err(DecodeError::decoder("the NVDEC decoder returned an empty picture"));
        }
        let mut color_info = info.color;
        if is_444 {
            // 4:4:4 chroma is co-sited at every pixel (no 0.25-texel horizontal 4:2:0 offset).
            color_info.chroma_centered = true;
        }
        let color = surface_color(color_info);
        if self
            .slots
            .as_ref()
            .is_none_or(|s| s.ring.size != (width, height) || s.ring.chroma_full != is_444)
        {
            self.slots = None;
            self.slots = Some(WinCudaSlots::new(
                &self.device,
                &self.cuda,
                width,
                height,
                color,
                is_444,
            )?);
            cx.counters.set_size(width, height);
            cx.counters.set_chroma_444(is_444);
        }
        let Some(slots) = self.slots.as_mut() else {
            return Ok(false);
        };
        let Some((index, slot)) = slots.ring.free_indexed(color) else {
            cx.counters
                .no_slot
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Ok(false);
        };
        let mut res_pair = slots.resources[index];
        let uv_scratch = slots.uv_scratch;
        let uv_pitch = slots.uv_pitch;
        let copied = {
            let _held = self.device.lock();
            copy_cuda_frame_to_d3d11(
                &self.cuda,
                info,
                is_444,
                &mut res_pair,
                uv_scratch,
                uv_pitch,
            )
        };
        // Synchronize `cuda.stream` unconditionally *after* releasing `self.device.lock()` (so
        // GPUI's render thread is never stalled) and *before* returning any partial copy error,
        // publishing the slot, or calling `unref_frame()` (`cuvidUnmapVideoFrame64`), guaranteeing
        // the decoded CUVID surface is never unmapped while queued async CUDA work is in flight.
        let synced = self.cuda.sync_stream();
        copied?;
        synced?;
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

    fn decode_inner(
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
}

impl PictureDecoder for WinNvdecDecoder {
    fn backend(&self) -> DecodeBackend {
        DecodeBackend::Nvdec
    }

    fn decode(
        &mut self,
        packet: Packet,
        keyframe: bool,
        pts: i64,
        cx: &FrameCx<'_>,
    ) -> DecodeResult<u32> {
        if self.device.lost() {
            return Err(DecodeError::device_lost(
                "the renderer's GPU device was removed",
            ));
        }
        self.decode_inner(packet, keyframe, pts, cx)
            .map_err(|error| classify(&self.device, error))
    }

    fn flush(&mut self) -> bool {
        self.decoder.flush();
        true
    }
}

/// Copies a decoded `AV_PIX_FMT_CUDA` frame (`NV12` or `YUV444P`) directly into CUDA-mapped
/// D3D11 `R8` + `R8G8` slot textures inside VRAM. Caller holds `device.lock()`.
fn copy_cuda_frame_to_d3d11(
    cuda: &WinCudaDevice,
    info: &FrameInfo,
    is_444: bool,
    resources: &mut [CuGraphicsResource; 2],
    uv_scratch: CuDevicePtr,
    uv_pitch: usize,
) -> DecodeResult<()> {
    let lib = cuda.lib;
    let width = info.width;
    let height = info.height;
    unsafe {
        let r = (lib.cu_ctx_push_current)(cuda.ctx);
        if r != CUDA_SUCCESS {
            return Err(cu_err("cuCtxPushCurrent", r));
        }
        let result = (|| -> DecodeResult<()> {
            let r = (lib.cu_graphics_map_resources)(2, resources.as_mut_ptr(), cuda.stream);
            if r != CUDA_SUCCESS {
                return Err(cu_err("cuGraphicsMapResources", r));
            }
            let copied = (|| -> DecodeResult<()> {
                let mut luma_arr: CuArray = std::ptr::null_mut();
                let mut chroma_arr: CuArray = std::ptr::null_mut();
                let r = (lib.cu_graphics_subresource_get_mapped_array)(
                    &mut luma_arr,
                    resources[0],
                    0,
                    0,
                );
                if r != CUDA_SUCCESS {
                    return Err(cu_err("cuGraphicsSubResourceGetMappedArray (luma)", r));
                }
                let r = (lib.cu_graphics_subresource_get_mapped_array)(
                    &mut chroma_arr,
                    resources[1],
                    0,
                    0,
                );
                if r != CUDA_SUCCESS {
                    return Err(cu_err("cuGraphicsSubResourceGetMappedArray (chroma)", r));
                }

                // Luma copy (identical for NV12 and YUV444P).
                let copy_y = CudaMemcpy2D {
                    src_memory_type: CU_MEMORYTYPE_DEVICE,
                    src_device: info.data[0] as usize as CuDevicePtr,
                    src_pitch: info.linesize[0] as usize,
                    dst_memory_type: CU_MEMORYTYPE_ARRAY,
                    dst_array: luma_arr,
                    width_in_bytes: width as usize,
                    height: height as usize,
                    ..Default::default()
                };
                let r = (lib.cu_memcpy_2d_async)(&copy_y, cuda.stream);
                if r != CUDA_SUCCESS {
                    return Err(cu_err("cuMemcpy2DAsync (Y)", r));
                }

                if is_444 {
                    let kernel = cuda.ensure_uv_kernel()?;
                    let mut u_ptr = info.data[1] as usize as u64;
                    let mut u_pitch = info.linesize[1] as u32;
                    let mut v_ptr = info.data[2] as usize as u64;
                    let mut v_pitch = info.linesize[2] as u32;
                    let mut dst_ptr = uv_scratch;
                    let mut dst_pitch = uv_pitch as u32;
                    let mut w = width;
                    let mut h = height;
                    let mut params: [*mut c_void; 8] = [
                        (&mut u_ptr as *mut u64).cast(),
                        (&mut u_pitch as *mut u32).cast(),
                        (&mut v_ptr as *mut u64).cast(),
                        (&mut v_pitch as *mut u32).cast(),
                        (&mut dst_ptr as *mut u64).cast(),
                        (&mut dst_pitch as *mut u32).cast(),
                        (&mut w as *mut u32).cast(),
                        (&mut h as *mut u32).cast(),
                    ];
                    let r = (lib.cu_launch_kernel)(
                        kernel,
                        width.div_ceil(64),
                        height.div_ceil(16),
                        1,
                        16,
                        16,
                        1,
                        0,
                        cuda.stream,
                        params.as_mut_ptr(),
                        std::ptr::null_mut(),
                    );
                    if r != CUDA_SUCCESS {
                        return Err(cu_err("cuLaunchKernel (interleave_uv_444)", r));
                    }
                    let copy_uv = CudaMemcpy2D {
                        src_memory_type: CU_MEMORYTYPE_DEVICE,
                        src_device: uv_scratch,
                        src_pitch: uv_pitch,
                        dst_memory_type: CU_MEMORYTYPE_ARRAY,
                        dst_array: chroma_arr,
                        width_in_bytes: width as usize * 2,
                        height: height as usize,
                        ..Default::default()
                    };
                    let r = (lib.cu_memcpy_2d_async)(&copy_uv, cuda.stream);
                    if r != CUDA_SUCCESS {
                        return Err(cu_err("cuMemcpy2DAsync (UV 4:4:4)", r));
                    }
                } else {
                    let copy_uv = CudaMemcpy2D {
                        src_memory_type: CU_MEMORYTYPE_DEVICE,
                        src_device: info.data[1] as usize as CuDevicePtr,
                        src_pitch: info.linesize[1] as usize,
                        dst_memory_type: CU_MEMORYTYPE_ARRAY,
                        dst_array: chroma_arr,
                        width_in_bytes: width.div_ceil(2) as usize * 2,
                        height: height.div_ceil(2) as usize,
                        ..Default::default()
                    };
                    let r = (lib.cu_memcpy_2d_async)(&copy_uv, cuda.stream);
                    if r != CUDA_SUCCESS {
                        return Err(cu_err("cuMemcpy2DAsync (UV NV12)", r));
                    }
                }
                Ok(())
            })();
            let unmap = (lib.cu_graphics_unmap_resources)(2, resources.as_mut_ptr(), cuda.stream);
            copied?;
            if unmap != CUDA_SUCCESS {
                return Err(cu_err("cuGraphicsUnmapResources", unmap));
            }
            Ok(())
        })();
        let mut dummy: CuContext = std::ptr::null_mut();
        let _ = (lib.cu_ctx_pop_current)(&mut dummy);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_windows::windows::Win32::Foundation::HMODULE;
    use gpui_windows::windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
    };
    use gpui_windows::windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_FLAG,
        D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
        ID3D11DeviceContext, ID3D11Texture2D,
    };
    use gpui_windows::windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_SAMPLE_DESC,
    };
    use gpui_windows::windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};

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
    fn end_to_end_windows_nvdec_hevc_444_zero_copy_into_d3d11_planes() {
        let levels = [D3D_FEATURE_LEVEL_11_0];
        let mut d3d = None;
        let mut ctx = None;
        let hr = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut d3d),
                None,
                Some(&mut ctx),
            )
        };
        if hr.is_err() {
            eprintln!("skipping Windows NVDEC E2E test: no D3D11 hardware device");
            return;
        }
        let (d3d, ctx) = (d3d.unwrap(), ctx.unwrap());
        let dxgi: IDXGIDevice = d3d.cast().expect("IDXGIDevice");
        let adapter: IDXGIAdapter = unsafe { dxgi.GetAdapter() }.expect("IDXGIAdapter");
        let cuda = match WinCudaDevice::open_for_adapter(adapter.as_raw(), Some(d3d.clone())) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("skipping Windows NVDEC E2E test (not NVIDIA/CUDA): {err}");
                return;
            }
        };

        // Encode a 320x240 8-bit 4:4:4 HEVC keyframe with two crisp color halves.
        let (width, height) = (320u32, 240u32);
        let encoded = unsafe {
            let mut enc = ff::avcodec_find_encoder_by_name(c"hevc_nvenc".as_ptr());
            if enc.is_null() {
                enc = ff::avcodec_find_encoder_by_name(c"libx265".as_ptr());
            }
            if enc.is_null() {
                eprintln!("skipping Windows NVDEC E2E test: no HEVC 4:4:4 encoder available");
                return;
            }
            let ectx = ff::avcodec_alloc_context3(enc);
            (*ectx).width = width as i32;
            (*ectx).height = height as i32;
            (*ectx).pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_YUV444P;
            (*ectx).time_base = ff::AVRational { num: 1, den: 30 };
            (*ectx).gop_size = 30;
            (*ectx).max_b_frames = 0;
            if ff::avcodec_open2(ectx, enc, std::ptr::null_mut()) < 0 {
                ff::avcodec_free_context(&mut (ectx as *mut _));
                eprintln!("skipping Windows NVDEC E2E test: encoder open failed");
                return;
            }
            let frame = ff::av_frame_alloc();
            (*frame).width = width as i32;
            (*frame).height = height as i32;
            (*frame).format = ff::AVPixelFormat::AV_PIX_FMT_YUV444P as i32;
            assert!(ff::av_frame_get_buffer(frame, 0) >= 0);
            for y in 0..height as usize {
                for x in 0..width as usize {
                    let left = x < (width as usize / 2);
                    let (yv, uv, vv) = if left { (180u8, 210u8, 40u8) } else { (110u8, 60u8, 220u8) };
                    *(*frame).data[0].add(y * (*frame).linesize[0] as usize + x) = yv;
                    *(*frame).data[1].add(y * (*frame).linesize[1] as usize + x) = uv;
                    *(*frame).data[2].add(y * (*frame).linesize[2] as usize + x) = vv;
                }
            }
            (*frame).pts = 0;
            let mut pkt = ff::av_packet_alloc();
            let mut bytes = Vec::new();
            assert!(ff::avcodec_send_frame(ectx, frame) >= 0);
            let _ = ff::avcodec_send_frame(ectx, std::ptr::null());
            while ff::avcodec_receive_packet(ectx, pkt) == 0 {
                bytes.extend_from_slice(std::slice::from_raw_parts((*pkt).data, (*pkt).size as usize));
                ff::av_packet_unref(pkt);
                break;
            }
            ff::av_packet_free(&mut pkt);
            ff::av_frame_free(&mut (frame as *mut _));
            ff::avcodec_free_context(&mut (ectx as *mut _));
            bytes
        };
        assert!(!encoded.is_empty());
        assert!(crate::packet::is_hevc_444(&encoded, None));

        // Decode on NVDEC (AV_PIX_FMT_CUDA, sw_format = AV_PIX_FMT_YUV444P).
        let mut dec = FfDecoder::open(
            Codec::Hevc,
            None,
            Some((cuda.hw_device, pick_cuda)),
            1,
            false,
        )
        .expect("open Windows NVDEC HEVC decoder");
        dec.send(Packet::from(encoded), true, 0)
            .expect("send HEVC 4:4:4 packet to NVDEC");
        assert!(dec.receive().expect("receive NVDEC 4:4:4 frame"));
        let info = dec.frame_info();
        assert_eq!(info.format, ff::AVPixelFormat::AV_PIX_FMT_CUDA as i32);
        assert_eq!(info.sw_format, ff::AVPixelFormat::AV_PIX_FMT_YUV444P as i32);
        assert_eq!((info.width, info.height), (width, height));

        // Create D3D11 R8 + R8G8 destination textures, register with CUDA, unpack in VRAM.
        let make_tex = |fmt| {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe { d3d.CreateTexture2D(&desc, None, Some(&mut tex)) }.expect("CreateTexture2D");
            tex.unwrap()
        };
        let luma_tex = make_tex(DXGI_FORMAT_R8_UNORM);
        let chroma_tex = make_tex(DXGI_FORMAT_R8G8_UNORM);

        let mut res_pair = [std::ptr::null_mut(); 2];
        let uv_pitch = (width as usize * 2).next_multiple_of(256);
        let mut uv_scratch: CuDevicePtr = 0;
        unsafe {
            assert_eq!((cuda.lib.cu_ctx_push_current)(cuda.ctx), CUDA_SUCCESS);
            assert_eq!(
                (cuda.lib.cu_mem_alloc)(&mut uv_scratch, uv_pitch * height as usize),
                CUDA_SUCCESS
            );
            assert_eq!(
                (cuda.lib.cu_graphics_d3d11_register_resource)(
                    &mut res_pair[0],
                    luma_tex.as_raw(),
                    CU_GRAPHICS_REGISTER_FLAGS_NONE,
                ),
                CUDA_SUCCESS
            );
            assert_eq!(
                (cuda.lib.cu_graphics_d3d11_register_resource)(
                    &mut res_pair[1],
                    chroma_tex.as_raw(),
                    CU_GRAPHICS_REGISTER_FLAGS_NONE,
                ),
                CUDA_SUCCESS
            );
            let mut dummy = std::ptr::null_mut();
            assert_eq!((cuda.lib.cu_ctx_pop_current)(&mut dummy), CUDA_SUCCESS);
        }

        copy_cuda_frame_to_d3d11(&cuda, &info, true, &mut res_pair, uv_scratch, uv_pitch)
            .expect("zero-copy CUDA 4:4:4 -> D3D11 R8+R8G8");
        cuda.sync_stream().expect("cuStreamSynchronize");

        let got_y = readback(&d3d, &ctx, &luma_tex, DXGI_FORMAT_R8_UNORM, width, height, 1);
        let got_uv = readback(&d3d, &ctx, &chroma_tex, DXGI_FORMAT_R8G8_UNORM, width, height, 2);

        let check = |x: usize, y: usize, ey: u8, eu: u8, ev: u8| {
            let idx = y * width as usize + x;
            let (gy, gu, gv) = (got_y[idx], got_uv[idx * 2], got_uv[idx * 2 + 1]);
            assert!(
                (gy as i32 - ey as i32).abs() <= 16
                    && (gu as i32 - eu as i32).abs() <= 16
                    && (gv as i32 - ev as i32).abs() <= 16,
                "pixel ({x},{y}) got ({gy},{gu},{gv}), expected ~({ey},{eu},{ev})"
            );
        };
        check(64, 120, 180, 210, 40);
        check(256, 120, 110, 60, 220);

        unsafe {
            assert_eq!((cuda.lib.cu_ctx_push_current)(cuda.ctx), CUDA_SUCCESS);
            let _ = (cuda.lib.cu_graphics_unregister_resource)(res_pair[0]);
            let _ = (cuda.lib.cu_graphics_unregister_resource)(res_pair[1]);
            let _ = (cuda.lib.cu_mem_free)(uv_scratch);
            let mut dummy = std::ptr::null_mut();
            let _ = (cuda.lib.cu_ctx_pop_current)(&mut dummy);
        }
        dec.unref_frame();
        drop(dec);
        eprintln!(
            "E2E Windows NVDEC HEVC 4:4:4 zero-copy verified: {}x{} YUV444P -> CUDA PTX -> D3D11 R8+R8G8",
            width, height
        );
    }
}
