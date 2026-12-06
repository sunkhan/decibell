//! Screens that combine other crates' screens, for the capture set (`docs/captures.md`): a toast of
//! each severity over the main view and over a dialog, and the new sign-in banner over the main
//! view. Toasts are the kit's (`decibell_ui::toast`), drawn by the root view above every layer, so
//! these screens live here, where the root and every feature's screens meet.

use std::time::Duration;

use decibell_harness::Screen;
use decibell_model::live::devices::Device;
use decibell_ui::{Toast, Toasts};
use gpui::{AnyView, App, Window};

/// One toast of each severity, worded exactly as the client raises it (each from the model's toast
/// store: "Message not sent" in `actions/chat.rs` when a send isn't confirmed, "Encryption keys
/// changed" in `events/e2ee.rs` for bob, "Missed call" in `actions/calls.rs` for perf2,
/// "Encryption unlocked" from `live/e2ee.rs`; no toast of the client carries an action today), held
/// for an hour so a capture or a look at `decibell --screen` finds them all still up. Pushed in the
/// order the stack shows them. A new sign-in is a banner, never a toast (owner a1):
/// `main-sign-in-banner` shows it.
fn push_one_of_each(cx: &mut App) {
    let hour = Duration::from_secs(3600);
    Toasts::push(
        cx,
        Toast::error("Message not sent").body("The server didn't confirm it. Your text is back in the message box.").duration(hour),
    );
    Toasts::push(
        cx,
        Toast::warning("Encryption keys changed")
            .body("bob's encryption keys changed. If that's unexpected, compare safety numbers in their profile.")
            .duration(hour),
    );
    Toasts::push(cx, Toast::info("Missed call").body("perf2 tried to call you.").duration(hour));
    Toasts::push(cx, Toast::success("Encryption unlocked").duration(hour));
}

fn over(name: &str, window: &mut Window, cx: &mut App) -> AnyView {
    let screen = crate::registry::screen(name).unwrap_or_else(|error| panic!("{error:#}"));
    let view = (screen.build)(window, cx);
    push_one_of_each(cx);
    view
}

/// `main-server` with the banner a typed sign-in on another device raises (owner a1), through the
/// model's own `note_sign_in`, so its text is the client's formatter's.
fn with_sign_in_banner(window: &mut Window, cx: &mut App) -> AnyView {
    let screen = crate::registry::screen("main-server").unwrap_or_else(|error| panic!("{error:#}"));
    let view = (screen.build)(window, cx);
    let device = Device {
        id: 15,
        name: "Windows 11 Pro".into(),
        platform: "windows".into(),
        app_version: "0.9.4".into(),
        address: "203.0.113.4".into(),
        signed_in_at: 0,
        last_active_at: 0,
        online: true,
        current: false,
    };
    let devices = decibell_model::Model::global(cx).live.devices.clone();
    devices.update(cx, |d, cx| d.note_sign_in(device, cx));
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
        Screen {
            name: "main-sign-in-banner",
            about: "Daily Gaming #general with the new sign-in banner (a typed sign-in on another device: a banner, not a toast, owner a1)",
            build: with_sign_in_banner,
        },
    ]
}
