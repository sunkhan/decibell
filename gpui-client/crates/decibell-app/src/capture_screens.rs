//! Screens that combine other crates' screens, for the capture set (`docs/captures.md`): a toast of
//! each severity over the main view and over a dialog. Toasts are the kit's (`decibell_ui::toast`),
//! drawn by the root view above every layer, so these screens live here, where the root and every
//! feature's screens meet.

use std::time::Duration;

use decibell_harness::Screen;
use decibell_ui::{Toast, Toasts};
use gpui::{AnyView, App, Window};

/// One toast of each severity, as the app words them, held for an hour so a capture or a look at
/// `decibell --screen` finds them all still up. Pushed in the order the stack shows them.
fn push_one_of_each(cx: &mut App) {
    let hour = Duration::from_secs(3600);
    Toasts::push(
        cx,
        Toast::error("Couldn't send the message").body("The server refused it: you are sending messages too quickly.").duration(hour),
    );
    Toasts::push(
        cx,
        Toast::warning("New sign-in to your account")
            .body("Linux · 127.0.0.1. If this wasn't you, sign that device out and change your password.")
            .action("Review devices", |_, _| {})
            .duration(hour),
    );
    Toasts::push(cx, Toast::info("A new version is ready").body("Decibell 0.9.5 is downloaded.").action("Restart", |_, _| {}).duration(hour));
    Toasts::push(cx, Toast::success("Encryption unlocked").duration(hour));
}

fn over(name: &str, window: &mut Window, cx: &mut App) -> AnyView {
    let screen = crate::registry::screen(name).unwrap_or_else(|error| panic!("{error:#}"));
    let view = (screen.build)(window, cx);
    push_one_of_each(cx);
    view
}

pub fn screens() -> Vec<Screen> {
    vec![
        Screen {
            name: "toasts-main",
            about: "A toast of each severity (error, warning, info, success) over Daily Gaming #general",
            build: |window, cx| over("main-server", window, cx),
        },
        Screen {
            name: "toasts-dialog",
            about: "A toast of each severity over the Go Live dialog (where toasts sit: the owner's question, audit 2 D-21)",
            build: |window, cx| over("go-live", window, cx),
        },
    ]
}
