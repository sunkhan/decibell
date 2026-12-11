//! Statuses, status messages, the watch set's requests, auto-away's reports, avatars
//! (`features/presence/StatusMenu.tsx`' `chooseStatus`, `CustomStatusModal.tsx`'
//! `saveStatusMessage`, `presenceInterest.ts`, `useAutoAway.ts`, `avatarStore.ts`'
//! `fetch_avatar`).

use std::time::Duration;

use decibell_core::api;
use futures::future::LocalBoxFuture;
use gpui::App;

use super::voice::{core, fire};
use crate::Model;
use crate::error::UiError;
use crate::ids::Uid;
use crate::live::presence::statuses::{STATUS_TEXT_MAX, normalize_status_text};
use crate::live::presence::{IdleReading, IdleSource, OwnStatus, StatusMessage, UserActivity};

fn model(cx: &App) -> Option<Model> {
    cx.try_global::<Model>().cloned()
}

/// `PresenceInterest`'s requests: the whole watch set (the core keeps it and re-sends it
/// after every sign-in).
pub(crate) fn subscribe(uids: Vec<Uid>) -> LocalBoxFuture<'static, Result<(), UiError>> {
    Box::pin(async move { core(api::presence::presence_subscribe(api::presence::PresenceSubscribeArgs { uids })).await })
}

/// `Avatars`' fetches.
pub(crate) fn fetch_avatar(uid: Uid) -> LocalBoxFuture<'static, Result<(String, Vec<u8>), UiError>> {
    Box::pin(async move {
        let r = core(api::auth::fetch_avatar(api::auth::FetchAvatarArgs { uid })).await?;
        Ok((r.version, r.data))
    })
}

/// Central's cap on a profile picture (`UPDATE_AVATAR_REQ`: a JPEG of at most 1 MiB; the
/// picture editor's output is ≤ 1000 KiB).
pub const AVATAR_MAX_BYTES: usize = 1024 * 1024;

/// What a failed save shows when central gave no reason (`AvatarCropperModal`'s `onSave`).
pub const AVATAR_SAVE_FAILED: &str = "Couldn't save your picture.";

/// Upload our profile picture (`AvatarCropperModal` / `AccountTab`'s `upload_avatar`): a JPEG of
/// at most [`AVATAR_MAX_BYTES`]; empty bytes remove it. Resolves once central has it; a refusal
/// is central's message ("Not a JPEG", "Avatar too large", "Storage error"), else
/// [`AVATAR_SAVE_FAILED`]; a call that failed is its error's plain text. What central refuses
/// is refused here first, with central's words, without a round trip. On success the core
/// announces our new version (`avatar_changed`; central tells only our watchers), so every
/// `UserAvatar` follows through the avatars store.
pub fn upload_avatar(jpeg: Vec<u8>) -> LocalBoxFuture<'static, Result<(), gpui::SharedString>> {
    Box::pin(async move {
        if !jpeg.is_empty() {
            if !jpeg.starts_with(&[0xFF, 0xD8]) {
                return Err("Not a JPEG".into());
            }
            if jpeg.len() > AVATAR_MAX_BYTES {
                return Err("Avatar too large".into());
            }
        }
        match core(api::auth::upload_avatar(jpeg)).await {
            Ok(r) if r.success => Ok(()),
            Ok(r) if r.message.is_empty() => Err(AVATAR_SAVE_FAILED.into()),
            Ok(r) => Err(r.message.into()),
            Err(e) => Err(e.plain()),
        }
    })
}

/// "Remove" under the Account card: the empty upload central takes as "remove" (the picture
/// goes everywhere with `avatar_changed`). A failure is logged, as the renderer's is.
pub fn remove_avatar() -> LocalBoxFuture<'static, ()> {
    Box::pin(async move {
        if let Err(e) = upload_avatar(Vec::new()).await {
            log::error!("Avatar removal failed: {e}");
        }
    })
}

/// Auto-away's report: our idle flag to the own-presence store and to central (also the headless
/// client's `idle on|off`).
pub fn report_idle(idle: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    model.live.presence.own.update(cx, |o, cx| o.set_idle(idle, cx));
    fire("set_idle", api::presence::set_idle(api::presence::SetIdleArgs { idle }), cx);
}

/// The status menu (optimistic: the menu shows the pick at once; central applies it,
/// saves it for the next sign-in, and echoes it to our other devices).
pub fn choose_status(status: OwnStatus, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    model.live.presence.own.update(cx, |o, cx| o.set_status(status, cx));
    fire("set_status", api::presence::set_status(api::presence::SetStatusArgs { status: status.as_wire().into() }), cx);
}

/// Save our custom status (optimistic, normalised the way central will). `clear_after`:
/// seconds, 0 = never ("Today" is the modal's: seconds to local midnight, at least 60).
pub fn save_status_message(message: Option<StatusMessage>, clear_after: u32, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let text = message.as_ref().map(|m| normalize_status_text(&m.text, STATUS_TEXT_MAX)).unwrap_or_default();
    let emoji = message.as_ref().map(|m| m.emoji.to_string()).unwrap_or_default();
    let next = StatusMessage::of(&text, &emoji);
    let after = if next.is_some() { clear_after } else { 0 };
    let clears_at = (after > 0).then(|| cx.background_executor().now() + Duration::from_secs(u64::from(after)));
    model.live.presence.own.update(cx, |o, cx| o.set_message(next, clears_at, cx));
    fire(
        "set_status_message",
        api::presence::set_status_message(api::presence::SetStatusMessageArgs { text, emoji, clear_after: after }),
        cx,
    );
}

/// Update our current live activity (optimistic; central broadcasts to watchers and our other devices).
pub fn set_activity(activity: Option<UserActivity>, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let payload = activity.as_ref().map(UserActivity::to_payload);
    model.live.presence.own.update(cx, |o, cx| o.set_activity(activity, cx));
    fire("set_activity", api::presence::set_activity(api::presence::SetActivityArgs { activity: payload }), cx);
}

/// Push the user's Activity Presence settings to the core supervisor.
pub fn sync_activity_config(settings: &decibell_core::config::AppSettings, cx: &mut App) {
    let config = decibell_core::activity::ActivityConfig::from_settings(settings);
    fire("update_activity_config", api::presence::update_activity_config(config), cx);
}

/// List currently running non-system applications for Settings → Activity's "Add Game" picker.
pub fn list_running_apps() -> LocalBoxFuture<'static, Result<Vec<decibell_core::activity::RunningApp>, UiError>> {
    Box::pin(async move { core(api::presence::list_running_apps()).await })
}

/// A view shows these users: watch them while it does. Pair with [`release`].
pub fn retain(uids: impl IntoIterator<Item = Uid>, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    model.live.presence.interest.update(cx, |i, cx| i.retain(uids, cx));
}

pub fn release(uids: impl IntoIterator<Item = Uid>, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    model.live.presence.interest.update(cx, |i, cx| i.release(uids, cx));
}

/// The idle source the core offers: Wayland's `ext-idle-notify` and GNOME's IdleMonitor,
/// the screensaver's lock flag; "unsupported" on X11, Windows and macOS, where the app
/// supplies its own source.
///
/// On Wayland the core's watcher **pushes** the compositor's `idled` / `resumed` for the
/// threshold it was subscribed with (`SystemIdleChanged`, which the router hands to
/// `AutoAway::pushed`): the first read for a threshold subscribes with it, so a new threshold
/// re-subscribes, and the source then reports [`IdleSource::pushes_resume`] and `AutoAway`
/// keeps no timer. Where the core can't push (GNOME: no `ext-idle-notify`), its answer carries
/// no idle duration and `AutoAway` re-reads one threshold later (see its module doc).
#[derive(Default)]
pub struct CoreIdleSource {
    /// The threshold (seconds) the core's watcher was last subscribed with, and whether it
    /// pushes for it.
    subscribed: std::rc::Rc<std::cell::Cell<Option<(u32, bool)>>>,
}

impl CoreIdleSource {
    pub fn new() -> Self {
        Self::default()
    }
}

impl IdleSource for CoreIdleSource {
    fn read(&self, threshold: Duration) -> LocalBoxFuture<'static, IdleReading> {
        let threshold_seconds = threshold.as_secs().min(u64::from(u32::MAX)) as u32;
        let subscribed = self.subscribed.clone();
        Box::pin(async move {
            if subscribed.get().map(|(at, _)| at) != Some(threshold_seconds) {
                let args = api::presence::SystemIdleArgs { threshold_seconds };
                let pushes = core(api::presence::subscribe_system_idle(args)).await.unwrap_or(false);
                subscribed.set(Some((threshold_seconds, pushes)));
            }
            match core(api::presence::system_idle_state(api::presence::SystemIdleArgs { threshold_seconds })).await.as_deref() {
                Ok("idle") => IdleReading::Idle,
                Ok("active") => IdleReading::Active { idle_for: None },
                Ok("locked") => IdleReading::Locked,
                _ => IdleReading::Unsupported,
            }
        })
    }

    fn pushes_resume(&self) -> bool {
        self.subscribed.get().is_some_and(|(_, pushes)| pushes)
    }
}
