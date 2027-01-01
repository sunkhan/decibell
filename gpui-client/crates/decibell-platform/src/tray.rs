//! System tray icon and "Minimize Decibell to system tray" behaviour.
//!
//! When `settings.minimize_to_tray` is enabled (the default):
//! - A tray icon lives in the OS notification area (Windows: `Shell_NotifyIconW` on a dedicated
//!   hidden top-level window that also handles `TaskbarCreated` restarts; Linux:
//!   `org.kde.StatusNotifierItem` + `com.canonical.dbusmenu` over `zbus`).
//! - Clicking the window's Close button (`CloseHandler`) hides/minimises the window into the tray
//!   instead of closing it, while `Alt+F4`, taskbar Close, and Task Manager / OS termination
//!   (`Window::on_window_should_close`) still quit cleanly.
//! - Left-clicking the tray icon or picking "Open Decibell" (or starting a second instance)
//!   restores and activates the window; picking "Quit Decibell" quits through [`crate::QuitGuard`].
//! - Turning the setting off removes the tray icon (and restores the window if hidden).
//! - On app quit, the tray icon is removed synchronously before exit so no ghost icon lingers.

use std::cell::Cell;
use std::rc::Rc;

use decibell_model::Model;
use futures::StreamExt as _;
use gpui::{AnyWindowHandle, App, Subscription, Window};

/// Action sent from the platform tray backend back to GPUI's UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    Open { token: Option<String> },
    Quit,
}

/// Shared handle to the installed system tray service.
#[derive(Clone)]
pub struct Tray {
    window: AnyWindowHandle,
    enabled: Rc<Cell<bool>>,
    hidden: Rc<Cell<bool>>,
    backend: Backend,
}

impl Tray {
    /// Called by `CloseHandler` (the title bar's Close button).
    ///
    /// Returns `true` when the close was intercepted to minimize to tray; returns `false` when
    /// normal close/quit should proceed (setting is off, or Linux has no tray host registered).
    pub fn minimize_on_close(&self, window: &mut Window, cx: &mut App) -> bool {
        let setting_on = cx
            .try_global::<Model>()
            .map_or(self.enabled.get(), |m| m.settings.read(cx).get().minimize_to_tray);
        if !setting_on || !self.backend.is_available() {
            return false;
        }
        crate::flush_window_state(cx);
        if hide_window(window) {
            self.hidden.set(true);
            crate::marker(format_args!("tray minimized"));
            true
        } else {
            false
        }
    }

    /// Shows and focuses the main window (from tray click, "Open Decibell", second-instance launch,
    /// or when the quit guard needs to show its confirmation modal).
    pub fn restore(&self, token: Option<&str>, cx: &mut App) {
        self.hidden.set(false);
        restore_window(self.window, token, cx);
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden.get()
    }

    fn apply_setting(&self, enabled: bool, cx: &mut App) {
        self.enabled.set(enabled);
        self.backend.set_visible(enabled);
        if !enabled && self.hidden.get() {
            self.restore(None, cx);
        }
    }
}

/// Restores `window` if hidden/minimised and brings it to the foreground.
pub fn restore_window(window: AnyWindowHandle, token: Option<&str>, cx: &mut App) {
    let token = token.map(str::to_owned);
    let _ = window.update(cx, |_, window, _| {
        show_window(window);
        match token.as_deref() {
            Some(token) => window.activate_window_with_token(token),
            None => window.activate_window(),
        }
    });
}

/// Installs the tray service on `window` and returns the handle plus subscriptions to keep alive.
pub(crate) fn install(window: AnyWindowHandle, cx: &mut App) -> (Tray, Vec<Subscription>) {
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<TrayAction>();
    let backend = Backend::start(tx, cx);
    let tray = Tray {
        window,
        enabled: Rc::new(Cell::new(false)),
        hidden: Rc::new(Cell::new(false)),
        backend,
    };

    let mut subscriptions = Vec::new();
    if let Some(model) = cx.try_global::<Model>().cloned() {
        // Apply immediately only if settings are already loaded (e.g. fixtures/tests); otherwise
        // wait for `Settings::apply_loaded` so we never flash a tray icon when the saved setting
        // is off.
        if model.settings.read(cx).is_loaded() {
            let enabled = model.settings.read(cx).get().minimize_to_tray;
            tray.apply_setting(enabled, cx);
        }
        let tray_for_settings = tray.clone();
        subscriptions.push(cx.observe(&model.settings, move |settings, cx| {
            let s = settings.read(cx);
            if !s.is_loaded() {
                return;
            }
            let want = s.get().minimize_to_tray;
            if want != tray_for_settings.enabled.get() {
                tray_for_settings.apply_setting(want, cx);
            }
        }));
    }

    let backend_for_quit = tray.backend.clone();
    subscriptions.push(cx.on_app_quit(move |_| {
        backend_for_quit.shutdown();
        async {}
    }));

    let tray_for_events = tray.clone();
    cx.spawn(async move |cx| {
        while let Some(action) = rx.next().await {
            let tray = tray_for_events.clone();
            cx.update(move |cx| match action {
                TrayAction::Open { token } => {
                    crate::marker(format_args!("tray open"));
                    tray.restore(token.as_deref(), cx);
                }
                TrayAction::Quit => {
                    crate::marker(format_args!("tray quit"));
                    match crate::quit_guard(cx) {
                        Some(guard) => guard.update(cx, |g, cx| g.quit_app(|_| {}, cx)),
                        None => cx.quit(),
                    }
                }
            });
        }
    })
    .detach();

    (tray, subscriptions)
}

// ── Platform window hide / show ────────────────────────────────────────────────────────────────

#[cfg(windows)]
fn hide_window(window: &mut Window) -> bool {
    crate::win32::hide_window(window)
}

#[cfg(windows)]
fn show_window(window: &mut Window) {
    crate::win32::show_window(window);
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn hide_window(window: &mut Window) -> bool {
    if let Some(xid) = x11_window_id(window) {
        if x11_withdraw(xid) {
            return true;
        }
    }
    // Wayland's xdg_toplevel has no client-side hide without destroying the surface; minimizing
    // keeps the single main window alive and tray Activate brings it back.
    window.minimize_window();
    true
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn show_window(window: &mut Window) {
    if let Some(xid) = x11_window_id(window) {
        x11_map(xid);
    }
}

#[cfg(target_os = "macos")]
fn macos_ns_window(window: &Window) -> Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    let ns_view_ptr = appkit.ns_view.as_ptr().cast::<objc2_app_kit::NSView>();
    // SAFETY: `RawWindowHandle::AppKit::ns_view` is a valid non-null `NSView *`
    // owned by GPUI's `MacWindow` for the lifetime of `&Window` on the main thread.
    let ns_view: &objc2_app_kit::NSView = unsafe { &*ns_view_ptr };
    ns_view.window()
}

#[cfg(target_os = "macos")]
fn hide_window(window: &mut Window) -> bool {
    if let Some(ns_window) = macos_ns_window(window) {
        ns_window.orderOut(None);
        return true;
    }
    false
}

#[cfg(target_os = "macos")]
fn show_window(window: &mut Window) {
    if let Some(mtm) = objc2::MainThreadMarker::new() {
        let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
    }
    if let Some(ns_window) = macos_ns_window(window) {
        if ns_window.isMiniaturized() {
            ns_window.deminiaturize(None);
        }
        ns_window.makeKeyAndOrderFront(None);
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "freebsd", target_os = "macos")))]
fn hide_window(window: &mut Window) -> bool {
    window.minimize_window();
    true
}

#[cfg(not(any(windows, target_os = "linux", target_os = "freebsd", target_os = "macos")))]
fn show_window(_window: &mut Window) {}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn x11_window_id(window: &Window) -> Option<u32> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Xcb(h) => Some(h.window.get()),
        RawWindowHandle::Xlib(h) => u32::try_from(h.window).ok(),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn x11_withdraw(xid: u32) -> bool {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt as _, EventMask, UnmapNotifyEvent};
    let Ok((conn, screen_num)) = x11rb::connect(None) else { return false };
    let root = conn.setup().roots[screen_num].root;
    if conn.unmap_window(xid).is_err() {
        return false;
    }
    // ICCCM §4.1.4: notify the window manager that the window is being withdrawn.
    let event = UnmapNotifyEvent {
        response_type: x11rb::protocol::xproto::UNMAP_NOTIFY_EVENT,
        sequence: 0,
        event: root,
        window: xid,
        from_configure: false,
    };
    let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    let _ = conn.send_event(false, root, mask, event);
    conn.flush().is_ok()
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn x11_map(xid: u32) {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::ConnectionExt as _;
    if let Ok((conn, _)) = x11rb::connect(None) {
        let _ = conn.map_window(xid);
        let _ = conn.flush();
    }
}

// ── Windows backend ────────────────────────────────────────────────────────────────────────────

#[cfg(windows)]
#[derive(Clone)]
struct Backend {
    inner: crate::win32::WinTray,
}

#[cfg(windows)]
impl Backend {
    fn start(tx: futures::channel::mpsc::UnboundedSender<TrayAction>, cx: &mut App) -> Self {
        let (win_tx, mut win_rx) = futures::channel::mpsc::unbounded();
        let inner = crate::win32::WinTray::start(win_tx);
        cx.spawn(async move |_| {
            while let Some(event) = win_rx.next().await {
                let action = match event {
                    crate::win32::TrayEvent::Open => TrayAction::Open { token: None },
                    crate::win32::TrayEvent::Quit => TrayAction::Quit,
                };
                if tx.unbounded_send(action).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self { inner }
    }

    fn set_visible(&self, visible: bool) {
        self.inner.set_visible(visible);
    }

    fn is_available(&self) -> bool {
        true
    }

    fn shutdown(&self) {
        self.inner.shutdown();
    }
}

// ── Linux StatusNotifierItem backend ───────────────────────────────────────────────────────────

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[derive(Clone)]
struct Backend {
    host_available: std::sync::Arc<std::sync::atomic::AtomicBool>,
    cmd_tx: futures::channel::mpsc::UnboundedSender<LinuxTrayCmd>,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
enum LinuxTrayCmd {
    SetVisible(bool),
    Shutdown,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
impl Backend {
    fn start(tx: futures::channel::mpsc::UnboundedSender<TrayAction>, cx: &mut App) -> Self {
        let host_available = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = futures::channel::mpsc::unbounded();
        let avail = host_available.clone();
        gpui::AppContext::background_spawn(cx, async move {
            linux_sni::run(cmd_rx, tx, avail).await;
        })
        .detach();
        Self { host_available, cmd_tx }
    }

    fn set_visible(&self, visible: bool) {
        let _ = self.cmd_tx.unbounded_send(LinuxTrayCmd::SetVisible(visible));
    }

    fn is_available(&self) -> bool {
        self.host_available.load(std::sync::atomic::Ordering::Acquire)
    }

    fn shutdown(&self) {
        let _ = self.cmd_tx.unbounded_send(LinuxTrayCmd::Shutdown);
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux_sni {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use futures::StreamExt as _;
    use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
    use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

    use super::{LinuxTrayCmd, TrayAction};

    const WATCHER_DEST: &str = "org.kde.StatusNotifierWatcher";
    const WATCHER_PATH: &str = "/StatusNotifierWatcher";
    const WATCHER_IFACE: &str = "org.kde.StatusNotifierWatcher";
    const ITEM_PATH: &str = "/StatusNotifierItem";
    const MENU_PATH: &str = "/MenuBar";

    const MENU_ID_OPEN: i32 = 1;
    const MENU_ID_QUIT: i32 = 2;

    struct StatusNotifierItem {
        tx: UnboundedSender<TrayAction>,
        pending_token: Arc<Mutex<Option<String>>>,
        pixmap: Vec<(i32, i32, Vec<u8>)>,
    }

    #[zbus::interface(name = "org.kde.StatusNotifierItem")]
    impl StatusNotifierItem {
        #[zbus(property)]
        fn category(&self) -> &str {
            "Communications"
        }

        #[zbus(property)]
        fn id(&self) -> &str {
            "decibell"
        }

        #[zbus(property)]
        fn title(&self) -> &str {
            "Decibell"
        }

        #[zbus(property)]
        fn status(&self) -> &str {
            "Active"
        }

        #[zbus(property)]
        fn window_id(&self) -> i32 {
            0
        }

        #[zbus(property)]
        fn icon_name(&self) -> &str {
            "decibell"
        }

        #[zbus(property)]
        fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
            self.pixmap.clone()
        }

        #[zbus(property)]
        fn menu(&self) -> OwnedObjectPath {
            ObjectPath::try_from(MENU_PATH).expect("valid menu object path").into()
        }

        #[zbus(property)]
        fn item_is_menu(&self) -> bool {
            false
        }

        fn provide_xdg_activation_token(&self, token: String) {
            if let Ok(mut slot) = self.pending_token.lock() {
                *slot = (!token.is_empty()).then_some(token);
            }
        }

        fn activate(&self, _x: i32, _y: i32) {
            let token = self.pending_token.lock().ok().and_then(|mut s| s.take());
            let _ = self.tx.unbounded_send(TrayAction::Open { token });
        }

        fn secondary_activate(&self, _x: i32, _y: i32) {
            let token = self.pending_token.lock().ok().and_then(|mut s| s.take());
            let _ = self.tx.unbounded_send(TrayAction::Open { token });
        }

        fn context_menu(&self, _x: i32, _y: i32) {}

        fn scroll(&self, _delta: i32, _orientation: &str) {}
    }

    struct DbusMenu {
        tx: UnboundedSender<TrayAction>,
    }

    type MenuLayout = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

    fn menu_item(id: i32, label: &str) -> OwnedValue {
        let mut props: HashMap<String, OwnedValue> = HashMap::new();
        props.insert("label".into(), Value::from(label).try_into().expect("string OwnedValue"));
        props.insert("enabled".into(), Value::from(true).try_into().expect("bool OwnedValue"));
        props.insert("visible".into(), Value::from(true).try_into().expect("bool OwnedValue"));
        let layout: MenuLayout = (id, props, Vec::new());
        OwnedValue::try_from(Value::from(layout)).expect("menu layout OwnedValue")
    }

    fn root_layout() -> MenuLayout {
        let mut props: HashMap<String, OwnedValue> = HashMap::new();
        props.insert(
            "children-display".into(),
            Value::from("submenu").try_into().expect("string OwnedValue"),
        );
        (0, props, vec![menu_item(MENU_ID_OPEN, "Open Decibell"), menu_item(MENU_ID_QUIT, "Quit Decibell")])
    }

    #[zbus::interface(name = "com.canonical.dbusmenu")]
    impl DbusMenu {
        #[zbus(property)]
        fn version(&self) -> u32 {
            3
        }

        #[zbus(property)]
        fn status(&self) -> &str {
            "normal"
        }

        fn get_layout(&self, _parent_id: i32, _recursion_depth: i32, _property_names: Vec<String>) -> (u32, MenuLayout) {
            (1, root_layout())
        }

        fn get_group_properties(
            &self,
            ids: Vec<i32>,
            _property_names: Vec<String>,
        ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
            ids.into_iter()
                .filter_map(|id| {
                    let label = match id {
                        MENU_ID_OPEN => "Open Decibell",
                        MENU_ID_QUIT => "Quit Decibell",
                        _ => return None,
                    };
                    let mut props: HashMap<String, OwnedValue> = HashMap::new();
                    props.insert("label".into(), Value::from(label).try_into().ok()?);
                    props.insert("enabled".into(), Value::from(true).try_into().ok()?);
                    props.insert("visible".into(), Value::from(true).try_into().ok()?);
                    Some((id, props))
                })
                .collect()
        }

        fn get_property(&self, id: i32, name: String) -> OwnedValue {
            let value = match (id, name.as_str()) {
                (MENU_ID_OPEN, "label") => Value::from("Open Decibell"),
                (MENU_ID_QUIT, "label") => Value::from("Quit Decibell"),
                (_, "enabled" | "visible") => Value::from(true),
                _ => Value::from(""),
            };
            OwnedValue::try_from(value).expect("property OwnedValue")
        }

        fn event(&self, id: i32, event_id: String, _data: Value<'_>, _timestamp: u32) {
            if event_id != "clicked" {
                return;
            }
            match id {
                MENU_ID_OPEN => {
                    let _ = self.tx.unbounded_send(TrayAction::Open { token: None });
                }
                MENU_ID_QUIT => {
                    let _ = self.tx.unbounded_send(TrayAction::Quit);
                }
                _ => {}
            }
        }

        fn about_to_show(&self, _id: i32) -> bool {
            false
        }
    }

    fn load_icon_pixmap() -> Vec<(i32, i32, Vec<u8>)> {
        static PNG: &[u8] = include_bytes!("../../../assets/linux/icons/hicolor/64x64/apps/decibell.png");
        let Ok(img) = image::load_from_memory_with_format(PNG, image::ImageFormat::Png) else {
            return Vec::new();
        };
        let rgba = img.into_rgba8();
        let (w, h) = rgba.dimensions();
        // StatusNotifierItem expects network byte order (big-endian) ARGB32.
        let mut argb = Vec::with_capacity((w * h * 4) as usize);
        for pixel in rgba.pixels() {
            let [r, g, b, a] = pixel.0;
            argb.extend_from_slice(&[a, r, g, b]);
        }
        vec![(w as i32, h as i32, argb)]
    }

    async fn connect_and_register(tx: &UnboundedSender<TrayAction>, host_available: &AtomicBool) -> Option<zbus::Connection> {
        let item = StatusNotifierItem {
            tx: tx.clone(),
            pending_token: Arc::new(Mutex::new(None)),
            pixmap: load_icon_pixmap(),
        };
        let menu = DbusMenu { tx: tx.clone() };
        let conn = zbus::connection::Builder::session()
            .ok()?
            .serve_at(ITEM_PATH, item)
            .ok()?
            .serve_at(MENU_PATH, menu)
            .ok()?
            .build()
            .await
            .ok()?;

        let registered = register_with_watcher(&conn).await;
        host_available.store(registered, Ordering::Release);
        Some(conn)
    }

    async fn register_with_watcher(conn: &zbus::Connection) -> bool {
        let Some(unique) = conn.unique_name().map(|n| n.as_str().to_owned()) else {
            return false;
        };
        if conn
            .call_method(Some(WATCHER_DEST), WATCHER_PATH, Some(WATCHER_IFACE), "RegisterStatusNotifierItem", &(unique,))
            .await
            .is_err()
        {
            return false;
        }
        // Confirm at least one StatusNotifierHost (panel/tray) is actually displaying items.
        match conn
            .call_method(
                Some(WATCHER_DEST),
                WATCHER_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(WATCHER_IFACE, "IsStatusNotifierHostRegistered"),
            )
            .await
        {
            Ok(reply) => reply
                .body()
                .deserialize::<OwnedValue>()
                .ok()
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(true),
            Err(_) => true,
        }
    }

    pub(super) async fn run(
        mut cmd_rx: UnboundedReceiver<LinuxTrayCmd>,
        tx: UnboundedSender<TrayAction>,
        host_available: Arc<AtomicBool>,
    ) {
        let mut connection: Option<zbus::Connection> = None;
        while let Some(cmd) = cmd_rx.next().await {
            match cmd {
                LinuxTrayCmd::SetVisible(true) => {
                    if connection.is_none() {
                        connection = connect_and_register(&tx, &host_available).await;
                    }
                }
                LinuxTrayCmd::SetVisible(false) => {
                    host_available.store(false, Ordering::Release);
                    connection = None;
                }
                LinuxTrayCmd::Shutdown => {
                    host_available.store(false, Ordering::Release);
                    drop(connection);
                    break;
                }
            }
        }
    }
}

// ── macOS NSStatusBar backend ──────────────────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
#[derive(Clone)]
struct Backend {
    state: Rc<std::cell::RefCell<macos_tray::MacTrayState>>,
}

#[cfg(target_os = "macos")]
impl Backend {
    fn start(tx: futures::channel::mpsc::UnboundedSender<TrayAction>, _cx: &mut App) -> Self {
        Self {
            state: Rc::new(std::cell::RefCell::new(macos_tray::MacTrayState::new(tx))),
        }
    }

    fn set_visible(&self, visible: bool) {
        self.state.borrow_mut().set_visible(visible);
    }

    fn is_available(&self) -> bool {
        true
    }

    fn shutdown(&self) {
        self.state.borrow_mut().set_visible(false);
    }
}

#[cfg(target_os = "macos")]
mod macos_tray {
    use futures::channel::mpsc::UnboundedSender;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSImage, NSMenu, NSMenuItem, NSSquareStatusItemLength, NSStatusBar, NSStatusItem,
    };
    use objc2_foundation::{NSData, NSObject, NSObjectProtocol, NSSize, ns_string};

    use super::TrayAction;

    static ICON_PNG: &[u8] =
        include_bytes!("../../../assets/linux/icons/hicolor/64x64/apps/decibell.png");

    struct TargetIvars {
        tx: UnboundedSender<TrayAction>,
    }

    define_class!(
        // SAFETY: `NSObject` has no subclassing requirements and `TrayMenuTarget`
        // does not implement `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = TargetIvars]
        struct TrayMenuTarget;

        unsafe impl NSObjectProtocol for TrayMenuTarget {}

        impl TrayMenuTarget {
            #[unsafe(method(openDecibell:))]
            fn open_decibell(&self, _sender: Option<&AnyObject>) {
                let _ = self.ivars().tx.unbounded_send(TrayAction::Open { token: None });
            }

            #[unsafe(method(quitDecibell:))]
            fn quit_decibell(&self, _sender: Option<&AnyObject>) {
                let _ = self.ivars().tx.unbounded_send(TrayAction::Quit);
            }
        }
    );

    impl TrayMenuTarget {
        fn new(tx: UnboundedSender<TrayAction>, mtm: MainThreadMarker) -> Retained<Self> {
            let this = mtm.alloc::<Self>().set_ivars(TargetIvars { tx });
            // SAFETY: `NSObject`'s `init` is its designated initializer.
            unsafe { msg_send![super(this), init] }
        }
    }

    pub(super) struct MacTrayState {
        tx: UnboundedSender<TrayAction>,
        status_item: Option<Retained<NSStatusItem>>,
        // Retained while the menu items hold weak target references to it.
        target: Option<Retained<TrayMenuTarget>>,
    }

    impl MacTrayState {
        pub(super) fn new(tx: UnboundedSender<TrayAction>) -> Self {
            Self {
                tx,
                status_item: None,
                target: None,
            }
        }

        pub(super) fn set_visible(&mut self, visible: bool) {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            if !visible {
                if let Some(item) = self.status_item.take() {
                    item.setMenu(None);
                    NSStatusBar::systemStatusBar().removeStatusItem(&item);
                }
                self.target = None;
                return;
            }
            if self.status_item.is_some() {
                return;
            }

            let target = TrayMenuTarget::new(self.tx.clone(), mtm);
            let menu = NSMenu::initWithTitle(mtm.alloc(), ns_string!("Decibell"));

            // SAFETY: `openDecibell:` is implemented on `TrayMenuTarget`, which stays retained in
            // `self.target` until after `item.setMenu(None)` and `removeStatusItem`.
            let open_item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    ns_string!("Open Decibell"),
                    Some(sel!(openDecibell:)),
                    ns_string!(""),
                )
            };
            unsafe { open_item.setTarget(Some(&target)) };
            menu.addItem(&open_item);

            // SAFETY: `quitDecibell:` is implemented on `TrayMenuTarget`, kept alive in `self.target`.
            let quit_item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    ns_string!("Quit Decibell"),
                    Some(sel!(quitDecibell:)),
                    ns_string!(""),
                )
            };
            unsafe { quit_item.setTarget(Some(&target)) };
            menu.addItem(&quit_item);

            let status_bar = NSStatusBar::systemStatusBar();
            let item = status_bar.statusItemWithLength(NSSquareStatusItemLength);
            if let Some(button) = item.button(mtm) {
                let data = NSData::with_bytes(ICON_PNG);
                if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
                    image.setSize(NSSize::new(18.0, 18.0));
                    image.setTemplate(false);
                    button.setImage(Some(&image));
                }
                button.setToolTip(Some(ns_string!("Decibell")));
            }
            item.setMenu(Some(&menu));

            self.target = Some(target);
            self.status_item = Some(item);
        }
    }

    impl Drop for MacTrayState {
        fn drop(&mut self) {
            self.set_visible(false);
        }
    }
}

// ── Fallback backend (other platforms) ─────────────────────────────────────────────────────────

#[cfg(not(any(windows, target_os = "linux", target_os = "freebsd", target_os = "macos")))]
#[derive(Clone)]
struct Backend;

#[cfg(not(any(windows, target_os = "linux", target_os = "freebsd", target_os = "macos")))]
impl Backend {
    fn start(_tx: futures::channel::mpsc::UnboundedSender<TrayAction>, _cx: &mut App) -> Self {
        Self
    }

    fn set_visible(&self, _visible: bool) {}

    fn is_available(&self) -> bool {
        false
    }

    fn shutdown(&self) {}
}
