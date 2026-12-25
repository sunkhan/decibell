//! Streamer-side transparent, click-through, capture-excluded desktop overlay
//! for incoming live stream annotations (laser pointers, pen strokes, arrows,
//! highlight boxes, and text callouts).
//!
//! - **Always capture-excluded** (`WDA_EXCLUDEFROMCAPTURE` on Windows) so
//!   viewer annotations never feedback-loop back into the outgoing stream.
//! - **Zero idle cost**: the native overlay window and any Windows `window:`
//!   bounds tracker exist strictly while the user is actively streaming AND
//!   at least one non-hidden annotation is visible on their own stream board.
//!   As soon as the last laser or stroke finishes fading out, the view defers
//!   a notify on `annotations` so [`crate::OverlayManager`] tears the window
//!   down immediately.

use decibell_model::Model;
use decibell_voice::annotations::render_desktop_annotation_layer;
use gpui::{
    App, Bounds, Context, DisplayId, IntoElement, Pixels, Render, Subscription, Window, div,
    prelude::*,
};

use crate::placement::resolve_display;

/// Parsed capture source target from `OwnStream::source_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceTarget {
    /// Display capture (`"screen:<device_index>:0"`).
    Screen(u32),
    /// Window capture (`"window:<hwnd_usize>:0"`).
    Window(usize),
}

/// Resolved monitor + logical GPUI bounds that the annotation overlay covers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureTarget {
    pub display_id: DisplayId,
    pub bounds: Bounds<Pixels>,
    /// `true` when aligned to a specific captured window (needs lightweight
    /// position/size tracking while open so dragging/resizing stays synced).
    pub is_window: bool,
}

/// Parses a Windows `OwnStream::source_id` (`"screen:<idx>:0"` or
/// `"window:<hwnd>:0"`) into a typed [`SourceTarget`].
pub fn parse_source_id(id: &str) -> Option<SourceTarget> {
    let mut parts = id.trim().split(':');
    let kind = parts.next()?;
    let value = parts.next()?;
    match kind {
        "screen" => value.parse::<u32>().ok().map(SourceTarget::Screen),
        "window" => {
            let hwnd = value.parse::<usize>().ok()?;
            (hwnd != 0).then_some(SourceTarget::Window(hwnd))
        }
        _ => None,
    }
}

/// Pure predicate deciding whether the streamer's desktop annotation overlay
/// should currently be open.
///
/// Intentionally independent of the gaming `overlay.enabled` toggle so coders
/// and designers see viewer annotations out of the box while streaming.
pub fn should_show_annotation_overlay(
    supported: bool,
    setting_enabled: bool,
    own_live: bool,
    has_visible_marks: bool,
    edit_canvas_open: bool,
    self_preview_focused: bool,
) -> bool {
    supported
        && setting_enabled
        && own_live
        && has_visible_marks
        && !edit_canvas_open
        && !self_preview_focused
}

/// Resolves the target display and logical bounds for the streamer's active
/// capture source.
///
/// On Windows:
/// - `"screen:<device_index>:0"` maps to the exact captured monitor.
/// - `"window:<hwnd>:0"` maps to the captured window's visible DWM frame rect
///   on its current monitor (returns `None` while the captured window is
///   minimized, hidden, or closed).
/// - Anything else falls back to the configured overlay monitor or primary display.
///
/// On Linux / other platforms: covers the resolved display output.
pub fn resolve_capture_target(
    source_id: Option<&str>,
    fallback_monitor: Option<&str>,
    cx: &App,
) -> Option<CaptureTarget> {
    #[cfg(windows)]
    {
        if let Some(target) = source_id.and_then(parse_source_id) {
            match target {
                SourceTarget::Window(hwnd) => {
                    return windows_platform::resolve_window_target(hwnd, fallback_monitor, cx);
                }
                SourceTarget::Screen(device_index) => {
                    if let Some(found) = windows_platform::resolve_screen_target(device_index, cx) {
                        return Some(found);
                    }
                }
            }
        }
    }
    #[cfg(not(windows))]
    let _ = source_id;

    let display = resolve_display(fallback_monitor, cx)?;
    Some(CaptureTarget {
        display_id: display.id(),
        bounds: display.bounds(),
        is_window: false,
    })
}

/// Transparent full-frame annotation renderer hosted inside the streamer's
/// click-through, capture-excluded overlay window.
pub struct AnnotationOverlayView {
    _subs: Vec<Subscription>,
}

impl AnnotationOverlayView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let subs = vec![
            cx.observe(&model.live.voice.annotations, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.session, |_, _, cx| cx.notify()),
            cx.observe(&model.auth, |_, _, cx| cx.notify()),
        ];
        Self { _subs: subs }
    }
}

impl Render for AnnotationOverlayView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let me = model.auth.read(cx).uid;
        let vp = window.viewport_size();
        let vw = f32::from(vp.width).max(1.0);
        let vh = f32::from(vp.height).max(1.0);

        let frame = render_desktop_annotation_layer(me, (vw, vh), cx);
        if frame.became_empty {
            let annotations = model.live.voice.annotations.clone();
            window.defer(cx, move |_, cx| {
                annotations.update(cx, |_, cx| cx.notify());
            });
        }

        div().size_full().relative().children(frame.element)
    }
}

#[cfg(windows)]
mod windows_platform {
    use std::ffi::c_void;

    use gpui::{App, Bounds, DisplayId, point, px, size};
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
    use windows::Win32::Graphics::Gdi::{
        DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors,
        GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW,
        MonitorFromWindow,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, IsIconic, IsWindow, IsWindowVisible, USER_DEFAULT_SCREEN_DPI,
    };
    use windows::core::{BOOL, PCWSTR};

    use super::CaptureTarget;
    use crate::placement::resolve_display;

    fn same_wide_name(left: &[u16], right: &[u16]) -> bool {
        let end = |name: &[u16]| name.iter().position(|&unit| unit == 0).unwrap_or(name.len());
        left[..end(left)] == right[..end(right)]
    }

    fn monitor_scale_factor(monitor: HMONITOR) -> f32 {
        let mut dpi_x: u32 = 0;
        let mut dpi_y: u32 = 0;
        let ok = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
            .is_ok();
        if ok && dpi_x > 0 {
            dpi_x as f32 / USER_DEFAULT_SCREEN_DPI as f32
        } else {
            1.0
        }
    }

    pub(super) fn resolve_screen_target(device_index: u32, cx: &App) -> Option<CaptureTarget> {
        let mut device = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), device_index, &mut device, 0) }.as_bool() {
            return None;
        }
        if !device.StateFlags.contains(DISPLAY_DEVICE_ACTIVE) {
            return None;
        }

        unsafe extern "system" fn collect(
            monitor: HMONITOR,
            _dc: HDC,
            _rect: *mut RECT,
            data: LPARAM,
        ) -> BOOL {
            let monitors = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
            monitors.push(monitor);
            BOOL(1)
        }

        let mut handles: Vec<HMONITOR> = Vec::new();
        let _ = unsafe {
            EnumDisplayMonitors(None, None, Some(collect), LPARAM(&raw mut handles as isize))
        };

        let target_monitor = handles.into_iter().find(|&monitor| {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()) }.as_bool()
                && same_wide_name(&info.szDevice, &device.DeviceName)
        })?;

        let target_id = DisplayId::new(target_monitor.0 as u64);
        let display = cx.displays().into_iter().find(|d| d.id() == target_id)?;
        Some(CaptureTarget {
            display_id: display.id(),
            bounds: display.bounds(),
            is_window: false,
        })
    }

    pub(super) fn resolve_window_target(
        raw_hwnd: usize,
        fallback_monitor: Option<&str>,
        cx: &App,
    ) -> Option<CaptureTarget> {
        let hwnd = HWND(raw_hwnd as *mut c_void);
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool()
            || !unsafe { IsWindowVisible(hwnd) }.as_bool()
            || unsafe { IsIconic(hwnd) }.as_bool()
        {
            return None;
        }

        let mut rect = RECT::default();
        let got_dwm = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut rect).cast::<c_void>(),
                std::mem::size_of::<RECT>() as u32,
            )
        }
        .is_ok();
        if !got_dwm && unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return None;
        }

        let width_px = rect.right - rect.left;
        let height_px = rect.bottom - rect.top;
        if width_px <= 0 || height_px <= 0 {
            return None;
        }

        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let scale = if !monitor.is_invalid() {
            monitor_scale_factor(monitor)
        } else {
            1.0
        };
        let key = (
            raw_hwnd,
            monitor.0 as usize,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            scale.to_bits(),
        );
        thread_local! {
            static LAST_WINDOW_TARGET: std::cell::RefCell<
                Option<((usize, usize, i32, i32, i32, i32, u32), Option<String>, CaptureTarget)>,
            > = const { std::cell::RefCell::new(None) };
        }
        if let Some(cached_target) = LAST_WINDOW_TARGET.with(|c| {
            let guard = c.borrow();
            guard.as_ref().and_then(|(cached_key, cached_fb, target)| {
                (*cached_key == key && cached_fb.as_deref() == fallback_monitor).then_some(*target)
            })
        }) {
            return Some(cached_target);
        }

        let display_id = if !monitor.is_invalid() {
            let candidate = DisplayId::new(monitor.0 as u64);
            if cx.displays().iter().any(|d| d.id() == candidate) {
                candidate
            } else {
                resolve_display(fallback_monitor, cx)?.id()
            }
        } else {
            resolve_display(fallback_monitor, cx)?.id()
        };

        let bounds = Bounds::new(
            point(
                px((rect.left as f32 / scale).round()),
                px((rect.top as f32 / scale).round()),
            ),
            size(
                px((width_px as f32 / scale).round().max(1.0)),
                px((height_px as f32 / scale).round().max(1.0)),
            ),
        );

        let target = CaptureTarget {
            display_id,
            bounds,
            is_window: true,
        };
        LAST_WINDOW_TARGET.with(|c| {
            *c.borrow_mut() = Some((key, fallback_monitor.map(str::to_string), target));
        });
        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_source_id_handles_screen_window_and_invalid() {
        assert_eq!(parse_source_id("screen:0:0"), Some(SourceTarget::Screen(0)));
        assert_eq!(parse_source_id("screen:2:0"), Some(SourceTarget::Screen(2)));
        assert_eq!(
            parse_source_id("window:123456:0"),
            Some(SourceTarget::Window(123_456))
        );
        assert_eq!(parse_source_id("window:0:0"), None);
        assert_eq!(parse_source_id("screen:abc:0"), None);
        assert_eq!(parse_source_id("portal:42"), None);
        assert_eq!(parse_source_id(""), None);
    }

    #[test]
    fn should_show_annotation_overlay_gates_every_condition() {
        assert!(should_show_annotation_overlay(
            true, true, true, true, false, false
        ));
        assert!(!should_show_annotation_overlay(
            false, true, true, true, false, false
        ));
        assert!(!should_show_annotation_overlay(
            true, false, true, true, false, false
        ));
        assert!(!should_show_annotation_overlay(
            true, true, false, true, false, false
        ));
        assert!(!should_show_annotation_overlay(
            true, true, true, false, false, false
        ));
        assert!(!should_show_annotation_overlay(
            true, true, true, true, true, false
        ));
        assert!(!should_show_annotation_overlay(
            true, true, true, true, false, true
        ));
    }
}
