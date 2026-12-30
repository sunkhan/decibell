//! The app's shell (`gpui-client/CONVENTIONS.md`, "Shell"): the sign-in pages, the main layout
//! and its chrome — server bar, channel sidebar with the floating user panel, member list, the
//! Home / Friends frame — and the registry feature crates fill the panes through.
//!
//! - [`Shell`]: the content under the title bar (sign-in page or main layout). Home's Friends
//!   page is `decibell-home`'s (it fills [`Slot::Home`]).
//! - [`register_pane`], [`register_overlay`], [`register_channel_menu`]: how a feature plugs in.
//! - [`ShellRequests`]: dialogs the shell asks for and a feature draws (create channel, open a
//!   conversation).
//! - [`titlebar_title`], [`window_title`]: what the title bar and the OS window show.

mod account_tests;
mod auth;
mod boot;
mod channels;
mod conversations;
mod device_tests;
mod dm_rows;
#[cfg(feature = "fixtures")]
pub mod fixture;
mod ink;
mod main_view;
mod members;
mod notif_menu;
mod overlays;
/// Kept here for the crates that reach it as `decibell_shell::probes` (it lives in the harness,
/// so the kit's components can carry probes too).
pub use decibell_harness::probes;
mod requests;
#[cfg(feature = "fixtures")]
mod screens;
mod selftests;
mod server_bar;
mod server_pane;
mod shell;
mod sidebar;
mod slots;
mod user_panel;
mod validation;

pub use auth::{AppVersion, AuthField, AuthMode, AuthView, set_app_version};
pub use channels::{ChannelSidebar, MemberDrag};
pub use conversations::ConversationSidebar;
pub use dm_rows::{DmRows, UnreadDmTiles};
pub use main_view::MainView;
pub use members::{MEMBERS_WIDTH, MembersList, member_row_height};
pub use user_panel::RestartToUpdate;
pub use overlays::{CertMismatchOverlay, ToastMirror};
pub use requests::{CreateChannelRequest, ShellRequests};
pub use server_bar::{BAR_HEIGHT, ServerBar, TILE_HEIGHT, TILE_WIDTH, decode_data_url};
pub use server_pane::{HEADER_HEIGHT, RIGHT_PANEL_SLIDE, ServerPane, slide_right_panel};
pub use shell::{Shell, titlebar_title, window_title};
pub use slots::{
    ChannelMenuTarget, ChannelReorder, PaneBuilder, PanelAction, PanelActionHandler, Placeholder, Slot, build_slot,
    first_registration, is_registered, register_channel_menu, register_channel_reorder, register_overlay, register_pane,
    register_user_panel_action, register_user_panel_popover_open, registered_counts,
};
pub use requests::SidebarMenu;
pub use user_panel::{DEVICE_ARROW, PanelHeight, UserPanel, muted_speech_bubble, shows_muted_bubble, speak_blocked};

/// Once, after `Model::init`, before the first window: the model's toasts show in the kit's stack.
pub fn init(cx: &mut gpui::App) {
    let mirror = ToastMirror::install(cx);
    // Lives as long as the app.
    std::mem::forget(mirror);
}

/// The shell's self-tests (each starts the app in a child process: see `selftests.rs`).
pub fn selftests() -> Vec<decibell_harness::SelfTest> {
    selftests::selftests()
}

/// The checks `decibell --check <name>` runs inside the signed-in app.
pub fn checks() -> Vec<decibell_harness::SelfTest> {
    selftests::checks()
}

/// The shell's screens (with the `fixtures` feature).
pub fn screens() -> Vec<decibell_harness::Screen> {
    #[cfg(feature = "fixtures")]
    return screens::screens();
    #[cfg(not(feature = "fixtures"))]
    Vec::new()
}
