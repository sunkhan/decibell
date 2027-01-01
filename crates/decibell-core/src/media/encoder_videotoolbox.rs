//! Apple Silicon VideoToolbox hardware video encoder (`VTCompressionSession`)
//! and media-engine pixel transfer (`VTPixelTransferSession`).
//!
//! Feeds `IOSurface`-backed `CVPixelBuffer`s directly from ScreenCaptureKit into
//! `VTCompressionSessionEncodeFrame` with zero CPU copies, zero staging buffers,
//! low-latency rate control (`EnableLowLatencyRateControl = true`), real-time
//! scheduling (`RealTime = true`), no B-frames (`AllowFrameReordering = false`),
//! and glitch-free live AIMD bitrate updates via `VTSessionSetProperty`.

#![cfg(target_os = "macos")]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use super::caps::CodecKind;

// ── CoreFoundation / CoreVideo / CoreMedia / VideoToolbox C FFI ──────────────

pub type CFTypeRef = *const c_void;
pub type CFStringRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CFMutableDictionaryRef = *mut c_void;
pub type CFArrayRef = *const c_void;
pub type CFBooleanRef = *const c_void;
pub type CFNumberRef = *const c_void;
pub type CVPixelBufferRef = *mut c_void;
pub type CMSampleBufferRef = *mut c_void;
pub type CMFormatDescriptionRef = *const c_void;
pub type CMBlockBufferRef = *mut c_void;
pub type VTCompressionSessionRef = *mut c_void;
pub type VTPixelTransferSessionRef = *mut c_void;

pub const K_CV_PIXEL_FORMAT_420_NV12_VIDEO: u32 = u32::from_be_bytes(*b"420v");
pub const K_CV_PIXEL_FORMAT_420_NV12_FULL: u32 = u32::from_be_bytes(*b"420f");
pub const K_CV_PIXEL_FORMAT_32_BGRA: u32 = u32::from_be_bytes(*b"BGRA");

const K_CM_VIDEO_CODEC_H264: u32 = u32::from_be_bytes(*b"avc1");
const K_CM_VIDEO_CODEC_HEVC: u32 = u32::from_be_bytes(*b"hvc1");

const K_CF_NUMBER_SINT32: i32 = 3;
const K_CF_NUMBER_SINT64: i32 = 4;
const K_CF_NUMBER_FLOAT64: i32 = 6;
const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CMTime {
    pub value: i64,
    pub timescale: i32,
    pub flags: u32,
    pub epoch: i64,
}

impl CMTime {
    pub const fn new(value: i64, timescale: i32) -> Self {
        Self {
            value,
            timescale,
            flags: 1, // kCMTimeFlags_Valid
            epoch: 0,
        }
    }

    pub const INVALID: Self = Self {
        value: 0,
        timescale: 0,
        flags: 0,
        epoch: 0,
    };

    pub const INDEFINITE: Self = Self {
        value: 0,
        timescale: 0,
        flags: 1 | 4, // Valid | Indefinite
        epoch: 0,
    };
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CFBooleanRef;
    static kCFBooleanFalse: CFBooleanRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCFTypeArrayCallBacks: c_void;

    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFDictionaryCreateMutable(
        allocator: CFTypeRef,
        capacity: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFMutableDictionaryRef;
    fn CFDictionarySetValue(dict: CFMutableDictionaryRef, key: *const c_void, value: *const c_void);
    fn CFDictionaryGetValue(dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFNumberCreate(allocator: CFTypeRef, the_type: i32, value_ptr: *const c_void) -> CFNumberRef;
    fn CFArrayCreate(
        allocator: CFTypeRef,
        values: *const *const c_void,
        num_values: isize,
        callbacks: *const c_void,
    ) -> CFArrayRef;
    fn CFArrayGetCount(array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, idx: isize) -> *const c_void;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
    static kCVImageBufferColorPrimaries_ITU_R_709_2: CFStringRef;
    static kCVImageBufferTransferFunction_ITU_R_709_2: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_709_2: CFStringRef;

    fn CVPixelBufferCreate(
        allocator: CFTypeRef,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> i32;
    fn CVPixelBufferGetWidth(pb: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pb: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetPixelFormatType(pb: CVPixelBufferRef) -> u32;
    fn CVPixelBufferLockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pb: CVPixelBufferRef) -> *mut u8;
    fn CVPixelBufferGetBytesPerRow(pb: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(pb: CVPixelBufferRef, plane: usize) -> *mut u8;
    fn CVPixelBufferGetBytesPerRowOfPlane(pb: CVPixelBufferRef, plane: usize) -> usize;
    fn CVPixelBufferGetHeightOfPlane(pb: CVPixelBufferRef, plane: usize) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    static kCMSampleAttachmentKey_NotSync: CFStringRef;

    fn CMSampleBufferGetFormatDescription(sb: CMSampleBufferRef) -> CMFormatDescriptionRef;
    fn CMSampleBufferGetDataBuffer(sb: CMSampleBufferRef) -> CMBlockBufferRef;
    fn CMSampleBufferGetSampleAttachmentsArray(
        sb: CMSampleBufferRef,
        create_if_necessary: u8,
    ) -> CFArrayRef;
    fn CMSampleBufferGetPresentationTimeStamp(sb: CMSampleBufferRef) -> CMTime;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> i32;
    fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> i32;
    fn CMBlockBufferGetDataLength(buf: CMBlockBufferRef) -> usize;
    fn CMBlockBufferIsRangeContiguous(buf: CMBlockBufferRef, offset: usize, length: usize) -> u8;
    fn CMBlockBufferGetDataPointer(
        buf: CMBlockBufferRef,
        offset: usize,
        length_at_offset_out: *mut usize,
        total_length_out: *mut usize,
        data_pointer_out: *mut *mut u8,
    ) -> i32;
    fn CMBlockBufferCopyDataBytes(
        buf: CMBlockBufferRef,
        offset: usize,
        length: usize,
        destination: *mut c_void,
    ) -> i32;
}

type VTCompressionOutputCallback = unsafe extern "C" fn(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: i32,
    info_flags: u32,
    sample_buffer: CMSampleBufferRef,
);

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: CFStringRef;
    static kVTVideoEncoderSpecification_EnableLowLatencyRateControl: CFStringRef;
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_DataRateLimits: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTProfileLevel_H264_High_AutoLevel: CFStringRef;
    static kVTProfileLevel_HEVC_Main_AutoLevel: CFStringRef;
    static kVTCompressionPropertyKey_H264EntropyMode: CFStringRef;
    static kVTH264EntropyMode_CABAC: CFStringRef;
    static kVTCompressionPropertyKey_ColorPrimaries: CFStringRef;
    static kVTCompressionPropertyKey_TransferFunction: CFStringRef;
    static kVTCompressionPropertyKey_YCbCrMatrix: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;
    static kVTPixelTransferPropertyKey_ScalingMode: CFStringRef;
    static kVTScalingMode_Letterbox: CFStringRef;
    static kVTPixelTransferPropertyKey_RealTime: CFStringRef;

    fn VTCompressionSessionCreate(
        allocator: CFTypeRef,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: CFDictionaryRef,
        source_image_buffer_attributes: CFDictionaryRef,
        compressed_data_allocator: CFTypeRef,
        output_callback: VTCompressionOutputCallback,
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut VTCompressionSessionRef,
    ) -> i32;
    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> i32;
    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        image_buffer: CVPixelBufferRef,
        presentation_time_stamp: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        source_frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> i32;
    fn VTCompressionSessionCompleteFrames(
        session: VTCompressionSessionRef,
        complete_until_pts: CMTime,
    ) -> i32;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
    fn VTSessionSetProperty(
        session: *mut c_void,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> i32;

    fn VTPixelTransferSessionCreate(
        allocator: CFTypeRef,
        pixel_transfer_session_out: *mut VTPixelTransferSessionRef,
    ) -> i32;
    fn VTPixelTransferSessionTransferImage(
        session: VTPixelTransferSessionRef,
        source_buffer: CVPixelBufferRef,
        destination_buffer: CVPixelBufferRef,
    ) -> i32;
    fn VTPixelTransferSessionInvalidate(session: VTPixelTransferSessionRef);
}

// ── RAII CoreFoundation & CoreVideo helpers ──────────────────────────────────

struct OwnedCf(CFTypeRef);

impl Drop for OwnedCf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

fn cf_dict_new() -> CFMutableDictionaryRef {
    unsafe {
        CFDictionaryCreateMutable(
            ptr::null(),
            0,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }
}

fn cf_num_i32(v: i32) -> OwnedCf {
    OwnedCf(unsafe { CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32, (&v as *const i32).cast()) })
}

fn cf_num_i64(v: i64) -> OwnedCf {
    OwnedCf(unsafe { CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT64, (&v as *const i64).cast()) })
}

fn cf_num_f64(v: f64) -> OwnedCf {
    OwnedCf(unsafe { CFNumberCreate(ptr::null(), K_CF_NUMBER_FLOAT64, (&v as *const f64).cast()) })
}

/// Panic-safe RAII guard that unlocks a `CVPixelBuffer` on drop.
struct PixelBufferLockGuard {
    raw: CVPixelBufferRef,
    flags: u64,
}

impl Drop for PixelBufferLockGuard {
    fn drop(&mut self) {
        unsafe {
            CVPixelBufferUnlockBaseAddress(self.raw, self.flags);
        }
    }
}

/// Owned, `Send` wrapper around a `CVPixelBufferRef` (IOSurface-backed unified memory).
pub struct RetainedPixelBuffer {
    raw: CVPixelBufferRef,
}

// SAFETY: `CVPixelBuffer` is reference-counted and immutable once captured by `SCStream`
// (or exclusively owned when allocated by `new_iosurface_backed`).
unsafe impl Send for RetainedPixelBuffer {}
unsafe impl Sync for RetainedPixelBuffer {}

impl RetainedPixelBuffer {
    /// Takes ownership of an already-retained `CVPixelBufferRef` (`CFRetain` already called).
    pub unsafe fn from_retained(raw: CVPixelBufferRef) -> Option<Self> {
        if raw.is_null() { None } else { Some(Self { raw }) }
    }

    /// Retains a borrowed `CVPixelBufferRef` and returns an owned handle.
    pub unsafe fn retain(raw: CVPixelBufferRef) -> Option<Self> {
        if raw.is_null() {
            return None;
        }
        unsafe { CFRetain(raw.cast()) };
        Some(Self { raw })
    }

    /// Allocates an `IOSurface`-backed `CVPixelBuffer` with the requested pixel format
    /// (`420v` NV12 or `BGRA`).
    pub fn new_iosurface(width: u32, height: u32, pixel_format: u32) -> Result<Self, String> {
        let iosurf = OwnedCf(cf_dict_new().cast());
        let attrs = cf_dict_new();
        let _attrs_guard = OwnedCf(attrs.cast());
        unsafe {
            CFDictionarySetValue(attrs, kCVPixelBufferIOSurfacePropertiesKey, iosurf.0);
        }
        let mut pb: CVPixelBufferRef = ptr::null_mut();
        let status = unsafe {
            CVPixelBufferCreate(
                ptr::null(),
                width as usize,
                height as usize,
                pixel_format,
                attrs.cast(),
                &mut pb,
            )
        };
        if status != 0 || pb.is_null() {
            return Err(format!(
                "CVPixelBufferCreate({width}x{height}, {pixel_format:#x}) failed: OSStatus {status}"
            ));
        }
        Ok(Self { raw: pb })
    }

    pub fn as_raw(&self) -> CVPixelBufferRef {
        self.raw
    }

    pub fn width(&self) -> u32 {
        unsafe { CVPixelBufferGetWidth(self.raw) as u32 }
    }

    pub fn height(&self) -> u32 {
        unsafe { CVPixelBufferGetHeight(self.raw) as u32 }
    }

    pub fn pixel_format(&self) -> u32 {
        unsafe { CVPixelBufferGetPixelFormatType(self.raw) }
    }

    /// Locks a bi-planar `420v`/`420f` `CVPixelBuffer` read-only in unified memory and invokes
    /// `f(y_plane, y_stride, uv_plane, uv_stride)` with zero copies.
    pub fn with_nv12_read<R>(
        &self,
        f: impl FnOnce(&[u8], usize, &[u8], usize) -> R,
    ) -> Result<R, String> {
        let status = unsafe { CVPixelBufferLockBaseAddress(self.raw, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
        if status != 0 {
            return Err(format!("CVPixelBufferLockBaseAddress(ReadOnly) failed: {status}"));
        }
        let _unlock = PixelBufferLockGuard {
            raw: self.raw,
            flags: K_CV_PIXEL_BUFFER_LOCK_READ_ONLY,
        };
        let y_ptr = unsafe { CVPixelBufferGetBaseAddressOfPlane(self.raw, 0) };
        let uv_ptr = unsafe { CVPixelBufferGetBaseAddressOfPlane(self.raw, 1) };
        if y_ptr.is_null() || uv_ptr.is_null() {
            return Err("CVPixelBuffer plane base address is null".to_string());
        }
        let y_stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(self.raw, 0) };
        let y_h = unsafe { CVPixelBufferGetHeightOfPlane(self.raw, 0) };
        let uv_stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(self.raw, 1) };
        let uv_h = unsafe { CVPixelBufferGetHeightOfPlane(self.raw, 1) };
        let y = unsafe { std::slice::from_raw_parts(y_ptr, y_stride * y_h) };
        let uv = unsafe { std::slice::from_raw_parts(uv_ptr, uv_stride * uv_h) };
        Ok(f(y, y_stride, uv, uv_stride))
    }

    /// Copies a `32BGRA` `CVPixelBuffer` into a tightly packed BGRA `Vec<u8>` (for thumbnails).
    pub fn copy_bgra_packed(&self) -> Result<(u32, u32, Vec<u8>), String> {
        let status = unsafe { CVPixelBufferLockBaseAddress(self.raw, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
        if status != 0 {
            return Err(format!("CVPixelBufferLockBaseAddress(ReadOnly) failed: {status}"));
        }
        let _unlock = PixelBufferLockGuard {
            raw: self.raw,
            flags: K_CV_PIXEL_BUFFER_LOCK_READ_ONLY,
        };
        let w = self.width() as usize;
        let h = self.height() as usize;
        let base = unsafe { CVPixelBufferGetBaseAddress(self.raw) };
        let stride = unsafe { CVPixelBufferGetBytesPerRow(self.raw) };
        let row_bytes = w * 4;
        if base.is_null() || stride < row_bytes {
            return Err("invalid BGRA CVPixelBuffer layout".to_string());
        }
        let mut out = vec![0u8; row_bytes * h];
        for y in 0..h {
            let src = unsafe { std::slice::from_raw_parts(base.add(y * stride), row_bytes) };
            out[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src);
        }
        Ok((w as u32, h as u32, out))
    }
}

impl Clone for RetainedPixelBuffer {
    fn clone(&self) -> Self {
        unsafe { CFRetain(self.raw.cast()) };
        Self { raw: self.raw }
    }
}

impl Drop for RetainedPixelBuffer {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { CFRelease(self.raw.cast()) };
        }
    }
}

/// Hardware-accelerated `VTPixelTransferSession` for aspect-fit letterboxing or `420v`↔`BGRA`
/// conversion on Apple's media engine (used for 15 s thumbnails or when capture dimensions
/// differ from target encode dimensions).
pub struct PixelTransfer {
    session: VTPixelTransferSessionRef,
}

unsafe impl Send for PixelTransfer {}

impl PixelTransfer {
    pub fn new() -> Result<Self, String> {
        let mut session: VTPixelTransferSessionRef = ptr::null_mut();
        let status = unsafe { VTPixelTransferSessionCreate(ptr::null(), &mut session) };
        if status != 0 || session.is_null() {
            return Err(format!("VTPixelTransferSessionCreate failed: OSStatus {status}"));
        }
        unsafe {
            let _ = VTSessionSetProperty(
                session,
                kVTPixelTransferPropertyKey_ScalingMode,
                kVTScalingMode_Letterbox,
            );
            let _ = VTSessionSetProperty(
                session,
                kVTPixelTransferPropertyKey_RealTime,
                kCFBooleanTrue,
            );
        }
        Ok(Self { session })
    }

    pub fn transfer(
        &self,
        src: &RetainedPixelBuffer,
        dst: &RetainedPixelBuffer,
    ) -> Result<(), String> {
        let status = unsafe {
            VTPixelTransferSessionTransferImage(self.session, src.as_raw(), dst.as_raw())
        };
        if status != 0 {
            return Err(format!("VTPixelTransferSessionTransferImage failed: OSStatus {status}"));
        }
        Ok(())
    }
}

impl Drop for PixelTransfer {
    fn drop(&mut self) {
        if !self.session.is_null() {
            unsafe {
                VTPixelTransferSessionInvalidate(self.session);
                CFRelease(self.session.cast());
            }
        }
    }
}

// ── VideoToolbox Hardware Compression Session ────────────────────────────────

pub struct VtEncodedPacket {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
    pub pts_ticks: i64,
}

struct CallbackOutput {
    queue: VecDeque<VtEncodedPacket>,
    completed: u64,
    last_error: Option<i32>,
}

struct CallbackState {
    is_hevc: bool,
    output: Mutex<CallbackOutput>,
    cvar: Condvar,
    /// Recycled packet buffers returned by the encoder thread after sending so steady-state
    /// callbacks avoid allocating on every frame.
    free_bufs: Mutex<Vec<Vec<u8>>>,
}

/// Ensures `completed` is incremented and `cvar` is notified on every `vt_output_callback` return
/// (including error or dropped-frame paths) so `encode_and_drain` never waits unnecessarily.
struct NotifyOnExit<'a>(&'a CallbackState);
impl Drop for NotifyOnExit<'_> {
    fn drop(&mut self) {
        if let Ok(mut out) = self.0.output.lock() {
            out.completed = out.completed.wrapping_add(1);
        }
        self.0.cvar.notify_one();
    }
}

unsafe extern "C" fn vt_output_callback(
    refcon: *mut c_void,
    _source_frame_refcon: *mut c_void,
    status: i32,
    _info_flags: u32,
    sample_buffer: CMSampleBufferRef,
) {
    if refcon.is_null() {
        return;
    }
    let state = unsafe { &*(refcon as *const CallbackState) };
    let _notify = NotifyOnExit(state);
    if status != 0 {
        if let Ok(mut out) = state.output.lock() {
            out.last_error = Some(status);
        }
        return;
    }
    if sample_buffer.is_null() {
        return;
    }

    // Keyframe detection: absent `kCMSampleAttachmentKey_NotSync` or `kCFBooleanFalse`.
    let is_keyframe = unsafe {
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, 0);
        if attachments.is_null() || CFArrayGetCount(attachments) == 0 {
            true
        } else {
            let dict = CFArrayGetValueAtIndex(attachments, 0);
            if dict.is_null() {
                true
            } else {
                let not_sync = CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
                not_sync.is_null() || not_sync == kCFBooleanFalse
            }
        }
    };

    let pts = unsafe { CMSampleBufferGetPresentationTimeStamp(sample_buffer) };
    let data_buf = unsafe { CMSampleBufferGetDataBuffer(sample_buffer) };
    if data_buf.is_null() {
        return;
    }
    let total_len = unsafe { CMBlockBufferGetDataLength(data_buf) };
    if total_len == 0 {
        return;
    }

    let mut out = state
        .free_bufs
        .lock()
        .ok()
        .and_then(|mut pool| pool.pop())
        .unwrap_or_else(|| Vec::with_capacity(total_len + 128));
    out.clear();

    // Determine NAL length header size (almost always 4) and prepend parameter sets on keyframes.
    let mut nal_len_size: usize = 4;
    let desc = unsafe { CMSampleBufferGetFormatDescription(sample_buffer) };
    if !desc.is_null() {
        let mut count: usize = 0;
        let mut header_len: i32 = 4;
        let st = unsafe {
            if state.is_hevc {
                CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    desc,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut count,
                    &mut header_len,
                )
            } else {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    desc,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut count,
                    &mut header_len,
                )
            }
        };
        if st == 0 && (1..=4).contains(&header_len) {
            nal_len_size = header_len as usize;
        }
        if is_keyframe && st == 0 {
            for idx in 0..count {
                let mut ps_ptr: *const u8 = ptr::null();
                let mut ps_len: usize = 0;
                let ps_st = unsafe {
                    if state.is_hevc {
                        CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                            desc,
                            idx,
                            &mut ps_ptr,
                            &mut ps_len,
                            ptr::null_mut(),
                            ptr::null_mut(),
                        )
                    } else {
                        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                            desc,
                            idx,
                            &mut ps_ptr,
                            &mut ps_len,
                            ptr::null_mut(),
                            ptr::null_mut(),
                        )
                    }
                };
                if ps_st == 0 && !ps_ptr.is_null() && ps_len > 0 {
                    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                    out.extend_from_slice(unsafe { std::slice::from_raw_parts(ps_ptr, ps_len) });
                }
            }
        }
    }

    // Read length-prefixed AVCC/HVCC NAL units and convert to Annex-B (`00 00 00 01`).
    let mut contiguous_fallback = Vec::new();
    let raw_slice: &[u8] = unsafe {
        if CMBlockBufferIsRangeContiguous(data_buf, 0, total_len) != 0 {
            let mut ptr_out: *mut u8 = ptr::null_mut();
            let mut len_at_offset: usize = 0;
            let st = CMBlockBufferGetDataPointer(
                data_buf,
                0,
                &mut len_at_offset,
                ptr::null_mut(),
                &mut ptr_out,
            );
            if st == 0 && !ptr_out.is_null() && len_at_offset >= total_len {
                std::slice::from_raw_parts(ptr_out, total_len)
            } else {
                &[]
            }
        } else {
            contiguous_fallback.resize(total_len, 0);
            let st = CMBlockBufferCopyDataBytes(
                data_buf,
                0,
                total_len,
                contiguous_fallback.as_mut_ptr().cast(),
            );
            if st == 0 {
                &contiguous_fallback[..]
            } else {
                &[]
            }
        }
    };

    let mut pos = 0usize;
    while pos + nal_len_size <= raw_slice.len() {
        let mut nal_len = 0usize;
        for b in &raw_slice[pos..pos + nal_len_size] {
            nal_len = (nal_len << 8) | (*b as usize);
        }
        pos += nal_len_size;
        if nal_len == 0 || pos + nal_len > raw_slice.len() {
            break;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&raw_slice[pos..pos + nal_len]);
        pos += nal_len;
    }

    if !out.is_empty() {
        if let Ok(mut st) = state.output.lock() {
            st.queue.push_back(VtEncodedPacket {
                data: out,
                is_keyframe,
                pts_ticks: pts.value,
            });
        }
    }
}

/// Hardware-accelerated Apple Silicon VideoToolbox encoder (`h264_videotoolbox` /
/// `hevc_videotoolbox`) configured for ultra-low-latency live screen sharing.
pub struct VideoToolboxEncoder {
    session: VTCompressionSessionRef,
    /// Raw pointer to heap-allocated `CallbackState`; freed in `Drop` strictly AFTER
    /// `VTCompressionSessionInvalidate` + `CFRelease` so no callback can race with teardown.
    state_ptr: *mut CallbackState,
    codec: CodecKind,
    width: u32,
    height: u32,
    fps: u32,
    submitted: u64,
    force_kf_dict: OwnedCf,
}

// SAFETY: Owned exclusively by the encoder thread (or probe thread).
unsafe impl Send for VideoToolboxEncoder {}

impl VideoToolboxEncoder {
    pub fn open(
        codec: CodecKind,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        keyframe_interval_secs: u32,
        detail: bool,
    ) -> Result<Self, String> {
        let (codec_type, is_hevc) = match codec {
            CodecKind::H264Hw => (K_CM_VIDEO_CODEC_H264, false),
            CodecKind::H265 => (K_CM_VIDEO_CODEC_HEVC, true),
            other => {
                return Err(format!(
                    "VideoToolbox hardware encoder does not support {other:?}"
                ));
            }
        };

        let spec = cf_dict_new();
        let _spec_guard = OwnedCf(spec.cast());
        unsafe {
            // Require genuine Apple Media Engine hardware encode so software fallback is owned
            // explicitly by our ARM64-SIMD SVT-AV1 path.
            CFDictionarySetValue(
                spec,
                kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
                kCFBooleanTrue,
            );
            // Enable Apple Silicon low-latency rate control (zero B-frames, low frame delay).
            CFDictionarySetValue(
                spec,
                kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
                kCFBooleanTrue,
            );
        }

        let state = Box::new(CallbackState {
            is_hevc,
            output: Mutex::new(CallbackOutput {
                queue: VecDeque::with_capacity(8),
                completed: 0,
                last_error: None,
            }),
            cvar: Condvar::new(),
            free_bufs: Mutex::new(Vec::with_capacity(8)),
        });
        let state_ptr = Box::into_raw(state);

        let mut session: VTCompressionSessionRef = ptr::null_mut();
        let status = unsafe {
            VTCompressionSessionCreate(
                ptr::null(),
                width as i32,
                height as i32,
                codec_type,
                spec.cast(),
                ptr::null(),
                ptr::null(),
                vt_output_callback,
                state_ptr.cast(),
                &mut session,
            )
        };
        if status != 0 || session.is_null() {
            unsafe { drop(Box::from_raw(state_ptr)) };
            return Err(format!(
                "VTCompressionSessionCreate({codec:?}, {width}x{height}) failed: OSStatus {status}"
            ));
        }

        let force_kf = cf_dict_new();
        unsafe {
            CFDictionarySetValue(force_kf, kVTEncodeFrameOptionKey_ForceKeyFrame, kCFBooleanTrue);
        }

        let mut enc = Self {
            session,
            state_ptr,
            codec,
            width,
            height,
            fps: fps.max(1),
            submitted: 0,
            force_kf_dict: OwnedCf(force_kf.cast()),
        };

        enc.configure(bitrate_kbps, keyframe_interval_secs, detail)?;

        let prep = unsafe { VTCompressionSessionPrepareToEncodeFrames(enc.session) };
        if prep != 0 {
            return Err(format!(
                "VTCompressionSessionPrepareToEncodeFrames failed: OSStatus {prep}"
            ));
        }

        Ok(enc)
    }

    fn configure(
        &mut self,
        bitrate_kbps: u32,
        keyframe_interval_secs: u32,
        detail: bool,
    ) -> Result<(), String> {
        unsafe {
            let _ = VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_RealTime,
                kCFBooleanTrue,
            );
            let _ = VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                kCFBooleanFalse,
            );
            let _ = VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                if detail { kCFBooleanFalse } else { kCFBooleanTrue },
            );

            let profile = if self.codec == CodecKind::H265 {
                kVTProfileLevel_HEVC_Main_AutoLevel
            } else {
                kVTProfileLevel_H264_High_AutoLevel
            };
            let _ = VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_ProfileLevel,
                profile,
            );
            if self.codec == CodecKind::H264Hw {
                let _ = VTSessionSetProperty(
                    self.session,
                    kVTCompressionPropertyKey_H264EntropyMode,
                    kVTH264EntropyMode_CABAC,
                );
            }

            let fps_num = cf_num_i32(self.fps as i32);
            let _ = VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_ExpectedFrameRate,
                fps_num.0,
            );

            let kf_secs = keyframe_interval_secs.max(1);
            let kf_frames = cf_num_i32((self.fps * kf_secs) as i32);
            let _ = VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_MaxKeyFrameInterval,
                kf_frames.0,
            );
            let kf_dur = cf_num_f64(kf_secs as f64);
            let _ = VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                kf_dur.0,
            );

            let _ = VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_ColorPrimaries,
                kCVImageBufferColorPrimaries_ITU_R_709_2,
            );
            let _ = VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_TransferFunction,
                kCVImageBufferTransferFunction_ITU_R_709_2,
            );
            let _ = VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_YCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            );
        }

        self.set_bitrate_kbps(bitrate_kbps);
        Ok(())
    }

    /// Updates target bitrate live in-place without tearing down the session or forcing an IDR.
    pub fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> bool {
        let bps = (bitrate_kbps as i64 * 1000).clamp(100_000, i32::MAX as i64) as i32;
        let avg = cf_num_i32(bps);
        let st = unsafe {
            VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_AverageBitRate,
                avg.0,
            )
        };
        // Peak cap at 1.25x average over a 1-second window (best-effort; some codecs ignore it).
        let peak_bytes = ((bps as i64 * 5) / 4 / 8).max(16_384);
        let bytes_num = cf_num_i64(peak_bytes);
        let dur_num = cf_num_f64(1.0);
        let vals = [bytes_num.0, dur_num.0];
        let arr = OwnedCf(unsafe {
            CFArrayCreate(ptr::null(), vals.as_ptr(), 2, &kCFTypeArrayCallBacks)
        });
        unsafe {
            let _ = VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_DataRateLimits,
                arr.0,
            );
        }
        st == 0
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn encoder_name(&self) -> &'static str {
        match self.codec {
            CodecKind::H265 => "hevc_videotoolbox",
            _ => "h264_videotoolbox",
        }
    }

    /// Submits a `CVPixelBuffer` directly to VideoToolbox with zero CPU copy.
    /// `pts_ticks` is in 90 kHz RTP clock units (`timescale = 90_000`).
    pub fn encode_pixel_buffer(
        &mut self,
        buf: &RetainedPixelBuffer,
        pts_ticks: i64,
        force_keyframe: bool,
    ) -> Result<(), String> {
        let pts = CMTime::new(pts_ticks, 90_000);
        let dur = CMTime::new(90_000 / self.fps as i64, 90_000);
        let props = if force_keyframe {
            self.force_kf_dict.0
        } else {
            ptr::null()
        };
        let mut info_flags: u32 = 0;
        self.submitted = self.submitted.wrapping_add(1);
        let status = unsafe {
            VTCompressionSessionEncodeFrame(
                self.session,
                buf.as_raw(),
                pts,
                dur,
                props,
                ptr::null_mut(),
                &mut info_flags,
            )
        };
        if status != 0 {
            self.submitted = self.submitted.wrapping_sub(1);
            return Err(format!("VTCompressionSessionEncodeFrame failed: OSStatus {status}"));
        }
        let state = unsafe { &*self.state_ptr };
        if let Some(err) = state.output.lock().ok().and_then(|mut o| o.last_error.take()) {
            return Err(format!("VideoToolbox output callback error: OSStatus {err}"));
        }
        Ok(())
    }

    /// Submits a `CVPixelBuffer` directly to VideoToolbox, waits briefly on the callback condvar
    /// for Apple Media Engine to finish (~1–2 ms in low-latency real-time mode) so no frame sits
    /// idle until the next capture tick, and drains all completed Annex-B packets.
    pub fn encode_and_drain(
        &mut self,
        buf: &RetainedPixelBuffer,
        pts_ticks: i64,
        force_keyframe: bool,
        mut on_packet: impl FnMut(&[u8], bool, i64),
    ) -> Result<(), String> {
        self.encode_pixel_buffer(buf, pts_ticks, force_keyframe)?;
        let target = self.submitted;
        let state = unsafe { &*self.state_ptr };
        let wait = if target == 1 {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(25)
        };
        if let Ok(guard) = state.output.lock() {
            let mut guard = match state.cvar.wait_timeout_while(
                guard,
                wait,
                |o| (o.completed.wrapping_sub(target) as i64) < 0,
            ) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
            if let Some(err) = guard.last_error.take() {
                return Err(format!("VideoToolbox output callback error: OSStatus {err}"));
            }
            drop(guard);
        }
        self.drain_packets(&mut on_packet);
        Ok(())
    }

    /// Flushes all pending encoded frames synchronously (for probes and tests).
    pub fn complete_frames(&mut self) -> Result<(), String> {
        let status = unsafe { VTCompressionSessionCompleteFrames(self.session, CMTime::INDEFINITE) };
        if status != 0 {
            return Err(format!("VTCompressionSessionCompleteFrames failed: OSStatus {status}"));
        }
        Ok(())
    }

    /// Drains all completed Annex-B encoded packets, recycling their `Vec<u8>` allocations.
    pub fn drain_packets(&mut self, mut on_packet: impl FnMut(&[u8], bool, i64)) {
        let state = unsafe { &*self.state_ptr };
        loop {
            let pkt = state.output.lock().ok().and_then(|mut o| o.queue.pop_front());
            let Some(pkt) = pkt else { break };
            on_packet(&pkt.data, pkt.is_keyframe, pkt.pts_ticks);
            if let Ok(mut pool) = state.free_bufs.lock() {
                if pool.len() < 8 {
                    pool.push(pkt.data);
                }
            }
        }
    }
}

impl Drop for VideoToolboxEncoder {
    fn drop(&mut self) {
        if !self.session.is_null() {
            unsafe {
                // Invalidate guarantees no future output callbacks will run.
                VTCompressionSessionInvalidate(self.session);
                CFRelease(self.session.cast());
            }
            self.session = ptr::null_mut();
        }
        if !self.state_ptr.is_null() {
            unsafe { drop(Box::from_raw(self.state_ptr)) };
            self.state_ptr = ptr::null_mut();
        }
    }
}

/// Helper to fill a `420v` NV12 `CVPixelBuffer` with a synthetic moving gradient for probes/tests.
pub fn create_probe_nv12_buffer(width: u32, height: u32, frame_idx: u32) -> Result<RetainedPixelBuffer, String> {
    let pb = RetainedPixelBuffer::new_iosurface(width, height, K_CV_PIXEL_FORMAT_420_NV12_VIDEO)?;
    let status = unsafe { CVPixelBufferLockBaseAddress(pb.as_raw(), 0) };
    if status != 0 {
        return Err(format!("CVPixelBufferLockBaseAddress failed: {status}"));
    }
    let _unlock = PixelBufferLockGuard {
        raw: pb.as_raw(),
        flags: 0,
    };
    unsafe {
        let y_ptr = CVPixelBufferGetBaseAddressOfPlane(pb.as_raw(), 0);
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb.as_raw(), 0);
        let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(pb.as_raw(), 1);
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb.as_raw(), 1);
        let (w, h) = (width as usize, height as usize);
        if !y_ptr.is_null() && y_stride >= w {
            for y in 0..h {
                let row = std::slice::from_raw_parts_mut(y_ptr.add(y * y_stride), w);
                for (x, px) in row.iter_mut().enumerate() {
                    *px = 16 + (((x + y + frame_idx as usize * 17) % 219) as u8);
                }
            }
        }
        if !uv_ptr.is_null() && uv_stride >= w {
            for y in 0..h / 2 {
                let row = std::slice::from_raw_parts_mut(uv_ptr.add(y * uv_stride), w);
                row.fill(128);
            }
        }
    }
    Ok(pb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_h264_and_hevc_hardware_annex_b() {
        let _one_at_a_time = crate::media::encoder_checks::encoder_lock();
        for codec in [CodecKind::H264Hw, CodecKind::H265] {
            let mut enc = VideoToolboxEncoder::open(codec, 640, 360, 30, 1500, 10, false)
                .unwrap_or_else(|e| panic!("open {codec:?}: {e}"));
            let mut packets = 0usize;
            let mut keyframes = 0usize;
            let mut total_bytes = 0usize;
            for i in 0..5u32 {
                let pb = create_probe_nv12_buffer(640, 360, i).unwrap();
                let before = packets;
                enc.encode_and_drain(&pb, i as i64 * 3000, i == 0 || i == 3, |data, is_key, _pts| {
                    assert!(data.starts_with(&[0, 0, 0, 1]), "{codec:?} packet not Annex-B");
                    packets += 1;
                    if is_key {
                        keyframes += 1;
                    }
                    total_bytes += data.len();
                })
                .unwrap();
                assert_eq!(packets, before + 1, "{codec:?} frame {i} should arrive immediately without 1-frame delay");
                if i == 2 {
                    assert!(enc.set_bitrate_kbps(2500));
                }
            }
            assert_eq!(packets, 5, "{codec:?} expected 5 packets");
            assert!(keyframes >= 2, "{codec:?} expected >= 2 keyframes (initial + forced), got {keyframes}");
            assert!(total_bytes > 500, "{codec:?} suspiciously small output {total_bytes}");
        }
    }
}
