//! Sleep and screen lock make us Away at once (`electron/main/idle.ts`: `powerMonitor`'s `suspend`
//! / `resume` and `lock-screen` / `unlock-screen` → the renderer's `useAutoAway`), through the
//! model's `AutoAway::set_locked` (which the model leaves to the app).
//!
//! - Sleep / wake: GPUI's `on_system_sleep` / `on_system_wake` (logind's `PrepareForSleep` on
//!   Linux, `WM_POWERBROADCAST` on Windows), subscriptions GPUI already holds.
//! - Screen lock (Linux): the session bus's `ActiveChanged(bool)` of `org.freedesktop.ScreenSaver`
//!   (KDE, and the freedesktop name other desktops implement) and `org.gnome.ScreenSaver`. One
//!   match rule on one connection, read by a task that waits on the socket: nothing runs until the
//!   screen locks or unlocks. Windows: `WM_WTSSESSION_CHANGE` (`WTSRegisterSessionNotification`)
//!   to a message-only window on a thread that sleeps in `GetMessageW` (`win32::watch_session_lock`).
//!   macOS: `NSDistributedNotificationCenter` observing `com.apple.screenIsLocked` and
//!   `com.apple.screenIsUnlocked` (zero polling).

use decibell_model::Model;
use gpui::{App, Subscription};

pub(crate) fn install(cx: &mut App) -> Vec<Subscription> {
    let Some(model) = cx.try_global::<Model>().cloned() else { return Vec::new() };
    let away = model.live.presence.auto_away.clone();
    let sleeping = {
        let away = away.clone();
        cx.on_system_sleep(move |cx| {
            crate::marker(format_args!("session sleep"));
            away.update(cx, |a, cx| a.set_locked(true, cx));
        })
    };
    let waking = {
        let away = away.clone();
        cx.on_system_wake(move |cx| {
            crate::marker(format_args!("session wake"));
            away.update(cx, |a, cx| a.set_locked(false, cx));
        })
    };
    let mut subs = vec![sleeping, waking];
    #[cfg(any(target_os = "linux", target_os = "freebsd", windows, target_os = "macos"))]
    subs.extend(watch_screen_lock(away, cx));
    subs
}

/// Lock / unlock from wherever the platform reports them, applied on the UI thread (one wake per
/// change; nothing runs between).
#[cfg(any(target_os = "linux", target_os = "freebsd", windows, target_os = "macos"))]
fn watch_screen_lock(
    away: gpui::Entity<decibell_model::live::presence::auto_away::AutoAway>,
    cx: &mut App,
) -> Option<Subscription> {
    use futures::StreamExt as _;
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<bool>();
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    gpui::AppContext::background_spawn(cx, async move {
        if let Err(e) = screen_lock_signals(tx).await {
            log::debug!("[session] no screen-lock signals: {e}");
        }
    })
    .detach();
    #[cfg(windows)]
    crate::win32::watch_session_lock(tx);
    #[cfg(target_os = "macos")]
    let sub = macos_screen_lock::watch(tx, cx);
    #[cfg(not(target_os = "macos"))]
    let sub = None;
    cx.spawn(async move |cx| {
        while let Some(locked) = rx.next().await {
            crate::marker(format_args!("session {}", if locked { "locked" } else { "unlocked" }));
            cx.update(|cx| away.update(cx, |a, cx| a.set_locked(locked, cx)));
        }
    })
    .detach();
    sub
}

#[cfg(target_os = "macos")]
mod macos_screen_lock {
    use std::cell::RefCell;
    use std::rc::Rc;

    use futures::channel::mpsc::UnboundedSender;
    use gpui::{App, Subscription};
    use objc2::rc::Retained;
    use objc2::{AnyThread, DefinedClass, define_class, msg_send, sel};
    use objc2_foundation::{
        NSDistributedNotificationCenter, NSNotification, NSObject, NSObjectProtocol, ns_string,
    };

    struct ObserverIvars {
        tx: UnboundedSender<bool>,
    }

    define_class!(
        // SAFETY: `NSObject` has no subclassing requirements and `ScreenLockObserver`
        // does not implement `Drop`.
        #[unsafe(super(NSObject))]
        #[ivars = ObserverIvars]
        struct ScreenLockObserver;

        unsafe impl NSObjectProtocol for ScreenLockObserver {}

        impl ScreenLockObserver {
            #[unsafe(method(screenIsLocked:))]
            fn screen_is_locked(&self, _note: &NSNotification) {
                let _ = self.ivars().tx.unbounded_send(true);
            }

            #[unsafe(method(screenIsUnlocked:))]
            fn screen_is_unlocked(&self, _note: &NSNotification) {
                let _ = self.ivars().tx.unbounded_send(false);
            }
        }
    );

    impl ScreenLockObserver {
        fn new(tx: UnboundedSender<bool>) -> Retained<Self> {
            let this = Self::alloc().set_ivars(ObserverIvars { tx });
            // SAFETY: `NSObject`'s `init` is its designated initializer.
            unsafe { msg_send![super(this), init] }
        }
    }

    struct ObserverGuard {
        observer: Retained<ScreenLockObserver>,
    }

    impl Drop for ObserverGuard {
        fn drop(&mut self) {
            let center = NSDistributedNotificationCenter::defaultCenter();
            // SAFETY: `self.observer` was registered on `center` below and is still valid.
            unsafe { center.removeObserver(&self.observer) };
        }
    }

    pub(super) fn watch(tx: UnboundedSender<bool>, cx: &mut App) -> Option<Subscription> {
        let observer = ScreenLockObserver::new(tx);
        let center = NSDistributedNotificationCenter::defaultCenter();
        // SAFETY: `observer` implements both selectors and stays alive inside `ObserverGuard`
        // until removed in `ObserverGuard::drop`.
        unsafe {
            center.addObserver_selector_name_object(
                &observer,
                sel!(screenIsLocked:),
                Some(ns_string!("com.apple.screenIsLocked")),
                None,
            );
            center.addObserver_selector_name_object(
                &observer,
                sel!(screenIsUnlocked:),
                Some(ns_string!("com.apple.screenIsUnlocked")),
                None,
            );
        }
        let guard = Rc::new(RefCell::new(Some(ObserverGuard { observer })));
        Some(cx.on_app_quit(move |_| {
            guard.borrow_mut().take();
            async {}
        }))
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
async fn screen_lock_signals(tx: futures::channel::mpsc::UnboundedSender<bool>) -> zbus::Result<()> {
    use futures::StreamExt as _;
    let connection = zbus::Connection::session().await?;
    let rule = |interface: &'static str| {
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(interface)
            .and_then(|b| b.member("ActiveChanged"))
            .map(|b| b.build())
    };
    let freedesktop = zbus::MessageStream::for_match_rule(rule("org.freedesktop.ScreenSaver")?, &connection, None).await?;
    let gnome = zbus::MessageStream::for_match_rule(rule("org.gnome.ScreenSaver")?, &connection, None).await?;
    let mut signals = futures::stream::select(freedesktop, gnome);
    while let Some(message) = signals.next().await {
        let Ok(message) = message else { continue };
        if let Ok(active) = message.body().deserialize::<bool>()
            && tx.unbounded_send(active).is_err()
        {
            break;
        }
    }
    Ok(())
}
