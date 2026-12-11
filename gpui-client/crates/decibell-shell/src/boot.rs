//! The startup and saved auto-login screen (`Shell`'s `Page::Booting`): keeps the client
//! feeling composed while the keychain / config load and while a saved sign-in negotiates with
//! central, instead of flashing the empty login form before entering the main app.
//!
//! - When no saved sign-in is known yet (`!booted && !auto_logging_in`), the splash waits
//!   [`REVEAL_DELAY`] before appearing so a fresh / logged-out launch (whose local config read
//!   takes a few milliseconds) lands straight on the sign-in card without a splash flicker.
//! - As soon as `load_config` finds a saved sign-in (`auto_logging_in`), the splash appears right
//!   away with the rising [`BellMark`], wordmark, and `"Signing in as <username>…"`.
//! - If auto-login takes longer than [`CANCEL_DELAY`] (slow or unreachable server), a quiet
//!   `"Sign in manually"` action fades in below so the user is never stuck.
//! - Both timers are one-shot and dropped the moment [`BootView`] unmounts (no polling, zero work
//!   at rest).

use std::time::Duration;

use decibell_harness::probes;
use decibell_model::{Model, actions};
use decibell_ui::motion::{self, Transition};
use decibell_ui::{ActiveTheme as _, BellMark, FontRole, Label, Spinner};
use gpui::{
    ClickEvent, Context, FocusHandle, IntoElement, KeyDownEvent, Render, SharedString, Subscription, Task, Window, div,
    prelude::*, px,
};

use crate::auth::AppVersion;

/// Wait briefly before drawing the generic "Starting…" splash so logged-out starts don't flicker.
const REVEAL_DELAY: Duration = Duration::from_millis(150);
/// Offer a manual sign-in escape hatch if saved auto-login is still waiting after this long.
const CANCEL_DELAY: Duration = Duration::from_secs(3);

pub struct BootView {
    auto_logging_in: bool,
    saved_username: Option<SharedString>,
    /// Pre-formatted status text (rebuilt only when auth state changes, never per frame).
    status_line: SharedString,
    show_splash: bool,
    show_cancel: bool,
    cancel_focus: FocusHandle,
    reveal_timer: Option<Task<()>>,
    cancel_timer: Option<Task<()>>,
    _auth_sub: Subscription,
}

fn format_status(auto_logging_in: bool, saved_username: Option<&SharedString>) -> SharedString {
    if !auto_logging_in {
        return SharedString::new_static("Starting…");
    }
    match saved_username.filter(|name| !name.is_empty()) {
        Some(name) => SharedString::from(format!("Signing in as {name}…")),
        None => SharedString::new_static("Signing in…"),
    }
}

impl BootView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let (auto_logging_in, saved_username) = {
            let auth = model.auth.read(cx);
            (auth.auto_logging_in, auth.saved_username.clone())
        };
        let status_line = format_status(auto_logging_in, saved_username.as_ref());
        let reveal_timer = (!auto_logging_in).then(|| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(REVEAL_DELAY).await;
                let _ = this.update(cx, |this, cx| {
                    if !this.show_splash {
                        this.show_splash = true;
                        cx.notify();
                    }
                });
            })
        });
        let cancel_timer = auto_logging_in.then(|| Self::spawn_cancel_timer(cx));
        let auth_sub = cx.observe(&model.auth, |this, auth, cx| {
            let (auto, name) = {
                let a = auth.read(cx);
                (a.auto_logging_in, a.saved_username.clone())
            };
            let mut dirty = false;
            if auto != this.auto_logging_in || name != this.saved_username {
                this.auto_logging_in = auto;
                this.saved_username = name;
                this.status_line = format_status(this.auto_logging_in, this.saved_username.as_ref());
                dirty = true;
            }
            if auto {
                if !this.show_splash {
                    this.show_splash = true;
                    this.reveal_timer = None;
                    dirty = true;
                }
                if this.cancel_timer.is_none() && !this.show_cancel {
                    this.cancel_timer = Some(Self::spawn_cancel_timer(cx));
                }
            } else {
                this.cancel_timer = None;
                if this.show_cancel {
                    this.show_cancel = false;
                    dirty = true;
                }
            }
            if dirty {
                cx.notify();
            }
        });
        Self {
            auto_logging_in,
            saved_username,
            status_line,
            show_splash: auto_logging_in,
            show_cancel: false,
            cancel_focus: cx.focus_handle().tab_stop(true),
            reveal_timer,
            cancel_timer,
            _auth_sub: auth_sub,
        }
    }

    fn spawn_cancel_timer(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CANCEL_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                if this.auto_logging_in && !this.show_cancel {
                    this.show_cancel = true;
                    cx.notify();
                }
            });
        })
    }
}

impl Render for BootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if probes::enabled() {
            probes::flag("boot-splash", self.show_splash);
            probes::flag("boot-cancel-shown", self.show_cancel && self.auto_logging_in);
            if self.show_splash {
                probes::text("boot-status", &self.status_line);
            } else {
                probes::forget_text("boot-status");
            }
        }

        let line = cx.try_global::<AppVersion>().map_or(SharedString::new_static("Decibell"), |v| v.line.clone());
        let theme = cx.theme();
        let bg = theme.color_bg_primary;
        let muted = theme.color_text_muted;

        let splash = self.show_splash.then(|| {
            let opacity = motion::transition_from(
                window,
                cx,
                "boot-splash-enter",
                0.,
                1.,
                Transition::new(180, motion::EASE_OUT),
            );
            let cancel_button = (self.show_cancel && self.auto_logging_in).then(|| {
                let cancel_opacity = motion::transition_from(
                    window,
                    cx,
                    "boot-cancel-enter",
                    0.,
                    1.,
                    Transition::new(200, motion::EASE_OUT),
                );
                let theme = cx.theme();
                let hover_bg = theme.color_bg_secondary;
                let hover_text = theme.color_text_primary;
                let ring = theme.shadow_ring.clone();
                div()
                    .id("boot-cancel")
                    .track_focus(&self.cancel_focus)
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px_3()
                    .py_1()
                    .rounded(theme.radius_sm)
                    .text_color(theme.color_text_muted)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg).text_color(hover_text))
                    .focus_visible(move |s| s.shadow(ring))
                    .on_click(|_: &ClickEvent, _, cx| actions::auth::cancel_auto_login(cx))
                    .on_key_down(|event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            actions::auth::cancel_auto_login(cx);
                        }
                    })
                    .when(cancel_opacity < 1., |this| this.opacity(cancel_opacity))
                    .child(Label::new("Sign in manually").size(12.).weight(500.))
                    .children(probes::probe("boot-cancel"))
            });
            let theme = cx.theme();
            let spinner_color = if self.auto_logging_in { theme.color_accent } else { theme.color_text_muted };
            let status_color = if self.auto_logging_in { theme.color_text_secondary } else { theme.color_text_muted };
            let text_bright = theme.color_text_bright;

            div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .when(opacity < 1., |this| this.opacity(opacity))
                .child(
                    div()
                        .mb_5()
                        .flex()
                        .h_12()
                        .items_end()
                        .justify_center()
                        .child(BellMark::new("boot-mark").bars(13).height(40.).rise(true)),
                )
                .child(
                    Label::new("Decibell")
                        .font(FontRole::Display)
                        .size(22.)
                        .weight(600.)
                        .tracking(-0.02)
                        .color(text_bright),
                )
                .child(
                    div()
                        .mt_3()
                        .h(px(22.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(Spinner::ring().size(px(14.)).color(spinner_color))
                        .child(Label::new(self.status_line.clone()).size(13.).color(status_color)),
                )
                .child(
                    div()
                        .mt_5()
                        .h(px(28.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .children(cancel_button),
                )
        });

        div()
            .relative()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(bg)
            .children(splash)
            .child(
                div()
                    .absolute()
                    .bottom_3()
                    .right_4()
                    .child(Label::new(line).size(11.).color(muted)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn saved_auto_login_stays_on_boot_screen_and_enters_main_directly(cx: &mut gpui::TestAppContext) {
        probes::enable_for_selftest();
        probes::forget_text("boot-status");
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            decibell_ui::Theme::init(cx, decibell_theme::ThemeId::PureBlack);
            let model = Model::init(cx, None);
            model.auth.update(cx, |a, cx| a.start_auto_login("alice".into(), cx));
        });
        let _window = cx.add_window(|_, cx| crate::Shell::new(cx));
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(probes::flag_set("page-booting"));
        assert!(!probes::flag_set("page-sign-in"));
        assert!(probes::flag_set("boot-splash"));
        assert_eq!(probes::text_of("boot-status").as_deref(), Some("Signing in as alice…"));

        cx.update(|cx| {
            let model = Model::global(cx).clone();
            model.auth.update(cx, |a, cx| a.login("alice".into(), true, 1, true, cx));
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(!probes::flag_set("page-booting"));
        assert!(!probes::flag_set("page-sign-in"));
    }

    #[gpui::test]
    fn cancelling_or_failing_auto_login_opens_sign_in(cx: &mut gpui::TestAppContext) {
        probes::enable_for_selftest();
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            decibell_ui::Theme::init(cx, decibell_theme::ThemeId::PureBlack);
            let model = Model::init(cx, None);
            model.auth.update(cx, |a, cx| a.start_auto_login("alice".into(), cx));
        });
        let _window = cx.add_window(|_, cx| crate::Shell::new(cx));
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(probes::flag_set("page-booting"));
        assert!(!probes::flag_set("page-sign-in"));

        cx.update(|cx| {
            let model = Model::global(cx).clone();
            model.auth.update(cx, |a, cx| a.cancel_auto_login(cx));
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(!probes::flag_set("page-booting"));
        assert!(probes::flag_set("page-sign-in"));
    }
}
