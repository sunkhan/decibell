//! Safe Rust interface to macOS ScreenCaptureKit (`sck_shim.m`) and TCC permissions:
//! - Screen Recording & Microphone TCC permission checks + clear user guidance.
//! - Display & window enumeration with hardware thumbnails & 32×32 BGRA app icons.
//! - Running audio-app enumeration with owning-window detection.
//! - Zero-copy `IOSurface`-backed `CVPixelBuffer` (`420v`) video capture (`SckVideoCapture`).
//! - Dedicated 48 kHz stereo system/per-app audio capture (`SckAudioCapture`).

#![cfg(target_os = "macos")]

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

use super::capture::AudioFrame;
use super::encoder_videotoolbox::{CVPixelBufferRef, RetainedPixelBuffer};
use super::source_id::{self, CaptureTarget};
use super::stream_audio_filter::{
    StreamAudioCapture, StreamAudioFilter, StreamAudioMode, normalize_identity,
};
use super::stream_counters;

#[repr(C)]
struct DecibellSckVideoHandle {
    _opaque: [u8; 0],
}

#[repr(C)]
struct DecibellSckAudioHandle {
    _opaque: [u8; 0],
}

type WantsIconCb = unsafe extern "C" fn(*mut c_void, *const c_char) -> bool;
type SourceCb = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const c_char,
    bool,
    u32,
    u32,
    *const u8,
    u32,
    u32,
    *const u8,
);
type AudioAppCb = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, u32, bool);
type VideoFrameCb = unsafe extern "C" fn(*mut c_void, CVPixelBufferRef, u32, u32, u64);
type StreamStopCb = unsafe extern "C" fn(*mut c_void, bool, *const c_char);
type AudioPcmCb = unsafe extern "C" fn(*mut c_void, *const f32, usize, u32);
type MicRequestCb = unsafe extern "C" fn(*mut c_void, bool);

unsafe extern "C" {
    fn decibell_tcc_screen_preflight() -> bool;
    fn decibell_tcc_screen_request() -> bool;
    fn decibell_tcc_mic_status() -> i32;
    fn decibell_tcc_mic_request(cb: MicRequestCb, ctx: *mut c_void);

    fn decibell_sck_list_sources(
        screen_thumbs: bool,
        window_thumbs: bool,
        wants_icon: WantsIconCb,
        on_source: SourceCb,
        ctx: *mut c_void,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> bool;

    fn decibell_sck_list_audio_apps(
        target_window_id: u64,
        on_app: AudioAppCb,
        ctx: *mut c_void,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> bool;

    fn decibell_sck_video_start(
        is_window: bool,
        target_id: u64,
        req_width: u32,
        req_height: u32,
        fps: u32,
        include_cursor: bool,
        frame_cb: VideoFrameCb,
        stop_cb: StreamStopCb,
        ctx: *mut c_void,
        out_width: *mut u32,
        out_height: *mut u32,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> *mut DecibellSckVideoHandle;

    fn decibell_sck_video_update_config(
        handle: *mut DecibellSckVideoHandle,
        width: u32,
        height: u32,
        fps: u32,
        include_cursor: bool,
    ) -> bool;

    fn decibell_sck_video_stop(handle: *mut DecibellSckVideoHandle);

    fn decibell_sck_audio_start(
        mode: i32,
        app_ids: *const *const c_char,
        app_count: usize,
        audio_cb: AudioPcmCb,
        ctx: *mut c_void,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> *mut DecibellSckAudioHandle;

    fn decibell_sck_audio_set_filter(
        handle: *mut DecibellSckAudioHandle,
        mode: i32,
        app_ids: *const *const c_char,
        app_count: usize,
    ) -> bool;

    fn decibell_sck_audio_stop(handle: *mut DecibellSckAudioHandle);
}

// ── TCC Permissions ──────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicTccStatus {
    NotDetermined,
    Restricted,
    Denied,
    Authorized,
}

/// Non-prompting check for macOS Screen & System Audio Recording permission.
pub fn preflight_screen_capture_access() -> bool {
    unsafe { decibell_tcc_screen_preflight() }
}

/// Requests macOS Screen & System Audio Recording permission (prompts once if undecided).
pub fn request_screen_capture_access() -> bool {
    unsafe { decibell_tcc_screen_request() }
}

/// Actionable user-facing message when Screen Recording permission has not been granted.
pub fn screen_recording_permission_message() -> String {
    "Screen Recording permission is required on macOS. Enable Decibell in System Settings → Privacy & Security → Screen & System Audio Recording, then restart Decibell.".to_string()
}

/// Current macOS Microphone TCC status (non-prompting).
pub fn microphone_tcc_status() -> MicTccStatus {
    match unsafe { decibell_tcc_mic_status() } {
        0 => MicTccStatus::NotDetermined,
        1 => MicTccStatus::Restricted,
        2 => MicTccStatus::Denied,
        _ => MicTccStatus::Authorized,
    }
}

/// Requests Microphone permission if undetermined; returns whether granted.
pub fn request_microphone_access() -> bool {
    match microphone_tcc_status() {
        MicTccStatus::Authorized => return true,
        MicTccStatus::Denied | MicTccStatus::Restricted => return false,
        MicTccStatus::NotDetermined => {}
    }
    let (tx, rx) = mpsc::sync_channel::<bool>(1);
    let boxed = Box::into_raw(Box::new(tx));
    unsafe extern "C" fn cb(ctx: *mut c_void, granted: bool) {
        if !ctx.is_null() {
            let tx = unsafe { Box::from_raw(ctx as *mut SyncSender<bool>) };
            let _ = tx.try_send(granted);
        }
    }
    unsafe { decibell_tcc_mic_request(cb, boxed.cast()) };
    rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap_or(false)
}

// ── Source Enumeration (shared by decibell-voice/src/sources/macos.rs) ──────

#[derive(Clone, Debug)]
pub struct SckBitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct SckListedSource {
    pub id: String,
    pub name: String,
    pub is_screen: bool,
    pub thumbnail: Option<SckBitmap>,
    pub icon: Option<SckBitmap>,
}

static SCREEN_RECORDING_PROMPTED: AtomicBool = AtomicBool::new(false);

pub fn list_sources(
    screen_thumbs: bool,
    window_thumbs: bool,
    wants_icon: &dyn Fn(&str) -> bool,
) -> Result<Vec<SckListedSource>, String> {
    if !preflight_screen_capture_access() {
        // Trigger the macOS TCC Screen Recording prompt at most once per process so the
        // Go Live source-picker poll never spams the user when permission is denied.
        if !SCREEN_RECORDING_PROMPTED.swap(true, Ordering::AcqRel) {
            let _ = request_screen_capture_access();
        }
        if !preflight_screen_capture_access() {
            return Err(screen_recording_permission_message());
        }
    }

    struct ListCtx<'a> {
        wants_icon: &'a dyn Fn(&str) -> bool,
        out: Vec<SckListedSource>,
    }

    unsafe extern "C" fn wants_icon_trampoline(ctx: *mut c_void, id: *const c_char) -> bool {
        if ctx.is_null() || id.is_null() {
            return false;
        }
        let state = unsafe { &*(ctx as *const ListCtx<'_>) };
        let Ok(s) = unsafe { CStr::from_ptr(id) }.to_str() else {
            return false;
        };
        (state.wants_icon)(s)
    }

    unsafe extern "C" fn on_source_trampoline(
        ctx: *mut c_void,
        id: *const c_char,
        name: *const c_char,
        is_screen: bool,
        tw: u32,
        th: u32,
        thumb_ptr: *const u8,
        iw: u32,
        ih: u32,
        icon_ptr: *const u8,
    ) {
        if ctx.is_null() || id.is_null() || name.is_null() {
            return;
        }
        let state = unsafe { &mut *(ctx as *mut ListCtx<'_>) };
        let id_str = unsafe { CStr::from_ptr(id) }.to_string_lossy().into_owned();
        let name_str = unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned();
        let thumbnail = if !thumb_ptr.is_null() && tw > 0 && th > 0 {
            let len = (tw as usize) * (th as usize) * 4;
            let bytes = unsafe { std::slice::from_raw_parts(thumb_ptr, len) }.to_vec();
            Some(SckBitmap {
                width: tw,
                height: th,
                bgra: bytes,
            })
        } else {
            None
        };
        let icon = if !icon_ptr.is_null() && iw > 0 && ih > 0 {
            let len = (iw as usize) * (ih as usize) * 4;
            let bytes = unsafe { std::slice::from_raw_parts(icon_ptr, len) }.to_vec();
            Some(SckBitmap {
                width: iw,
                height: ih,
                bgra: bytes,
            })
        } else {
            None
        };
        state.out.push(SckListedSource {
            id: id_str,
            name: name_str,
            is_screen,
            thumbnail,
            icon,
        });
    }

    let mut list_ctx = ListCtx {
        wants_icon,
        out: Vec::new(),
    };
    let mut err_buf = [0 as c_char; 512];
    let ok = unsafe {
        decibell_sck_list_sources(
            screen_thumbs,
            window_thumbs,
            wants_icon_trampoline,
            on_source_trampoline,
            (&mut list_ctx as *mut ListCtx<'_>).cast(),
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    if !ok {
        let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        return Err(if msg.is_empty() {
            screen_recording_permission_message()
        } else {
            msg
        });
    }
    Ok(list_ctx.out)
}

// ── Running Audio Apps Enumeration ───────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct SckAudioApp {
    pub id: String,
    pub name: String,
    pub pids: Vec<u32>,
    pub owns_window_source: bool,
}

pub fn list_audio_apps(source_id: Option<&str>) -> Vec<SckAudioApp> {
    if !preflight_screen_capture_access() {
        return Vec::new();
    }
    let window_id = source_id
        .and_then(|s| source_id::parse(s).ok())
        .and_then(|t| match t {
            CaptureTarget::Window(id) => Some(id),
            CaptureTarget::Monitor(_) => None,
        })
        .unwrap_or(0);

    struct AppCtx {
        by_id: BTreeMap<String, SckAudioApp>,
    }

    unsafe extern "C" fn on_app(
        ctx: *mut c_void,
        ident: *const c_char,
        display_name: *const c_char,
        pid: u32,
        owns_window: bool,
    ) {
        if ctx.is_null() || ident.is_null() || display_name.is_null() {
            return;
        }
        let state = unsafe { &mut *(ctx as *mut AppCtx) };
        let raw_id = unsafe { CStr::from_ptr(ident) }.to_string_lossy();
        let id = normalize_identity(&raw_id);
        if id.is_empty() {
            return;
        }
        let name = unsafe { CStr::from_ptr(display_name) }
            .to_string_lossy()
            .into_owned();
        let entry = state.by_id.entry(id.clone()).or_insert_with(|| SckAudioApp {
            id,
            name,
            pids: Vec::new(),
            owns_window_source: false,
        });
        if !entry.pids.contains(&pid) {
            entry.pids.push(pid);
        }
        entry.owns_window_source |= owns_window;
    }

    let mut ctx = AppCtx {
        by_id: BTreeMap::new(),
    };
    let mut err_buf = [0 as c_char; 256];
    let ok = unsafe {
        decibell_sck_list_audio_apps(
            window_id,
            on_app,
            (&mut ctx as *mut AppCtx).cast(),
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    if !ok {
        return Vec::new();
    }
    let mut apps: Vec<SckAudioApp> = ctx.by_id.into_values().collect();
    apps.sort_by(|a, b| {
        b.owns_window_source
            .cmp(&a.owns_window_source)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    apps
}

// ── Zero-Copy Video Capture ──────────────────────────────────────────────────

/// Why a ScreenCaptureKit stream ended on its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SckCaptureEnd {
    SourceGone(String),
    Failed(String),
}

#[derive(Default)]
pub struct SckCaptureEndSlot(Mutex<Option<SckCaptureEnd>>);

impl SckCaptureEndSlot {
    pub fn record(&self, end: SckCaptureEnd) {
        if let Ok(mut guard) = self.0.lock() {
            if matches!(*guard, Some(SckCaptureEnd::SourceGone(_))) {
                return;
            }
            *guard = Some(end);
        }
    }

    pub fn take(&self) -> Option<SckCaptureEnd> {
        self.0.lock().ok().and_then(|mut g| g.take())
    }
}

pub struct SckVideoFrame {
    pub pixel_buffer: RetainedPixelBuffer,
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
}

struct VideoCallbackCtx {
    tx: SyncSender<SckVideoFrame>,
    end: Arc<SckCaptureEndSlot>,
}

unsafe extern "C" fn video_frame_trampoline(
    ctx: *mut c_void,
    pb_raw: CVPixelBufferRef,
    width: u32,
    height: u32,
    timestamp_us: u64,
) {
    let Some(pixel_buffer) = (unsafe { RetainedPixelBuffer::from_retained(pb_raw) }) else {
        return;
    };
    if ctx.is_null() {
        return;
    }
    let state = unsafe { &*(ctx as *const VideoCallbackCtx) };
    let frame = SckVideoFrame {
        pixel_buffer,
        width,
        height,
        timestamp_us,
    };
    match state.tx.try_send(frame) {
        Ok(()) => stream_counters::captured(width, height),
        Err(TrySendError::Full(_)) => stream_counters::capture_skipped(),
        Err(TrySendError::Disconnected(_)) => {}
    }
}

unsafe extern "C" fn video_stop_trampoline(
    ctx: *mut c_void,
    is_source_gone: bool,
    reason: *const c_char,
) {
    if ctx.is_null() {
        return;
    }
    let state = unsafe { &*(ctx as *const VideoCallbackCtx) };
    let msg = if reason.is_null() {
        "Screen capture ended".to_string()
    } else {
        unsafe { CStr::from_ptr(reason) }
            .to_string_lossy()
            .into_owned()
    };
    let end = if is_source_gone {
        SckCaptureEnd::SourceGone(msg)
    } else {
        SckCaptureEnd::Failed(msg)
    };
    state.end.record(end);
}

pub struct SckVideoCapture {
    handle: *mut DecibellSckVideoHandle,
    ctx_ptr: *mut VideoCallbackCtx,
    pub source_width: u32,
    pub source_height: u32,
}

unsafe impl Send for SckVideoCapture {}

impl SckVideoCapture {
    /// Starts zero-copy ScreenCaptureKit video capture (`420v` NV12 `CVPixelBuffer`s).
    pub fn start(
        source_id: &str,
        req_width: u32,
        req_height: u32,
        fps: u32,
        include_cursor: bool,
    ) -> Result<(Self, Receiver<SckVideoFrame>, Arc<SckCaptureEndSlot>), String> {
        if !preflight_screen_capture_access() {
            let _ = request_screen_capture_access();
            if !preflight_screen_capture_access() {
                return Err(screen_recording_permission_message());
            }
        }
        let target = source_id::parse(source_id).map_err(|e| format!("Invalid source id: {e:?}"))?;
        let (is_window, target_id) = match target {
            CaptureTarget::Monitor(id) => (false, id as u64),
            CaptureTarget::Window(id) => (true, id),
        };

        let (tx, rx) = mpsc::sync_channel::<SckVideoFrame>(2);
        let end = Arc::new(SckCaptureEndSlot::default());
        let ctx_ptr = Box::into_raw(Box::new(VideoCallbackCtx {
            tx,
            end: Arc::clone(&end),
        }));

        let mut out_w: u32 = 0;
        let mut out_h: u32 = 0;
        let mut err_buf = [0 as c_char; 512];
        let handle = unsafe {
            decibell_sck_video_start(
                is_window,
                target_id,
                req_width,
                req_height,
                fps.max(1),
                include_cursor,
                video_frame_trampoline,
                video_stop_trampoline,
                ctx_ptr.cast(),
                &mut out_w,
                &mut out_h,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if handle.is_null() {
            unsafe { drop(Box::from_raw(ctx_ptr)) };
            let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            return Err(if msg.is_empty() {
                "Failed to start ScreenCaptureKit video capture".to_string()
            } else {
                msg
            });
        }
        Ok((
            Self {
                handle,
                ctx_ptr,
                source_width: out_w,
                source_height: out_h,
            },
            rx,
            end,
        ))
    }

    pub fn update_config(&mut self, width: u32, height: u32, fps: u32, include_cursor: bool) -> bool {
        if self.handle.is_null() {
            return false;
        }
        unsafe { decibell_sck_video_update_config(self.handle, width, height, fps, include_cursor) }
    }
}

impl Drop for SckVideoCapture {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // Stops the SCStream and drains its serial callback queue synchronously.
            unsafe { decibell_sck_video_stop(self.handle) };
            self.handle = std::ptr::null_mut();
        }
        if !self.ctx_ptr.is_null() {
            unsafe { drop(Box::from_raw(self.ctx_ptr)) };
            self.ctx_ptr = std::ptr::null_mut();
        }
    }
}

// ── Dedicated Stream Audio Capture ───────────────────────────────────────────

struct AudioCallbackCtx {
    tx: SyncSender<AudioFrame>,
}

unsafe extern "C" fn audio_pcm_trampoline(
    ctx: *mut c_void,
    interleaved: *const f32,
    sample_count: usize,
    sample_rate: u32,
) {
    if ctx.is_null() || interleaved.is_null() || sample_count == 0 {
        return;
    }
    let state = unsafe { &*(ctx as *const AudioCallbackCtx) };
    let data = unsafe { std::slice::from_raw_parts(interleaved, sample_count) }.to_vec();
    let _ = state.tx.try_send(AudioFrame {
        data,
        channels: 2,
        sample_rate,
    });
}

fn filter_mode_i32(mode: StreamAudioMode) -> i32 {
    match mode {
        StreamAudioMode::All => 0,
        StreamAudioMode::Selected => 1,
        StreamAudioMode::AllExcept => 2,
    }
}

pub struct SckAudioCapture {
    handle: Mutex<*mut DecibellSckAudioHandle>,
    ctx_ptr: *mut AudioCallbackCtx,
}

unsafe impl Send for SckAudioCapture {}
unsafe impl Sync for SckAudioCapture {}

impl SckAudioCapture {
    pub fn start(filter: &StreamAudioFilter) -> Result<(Self, Receiver<AudioFrame>), String> {
        if !preflight_screen_capture_access() {
            return Err(screen_recording_permission_message());
        }
        let (tx, rx) = mpsc::sync_channel::<AudioFrame>(16);
        let ctx_ptr = Box::into_raw(Box::new(AudioCallbackCtx { tx }));

        let c_apps: Vec<CString> = filter
            .apps
            .iter()
            .filter_map(|a| CString::new(a.as_str()).ok())
            .collect();
        let ptrs: Vec<*const c_char> = c_apps.iter().map(|s| s.as_ptr()).collect();
        let mut err_buf = [0 as c_char; 512];
        let handle = unsafe {
            decibell_sck_audio_start(
                filter_mode_i32(filter.mode),
                ptrs.as_ptr(),
                ptrs.len(),
                audio_pcm_trampoline,
                ctx_ptr.cast(),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if handle.is_null() {
            unsafe { drop(Box::from_raw(ctx_ptr)) };
            let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            return Err(if msg.is_empty() {
                "Failed to start ScreenCaptureKit audio capture".to_string()
            } else {
                msg
            });
        }
        Ok((
            Self {
                handle: Mutex::new(handle),
                ctx_ptr,
            },
            rx,
        ))
    }
}

impl StreamAudioCapture for SckAudioCapture {
    fn set_filter(&self, filter: StreamAudioFilter) {
        let Ok(guard) = self.handle.lock() else { return };
        let h = *guard;
        if h.is_null() {
            return;
        }
        let c_apps: Vec<CString> = filter
            .apps
            .iter()
            .filter_map(|a| CString::new(a.as_str()).ok())
            .collect();
        let ptrs: Vec<*const c_char> = c_apps.iter().map(|s| s.as_ptr()).collect();
        unsafe {
            let _ = decibell_sck_audio_set_filter(
                h,
                filter_mode_i32(filter.mode),
                ptrs.as_ptr(),
                ptrs.len(),
            );
        }
    }
}

impl Drop for SckAudioCapture {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.handle.lock() {
            let h = *guard;
            *guard = std::ptr::null_mut();
            drop(guard);
            if !h.is_null() {
                unsafe { decibell_sck_audio_stop(h) };
            }
        }
        if !self.ctx_ptr.is_null() {
            unsafe { drop(Box::from_raw(self.ctx_ptr)) };
            self.ctx_ptr = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcc_checks_do_not_crash() {
        let _screen = preflight_screen_capture_access();
        let _mic = microphone_tcc_status();
        assert!(screen_recording_permission_message().contains("Screen Recording"));
    }
}
