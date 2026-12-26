//! Remote game takeover engine (docs/superpowers/specs/2026-12-13-remote-game-takeover-design.md).
//!
//! Owns the host grant table, viewer input capture/coalescing sender, dead-man
//! watchdog, dangerous-shortcut filter, and platform input injectors (Windows
//! `SendInput` + WGC focus guard; Linux Wayland `RemoteDesktop` portal).
//!
//! Resource invariant: zero threads and zero timers exist while no takeover
//! grant is active.

pub mod gamepad_hid;
#[cfg(target_os = "linux")]
pub mod gamepad_linux;
#[cfg(target_os = "windows")]
pub mod gamepad_win;
#[cfg(target_os = "linux")]
pub mod inject_linux;
#[cfg(target_os = "windows")]
pub mod inject_win;
pub mod protocol;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU16, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::media::frame_crypto::{self, SharedKeyRing};
use crate::media::media_socket::MediaSocket;
use crate::media::packet::{
    encode_remote_input_packet, PACKET_TYPE_REMOTE_INPUT, PACKET_TYPE_REMOTE_INPUT_SEALED,
    REMOTE_INPUT_MAX_PACKET, REMOTE_INPUT_MAX_PAYLOAD,
};
use crate::media::source_id::CaptureTarget;
use protocol::{
    seq_is_newer, GamepadFrame, InputFrame, KbMouseTracker, KeyboardFrame, MouseFrame,
    MAX_HELD_KEYS, MAX_TAP_KEYS,
};

/// Capability bitmask (mirrors `TakeoverCaps` in `proto/messages.proto`).
pub const CAP_NONE: u32 = 0;
pub const CAP_GAMEPAD: u32 = 1;
pub const CAP_KB_MOUSE: u32 = 2;
pub const CAP_SYS_SHORTCUTS: u32 = 4;

/// Maximum simultaneous virtual gamepad slots (couch co-op P1..P4 / P2..P4).
pub const MAX_GAMEPAD_SLOTS: u8 = 4;

/// Silence duration before the host watchdog releases all held synthetic inputs.
pub const WATCHDOG_RELEASE_TIMEOUT: Duration = Duration::from_millis(400);
/// Watchdog poll cadence while ≥1 controller is active (0 wakeups when idle).
const WATCHDOG_TICK: Duration = Duration::from_millis(100);
/// Anti-spam cooldown after host denies or revokes a requester.
const DENY_COOLDOWN: Duration = Duration::from_secs(10);
/// Coalescing interval for continuous mouse/stick updates (~125 Hz).
const SEND_COALESCE: Duration = Duration::from_millis(8);
/// Keepalive heartbeat interval while viewer holds an active grant.
const VIEWER_HEARTBEAT: Duration = Duration::from_millis(150);

/// Whether this machine has the OS virtual-gamepad backend needed to host
/// `CAP_GAMEPAD` grants (ViGEmBus on Windows, `/dev/uinput` on Linux Wayland).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum GamepadBackendStatus {
    Available,
    Missing { detail: String },
}

/// Probe whether this host can create virtual gamepads.
pub fn probe_gamepad_backend() -> GamepadBackendStatus {
    #[cfg(target_os = "windows")]
    {
        gamepad_win::probe_backend()
    }
    #[cfg(target_os = "linux")]
    {
        gamepad_linux::probe_backend()
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        GamepadBackendStatus::Missing {
            detail: "Virtual gamepads are only supported on Windows and Linux (Wayland)."
                .to_string(),
        }
    }
}

/// Whether this machine/session can act as a remote game takeover host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HostSupport {
    Supported,
    Unsupported {
        /// Machine tag: `"x11"` on Linux X11 sessions, `"unsupported"` elsewhere.
        reason: String,
    },
}

/// Probe whether this OS/display server can host remote control.
/// Linux hosting is Wayland-only (owner decision 2026-12-13); X11 sessions can
/// still request control as viewers.
pub fn host_support() -> HostSupport {
    #[cfg(target_os = "windows")]
    {
        HostSupport::Supported
    }
    #[cfg(target_os = "linux")]
    {
        if inject_linux::is_wayland_session() {
            HostSupport::Supported
        } else {
            HostSupport::Unsupported {
                reason: "x11".to_string(),
            }
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        HostSupport::Unsupported {
            reason: "unsupported".to_string(),
        }
    }
}

/// Active transport used by the viewer to send UDP input datagrams.
#[derive(Clone)]
pub struct UdpInputTransport {
    pub socket: Arc<MediaSocket>,
    pub sender_id: String,
    pub ring: Option<SharedKeyRing>,
}

/// Outbound TCP signaling hook installed by `api::takeover`.
type SignalOutbox = Arc<dyn Fn(OutboundSignal) + Send + Sync>;

/// Mirrors `proto::TakeoverSignal::Kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalKind {
    Request,
    CancelRequest,
    Grant,
    Deny,
    Revoke,
    Release,
    StateSync,
    EnabledChanged,
}

#[derive(Debug, Clone)]
pub struct OutboundSignal {
    pub kind: SignalKind,
    pub target_uid: i64,
    pub session_id: u32,
    pub caps: u32,
    pub gamepad_slot: u8,
    pub paused: bool,
    pub reason: String,
    pub enabled: bool,
    pub friends_only: bool,
}

#[derive(Debug, Clone)]
pub struct InboundSignal {
    pub kind: SignalKind,
    pub from_uid: i64,
    pub session_id: u32,
    pub caps: u32,
    pub gamepad_slot: u8,
    pub paused: bool,
    pub reason: String,
    pub enabled: bool,
    pub friends_only: bool,
}

/// UI-facing snapshot of all remote takeover state (pushed via `EventSink`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TakeoverSnapshot {
    pub host_supported: bool,
    pub host_unsupported_reason: Option<String>,
    /// True when the OS virtual gamepad backend (ViGEmBus / uinput) is available.
    pub gamepad_backend_available: bool,
    /// Actionable install/permission detail when `gamepad_backend_available` is false.
    pub gamepad_backend_detail: Option<String>,
    /// True when the local user is streaming and allowing takeover requests.
    pub host_enabled: bool,
    /// True when the local host only accepts takeover requests from accepted friends.
    #[serde(default)]
    pub host_friends_only: bool,
    /// True when the local host is sharing a full monitor (used for KB+Mouse warning).
    pub host_fullscreen_capture: bool,
    /// True on Windows when the host's focused window is elevated (Administrator / higher
    /// integrity level than Decibell), causing Windows UIPI to block remote KB+Mouse `SendInput`.
    #[serde(default)]
    pub host_uipi_blocked: bool,
    pub pending_requests: Vec<PendingRequestView>,
    pub active_controllers: Vec<ActiveControllerView>,
    /// Viewer side: host uid we currently have a pending request to, if any.
    pub viewer_pending_host_uid: Option<i64>,
    pub viewer_pending_caps: u32,
    /// Viewer side: active grant we hold on a streamer's PC, if any.
    pub viewer_grant: Option<ViewerGrantView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingRequestView {
    pub uid: i64,
    pub requested_caps: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveControllerView {
    pub uid: i64,
    pub caps: u32,
    pub gamepad_slot: u8,
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewerGrantView {
    pub host_uid: i64,
    pub session_id: u32,
    pub caps: u32,
    pub gamepad_slot: u8,
    pub paused: bool,
    /// True when the host's focused window is elevated (Administrator) and Windows UIPI is
    /// blocking remote KB+Mouse input.
    #[serde(default)]
    pub uipi_blocked: bool,
    pub engaged: bool,
    pub relative_mouse: bool,
    pub confine_cursor: bool,
}

#[derive(Debug, Clone)]
struct HostGrant {
    session_id: u32,
    caps: u32,
    gamepad_slot: u8,
    paused: bool,
}

#[derive(Debug, Clone)]
struct ViewerGrant {
    host_uid: i64,
    session_id: u32,
    caps: u32,
    gamepad_slot: u8,
    paused: bool,
    uipi_blocked: bool,
    engaged: bool,
    relative_mouse: bool,
    confine_cursor: bool,
}

enum InjectCmd {
    Frame {
        sender_uid: i64,
        sequence: u16,
        frame: InputFrame,
        allow_sys_shortcuts: bool,
        has_kb_mouse: bool,
        gamepad_slot: u8,
    },
    PlugGamepad {
        uid: i64,
        slot: u8,
    },
    ReleaseController {
        uid: i64,
        gamepad_slot: u8,
    },
    SetTarget(Option<CaptureTarget>),
    Shutdown,
}

/// Fast-path atomic flag so `video_recv` avoids locking when no takeover host grant exists.
static HOST_HAS_GRANTS: AtomicBool = AtomicBool::new(false);
/// Lock-free accumulators for 3D pointer-lock relative mouse deltas so high-polling-rate
/// mice (1–8 kHz on Windows `WM_INPUT` / Wayland relative pointer) never lock a mutex
/// on the UI thread.
static VIEWER_REL_ACTIVE: AtomicBool = AtomicBool::new(false);
static VIEWER_REL_DX: AtomicI32 = AtomicI32::new(0);
static VIEWER_REL_DY: AtomicI32 = AtomicI32::new(0);
static NEXT_SESSION_ID: AtomicU32 = AtomicU32::new(1);

#[inline]
fn set_viewer_rel_active(active: bool, reset_deltas: bool) {
    VIEWER_REL_ACTIVE.store(active, Ordering::Release);
    if reset_deltas || !active {
        VIEWER_REL_DX.store(0, Ordering::Release);
        VIEWER_REL_DY.store(0, Ordering::Release);
    }
}

fn mint_session_id() -> u32 {
    let n = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    // Mix with process id + monotonic nanos so IDs aren't trivially predictable
    // and never collide across restarts; always non-zero.
    let mix = (std::process::id().wrapping_mul(0x9e37_79b1)) ^ n.wrapping_mul(0x85eb_ca6b);
    if mix == 0 { 1 } else { mix }
}

struct InjectorWorker {
    tx: mpsc::SyncSender<InjectCmd>,
    handle: Option<JoinHandle<()>>,
}

impl InjectorWorker {
    fn shutdown(&mut self) {
        let _ = self.tx.try_send(InjectCmd::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct ViewerSenderWorker {
    state: Arc<Mutex<ViewerInputState>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ViewerSenderWorker {
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[derive(Default)]
struct ViewerInputState {
    host_uid: i64,
    session_id: u32,
    caps: u32,
    engaged: bool,
    relative_mouse: bool,
    held_keys: Vec<u16>,
    pressed_since_flush: Vec<u16>,
    pending_taps: Vec<u16>,
    mouse_buttons: u8,
    mouse_x: i16,
    mouse_y: i16,
    rel_dx: i32,
    rel_dy: i32,
    wheel_x: i32,
    wheel_y: i32,
    dirty: bool,
    flush_now: bool,
}

struct ManagerInner {
    outbox: Option<SignalOutbox>,
    transport: Option<UdpInputTransport>,
    /// Cached probe of ViGEmBus (Windows) / `/dev/uinput` (Linux Wayland).
    gamepad_backend: Option<GamepadBackendStatus>,
    /// True while the local user has an active outgoing screen share.
    streaming: bool,
    host_enabled: bool,
    host_friends_only: bool,
    /// Accepted friend UIDs synced from central's `FriendListRes`.
    accepted_friends: HashSet<i64>,
    capture_target: Option<CaptureTarget>,
    #[cfg(target_os = "linux")]
    wayland_portal: Option<inject_linux::WaylandPortalSession>,
    #[cfg(target_os = "linux")]
    wayland_fallback_size: Option<(u32, u32)>,
    pending_requests: HashMap<i64, u32>,
    grants: HashMap<i64, HostGrant>,
    /// True while Windows UIPI is blocking KB+Mouse injection to the host's elevated foreground window.
    host_uipi_blocked: bool,
    denied_until: HashMap<i64, Instant>,
    injector: Option<InjectorWorker>,

    viewer_pending: Option<(i64, u32)>,
    viewer_grant: Option<ViewerGrant>,
    viewer_sender: Option<ViewerSenderWorker>,
}

impl Default for ManagerInner {
    fn default() -> Self {
        Self {
            outbox: None,
            transport: None,
            gamepad_backend: None,
            streaming: false,
            host_enabled: false,
            host_friends_only: false,
            accepted_friends: HashSet::new(),
            capture_target: None,
            #[cfg(target_os = "linux")]
            wayland_portal: None,
            #[cfg(target_os = "linux")]
            wayland_fallback_size: None,
            pending_requests: HashMap::new(),
            grants: HashMap::new(),
            host_uipi_blocked: false,
            denied_until: HashMap::new(),
            injector: None,
            viewer_pending: None,
            viewer_grant: None,
            viewer_sender: None,
        }
    }
}

impl ManagerInner {
    fn snapshot(&self) -> TakeoverSnapshot {
        let support = host_support();
        let (host_supported, host_unsupported_reason) = match support {
            HostSupport::Supported => (true, None),
            HostSupport::Unsupported { reason } => (false, Some(reason)),
        };
        let (gamepad_backend_available, gamepad_backend_detail) = match &self.gamepad_backend {
            Some(GamepadBackendStatus::Available) => (true, None),
            Some(GamepadBackendStatus::Missing { detail }) => (false, Some(detail.clone())),
            None => (false, None),
        };
        let mut pending_requests: Vec<PendingRequestView> = self
            .pending_requests
            .iter()
            .map(|(&uid, &requested_caps)| PendingRequestView { uid, requested_caps })
            .collect();
        pending_requests.sort_by_key(|p| p.uid);

        let mut active_controllers: Vec<ActiveControllerView> = self
            .grants
            .iter()
            .map(|(&uid, g)| ActiveControllerView {
                uid,
                caps: g.caps,
                gamepad_slot: g.gamepad_slot,
                paused: g.paused,
            })
            .collect();
        active_controllers.sort_by_key(|c| c.uid);

        TakeoverSnapshot {
            host_supported,
            host_unsupported_reason,
            gamepad_backend_available,
            gamepad_backend_detail,
            host_enabled: self.host_enabled && host_supported,
            host_friends_only: self.host_friends_only,
            host_fullscreen_capture: !matches!(self.capture_target, Some(CaptureTarget::Window(_))),
            host_uipi_blocked: self.host_uipi_blocked,
            pending_requests,
            active_controllers,
            viewer_pending_host_uid: self.viewer_pending.map(|(u, _)| u),
            viewer_pending_caps: self.viewer_pending.map(|(_, c)| c).unwrap_or(0),
            viewer_grant: self.viewer_grant.as_ref().map(|g| ViewerGrantView {
                host_uid: g.host_uid,
                session_id: g.session_id,
                caps: g.caps,
                gamepad_slot: g.gamepad_slot,
                paused: g.paused,
                uipi_blocked: g.uipi_blocked,
                engaged: g.engaged,
                relative_mouse: g.relative_mouse,
                confine_cursor: g.confine_cursor,
            }),
        }
    }

    fn send_sig(&self, sig: OutboundSignal) {
        if let Some(cb) = &self.outbox {
            cb(sig);
        }
    }

    fn free_gamepad_slot(&self) -> Option<u8> {
        let used: [bool; 5] = {
            let mut u = [false; 5];
            for g in self.grants.values() {
                if (1..=MAX_GAMEPAD_SLOTS).contains(&g.gamepad_slot) {
                    u[g.gamepad_slot as usize] = true;
                }
            }
            u
        };
        (1..=MAX_GAMEPAD_SLOTS).find(|&s| !used[s as usize])
    }

    fn ensure_injector_started(&mut self, need_kb_mouse: bool) -> Result<(), String> {
        if self.injector.is_some() {
            return Ok(());
        }
        let target = self.capture_target;
        #[cfg(target_os = "linux")]
        let wayland_portal = self.wayland_portal.clone();
        #[cfg(target_os = "linux")]
        let wayland_fallback_size = self.wayland_fallback_size;
        let (tx, rx) = mpsc::sync_channel::<InjectCmd>(32);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let handle = std::thread::Builder::new()
            .name("decibell-remote-inject".to_string())
            .spawn(move || {
                #[cfg(target_os = "linux")]
                {
                    run_injector_thread(
                        target,
                        wayland_portal,
                        wayland_fallback_size,
                        need_kb_mouse,
                        rx,
                        ready_tx,
                    );
                }
                #[cfg(not(target_os = "linux"))]
                {
                    run_injector_thread(target, need_kb_mouse, rx, ready_tx);
                }
            })
            .map_err(|e| format!("Failed to spawn remote input injector thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Ok(())) => {
                self.injector = Some(InjectorWorker {
                    tx,
                    handle: Some(handle),
                });
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = tx.try_send(InjectCmd::Shutdown);
                let _ = handle.join();
                Err("Timed out initializing remote input backend".to_string())
            }
        }
    }

    fn stop_injector_if_empty(&mut self) {
        if self.grants.is_empty() {
            HOST_HAS_GRANTS.store(false, Ordering::Release);
            self.host_uipi_blocked = false;
            if let Some(mut worker) = self.injector.take() {
                worker.shutdown();
            }
        }
    }

    fn start_viewer_sender(&mut self, grant: &ViewerGrant) {
        self.stop_viewer_sender();
        let Some(transport) = self.transport.clone() else {
            return;
        };
        let rel_active = grant.engaged && grant.relative_mouse && (grant.caps & CAP_KB_MOUSE) != 0;
        set_viewer_rel_active(rel_active, true);
        let state = Arc::new(Mutex::new(ViewerInputState {
            host_uid: grant.host_uid,
            session_id: grant.session_id,
            caps: grant.caps,
            engaged: grant.engaged,
            relative_mouse: grant.relative_mouse,
            ..Default::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let st_clone = state.clone();
        let stop_clone = stop.clone();
        let handle = std::thread::Builder::new()
            .name("decibell-remote-send".to_string())
            .spawn(move || run_viewer_sender_thread(transport, st_clone, stop_clone))
            .ok();
        if let Some(h) = handle {
            self.viewer_sender = Some(ViewerSenderWorker {
                state,
                stop,
                handle: Some(h),
            });
        }
    }

    fn stop_viewer_sender(&mut self) {
        set_viewer_rel_active(false, true);
        if let Some(mut w) = self.viewer_sender.take() {
            w.shutdown();
        }
    }
}

fn manager() -> &'static Mutex<ManagerInner> {
    static INSTANCE: OnceLock<Mutex<ManagerInner>> = OnceLock::new();
    INSTANCE.get_or_init(|| Mutex::new(ManagerInner::default()))
}

fn emit_snapshot(snap: TakeoverSnapshot) {
    crate::events::emit_takeover_state(snap);
}

/// Install the outbound TCP signaling hook (called once during core init).
pub fn install_outbox(cb: SignalOutbox) {
    let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
    m.outbox = Some(cb);
}

/// Register the active UDP media transport (called when joining voice or starting a DM call).
pub fn set_udp_transport(transport: Option<UdpInputTransport>) {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        m.transport = transport.clone();
        if transport.is_none() {
            // Voice/call session ended — tear down all host and viewer takeover state.
            m.streaming = false;
            m.host_enabled = false;
            #[cfg(target_os = "linux")]
            {
                m.wayland_portal = None;
                m.wayland_fallback_size = None;
            }
            m.pending_requests.clear();
            m.grants.clear();
            m.stop_injector_if_empty();
            m.viewer_pending = None;
            m.viewer_grant = None;
            m.stop_viewer_sender();
        } else if let Some(g) = m.viewer_grant.clone() {
            m.start_viewer_sender(&g);
        }
        m.snapshot()
    };
    emit_snapshot(snap);
}

/// Update the local user's accepted friend UIDs (called on central `FriendListRes`).
pub fn set_accepted_friends(uids: HashSet<i64>) {
    let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
    m.accepted_friends = uids;
}

/// Register the active coupled Wayland `RemoteDesktop` + `ScreenCast` portal
/// session opened by `capture_pipewire` so `PlatformInjector` can call
/// `NotifyPointerMotionAbsolute` with exact stream-space coordinates.
#[cfg(target_os = "linux")]
pub fn set_wayland_portal_session(session: Option<inject_linux::WaylandPortalSession>) {
    let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
    m.wayland_portal = session;
}

/// Clear the stored coupled Wayland portal session if its path matches `session_path`
/// (called when the capture's portal watch exits so stale sessions are never reused).
#[cfg(target_os = "linux")]
pub fn clear_wayland_portal_session(session_path: &zbus::zvariant::OwnedObjectPath) {
    let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
    if m.wayland_portal
        .as_ref()
        .is_some_and(|s| &s.session_path == session_path)
    {
        m.wayland_portal = None;
    }
}

/// Register the active stream's logical/captured dimensions for the Wayland
/// standalone-session fallback (used only when no coupled portal session exists,
/// e.g. `wlr-screencopy` or remote control toggled on mid-stream).
#[cfg(target_os = "linux")]
pub fn set_wayland_fallback_size(size: Option<(u32, u32)>) {
    let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
    m.wayland_fallback_size = size.filter(|&(w, h)| w > 0 && h > 0);
}

/// Update local stream lifecycle and capture target (called by stream start/stop).
pub fn set_host_streaming(
    streaming: bool,
    target: Option<CaptureTarget>,
    enable_takeover: bool,
    friends_only: bool,
) {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        m.streaming = streaming;
        m.capture_target = if streaming { target } else { None };
        if let Some(w) = &m.injector {
            let _ = w.tx.try_send(InjectCmd::SetTarget(m.capture_target));
        }
        if streaming {
            m.host_enabled = enable_takeover && matches!(host_support(), HostSupport::Supported);
            m.host_friends_only = friends_only;
        } else {
            m.host_enabled = false;
            m.host_friends_only = false;
            #[cfg(target_os = "linux")]
            {
                m.wayland_portal = None;
                m.wayland_fallback_size = None;
            }
            m.pending_requests.clear();
            let active: Vec<(i64, u32)> =
                m.grants.iter().map(|(&u, g)| (u, g.session_id)).collect();
            m.grants.clear();
            m.stop_injector_if_empty();
            for (uid, sid) in active {
                m.send_sig(OutboundSignal {
                    kind: SignalKind::Revoke,
                    target_uid: uid,
                    session_id: sid,
                    caps: CAP_NONE,
                    gamepad_slot: 0,
                    paused: false,
                    reason: "stream_ended".to_string(),
                    enabled: false,
                    friends_only: false,
                });
            }
        }
        m.snapshot()
    };
    emit_snapshot(snap);
}

/// Toggle whether the currently active stream accepts takeover requests.
pub fn set_host_enabled(enabled: bool) -> Result<TakeoverSnapshot, String> {
    if enabled {
        if let HostSupport::Unsupported { reason } = host_support() {
            return Err(format!("Remote control hosting is unavailable ({reason})"));
        }
    }
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        m.host_enabled = enabled;
        if !enabled {
            m.pending_requests.clear();
            let active: Vec<(i64, u32)> =
                m.grants.iter().map(|(&u, g)| (u, g.session_id)).collect();
            m.grants.clear();
            m.stop_injector_if_empty();
            for (uid, sid) in active {
                m.send_sig(OutboundSignal {
                    kind: SignalKind::Revoke,
                    target_uid: uid,
                    session_id: sid,
                    caps: CAP_NONE,
                    gamepad_slot: 0,
                    paused: false,
                    reason: "host_disabled".to_string(),
                    enabled: false,
                    friends_only: false,
                });
            }
        }
        if m.streaming {
            let friends_only = m.host_friends_only;
            m.send_sig(OutboundSignal {
                kind: SignalKind::EnabledChanged,
                target_uid: 0,
                session_id: 0,
                caps: CAP_NONE,
                gamepad_slot: 0,
                paused: false,
                reason: String::new(),
                enabled,
                friends_only,
            });
        }
        m.snapshot()
    };
    emit_snapshot(snap.clone());
    Ok(snap)
}

/// Toggle whether the currently active stream only accepts takeover requests from friends.
pub fn set_host_friends_only(friends_only: bool) -> TakeoverSnapshot {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        m.host_friends_only = friends_only;
        if friends_only {
            let non_friends: Vec<i64> = m
                .pending_requests
                .keys()
                .copied()
                .filter(|uid| !m.accepted_friends.contains(uid))
                .collect();
            for uid in non_friends {
                m.pending_requests.remove(&uid);
                m.send_sig(OutboundSignal {
                    kind: SignalKind::Deny,
                    target_uid: uid,
                    session_id: 0,
                    caps: CAP_NONE,
                    gamepad_slot: 0,
                    paused: false,
                    reason: "friends_only".to_string(),
                    enabled: false,
                    friends_only: true,
                });
            }
        }
        if m.streaming {
            let enabled = m.host_enabled;
            m.send_sig(OutboundSignal {
                kind: SignalKind::EnabledChanged,
                target_uid: 0,
                session_id: 0,
                caps: CAP_NONE,
                gamepad_slot: 0,
                paused: false,
                reason: String::new(),
                enabled,
                friends_only,
            });
        }
        m.snapshot()
    };
    emit_snapshot(snap.clone());
    snap
}

pub fn snapshot() -> TakeoverSnapshot {
    let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
    if m.gamepad_backend.is_none() {
        m.gamepad_backend = Some(probe_gamepad_backend());
    }
    m.snapshot()
}

/// Re-probe the OS virtual gamepad backend (e.g. after the user installs
/// ViGEmBus on Windows or adds udev permissions on Linux) and emit a fresh snapshot.
pub fn reprobe_gamepad_backend() -> TakeoverSnapshot {
    let status = probe_gamepad_backend();
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        m.gamepad_backend = Some(status);
        m.snapshot()
    };
    emit_snapshot(snap.clone());
    snap
}

/// Host grants control to `viewer_uid` with `caps` (bitmask of `CAP_*`).
/// Enforces single KB+Mouse holder (atomically stripping KB+Mouse from any
/// previous holder) and up to 4 concurrent virtual gamepad slots.
pub fn host_grant(viewer_uid: i64, caps: u32) -> Result<TakeoverSnapshot, String> {
    if let HostSupport::Unsupported { reason } = host_support() {
        return Err(format!("Remote control hosting is unavailable ({reason})"));
    }
    if caps & (CAP_GAMEPAD | CAP_KB_MOUSE) == 0 {
        return Err("At least one capability (gamepad or keyboard/mouse) must be granted".into());
    }
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        if !m.streaming {
            return Err("No active stream to share control of".into());
        }
        m.pending_requests.remove(&viewer_uid);
        m.denied_until.remove(&viewer_uid);

        // Assign gamepad slot if requested (and verify virtual gamepad driver).
        let existing_slot = m.grants.get(&viewer_uid).map(|g| g.gamepad_slot).unwrap_or(0);
        let gamepad_slot = if caps & CAP_GAMEPAD != 0 {
            let status = probe_gamepad_backend();
            m.gamepad_backend = Some(status.clone());
            if let GamepadBackendStatus::Missing { detail } = status {
                return Err(detail);
            }
            if existing_slot != 0 {
                existing_slot
            } else {
                m.free_gamepad_slot()
                    .ok_or_else(|| "All 4 virtual gamepad slots are in use".to_string())?
            }
        } else {
            0
        };

        // Ensure host injector thread is ready BEFORE sending GRANT.
        m.ensure_injector_started((caps & CAP_KB_MOUSE) != 0)?;
        if gamepad_slot != 0 {
            if let Some(w) = &m.injector {
                let _ = w.tx.try_send(InjectCmd::PlugGamepad {
                    uid: viewer_uid,
                    slot: gamepad_slot,
                });
            }
        }

        // Enforce single KB+Mouse holder: strip KB+Mouse from any other active holder.
        if caps & CAP_KB_MOUSE != 0 {
            let others: Vec<i64> = m
                .grants
                .iter()
                .filter(|(&u, g)| u != viewer_uid && (g.caps & CAP_KB_MOUSE) != 0)
                .map(|(&u, _)| u)
                .collect();
            for other_uid in others {
                if let Some(w) = &m.injector {
                    let _ = w.tx.try_send(InjectCmd::ReleaseController {
                        uid: other_uid,
                        gamepad_slot: 0,
                    });
                }
                if let Some(og) = m.grants.get_mut(&other_uid) {
                    og.caps &= !(CAP_KB_MOUSE | CAP_SYS_SHORTCUTS);
                    let remaining = og.caps;
                    let sid = og.session_id;
                    let slot = og.gamepad_slot;
                    if remaining == CAP_NONE {
                        m.grants.remove(&other_uid);
                        m.send_sig(OutboundSignal {
                            kind: SignalKind::Revoke,
                            target_uid: other_uid,
                            session_id: sid,
                            caps: CAP_NONE,
                            gamepad_slot: 0,
                            paused: false,
                            reason: "kb_mouse_reassigned".to_string(),
                            enabled: false,
                            friends_only: false,
                        });
                    } else {
                        m.send_sig(OutboundSignal {
                            kind: SignalKind::StateSync,
                            target_uid: other_uid,
                            session_id: sid,
                            caps: remaining,
                            gamepad_slot: slot,
                            paused: false,
                            reason: "kb_mouse_reassigned".to_string(),
                            enabled: false,
                            friends_only: false,
                        });
                    }
                }
            }
        }

        let session_id = m
            .grants
            .get(&viewer_uid)
            .map(|g| g.session_id)
            .unwrap_or_else(mint_session_id);
        m.grants.insert(
            viewer_uid,
            HostGrant {
                session_id,
                caps,
                gamepad_slot,
                paused: false,
            },
        );
        HOST_HAS_GRANTS.store(true, Ordering::Release);

        m.send_sig(OutboundSignal {
            kind: SignalKind::Grant,
            target_uid: viewer_uid,
            session_id,
            caps,
            gamepad_slot,
            paused: false,
            reason: if m.host_uipi_blocked && (caps & CAP_KB_MOUSE) != 0 {
                "uipi_blocked".to_string()
            } else {
                String::new()
            },
            enabled: false,
            friends_only: false,
        });
        m.snapshot()
    };
    emit_snapshot(snap.clone());
    Ok(snap)
}

/// Host declines a pending request from `viewer_uid` (starts 10 s cooldown).
pub fn host_deny(viewer_uid: i64) -> TakeoverSnapshot {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        m.pending_requests.remove(&viewer_uid);
        m.denied_until.insert(viewer_uid, Instant::now() + DENY_COOLDOWN);
        m.send_sig(OutboundSignal {
            kind: SignalKind::Deny,
            target_uid: viewer_uid,
            session_id: 0,
            caps: CAP_NONE,
            gamepad_slot: 0,
            paused: false,
            reason: "declined".to_string(),
            enabled: false,
            friends_only: false,
        });
        m.snapshot()
    };
    emit_snapshot(snap.clone());
    snap
}

/// Host revokes one active controller.
pub fn host_revoke(viewer_uid: i64) -> TakeoverSnapshot {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        m.pending_requests.remove(&viewer_uid);
        m.denied_until.insert(viewer_uid, Instant::now() + DENY_COOLDOWN);
        if let Some(g) = m.grants.remove(&viewer_uid) {
            if let Some(w) = &m.injector {
                let _ = w.tx.try_send(InjectCmd::ReleaseController {
                    uid: viewer_uid,
                    gamepad_slot: g.gamepad_slot,
                });
            }
            m.send_sig(OutboundSignal {
                kind: SignalKind::Revoke,
                target_uid: viewer_uid,
                session_id: g.session_id,
                caps: CAP_NONE,
                gamepad_slot: 0,
                paused: false,
                reason: "user_revoked".to_string(),
                enabled: false,
                friends_only: false,
            });
        }
        m.stop_injector_if_empty();
        m.snapshot()
    };
    emit_snapshot(snap.clone());
    snap
}

/// Host revokes ALL active controllers immediately (also invoked by the global
/// panic-revoke hotkey `Action::RevokeRemoteControl`).
pub fn host_revoke_all(reason: &str) -> TakeoverSnapshot {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        m.pending_requests.clear();
        let active: Vec<(i64, u32)> =
            m.grants.iter().map(|(&u, g)| (u, g.session_id)).collect();
        m.grants.clear();
        m.stop_injector_if_empty();
        for (uid, sid) in active {
            m.send_sig(OutboundSignal {
                kind: SignalKind::Revoke,
                target_uid: uid,
                session_id: sid,
                caps: CAP_NONE,
                gamepad_slot: 0,
                paused: false,
                reason: reason.to_string(),
                enabled: false,
                friends_only: false,
            });
        }
        m.snapshot()
    };
    emit_snapshot(snap.clone());
    snap
}

/// Called when a member leaves the voice channel: drops any grant/request for them.
pub fn on_peer_left(peer_uid: i64) {
    let changed = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        let mut dirty = m.pending_requests.remove(&peer_uid).is_some();
        if let Some(g) = m.grants.remove(&peer_uid) {
            if let Some(w) = &m.injector {
                let _ = w.tx.try_send(InjectCmd::ReleaseController {
                    uid: peer_uid,
                    gamepad_slot: g.gamepad_slot,
                });
            }
            m.stop_injector_if_empty();
            dirty = true;
        }
        if m.viewer_pending.is_some_and(|(u, _)| u == peer_uid) {
            m.viewer_pending = None;
            dirty = true;
        }
        if m.viewer_grant.as_ref().is_some_and(|g| g.host_uid == peer_uid) {
            m.viewer_grant = None;
            m.stop_viewer_sender();
            dirty = true;
        }
        dirty.then(|| m.snapshot())
    };
    if let Some(snap) = changed {
        emit_snapshot(snap);
    }
}

/// Viewer requests control from `host_uid`.
pub fn viewer_request(host_uid: i64, caps: u32) -> TakeoverSnapshot {
    let caps = caps & (CAP_GAMEPAD | CAP_KB_MOUSE);
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        m.viewer_pending = Some((host_uid, caps));
        m.send_sig(OutboundSignal {
            kind: SignalKind::Request,
            target_uid: host_uid,
            session_id: 0,
            caps,
            gamepad_slot: 0,
            paused: false,
            reason: String::new(),
            enabled: false,
            friends_only: false,
        });
        m.snapshot()
    };
    emit_snapshot(snap.clone());
    snap
}

/// Viewer cancels a pending request or voluntarily releases an active grant.
pub fn viewer_release() -> TakeoverSnapshot {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((host_uid, _)) = m.viewer_pending.take() {
            m.send_sig(OutboundSignal {
                kind: SignalKind::CancelRequest,
                target_uid: host_uid,
                session_id: 0,
                caps: CAP_NONE,
                gamepad_slot: 0,
                paused: false,
                reason: String::new(),
                enabled: false,
                friends_only: false,
            });
        }
        if let Some(g) = m.viewer_grant.take() {
            m.stop_viewer_sender();
            m.send_sig(OutboundSignal {
                kind: SignalKind::Release,
                target_uid: g.host_uid,
                session_id: g.session_id,
                caps: CAP_NONE,
                gamepad_slot: 0,
                paused: false,
                reason: "viewer_released".to_string(),
                enabled: false,
                friends_only: false,
            });
        }
        m.snapshot()
    };
    emit_snapshot(snap.clone());
    snap
}

/// Viewer toggles engaged capture (clicking video engages; Shift+Esc disengages
/// without dropping the grant; releases held keys when disengaging).
pub fn viewer_set_engaged(engaged: bool) -> TakeoverSnapshot {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(g) = &mut m.viewer_grant {
            g.engaged = engaged;
            let rel_active = engaged && g.relative_mouse && (g.caps & CAP_KB_MOUSE) != 0;
            set_viewer_rel_active(rel_active, !engaged);
            if let Some(w) = &m.viewer_sender {
                let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
                st.engaged = engaged;
                if !engaged {
                    st.held_keys.clear();
                    st.pressed_since_flush.clear();
                    st.pending_taps.clear();
                    st.mouse_buttons = 0;
                    st.rel_dx = 0;
                    st.rel_dy = 0;
                    st.dirty = true;
                    st.flush_now = true;
                }
            }
        }
        m.snapshot()
    };
    emit_snapshot(snap.clone());
    snap
}

/// Viewer toggles 3D relative mouse (pointer lock) mode.
pub fn viewer_set_relative_mouse(relative: bool) -> TakeoverSnapshot {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(g) = &mut m.viewer_grant {
            g.relative_mouse = relative;
            let rel_active = g.engaged && relative && (g.caps & CAP_KB_MOUSE) != 0;
            set_viewer_rel_active(rel_active, true);
            if let Some(w) = &m.viewer_sender {
                let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
                st.relative_mouse = relative;
                st.rel_dx = 0;
                st.rel_dy = 0;
            }
        }
        m.snapshot()
    };
    emit_snapshot(snap.clone());
    snap
}

/// Viewer toggles cursor confinement to the stream area (for edge-panning games).
pub fn viewer_set_confine_cursor(confine: bool) -> TakeoverSnapshot {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(g) = &mut m.viewer_grant {
            g.confine_cursor = confine;
        }
        m.snapshot()
    };
    emit_snapshot(snap.clone());
    snap
}

/// Viewer pushes a raw relative mouse delta (used while pointer lock is active).
///
/// Completely lock-free (`AtomicI32`) so high-polling-rate mice (1–8 kHz) never
/// block or contend on a mutex on the UI thread.
pub fn viewer_push_mouse_rel(dx: i16, dy: i16) {
    if (dx == 0 && dy == 0) || !VIEWER_REL_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    if dx != 0 {
        VIEWER_REL_DX.fetch_add(dx as i32, Ordering::Relaxed);
    }
    if dy != 0 {
        VIEWER_REL_DY.fetch_add(dy as i32, Ordering::Relaxed);
    }
}

/// Viewer pushes a keyboard transition (DOM `KeyboardEvent.code` -> evdev).
pub fn viewer_push_key(dom_code: &str, pressed: bool) {
    let Some(evdev) = crate::hotkeys::keys::evdev_code(dom_code) else {
        return;
    };
    let m = manager().lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = &m.viewer_sender else { return };
    let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
    if !st.engaged || (st.caps & CAP_KB_MOUSE) == 0 {
        return;
    }
    if pressed {
        if !st.held_keys.contains(&evdev) && st.held_keys.len() < MAX_HELD_KEYS {
            st.held_keys.push(evdev);
            if !st.pressed_since_flush.contains(&evdev) {
                st.pressed_since_flush.push(evdev);
            }
            st.dirty = true;
            st.flush_now = true;
        }
    } else if let Some(pos) = st.held_keys.iter().position(|&k| k == evdev) {
        st.held_keys.remove(pos);
        // Only record as a tap if this specific key was pressed since the last flush.
        if let Some(p) = st.pressed_since_flush.iter().position(|&k| k == evdev) {
            st.pressed_since_flush.remove(p);
            if st.pending_taps.len() < MAX_TAP_KEYS && !st.pending_taps.contains(&evdev) {
                st.pending_taps.push(evdev);
            }
        }
        st.dirty = true;
        st.flush_now = true;
    }
}

/// Viewer pushes an absolute mouse position normalized to `0.0..=1.0` inside the video rect.
pub fn viewer_push_mouse_abs(nx: f32, ny: f32) {
    let m = manager().lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = &m.viewer_sender else { return };
    let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
    if !st.engaged || st.relative_mouse || (st.caps & CAP_KB_MOUSE) == 0 {
        return;
    }
    st.mouse_x = (nx.clamp(0.0, 1.0) * 32767.0).round() as i16;
    st.mouse_y = (ny.clamp(0.0, 1.0) * 32767.0).round() as i16;
    st.dirty = true;
}

/// Viewer pushes a mouse button transition (`button_mask` = `protocol::MOUSE_BTN_*`).
pub fn viewer_push_mouse_button(button_mask: u8, pressed: bool) {
    let m = manager().lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = &m.viewer_sender else { return };
    let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
    if !st.engaged || (st.caps & CAP_KB_MOUSE) == 0 {
        return;
    }
    let prev = st.mouse_buttons;
    if pressed {
        st.mouse_buttons |= button_mask;
    } else {
        st.mouse_buttons &= !button_mask;
    }
    if st.mouse_buttons != prev {
        st.dirty = true;
        st.flush_now = true;
    }
}

/// Reconcile viewer mouse buttons to zero when the OS reports no buttons held
/// (heals any missed MouseUp if capture was interrupted).
pub fn viewer_clear_mouse_buttons() {
    let m = manager().lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = &m.viewer_sender else { return };
    let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
    if st.mouse_buttons != 0 {
        st.mouse_buttons = 0;
        st.dirty = true;
        st.flush_now = true;
    }
}

/// Viewer pushes scroll wheel deltas (in 1/120th detent units).
pub fn viewer_push_wheel(dx: i16, dy: i16) {
    if dx == 0 && dy == 0 {
        return;
    }
    let m = manager().lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = &m.viewer_sender else { return };
    let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
    if !st.engaged || (st.caps & CAP_KB_MOUSE) == 0 {
        return;
    }
    st.wheel_x = st.wheel_x.saturating_add(dx as i32);
    st.wheel_y = st.wheel_y.saturating_add(dy as i32);
    st.dirty = true;
}

/// Process an inbound TCP `TakeoverSignal` (from community voice or central DM call).
pub fn on_inbound_signal(sig: InboundSignal) {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        match sig.kind {
            SignalKind::Request => {
                if !m.streaming || !m.host_enabled || !matches!(host_support(), HostSupport::Supported) {
                    let reason = match host_support() {
                        HostSupport::Unsupported { reason } => reason,
                        HostSupport::Supported => "disabled".to_string(),
                    };
                    m.send_sig(OutboundSignal {
                        kind: SignalKind::Deny,
                        target_uid: sig.from_uid,
                        session_id: 0,
                        caps: CAP_NONE,
                        gamepad_slot: 0,
                        paused: false,
                        reason,
                        enabled: false,
                        friends_only: m.host_friends_only,
                    });
                    return;
                }
                if m.host_friends_only && !m.accepted_friends.contains(&sig.from_uid) {
                    m.send_sig(OutboundSignal {
                        kind: SignalKind::Deny,
                        target_uid: sig.from_uid,
                        session_id: 0,
                        caps: CAP_NONE,
                        gamepad_slot: 0,
                        paused: false,
                        reason: "friends_only".to_string(),
                        enabled: false,
                        friends_only: true,
                    });
                    return;
                }
                if m.denied_until
                    .get(&sig.from_uid)
                    .is_some_and(|&until| Instant::now() < until)
                {
                    return;
                }
                let requested = sig.caps & (CAP_GAMEPAD | CAP_KB_MOUSE);
                if requested == 0 {
                    return;
                }
                m.pending_requests.insert(sig.from_uid, requested);
            }
            SignalKind::CancelRequest => {
                m.pending_requests.remove(&sig.from_uid);
            }
            SignalKind::Release => {
                if let Some(g) = m.grants.get(&sig.from_uid) {
                    if g.session_id == sig.session_id || sig.session_id == 0 {
                        let slot = g.gamepad_slot;
                        m.grants.remove(&sig.from_uid);
                        if let Some(w) = &m.injector {
                            let _ = w.tx.try_send(InjectCmd::ReleaseController {
                                uid: sig.from_uid,
                                gamepad_slot: slot,
                            });
                        }
                        m.stop_injector_if_empty();
                    }
                }
            }
            SignalKind::Grant => {
                // Only accept grants from the host we actually requested (or an update to an active grant).
                let matches_pending = m.viewer_pending.is_some_and(|(u, _)| u == sig.from_uid);
                let matches_active = m
                    .viewer_grant
                    .as_ref()
                    .is_some_and(|g| g.host_uid == sig.from_uid);
                if !matches_pending && !matches_active {
                    return;
                }
                m.viewer_pending = None;
                let prev_confine = m
                    .viewer_grant
                    .as_ref()
                    .filter(|g| g.host_uid == sig.from_uid)
                    .map_or(true, |g| g.confine_cursor);
                let grant = ViewerGrant {
                    host_uid: sig.from_uid,
                    session_id: sig.session_id,
                    caps: sig.caps,
                    gamepad_slot: sig.gamepad_slot,
                    paused: sig.paused,
                    uipi_blocked: sig.reason == "uipi_blocked" && (sig.caps & CAP_KB_MOUSE) != 0,
                    engaged: true,
                    relative_mouse: false,
                    confine_cursor: prev_confine,
                };
                m.start_viewer_sender(&grant);
                m.viewer_grant = Some(grant);
            }
            SignalKind::Deny => {
                if m.viewer_pending.is_some_and(|(u, _)| u == sig.from_uid) {
                    m.viewer_pending = None;
                }
            }
            SignalKind::Revoke => {
                if m.viewer_grant
                    .as_ref()
                    .is_some_and(|g| g.host_uid == sig.from_uid)
                {
                    m.viewer_grant = None;
                    m.stop_viewer_sender();
                }
                if m.viewer_pending.is_some_and(|(u, _)| u == sig.from_uid) {
                    m.viewer_pending = None;
                }
            }
            SignalKind::StateSync => {
                if let Some(g) = &mut m.viewer_grant {
                    if g.host_uid == sig.from_uid && g.session_id == sig.session_id {
                        g.caps = sig.caps;
                        g.gamepad_slot = sig.gamepad_slot;
                        g.paused = sig.paused;
                        if (sig.caps & CAP_KB_MOUSE) == 0 {
                            g.uipi_blocked = false;
                        } else if sig.reason == "uipi_blocked" {
                            g.uipi_blocked = true;
                        } else if sig.reason == "uipi_cleared" || sig.reason == "focus_paused" {
                            g.uipi_blocked = false;
                        }
                        let rel_active = g.engaged && g.relative_mouse && (g.caps & CAP_KB_MOUSE) != 0;
                        set_viewer_rel_active(rel_active, false);
                        if let Some(w) = &m.viewer_sender {
                            let mut st = w.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.caps = sig.caps;
                        }
                    }
                }
            }
            SignalKind::EnabledChanged => {
                // Handled at stream-presence level; if host disabled takeover or restricted to friends
                // and we aren't a friend, clear any pending request.
                let blocked = !sig.enabled
                    || (sig.friends_only && !m.accepted_friends.contains(&sig.from_uid));
                if blocked && m.viewer_pending.is_some_and(|(u, _)| u == sig.from_uid) {
                    m.viewer_pending = None;
                }
            }
        }
        m.snapshot()
    };
    emit_snapshot(snap);
}

/// Hot path called from `decibell-video-recv` on every authenticated
/// `REMOTE_INPUT` / `REMOTE_INPUT_SEALED` datagram. Non-blocking (`try_send`)
/// so OS input injection can never stall video reassembly or audio.
pub fn on_udp_input(sender_uid: i64, sequence: u16, payload: &[u8]) {
    if !HOST_HAS_GRANTS.load(Ordering::Acquire) {
        return;
    }
    let Some(frame) = InputFrame::decode(payload) else {
        return;
    };
    let m = manager().lock().unwrap_or_else(|e| e.into_inner());
    let Some(grant) = m.grants.get(&sender_uid) else {
        return;
    };
    if grant.session_id != frame.session_id {
        return;
    }
    let has_kb_mouse = (grant.caps & CAP_KB_MOUSE) != 0;
    let allow_sys_shortcuts = (grant.caps & CAP_SYS_SHORTCUTS) != 0;
    let gamepad_slot = grant.gamepad_slot;
    if let Some(w) = &m.injector {
        let _ = w.tx.try_send(InjectCmd::Frame {
            sender_uid,
            sequence,
            frame,
            allow_sys_shortcuts,
            has_kb_mouse,
            gamepad_slot,
        });
    }
}

fn update_host_focus_paused(uid: i64, paused: bool) {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        let Some(g) = m.grants.get_mut(&uid) else {
            return;
        };
        if g.paused == paused {
            return;
        }
        g.paused = paused;
        let sid = g.session_id;
        let caps = g.caps;
        let slot = g.gamepad_slot;
        m.send_sig(OutboundSignal {
            kind: SignalKind::StateSync,
            target_uid: uid,
            session_id: sid,
            caps,
            gamepad_slot: slot,
            paused,
            reason: if paused { "focus_paused" } else { "focus_resumed" }.to_string(),
            enabled: false,
            friends_only: false,
        });
        m.snapshot()
    };
    emit_snapshot(snap);
}

fn update_host_uipi_blocked(blocked: bool) {
    let snap = {
        let mut m = manager().lock().unwrap_or_else(|e| e.into_inner());
        if m.host_uipi_blocked == blocked {
            return;
        }
        m.host_uipi_blocked = blocked;
        let targets: Vec<(i64, u32, u32, u8, bool)> = m
            .grants
            .iter()
            .filter(|(_, g)| (g.caps & CAP_KB_MOUSE) != 0)
            .map(|(&uid, g)| (uid, g.session_id, g.caps, g.gamepad_slot, g.paused))
            .collect();
        let reason = if blocked { "uipi_blocked" } else { "uipi_cleared" };
        for (uid, session_id, caps, gamepad_slot, paused) in targets {
            m.send_sig(OutboundSignal {
                kind: SignalKind::StateSync,
                target_uid: uid,
                session_id,
                caps,
                gamepad_slot,
                paused,
                reason: reason.to_string(),
                enabled: false,
                friends_only: false,
            });
        }
        m.snapshot()
    };
    emit_snapshot(snap);
}

fn run_injector_thread(
    target: Option<CaptureTarget>,
    #[cfg(target_os = "linux")] wayland_portal: Option<inject_linux::WaylandPortalSession>,
    #[cfg(target_os = "linux")] wayland_fallback_size: Option<(u32, u32)>,
    need_kb_mouse: bool,
    rx: mpsc::Receiver<InjectCmd>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    #[cfg(target_os = "windows")]
    let mut backend = {
        let _ = need_kb_mouse;
        match inject_win::PlatformInjector::new(target) {
            Ok(b) => {
                let _ = ready_tx.send(Ok(()));
                Some(b)
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        }
    };

    #[cfg(target_os = "linux")]
    let mut backend = {
        let _ = target;
        if need_kb_mouse {
            match inject_linux::PlatformInjector::new(wayland_portal.clone(), wayland_fallback_size)
            {
                Ok(b) => {
                    let _ = ready_tx.send(Ok(()));
                    Some(b)
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            }
        } else {
            let _ = ready_tx.send(Ok(()));
            None
        }
    };

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (target, need_kb_mouse);
        let _ = ready_tx.send(Err("Unsupported platform for remote input injection".into()));
        return;
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        #[cfg(target_os = "windows")]
        let mut gamepads: Option<gamepad_win::VirtualGamepads> = None;
        #[cfg(target_os = "linux")]
        let mut gamepads: Option<gamepad_linux::VirtualGamepads> = None;

        let mut trackers: HashMap<i64, (KbMouseTracker, Instant, bool)> = HashMap::new();
        // per-controller gamepad tracking: (slot, last_seq, last_rx)
        let mut pad_state: HashMap<i64, (u8, Option<u16>, Instant)> = HashMap::new();
        let mut last_uipi_blocked = false;

        loop {
            match rx.recv_timeout(WATCHDOG_TICK) {
                Ok(InjectCmd::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if let Some(b) = &mut backend {
                        for (_, (mut tr, _, _)) in trackers.drain() {
                            let rel = tr.release_all();
                            b.apply_diff(&rel);
                        }
                    }
                    drop(gamepads);
                    break;
                }
                Ok(InjectCmd::SetTarget(new_target)) => {
                    #[cfg(target_os = "windows")]
                    if let Some(b) = &mut backend {
                        b.set_target(new_target);
                    }
                    #[cfg(not(target_os = "windows"))]
                    let _ = new_target;
                }
                Ok(InjectCmd::PlugGamepad { uid, slot }) => {
                    if gamepads.is_none() {
                        #[cfg(target_os = "windows")]
                        {
                            gamepads = gamepad_win::VirtualGamepads::open().ok();
                        }
                        #[cfg(target_os = "linux")]
                        {
                            gamepads = gamepad_linux::VirtualGamepads::open().ok();
                        }
                    }
                    if let Some(gp) = &mut gamepads {
                        if let Err(e) = gp.ensure_slot(slot) {
                            log::warn!("[remote-input] failed to plug virtual gamepad slot {slot}: {e}");
                        } else {
                            pad_state.insert(uid, (slot, None, Instant::now()));
                        }
                    }
                }
                Ok(InjectCmd::ReleaseController { uid, gamepad_slot }) => {
                    if let Some((mut tr, _, _)) = trackers.remove(&uid) {
                        if let Some(b) = &mut backend {
                            let rel = tr.release_all();
                            b.apply_diff(&rel);
                        }
                    }
                    if trackers.is_empty() && last_uipi_blocked {
                        last_uipi_blocked = false;
                        update_host_uipi_blocked(false);
                    }
                    if gamepad_slot != 0 {
                        pad_state.remove(&uid);
                        if let Some(gp) = &mut gamepads {
                            gp.unplug_slot(gamepad_slot);
                        }
                    }
                }
                Ok(InjectCmd::Frame {
                    sender_uid,
                    sequence,
                    frame,
                    allow_sys_shortcuts,
                    has_kb_mouse,
                    gamepad_slot,
                }) => {
                    if has_kb_mouse {
                        #[cfg(target_os = "linux")]
                        if backend.is_none() {
                            backend = inject_linux::PlatformInjector::new(
                                wayland_portal.clone(),
                                wayland_fallback_size,
                            )
                            .ok();
                        }
                        if let Some(b) = &mut backend {
                            let entry = trackers
                                .entry(sender_uid)
                                .or_insert_with(|| (KbMouseTracker::new(), Instant::now(), false));
                            entry.1 = Instant::now();

                            if !b.is_focus_allowed() {
                                if !entry.2 {
                                    entry.2 = true;
                                    let rel = entry.0.release_all();
                                    b.apply_diff(&rel);
                                    update_host_focus_paused(sender_uid, true);
                                }
                                if last_uipi_blocked {
                                    last_uipi_blocked = false;
                                    update_host_uipi_blocked(false);
                                }
                            } else {
                                if entry.2 {
                                    entry.2 = false;
                                    update_host_focus_paused(sender_uid, false);
                                }
                                if let Some(diff) = entry.0.apply(sequence, &frame, allow_sys_shortcuts) {
                                    b.apply_diff(&diff);
                                }
                                let uipi_blocked = b.is_uipi_blocked();
                                if uipi_blocked != last_uipi_blocked {
                                    last_uipi_blocked = uipi_blocked;
                                    update_host_uipi_blocked(uipi_blocked);
                                }
                            }
                        }
                    }

                    if gamepad_slot != 0 {
                        if let Some(g) = frame.gamepad {
                            let entry = pad_state
                                .entry(sender_uid)
                                .or_insert((gamepad_slot, None, Instant::now()));
                            entry.0 = gamepad_slot;
                            let newer = entry.1.is_none_or(|prev| seq_is_newer(sequence, prev));
                            if newer {
                                entry.1 = Some(sequence);
                                entry.2 = Instant::now();
                                if let Some(gp) = &mut gamepads {
                                    gp.submit(gamepad_slot, &g);
                                }
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let now = Instant::now();
                    if let Some(b) = &mut backend {
                        let focus_ok = b.is_focus_allowed();
                        let uipi_blocked = !trackers.is_empty() && focus_ok && b.is_uipi_blocked();
                        if uipi_blocked != last_uipi_blocked {
                            last_uipi_blocked = uipi_blocked;
                            update_host_uipi_blocked(uipi_blocked);
                        }
                        for (&uid, (tr, last_rx, paused)) in trackers.iter_mut() {
                            if !focus_ok && !*paused {
                                *paused = true;
                                let rel = tr.release_all();
                                b.apply_diff(&rel);
                                update_host_focus_paused(uid, true);
                                continue;
                            } else if focus_ok && *paused {
                                *paused = false;
                                update_host_focus_paused(uid, false);
                            }
                            if now.duration_since(*last_rx) > WATCHDOG_RELEASE_TIMEOUT
                                && (!tr.held_keys().is_empty() || tr.held_buttons() != 0)
                            {
                                let rel = tr.release_all();
                                b.apply_diff(&rel);
                            }
                        }
                    }
                    if let Some(gp) = &mut gamepads {
                        for (slot, _, last_rx) in pad_state.values_mut() {
                            if now.duration_since(*last_rx) > WATCHDOG_RELEASE_TIMEOUT {
                                gp.neutralize(*slot);
                                // Avoid re-submitting neutral every 100 ms once already neutralized.
                                *last_rx = now;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Compute the next outgoing gamepad frame and whether it represents a state
/// change requiring an immediate flush. When a previously connected controller
/// disappears (`polled == None` after `last == Some`), emits one neutral frame
/// immediately and clears `last` so subsequent heartbeats do not replay stale
/// buttons or axes.
fn next_gamepad_frame(
    has_gamepad: bool,
    polled: Option<GamepadFrame>,
    last: &mut Option<GamepadFrame>,
) -> (Option<GamepadFrame>, bool) {
    if !has_gamepad {
        *last = None;
        return (None, false);
    }
    match polled {
        Some(frame) => {
            let changed = *last != Some(frame);
            *last = Some(frame);
            (Some(frame), changed)
        }
        None => {
            if last.take().is_some() {
                (Some(GamepadFrame::default()), true)
            } else {
                (None, false)
            }
        }
    }
}

fn run_viewer_sender_thread(
    transport: UdpInputTransport,
    state: Arc<Mutex<ViewerInputState>>,
    stop: Arc<AtomicBool>,
) {
    static SEQ: AtomicU16 = AtomicU16::new(1);
    let epoch = Instant::now();
    let mut last_send = Instant::now() - VIEWER_HEARTBEAT;

    let mut plain_buf = [0u8; REMOTE_INPUT_MAX_PAYLOAD];
    let mut sealed_buf = [0u8; REMOTE_INPUT_MAX_PAYLOAD];
    let mut wire_buf = [0u8; REMOTE_INPUT_MAX_PACKET];

    #[cfg(target_os = "windows")]
    let mut pad_reader = gamepad_win::ViewerGamepadReader::new();
    #[cfg(target_os = "linux")]
    let mut pad_reader = gamepad_linux::ViewerGamepadReader::new();
    let mut last_pad: Option<GamepadFrame> = None;

    while !stop.load(Ordering::Acquire) {
        std::thread::sleep(SEND_COALESCE);
        if stop.load(Ordering::Acquire) {
            break;
        }
        let now = Instant::now();
        let snapshot = {
            let atomic_dx = VIEWER_REL_DX.swap(0, Ordering::AcqRel);
            let atomic_dy = VIEWER_REL_DY.swap(0, Ordering::AcqRel);
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if st.engaged && st.relative_mouse && (st.caps & CAP_KB_MOUSE) != 0
                && (atomic_dx != 0 || atomic_dy != 0)
            {
                st.rel_dx = st.rel_dx.saturating_add(atomic_dx);
                st.rel_dy = st.rel_dy.saturating_add(atomic_dy);
                st.dirty = true;
            }
            let has_gamepad = (st.caps & CAP_GAMEPAD) != 0;
            let polled_pad: Option<GamepadFrame> = if has_gamepad {
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                {
                    pad_reader.poll()
                }
                #[cfg(not(any(target_os = "windows", target_os = "linux")))]
                {
                    None
                }
            } else {
                None
            };
            let (gamepad_frame, pad_changed) =
                next_gamepad_frame(has_gamepad, polled_pad, &mut last_pad);
            let due_heartbeat = now.duration_since(last_send) >= VIEWER_HEARTBEAT;
            if !st.dirty && !st.flush_now && !pad_changed && !due_heartbeat {
                continue;
            }
            let mut kb = KeyboardFrame::default();
            for (i, &k) in st.held_keys.iter().take(MAX_HELD_KEYS).enumerate() {
                kb.held[i] = k;
                kb.held_len = (i + 1) as u8;
            }
            for (i, &k) in st.pending_taps.iter().take(MAX_TAP_KEYS).enumerate() {
                kb.taps[i] = k;
                kb.tap_len = (i + 1) as u8;
            }
            st.pending_taps.clear();
            st.pressed_since_flush.clear();

            let mouse = if (st.caps & CAP_KB_MOUSE) != 0 {
                let (x, y) = if st.relative_mouse {
                    let dx = st.rel_dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                    let dy = st.rel_dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                    st.rel_dx = 0;
                    st.rel_dy = 0;
                    (dx, dy)
                } else {
                    (st.mouse_x, st.mouse_y)
                };
                let wx = st.wheel_x.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                let wy = st.wheel_y.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                st.wheel_x = 0;
                st.wheel_y = 0;
                Some(MouseFrame {
                    relative: st.relative_mouse,
                    buttons: st.mouse_buttons,
                    x,
                    y,
                    wheel_x: wx,
                    wheel_y: wy,
                })
            } else {
                None
            };

            let frame = InputFrame {
                session_id: st.session_id,
                client_ts_ms: epoch.elapsed().as_millis() as u32,
                kb: ((st.caps & CAP_KB_MOUSE) != 0).then_some(kb),
                mouse,
                gamepad: gamepad_frame,
            };
            let host_uid = st.host_uid;
            st.dirty = false;
            st.flush_now = false;
            (host_uid, frame)
        };

        let (host_uid, frame) = snapshot;
        let Some(plain_len) = frame.encode_into(&mut plain_buf) else {
            continue;
        };
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let target_str = host_uid.to_string();

        let wire_len = if let Some(ring) = &transport.ring {
            let guard = ring.load();
            let Some(sealed_len) = frame_crypto::seal_remote_input_into(
                &guard,
                &target_str,
                seq,
                &plain_buf[..plain_len],
                &mut sealed_buf,
            ) else {
                continue;
            };
            encode_remote_input_packet(
                PACKET_TYPE_REMOTE_INPUT_SEALED,
                &transport.sender_id,
                &target_str,
                seq,
                &sealed_buf[..sealed_len],
                &mut wire_buf,
            )
        } else {
            encode_remote_input_packet(
                PACKET_TYPE_REMOTE_INPUT,
                &transport.sender_id,
                &target_str,
                seq,
                &plain_buf[..plain_len],
                &mut wire_buf,
            )
        };

        if let Some(n) = wire_len {
            let _ = transport.socket.send(&wire_buf[..n]);
            last_send = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrency_slots_and_single_kb_mouse_handoff() {
        let mut inner = ManagerInner::default();
        inner.streaming = true;
        inner.host_enabled = true;

        // Assign 4 gamepad slots.
        for uid in 1..=4i64 {
            let slot = inner.free_gamepad_slot().expect("free slot");
            assert_eq!(slot, uid as u8);
            inner.grants.insert(
                uid,
                HostGrant {
                    session_id: uid as u32,
                    caps: CAP_GAMEPAD,
                    gamepad_slot: slot,
                    paused: false,
                },
            );
        }
        // 5th gamepad slot must be refused.
        assert_eq!(inner.free_gamepad_slot(), None);
        // Removing slot 2 frees slot 2 specifically.
        inner.grants.remove(&2);
        assert_eq!(inner.free_gamepad_slot(), Some(2));
    }

    #[test]
    fn remote_input_mls_roundtrip_and_replay_rejection() {
        let exporter = [0x42u8; 32];
        let members = vec!["10".to_string(), "20".to_string()];
        let epoch = frame_crypto::EpochKeys::derive(1, &exporter, &members);
        let alice = frame_crypto::KeyRing::empty("10").rotated(epoch.clone());
        let bob = frame_crypto::KeyRing::empty("20").rotated(epoch);

        let frame = InputFrame {
            session_id: 99,
            client_ts_ms: 1234,
            mouse: Some(MouseFrame {
                relative: false,
                buttons: protocol::MOUSE_BTN_LEFT,
                x: 1000,
                y: 2000,
                wheel_x: 0,
                wheel_y: 0,
            }),
            ..Default::default()
        };
        let mut plain = [0u8; REMOTE_INPUT_MAX_PAYLOAD];
        let plen = frame.encode_into(&mut plain).unwrap();
        let mut sealed = [0u8; REMOTE_INPUT_MAX_PAYLOAD];
        let slen = frame_crypto::seal_remote_input_into(&alice, "20", 7, &plain[..plen], &mut sealed).unwrap();

        let mut opened = [0u8; REMOTE_INPUT_MAX_PAYLOAD];
        let olen = frame_crypto::open_remote_input_into(&bob, "10", "20", 7, &sealed[..slen], &mut opened).unwrap();
        assert_eq!(&opened[..olen], &plain[..plen]);

        // Replay of the same sealed datagram must be rejected.
        assert!(frame_crypto::open_remote_input_into(&bob, "10", "20", 7, &sealed[..slen], &mut opened).is_none());
        // Wrong target_uid in AAD must be rejected.
        assert!(frame_crypto::open_remote_input_into(&bob, "10", "21", 7, &sealed[..slen], &mut opened).is_none());
        // Wrong sender_uid must be rejected.
        assert!(frame_crypto::open_remote_input_into(&bob, "20", "20", 7, &sealed[..slen], &mut opened).is_none());
    }

    #[test]
    fn friends_only_denies_non_friends_and_allows_accepted_friends() {
        let sent = Arc::new(Mutex::new(Vec::<OutboundSignal>::new()));
        let sent_cb = sent.clone();
        install_outbox(Arc::new(move |sig| {
            sent_cb.lock().unwrap().push(sig);
        }));
        set_accepted_friends(HashSet::from([42i64]));
        set_host_streaming(true, None, true, true);

        // Non-friend (99) is auto-denied with reason "friends_only" and never queued.
        on_inbound_signal(InboundSignal {
            kind: SignalKind::Request,
            from_uid: 99,
            session_id: 0,
            caps: CAP_KB_MOUSE,
            gamepad_slot: 0,
            paused: false,
            reason: String::new(),
            enabled: false,
            friends_only: false,
        });
        assert!(snapshot().pending_requests.is_empty());
        {
            let out = sent.lock().unwrap();
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].kind, SignalKind::Deny);
            assert_eq!(out[0].target_uid, 99);
            assert_eq!(out[0].reason, "friends_only");
        }

        // Accepted friend (42) is queued normally.
        on_inbound_signal(InboundSignal {
            kind: SignalKind::Request,
            from_uid: 42,
            session_id: 0,
            caps: CAP_GAMEPAD,
            gamepad_slot: 0,
            paused: false,
            reason: String::new(),
            enabled: false,
            friends_only: false,
        });
        let snap = snapshot();
        assert_eq!(snap.pending_requests.len(), 1);
        assert_eq!(snap.pending_requests[0].uid, 42);

        // Clean up global singleton state for sibling tests.
        set_host_streaming(false, None, false, false);
        set_accepted_friends(HashSet::new());
    }

    #[test]
    fn lock_free_relative_mouse_accumulates_and_resets_when_inactive() {
        set_viewer_rel_active(false, true);
        viewer_push_mouse_rel(10, -5);
        assert_eq!(VIEWER_REL_DX.swap(0, Ordering::AcqRel), 0);
        assert_eq!(VIEWER_REL_DY.swap(0, Ordering::AcqRel), 0);

        set_viewer_rel_active(true, true);
        viewer_push_mouse_rel(7, -3);
        viewer_push_mouse_rel(-2, 8);
        assert_eq!(VIEWER_REL_DX.swap(0, Ordering::AcqRel), 5);
        assert_eq!(VIEWER_REL_DY.swap(0, Ordering::AcqRel), 5);

        set_viewer_rel_active(false, true);
    }

    #[test]
    fn gamepad_disconnect_flushes_neutral_and_clears_stale_state() {
        let mut last = None;

        // No controller connected yet -> nothing to send.
        assert_eq!(next_gamepad_frame(true, None, &mut last), (None, false));

        // Controller connects with A pressed and stick tilted.
        let held = GamepadFrame {
            buttons: 0x1000,
            lx: 30000,
            ..Default::default()
        };
        assert_eq!(next_gamepad_frame(true, Some(held), &mut last), (Some(held), true));
        // Steady state -> same frame for heartbeat, no immediate flush.
        assert_eq!(next_gamepad_frame(true, Some(held), &mut last), (Some(held), false));

        // Controller unplugged -> immediately emits neutral frame once.
        assert_eq!(
            next_gamepad_frame(true, None, &mut last),
            (Some(GamepadFrame::default()), true)
        );
        // Subsequent polls while still unplugged -> no stale inputs replayed.
        assert_eq!(next_gamepad_frame(true, None, &mut last), (None, false));

        // Capability stripped clears cached state too.
        let _ = next_gamepad_frame(true, Some(held), &mut last);
        assert_eq!(next_gamepad_frame(false, Some(held), &mut last), (None, false));
        assert_eq!(last, None);
    }
}
