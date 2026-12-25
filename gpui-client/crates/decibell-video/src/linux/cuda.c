// The CUDA half of the NVDEC path: FFmpeg's nvdec hwaccel leaves each decoded picture in CUDA device memory;
// this copies it, on the GPU, into Vulkan images of the renderer's device that were imported into CUDA through
// their memory's file descriptor (VK_KHR_external_memory_fd). No picture data reaches the CPU.
//
// Everything is loaded at run time: `cuda_load_functions` (nv-codec-headers' dynlink_loader.h, MIT) dlopens
// libcuda.so.1, so a machine without the NVIDIA driver simply does not offer this decoder (dbv_cuda_open fails
// with a message). FFmpeg loads the same library the same way for its own CUDA device context; libnvcuvid.so.1 is
// loaded by its nvdec hwaccel when the decoder is opened.
// The loader reports a missing library on stderr by default; the caller logs our own message instead.
#define FFNV_LOG_FUNC(logctx, msg, ...) ((void)0)
#define FFNV_DEBUG_LOG_FUNC(logctx, msg, ...) ((void)0)
#include <ffnvcodec/dynlink_loader.h>
#include <libavutil/buffer.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_cuda.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>

#ifndef CUDA_EXTERNAL_MEMORY_DEDICATED
#define CUDA_EXTERNAL_MEMORY_DEDICATED 0x1
#endif

// PTX 6.0 (sm_50+) kernel: interleaves planar 8-bit U and V planes of a YUV444P
// NVDEC CUDA frame into a 256-byte-aligned RG8 buffer (byte 0 = U, byte 1 = V)
// ready for cuMemcpy2DAsync into the imported Vulkan RG8_UNORM slot array.
// Vectorized 4 pixels/thread (ld.global.u32 + prmt.b32 + st.global.v2.u32) with
// a scalar tail for odd widths or unaligned pitches.
static const char kInterleaveUv444Ptx[] =
    ".version 6.0\n"
    ".target sm_50\n"
    ".address_size 64\n"
    ".visible .entry interleave_uv_444(\n"
    "    .param .u64 u_ptr,\n"
    "    .param .u32 u_pitch,\n"
    "    .param .u64 v_ptr,\n"
    "    .param .u32 v_pitch,\n"
    "    .param .u64 dst_ptr,\n"
    "    .param .u32 dst_pitch,\n"
    "    .param .u32 width,\n"
    "    .param .u32 height\n"
    ") {\n"
    "    .reg .pred %p<6>;\n"
    "    .reg .b16 %rs<4>;\n"
    "    .reg .b32 %r<20>;\n"
    "    .reg .b64 %rd<10>;\n"
    "    mov.u32 %r0, %ctaid.x;\n"
    "    mov.u32 %r1, %ntid.x;\n"
    "    mov.u32 %r2, %tid.x;\n"
    "    mad.lo.u32 %r3, %r0, %r1, %r2;\n"
    "    shl.b32 %r3, %r3, 2;\n"
    "    mov.u32 %r4, %ctaid.y;\n"
    "    mov.u32 %r5, %ntid.y;\n"
    "    mov.u32 %r6, %tid.y;\n"
    "    mad.lo.u32 %r7, %r4, %r5, %r6;\n"
    "    ld.param.u32 %r8, [width];\n"
    "    ld.param.u32 %r9, [height];\n"
    "    setp.ge.u32 %p0, %r3, %r8;\n"
    "    setp.ge.u32 %p1, %r7, %r9;\n"
    "    or.pred %p2, %p0, %p1;\n"
    "    @%p2 bra DONE;\n"
    "    ld.param.u64 %rd0, [u_ptr];\n"
    "    ld.param.u32 %r10, [u_pitch];\n"
    "    mad.wide.u32 %rd1, %r7, %r10, %rd0;\n"
    "    cvt.u64.u32 %rd2, %r3;\n"
    "    add.u64 %rd3, %rd1, %rd2;\n"
    "    ld.param.u64 %rd4, [v_ptr];\n"
    "    ld.param.u32 %r11, [v_pitch];\n"
    "    mad.wide.u32 %rd5, %r7, %r11, %rd4;\n"
    "    add.u64 %rd6, %rd5, %rd2;\n"
    "    ld.param.u64 %rd7, [dst_ptr];\n"
    "    ld.param.u32 %r12, [dst_pitch];\n"
    "    mad.wide.u32 %rd8, %r7, %r12, %rd7;\n"
    "    shl.b64 %rd9, %rd2, 1;\n"
    "    add.u64 %rd8, %rd8, %rd9;\n"
    "    add.u32 %r13, %r3, 4;\n"
    "    setp.gt.u32 %p3, %r13, %r8;\n"
    "    @%p3 bra TAIL;\n"
    "    or.b32 %r14, %r10, %r11;\n"
    "    and.b32 %r14, %r14, 3;\n"
    "    and.b32 %r15, %r12, 7;\n"
    "    or.b32 %r14, %r14, %r15;\n"
    "    setp.ne.u32 %p4, %r14, 0;\n"
    "    @%p4 bra TAIL;\n"
    "    ld.global.u32 %r15, [%rd3];\n"
    "    ld.global.u32 %r16, [%rd6];\n"
    "    prmt.b32 %r17, %r15, %r16, 0x5140;\n"
    "    prmt.b32 %r18, %r15, %r16, 0x7362;\n"
    "    st.global.v2.u32 [%rd8], {%r17, %r18};\n"
    "    bra DONE;\n"
    "TAIL:\n"
    "    mov.u32 %r19, 0;\n"
    "LOOP:\n"
    "    setp.ge.u32 %p5, %r3, %r8;\n"
    "    @%p5 bra DONE;\n"
    "    setp.ge.u32 %p5, %r19, 4;\n"
    "    @%p5 bra DONE;\n"
    "    ld.global.u8 %rs0, [%rd3];\n"
    "    ld.global.u8 %rs1, [%rd6];\n"
    "    shl.b16 %rs2, %rs1, 8;\n"
    "    or.b16 %rs3, %rs0, %rs2;\n"
    "    st.global.u16 [%rd8], %rs3;\n"
    "    add.u64 %rd3, %rd3, 1;\n"
    "    add.u64 %rd6, %rd6, 1;\n"
    "    add.u64 %rd8, %rd8, 2;\n"
    "    add.u32 %r3, %r3, 1;\n"
    "    add.u32 %r19, %r19, 1;\n"
    "    bra LOOP;\n"
    "DONE:\n"
    "    ret;\n"
    "}\n";

typedef struct DbvCuda {
    CudaFunctions *cu;      // our own table of the library's entry points (FFmpeg's is private to it)
    AVBufferRef *device;    // FFmpeg's CUDA device context: owns the CUDA context the decoder runs in
    CUcontext ctx;
    CUstream stream;
    pthread_mutex_t uv_lock;
    CUmodule uv_module;
    CUfunction uv_kernel;
} DbvCuda;

typedef struct DbvCudaPlane {
    CUexternalMemory memory;
    CUmipmappedArray mipmap;
    CUarray array;
} DbvCudaPlane;

typedef struct DbvCudaUvScratch {
    CUdeviceptr ptr;
    size_t pitch;
} DbvCudaUvScratch;

// CUDA's result codes that explain a failure here (cuda.h; nv-codec-headers declares only a few of them).
static const char *cu_name(CUresult result)
{
    switch ((int)result) {
    case 0: return "success";
    case 1: return "invalid value";
    case 2: return "out of memory";
    case 3: return "not initialized";
    case 100: return "no CUDA device";
    case 101: return "invalid device";
    case 201: return "invalid context";
    case 304: return "the operating system refused the call";
    case 400: return "invalid handle";
    case 801: return "not supported";
    case 999: return "unknown error";
    default: return "error";
    }
}

static int fail(char *err, int err_len, const char *what, CUresult result)
{
    snprintf(err, (size_t)err_len, "%s: CUDA %s (%d)", what, cu_name(result), (int)result);
    return -1;
}

// The CUDA device context on the GPU whose Vulkan deviceUUID is `uuid` (VkPhysicalDeviceIDProperties): the
// device the renderer draws with. NULL with a message in `err` when CUDA is not installed, the GPU is not a CUDA
// device, or the driver lacks the external-memory entry points (older than 2019's 418 series).
DbvCuda *dbv_cuda_open(const uint8_t uuid[16], char *err, int err_len)
{
    CudaFunctions *cu = NULL;
    if (cuda_load_functions(&cu, NULL) < 0 || !cu) {
        snprintf(err, (size_t)err_len, "the CUDA library (libcuda.so.1) could not be loaded");
        return NULL;
    }
    if (!cu->cuImportExternalMemory || !cu->cuExternalMemoryGetMappedMipmappedArray ||
        !cu->cuMipmappedArrayGetLevel || !cu->cuDestroyExternalMemory || !cu->cuMipmappedArrayDestroy) {
        snprintf(err, (size_t)err_len, "this CUDA library has no external memory support");
        cuda_free_functions(&cu);
        return NULL;
    }
    CUresult result = cu->cuInit(0);
    int count = 0, index = -1;
    if (result == CUDA_SUCCESS)
        result = cu->cuDeviceGetCount(&count);
    if (result != CUDA_SUCCESS) {
        fail(err, err_len, "cuInit", result);
        cuda_free_functions(&cu);
        return NULL;
    }
    for (int i = 0; i < count && index < 0; ++i) {
        CUdevice device;
        CUuuid id;
        if (cu->cuDeviceGet(&device, i) != CUDA_SUCCESS)
            continue;
        // The Vulkan deviceUUID of an NVIDIA GPU is its CUDA UUID (what cuDeviceGetUuid returns; the _v2
        // variant differs only for MIG instances).
        tcuDeviceGetUuid *get = cu->cuDeviceGetUuid ? cu->cuDeviceGetUuid : cu->cuDeviceGetUuid_v2;
        if (get && get(&id, device) == CUDA_SUCCESS && !memcmp(id.bytes, uuid, 16))
            index = i;
    }
    if (index < 0) {
        snprintf(err, (size_t)err_len, "none of the %d CUDA devices is the GPU the window is drawn with", count);
        cuda_free_functions(&cu);
        return NULL;
    }
    char name[16];
    snprintf(name, sizeof name, "%d", index);
    AVBufferRef *device = NULL;
    // FFmpeg creates the context with CU_CTX_SCHED_BLOCKING_SYNC: a thread waiting for the GPU sleeps.
    int ret = av_hwdevice_ctx_create(&device, AV_HWDEVICE_TYPE_CUDA, name, NULL, 0);
    if (ret < 0) {
        char message[128];
        av_strerror(ret, message, sizeof message);
        snprintf(err, (size_t)err_len, "creating the CUDA device context: %s", message);
        cuda_free_functions(&cu);
        return NULL;
    }
    DbvCuda *cuda = av_mallocz(sizeof *cuda);
    if (!cuda) {
        av_buffer_unref(&device);
        cuda_free_functions(&cu);
        snprintf(err, (size_t)err_len, "out of memory");
        return NULL;
    }
    AVCUDADeviceContext *hwctx = ((AVHWDeviceContext *)device->data)->hwctx;
    cuda->cu = cu;
    cuda->device = device;
    cuda->ctx = hwctx->cuda_ctx;
    cuda->stream = hwctx->stream;
    pthread_mutex_init(&cuda->uv_lock, NULL);
    return cuda;
}

void dbv_cuda_close(DbvCuda *cuda)
{
    if (!cuda)
        return;
    if (cuda->uv_module && cuda->cu && cuda->cu->cuModuleUnload) {
        CUcontext dummy;
        if (cuda->cu->cuCtxPushCurrent(cuda->ctx) == CUDA_SUCCESS) {
            cuda->cu->cuModuleUnload(cuda->uv_module);
            cuda->cu->cuCtxPopCurrent(&dummy);
        }
        cuda->uv_module = NULL;
        cuda->uv_kernel = NULL;
    }
    pthread_mutex_destroy(&cuda->uv_lock);
    av_buffer_unref(&cuda->device);
    cuda_free_functions(&cuda->cu);
    av_free(cuda);
}

// A new reference to FFmpeg's device context, for AVCodecContext.hw_device_ctx (the caller unrefs it).
AVBufferRef *dbv_cuda_device(DbvCuda *cuda) { return av_buffer_ref(cuda->device); }

int dbv_cuda_has_semaphores(DbvCuda *cuda)
{
    return cuda->cu->cuImportExternalSemaphore && cuda->cu->cuSignalExternalSemaphoresAsync &&
           cuda->cu->cuDestroyExternalSemaphore;
}

// Imports the memory behind one plane image (an R8 or R8G8 VkImage with a dedicated allocation of `size` bytes,
// exported as an opaque fd) and maps it as a CUDA array of `width` x `height` texels of `channels` bytes. On
// success CUDA owns `fd`; on failure the caller still does.
int dbv_cuda_import_plane(DbvCuda *cuda, int fd, uint64_t size, int width, int height, int channels,
                          DbvCudaPlane *out, char *err, int err_len)
{
    CudaFunctions *cu = cuda->cu;
    CUcontext dummy;
    memset(out, 0, sizeof *out);
    CUresult result = cu->cuCtxPushCurrent(cuda->ctx);
    if (result != CUDA_SUCCESS)
        return fail(err, err_len, "cuCtxPushCurrent", result);
    CUDA_EXTERNAL_MEMORY_HANDLE_DESC memory = {
        .type = CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD,
        .handle.fd = fd,
        .size = size,
        .flags = CUDA_EXTERNAL_MEMORY_DEDICATED,
    };
    result = cu->cuImportExternalMemory(&out->memory, &memory);
    if (result != CUDA_SUCCESS) {
        cu->cuCtxPopCurrent(&dummy);
        return fail(err, err_len, "cuImportExternalMemory", result);
    }
    CUDA_EXTERNAL_MEMORY_MIPMAPPED_ARRAY_DESC array = {
        .offset = 0,
        .arrayDesc = { .Width = (size_t)width, .Height = (size_t)height, .Depth = 0,
                       .Format = CU_AD_FORMAT_UNSIGNED_INT8, .NumChannels = (unsigned)channels, .Flags = 0 },
        .numLevels = 1,
    };
    result = cu->cuExternalMemoryGetMappedMipmappedArray(&out->mipmap, out->memory, &array);
    const char *what = "cuExternalMemoryGetMappedMipmappedArray";
    if (result == CUDA_SUCCESS) {
        result = cu->cuMipmappedArrayGetLevel(&out->array, out->mipmap, 0);
        what = "cuMipmappedArrayGetLevel";
    }
    if (result != CUDA_SUCCESS) {
        // The fd went to CUDA with the import: destroying the import releases it.
        if (out->mipmap)
            cu->cuMipmappedArrayDestroy(out->mipmap);
        cu->cuDestroyExternalMemory(out->memory);
        memset(out, 0, sizeof *out);
        cu->cuCtxPopCurrent(&dummy);
        fail(err, err_len, what, result);
        return -2;      // the fd is gone
    }
    cu->cuCtxPopCurrent(&dummy);
    return 0;
}

void dbv_cuda_free_plane(DbvCuda *cuda, DbvCudaPlane *plane)
{
    CudaFunctions *cu = cuda->cu;
    CUcontext dummy;
    if (!plane->memory || cu->cuCtxPushCurrent(cuda->ctx) != CUDA_SUCCESS)
        return;
    if (plane->mipmap)
        cu->cuMipmappedArrayDestroy(plane->mipmap);
    cu->cuDestroyExternalMemory(plane->memory);
    cu->cuCtxPopCurrent(&dummy);
    memset(plane, 0, sizeof *plane);
}

// Imports a binary Vulkan semaphore (exported as an opaque fd). On success CUDA owns `fd`.
int dbv_cuda_import_semaphore(DbvCuda *cuda, int fd, CUexternalSemaphore *out, char *err, int err_len)
{
    CudaFunctions *cu = cuda->cu;
    CUcontext dummy;
    CUresult result = cu->cuCtxPushCurrent(cuda->ctx);
    if (result != CUDA_SUCCESS)
        return fail(err, err_len, "cuCtxPushCurrent", result);
    CUDA_EXTERNAL_SEMAPHORE_HANDLE_DESC desc = {
        .type = CU_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD,
        .handle.fd = fd,
    };
    result = cu->cuImportExternalSemaphore(out, &desc);
    cu->cuCtxPopCurrent(&dummy);
    return result == CUDA_SUCCESS ? 0 : fail(err, err_len, "cuImportExternalSemaphore", result);
}

void dbv_cuda_free_semaphore(DbvCuda *cuda, CUexternalSemaphore semaphore)
{
    CudaFunctions *cu = cuda->cu;
    CUcontext dummy;
    if (!semaphore || cu->cuCtxPushCurrent(cuda->ctx) != CUDA_SUCCESS)
        return;
    cu->cuDestroyExternalSemaphore(semaphore);
    cu->cuCtxPopCurrent(&dummy);
}

// Copies the picture of an NV12 AV_PIX_FMT_CUDA frame (`width` x `height`; the frame's planes are pitch-linear
// device memory, data[0] luma and data[1] interleaved chroma) into the two plane arrays, device to device.
// With `semaphore`: the copies and then the semaphore's signal are queued on the context's stream and this
// returns at once; the Vulkan side waits on the semaphore, so the GPU orders "copy, then anything that samples
// the image". Without (a CUDA library that cannot import semaphores): waits here until the copies have run.
void dbv_cuda_sync(DbvCuda *cuda)
{
    if (!cuda)
        return;
    CudaFunctions *cu = cuda->cu;
    CUcontext dummy;
    if (cu->cuCtxPushCurrent(cuda->ctx) != CUDA_SUCCESS)
        return;
    cu->cuStreamSynchronize(cuda->stream);
    cu->cuCtxPopCurrent(&dummy);
}

int dbv_cuda_copy(DbvCuda *cuda, const AVFrame *frame, int width, int height, const DbvCudaPlane *luma,
                  const DbvCudaPlane *chroma, CUexternalSemaphore semaphore, char *err, int err_len)
{
    CudaFunctions *cu = cuda->cu;
    CUcontext dummy;
    CUresult result = cu->cuCtxPushCurrent(cuda->ctx);
    if (result != CUDA_SUCCESS)
        return fail(err, err_len, "cuCtxPushCurrent", result);
    const char *what = "cuMemcpy2DAsync";
    int queued = 0;
    for (int plane = 0; plane < 2 && result == CUDA_SUCCESS; ++plane) {
        CUDA_MEMCPY2D copy = {
            .srcMemoryType = CU_MEMORYTYPE_DEVICE,
            .srcDevice = (CUdeviceptr)frame->data[plane],
            .srcPitch = (size_t)frame->linesize[plane],
            .dstMemoryType = CU_MEMORYTYPE_ARRAY,
            .dstArray = plane ? chroma->array : luma->array,
            // Chroma: (width + 1) / 2 pairs of two bytes.
            .WidthInBytes = plane ? (size_t)((width + 1) / 2) * 2 : (size_t)width,
            .Height = plane ? (size_t)((height + 1) / 2) : (size_t)height,
        };
        result = cu->cuMemcpy2DAsync(&copy, cuda->stream);
        if (result == CUDA_SUCCESS)
            queued = 1;
    }
    if (result == CUDA_SUCCESS) {
        if (semaphore) {
            CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS params = { 0 };
            what = "cuSignalExternalSemaphoresAsync";
            result = cu->cuSignalExternalSemaphoresAsync(&semaphore, &params, 1, cuda->stream);
        } else {
            what = "cuStreamSynchronize";
            result = cu->cuStreamSynchronize(cuda->stream);
            if (result == CUDA_SUCCESS)
                queued = 0;
        }
    }
    if (result != CUDA_SUCCESS && queued)
        cu->cuStreamSynchronize(cuda->stream);
    cu->cuCtxPopCurrent(&dummy);
    return result == CUDA_SUCCESS ? 0 : fail(err, err_len, what, result);
}

// Lazily loads the embedded PTX UV-interleave kernel on `cuda->ctx` (caller already pushed ctx).
static int ensure_uv_kernel_locked(DbvCuda *cuda, char *err, int err_len)
{
    CudaFunctions *cu = cuda->cu;
    if (cuda->uv_kernel)
        return 0;
    if (!cu->cuModuleLoadData || !cu->cuModuleGetFunction || !cu->cuLaunchKernel ||
        !cu->cuMemAlloc || !cu->cuMemFree) {
        snprintf(err, (size_t)err_len, "this CUDA library lacks module/kernel entry points for 4:4:4 unpack");
        return -1;
    }
    CUmodule mod = NULL;
    CUfunction fn = NULL;
    CUresult result = cu->cuModuleLoadData(&mod, kInterleaveUv444Ptx);
    if (result != CUDA_SUCCESS)
        return fail(err, err_len, "cuModuleLoadData (4:4:4 UV interleave)", result);
    result = cu->cuModuleGetFunction(&fn, mod, "interleave_uv_444");
    if (result != CUDA_SUCCESS) {
        if (cu->cuModuleUnload)
            cu->cuModuleUnload(mod);
        return fail(err, err_len, "cuModuleGetFunction (interleave_uv_444)", result);
    }
    cuda->uv_module = mod;
    cuda->uv_kernel = fn;
    return 0;
}

int dbv_cuda_alloc_uv_scratch(DbvCuda *cuda, int width, int height, DbvCudaUvScratch *out,
                              char *err, int err_len)
{
    CudaFunctions *cu = cuda->cu;
    CUcontext dummy;
    memset(out, 0, sizeof *out);
    if (!cu->cuMemAlloc || !cu->cuMemFree) {
        snprintf(err, (size_t)err_len, "this CUDA library lacks cuMemAlloc for 4:4:4 unpack");
        return -1;
    }
    CUresult result = cu->cuCtxPushCurrent(cuda->ctx);
    if (result != CUDA_SUCCESS)
        return fail(err, err_len, "cuCtxPushCurrent", result);
    pthread_mutex_lock(&cuda->uv_lock);
    int kret = ensure_uv_kernel_locked(cuda, err, err_len);
    pthread_mutex_unlock(&cuda->uv_lock);
    if (kret != 0) {
        cu->cuCtxPopCurrent(&dummy);
        return kret;
    }
    size_t pitch = ((size_t)width * 2u + 255u) & ~(size_t)255u;
    size_t bytes = pitch * (size_t)height;
    result = cu->cuMemAlloc(&out->ptr, bytes);
    cu->cuCtxPopCurrent(&dummy);
    if (result != CUDA_SUCCESS)
        return fail(err, err_len, "cuMemAlloc (4:4:4 UV scratch)", result);
    out->pitch = pitch;
    return 0;
}

void dbv_cuda_free_uv_scratch(DbvCuda *cuda, DbvCudaUvScratch *scratch)
{
    CudaFunctions *cu = cuda->cu;
    CUcontext dummy;
    if (!scratch->ptr || !cu->cuMemFree || cu->cuCtxPushCurrent(cuda->ctx) != CUDA_SUCCESS)
        return;
    cu->cuMemFree(scratch->ptr);
    cu->cuCtxPopCurrent(&dummy);
    memset(scratch, 0, sizeof *scratch);
}

// Copies a YUV444P AV_PIX_FMT_CUDA frame (`width` x `height`, three pitch-linear planes Y, U, V)
// into full-resolution R8 (`luma`) and RG8 (`chroma`) CUDA-imported Vulkan arrays:
//   1. cuMemcpy2DAsync: Y -> luma->array
//   2. interleave_uv_444 PTX kernel: U + V -> per-stream uv_scratch (RG8 pitch-linear)
//   3. cuMemcpy2DAsync: uv_scratch -> chroma->array
//   4. signal external Vulkan semaphore (or cuStreamSynchronize fallback).
int dbv_cuda_copy_444(DbvCuda *cuda, const AVFrame *frame, int width, int height,
                      const DbvCudaPlane *luma, const DbvCudaPlane *chroma,
                      const DbvCudaUvScratch *scratch, CUexternalSemaphore semaphore,
                      char *err, int err_len)
{
    CudaFunctions *cu = cuda->cu;
    CUcontext dummy;
    CUresult result = cu->cuCtxPushCurrent(cuda->ctx);
    if (result != CUDA_SUCCESS)
        return fail(err, err_len, "cuCtxPushCurrent", result);
    const char *what = "cuMemcpy2DAsync (Y 4:4:4)";
    int queued = 0;
    CUDA_MEMCPY2D copy_y = {
        .srcMemoryType = CU_MEMORYTYPE_DEVICE,
        .srcDevice = (CUdeviceptr)frame->data[0],
        .srcPitch = (size_t)frame->linesize[0],
        .dstMemoryType = CU_MEMORYTYPE_ARRAY,
        .dstArray = luma->array,
        .WidthInBytes = (size_t)width,
        .Height = (size_t)height,
    };
    result = cu->cuMemcpy2DAsync(&copy_y, cuda->stream);
    if (result == CUDA_SUCCESS) {
        queued = 1;
        uint64_t u_ptr = (uint64_t)(CUdeviceptr)frame->data[1];
        uint32_t u_pitch = (uint32_t)frame->linesize[1];
        uint64_t v_ptr = (uint64_t)(CUdeviceptr)frame->data[2];
        uint32_t v_pitch = (uint32_t)frame->linesize[2];
        uint64_t dst_ptr = (uint64_t)scratch->ptr;
        uint32_t dst_pitch = (uint32_t)scratch->pitch;
        uint32_t w = (uint32_t)width;
        uint32_t h = (uint32_t)height;
        void *params[] = {
            &u_ptr, &u_pitch, &v_ptr, &v_pitch, &dst_ptr, &dst_pitch, &w, &h
        };
        what = "cuLaunchKernel (interleave_uv_444)";
        result = cu->cuLaunchKernel(
            cuda->uv_kernel,
            (w + 63u) / 64u,
            (h + 15u) / 16u,
            1u,
            16u,
            16u,
            1u,
            0u,
            cuda->stream,
            params,
            NULL);
    }
    if (result == CUDA_SUCCESS) {
        what = "cuMemcpy2DAsync (UV 4:4:4)";
        CUDA_MEMCPY2D copy_uv = {
            .srcMemoryType = CU_MEMORYTYPE_DEVICE,
            .srcDevice = scratch->ptr,
            .srcPitch = scratch->pitch,
            .dstMemoryType = CU_MEMORYTYPE_ARRAY,
            .dstArray = chroma->array,
            .WidthInBytes = (size_t)width * 2u,
            .Height = (size_t)height,
        };
        result = cu->cuMemcpy2DAsync(&copy_uv, cuda->stream);
    }
    if (result == CUDA_SUCCESS) {
        if (semaphore) {
            CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS params = { 0 };
            what = "cuSignalExternalSemaphoresAsync";
            result = cu->cuSignalExternalSemaphoresAsync(&semaphore, &params, 1, cuda->stream);
        } else {
            what = "cuStreamSynchronize";
            result = cu->cuStreamSynchronize(cuda->stream);
            if (result == CUDA_SUCCESS)
                queued = 0;
        }
    }
    if (result != CUDA_SUCCESS && queued)
        cu->cuStreamSynchronize(cuda->stream);
    cu->cuCtxPopCurrent(&dummy);
    return result == CUDA_SUCCESS ? 0 : fail(err, err_len, what, result);
}
