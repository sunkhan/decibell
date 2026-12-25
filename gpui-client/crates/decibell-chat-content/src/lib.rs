//! What messages contain in the GPUI client (`gpui-client/CONVENTIONS.md`, "Chat content"):
//!
//! - [`pictures`]: the picture pipeline every picture of a message goes through (fetch, decode at
//!   the drawn size off the UI thread, byte-bounded caches, animations only while visible).
//! - [`attachments`], [`inflight`], [`embeds`]: the three row slots of `decibell-chat`.
//! - [`menu`], [`viewer`], [`transfers`]: the image right-click menu, the image viewer and the
//!   Transfers panel (overlays / the title bar).
//! - [`player`]: the seam the persistent audio / video players (another crate) plug into.

pub mod actions;
pub mod attachments;
pub mod downloads;
pub mod embeds;
mod fmt;
#[cfg(feature = "fixtures")]
pub mod fixture;
pub mod inflight;
pub mod menu;
pub mod p2p_card;
pub mod pictures;
pub mod playback;
pub mod player;
pub mod probes;
#[cfg(feature = "fixtures")]
mod media_live_selftests;
#[cfg(feature = "fixtures")]
mod media_perf;
#[cfg(feature = "fixtures")]
mod media_selftests;
#[cfg(feature = "fixtures")]
mod selftests;
#[cfg(feature = "fixtures")]
mod screens;
pub mod sizing;
pub mod style;
pub mod tile;
pub mod transfers;
pub mod viewer;
#[cfg(feature = "fixtures")]
mod viewer_selftests;

use std::rc::Rc;

use decibell_text::Engine;
use gpui::{App, AppContext as _, Global};

use crate::pictures::{Fetcher, Pictures};

struct Shared {
    engine: Rc<Engine>,
    fixture: bool,
}

impl Global for Shared {}

/// The text engine (taken once at `init`, so code with `&App` measures with it).
pub fn engine(cx: &App) -> Rc<Engine> {
    cx.global::<Shared>().engine.clone()
}

/// Screens and their fixtures (no attachment endpoints to wait for).
pub fn fixture_mode(cx: &App) -> bool {
    cx.try_global::<Shared>().is_some_and(|s| s.fixture)
}

/// Once at start-up (the app's `registry::init_features`): the picture pipeline on the core's
/// fetcher, the row slots, the image menu.
/// The labels this crate draws in the system's regional formats, as it draws them, for the app's
/// `regional` self-test: the Transfers panel's time of a download finished at `then` (unix
/// seconds), the image viewer's "posted" line of a picture sent then, the invite card's member
/// count.
pub fn regional_labels(then: i64, now: i64, members: i64, format: decibell_model::stores::settings::TimeFormat) -> Vec<(&'static str, String)> {
    vec![
        ("ago", fmt::ago(then * 1000, now * 1000)),
        ("viewer", fmt::posted_at(Some(then), format)),
        ("invite", embeds::invite_members(members)),
    ]
}

pub fn init(cx: &mut App) {
    install(decibell_unfurl_fetcher(), false, cx);
}

fn decibell_unfurl_fetcher() -> Rc<dyn Fetcher> {
    pictures::fetch::CoreFetcher::new(env!("CARGO_PKG_VERSION"))
}

/// Screens and fixtures: everything on a memory fetcher, decoded within the frame that asks.
pub fn install_fixture(fetcher: Rc<dyn Fetcher>, cx: &mut App) {
    install(fetcher, true, cx);
    if let Some(pictures) = Pictures::global(cx) {
        pictures.update(cx, |p, _| p.set_sync(true));
    }
}

/// Installs everything with `fetcher` (screens pass a memory one). A second call swaps the
/// fetcher only: the slots, overlays and keys are registered once.
pub fn install(fetcher: Rc<dyn Fetcher>, fixture: bool, cx: &mut App) {
    let engine = Engine::global(cx);
    cx.set_global(Shared { engine, fixture });
    Pictures::install(fetcher, cx);
    playback::Playback::init(cx);
    if !decibell_shell::first_registration("chat-content", cx) {
        return;
    }
    if let Some(model) = cx.try_global::<decibell_model::Model>().cloned() {
        let mut was_authenticated = model.auth.read(cx).is_authenticated;
        cx.observe(&model.auth, move |auth, cx| {
            let now = auth.read(cx).is_authenticated;
            if was_authenticated
                && !now
                && let Some(pictures) = Pictures::global(cx)
            {
                pictures.update(cx, |p, cx| p.clear(cx));
            }
            was_authenticated = now;
        })
        .detach();
    }
    let attachments = attachments::AttachmentSlot::new(cx).shared();
    let inflight = Rc::new(inflight::InflightSlot::new(cx));
    let embeds = Rc::new(embeds::EmbedsSlot::new(cx));
    let slots = decibell_chat::slots(cx);
    slots.attachments = Some(attachments);
    slots.inflight = Some(inflight);
    slots.embeds = Some(embeds.clone());
    slots.text_hidden = Some(Rc::new(move |message, _, cx| {
        message.is_p2p_receipt() || embeds.text_hidden(message, cx)
    }));
    decibell_shell::register_overlay(cx, |_, cx| cx.new(menu::MediaMenu::new).into());
    decibell_shell::register_overlay(cx, |_, cx| cx.new(playback::FullscreenLayer::new).into());
    viewer::init(cx);
    transfers::init(cx);
}

/// The content screens (with the `fixtures` feature).
pub fn screens() -> Vec<decibell_harness::Screen> {
    #[cfg(feature = "fixtures")]
    return screens::screens();
    #[cfg(not(feature = "fixtures"))]
    Vec::new()
}

/// The content self-tests (local stack; each runs a `--check` child).
pub fn selftests() -> Vec<decibell_harness::SelfTest> {
    #[cfg(feature = "fixtures")]
    return selftests::selftests().into_iter().chain(media_selftests::selftests()).collect();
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
