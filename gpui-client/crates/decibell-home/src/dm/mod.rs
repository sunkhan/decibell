//! The DM view ([`decibell_shell::Slot::Dm`]): the open conversation ([`Conversation`], one per
//! peer, as the renderer mounts a fresh panel per `activeDmUser`) and the Friends rail beside it
//! while `Layout::prefs().dm_friends_panel` is on (`MainLayout.tsx`' `dm` branch).
//!
//! **The composer slot.** The composer is another crate's; the app registers it once with
//! [`set_dm_composer`] (the crates stay independent of each other) and it is built per
//! conversation with the peer and the conversation's [`MessageList`] (it subscribes to the
//! list's `ListEvent::Reply`, shows the rail with `set_reply_target`, starts an edit with
//! `start_edit`, draws the inline send error above its card). Its "type anywhere" hook takes the
//! keys that reach the conversation from the list. With none registered (a capture of this crate
//! alone) nothing is drawn under the list.
//!
//! **The call stage slot.** [`decibell_shell::Slot::DmCallStage`]: the voice crate registers the
//! stage; the conversation builds it while a call with its peer is outgoing, connecting or active
//! (`CallStage.tsx`' own condition) and draws it above the list, uncached (it sizes itself).

mod banner;
mod conversation;
mod header;
mod profile_sidebar;
mod source;

use std::rc::Rc;

use decibell_chat::{ComposerParts, MessageList};
use decibell_common::Watch;
use decibell_model::dm::DmEvent;
use decibell_model::{Model, Uid};
use decibell_ui::{ActiveTheme as _, Label};
use gpui::{
    App, AppContext as _, Context, Entity, Global, IntoElement, Render, StyleRefinement, Window, div, prelude::*, px,
};

pub use banner::{Notice, notice};
pub use conversation::{Body, Conversation};
pub use profile_sidebar::{DmProfileSidebar, PROFILE_SIDEBAR_WIDTH};
pub use source::{DmSource, LEGACY_FRIENDS_ONLY, LEGACY_OFFLINE};

/// Builds the DM composer for a conversation: the peer and the conversation's message list; the
/// view under the list and its "type anywhere to compose" hook.
pub type DmComposerBuilder = Rc<dyn Fn(Uid, Entity<MessageList>, &mut Window, &mut App) -> ComposerParts>;

#[derive(Default)]
struct DmSlots {
    composer: Option<DmComposerBuilder>,
}

impl Global for DmSlots {}

/// Register the DM composer (once at start-up: the app's `registry::join_features` hands in the
/// composer crate's).
pub fn set_dm_composer(cx: &mut App, build: impl Fn(Uid, Entity<MessageList>, &mut Window, &mut App) -> ComposerParts + 'static) {
    cx.default_global::<DmSlots>().composer = Some(Rc::new(build));
}

pub(crate) fn dm_composer(cx: &App) -> Option<DmComposerBuilder> {
    cx.try_global::<DmSlots>().and_then(|slots| slots.composer.clone())
}

pub struct DmPane {
    shown: Option<(Uid, Entity<Conversation>)>,
    _watch: Watch,
}

impl DmPane {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch.event(&model.dm.list, cx, |_, event: &DmEvent| matches!(event, DmEvent::ActiveChanged));
        let _ = window;
        Self { shown: None, _watch: watch }
    }

    /// The conversation on screen (tests).
    pub fn conversation(&self) -> Option<&Entity<Conversation>> {
        self.shown.as_ref().map(|(_, c)| c)
    }
}

impl Render for DmPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let active = model.dm.list.read(cx).active_peer;
        // A fresh conversation per peer (the renderer keys its state on `activeDmUser`).
        if self.shown.as_ref().map(|(peer, _)| *peer) != active {
            self.shown = active.map(|peer| (peer, cx.new(|cx| Conversation::new(peer, window, cx))));
        }
        let theme = cx.theme();
        match &self.shown {
            Some((_, conversation)) => div()
                .size_full()
                .child(conversation.clone().cached(StyleRefinement::default().size_full()))
                .into_any_element(),
            None => div()
                .relative()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.color_bg_mid)
                .child(Label::new("Select a conversation or start a new one").size(14.).color(theme.color_text_muted))
                .child(decibell_ui::toast_column("dm", px(0.)))
                .children(decibell_shell::probes::probe("toast-area-column"))
                .into_any_element(),
        }
    }
}
