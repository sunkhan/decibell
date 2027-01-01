//! Auto-away idle & screen-lock detection (docs/superpowers/specs/2026-10-11-user-status-design.md).
//!
//! - **Linux Wayland**: `ext-idle-notify-v1` (KWin, Sway, Hyprland, niri, …) pushes
//!   `idled` / `resumed` via [`subscribe`] (`CoreEvent::SystemIdleChanged`); GNOME
//!   Mutter falls back to `org.gnome.Mutter.IdleMonitor`; screen lock comes from
//!   `org.freedesktop.ScreenSaver` / `org.gnome.ScreenSaver`.
//! - **macOS**: CoreGraphics (`CGSessionCopyCurrentDictionary` for screen lock and
//!   `CGEventSourceSecondsSinceLastEventType` for idle seconds) queried on demand
//!   with zero polling threads or timers (`subscribe` returns `false`).
//! - **X11 / Windows**: answered directly by the client's platform layer (`state`
//!   returns `"unsupported"`).

/// "idle" | "active" | "locked" | "unsupported" for a threshold in seconds.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn state(_threshold_secs: u32) -> &'static str {
    "unsupported"
}

/// Emit `SystemIdleChanged` on every idle / resumed transition past
/// `threshold_secs`. True when events will come (a Wayland compositor with
/// ext-idle-notify); false: keep asking [`state`] (GNOME, X11, Windows,
/// macOS). Screen lock is not an event: `state` still reports it.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn subscribe(_threshold_secs: u32) -> bool {
    false
}

/// Seconds since the last HID input event when directly queryable without a
/// polling thread (macOS CoreGraphics). Returns `None` on other platforms or
/// if unavailable.
pub fn idle_seconds() -> Option<f64> {
    #[cfg(target_os = "macos")]
    {
        macos::idle_seconds()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
pub use linux::{state, subscribe};

#[cfg(target_os = "macos")]
pub use macos::{state, subscribe};

#[cfg(target_os = "macos")]
mod macos {
    extern "C" {
        fn decibell_macos_screen_locked() -> bool;
        fn decibell_macos_idle_seconds() -> f64;
    }

    pub fn idle_seconds() -> Option<f64> {
        let secs = unsafe { decibell_macos_idle_seconds() };
        (secs >= 0.0 && secs.is_finite()).then_some(secs)
    }

    pub fn state(threshold_secs: u32) -> &'static str {
        if unsafe { decibell_macos_screen_locked() } {
            return "locked";
        }
        match idle_seconds() {
            Some(secs) if secs >= f64::from(threshold_secs) => "idle",
            Some(_) => "active",
            None => "unsupported",
        }
    }

    pub fn subscribe(_threshold_secs: u32) -> bool {
        false
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex, OnceLock};
    use std::time::Duration;

    use wayland_client::globals::{registry_queue_init, GlobalListContents};
    use wayland_client::protocol::{wl_registry, wl_seat};
    use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
    use wayland_protocols::ext::idle_notify::v1::client::{
        ext_idle_notification_v1::{self, ExtIdleNotificationV1},
        ext_idle_notifier_v1::ExtIdleNotifierV1,
    };

    pub fn state(threshold_secs: u32) -> &'static str {
        if screen_locked() {
            return "locked";
        }
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return "unsupported";
        }
        if let Some(idle) = wayland_idle(threshold_secs) {
            return if idle { "idle" } else { "active" };
        }
        match mutter_idle_ms() {
            Some(ms) if ms >= u64::from(threshold_secs) * 1000 => "idle",
            Some(_) => "active",
            None => "unsupported",
        }
    }

    // ── Screen lock / GNOME idle over D-Bus ────────────────────────────

    fn session_bus() -> Option<&'static zbus::blocking::Connection> {
        static BUS: OnceLock<Option<zbus::blocking::Connection>> = OnceLock::new();
        BUS.get_or_init(|| zbus::blocking::Connection::session().ok()).as_ref()
    }

    fn screen_locked() -> bool {
        let Some(bus) = session_bus() else { return false };
        for (dest, path) in [
            ("org.freedesktop.ScreenSaver", "/ScreenSaver"),
            ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver"),
        ] {
            if let Ok(reply) = bus.call_method(Some(dest), path, Some(dest), "GetActive", &()) {
                if let Ok(active) = reply.body().deserialize::<bool>() {
                    return active;
                }
            }
        }
        false
    }

    fn mutter_idle_ms() -> Option<u64> {
        let reply = session_bus()?
            .call_method(
                Some("org.gnome.Mutter.IdleMonitor"),
                "/org/gnome/Mutter/IdleMonitor/Core",
                Some("org.gnome.Mutter.IdleMonitor"),
                "GetIdletime",
                &(),
            )
            .ok()?;
        reply.body().deserialize::<u64>().ok()
    }

    // ── Wayland ext-idle-notify watcher ────────────────────────────────

    /// One watcher thread per threshold; replaced when the threshold changes.
    struct Watch {
        threshold_secs: u32,
        idle: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        /// Wakes the thread out of its poll to see `stop`.
        wake: std::io::PipeWriter,
    }

    impl Watch {
        fn end(&mut self) {
            use std::io::Write;
            self.stop.store(true, Ordering::Relaxed);
            let _ = self.wake.write(&[1]);
        }
    }

    static WATCH: Mutex<Option<Watch>> = Mutex::new(None);
    /// The compositor offers no ext-idle-notify (e.g. GNOME): stop trying.
    static NO_NOTIFIER: AtomicBool = AtomicBool::new(false);
    /// A client subscribed: transitions are emitted as events.
    static EMIT: AtomicBool = AtomicBool::new(false);

    pub fn subscribe(threshold_secs: u32) -> bool {
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return false;
        }
        EMIT.store(true, Ordering::Relaxed);
        wayland_idle(threshold_secs.max(1)).is_some()
    }

    fn wayland_idle(threshold_secs: u32) -> Option<bool> {
        if NO_NOTIFIER.load(Ordering::Relaxed) {
            return None;
        }
        let mut watch = WATCH.lock().ok()?;
        if let Some(w) = watch.as_ref() {
            if w.threshold_secs == threshold_secs && !w.stop.load(Ordering::Relaxed) {
                return Some(w.idle.load(Ordering::Relaxed));
            }
        }
        if let Some(mut w) = watch.take() {
            w.end();
        }

        let idle = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (wake_rx, wake) = std::io::pipe().ok()?;
        let (ready_tx, ready_rx) = mpsc::channel::<bool>();
        {
            let (idle, stop) = (idle.clone(), stop.clone());
            std::thread::Builder::new()
                .name("system-idle".into())
                .spawn(move || run(threshold_secs, idle, stop.clone(), wake_rx, ready_tx))
                .ok()?;
        }
        let mut w = Watch { threshold_secs, idle: idle.clone(), stop, wake };
        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(true) => {
                *watch = Some(w);
                Some(idle.load(Ordering::Relaxed))
            }
            Ok(false) => {
                NO_NOTIFIER.store(true, Ordering::Relaxed);
                None
            }
            Err(_) => {
                w.end();
                None
            }
        }
    }

    struct IdleState {
        idle: Arc<AtomicBool>,
        threshold_secs: u32,
    }

    fn run(
        threshold_secs: u32,
        idle: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        wake: std::io::PipeReader,
        ready: mpsc::Sender<bool>,
    ) {
        let setup = || -> Result<_, String> {
            let conn = Connection::connect_to_env().map_err(|e| format!("connect: {e}"))?;
            let (globals, queue) = registry_queue_init::<IdleState>(&conn)
                .map_err(|e| format!("registry: {e}"))?;
            let qh = queue.handle();
            let notifier: ExtIdleNotifierV1 = globals
                .bind(&qh, 1..=2, ())
                .map_err(|e| format!("ext_idle_notifier_v1: {e}"))?;
            let seat: wl_seat::WlSeat =
                globals.bind(&qh, 1..=1, ()).map_err(|e| format!("wl_seat: {e}"))?;
            let timeout_ms = threshold_secs.saturating_mul(1000);
            let notification = if notifier.version() >= 2 {
                notifier.get_input_idle_notification(timeout_ms, &seat, &qh, ())
            } else {
                notifier.get_idle_notification(timeout_ms, &seat, &qh, ())
            };
            Ok((conn, queue, notifier, seat, notification))
        };
        let (conn, mut queue, notifier, seat, notification) = match setup() {
            Ok(v) => v,
            Err(e) => {
                log::info!("[system-idle] no Wayland idle source: {e}");
                let _ = ready.send(false);
                return;
            }
        };
        let mut st = IdleState { idle, threshold_secs };
        let _ = ready.send(true);

        // Sleep until the compositor sends something or the pipe says stop
        // (a threshold change replaces this thread): no poll timeout.
        while !stop.load(Ordering::Relaxed) {
            if queue.dispatch_pending(&mut st).is_err() || conn.flush().is_err() {
                break;
            }
            let Some(guard) = queue.prepare_read() else { continue };
            let mut pfds = [
                libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            // SAFETY: two valid pollfds for the duration of the call.
            let ready_fds = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
            if ready_fds > 0 && pfds[0].revents != 0 {
                if guard.read().is_err() {
                    break;
                }
            } else {
                drop(guard);
            }
        }
        notification.destroy();
        notifier.destroy();
        if seat.version() >= 5 {
            seat.release();
        }
        let _ = conn.flush();
        stop.store(true, Ordering::Relaxed);
    }

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for IdleState {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_seat::WlSeat, ()> for IdleState {
        fn event(
            _: &mut Self,
            _: &wl_seat::WlSeat,
            _: wl_seat::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ExtIdleNotifierV1, ()> for IdleState {
        fn event(
            _: &mut Self,
            _: &ExtIdleNotifierV1,
            _: <ExtIdleNotifierV1 as Proxy>::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ExtIdleNotificationV1, ()> for IdleState {
        fn event(
            state: &mut Self,
            _: &ExtIdleNotificationV1,
            event: ext_idle_notification_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let idle = match event {
                ext_idle_notification_v1::Event::Idled => true,
                ext_idle_notification_v1::Event::Resumed => false,
                _ => return,
            };
            if state.idle.swap(idle, Ordering::Relaxed) != idle && EMIT.load(Ordering::Relaxed) {
                crate::events::emit_system_idle_changed(idle, state.threshold_secs);
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    /// Where there is a Wayland session with ext-idle-notify (the dev box's
    /// KWin) a subscription starts the watcher and answers at once, and a
    /// threshold change replaces the watcher without waiting on a poll
    /// timeout; anywhere else it says "keep asking". No idle period is
    /// waited for (that would need minutes without input).
    #[test]
    fn subscribe_answers_and_replaces_its_watcher_promptly() {
        let t0 = std::time::Instant::now();
        let first = super::subscribe(3600);
        let again = super::subscribe(3600);
        assert_eq!(first, again);
        let replaced = super::subscribe(3601);
        assert_eq!(first, replaced);
        assert!(t0.elapsed() < std::time::Duration::from_secs(3), "{:?}", t0.elapsed());
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            assert!(!first);
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    #[test]
    fn macos_state_and_idle_seconds_are_valid() {
        let st = super::state(600);
        assert!(
            matches!(st, "locked" | "idle" | "active" | "unsupported"),
            "unexpected state: {st}"
        );
        assert!(!super::subscribe(600));
        if let Some(secs) = super::idle_seconds() {
            assert!(secs >= 0.0 && secs.is_finite(), "invalid idle_seconds: {secs}");
        }
    }
}
