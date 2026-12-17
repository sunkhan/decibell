//! Linux host input injector — Wayland only (`org.freedesktop.portal.RemoteDesktop`).
//!
//! X11 sessions are intentionally unsupported as hosts (owner decision 2026-12-13);
//! X11 clients can still act as viewers and request control of another host's stream.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use zbus::blocking::{Connection, Proxy};
use zbus::proxy::CacheProperties;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use super::protocol::{
    KeyTransition, MouseButtonTransition, StateDiff, MOUSE_BTN_LEFT, MOUSE_BTN_MIDDLE,
    MOUSE_BTN_RIGHT, MOUSE_BTN_X1, MOUSE_BTN_X2,
};

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

/// Linux input-event-codes.h pointer buttons.
const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;
const BTN_MIDDLE: i32 = 0x112;
const BTN_SIDE: i32 = 0x113;
const BTN_EXTRA: i32 = 0x114;

/// RemoteDesktop device bitmask (XDG Desktop Portal spec).
const DEVICE_KEYBOARD: u32 = 1;
const DEVICE_POINTER: u32 = 2;

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_token(prefix: &str) -> String {
    let n = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("decibell_{}_{}_{}", prefix, std::process::id(), n)
}

pub fn is_wayland_session() -> bool {
    let set = |v: &str| std::env::var_os(v).is_some_and(|s| !s.is_empty());
    if set("WAYLAND_DISPLAY") {
        return true;
    }
    std::env::var("XDG_SESSION_TYPE")
        .map(|s| s.eq_ignore_ascii_case("wayland"))
        .unwrap_or(false)
}

/// Optional coupled PipeWire stream node + dimensions from a combined
/// `RemoteDesktop` + `ScreenCast` portal session, used for exact
/// `NotifyPointerMotionAbsolute`.
#[derive(Debug, Clone)]
pub struct WaylandPortalContext {
    pub stream_node_id: u32,
    pub stream_width: u32,
    pub stream_height: u32,
}

/// Live coupled `RemoteDesktop` + `ScreenCast` portal session created by
/// `capture_pipewire` when streaming with remote control enabled on Wayland.
///
/// Reusing the same D-Bus `Connection` (identical unique bus name) and
/// `session_path` is required by the XDG Desktop Portal spec for
/// `NotifyPointerMotionAbsolute(session, options, stream_node_id, x, y)`.
#[derive(Clone)]
pub struct WaylandPortalSession {
    pub conn: Connection,
    pub session_path: OwnedObjectPath,
    pub stream_ctx: WaylandPortalContext,
}

fn build_portal_proxy<'a>(
    conn: &Connection,
    path: &'a str,
    interface: &'a str,
) -> Result<Proxy<'a>, String> {
    zbus::blocking::proxy::Builder::<Proxy<'a>>::new(conn)
        .destination(PORTAL_BUS)
        .map_err(|e| format!("{interface} destination failed: {e}"))?
        .path(path)
        .map_err(|e| format!("{interface} path failed: {e}"))?
        .interface(interface)
        .map_err(|e| format!("{interface} interface failed: {e}"))?
        .cache_properties(CacheProperties::No)
        .build()
        .map_err(|e| format!("{interface} proxy build failed: {e}"))
}

pub struct PlatformInjector {
    conn: Connection,
    proxy: Proxy<'static>,
    session_path: OwnedObjectPath,
    /// True when this injector opened its own standalone `RemoteDesktop` session
    /// (and therefore must close it on drop). False when borrowing a coupled
    /// `RemoteDesktop` + `ScreenCast` session owned by the active screen capture.
    owns_session: bool,
    stream_ctx: Option<WaylandPortalContext>,
    fallback_size: (f64, f64),
    last_abs: Option<(f64, f64)>,
}

impl PlatformInjector {
    pub fn new(
        coupled: Option<WaylandPortalSession>,
        fallback_size: Option<(u32, u32)>,
    ) -> Result<Self, String> {
        if !is_wayland_session() {
            return Err("Hosting remote control on Linux requires a Wayland session".into());
        }
        let fallback = fallback_size
            .filter(|&(w, h)| w > 0 && h > 0)
            .map(|(w, h)| (w as f64, h as f64))
            .unwrap_or((1920.0, 1080.0));
        if let Some(session) = coupled {
            let proxy = build_portal_proxy(&session.conn, PORTAL_PATH, REMOTE_DESKTOP_IFACE)?;
            log::info!(
                "[remote-input] reusing coupled Wayland RemoteDesktop+ScreenCast portal session (node={}, logical={}x{})",
                session.stream_ctx.stream_node_id,
                session.stream_ctx.stream_width,
                session.stream_ctx.stream_height,
            );
            return Ok(Self {
                conn: session.conn,
                proxy,
                session_path: session.session_path,
                owns_session: false,
                stream_ctx: Some(session.stream_ctx),
                fallback_size: fallback,
                last_abs: None,
            });
        }
        let conn = Connection::session()
            .map_err(|e| format!("Failed to connect to session D-Bus: {e}"))?;
        let proxy = build_portal_proxy(&conn, PORTAL_PATH, REMOTE_DESKTOP_IFACE)?;
        let session_path = open_remote_desktop_session(&conn, &proxy)?;
        Ok(Self {
            conn,
            proxy,
            session_path,
            owns_session: true,
            stream_ctx: None,
            fallback_size: fallback,
            last_abs: None,
        })
    }

    pub fn set_stream_context(&mut self, ctx: Option<WaylandPortalContext>) {
        self.stream_ctx = ctx;
    }

    /// Wayland portals do not expose foreign window focus to unprivileged apps;
    /// the compositor's own consent dialog governs the session.
    pub fn is_focus_allowed(&self) -> bool {
        true
    }

    pub fn is_uipi_blocked(&mut self) -> bool {
        false
    }

    pub fn apply_diff(&mut self, diff: &StateDiff) {
        let empty: HashMap<&str, Value<'_>> = HashMap::new();

        for &tr in &diff.keys {
            let (evdev, state) = match tr {
                KeyTransition::Down(k) => (k as i32, 1u32),
                KeyTransition::Up(k) => (k as i32, 0u32),
            };
            let _ = self.proxy.call_noreply(
                "NotifyKeyboardKeycode",
                &(&self.session_path, &empty, evdev, state),
            );
        }

        if let Some((relative, x, y)) = diff.mouse_move {
            if relative {
                self.last_abs = None;
                if x != 0 || y != 0 {
                    let _ = self.proxy.call_noreply(
                        "NotifyPointerMotion",
                        &(&self.session_path, &empty, x as f64, y as f64),
                    );
                }
            } else if let Some(ctx) = &self.stream_ctx {
                if ctx.stream_node_id != 0 && ctx.stream_width > 0 && ctx.stream_height > 0 {
                    let max_x = ctx.stream_width.saturating_sub(1) as f64;
                    let max_y = ctx.stream_height.saturating_sub(1) as f64;
                    let fx = (x.clamp(0, 32767) as f64 / 32767.0) * max_x;
                    let fy = (y.clamp(0, 32767) as f64 / 32767.0) * max_y;
                    let _ = self.proxy.call_noreply(
                        "NotifyPointerMotionAbsolute",
                        &(&self.session_path, &empty, ctx.stream_node_id, fx, fy),
                    );
                }
            } else {
                // Standalone RemoteDesktop session without coupled stream node:
                // convert normalized position deltas into relative pointer motion
                // scaled to the active stream's logical/captured dimensions.
                let fx = x.clamp(0, 32767) as f64;
                let fy = y.clamp(0, 32767) as f64;
                if let Some((lx, ly)) = self.last_abs {
                    let (fw, fh) = self.fallback_size;
                    let dx = (fx - lx) * (fw / 32767.0);
                    let dy = (fy - ly) * (fh / 32767.0);
                    if dx.abs() > 0.01 || dy.abs() > 0.01 {
                        let _ = self.proxy.call_noreply(
                            "NotifyPointerMotion",
                            &(&self.session_path, &empty, dx, dy),
                        );
                    }
                }
                self.last_abs = Some((fx, fy));
            }
        }

        for &mb in &diff.mouse_buttons {
            let (mask, state) = match mb {
                MouseButtonTransition::Down(m) => (m, 1u32),
                MouseButtonTransition::Up(m) => (m, 0u32),
            };
            let btn = match mask {
                MOUSE_BTN_LEFT => BTN_LEFT,
                MOUSE_BTN_RIGHT => BTN_RIGHT,
                MOUSE_BTN_MIDDLE => BTN_MIDDLE,
                MOUSE_BTN_X1 => BTN_SIDE,
                MOUSE_BTN_X2 => BTN_EXTRA,
                _ => continue,
            };
            let _ = self.proxy.call_noreply(
                "NotifyPointerButton",
                &(&self.session_path, &empty, btn, state),
            );
        }

        if let Some((wx, wy)) = diff.wheel {
            if wy != 0 {
                // Portal discrete vertical axis: positive = scroll down, opposite of Win32 WHEEL_DELTA.
                let steps = -(wy as i32) / 120;
                if steps != 0 {
                    let _ = self.proxy.call_noreply(
                        "NotifyPointerAxisDiscrete",
                        &(&self.session_path, &empty, 0u32, steps),
                    );
                }
            }
            if wx != 0 {
                let steps = (wx as i32) / 120;
                if steps != 0 {
                    let _ = self.proxy.call_noreply(
                        "NotifyPointerAxisDiscrete",
                        &(&self.session_path, &empty, 1u32, steps),
                    );
                }
            }
        }
    }
}

impl Drop for PlatformInjector {
    fn drop(&mut self) {
        if !self.owns_session {
            return;
        }
        if let Ok(proxy) = build_portal_proxy(
            &self.conn,
            self.session_path.as_str(),
            "org.freedesktop.portal.Session",
        ) {
            let _ = proxy.call_noreply("Close", &());
        }
    }
}

fn portal_request(
    conn: &Connection,
    method: &str,
    build_call: impl FnOnce(&str) -> zbus::Result<OwnedObjectPath>,
) -> Result<HashMap<String, OwnedValue>, String> {
    let token = next_token(method);
    let unique = conn
        .unique_name()
        .ok_or_else(|| "D-Bus connection has no unique name".to_string())?;
    let sender = unique.as_str().trim_start_matches(':').replace('.', "_");
    let expected_path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");

    let req_proxy = build_portal_proxy(conn, expected_path.as_str(), REQUEST_IFACE)
        .map_err(|e| format!("RemoteDesktop request proxy failed: {e}"))?;
    let mut responses = req_proxy
        .receive_signal("Response")
        .map_err(|e| format!("RemoteDesktop Response signal subscribe failed: {e}"))?;

    let _actual_path = build_call(&token)
        .map_err(|e| format!("RemoteDesktop.{method} call failed: {e}"))?;

    let msg = responses
        .next()
        .ok_or_else(|| format!("RemoteDesktop.{method} closed without Response"))?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg
        .body()
        .deserialize()
        .map_err(|e| format!("RemoteDesktop.{method} response parse failed: {e}"))?;
    if code != 0 {
        return Err(format!("RemoteDesktop.{method} declined or failed (code {code})"));
    }
    Ok(results)
}

fn open_remote_desktop_session(
    conn: &Connection,
    proxy: &Proxy<'_>,
) -> Result<OwnedObjectPath, String> {
    let session_token = next_token("rd_session");
    let create_res = portal_request(conn, "CreateSession", |handle_token| {
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("handle_token", Value::from(handle_token));
        opts.insert("session_handle_token", Value::from(session_token.as_str()));
        proxy.call("CreateSession", &(opts,))
    })?;

    let session_str: String = create_res
        .get("session_handle")
        .and_then(|v| v.downcast_ref::<&str>().ok().map(str::to_string))
        .ok_or_else(|| "RemoteDesktop.CreateSession returned no session_handle".to_string())?;
    let session_path = OwnedObjectPath::try_from(session_str)
        .map_err(|e| format!("Invalid RemoteDesktop session path: {e}"))?;

    portal_request(conn, "SelectDevices", |handle_token| {
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("handle_token", Value::from(handle_token));
        opts.insert("types", Value::from(DEVICE_KEYBOARD | DEVICE_POINTER));
        proxy.call("SelectDevices", &(&session_path, opts))
    })?;

    portal_request(conn, "Start", |handle_token| {
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("handle_token", Value::from(handle_token));
        proxy.call("Start", &(&session_path, "", opts))
    })?;

    Ok(session_path)
}
