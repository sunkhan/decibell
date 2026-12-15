//! Settings → System: desktop integration settings (system tray close behaviour and
//! launch at login). Every toggle applies immediately and persists to `config.json`.

use decibell_common::Watch;
use decibell_model::Model;
use decibell_ui::ScrollHandle;
use gpui::{App, Context, IntoElement, Render, Window, div, prelude::*};

use super::TabId;
use crate::rows::ToggleRow;
use crate::window::CloseLink;

/// What the tab shows of the settings, compared on each change.
#[derive(Clone, PartialEq)]
struct Shown {
    minimize_to_tray: bool,
    start_on_boot: bool,
}

fn shown(s: &decibell_core::config::AppSettings) -> Shown {
    Shown {
        minimize_to_tray: s.minimize_to_tray,
        start_on_boot: s.start_on_boot,
    }
}

pub struct SystemTab {
    scroll: ScrollHandle,
    close: CloseLink,
    shown: Shown,
    _watch: Watch,
}

impl SystemTab {
    pub fn new(close: CloseLink, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch.store_if(&model.settings, cx, |this: &mut SystemTab, s, _| {
            let next = shown(s.get());
            std::mem::replace(&mut this.shown, next.clone()) != next
        });
        Self {
            scroll: ScrollHandle::new(),
            close,
            shown: shown(model.settings.read(cx).get()),
            _watch: watch,
        }
    }
}

fn change(cx: &mut App, f: impl FnOnce(&mut decibell_core::config::AppSettings)) {
    let settings = Model::global(cx).settings.clone();
    settings.update(cx, |s, cx| s.change(f, cx));
}

impl Render for SystemTab {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let s = self.shown.clone();
        let body = div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                ToggleRow::new(
                    "system-minimize-to-tray",
                    "Minimize Decibell to system tray",
                    "Keep Decibell running in the system tray when closing via the close button. Alt+F4 and ending the process still quit cleanly.",
                    s.minimize_to_tray,
                )
                .probe("system-minimize-to-tray")
                .on_toggle(move |_, _, cx| change(cx, |v| v.minimize_to_tray = !s.minimize_to_tray)),
            )
            .child(
                ToggleRow::new(
                    "system-start-on-boot",
                    "Start Decibell when computer starts",
                    "Automatically launch Decibell when you turn on your computer and sign in to your account.",
                    s.start_on_boot,
                )
                .probe("system-start-on-boot")
                .on_toggle(move |_, _, cx| change(cx, |v| v.start_on_boot = !s.start_on_boot)),
            );
        super::pane(TabId::System, &self.scroll, &self.close).child(body)
    }
}
