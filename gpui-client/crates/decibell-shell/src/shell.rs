//! The app's content under the title bar (`App.tsx`'s routes + `AppLayout`): the startup /
//! saved auto-login screen until the core has read the configuration and any saved sign-in has
//! settled, then the sign-in page or the main layout by whether we are signed in, with the
//! certificate prompt over either.

use decibell_common::Watch;
use decibell_model::Model;
use decibell_ui::ActiveTheme as _;
use decibell_ui::motion::{self, Transition};
use gpui::{AnyView, AppContext as _, Context, Entity, IntoElement, Render, SharedString, StyleRefinement, Window, div, prelude::*};

use crate::auth::{AuthMode, AuthView};
use crate::boot::BootView;
use crate::main_view::MainView;
use crate::overlays::CertMismatchOverlay;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Booting,
    SignIn,
    Main,
}

fn page(model: &Model, cx: &gpui::App) -> Page {
    let auth = model.auth.read(cx);
    if auth.is_authenticated {
        Page::Main
    } else if !auth.booted || auth.auto_logging_in {
        Page::Booting
    } else {
        Page::SignIn
    }
}

pub struct Shell {
    page: Page,
    /// Smoothly fades in the destination page after leaving `Page::Booting`.
    animate_enter: bool,
    enter_seq: usize,
    boot: Option<Entity<BootView>>,
    auth: Option<Entity<AuthView>>,
    main: Option<Entity<MainView>>,
    cert: Entity<CertMismatchOverlay>,
    _watch: Watch,
}

impl Shell {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch.store_if(&model.auth, cx, |this: &mut Shell, _, cx| {
            let next = page(&Model::global(cx).clone(), cx);
            let prev = std::mem::replace(&mut this.page, next);
            if prev != next {
                if prev == Page::Booting {
                    this.animate_enter = true;
                    this.enter_seq = this.enter_seq.wrapping_add(1);
                } else {
                    this.animate_enter = false;
                }
                true
            } else {
                false
            }
        });
        Self {
            page: page(&model, cx),
            animate_enter: false,
            enter_seq: 0,
            boot: None,
            auth: None,
            main: None,
            cert: cx.new(CertMismatchOverlay::new),
            _watch: watch,
        }
    }

    /// The sign-in page's view, when it shows (tests and the dev sign-in).
    pub fn auth_view(&self) -> Option<&Entity<AuthView>> {
        self.auth.as_ref()
    }

    pub fn main_view(&self) -> Option<&Entity<MainView>> {
        self.main.as_ref()
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::probes::flag("page-booting", self.page == Page::Booting);
        crate::probes::flag("page-sign-in", self.page == Page::SignIn);
        let content: AnyView = match self.page {
            Page::Booting => {
                self.auth = None;
                self.main = None;
                decibell_ui::clear_toast_area(window);
                self.boot.get_or_insert_with(|| cx.new(BootView::new)).clone().into()
            }
            Page::SignIn => {
                // Nothing of the signed-in layout carries over to the next account.
                self.boot = None;
                self.main = None;
                decibell_ui::clear_toast_area(window);
                self.auth.get_or_insert_with(|| cx.new(|cx| AuthView::new(AuthMode::Login, window, cx))).clone().into()
            }
            Page::Main => {
                self.boot = None;
                self.auth = None;
                self.main.get_or_insert_with(|| cx.new(|cx| MainView::new(window, cx))).clone().into()
            }
        };
        let opacity = if self.animate_enter {
            let value = motion::transition_from(
                window,
                cx,
                ("shell-page-enter", self.enter_seq),
                0.,
                1.,
                Transition::new(180, motion::EASE_OUT),
            );
            if value >= 1. {
                self.animate_enter = false;
            }
            value
        } else {
            1.
        };
        div()
            .relative()
            .size_full()
            .bg(cx.theme().color_bg_primary)
            .child(
                div()
                    .size_full()
                    .when(opacity < 1., |this| this.opacity(opacity))
                    .child(content.cached(StyleRefinement::default().size_full())),
            )
            .child(self.cert.clone())
    }
}

/// What the title bar shows (`Titlebar.tsx`): the community's name in a server or voice view,
/// the open conversation's peer in a DM, else "Decibell".
pub fn titlebar_title(cx: &gpui::App) -> SharedString {
    let Some(model) = cx.try_global::<Model>() else { return SharedString::new_static("Decibell") };
    let nav = model.nav.read(cx);
    match nav.active_view {
        decibell_model::stores::navigation::ActiveView::Server
        | decibell_model::stores::navigation::ActiveView::Voice
        | decibell_model::stores::navigation::ActiveView::Clips => nav
            .active_server
            .and_then(|id| model.servers.read(cx).get(id).map(|s| s.name.clone()))
            .unwrap_or_else(|| SharedString::new_static("Decibell")),
        decibell_model::stores::navigation::ActiveView::Dm => {
            let list = model.dm.list.read(cx);
            list.active_peer
                .map(|peer| {
                    let fallback = list.get(peer).map(|c| c.username.clone()).unwrap_or_default();
                    model.name_of(peer, &fallback, cx)
                })
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| SharedString::new_static("Decibell"))
        }
        _ => SharedString::new_static("Decibell"),
    }
}

/// The OS window's title (`useWindowTitle`): "<community> — Decibell", "<name> — Decibell" in a
/// DM, else "Decibell".
pub fn window_title(cx: &gpui::App) -> SharedString {
    match cx.try_global::<Model>() {
        Some(model) => decibell_model::live::window_title(model, cx),
        None => SharedString::new_static("Decibell"),
    }
}
