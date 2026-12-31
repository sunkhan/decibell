//! Signing in and out (`features/auth/LoginPage.tsx`, `features/settings/loadSettings.ts`,
//! `AccountTab.tsx`). The answers are events: `events/auth.rs`.

use std::rc::Rc;

use decibell_core::api::{self, auth::LoginArgs, auth::RegisterArgs, auth::RenameAccountArgs};
use decibell_core::config::AppSettings;
use gpui::{App, AsyncApp, SharedString};

use crate::Model;
use crate::call::{call, offer_retrust};
use crate::error::UiError;
use crate::stores::auth::RegisterResult;
use crate::stores::overlays::Retry;

/// What the renderer does before its first paint (`loadSettings`): the config into the
/// settings store, then the automatic sign-in when a sign-in is saved (the password
/// never leaves the core). A failure (server gone, no internet) just lands on the
/// sign-in page with no error; a password central refuses is forgotten by the core, so
/// it isn't retried every launch.
pub(crate) async fn boot(model: &Model, core_running: bool, cx: &mut AsyncApp) {
    let mut saved_username: Option<SharedString> = None;
    if core_running {
        match api::settings::load_config().await {
            Ok(mut config) => {
                saved_username = config["saved_username"].as_str().map(|s| s.to_string().into());
                match serde_json::from_value::<AppSettings>(config["settings"].take()) {
                    Ok(settings) => {
                        let (self_muted, self_deafened) = (settings.self_muted, settings.self_deafened);
                        model.settings.update(cx, |s, cx| s.apply_loaded(settings, cx));
                        if self_muted || self_deafened {
                            model
                                .live
                                .voice
                                .session
                                .update(cx, |s, cx| s.set_self_state(self_muted, self_deafened, cx));
                        }
                    }
                    Err(e) => {
                        log::warn!("[loadSettings] config doesn't parse; using defaults: {e}");
                        model.settings.update(cx, |s, cx| s.apply_loaded(AppSettings::default(), cx));
                    }
                }
            }
            Err(e) => {
                log::warn!("[loadSettings] load_config failed; using defaults: {e}");
                model.settings.update(cx, |s, cx| s.apply_loaded(AppSettings::default(), cx));
            }
        }
    }
    if let Some(name) = saved_username {
        model.auth.update(cx, |a, cx| a.start_auto_login(name, cx));
        let result = api::auth::auto_login().await;
        let still_auto = model.auth.read_with(cx, |a, _| a.auto_logging_in);
        match result {
            Ok(true) if still_auto => {}
            Ok(true) => {
                // User switched to manual sign-in while the connection was still opening.
                let _ = api::auth::cancel_pending_login().await;
            }
            Ok(false) if still_auto => model.auth.update(cx, |a, cx| a.set_logging_in(false, cx)),
            Err(_) if still_auto => model.auth.update(cx, |a, cx| a.set_login_error(None, cx)),
            Ok(false) | Err(_) => {}
        }
    } else {
        model.auth.update(cx, |a, cx| a.set_booted(None, cx));
    }
}

/// Cancel an in-flight saved auto-login and show the manual sign-in page instead.
pub fn cancel_auto_login(cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    model.auth.update(cx, |a, cx| a.cancel_auto_login(cx));
    call(cx, api::auth::cancel_pending_login(), |result, _| {
        if let Err(e) = result {
            log::warn!("[auth] cancel_pending_login: {e}");
        }
    });
}

/// The sign-in page's submit (`handleLogin`). Success is the `login_succeeded` event.
pub fn sign_in(username: String, password: String, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    model.auth.update(cx, |a, cx| a.set_logging_in(true, cx));
    let retry = {
        let (username, password) = (username.clone(), password.clone());
        Rc::new(move |cx: &mut App| sign_in(username.clone(), password.clone(), cx)) as Retry
    };
    call(cx, api::auth::login(LoginArgs { username, password }), move |result, cx| {
        let Err(e) = result else { return };
        if offer_retrust(&e, Some(retry), cx) {
            model.auth.update(cx, |a, cx| a.set_logging_in(false, cx));
        } else {
            model.auth.update(cx, |a, cx| a.set_login_error(Some(e.js_string()), cx));
        }
    });
}

/// Central's certificate changed while signed in (A-5): the re-trust prompt, as the sign-in
/// page offers it. Trusting re-pins and reconnects ([`retry_central`]); Cancel leaves the
/// banner saying why chat is offline, whose Review opens this again.
pub fn offer_central_retrust(cert: crate::error::CertMismatch, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    let retry: Retry = Rc::new(retry_central);
    model.overlays.update(cx, |o, cx| {
        o.set_cert_mismatch(Some(crate::stores::overlays::CertMismatchNotice { cert, retry: Some(retry) }), cx)
    });
}

/// Reconnect to central now: its reconnect loop skips the rest of its back-off, or starts
/// again when a changed certificate had stopped it. The banner says "Reconnecting..." until
/// the sign-in lands.
pub fn retry_central(cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    model.connections.update(cx, |c, cx| c.set_central_trouble(None, cx));
    call(cx, api::auth::retry_central(), |result: Result<(), crate::error::UiError>, _| {
        if let Err(e) = result {
            log::error!("retry_central: {e}");
        }
    });
}

/// The sign-up form's submit (`handleRegister`). The answer is `register_responded`.
pub fn register(username: String, email: String, password: String, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    model.auth.update(cx, |a, cx| a.set_registering(true, cx));
    call(cx, api::auth::register(RegisterArgs { username, email, password }), move |result, cx| {
        if let Err(e) = result {
            let failed = RegisterResult { success: false, message: e.js_string() };
            model.auth.update(cx, |a, cx| a.set_register_result(Some(failed), cx));
        }
    });
}

/// Log out, as Settings → Account's button does (`AccountTab.handleLogout`): hang up
/// first and tell the peer (`await endCall(null)`: before the central session that
/// carries the hang-up goes away), then [`sign_out`].
pub fn log_out(cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    cx.spawn(async move |cx| {
        crate::actions::calls::end_call_async(&model, None, true, cx).await;
        cx.update(sign_out);
    })
    .detach();
}

/// Sign out without touching a call (the core's `logout`): the core forgets this device at
/// central, drops every connection and the saved sign-in, and emits `logged_out`, which
/// clears the stores. A failure is only logged, as in the renderer. The app's Log Out is
/// [`log_out`].
pub fn sign_out(cx: &mut App) {
    call(cx, api::auth::logout(), |result, _| {
        if let Err(e) = result {
            log::error!("Logout failed: {e}");
        }
    });
}

/// Settings → Account: change the username (password-confirmed). `done` gets the new
/// name or central's refusal; the stores follow the `user_renamed` event.
pub fn rename_account(
    new_username: String,
    password: String,
    cx: &mut App,
    done: impl FnOnce(Result<SharedString, UiError>, &mut App) + 'static,
) {
    call(
        cx,
        api::auth::rename_account(RenameAccountArgs { new_username, password }),
        move |result, cx| done(result.map(|r| r.username.into()), cx),
    );
}
