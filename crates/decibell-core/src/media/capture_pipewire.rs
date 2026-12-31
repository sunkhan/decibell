//! PipeWire + XDG ScreenCast portal video capture, revived from the Tauri
//! client for the native Linux stream pipeline (see docs/superpowers/
//! specs/2026-05-15-linux-native-ffmpeg-encoder-design.md). Negotiates
//! DMA-BUF buffers (zero-copy → gpu_interop) where the compositor offers
//! them, falling back to SHM `RawFrame`s otherwise.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::Arc;
use std::time::Instant;

use super::capture::{
    CaptureConfig, CaptureEnd, CaptureEndSlot, CaptureFpsSetter, CaptureOutput, CaptureSource,
    CaptureSourceType, CaptureStopper, DmaBufFrame, RawFrame, RawFramePool,
};

enum PipeWireCmd {
    Quit,
    SetFps(u32),
}
use crate::remote_input::inject_linux::{
    is_wayland_session, WaylandPortalContext, WaylandPortalSession,
};

static PORTAL_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_portal_token(suffix: &str) -> String {
    let n = PORTAL_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("u{}_{}_{}", std::process::id(), n, suffix)
}

/// Pooled CPU capture buffers per PipeWire session: covers 1 in-progress
/// capture copy + 1 queued in `sync_channel(1)` + 1 held as `last_frame` +
/// 1 potentially retained by NVENC's borrowed-frame path so steady-state
/// 120 fps capture never falls back to `malloc`/`mmap` page-fault churn.
const RAW_FRAME_POOL_BUFFERS: usize = 4;

/// "Whatever layout the driver likes": the modifier a producer that cannot
/// allocate LINEAR is offered as the alternative.
const DRM_FORMAT_MOD_INVALID: i64 = 0x00ff_ffff_ffff_ffff;

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";

/// On Linux, screen/window selection is handled by the XDG Desktop Portal.
/// We return a single placeholder entry; the real picker dialog appears
/// when capture starts (triggered by the portal).
pub async fn list_sources() -> Result<Vec<CaptureSource>, String> {
    Ok(vec![CaptureSource {
        id: "portal".to_string(),
        name: "Screen (Portal Picker)".to_string(),
        source_type: CaptureSourceType::Screen,
        width: 0,
        height: 0,
        thumbnail: None,
    }])
}

/// Start capturing via XDG Desktop Portal + PipeWire.
/// This triggers the portal picker dialog (blocking until user selects),
/// then starts a PipeWire capture thread that feeds frames through the channel.
///
/// The capture ends on its own when the source goes away — the portal
/// session is closed (the desktop's "stop sharing" in the KDE/GNOME tray),
/// the shared window closes, the monitor goes, the PipeWire stream breaks —
/// and records why in `CaptureOutput::end` before its frame sender drops,
/// so the encoder thread can end the stream visibly instead of re-encoding
/// the last frame for a source that no longer exists.
pub async fn start_capture(
    _source_id: &str,
    config: &CaptureConfig,
) -> Result<CaptureOutput, String> {
    let config = config.clone();

    // Run portal dialog + PipeWire setup on a blocking thread
    // (portal dialog blocks until user picks a source)
    let (output, watch) = crate::rt::spawn_blocking(move || -> Result<_, String> {
        // Step 1: Portal D-Bus interaction (shows picker dialog).
        // When remote control is allowed on Wayland, open a combined
        // RemoteDesktop + ScreenCast session so NotifyPointerMotionAbsolute
        // maps 1:1 onto the captured stream's logical coordinates.
        let (pw_fd, node_id, logical_size, rd_granted, dbus_conn, session) =
            if config.couple_remote_desktop && is_wayland_session() {
                match portal_coupled_screencast_session(config.include_cursor) {
                    Ok(res) => res,
                    Err(CoupledPortalError::Cancelled(msg)) => return Err(msg),
                    Err(CoupledPortalError::Unsupported(reason)) => {
                        log::warn!(
                            "[capture] coupled RemoteDesktop+ScreenCast portal unavailable ({reason}); falling back to ScreenCast"
                        );
                        let (fd, nid, sz, conn, sess) =
                            portal_screencast_session(config.include_cursor)?;
                        (fd, nid, sz, false, conn, sess)
                    }
                }
            } else {
                let (fd, nid, sz, conn, sess) = portal_screencast_session(config.include_cursor)?;
                (fd, nid, sz, false, conn, sess)
            };

        let rd_conn_clone = rd_granted.then(|| dbus_conn.clone());
        let rd_session_clone = rd_granted.then(|| session.clone());

        // Step 2: Start PipeWire capture on a dedicated thread
        // The D-Bus connection is moved into the thread to keep the portal
        // session alive for the duration of the capture.
        // Queue depth 1: one latest frame ready to hand off while the encoder
        // finishes the previous one, dropping stale SHM frames if the encoder
        // lags. The send is try_send so the capture thread never blocks.
        let (tx, rx) = std::sync::mpsc::sync_channel::<RawFrame>(1);
        // gpu_tx is preserved for symmetry with the existing pipeline
        // wiring but stays empty on Linux now that we don't advertise
        // DMA-BUF — depth=1 is plenty for an unused channel.
        let (gpu_tx, gpu_rx) = std::sync::mpsc::sync_channel::<DmaBufFrame>(1);

        // When target is 0x0 ("source" quality), the actual dimensions aren't
        // known until PipeWire negotiates. Use a oneshot to communicate them back.
        let (dim_tx, dim_rx) = std::sync::mpsc::sync_channel::<(u32, u32)>(1);

        let needs_resolution = config.target_width == 0 || config.target_height == 0;
        let known_dims = (config.target_width, config.target_height);

        // Ending or re-pacing the capture from another thread: messages on
        // this channel run on the PipeWire main loop. A paused stream never
        // runs process(), so it would never notice a dropped frame receiver.
        let (cmd_tx, cmd_rx) = pw::channel::channel::<PipeWireCmd>();
        let target_fps = Arc::new(AtomicU32::new(config.target_fps.clamp(1, 240)));
        let stopper = {
            let tx = cmd_tx.clone();
            CaptureStopper::new(move || {
                let _ = tx.send(PipeWireCmd::Quit);
            })
        };
        let fps_setter = {
            let tx = cmd_tx;
            let tfps = target_fps.clone();
            CaptureFpsSetter::new(move |fps| {
                let clamped = fps.clamp(1, 240);
                tfps.store(clamped, Ordering::Relaxed);
                let _ = tx.send(PipeWireCmd::SetFps(clamped));
            })
        };
        let end = Arc::new(CaptureEndSlot::default());
        // Dropped when the capture thread exits; ends the Session.Closed watch.
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let watch_conn = dbus_conn.inner().clone();

        let thread_end = end.clone();
        let thread_fps = target_fps.clone();
        std::thread::Builder::new()
            .name("decibell-capture".to_string())
            .spawn(move || {
                let _done = done_tx;
                let loop_end = thread_end.clone();
                if let Err(e) = pipewire_capture_loop(
                    pw_fd, node_id, tx, gpu_tx, config, thread_fps, dbus_conn, dim_tx, cmd_rx,
                    loop_end,
                ) {
                    log::warn!("[capture] Capture loop error: {}", e);
                    thread_end.record(CaptureEnd::Failed(e));
                }
            })
            .map_err(|e| format!("Spawn capture thread: {}", e))?;

        // Wait for resolved dimensions from PipeWire format negotiation
        let (width, height) = if needs_resolution {
            match dim_rx.recv_timeout(std::time::Duration::from_secs(10)) {
                Ok(dims) => dims,
                Err(_) => {
                    stopper.stop();
                    return Err("Timeout waiting for PipeWire format negotiation".to_string());
                }
            }
        } else {
            known_dims
        };

        // Hand the coupled RemoteDesktop+ScreenCast session to the remote-input
        // engine so absolute cursor motion targets `node_id` in exact compositor
        // logical coordinates (avoiding relative fallback drift/offsets).
        let effective_logical = logical_size.unwrap_or((width, height));
        crate::remote_input::set_wayland_fallback_size(Some(effective_logical));
        let coupled_session = match (rd_conn_clone, rd_session_clone) {
            (Some(conn), Some(session_path)) => {
                let (stream_width, stream_height) = effective_logical;
                Some(WaylandPortalSession {
                    conn,
                    session_path,
                    stream_ctx: WaylandPortalContext {
                        stream_node_id: node_id,
                        stream_width,
                        stream_height,
                    },
                })
            }
            _ => None,
        };
        crate::remote_input::set_wayland_portal_session(coupled_session);

        let output = CaptureOutput {
            receiver: rx,
            width,
            height,
            gpu_receiver: Some(gpu_rx),
            end: end.clone(),
            stopper: Some(stopper.clone()),
            fps_setter: Some(fps_setter),
        };
        Ok((output, (watch_conn, session, end, stopper, done_rx)))
    })
    .await
    .map_err(|e| format!("Join error: {}", e))??;

    let (conn, session, end, stopper, done) = watch;
    watch_portal_session(conn, session, end, stopper, done);
    Ok(output)
}

/// End the capture when the portal closes its session: what the desktop's
/// own "stop sharing" control (KDE / GNOME tray indicator) does, and what
/// the portal backends do when the shared window or monitor goes away. The
/// watch ends with the capture thread (`done`).
fn watch_portal_session(
    conn: zbus::Connection,
    session: zbus::zvariant::OwnedObjectPath,
    end: Arc<CaptureEndSlot>,
    stopper: CaptureStopper,
    done: tokio::sync::oneshot::Receiver<()>,
) {
    use futures_util::StreamExt;
    crate::rt::spawn(async move {
        let closed = async {
            let proxy = zbus::proxy::Builder::<zbus::Proxy>::new(&conn)
                .destination(PORTAL_BUS)?
                .path(session.as_ref())?
                .interface("org.freedesktop.portal.Session")?
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await?;
            // Any Closed on our session path is the end of it; the body
            // (a{sv} details) carries nothing we act on.
            let mut signals = proxy.receive_signal("Closed").await?;
            Ok::<bool, zbus::Error>(signals.next().await.is_some())
        };
        tokio::select! {
            closed = closed => match closed {
                Ok(true) => {
                    log::info!("[capture] portal session closed — ending the capture");
                    end.record(CaptureEnd::SourceGone("the screen share was ended by the desktop".into()));
                    stopper.stop();
                }
                Ok(false) => {}
                Err(e) => log::warn!(
                    "[capture] can't watch the portal session ({e}); the PipeWire stream still reports a lost source"
                ),
            },
            _ = done => {}
        }
        crate::remote_input::clear_wayland_portal_session(&session);
    });
}

// ─── XDG Desktop Portal D-Bus interaction ───────────────────────────────────

/// Unwrap a zbus OwnedValue to an OwnedObjectPath.
/// Handles Value::ObjectPath, Value::Str, and nested Value::Value wrapping.
fn value_to_object_path(val: &zbus::zvariant::OwnedValue) -> Result<zbus::zvariant::OwnedObjectPath, String> {
    use zbus::zvariant::{OwnedObjectPath, Value};
    fn extract(v: &Value<'_>) -> Result<OwnedObjectPath, String> {
        match v {
            Value::ObjectPath(p) => Ok(OwnedObjectPath::from(p.clone())),
            Value::Str(s) => s.as_str().try_into()
                .map_err(|e: zbus::zvariant::Error| format!("{}", e)),
            Value::Value(inner) => extract(inner),
            other => Err(format!("unexpected type: {:?}", other)),
        }
    }
    extract(<&Value>::from(val))
}

enum CoupledPortalError {
    /// User cancelled or rejected the portal picker dialog — do not re-prompt.
    Cancelled(String),
    /// Compositor/portal does not support coupled RemoteDesktop+ScreenCast.
    Unsupported(String),
}

fn build_blocking_portal_proxy<'a>(
    conn: &zbus::blocking::Connection,
    path: &'a str,
    interface: &'a str,
) -> Result<zbus::blocking::Proxy<'a>, String> {
    zbus::blocking::proxy::Builder::<zbus::blocking::Proxy<'a>>::new(conn)
        .destination(PORTAL_BUS)
        .map_err(|e| format!("{interface} destination: {e}"))?
        .path(path)
        .map_err(|e| format!("{interface} path: {e}"))?
        .interface(interface)
        .map_err(|e| format!("{interface} interface: {e}"))?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .map_err(|e| format!("{interface} proxy: {e}"))
}

/// Open a combined `RemoteDesktop` + `ScreenCast` XDG portal session so remote
/// game takeover can inject exact absolute coordinates (`NotifyPointerMotionAbsolute`)
/// onto the shared PipeWire stream node in one portal consent dialog.
fn portal_coupled_screencast_session(
    include_cursor: bool,
) -> Result<
    (
        OwnedFd,
        u32,
        Option<(u32, u32)>,
        bool,
        zbus::blocking::Connection,
        zbus::zvariant::OwnedObjectPath,
    ),
    CoupledPortalError,
> {
    use zbus::blocking::Connection;
    use zbus::zvariant::{OwnedObjectPath, Value};

    const DEVICE_KEYBOARD: u32 = 1;
    const DEVICE_POINTER: u32 = 2;

    let conn = Connection::session()
        .map_err(|e| CoupledPortalError::Unsupported(format!("D-Bus session: {e}")))?;
    let sender = conn
        .unique_name()
        .ok_or_else(|| CoupledPortalError::Unsupported("No D-Bus unique name".into()))?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");

    let rd = build_blocking_portal_proxy(
        &conn,
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
    )
    .map_err(CoupledPortalError::Unsupported)?;
    let sc = build_blocking_portal_proxy(
        &conn,
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    )
    .map_err(CoupledPortalError::Unsupported)?;

    // ── RemoteDesktop.CreateSession ──
    let create_token = next_portal_token("rdc");
    let session_token = next_portal_token("rds");
    let (code, results) = portal_request(
        &conn,
        &rd,
        &sender,
        &create_token,
        "CreateSession",
        &(HashMap::from([
            ("handle_token", Value::from(create_token.as_str())),
            ("session_handle_token", Value::from(session_token.as_str())),
        ]),),
    )
    .map_err(CoupledPortalError::Unsupported)?;
    if code != 0 {
        return Err(CoupledPortalError::Unsupported(format!(
            "RemoteDesktop.CreateSession returned code {code}"
        )));
    }

    let session_val = results
        .get("session_handle")
        .ok_or_else(|| CoupledPortalError::Unsupported("No session_handle in response".into()))?;
    let session: OwnedObjectPath = value_to_object_path(session_val)
        .map_err(|e| CoupledPortalError::Unsupported(format!("Parse session_handle: {e}")))?;

    // ── RemoteDesktop.SelectDevices ──
    let dev_token = next_portal_token("rdd");
    let (code, _) = portal_request(
        &conn,
        &rd,
        &sender,
        &dev_token,
        "SelectDevices",
        &(
            &session,
            HashMap::from([
                ("handle_token", Value::from(dev_token.as_str())),
                ("types", Value::from(DEVICE_KEYBOARD | DEVICE_POINTER)),
            ]),
        ),
    )
    .map_err(CoupledPortalError::Unsupported)?;
    if code != 0 {
        return Err(CoupledPortalError::Unsupported(format!(
            "RemoteDesktop.SelectDevices returned code {code}"
        )));
    }

    // ── ScreenCast.SelectSources on the SAME session ──
    let select_token = next_portal_token("rdsc");
    let (code, _) = portal_request(
        &conn,
        &sc,
        &sender,
        &select_token,
        "SelectSources",
        &(
            &session,
            HashMap::from([
                ("handle_token", Value::from(select_token.as_str())),
                ("types", Value::from(3u32)), // MONITOR | WINDOW
                ("multiple", Value::from(false)),
                (
                    "cursor_mode",
                    Value::from(if include_cursor { 2u32 } else { 1u32 }),
                ),
            ]),
        ),
    )
    .map_err(CoupledPortalError::Unsupported)?;
    if code != 0 {
        return Err(CoupledPortalError::Cancelled(
            "Screen selection was cancelled".into(),
        ));
    }

    // ── RemoteDesktop.Start (shows unified screen + input consent dialog) ──
    let start_token = next_portal_token("rdst");
    let (code, results) = portal_request(
        &conn,
        &rd,
        &sender,
        &start_token,
        "Start",
        &(
            &session,
            "",
            HashMap::from([("handle_token", Value::from(start_token.as_str()))]),
        ),
    )
    .map_err(CoupledPortalError::Unsupported)?;
    if code != 0 {
        return Err(CoupledPortalError::Cancelled(
            "Stream start was rejected".into(),
        ));
    }

    let (node_id, logical_size) =
        extract_stream_info(&results).map_err(CoupledPortalError::Unsupported)?;
    let granted_devices: u32 = results
        .get("devices")
        .and_then(|v| match <&Value>::from(v) {
            Value::U32(n) => Some(*n),
            Value::Value(inner) => match inner.as_ref() {
                Value::U32(n) => Some(*n),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or(0);
    let rd_granted = (granted_devices & DEVICE_POINTER) != 0;

    // ── ScreenCast.OpenPipeWireRemote on the SAME session ──
    let reply = sc
        .call_method("OpenPipeWireRemote", &(&session, HashMap::<&str, Value>::new()))
        .map_err(|e| CoupledPortalError::Unsupported(format!("OpenPipeWireRemote: {e}")))?;
    let fd: zbus::zvariant::OwnedFd = reply
        .body()
        .deserialize()
        .map_err(|e| CoupledPortalError::Unsupported(format!("Parse PipeWire fd: {e}")))?;

    Ok((fd.into(), node_id, logical_size, rd_granted, conn, session))
}

/// Run the full portal screencast session (blocking).
/// Returns (PipeWire fd, node_id, optional logical size, D-Bus connection, session handle) on success.
/// IMPORTANT: The D-Bus connection must be kept alive for the duration of
/// the capture — the portal cleans up the screencast session when the
/// requesting client disconnects from D-Bus.
fn portal_screencast_session(
    include_cursor: bool,
) -> Result<
    (
        OwnedFd,
        u32,
        Option<(u32, u32)>,
        zbus::blocking::Connection,
        zbus::zvariant::OwnedObjectPath,
    ),
    String,
> {
    use zbus::blocking::Connection;
    use zbus::zvariant::{OwnedObjectPath, Value};

    let conn = Connection::session().map_err(|e| format!("D-Bus session: {}", e))?;

    let sender = conn
        .unique_name()
        .ok_or("No D-Bus unique name")?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");

    let sc = build_blocking_portal_proxy(
        &conn,
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    )?;

    // ── CreateSession ──
    let create_token = next_portal_token("c");
    let session_token = next_portal_token("s");

    let (code, results) = portal_request(
        &conn,
        &sc,
        &sender,
        &create_token,
        "CreateSession",
        &(HashMap::from([
            ("handle_token", Value::from(create_token.as_str())),
            (
                "session_handle_token",
                Value::from(session_token.as_str()),
            ),
        ]),),
    )?;
    if code != 0 {
        return Err("Failed to create portal session".into());
    }

    let session_val = results
        .get("session_handle")
        .ok_or("No session_handle in response")?;
    let session: OwnedObjectPath = value_to_object_path(session_val)
        .map_err(|e| format!("Parse session_handle: {}", e))?;

    // ── SelectSources (shows portal picker dialog) ──
    let select_token = next_portal_token("sel");

    let (code, _) = portal_request(
        &conn,
        &sc,
        &sender,
        &select_token,
        "SelectSources",
        &(
            &session,
            HashMap::from([
                ("handle_token", Value::from(select_token.as_str())),
                ("types", Value::from(3u32)),       // MONITOR | WINDOW
                ("multiple", Value::from(false)),
                // cursor_mode picks how the cursor appears: 1 = HIDDEN,
                // 2 = EMBEDDED (drawn into the frames). Driven by the
                // user's "include cursor" toggle. (4 = METADATA, separate
                // channel — not used; we want it baked into the video.)
                (
                    "cursor_mode",
                    Value::from(if include_cursor { 2u32 } else { 1u32 }),
                ),
            ]),
        ),
    )?;
    if code != 0 {
        return Err("Screen selection was cancelled".into());
    }

    // ── Start ──
    let start_token = next_portal_token("st");

    let (code, results) = portal_request(
        &conn,
        &sc,
        &sender,
        &start_token,
        "Start",
        &(
            &session,
            "",
            HashMap::from([("handle_token", Value::from(start_token.as_str()))]),
        ),
    )?;
    if code != 0 {
        return Err("Stream start was rejected".into());
    }

    // Extract PipeWire node_id and logical size from streams: a(ua{sv})
    let (node_id, logical_size) = extract_stream_info(&results)?;

    // ── OpenPipeWireRemote ──
    let reply = sc
        .call_method("OpenPipeWireRemote", &(&session, HashMap::<&str, Value>::new()))
        .map_err(|e| format!("OpenPipeWireRemote: {}", e))?;

    let fd: zbus::zvariant::OwnedFd = reply
        .body()
        .deserialize()
        .map_err(|e| format!("Parse PipeWire fd: {}", e))?;

    Ok((fd.into(), node_id, logical_size, conn, session))
}

/// Make a portal method call and wait for the Response signal.
/// The XDG portal uses a request/response pattern: each method returns a
/// request object path, and the actual result arrives via a Response signal.
fn portal_request(
    conn: &zbus::blocking::Connection,
    sc: &zbus::blocking::Proxy,
    sender: &str,
    token: &str,
    method: &str,
    body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
) -> Result<(u32, HashMap<String, zbus::zvariant::OwnedValue>), String> {
    let request_path = format!(
        "/org/freedesktop/portal/desktop/request/{}/{}",
        sender, token
    );

    // Subscribe to Response signal BEFORE making the call (avoid race)
    let req_proxy = build_blocking_portal_proxy(
        conn,
        request_path.as_str(),
        "org.freedesktop.portal.Request",
    )
    .map_err(|e| format!("{} request proxy: {}", method, e))?;

    let mut signals = req_proxy
        .receive_signal("Response")
        .map_err(|e| format!("{} signal subscribe: {}", method, e))?;

    // Make the actual portal call
    sc.call_method(method, body)
        .map_err(|e| format!("{}: {}", method, e))?;

    // Wait for response (blocks until portal dialog completes for SelectSources)
    let signal = signals.next().ok_or_else(|| format!("{}: signal stream ended", method))?;

    let body = signal.body();
    let (code, results): (u32, HashMap<String, zbus::zvariant::OwnedValue>) = body
        .deserialize()
        .map_err(|e| format!("{} parse response: {}", method, e))?;

    Ok((code, results))
}

/// Extract `(node_id, optional logical (width, height))` from the Start
/// response's `streams` field (`a(ua{sv})`).
fn extract_stream_info(
    results: &HashMap<String, zbus::zvariant::OwnedValue>,
) -> Result<(u32, Option<(u32, u32)>), String> {
    use zbus::zvariant::Value;

    let streams_val = results.get("streams").ok_or("No 'streams' in response")?;

    // Unwrap nested Value::Value wrappers
    fn unwrap_value<'a>(v: &'a Value<'a>) -> &'a Value<'a> {
        match v {
            Value::Value(inner) => unwrap_value(inner),
            other => other,
        }
    }

    fn as_dim(v: &Value<'_>) -> Option<u32> {
        match unwrap_value(v) {
            Value::I32(n) if *n > 0 => Some(*n as u32),
            Value::U32(n) if *n > 0 => Some(*n),
            _ => None,
        }
    }

    // streams is a(ua{sv}) — array of (node_id, properties) tuples
    let val = unwrap_value(<&Value>::from(streams_val));
    match val {
        Value::Array(arr) => {
            let first = arr.first().ok_or("Empty streams array")?;
            let first = unwrap_value(first);
            match first {
                Value::Structure(s) => {
                    let fields = s.fields();
                    let first_field = fields.first().ok_or("Empty struct")?;
                    let first_field = unwrap_value(first_field);
                    let Value::U32(node_id) = first_field else {
                        return Err(format!("Expected u32 node_id, got: {:?}", first_field));
                    };
                    let mut logical_size = None;
                    if let Some(props_val) = fields.get(1) {
                        if let Value::Dict(dict) = unwrap_value(props_val) {
                            for (k, v) in dict.iter() {
                                if let Value::Str(key) = unwrap_value(k) {
                                    if key.as_str() == "size" {
                                        if let Value::Structure(sz) = unwrap_value(v) {
                                            let sf = sz.fields();
                                            if let (Some(w), Some(h)) =
                                                (sf.first().and_then(as_dim), sf.get(1).and_then(as_dim))
                                            {
                                                logical_size = Some((w, h));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Ok((*node_id, logical_size))
                }
                _ => Err(format!("Unexpected stream element type: {:?}", first)),
            }
        }
        _ => Err(format!("streams is not an array: {:?}", val)),
    }
}

// ─── Direct PipeWire capture ─────────────────────────────────────────────────
//
// Uses pipewire-rs to connect directly to the PipeWire node, negotiating
// SHM (shared memory) buffers to avoid NVIDIA DMA-BUF block-linear tiling
// issues that cause horizontal shifts with GStreamer's videoconvert.

use pipewire as pw;
use pw::spa;
use pw::spa::pod::Pod;

struct CaptureData {
    format: spa::param::video::VideoInfoRaw,
    tx: SyncSender<RawFrame>,
    gpu_tx: SyncSender<DmaBufFrame>,
    frame_pool: RawFramePool,
    target_width: u32,
    target_height: u32,
    frame_count: u64,
    pacer: FramePacer,
    pacer_fps: u32,
    target_fps: Arc<AtomicU32>,
    start: Instant,
    quit_mainloop: pw::main_loop::MainLoopWeak,
    /// Oneshot sender for resolved dimensions (used when target is 0x0 "source" quality).
    dim_tx: Option<std::sync::mpsc::SyncSender<(u32, u32)>>,
    diag_process_calls: u64,
    diag_no_buffer: u64,
    diag_rate_limited: u64,
    diag_empty_datas: u64,
    diag_zero_chunk: u64,
}

/// Thins captured frames to the target rate on a schedule. A frame is taken
/// once it is at most half an interval ahead of its slot: a producer pacing to
/// our max framerate runs on its own clock, and a strict "a full interval
/// since the last frame" test dropped its frames whenever they landed a
/// little early. That loses the last frame of a burst for good (on a still
/// screen nothing follows it), so a slide could stay mid-transition. A
/// faster producer is still thinned to the target on average. After a gap
/// longer than an interval the schedule restarts at the next frame.
#[derive(Debug, Clone, Copy)]
struct FramePacer {
    interval_us: u64,
    next_due_us: u64,
}

impl FramePacer {
    fn new(fps: u32) -> Self {
        FramePacer { interval_us: 1_000_000 / fps.max(1) as u64, next_due_us: 0 }
    }

    fn set_fps(&mut self, fps: u32) {
        self.interval_us = 1_000_000 / fps.max(1) as u64;
        self.next_due_us = 0;
    }

    /// Whether a frame arriving at `now_us` should be sent.
    fn is_due(&self, now_us: u64) -> bool {
        now_us + self.interval_us / 2 >= self.next_due_us
    }

    /// Book a frame sent at `now_us`.
    fn sent(&mut self, now_us: u64) {
        self.next_due_us = if now_us > self.next_due_us + self.interval_us {
            now_us + self.interval_us
        } else {
            self.next_due_us + self.interval_us
        };
    }
}

/// Build an EnumFormat param describing what we accept from the producer.
///
/// When `with_modifier` is true, the param includes a `VideoModifier`
/// property with flags `MANDATORY | DONT_FIXATE`, listing `DRM_FORMAT_MOD_INVALID`
/// (the "any modifier" wildcard) and `DRM_FORMAT_MOD_LINEAR`. This is the
/// handshake GNOME/mutter's xdg-desktop-portal requires to hand us DMA-BUF
/// buffers. Without it, mutter has no compatible offer and the stream
/// errors with "no more input formats".
///
/// When `with_modifier` is false, VideoModifier is omitted, which signals
/// plain SHM to the producer — the historical path that KDE's portal serves.
fn build_format_pod(
    target_width: u32,
    target_height: u32,
    target_fps: u32,
    with_modifier: bool,
) -> Vec<u8> {
    use pw::spa::pod::{ChoiceValue, Property, PropertyFlags, Value};
    use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags};

    let size_pref = spa::utils::Rectangle {
        // "Source" quality passes 0x0. We used to set the preferred size
        // to the 8K range max (7680x4320), reasoning that PipeWire would
        // walk down to the actual monitor size — but mutter on NVIDIA
        // Wayland rejects format negotiation outright when the preferred
        // is wildly larger than what it can satisfy. 1920x1080 is a much
        // more common landing zone; the size range stays 1x1..7680x4320
        // so larger monitors can still be picked, just without that being
        // the preference.
        width: if target_width > 0 { target_width } else { 1920 },
        height: if target_height > 0 { target_height } else { 1080 },
    };

    let mut obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            spa::param::video::VideoFormat::BGRA,
            spa::param::video::VideoFormat::BGRA,
            spa::param::video::VideoFormat::BGRx,
            spa::param::video::VideoFormat::RGBA,
            spa::param::video::VideoFormat::RGBx
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            size_pref,
            spa::utils::Rectangle { width: 1, height: 1 },
            spa::utils::Rectangle { width: 7680, height: 4320 }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: target_fps, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 1000, denom: 1 }
        ),
        // Ask the producer itself to stay under the target rate, as
        // Chromium's PipeWire capturer does. Producers that honour it
        // (mutter, KWin) hold extra damage back and send the newest frame
        // once the interval is up, so a still screen still gets its final
        // frame, and we don't copy frames out only to drop them. One that
        // ignores it sends every damage as before and FramePacer thins it.
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoMaxFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: target_fps.max(1), denom: 1 },
            spa::utils::Fraction { num: 1, denom: 1 },
            spa::utils::Fraction { num: target_fps.max(1), denom: 1 }
        ),
    );

    if with_modifier {
        // Default LINEAR (mmap-readable, what we want), MOD_INVALID as
        // alternative so mutter on NVIDIA Wayland — which can't allocate
        // LINEAR but can allocate "whatever native tiled layout" via
        // MOD_INVALID — has something it can satisfy and won't reject the
        // whole format with "no more input formats".
        //
        // process() checks the producer-fixated modifier on each frame:
        // LINEAR goes through the mmap path normally, MOD_INVALID gets
        // dropped with a clear "incompatible setup" log rather than
        // encoded as garbage. Better to surface a real error than to
        // silently stream a black feed.
        obj.properties.push(Property {
            key: spa::param::format::FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY,
            value: Value::Choice(ChoiceValue::Long(Choice::<i64>(
                ChoiceFlags::empty(),
                ChoiceEnum::<i64>::Enum {
                    default: 0_i64, // DRM_FORMAT_MOD_LINEAR — preferred
                    alternatives: vec![
                        0_i64,
                        DRM_FORMAT_MOD_INVALID,
                    ],
                },
            ))),
        });
    }

    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .unwrap()
    .0
    .into_inner()
}

/// Build a `ParamMeta` pod requesting `SPA_META_Header` metadata on every
/// buffer. Some producers (mutter on certain configs, and Niri's screencast
/// implementation) treat this as the signal that the consumer is ready to
/// receive data — without it, buffers are allocated into the pool but never
/// actually enqueued, and `process()` never fires.
fn build_param_meta_header() -> Vec<u8> {
    use pw::spa::pod::{Object, Property, PropertyFlags, Value};

    const SPA_META_HEADER_SIZE: i32 = 32;

    let obj = Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: pw::spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            Property {
                key: pw::spa::sys::SPA_PARAM_META_type,
                flags: PropertyFlags::empty(),
                value: Value::Id(pw::spa::utils::Id(pw::spa::sys::SPA_META_Header)),
            },
            Property {
                key: pw::spa::sys::SPA_PARAM_META_size,
                flags: PropertyFlags::empty(),
                value: Value::Int(SPA_META_HEADER_SIZE),
            },
        ],
    };

    pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(obj),
    )
    .unwrap()
    .0
    .into_inner()
}

/// Parse the producer's Format pod and extract the `VideoModifier` Choice
/// alternatives. When the producer sends `FIXATION_REQUIRED`, this is the
/// actual set of modifiers it's offering — we must pick one of these to
/// respond with. `VideoInfoRaw::parse` only gives the "default" (first) entry.
fn extract_modifier_alternatives(param: &Pod) -> Option<Vec<u64>> {
    use pw::spa::pod::{
        deserialize::PodDeserializer, ChoiceValue, Value,
    };
    use pw::spa::utils::ChoiceEnum;

    let bytes = param.as_bytes();
    let (_, value) = PodDeserializer::deserialize_from::<Value>(bytes).ok()?;

    let obj = match value {
        Value::Object(o) => o,
        _ => return None,
    };

    let key_modifier = spa::param::format::FormatProperties::VideoModifier.as_raw();
    for prop in &obj.properties {
        if prop.key != key_modifier {
            continue;
        }
        match &prop.value {
            Value::Long(v) => return Some(vec![*v as u64]),
            Value::Choice(ChoiceValue::Long(choice)) => {
                return match &choice.1 {
                    ChoiceEnum::None(v) => Some(vec![*v as u64]),
                    ChoiceEnum::Enum { alternatives, .. } => {
                        Some(alternatives.iter().map(|&x| x as u64).collect())
                    }
                    _ => None,
                };
            }
            _ => return None,
        }
    }
    None
}

/// Pick a modifier to fixate on. Preference order:
///   1. `DRM_FORMAT_MOD_INVALID` (wildcard — producer uses its native layout).
///   2. Any non-LINEAR modifier (native GPU layout is what the compositor
///      can actually export; LINEAR often fails allocation on NVIDIA).
///   3. LINEAR as a last resort.
///   4. The producer-default if the list was empty (VideoInfoRaw fallback).
fn pick_modifier(alternatives: &[u64], default: u64) -> u64 {
    const MOD_INVALID: u64 = 0x00ffffff_ffffffff;
    const MOD_LINEAR: u64 = 0;

    if alternatives.is_empty() {
        return default;
    }
    if alternatives.contains(&MOD_INVALID) {
        return MOD_INVALID;
    }
    if let Some(&m) = alternatives.iter().find(|&&m| m != MOD_LINEAR) {
        return m;
    }
    alternatives[0]
}

/// Build a concrete `Format` pod (not `EnumFormat`) with every property
/// fixated to a single value. This is the response mutter / xdg-desktop-portal-
/// gnome expects after we offered a DONT_FIXATE modifier choice: the producer
/// replied with a narrowed modifier list, we pick one, and acknowledge with
/// this concrete Format + ParamBuffers so it can finally allocate buffers.
fn build_fixated_format_pod(
    width: u32,
    height: u32,
    framerate: spa::utils::Fraction,
    fmt: spa::param::video::VideoFormat,
    modifier: u64,
) -> Vec<u8> {
    use pw::spa::pod::{Object, Property, PropertyFlags, Value};

    // Ordering matters — VideoModifier is required to come right after
    // VideoFormat per the spa format-object convention.
    let obj = Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::Format.as_raw(),
        properties: vec![
            spa::pod::property!(
                spa::param::format::FormatProperties::MediaType,
                Id,
                spa::param::format::MediaType::Video
            ),
            spa::pod::property!(
                spa::param::format::FormatProperties::MediaSubtype,
                Id,
                spa::param::format::MediaSubtype::Raw
            ),
            spa::pod::property!(
                spa::param::format::FormatProperties::VideoFormat,
                Id,
                fmt
            ),
            // VideoModifier as a plain Long (no Choice), flagged MANDATORY —
            // the "fixated" signal producers wait for to proceed to allocation.
            Property {
                key: spa::param::format::FormatProperties::VideoModifier.as_raw(),
                flags: PropertyFlags::MANDATORY,
                value: Value::Long(modifier as i64),
            },
            spa::pod::property!(
                spa::param::format::FormatProperties::VideoSize,
                Rectangle,
                spa::utils::Rectangle { width, height }
            ),
            spa::pod::property!(
                spa::param::format::FormatProperties::VideoFramerate,
                Fraction,
                framerate
            ),
        ],
    };

    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .unwrap()
    .0
    .into_inner()
}

/// Build a `ParamBuffers` pod that matches the negotiated format. This is the
/// response mutter / xdg-desktop-portal-gnome waits for after we receive the
/// Format — without it the stream stays Paused forever and `process()` never
/// fires. The `dataType` mask must match whatever the producer fixated:
/// advertising DMA-BUF when it picked SHM (or vice-versa) fails allocation.
fn build_param_buffers(_width: u32, _height: u32, uses_dmabuf: bool) -> Vec<u8> {
    use pw::spa::pod::{ChoiceValue, Object, Property, PropertyFlags, Value};
    use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags};

    // SPA_DATA_* are 0-based indices; `(1 << n)` forms the dataType bitmask.
    let data_type_mask: i32 = if uses_dmabuf {
        1 << pw::spa::sys::SPA_DATA_DmaBuf
    } else {
        (1 << pw::spa::sys::SPA_DATA_MemPtr) | (1 << pw::spa::sys::SPA_DATA_MemFd)
    };

    // Intentionally omit BUFFERS_stride and BUFFERS_size. Tiled DMA-BUF formats
    // often have strides/sizes that don't match width*4 (alignment padding,
    // compressed layouts, etc.), and specifying tight minimums silently blocks
    // the producer from enqueuing buffers it's already allocated. Leaving
    // them unspecified tells the producer "any stride/size is fine".
    //
    // Clamp BUFFERS_buffers to 2..=4 (default 3): `process()` copies pixels out
    // into a recycled `RawFramePool` buffer immediately and returns the `MemFd`
    // buffer to PipeWire before returning, so 3–4 slots are plenty for producer
    // pipelining while capping 1440p `RssShmem` at 42–56 MiB instead of
    // 112–450 MiB (the previous default 8 / max 32).
    let obj = Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: pw::spa::param::ParamType::Buffers.as_raw(),
        properties: vec![
            Property {
                key: pw::spa::sys::SPA_PARAM_BUFFERS_buffers,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice::<i32>(
                    ChoiceFlags::empty(),
                    ChoiceEnum::<i32>::Range { default: 2, min: 2, max: 4 },
                ))),
            },
            Property {
                key: pw::spa::sys::SPA_PARAM_BUFFERS_blocks,
                flags: PropertyFlags::empty(),
                value: Value::Int(1),
            },
            Property {
                key: pw::spa::sys::SPA_PARAM_BUFFERS_dataType,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice::<i32>(
                    ChoiceFlags::empty(),
                    ChoiceEnum::<i32>::Flags {
                        default: data_type_mask,
                        flags: vec![data_type_mask],
                    },
                ))),
            },
        ],
    };

    pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(obj),
    )
    .unwrap()
    .0
    .into_inner()
}

/// Quit the capture's main loop because the source is gone or the stream
/// broke, recording why first (the encoder thread reads it once the frame
/// channel disconnects).
fn end_capture(mainloop: &pw::main_loop::MainLoopWeak, end: &CaptureEndSlot, why: CaptureEnd) {
    log::info!("[capture] ending capture: {:?}", why);
    end.record(why);
    if let Some(ml) = mainloop.upgrade() {
        ml.quit();
    }
}

/// What a PipeWire stream state change means for the capture. Error and a
/// fall back to Unconnected (after connecting) end it. Paused after
/// Streaming does not: compositors pause a minimized or occluded window's
/// stream and resume it later. A source that is really gone shows up as
/// the portal's Session.Closed or the node leaving the registry instead.
fn capture_end_for_state(old: &pw::stream::StreamState, new: &pw::stream::StreamState) -> Option<CaptureEnd> {
    use pw::stream::StreamState;
    match new {
        StreamState::Error(msg) => Some(CaptureEnd::Failed(format!("PipeWire stream error: {msg}"))),
        StreamState::Unconnected if !matches!(old, StreamState::Unconnected) => {
            Some(CaptureEnd::Failed("PipeWire stream disconnected".into()))
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn pipewire_capture_loop(
    fd: OwnedFd,
    node_id: u32,
    tx: SyncSender<RawFrame>,
    gpu_tx: SyncSender<DmaBufFrame>,
    config: CaptureConfig,
    target_fps: Arc<AtomicU32>,
    _dbus_conn: zbus::blocking::Connection, // kept alive to preserve portal session
    dim_tx: std::sync::mpsc::SyncSender<(u32, u32)>,
    cmd_rx: pw::channel::Receiver<PipeWireCmd>,
    end: Arc<CaptureEndSlot>,
) -> Result<(), String> {
    // 0 means "source resolution" — will be resolved in param_changed once
    // PipeWire negotiates the actual format.
    let target_width = config.target_width;
    let target_height = config.target_height;

    log::info!(
        "[capture] Starting PipeWire capture (node={}, target={}x{}@{}fps)",
        node_id, target_width, target_height, config.target_fps
    );

    pw::init();

    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| format!("PW MainLoop: {:?}", e))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|e| format!("PW Context: {:?}", e))?;
    let core = context.connect_fd_rc(fd, None)
        .map_err(|e| format!("PW connect_fd: {:?}", e))?;

    // The connection to PipeWire itself breaking (daemon restart, the remote
    // revoked) ends the capture.
    let _core_listener = core
        .add_listener_local()
        .error({
            let (ml, end) = (mainloop.downgrade(), end.clone());
            move |id, _seq, res, message| {
                if id == pw::core::PW_ID_CORE {
                    let why = CaptureEnd::Failed(format!("PipeWire connection error {res}: {message}"));
                    end_capture(&ml, &end, why);
                }
            }
        })
        .register();

    // The shared node leaving the registry: the compositor destroyed the
    // stream (window closed, monitor unplugged, sharing stopped). The
    // portal's remote only shows us the nodes it granted, so this is ours.
    let registry = core.get_registry_rc().map_err(|e| format!("PW registry: {:?}", e))?;
    let _registry_listener = registry
        .add_listener_local()
        .global_remove({
            let (ml, end) = (mainloop.downgrade(), end.clone());
            move |id| {
                if id == node_id {
                    let why = CaptureEnd::SourceGone("the shared screen or window is gone".into());
                    end_capture(&ml, &end, why);
                }
            }
        })
        .register();

    let initial_fps = target_fps.load(Ordering::Relaxed).clamp(1, 240);
    let data = CaptureData {
        format: Default::default(),
        tx,
        gpu_tx,
        frame_pool: RawFramePool::new(RAW_FRAME_POOL_BUFFERS),
        target_width,
        target_height,
        frame_count: 0,
        pacer: FramePacer::new(initial_fps),
        pacer_fps: initial_fps,
        target_fps,
        start: Instant::now(),
        quit_mainloop: mainloop.downgrade(),
        dim_tx: Some(dim_tx),
        diag_process_calls: 0,
        diag_no_buffer: 0,
        diag_rate_limited: 0,
        diag_empty_datas: 0,
        diag_zero_chunk: 0,
    };

    let stream = pw::stream::StreamRc::new(
        core,
        "decibell-capture",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|e| format!("PW Stream: {:?}", e))?;

    let prefer_dmabuf = std::env::var_os("DECIBELL_TRY_DMABUF").is_some();

    // Control commands from outside: Quit ends the loop; SetFps updates
    // VideoMaxFramerate in-place without closing the portal session.
    let _cmd = cmd_rx.attach(mainloop.loop_(), {
        let ml = mainloop.downgrade();
        let stream_ctl = stream.clone();
        move |cmd| match cmd {
            PipeWireCmd::Quit => {
                if let Some(ml) = ml.upgrade() {
                    ml.quit();
                }
            }
            PipeWireCmd::SetFps(fps) => {
                let shm_bytes = build_format_pod(target_width, target_height, fps, false);
                let dmabuf_bytes = build_format_pod(target_width, target_height, fps, true);
                let mut params = if prefer_dmabuf {
                    [
                        Pod::from_bytes(&dmabuf_bytes).unwrap(),
                        Pod::from_bytes(&shm_bytes).unwrap(),
                    ]
                } else {
                    [
                        Pod::from_bytes(&shm_bytes).unwrap(),
                        Pod::from_bytes(&dmabuf_bytes).unwrap(),
                    ]
                };
                if let Err(e) = stream_ctl.update_params(&mut params) {
                    log::warn!("[capture] PipeWire SetFps({fps}) update_params failed: {:?}", e);
                } else {
                    log::info!("[capture] PipeWire updated VideoMaxFramerate to {fps} fps");
                }
            }
        }
    });

    let mainloop_weak = mainloop.downgrade();

    let _listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed({
            let end = end.clone();
            move |_stream, _data, old, new| {
                log::info!("[capture] PipeWire stream: {:?} -> {:?}", old, new);
                if let Some(why) = capture_end_for_state(&old, &new) {
                    end_capture(&mainloop_weak, &end, why);
                }
            }
        })
        .add_buffer(|_stream, _data, _buf| {
            log::info!("[capture] add_buffer (producer allocated a buffer)");
        })
        .remove_buffer(|_stream, _data, _buf| {
            log::info!("[capture] remove_buffer");
        })
        .param_changed(|stream, data, id, param| {
            let Some(param) = param else {
                log::info!("[capture] param_changed(id={}, param=None)", id);
                return;
            };
            log::info!(
                "[capture] param_changed(id={} = {:?})",
                id,
                spa::param::ParamType::from_raw(id)
            );
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }

            let (media_type, media_subtype) =
                match spa::param::format_utils::parse_format(param) {
                    Ok(v) => v,
                    Err(_) => return,
                };

            if media_type != spa::param::format::MediaType::Video
                || media_subtype != spa::param::format::MediaSubtype::Raw
            {
                return;
            }

            // This closure runs on PipeWire's realtime thread via a C
            // trampoline — a panic unwinding across the extern "C"
            // boundary is UB/abort. Log and bail on a malformed format
            // pod instead of .expect().
            if let Err(e) = data.format.parse(param) {
                log::warn!("[video-capture] failed to parse VideoInfoRaw: {:?}; ignoring format change", e);
                return;
            }

            let w = data.format.size().width;
            let h = data.format.size().height;
            let fmt = data.format.format();
            let framerate = data.format.framerate();
            let modifier = data.format.modifier();

            // Video flags tell us what the producer fixated to.
            //   bit 2 = SPA_VIDEO_FLAG_MODIFIER             → DMA-BUF with modifier
            //   bit 3 = SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED → producer wants us to pick one
            const SPA_VIDEO_FLAG_MODIFIER: u32 = 1 << 2;
            const SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED: u32 = 1 << 3;
            let vflags = data.format.flags().bits();
            let uses_dmabuf = (vflags & SPA_VIDEO_FLAG_MODIFIER) != 0;
            let needs_fixation = (vflags & SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED) != 0;

            // Resolve "source" resolution (0x0) to the actual capture dimensions
            if data.target_width == 0 {
                data.target_width = w;
            }
            if data.target_height == 0 {
                data.target_height = h;
            }

            // Notify start_capture() of the resolved dimensions (for encoder init)
            if let Some(dim_tx) = data.dim_tx.take() {
                let _ = dim_tx.send((data.target_width, data.target_height));
            }

            let max_framerate = data.format.max_framerate();
            log::info!(
                "[capture] Negotiated format: {:?} {}x{} -> {}x{} @ {}/{} max {}/{} (modifier=0x{:x}, dmabuf={}, fixate={})",
                fmt, w, h,
                data.target_width, data.target_height,
                framerate.num, framerate.denom,
                max_framerate.num, max_framerate.denom,
                modifier, uses_dmabuf, needs_fixation,
            );

            // Build the response params. The producer is waiting on us:
            //   - If fixation is required, we must re-send a concrete `Format`
            //     with a single chosen modifier so the producer can allocate.
            //   - We also always push `ParamBuffers` so the producer knows our
            //     acceptable dataType (must match SHM vs DMA-BUF).
            let mut bytes_store: Vec<Vec<u8>> = Vec::new();
            if needs_fixation {
                // VideoInfoRaw::parse() only hands us the "default" modifier
                // from the producer's narrowed Choice list. That's usually
                // LINEAR (0), which mutter claims to support but often can't
                // actually export on NVIDIA / tiled-native GPUs — allocation
                // then fails. Parse the raw pod to see the full list and
                // prefer a non-LINEAR modifier (the GPU's native layout).
                let alternatives = extract_modifier_alternatives(param).unwrap_or_default();
                let chosen_modifier = pick_modifier(&alternatives, modifier);
                log::info!(
                    "[capture] Fixating modifier: producer offered {:?} (default 0x{:x}) -> sending 0x{:x}",
                    alternatives
                        .iter()
                        .map(|m| format!("0x{:x}", m))
                        .collect::<Vec<_>>(),
                    modifier,
                    chosen_modifier,
                );
                bytes_store.push(build_fixated_format_pod(
                    w, h, framerate, fmt, chosen_modifier,
                ));
            }
            bytes_store.push(build_param_buffers(w, h, uses_dmabuf));
            // Opt in to SPA_META_Header — some producers (mutter/Niri variants)
            // require the consumer to request per-frame metadata before they
            // actually start enqueuing buffers. Without this, the pool fills
            // up but frames never fire process().
            bytes_store.push(build_param_meta_header());

            let pods: Vec<&Pod> = bytes_store
                .iter()
                .filter_map(|b| Pod::from_bytes(b))
                .collect();
            let mut params: Vec<&Pod> = pods;
            if let Err(e) = stream.update_params(&mut params) {
                log::warn!("[capture] update_params failed: {:?}", e);
            }
        })
        .process(|stream, data| {
            data.diag_process_calls = data.diag_process_calls.saturating_add(1);
            let log_diag = data.frame_count == 0 && data.diag_process_calls <= 5;

            let Some(mut buffer) = stream.dequeue_buffer() else {
                data.diag_no_buffer = data.diag_no_buffer.saturating_add(1);
                if log_diag {
                    log::info!("[capture] process(): dequeue_buffer returned None");
                }
                return;
            };

            // Rate-limit to the target FPS (see FramePacer).
            let desired_fps = data.target_fps.load(Ordering::Relaxed).clamp(1, 240);
            if desired_fps != data.pacer_fps {
                data.pacer_fps = desired_fps;
                data.pacer.set_fps(desired_fps);
            }
            let now_us = data.start.elapsed().as_micros() as u64;
            if !data.pacer.is_due(now_us) {
                data.diag_rate_limited = data.diag_rate_limited.saturating_add(1);
                drop(buffer);
                return;
            }

            let datas = buffer.datas_mut();
            if datas.is_empty() {
                data.diag_empty_datas = data.diag_empty_datas.saturating_add(1);
                if log_diag {
                    log::info!("[capture] process(): buffer.datas is empty");
                }
                return;
            }

            let d = &mut datas[0];
            let chunk_size = d.chunk().size() as usize;
            let stride = d.chunk().stride() as usize;
            let buf_type = d.type_();

            use pw::spa::buffer::DataType;
            if log_diag {
                log::info!(
                    "[capture] process() diag: chunk_size={}, stride={}, buf_type={:?}, has_data={}",
                    chunk_size, stride, buf_type, d.data().is_some()
                );
            }

            // Stride is always required. chunk_size is only meaningful for
            // SHM buffers — DMA-BUF producers (mutter, Niri) commonly report
            // chunk.size=0 because the buffer size is implied by stride *
            // height. Requiring chunk_size > 0 here previously discarded every
            // DMA-BUF frame and froze the stream.
            if stride == 0 {
                data.diag_zero_chunk = data.diag_zero_chunk.saturating_add(1);
                if data.diag_zero_chunk == 1 || data.diag_zero_chunk % 600 == 0 {
                    log::info!(
                        "[capture] process(): zero stride — count={}",
                        data.diag_zero_chunk
                    );
                }
                return;
            }
            if buf_type != DataType::DmaBuf && chunk_size == 0 {
                data.diag_zero_chunk = data.diag_zero_chunk.saturating_add(1);
                if data.diag_zero_chunk == 1 || data.diag_zero_chunk % 600 == 0 {
                    log::info!(
                        "[capture] process(): SHM buffer with zero chunk_size — count={}",
                        data.diag_zero_chunk
                    );
                }
                return;
            }

            let src_w = data.format.size().width;
            let src_h = data.format.size().height;
            let fmt = data.format.format();

            data.frame_count += 1;
            if data.frame_count <= 3 || data.frame_count % 120 == 0 {
                log::info!(
                    "[capture] Frame {} ({:?} {}x{}, stride={}, chunk={} bytes, buf_type={:?}, {:.1}s)",
                    data.frame_count, fmt, src_w, src_h, stride, chunk_size,
                    buf_type, data.start.elapsed().as_secs_f64()
                );
            }

            let is_bgra = fmt == spa::param::video::VideoFormat::BGRA
                || fmt == spa::param::video::VideoFormat::BGRx;
            let is_rgba = fmt == spa::param::video::VideoFormat::RGBA
                || fmt == spa::param::video::VideoFormat::RGBx;

            if !is_bgra && !is_rgba {
                if data.frame_count <= 3 {
                    log::info!("[capture] Unsupported format {:?}, skipping", fmt);
                }
                return;
            }

            // Reject tiled DMA-BUFs (anything that isn't LINEAR). We only
            // advertise LINEAR + MOD_INVALID and read everything via the
            // mmap shim — tiled bytes through mmap are garbage. If the
            // producer fixated MOD_INVALID, the modifier flag is set but
            // the actual modifier is whatever the producer chose internally
            // (usually a vendor-specific tile layout). Surface a clear
            // error rather than silently encoding a black stream.
            if buf_type == DataType::DmaBuf {
                const SPA_VIDEO_FLAG_MODIFIER: u32 = 1 << 2;
                let has_modifier = (data.format.flags().bits() & SPA_VIDEO_FLAG_MODIFIER) != 0;
                let modifier = if has_modifier { data.format.modifier() } else { 0 };
                if modifier != 0 {
                    if data.frame_count == 1 {
                        log::info!(
                            "[capture] FATAL: producer chose tiled DMA-BUF (modifier=0x{:x}). \
                             Cannot read tiled buffers via mmap. This is the NVIDIA + Wayland + \
                             gnome-portal limitation — mutter on NVIDIA can't allocate LINEAR \
                             DMA-BUF for screencopy. Workarounds: (a) run an X11 session, \
                             (b) switch to a different compositor (Niri+wlr-portal works \
                             differently — try `xdg-desktop-portal-wlr`).",
                            modifier
                        );
                    }
                    return;
                }
            }

            // Unified read path for SHM and LINEAR DMA-BUF.
            //
            // PipeWire's MAP_BUFFERS stream flag mmap's incoming DMA-BUFs for
            // us, so `d.data()` returns valid CPU-readable bytes regardless
            // of the underlying buffer type — provided the modifier is one we
            // can actually read (LINEAR). We only ever advertise SHM and
            // LINEAR DMA-BUF, so anything that lands here is safe to mmap.
            //
            // chunk.size is the authoritative payload size for SHM. For
            // DMA-BUF, producers commonly leave it at 0 since the size is
            // implied by stride * height — fall back to that.
            let chunk_offset = d.chunk().offset() as usize;
            let Some(raw_data) = d.data() else { return };
            let bytes_per_frame = if chunk_size > 0 {
                chunk_size
            } else {
                stride * (src_h as usize)
            };
            if raw_data.len() < chunk_offset + bytes_per_frame {
                if data.frame_count <= 3 {
                    log::info!(
                        "[capture] mmap'd buffer too small: have={}, need={} (offset={}, bytes={})",
                        raw_data.len(), chunk_offset + bytes_per_frame, chunk_offset, bytes_per_frame
                    );
                }
                return;
            }
            let raw_data = &raw_data[chunk_offset..][..bytes_per_frame];

            let pixel_format = if is_bgra {
                super::capture::PixelFormat::BGRA
            } else {
                super::capture::PixelFormat::RGBA
            };

            let frame = RawFrame {
                data: data.frame_pool.copy_slice(raw_data),
                width: src_w,
                height: src_h,
                stride,
                pixel_format,
                timestamp_us: now_us,
            };

            match data.tx.try_send(frame) {
                Ok(()) => {
                    data.pacer.sent(now_us);
                    super::stream_counters::captured(src_w, src_h);
                }
                Err(std::sync::mpsc::TrySendError::Full(_)) => super::stream_counters::capture_skipped(),
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    log::info!("[capture] Frame channel closed, stopping");
                    if let Some(ml) = data.quit_mainloop.upgrade() { ml.quit(); }
                }
            }
        })
        .register()
        .map_err(|e| format!("PW listener: {:?}", e))?;

    // SHM preferred; LINEAR-DMA-BUF as fallback for compositors that can't
    // produce SHM at all.
    //
    // The "real" zero-copy DMA-BUF path (DMA-BUF fd → EGLImage → CUDA array
    // → NVENC) was supposed to be the fast lane on NVIDIA. It's unsalvageable
    // on Linux today: xdg-desktop-portal-gnome hands NVIDIA mesa-allocated
    // tiled DMA-BUFs that import as zero pages (every frame black), and
    // xdg-desktop-portal-wlr on Niri negotiates LINEAR cleanly but its
    // screencopy backend never allocates buffers for our PipeWire client.
    //
    // The compromise: take whatever the compositor will give us, but only in
    // a CPU-readable layout. SHM goes straight to a Vec. LINEAR DMA-BUF is
    // mmap'd by PipeWire (MAP_BUFFERS flag) and we read the same way. We
    // never advertise tiled modifiers, so we can't get a buffer that needs
    // EGL to read. NVENC consumes BGRA and converts to NV12 internally on
    // the GPU, so per-frame CPU cost is one memcpy out of the PipeWire
    // buffer — a few ms at 1080p.
    let shm_bytes = build_format_pod(target_width, target_height, initial_fps, false);
    let dmabuf_bytes = build_format_pod(target_width, target_height, initial_fps, true);
    if prefer_dmabuf {
        log::info!("[capture] DECIBELL_TRY_DMABUF set — offering DMA-BUF before SHM");
    }
    let mut params = if prefer_dmabuf {
        [
            Pod::from_bytes(&dmabuf_bytes).unwrap(),
            Pod::from_bytes(&shm_bytes).unwrap(),
        ]
    } else {
        [
            Pod::from_bytes(&shm_bytes).unwrap(),
            Pod::from_bytes(&dmabuf_bytes).unwrap(),
        ]
    };

    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )
    .map_err(|e| format!("PW stream connect: {:?}", e))?;

    // Some producers keep the stream in Paused until the consumer explicitly
    // flips it active, even without PW_STREAM_FLAG_INACTIVE set. This is a
    // harmless no-op when the stream is already active.
    if let Err(e) = stream.set_active(true) {
        log::warn!("[capture] set_active(true) failed: {:?}", e);
    }

    log::info!("[capture] PipeWire stream connected, running main loop");
    mainloop.run();
    log::info!("[capture] PipeWire main loop exited");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw::stream::StreamState;

    /// Feed arrival times (ms) through a pacer; return the ones it sends.
    fn paced(fps: u32, arrivals_ms: &[u64]) -> Vec<u64> {
        let mut p = FramePacer::new(fps);
        let mut sent = Vec::new();
        for &t in arrivals_ms {
            let us = t * 1000;
            if p.is_due(us) {
                p.sent(us);
                sent.push(t);
            }
        }
        sent
    }

    #[test]
    fn pacer_keeps_a_producer_paced_to_the_target() {
        // A compositor honouring max framerate at 5 fps, its clock running a
        // few ms ahead of ours: the old strict test dropped 397 and 794.
        assert_eq!(paced(5, &[0, 199, 397, 599, 794, 1001]), vec![0, 199, 397, 599, 794, 1001]);
    }

    #[test]
    fn pacer_thins_a_fast_producer_to_the_target_on_average() {
        // 60 Hz damage at a 5 fps target for 2 s.
        let arrivals: Vec<u64> = (0..120).map(|i| i * 1000 / 60).collect();
        let sent = paced(5, &arrivals);
        assert!((10..=11).contains(&sent.len()), "sent {} frames: {sent:?}", sent.len());
        for pair in sent.windows(2) {
            assert!(pair[1] - pair[0] >= 100, "{pair:?} closer than half an interval");
        }
    }

    #[test]
    fn pacer_restarts_after_a_still_screen() {
        // Nothing for 3 s, then a change: sent at once, and the schedule
        // doesn't let a backlog of slots through in a burst.
        assert_eq!(paced(5, &[0, 3000, 3017, 3033, 3200]), vec![0, 3000, 3200]);
    }

    /// Review B9: a broken or disconnected stream ends the capture; the
    /// normal start-up transitions and a pause don't.
    #[test]
    fn stream_states_that_end_the_capture() {
        use StreamState::*;
        for (old, new) in [
            (Unconnected, Connecting),
            (Connecting, Paused),
            (Paused, Streaming),
            // A minimized / occluded window: the producer pauses and resumes.
            (Streaming, Paused),
            (Paused, Streaming),
        ] {
            assert_eq!(capture_end_for_state(&old, &new), None, "{old:?} -> {new:?}");
        }
        assert!(matches!(
            capture_end_for_state(&Streaming, &Error("node removed".into())),
            Some(CaptureEnd::Failed(_))
        ));
        assert!(matches!(
            capture_end_for_state(&Streaming, &Unconnected),
            Some(CaptureEnd::Failed(_))
        ));
        assert!(matches!(
            capture_end_for_state(&Paused, &Unconnected),
            Some(CaptureEnd::Failed(_))
        ));
    }

    #[test]
    fn param_buffers_clamps_shm_pool_slots() {
        use pw::spa::pod::{deserialize::PodDeserializer, ChoiceValue, Value};
        use pw::spa::utils::ChoiceEnum;

        for uses_dmabuf in [false, true] {
            let bytes = build_param_buffers(2560, 1440, uses_dmabuf);
            let (_, value) = PodDeserializer::deserialize_from::<Value>(&bytes)
                .expect("deserialize ParamBuffers pod");
            let Value::Object(obj) = value else {
                panic!("expected Object pod");
            };
            let buffers_prop = obj
                .properties
                .iter()
                .find(|p| p.key == pw::spa::sys::SPA_PARAM_BUFFERS_buffers)
                .expect("SPA_PARAM_BUFFERS_buffers property present");
            let Value::Choice(ChoiceValue::Int(choice)) = &buffers_prop.value else {
                panic!("expected Int Choice for SPA_PARAM_BUFFERS_buffers");
            };
            assert!(
                matches!(choice.1, ChoiceEnum::Range { default: 2, min: 2, max: 4 }),
                "unexpected buffer range: {:?}",
                choice.1
            );
        }
    }
}

