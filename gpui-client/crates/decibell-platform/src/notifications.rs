//! Native OS desktop notification banners (Windows WinRT ToastNotification, Linux D-Bus
//! `org.freedesktop.Notifications`, and macOS `UNUserNotificationCenter` via GPUI).
//!
//! - Only shown when the main window is unfocused or minimized (and never under DND or during
//!   `--check` / self-test runs).
//! - Coalesces rapid notifications per channel/DM via `DesktopNotification::tag`.
//! - Clicking a banner restores/focuses the window and navigates directly to the channel, thread,
//!   or DM conversation.
//! - Uses `silent` OS toast audio / `suppress-sound` D-Bus hint so Decibell's own audio engine
//!   remains the single source of notification sounds.

use std::sync::atomic::{AtomicU64, Ordering};

use decibell_model::live::{DesktopNotification, NotificationNavTarget};
use decibell_model::stores::navigation::ActiveView;
use decibell_model::{Model, actions};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::{AnyWindowHandle, App, SharedString, Subscription};

/// Total desktop notifications delivered to the OS backend (diagnostic/test counter).
pub static SENT: AtomicU64 = AtomicU64::new(0);

/// Same AppUserModelID registered by the Windows installer's Start menu shortcut and set at boot.
#[cfg(windows)]
const APP_USER_MODEL_ID: &str = "com.decibell.native";

/// Subscribes to `model.live.desktop_notifications` and forwards banners to the OS backend.
pub(crate) fn install(window: AnyWindowHandle, cx: &mut App) -> Option<Subscription> {
    let model = cx.try_global::<Model>()?.clone();
    let (click_tx, mut click_rx) = mpsc::unbounded::<NotificationNavTarget>();

    // Receive banner click activations back on the GPUI UI thread (zero polling: awaits channel).
    cx.spawn(async move |cx| {
        while let Some(target) = click_rx.next().await {
            let _ = cx.update(|cx| {
                match crate::tray(cx) {
                    Some(t) => t.restore(None, cx),
                    None => crate::tray::restore_window(window, None, cx),
                }
                navigate_to(target, cx);
            });
        }
    })
    .detach();

    let backend = Backend::new(click_tx, cx);

    Some(cx.subscribe(&model.live.desktop_notifications, move |_, notif: &DesktopNotification, cx| {
        // Silence completely during self-tests / `--check` runs.
        if decibell_harness::probes::enabled() {
            return;
        }
        // Respect user setting and never show banners while Decibell is already focused.
        if let Some(m) = cx.try_global::<Model>() {
            if !m.settings.read(cx).get().desktop_notifications_enabled {
                return;
            }
            if m.live.overlay_commands.read(cx).is_suppressing_os_notifications() {
                return;
            }
        }
        let focused = window
            .update(cx, |_, window, _| window.is_window_active())
            .unwrap_or(false);
        if focused {
            return;
        }
        SENT.fetch_add(1, Ordering::Relaxed);
        crate::marker(format_args!("desktop notification tag={}", notif.tag));
        backend.show(notif.clone(), cx);
    }))
}

fn navigate_to(target: NotificationNavTarget, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else {
        return;
    };
    match target {
        NotificationNavTarget::Channel { server, channel } => {
            let parent_for_thread = model
                .community(server, cx)
                .and_then(|c| c.threads.read(cx).parent_channel_of(&channel).cloned());
            actions::servers::open_server(server, cx);
            if let Some(parent) = parent_for_thread {
                actions::threads::open_thread(server, parent, channel, cx);
            } else {
                model.nav.update(cx, |nav, cx| {
                    nav.set_active_channel(Some(channel), cx);
                    nav.set_active_view(ActiveView::Server, cx);
                });
            }
        }
        NotificationNavTarget::Dm { peer } => {
            let name = model.name_of(peer, &SharedString::default(), cx);
            actions::dm::open_dm(peer, name, cx);
        }
    }
}

/// Escapes special XML characters for Windows WinRT Toast XML payloads.
pub(crate) fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// Builds a stable <= 64-char ASCII tag for WinRT `ToastNotification::SetTag`.
pub(crate) fn winrt_tag(tag: &str) -> String {
    if tag.len() <= 64 && tag.is_ascii() {
        return tag.to_string();
    }
    // FNV-1a 64-bit hash to guarantee uniqueness within Windows' 64-char tag limit.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in tag.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("db-{hash:016x}")
}

/// Builds the Windows WinRT `ToastGeneric` XML template with silent OS audio.
pub(crate) fn build_toast_xml(title: &str, body: &str) -> String {
    format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual><audio silent=\"true\"/></toast>",
        escape_xml(title),
        escape_xml(body),
    )
}

// ── Windows WinRT ToastNotification backend ─────────────────────────────────

#[cfg(windows)]
struct Backend {
    /// Dedicated MTA worker thread channel; keeps out-of-process WinRT toast RPC off GPUI's STA
    /// UI thread so COM's modal loop can never re-enter `WM_PAINT` while `App` is borrowed.
    tx: Option<std::sync::mpsc::Sender<DesktopNotification>>,
}

#[cfg(windows)]
const MAX_ACTIVE_TOASTS: usize = 32;

/// Registers `HKCU\Software\Classes\AppUserModelId\com.decibell.native` with a display name and
/// icon PNG so Windows 10/11 renders toast banners even without a Start menu shortcut (e.g.
/// portable builds, dev builds, or before Start menu indexing catches up) and lists Decibell in
/// Windows Settings → System → Notifications.
#[cfg(windows)]
pub(crate) fn ensure_windows_aumid_registered() {
    static ICON_PNG: &[u8] = include_bytes!("../../../assets/linux/icons/hicolor/128x128/apps/decibell.png");

    let subkey = format!("Software\\Classes\\AppUserModelId\\{APP_USER_MODEL_ID}");
    if let Err(e) = crate::win32::set_hkcu_string(&subkey, "DisplayName", Some("Decibell")) {
        log::warn!("[notifications] failed to register AUMID DisplayName: {e}");
        return;
    }
    let _ = crate::win32::set_hkcu_string(&subkey, "IconBackgroundColor", Some("0"));
    let _ = crate::win32::set_hkcu_dword(&subkey, "ShowInSettings", 1);

    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        let dir = std::path::PathBuf::from(local).join("Decibell");
        let icon_path = dir.join("toast_icon.png");
        let needs_write = std::fs::read(&icon_path).ok().as_deref() != Some(ICON_PNG);
        if needs_write {
            if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&icon_path, ICON_PNG)) {
                log::warn!("[notifications] failed to write toast icon {}: {e}", icon_path.display());
            }
        }
        if icon_path.is_file() {
            let path_str = icon_path.to_string_lossy();
            let clean = path_str.strip_prefix(r"\\?\").unwrap_or(&path_str);
            let _ = crate::win32::set_hkcu_string(&subkey, "IconUri", Some(clean));
        }
    }
}

#[cfg(windows)]
impl Backend {
    fn new(click_tx: mpsc::UnboundedSender<NotificationNavTarget>, _cx: &mut App) -> Self {
        if decibell_harness::probes::enabled() {
            return Self { tx: None };
        }
        let (tx, rx) = std::sync::mpsc::channel::<DesktopNotification>();
        let spawned = std::thread::Builder::new().name("decibell-toasts".into()).spawn(move || {
            run_windows_toast_worker(rx, click_tx);
        });
        match spawned {
            Ok(_) => Self { tx: Some(tx) },
            Err(e) => {
                log::warn!("[notifications] couldn't start Windows toast worker thread: {e}");
                Self { tx: None }
            }
        }
    }

    fn show(&self, notif: DesktopNotification, _cx: &mut App) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(notif);
        }
    }
}

#[cfg(windows)]
fn run_windows_toast_worker(
    rx: std::sync::mpsc::Receiver<DesktopNotification>,
    click_tx: mpsc::UnboundedSender<NotificationNavTarget>,
) {
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{
        NotificationSetting, ToastDismissedEventArgs, ToastFailedEventArgs, ToastNotification,
        ToastNotificationManager, ToastNotifier,
    };
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows::core::{HSTRING, IInspectable};

    // SAFETY: initialise MTA COM for this dedicated worker thread (WinRT's native apartment).
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    ensure_windows_aumid_registered();

    // Retains live `ToastNotification` COM objects until they are activated, dismissed, or fail,
    // so their in-process `Activated` click handlers stay wired up while the banner is on screen.
    let active: std::sync::Arc<std::sync::Mutex<Vec<(u64, ToastNotification)>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut next_seq: u64 = 0;
    let mut cached_notifier: Option<ToastNotifier> = None;

    while let Ok(notif) = rx.recv() {
        let xml_str = build_toast_xml(&notif.title, &notif.body);
        let doc = match XmlDocument::new() {
            Ok(d) => d,
            Err(e) => {
                log::warn!("[notifications] XmlDocument::new: {e}");
                continue;
            }
        };
        if let Err(e) = doc.LoadXml(&HSTRING::from(xml_str)) {
            log::warn!("[notifications] XmlDocument::LoadXml: {e}");
            continue;
        }
        let toast = match ToastNotification::CreateToastNotification(&doc) {
            Ok(t) => t,
            Err(e) => {
                log::warn!("[notifications] CreateToastNotification: {e}");
                continue;
            }
        };
        let _ = toast.SetTag(&HSTRING::from(winrt_tag(&notif.tag)));
        let _ = toast.SetGroup(&HSTRING::from("decibell"));

        let seq = next_seq;
        next_seq = next_seq.wrapping_add(1);

        let tx = click_tx.clone();
        let target = notif.target;
        let active_on_click = active.clone();
        let activated_handler = TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, _| {
            let _ = tx.unbounded_send(target.clone());
            if let Ok(mut list) = active_on_click.lock() {
                list.retain(|(id, _)| *id != seq);
            }
            Ok(())
        });
        let _ = toast.Activated(&activated_handler);

        let active_on_dismiss = active.clone();
        let dismissed_handler = TypedEventHandler::<ToastNotification, ToastDismissedEventArgs>::new(move |_, _| {
            if let Ok(mut list) = active_on_dismiss.lock() {
                list.retain(|(id, _)| *id != seq);
            }
            Ok(())
        });
        let _ = toast.Dismissed(&dismissed_handler);

        let active_on_fail = active.clone();
        let failed_handler = TypedEventHandler::<ToastNotification, ToastFailedEventArgs>::new(move |_, args| {
            let code = args.as_ref().and_then(|a| a.ErrorCode().ok()).map(|h| h.0).unwrap_or(0);
            log::warn!("[notifications] Windows toast delivery failed: 0x{code:08x}");
            if let Ok(mut list) = active_on_fail.lock() {
                list.retain(|(id, _)| *id != seq);
            }
            Ok(())
        });
        let _ = toast.Failed(&failed_handler);

        if cached_notifier.is_none() {
            match ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_USER_MODEL_ID)) {
                Ok(n) => {
                    if let Ok(setting) = n.Setting()
                        && setting != NotificationSetting::Enabled
                    {
                        log::warn!("[notifications] Windows notifications blocked for {APP_USER_MODEL_ID}: {setting:?}");
                    }
                    cached_notifier = Some(n);
                }
                Err(e) => {
                    log::warn!("[notifications] CreateToastNotifierWithId({APP_USER_MODEL_ID}): {e}");
                    continue;
                }
            }
        }
        let Some(ref notifier) = cached_notifier else { continue };

        if let Ok(mut list) = active.lock() {
            if list.len() >= MAX_ACTIVE_TOASTS {
                let drop_count = list.len() + 1 - MAX_ACTIVE_TOASTS;
                list.drain(0..drop_count);
            }
            list.push((seq, toast.clone()));
        }

        if let Err(e) = notifier.Show(&toast) {
            log::warn!("[notifications] ToastNotifier::Show: {e}");
            cached_notifier = None;
            if let Ok(mut list) = active.lock() {
                list.retain(|(id, _)| *id != seq);
            }
        }
    }

    // Release COM/WinRT objects before uninitialising this thread's COM apartment.
    drop(cached_notifier);
    if let Ok(mut list) = active.lock() {
        list.clear();
    }
    if com_ok {
        // SAFETY: paired with the successful `CoInitializeEx` above on this thread.
        unsafe { CoUninitialize() };
    }
}

// ── Linux / FreeBSD D-Bus org.freedesktop.Notifications backend (zbus async-io) ──

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
struct Backend {
    tx: mpsc::UnboundedSender<DesktopNotification>,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
impl Backend {
    fn new(click_tx: mpsc::UnboundedSender<NotificationNavTarget>, _cx: &mut App) -> Self {
        let (tx, rx) = mpsc::unbounded::<DesktopNotification>();
        std::thread::Builder::new()
            .name("decibell-dbus-notify".into())
            .spawn(move || {
                futures::executor::block_on(run_dbus_loop(rx, click_tx));
            })
            .ok();
        Self { tx }
    }

    fn show(&self, notif: DesktopNotification, _cx: &mut App) {
        let _ = self.tx.unbounded_send(notif);
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
async fn run_dbus_loop(
    mut rx: mpsc::UnboundedReceiver<DesktopNotification>,
    click_tx: mpsc::UnboundedSender<NotificationNavTarget>,
) {
    use std::collections::HashMap;
    use futures::FutureExt as _;
    use zbus::zvariant::Value;

    let Ok(conn) = zbus::Connection::session().await else {
        log::debug!("[notifications] could not connect to D-Bus session bus");
        return;
    };
    let Ok(proxy) = zbus::Proxy::new(
        &conn,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
    .await
    else {
        return;
    };

    let mut tag_to_id: HashMap<String, u32> = HashMap::new();
    let mut id_to_target: HashMap<u32, NotificationNavTarget> = HashMap::new();

    let mut action_stream = proxy.receive_signal("ActionInvoked").await.ok();

    loop {
        if let Some(stream) = action_stream.as_mut() {
            futures::select! {
                maybe_notif = rx.next().fuse() => {
                    let Some(notif) = maybe_notif else { break };
                    send_dbus_notification(&proxy, notif, &mut tag_to_id, &mut id_to_target).await;
                }
                maybe_sig = stream.next().fuse() => {
                    if let Some(sig) = maybe_sig {
                        if let Ok((id, action)) = sig.body().deserialize::<(u32, String)>() {
                            if action == "default" {
                                if let Some(target) = id_to_target.get(&id).cloned() {
                                    let _ = click_tx.unbounded_send(target);
                                }
                            }
                        }
                    } else {
                        action_stream = None;
                    }
                }
            }
        } else {
            let Some(notif) = rx.next().await else { break };
            send_dbus_notification(&proxy, notif, &mut tag_to_id, &mut id_to_target).await;
        }
    }

    #[allow(clippy::extra_unused_type_parameters)]
    async fn send_dbus_notification(
        proxy: &zbus::Proxy<'_>,
        notif: DesktopNotification,
        tag_to_id: &mut HashMap<String, u32>,
        id_to_target: &mut HashMap<u32, NotificationNavTarget>,
    ) {
        let replaces_id = tag_to_id.get(notif.tag.as_ref()).copied().unwrap_or(0);
        let actions: Vec<&str> = vec!["default", "Open"];
        let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
        hints.insert("suppress-sound", Value::Bool(true));
        hints.insert("category", Value::Str("im.received".into()));
        let res: zbus::Result<u32> = proxy
            .call(
                "Notify",
                &(
                    "Decibell",
                    replaces_id,
                    "decibell",
                    notif.title.as_ref(),
                    notif.body.as_ref(),
                    actions,
                    hints,
                    -1i32,
                ),
            )
            .await;
        match res {
            Ok(id) if id > 0 => {
                tag_to_id.insert(notif.tag.to_string(), id);
                id_to_target.insert(id, notif.target);
                // Keep lookup maps bounded.
                if id_to_target.len() > 256 {
                    id_to_target.clear();
                    tag_to_id.clear();
                }
            }
            Ok(_) => {}
            Err(e) => log::debug!("[notifications] D-Bus Notify failed: {e}"),
        }
    }
}

// ── macOS UNUserNotificationCenter backend (via GPUI) ──────────────────────

#[cfg(target_os = "macos")]
const MAX_MACOS_TARGETS: usize = 256;

#[cfg(target_os = "macos")]
struct Backend {
    targets: std::rc::Rc<std::cell::RefCell<std::collections::HashMap<String, NotificationNavTarget>>>,
}

#[cfg(target_os = "macos")]
impl Backend {
    fn new(click_tx: mpsc::UnboundedSender<NotificationNavTarget>, cx: &mut App) -> Self {
        let targets: std::rc::Rc<
            std::cell::RefCell<std::collections::HashMap<String, NotificationNavTarget>>,
        > = std::rc::Rc::new(std::cell::RefCell::new(std::collections::HashMap::new()));
        if !decibell_harness::probes::enabled() {
            let targets_for_resp = targets.clone();
            // GPUI's macOS notification center guards unbundled bare binaries via
            // `NSBundle::mainBundle().bundleIdentifier().is_none()` and posts silently
            // (no `UNNotificationSound`), keeping Decibell's audio engine as the sole sound source.
            cx.on_system_notification_response(move |response, cx| {
                let tag = response.tag.to_string();
                let target = targets_for_resp.borrow_mut().remove(&tag);
                cx.dismiss_system_notification(&tag).detach();
                if let Some(target) = target {
                    let _ = click_tx.unbounded_send(target);
                }
            });
        }
        Self { targets }
    }

    fn show(&self, notif: DesktopNotification, cx: &mut App) {
        let tag = notif.tag.to_string();
        {
            let mut map = self.targets.borrow_mut();
            if map.len() >= MAX_MACOS_TARGETS && !map.contains_key(&tag) {
                map.clear();
            }
            map.insert(tag, notif.target);
        }
        cx.show_system_notification(gpui::SystemNotification {
            tag: notif.tag,
            title: notif.title,
            body: notif.body,
            actions: Vec::new(),
        });
    }
}

// ── Fallback (other targets) ────────────────────────────────────────────────

#[cfg(not(any(windows, target_os = "linux", target_os = "freebsd", target_os = "macos")))]
struct Backend;

#[cfg(not(any(windows, target_os = "linux", target_os = "freebsd", target_os = "macos")))]
impl Backend {
    fn new(_click_tx: mpsc::UnboundedSender<NotificationNavTarget>, _cx: &mut App) -> Self {
        Self
    }
    fn show(&self, _notif: DesktopNotification, _cx: &mut App) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escaping_and_toast_template() {
        let xml = build_toast_xml("Alice & <Bob>", "Check \"this\" & 'that'");
        assert!(xml.contains("Alice &amp; &lt;Bob&gt;"));
        assert!(xml.contains("Check &quot;this&quot; &amp; &apos;that&apos;"));
        assert!(xml.contains("<audio silent=\"true\"/>"));
    }

    #[test]
    fn winrt_tags_stay_within_64_ascii_chars() {
        assert_eq!(winrt_tag("dm:42"), "dm:42");
        let long = format!("ch:1:{}", "a".repeat(100));
        let hashed = winrt_tag(&long);
        assert!(hashed.len() <= 64 && hashed.is_ascii());
        assert_eq!(hashed, winrt_tag(&long));
    }
}
