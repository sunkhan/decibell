//! The community's administration windows (`features/servers/ServerSettingsModal.tsx`,
//! `ChannelSettingsModal.tsx` and their tabs), on the kit's shared settings frame:
//!
//! - **Server Settings**: Overview (identity, public listing, picture, ownership transfer),
//!   Members (server-side search, roles in place, the row menu: nickname, roles, time out, kick,
//!   ban), Roles (the hierarchy with drag-reorder, the editor's Display / Permissions / Members),
//!   Bans, Audit Log (server-side search and action filter, day groups), Storage.
//! - **Channel Settings**: Overview (name, topic, slowmode / bitrate, encryption), Permissions
//!   (role and member overwrites, the category's sync switch), Retention (keep-for, wipe), delete.
//!
//! Both are overlays the shell draws ([`init`]): closed, they hold nothing; open, only the open
//! tab exists. Every edit is a draft with a save bar that settles on the server's echo
//! (`decibell_model::save_echo`), and unsaved changes hold the window (Esc, ✕, the backdrop, a
//! tab or role switch shake the bar). `gpui-client/CONVENTIONS.md` "Server and channel settings"
//! has the pattern.

pub mod channel;
pub mod host;
pub mod member_search;
pub mod requests;
pub mod rows;
pub mod sentence;
pub mod server;
pub mod ui;

#[cfg(feature = "fixtures")]
pub mod fixture;
#[cfg(feature = "fixtures")]
mod screens;
#[cfg(feature = "fixtures")]
mod selftests;

use std::cell::Cell;
use std::rc::Rc;

use gpui::{AnyView, App, AppContext as _, Bounds, Global, Pixels, SharedString, Window};

/// The chosen emoji, and the window and app it is chosen in.
pub type OnPickEmoji = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;
/// The picker closed without a choice.
pub type OnCloseEmoji = Rc<dyn Fn(&mut Window, &mut App)>;

/// What a registered single-emoji picker is built with, once per opening.
pub struct EmojiPickerRequest {
    pub anchor: Rc<Cell<Bounds<Pixels>>>,
    pub on_pick: OnPickEmoji,
    pub on_close: OnCloseEmoji,
}

/// The picker view (`EMOJI_PICKER_SIZE`, 352 × 420): built when the emoji button opens it, kept
/// while it is open, dropped when it closes.
pub type EmojiPickerBuilder = Rc<dyn Fn(EmojiPickerRequest, &mut Window, &mut App) -> AnyView>;

pub const EMOJI_PICKER_SIZE: (f32, f32) = (352., 420.);

#[derive(Default)]
struct EmojiPickerSlot(Option<EmojiPickerBuilder>);

impl Global for EmojiPickerSlot {}

/// Register the single-emoji picker used by Server Settings (soundboard upload & edit modals).
pub fn set_emoji_picker(cx: &mut App, build: impl Fn(EmojiPickerRequest, &mut Window, &mut App) -> AnyView + 'static) {
    cx.default_global::<EmojiPickerSlot>().0 = Some(Rc::new(build));
}

pub(crate) fn build_emoji_picker(
    request: EmojiPickerRequest,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyView> {
    let build = cx.try_global::<EmojiPickerSlot>().and_then(|s| s.0.clone())?;
    Some(build(request, window, cx))
}

thread_local! {
    /// The screens pin "now" (the role preview's "Today at", time-out countdowns), so a capture
    /// is the same picture every time.
    static NOW: Cell<Option<i64>> = const { Cell::new(None) };
}

/// Unix seconds now (or what the screens pinned).
pub fn now_secs() -> i64 {
    NOW.with(|n| n.get()).unwrap_or_else(|| {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
    })
}

/// Pin "now" (screens; `None` lets it run again).
pub fn pin_now(secs: Option<i64>) {
    NOW.with(|n| n.set(secs));
}

/// Once at start-up (before the window opens): the two windows as overlays of the main layout.
/// The shell's channel menu already has "Channel Settings" / "Category Settings" (as the
/// renderer's), which open the channel window.
pub fn init(cx: &mut App) {
    if !decibell_shell::first_registration("server-settings", cx) {
        return;
    }
    decibell_shell::register_overlay(cx, |window, cx| cx.new(|cx| host::ServerSettingsHost::new(window, cx)).into());
    decibell_shell::register_overlay(cx, |window, cx| cx.new(|cx| host::ChannelSettingsHost::new(window, cx)).into());
}

/// The screens (feature `fixtures`).
pub fn screens() -> Vec<decibell_harness::Screen> {
    #[cfg(feature = "fixtures")]
    return screens::screens();
    #[cfg(not(feature = "fixtures"))]
    Vec::new()
}

/// The self-tests (feature `fixtures`: the in-process ones draw the fixture): against the local
/// stack in a child app each, and in this process.
pub fn selftests() -> Vec<decibell_harness::SelfTest> {
    #[cfg(feature = "fixtures")]
    return selftests::selftests();
    #[cfg(not(feature = "fixtures"))]
    Vec::new()
}

/// The checks `decibell --check <name>` runs inside the signed-in app.
pub fn checks() -> Vec<decibell_harness::SelfTest> {
    #[cfg(feature = "fixtures")]
    return selftests::checks();
    #[cfg(not(feature = "fixtures"))]
    Vec::new()
}
