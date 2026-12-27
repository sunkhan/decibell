use decibell_ui::{ActiveTheme as _, FontRole, TitleBar, ToastStack, focus_navigation, window_frame};
use gpui::{
    AnyView, Context, FocusHandle, IntoElement, Render, SharedString, StyleRefinement, Subscription, Window, div, prelude::*,
    px,
};

/// The root view of a window: the window frame, the title bar (with the Transfers button in its
/// actions slot once the app enabled it), one content view under it (the shell, or a registered
/// screen) and the toast stack.
///
/// The content is drawn as a cached view: a frame caused by the title bar (a hovered button)
/// replays the content's last paint instead of rendering it again. The root reads the
/// navigation and the community list for the titles, so a change there redraws it (cheap: the
/// panes below are cached).
///
/// It also feeds the window's keys to the focused hotkey fallback while the listener asks for it
/// ([`crate::hotkeys`], capture phase) and hands printable keys that no text field took to the
/// composer on screen ("type anywhere", bubble phase: `decibell_composer::type_to_focus`; a key
/// the fallback takes is the hotkey's and isn't typed). For that it holds the focus whenever
/// nothing else in the window does (the renderer's `document.body`): GPUI dispatches keys along
/// the focused element's path, and with nothing focused only to the window's root node, above
/// every listener.
pub struct Root {
    content: AnyView,
    /// The OS window title last set (`useWindowTitle`).
    os_title: SharedString,
    focus: FocusHandle,
    _subscriptions: [Subscription; 2],
    /// Drawn over everything, uncached (the platform's quit question: `decibell_platform`).
    overlay: Option<AnyView>,
}

impl Root {
    pub fn new(content: AnyView, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        // Unless the content focused something of its own while it was built (a test window's
        // field), the root starts with the focus; and takes it if that isn't drawn by then.
        match window.focused(cx) {
            None => focus.focus(window, cx),
            Some(handle) => refocus_if_undrawn(&focus, handle, window),
        }
        let subscriptions = [
            // A focused element went away (a pane, a closed dialog that had nothing to give the
            // focus back to): the root takes it again. Not from a handle focused meanwhile that
            // the frame didn't draw yet (the inline editor focuses itself as it is built): only if
            // it still isn't drawn after the next frame.
            cx.on_focus_lost(window, |this: &mut Root, window, cx| match window.focused(cx) {
                None => take_focus(&this.focus, window, cx),
                Some(handle) => refocus_if_undrawn(&this.focus, handle, window),
            }),
            crate::hotkeys::release_on_blur(window, cx),
        ];
        Self { content, os_title: SharedString::default(), focus, _subscriptions: subscriptions, overlay: None }
    }

    pub fn set_overlay(&mut self, overlay: AnyView, cx: &mut Context<Self>) {
        self.overlay = Some(overlay);
        cx.notify();
    }
}

/// The focus dropped (nothing has it, or what had it is gone): to the modal opened last while one is
/// up (its layer keeps the dialog's Esc, Enter and Tab: the root is outside it), else the root.
fn take_focus(root: &FocusHandle, window: &mut Window, cx: &mut gpui::App) {
    match decibell_ui::topmost_modal(cx) {
        Some(modal) => modal.focus(window, cx),
        None => root.focus(window, cx),
    }
}

/// After the next frame: the root takes the focus if `handle` still has it and still isn't in the
/// frame (it lives on, out of the tree: a closed dialog's field whose view is kept). Keys would
/// otherwise reach no listener (with the focus on nothing drawn GPUI dispatches only to the
/// window's root node), and a later blur would raise no focus-lost to give it back.
/// (`FocusHandle::contains_focused` can't tell: a handle always "contains" itself.)
fn refocus_if_undrawn(root: &FocusHandle, handle: FocusHandle, window: &mut Window) {
    let root = root.clone();
    // Next-frame callbacks run before that frame draws: the check waits for one more, so the
    // frame it reads is the one drawn after the focus moved.
    window.on_next_frame(move |window, _| {
        window.on_next_frame(move |window, cx| {
            if window.focused(cx).is_none_or(|f| f == handle && f != root && !root.contains(&f, window)) {
                take_focus(&root, window, cx);
                give_back_if_drawn_next(&root, handle, window, cx);
            }
        });
    });
}

/// The check above reads the last frame drawn, which can be a change behind: a view that took its
/// focused field out of the tree and put it back before the check, with the frame that draws it
/// still to come (the Members tab's nickname editor closed on its echo and opened again at once;
/// focusing the handle that still had the focus moved nothing, so nothing told the root). Then the
/// field had lost the focus to the root (or the dialog) while it was on screen again, and the keys
/// typed into it went nowhere (audit 2, L-1). So: if the next frame draws the handle, and nothing
/// moved the focus meanwhile, the handle gets it back. A handle that stays out of the tree (a
/// closed dialog's field whose view is kept) is left as it is.
fn give_back_if_drawn_next(root: &FocusHandle, handle: FocusHandle, window: &mut Window, cx: &mut gpui::App) {
    let Some(given) = window.focused(cx) else { return };
    let root = root.clone();
    window.on_next_frame(move |window, cx| {
        if window.focused(cx).as_ref() == Some(&given) && root.contains(&handle, window) {
            GIVEN_BACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            handle.focus(window, cx);
        }
    });
}

/// Times a handle got the focus back from the root ([`give_back_if_drawn_next`]; the self-tests).
pub static GIVEN_BACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !cx.has_global::<decibell_ui::FirstFrameTheme>() {
            let id = cx.theme().id;
            cx.set_global(decibell_ui::FirstFrameTheme(id));
        }
        let os_title = decibell_shell::window_title(cx);
        if os_title != self.os_title {
            window.set_window_title(&os_title);
            self.os_title = os_title;
        }
        let title = decibell_shell::titlebar_title(cx);
        // The title bar's actions: the Update button (when an update is ready/available)
        // immediately beside the Transfers (Downloads) button.
        let update_btn = crate::updater::title_bar_button(cx);
        let transfers_btn = decibell_chat_content::transfers::title_bar_button(cx);
        let actions = (update_btn.is_some() || transfers_btn.is_some()).then(|| {
            div()
                .h_full()
                .flex()
                .items_center()
                .children(update_btn)
                .children(transfers_btn)
        });
        let theme = cx.theme();
        let content = crate::hotkeys::focused_fallback(focus_navigation(div()))
            // "Type anywhere to compose", in the bubble phase: after every element on the focused
            // path (the renderer's `keydown` on `window`), after the fallback's capture listener.
            .on_key_down(|event, window, cx| {
                // Ctrl+C (Cmd+C) copies a label's selection (`select-text`) when no field took
                // the key first: what Chromium does with a document selection.
                let m = event.keystroke.modifiers;
                if event.keystroke.key == "c"
                    && (if cfg!(target_os = "macos") { m.platform } else { m.control })
                    && !m.alt
                    && !m.shift
                    && !decibell_text::input::text_field_focused(window)
                    && decibell_text::copy_label_selection(cx)
                {
                    cx.stop_propagation();
                    return;
                }
                // Escape for the DM call's stage and the incoming-call card, and for the voice
                // view's focused stream (their listeners on `window` in the renderer).
                if event.keystroke.key == "escape" && (decibell_voice::calls::escape(cx) || decibell_voice::focus::escape(cx)) {
                    cx.stop_propagation();
                    return;
                }
                // Live Stream Rewind shortcuts (← / → ±5 s, Space pause/resume, End jump to Live)
                // when a rewindable stream is focused and no text input/modal/popover took the key.
                if decibell_voice::focus::handle_window_key(event, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                if decibell_composer::type_to_focus(event, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                // Discord-style read shortcuts (only when no modal, popover, or text field took Escape):
                // Escape marks the active channel/thread/DM as read; Shift+Escape marks the active server as read.
                if event.keystroke.key == "escape"
                    && !m.control
                    && !m.alt
                    && !m.platform
                    && !decibell_text::input::text_field_focused(window)
                    && decibell_ui::topmost_modal(cx).is_none()
                    && !decibell_ui::any_popover_open()
                {
                    if let Some(model) = cx.try_global::<decibell_model::Model>().cloned() {
                        let overlays = model.overlays.read(cx);
                        let overlay_open = overlays.active_modal.is_some()
                            || overlays.profile_popup.is_some()
                            || overlays.context_menu.is_some();
                        if !overlay_open {
                            let nav = model.nav.read(cx);
                            if m.shift {
                                if let Some(server) = nav.active_server {
                                    decibell_model::actions::notifications::mark_server_read(server, cx);
                                    cx.stop_propagation();
                                }
                            } else {
                                match nav.active_view {
                                    decibell_model::stores::navigation::ActiveView::Server => {
                                        if let Some((server, channel)) = nav.active_stream_key() {
                                            decibell_model::actions::notifications::mark_channel_read(
                                                server,
                                                channel.clone(),
                                                0,
                                                false,
                                                cx,
                                            );
                                            cx.stop_propagation();
                                        }
                                    }
                                    decibell_model::stores::navigation::ActiveView::Dm => {
                                        if let Some(peer) = model.dm.list.read(cx).active_peer {
                                            decibell_model::actions::notifications::mark_dm_read_now(peer, cx);
                                            cx.stop_propagation();
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            })
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            // What text inherits unless a Label says otherwise (globals.css `body`).
            .font_family(theme.font(FontRole::Sans))
            .text_size(px(theme.scaled.text_body))
            .text_color(theme.color_text_primary)
            .child(match actions {
                Some(actions) => TitleBar::new(title).actions(actions),
                None => TitleBar::new(title),
            })
            .child(
                div().flex_1().min_h_0().child(
                    self.content
                        .clone()
                        .cached(StyleRefinement::default().size_full()),
                ),
            )
            .child(ToastStack::new())
            .children(self.overlay.clone());
        window_frame(content, window, cx)
    }
}
