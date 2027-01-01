//! Native macOS menu bar, standard `Cmd` shortcuts, and Dock reopen handling.
//!
//! Editing shortcuts (`Cmd+C/X/V/A/Z/Shift+Z`) are handled directly by `decibell-text`'s
//! input keymap and `Root`'s document-copy listener, so we intentionally omit conflicting
//! `Edit` menu key equivalents that would divert `performKeyEquivalent:` away from GPUI views.

use decibell_model::Model;
use decibell_model::stores::overlays::modal;
use decibell_ui::request_window_close;
use gpui::{App, KeyBinding, Menu, MenuItem, SystemMenuType, actions};

actions!(
    decibell_macos,
    [
        Quit,
        Hide,
        HideOthers,
        ShowAll,
        OpenSettings,
        CloseWindow,
        Minimize,
        Zoom,
        ToggleFullscreen,
    ]
);

/// Registers standard macOS `Cmd` shortcuts, action handlers, and the native application menu bar.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullscreen, None),
    ]);

    cx.on_action(|_: &Quit, cx| {
        if let Some(guard) = decibell_platform::quit_guard(cx) {
            guard.update(cx, |g, cx| g.quit_app(|_| {}, cx));
        } else {
            cx.quit();
        }
    });
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &OpenSettings, cx| {
        if let Some(model) = cx.try_global::<Model>().cloned()
            && model.auth.read(cx).is_authenticated
        {
            model
                .overlays
                .update(cx, |overlays, cx| overlays.open_modal(modal::SETTINGS, cx));
        }
    });
    cx.on_action(|_: &CloseWindow, cx| {
        if let Some(handle) = cx.active_window() {
            let _ = handle.update(cx, |_, window, cx| request_window_close(window, cx));
        }
    });
    cx.on_action(|_: &Minimize, cx| {
        if let Some(handle) = cx.active_window() {
            let _ = handle.update(cx, |_, window, _| window.minimize_window());
        }
    });
    cx.on_action(|_: &Zoom, cx| {
        if let Some(handle) = cx.active_window() {
            let _ = handle.update(cx, |_, window, _| window.zoom_window());
        }
    });
    cx.on_action(|_: &ToggleFullscreen, cx| {
        if let Some(handle) = cx.active_window() {
            let _ = handle.update(cx, |_, window, _| window.toggle_fullscreen());
        }
    });

    cx.set_menus(vec![
        Menu {
            name: "Decibell".into(),
            items: vec![
                MenuItem::action("Settings…", OpenSettings),
                MenuItem::separator(),
                MenuItem::os_submenu("Services", SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action("Hide Decibell", Hide),
                MenuItem::action("Hide Others", HideOthers),
                MenuItem::action("Show All", ShowAll),
                MenuItem::separator(),
                MenuItem::action("Quit Decibell", Quit),
            ],
            disabled: false,
        },
        Menu {
            name: "View".into(),
            items: vec![MenuItem::action("Toggle Full Screen", ToggleFullscreen)],
            disabled: false,
        },
        Menu {
            name: "Window".into(),
            items: vec![
                MenuItem::action("Minimize", Minimize),
                MenuItem::action("Zoom", Zoom),
                MenuItem::separator(),
                MenuItem::action("Close Window", CloseWindow),
            ],
            disabled: false,
        },
    ]);
}

/// Clicking the Dock icon when no window is visible activates the app and surfaces the main window.
pub fn handle_reopen(cx: &mut App) {
    if let Some(tray) = decibell_platform::tray(cx) {
        tray.restore(None, cx);
        return;
    }
    cx.activate(true);
    if let Some(handle) = cx.windows().into_iter().next() {
        let _ = handle.update(cx, |_, window, _| window.activate_window());
    }
}
