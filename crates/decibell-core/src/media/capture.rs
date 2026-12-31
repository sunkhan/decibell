//! Audio-frame type shared by stream-audio capture (PipeWire on Linux,
//! WASAPI on Windows) and the stream-audio Opus pipeline.
//!
//! Video capture moved to the renderer in PR8 — Chromium's
//! `getDisplayMedia` + `WebCodecs.VideoEncoder` replace the native
//! capture-and-encode stack on macOS, and remain the non-native
//! fallback on Linux.
//!
//! The Linux *native* video frame types below were revived from the
//! Tauri client for the native PipeWire/portal capture → FFmpeg
//! (NVENC/VAAPI) encode path (see docs/superpowers/specs/2026-05-15-
//! linux-native-ffmpeg-encoder-design.md). They're Linux-gated:
//! Windows feeds the encoder D3D11 textures directly and never builds
//! a `RawFrame`.

/// Raw audio frame from platform audio capture.
#[derive(Debug)]
pub struct AudioFrame {
    /// Interleaved stereo f32 PCM samples (L, R, L, R, ...)
    pub data: Vec<f32>,
    pub channels: u16,
    pub sample_rate: u32,
}

/// A selectable capture source (screen or window). Used by the
/// wlr-screencopy output enumeration and the portal restore path; the
/// native default flow lets the XDG portal dialog pick the source.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureSource {
    pub id: String,
    pub name: String,
    pub source_type: CaptureSourceType,
    pub width: u32,
    pub height: u32,
    /// Base64-encoded preview thumbnail data URI, if available.
    pub thumbnail: Option<String>,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CaptureSourceType {
    Screen,
    Window,
}

/// Pixel layout of a captured CPU video frame.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// NV12 (Y + interleaved UV), tightly packed.
    NV12,
    /// BGRA 32-bit, with per-row stride. Default for PipeWire SHM frames.
    BGRA,
    /// RGBA 32-bit, with per-row stride.
    RGBA,
}

#[cfg(target_os = "linux")]
struct RawFramePoolInner {
    max_buffers: usize,
    free: std::sync::Mutex<Vec<std::sync::Arc<PixelStore>>>,
}

/// Bounded pool of reusable CPU frame buffers for Linux capture.
///
/// At 1440p60 (`2560×1440×4 = 14.06 MiB`), allocating a fresh `Vec<u8>` on the
/// capture thread and freeing it on the encoder thread churns ~844 MiB/s
/// across thread arenas. Recycling up to `max_buffers` allocations keeps
/// steady-state capture at zero `malloc`/`free` calls.
///
/// Bounded by count only, whatever the frame size (audit 2, D-4: captures
/// above 4K UHD used to be freed and allocated again every frame, each a
/// fresh `mmap` page-faulting its 59+ MB on the capture thread). What it can
/// hold at rest is `max_buffers` of the largest frame the capture produced:
/// with the PipeWire capture's two, 2 × 59 MB at 5K (5120×2880 BGRA), 2 × 133
/// MB at 8K, held only while that capture runs (the pool goes with it). Those
/// buffers are in flight during a stream anyway (one held by the encoder,
/// one in the channel, one being filled); the pool keeps them between frames
/// instead of unmapping and mapping them again.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct RawFramePool {
    inner: std::sync::Arc<RawFramePoolInner>,
}

#[cfg(target_os = "linux")]
impl RawFramePool {
    pub fn new(max_buffers: usize) -> Self {
        Self {
            inner: std::sync::Arc::new(RawFramePoolInner {
                max_buffers,
                free: std::sync::Mutex::new(Vec::with_capacity(max_buffers)),
            }),
        }
    }

    /// Copy `src` into a recycled buffer from the pool (or a freshly sized
    /// one on cold start / resolution growth).
    pub fn copy_slice(&self, src: &[u8]) -> RawPixels {
        let (reused, stale) = {
            let mut guard = self.inner.free.lock().unwrap_or_else(|e| e.into_inner());
            let mut best: Option<(usize, usize)> = None;
            for (idx, store) in guard.iter().enumerate() {
                let cap = store.buf.capacity();
                if cap >= src.len() && best.is_none_or(|(_, best_cap)| cap < best_cap) {
                    best = Some((idx, cap));
                }
            }
            if let Some((idx, _)) = best {
                (Some(guard.swap_remove(idx)), None)
            } else {
                // Evict one undersized buffer (if any) so a resolution jump
                // doesn't leave stale smaller buffers occupying pool slots.
                (None, guard.pop())
            }
        };
        drop(stale);

        let store = match reused {
            Some(mut store) => {
                // Only buffers nobody else holds go back to the list.
                let s = std::sync::Arc::get_mut(&mut store).expect("a pooled capture buffer is not shared");
                s.buf.clear();
                s.buf.extend_from_slice(src);
                store
            }
            None => {
                let mut buf = Vec::with_capacity(src.len());
                buf.extend_from_slice(src);
                std::sync::Arc::new(PixelStore { buf, pool: Some(std::sync::Arc::downgrade(&self.inner)) })
            }
        };
        RawPixels { store: Some(store) }
    }

    /// Number of idle buffers currently retained in the pool.
    pub fn idle_len(&self) -> usize {
        self.inner
            .free
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

/// A capture buffer's bytes and the pool they go back to. Shared: an encoder
/// that reads the bytes in place (the zero-copy NVENC path) holds a reference
/// for as long as FFmpeg keeps the frame (`RawPixels::share_raw`), so the
/// bytes outlive the `RawPixels` they came in if they have to (audit 2, D-2).
#[cfg(target_os = "linux")]
pub(crate) struct PixelStore {
    buf: Vec<u8>,
    pool: Option<std::sync::Weak<RawFramePoolInner>>,
}

/// Let go of one reference to a capture buffer: the last one puts the buffer
/// back in its pool (if the pool is still there and has room), or frees it.
#[cfg(target_os = "linux")]
fn release_store(mut store: std::sync::Arc<PixelStore>) {
    // Someone else still holds it (FFmpeg, or the RawPixels it came in):
    // their release is the last.
    let Some(s) = std::sync::Arc::get_mut(&mut store) else {
        return;
    };
    let Some(inner) = s.pool.as_ref().and_then(|w| w.upgrade()) else {
        return;
    };
    if s.buf.capacity() == 0 {
        return;
    }
    s.buf.clear();
    let overflow = {
        let mut guard = inner.free.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < inner.max_buffers {
            guard.push(store);
            None
        } else {
            Some(store)
        }
    };
    drop(overflow);
}

/// Owned CPU pixel buffer that returns its allocation to its originating
/// [`RawFramePool`] once nothing holds it any more.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub struct RawPixels {
    /// None only in a `Default` (empty) value.
    store: Option<std::sync::Arc<PixelStore>>,
}

#[cfg(target_os = "linux")]
impl RawPixels {
    pub fn is_pooled(&self) -> bool {
        self.store.as_ref().is_some_and(|s| s.pool.is_some())
    }

    pub fn capacity(&self) -> usize {
        self.store.as_ref().map_or(0, |s| s.buf.capacity())
    }

    /// A strong reference to these bytes as a raw pointer, for an FFmpeg
    /// `AVBuffer`'s `opaque`: the bytes stay valid until it is handed to
    /// [`release_shared`], whatever happens to this `RawPixels` meanwhile.
    /// None for an empty value.
    pub(crate) fn share_raw(&self) -> Option<*mut std::ffi::c_void> {
        let store = self.store.as_ref()?;
        Some(std::sync::Arc::into_raw(std::sync::Arc::clone(store)) as *mut std::ffi::c_void)
    }

    /// Whether anything besides this value holds the bytes (an encoder that
    /// still reads them).
    #[cfg(test)]
    pub(crate) fn is_shared(&self) -> bool {
        self.store.as_ref().is_some_and(|s| std::sync::Arc::strong_count(s) > 1)
    }
}

/// Release a reference [`RawPixels::share_raw`] made.
///
/// # Safety
/// `opaque` came from `share_raw` and is released exactly once.
#[cfg(target_os = "linux")]
pub(crate) unsafe fn release_shared(opaque: *mut std::ffi::c_void) {
    release_store(unsafe { std::sync::Arc::from_raw(opaque as *const PixelStore) });
}

#[cfg(target_os = "linux")]
impl From<Vec<u8>> for RawPixels {
    fn from(buf: Vec<u8>) -> Self {
        Self { store: Some(std::sync::Arc::new(PixelStore { buf, pool: None })) }
    }
}

#[cfg(target_os = "linux")]
impl std::ops::Deref for RawPixels {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.store.as_ref().map_or(&[][..], |s| &s.buf)
    }
}

/// Writing needs the bytes to be this value's alone: a capture writes a
/// frame (a flip, a cursor) before it hands it to the encoder, never after.
#[cfg(target_os = "linux")]
impl std::ops::DerefMut for RawPixels {
    fn deref_mut(&mut self) -> &mut [u8] {
        match self.store.as_mut() {
            Some(store) => &mut std::sync::Arc::get_mut(store).expect("a capture buffer is written while an encoder reads it").buf,
            None => &mut [],
        }
    }
}

#[cfg(target_os = "linux")]
impl AsRef<[u8]> for RawPixels {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

#[cfg(target_os = "linux")]
impl AsMut<[u8]> for RawPixels {
    fn as_mut(&mut self) -> &mut [u8] {
        self
    }
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for RawPixels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawPixels")
            .field("len", &self.len())
            .field("capacity", &self.capacity())
            .field("pooled", &self.is_pooled())
            .finish()
    }
}

#[cfg(target_os = "linux")]
impl Drop for RawPixels {
    fn drop(&mut self) {
        if let Some(store) = self.store.take() {
            release_store(store);
        }
    }
}

/// CPU-resident captured video frame (PipeWire SHM, or DMA-BUF after a
/// CPU-readback fallback).
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct RawFrame {
    pub data: RawPixels,
    pub width: u32,
    pub height: u32,
    /// Row stride in bytes. Only meaningful for BGRA/RGBA formats.
    pub stride: usize,
    pub pixel_format: PixelFormat,
    pub timestamp_us: u64,
}

/// GPU-resident frame from PipeWire DMA-BUF capture. The fd is a dup'd
/// DMA-BUF descriptor — the kernel keeps the underlying buffer alive via
/// refcount even after PipeWire reclaims its slot.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct DmaBufFrame {
    /// DMA-BUF file descriptor (dup'd from PipeWire, closed on drop).
    pub fd: std::os::fd::OwnedFd,
    pub width: u32,
    pub height: u32,
    /// Row stride in bytes.
    pub stride: u32,
    /// DRM fourcc format code (e.g. DRM_FORMAT_ARGB8888 for BGRA).
    pub drm_format: u32,
    /// DRM format modifier (DRM_FORMAT_MOD_INVALID if unknown).
    pub modifier: u64,
    pub timestamp_us: u64,
}

/// Target geometry/rate for a capture session.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
pub struct CaptureConfig {
    pub target_fps: u32,
    pub target_width: u32,
    pub target_height: u32,
    /// Embed the mouse cursor in the captured frames. Maps to the XDG
    /// portal's EMBEDDED vs HIDDEN cursor_mode (and wlr-screencopy's
    /// overlay_cursor flag).
    pub include_cursor: bool,
    /// When true on Wayland, open a combined `RemoteDesktop` + `ScreenCast`
    /// XDG portal session so remote game takeover can call
    /// `NotifyPointerMotionAbsolute` with exact stream-space coordinates.
    pub couple_remote_desktop: bool,
}

/// Result of starting a capture — the CPU frame receiver plus the actual
/// negotiated output dimensions, and an optional DMA-BUF receiver for the
/// zero-copy GPU encode path.
#[cfg(target_os = "linux")]
pub struct CaptureOutput {
    pub receiver: std::sync::mpsc::Receiver<RawFrame>,
    pub width: u32,
    pub height: u32,
    pub gpu_receiver: Option<std::sync::mpsc::Receiver<DmaBufFrame>>,
    /// Why the capture ended on its own, recorded before its frame sender
    /// drops; the encoder thread reads it when the channel disconnects.
    pub end: std::sync::Arc<CaptureEndSlot>,
    /// Ends the capture from outside (stream stop, failed encoder open).
    /// None for a backend that ends once `receiver` is dropped.
    pub stopper: Option<CaptureStopper>,
    /// Updates the capture's target frame rate without tearing down the
    /// capture session (keeps Linux XDG ScreenCast portal sessions alive).
    pub fps_setter: Option<CaptureFpsSetter>,
}

/// Why a native capture ended without being asked to.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEnd {
    /// The source went away: the portal session was closed (the desktop's
    /// own "stop sharing"), the shared window closed, the monitor was
    /// unplugged. An ordinary end of the stream, not an error.
    SourceGone(String),
    /// The capture broke (PipeWire stream error, lost connection).
    Failed(String),
}

/// Where a capture records its `CaptureEnd`. Several observers can report
/// one end (the portal's Session.Closed, the node leaving the registry, the
/// stream state); a source that went away outranks a failure seen around
/// the same moment, since losing the source is what makes PipeWire complain.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
pub struct CaptureEndSlot(std::sync::Mutex<Option<CaptureEnd>>);

#[cfg(target_os = "linux")]
impl CaptureEndSlot {
    pub fn record(&self, end: CaptureEnd) {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let replace = matches!(
            (&*slot, &end),
            (None, _) | (Some(CaptureEnd::Failed(_)), CaptureEnd::SourceGone(_))
        );
        if replace {
            *slot = Some(end);
        }
    }

    pub fn get(&self) -> Option<CaptureEnd> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Ends a running capture from another thread. Cheap to clone; calling it
/// after the capture already ended is a no-op.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct CaptureStopper(std::sync::Arc<dyn Fn() + Send + Sync>);

#[cfg(target_os = "linux")]
impl CaptureStopper {
    pub fn new(stop: impl Fn() + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(stop))
    }

    pub fn stop(&self) {
        (self.0)()
    }
}

/// Updates a running Linux capture's target frame rate from another thread.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct CaptureFpsSetter(std::sync::Arc<dyn Fn(u32) + Send + Sync>);

#[cfg(target_os = "linux")]
impl CaptureFpsSetter {
    pub fn new(set: impl Fn(u32) + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(set))
    }

    pub fn set_fps(&self, fps: u32) {
        (self.0)(fps)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_lost_source_outranks_a_failure_but_not_the_reverse() {
        let slot = CaptureEndSlot::default();
        assert_eq!(slot.get(), None);
        slot.record(CaptureEnd::Failed("stream error".into()));
        slot.record(CaptureEnd::SourceGone("session closed".into()));
        assert_eq!(slot.get(), Some(CaptureEnd::SourceGone("session closed".into())));
        // The first source-gone reason stays; a later failure doesn't
        // turn a stopped share into an error.
        slot.record(CaptureEnd::SourceGone("node removed".into()));
        slot.record(CaptureEnd::Failed("disconnected".into()));
        assert_eq!(slot.get(), Some(CaptureEnd::SourceGone("session closed".into())));
    }

    #[test]
    fn raw_frame_pool_reuses_exact_heap_pointer_with_zero_allocations() {
        let pool = RawFramePool::new(5);
        let src = vec![0xA5u8; 64 * 1024];

        let first = pool.copy_slice(&src);
        assert!(first.is_pooled());
        assert_eq!(&*first, &src[..]);
        let ptr = first.as_ptr();
        let cap = first.capacity();
        drop(first);
        assert_eq!(pool.idle_len(), 1);

        let allocs_before = crate::test_alloc::allocations_on_this_thread();
        for tick in 0..64u8 {
            let sub_len = src.len() - (tick as usize * 16);
            let mut next = pool.copy_slice(&src[..sub_len]);
            assert_eq!(next.as_ptr(), ptr, "must reuse exact heap buffer");
            assert_eq!(next.capacity(), cap, "capacity must stay intact");
            assert_eq!(next.len(), sub_len);
            assert_eq!(next[0], 0xA5);
            next[0] = tick;
            assert_eq!(next.as_ref()[0], tick);
            drop(next);
        }
        assert_eq!(
            crate::test_alloc::allocations_on_this_thread(),
            allocs_before,
            "steady-state acquire/drop cycles must perform zero heap allocations"
        );
        assert_eq!(pool.idle_len(), 1);
    }

    #[test]
    fn raw_frame_pool_bounds_retained_buffers_and_evicts_undersized_on_growth() {
        let pool = RawFramePool::new(3);
        let small = vec![1u8; 4096];

        let held: Vec<RawPixels> = (0..5).map(|_| pool.copy_slice(&small)).collect();
        assert_eq!(pool.idle_len(), 0);
        drop(held);
        assert_eq!(pool.idle_len(), 3, "retained buffers bounded to max_buffers");

        // Resolution growth: 3 undersized buffers get evicted one by one and
        // replaced by larger buffers, never exceeding max_buffers.
        let large = vec![2u8; 32 * 1024];
        let mut grown = Vec::new();
        for _ in 0..3 {
            grown.push(pool.copy_slice(&large));
        }
        assert_eq!(pool.idle_len(), 0, "undersized buffers evicted during growth");
        let grown_ptrs: Vec<*const u8> = grown.iter().map(|b| b.as_ptr()).collect();
        drop(grown);
        assert_eq!(pool.idle_len(), 3);

        let reacquired = pool.copy_slice(&large);
        assert!(grown_ptrs.contains(&reacquired.as_ptr()));
    }

    #[test]
    fn raw_pixels_handles_unpooled_outlived_pool_and_oversized_buffers() {
        let unpooled: RawPixels = vec![9u8; 128].into();
        assert!(!unpooled.is_pooled());
        assert_eq!(unpooled.len(), 128);
        drop(unpooled);

        // Buffer outliving its pool drops cleanly.
        let survivor = {
            let pool = RawFramePool::new(2);
            pool.copy_slice(&[7u8; 1024])
        };
        assert_eq!(survivor.len(), 1024);
        drop(survivor);

        // A buffer whose pool has room goes back to it, whatever its size.
        let pool = RawFramePool::new(2);
        let big = pool.copy_slice(&[3u8; 64]);
        drop(big);
        assert_eq!(pool.idle_len(), 1);
    }

    /// Audit 2, D-4: a capture above 4K UHD (here 5K, 5120×2880 BGRA, 59 MB a
    /// frame) is pooled like any other: after the first frame the capture
    /// copies into the same buffer, with no allocation (it used to allocate,
    /// and with glibc's mmap threshold pinned, map and fault in, 59 MB a
    /// frame). The pool holds at most its count of them.
    #[test]
    fn a_5k_capture_is_pooled() {
        const FIVE_K: usize = 5120 * 2880 * 4;
        let src = vec![0x3Cu8; FIVE_K];
        let pool = RawFramePool::new(2);
        let first = pool.copy_slice(&src);
        let ptr = first.as_ptr();
        drop(first);
        assert_eq!(pool.idle_len(), 1, "a 5K buffer goes back to the pool");
        let before = crate::test_alloc::allocations_on_this_thread();
        for _ in 0..4 {
            let next = pool.copy_slice(&src);
            assert_eq!(next.as_ptr(), ptr, "the same 5K buffer every frame");
            drop(next);
        }
        assert_eq!(crate::test_alloc::allocations_on_this_thread(), before, "no allocation per 5K frame");
        // Three in flight at once (encoder, channel, capture): two kept after.
        let held: Vec<RawPixels> = (0..3).map(|_| pool.copy_slice(&src)).collect();
        drop(held);
        assert_eq!(pool.idle_len(), 2, "bounded by count");
    }

    /// Audit 2, D-2: bytes an encoder still reads in place outlive the
    /// `RawPixels` they came in. While the shared reference lives the buffer
    /// is neither freed nor handed to the next frame; the last release puts it
    /// back in the pool.
    #[test]
    fn shared_bytes_outlive_their_raw_pixels() {
        let pool = RawFramePool::new(2);
        let frame = pool.copy_slice(&[0x5Au8; 4096]);
        let ptr = frame.as_ptr();
        let shared = frame.share_raw().expect("bytes to share");
        assert!(frame.is_shared());
        drop(frame);
        assert_eq!(pool.idle_len(), 0, "not back in the pool while an encoder reads it");
        // The next frame gets another buffer, never the one being read.
        let next = pool.copy_slice(&[0x11u8; 4096]);
        assert_ne!(next.as_ptr(), ptr);
        // The bytes are intact.
        let store = unsafe { &*(shared as *const PixelStore) };
        assert_eq!(store.buf.as_ptr(), ptr);
        assert!(store.buf.iter().all(|&b| b == 0x5A));
        unsafe { release_shared(shared) };
        assert_eq!(pool.idle_len(), 1, "the last release returns it");
        drop(next);
        assert_eq!(pool.idle_len(), 2);
        // Released after its pool is gone: freed, nothing else.
        let lone = {
            let pool = RawFramePool::new(1);
            let p = pool.copy_slice(&[1u8; 64]);
            p.share_raw().unwrap()
        };
        unsafe { release_shared(lone) };
    }
}
