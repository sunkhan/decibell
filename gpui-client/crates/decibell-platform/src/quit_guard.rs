//! Closing the window while files upload (`window.ts`' `confirmLosingUploads`, `index.ts`'
//! `before-quit`): an upload in flight would be lost with the message it belongs to, so closing asks
//! first, once per close ("Keep uploading" / "Quit anyway"); downloads need no question, they are
//! saved as paused and resume at the next start (`pauseAllForQuit`).
//!
//! The question is the kit's `ConfirmModal` in the window (Electron's was the OS's message box;
//! GPUI has none on Linux). It answers every way of closing: the title bar's close button
//! (`decibell_ui::CloseHandler`) and the desktop's (`Window::on_window_should_close`: Alt+F4, the
//! taskbar's Close) and the app quitting itself to restart for an update ([`QuitGuard::quit_app`]:
//! electron-updater's `quitAndInstall` passes `before-quit`, which asks). Quitting from code (the
//! development control pipe) does not ask.

use decibell_model::Model;
use decibell_ui::{CloseHandler, ConfirmModal, ConfirmTone};
use gpui::{AnyWindowHandle, App, AppContext as _, ClickEvent, Context, Entity, IntoElement, Render, SharedString, Subscription, Window};

/// What a quit asked for through [`QuitGuard::quit_app`] runs once it may go ahead.
type PendingQuit = Box<dyn FnOnce(&mut App)>;

pub struct QuitGuard {
    window: AnyWindowHandle,
    /// The question is showing.
    open: bool,
    /// "Quit anyway" was chosen; reset when nothing uploads any more.
    confirmed: bool,
    /// Uploads that a close would lose, when the question opened.
    uploads: usize,
    /// The question was asked for [`QuitGuard::quit_app`]: what to do once "Quit anyway" is chosen
    /// ("Keep uploading" drops it).
    pending_quit: Option<PendingQuit>,
    _subscriptions: Vec<Subscription>,
}

impl QuitGuard {
    /// True when the window may close now; otherwise the question opens.
    pub fn allow_close(&mut self, cx: &mut Context<Self>) -> bool {
        let uploads = uploads_in_flight(cx);
        if uploads == 0 || self.confirmed {
            return true;
        }
        self.uploads = uploads;
        if !self.open {
            self.open = true;
            crate::marker(format_args!("quit-guard asks ({uploads} uploading)"));
            // If the window was hidden in the system tray (e.g. "Quit Decibell" from the tray
            // menu), bring it back so the user can see and answer the confirmation dialog.
            match crate::tray(cx) {
                Some(t) if t.is_hidden() => t.restore(None, cx),
                _ => {}
            }
            cx.notify();
        }
        false
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Quits the app (Restart to update), asking first while files upload, as `before-quit` does:
    /// `then` runs just before the quit, at once when nothing would be lost, else once "Quit anyway"
    /// is chosen; "Keep uploading" drops it and nothing quits.
    pub fn quit_app(&mut self, then: impl FnOnce(&mut App) + 'static, cx: &mut Context<Self>) {
        if self.allow_close(cx) {
            then(cx);
            cx.quit();
        } else {
            self.pending_quit = Some(Box::new(then));
        }
    }

    pub(crate) fn keep_uploading(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        if self.pending_quit.take().is_some() {
            crate::marker(format_args!("quit-guard: the restart was called off"));
        }
        cx.notify();
    }

    fn quit_anyway(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open = false;
        self.confirmed = true;
        cx.notify();
        if let Some(then) = self.pending_quit.take() {
            then(cx);
            cx.quit();
            return;
        }
        if window.window_handle() == self.window {
            window.remove_window();
        }
    }
}

fn uploads_in_flight(cx: &App) -> usize {
    cx.try_global::<Model>().map_or(0, |m| m.live.transfers.read(cx).uploads_in_flight())
}

/// Installs the guard on the main window; draw the returned view over the window's content.
pub fn install(window: AnyWindowHandle, tray: Option<crate::tray::Tray>, cx: &mut App) -> Entity<QuitGuard> {
    let guard = cx.new(|cx: &mut Context<QuitGuard>| {
        let mut subscriptions = Vec::new();
        if let Some(model) = cx.try_global::<Model>().cloned() {
            subscriptions.push(cx.observe(&model.live.transfers, |this: &mut QuitGuard, transfers, cx| {
                if this.confirmed && transfers.read(cx).uploads_in_flight() == 0 {
                    this.confirmed = false;
                }
            }));
            // Running downloads are saved as paused before anything else at quit can stall.
            subscriptions.push(cx.on_app_quit(move |_, cx| {
                if let Some(control) = model.live.transfers.read(cx).control() {
                    control.pause_all_for_quit();
                    crate::marker(format_args!("quit: downloads paused"));
                }
                async {}
            }));
        }
        QuitGuard { window, open: false, confirmed: false, uploads: 0, pending_quit: None, _subscriptions: subscriptions }
    });
    let for_button = guard.clone();
    #[cfg(target_os = "macos")]
    let tray_for_close = tray.clone();
    cx.set_global(CloseHandler(std::rc::Rc::new(move |window, cx| {
        if let Some(tray) = &tray
            && tray.minimize_on_close(window, cx)
        {
            return;
        }
        if for_button.update(cx, |g, cx| g.allow_close(cx)) {
            window.remove_window();
        }
    })));
    let for_desktop = guard.clone();
    let _ = window.update(cx, |_, window, cx| {
        window.on_window_should_close(cx, move |window, cx| {
            // On macOS, the native red traffic-light close button invokes `windowShouldClose:`
            // directly instead of `CloseHandler`, so intercept minimize-to-tray here before AppKit
            // destroys the main `NSWindow` (while `Cmd+Q` and tray "Quit" still call `quit_app`).
            #[cfg(target_os = "macos")]
            if let Some(tray) = &tray_for_close
                && tray.minimize_on_close(window, cx)
            {
                return false;
            }
            let _ = window;
            for_desktop.update(cx, |g, cx| g.allow_close(cx))
        });
    });
    guard
}

impl Render for QuitGuard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title: SharedString = if self.uploads <= 1 {
            "A file is still uploading".into()
        } else {
            format!("{} files are still uploading", self.uploads).into()
        };
        ConfirmModal::new("quit-guard", self.open, title, "Quit anyway")
            .message("Quitting now cancels the upload, and the message it belongs to won't be sent.")
            .tone(ConfirmTone::Danger)
            .cancel_label("Keep uploading")
            .default_cancel()
            .on_confirm(cx.listener(|this, _: &ClickEvent, window, cx| this.quit_anyway(window, cx)))
            .on_cancel(cx.listener(|this, _: &ClickEvent, _, cx| this.keep_uploading(cx)))
    }
}
