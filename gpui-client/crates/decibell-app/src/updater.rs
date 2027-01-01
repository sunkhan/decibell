//! The updater (`decibell_release::update`) in the app: `update.ts` and its IPC glue.
//!
//! - **State**: every state the updater reaches lands in the model's `UpdateStore` (Settings →
//!   About, the user panel's chip), with the mode and this build's version.
//! - **When**: once, [`decibell_release::update::FIRST_CHECK_DELAY`] after the main window's
//!   first frame (`kickoffInitialCheck`), then every [`decibell_release::update::RECHECK_EVERY`]
//!   (30 minutes) after each check ends, and on "Check now" / "Try again"; a single GPUI one-shot
//!   timer (re-arming cancels the previous one); on system wake (`App::on_system_wake`), re-armed
//!   from the wall-clock time the last check ended (after [`decibell_release::update::WAKE_CHECK_DELAY`]
//!   if the interval has passed); never while a check runs; a check that fails and that a wake
//!   interrupted or that began within 2 minutes after one is tried once more after the wake delay
//!   (one retry per wake); a timer that fires long past its deadline, the machine having slept
//!   through it, counts as a wake; never in a disabled (development) build.
//!   The rules are [`decibell_release::update::Schedule`]'s, unit-tested there.
//! - **What About shows**: an automatic check doesn't replace a result already shown with
//!   "Checking…", and its error doesn't hide an update already found (logged instead).
//! - **Restart** (About's button, the chip): asks first while files upload (the quit guard, as
//!   Electron's `before-quit`), then the window closes, the core shuts down, and this version starts
//!   again with `--apply-update` alone (never this start's arguments: an old `decibell://` link
//!   would open again; electron-updater restarts with none), which applies the staged update with a
//!   trial start (`boot::apply_staged_update`, `decibell_release::apply`). A staged update is also
//!   applied at the next start without Restart (electron-updater installs at quit).
//! - **A version that didn't start** (`failed.json`): About says so beside the status until About
//!   has been opened once (the first check's states don't replace it).
//! - **Open release page**: the feed's release in the browser.
//!
//! The check runs on the updater's own thread; its states come back over a channel that wakes the
//! UI thread once per state and closes when the check ends. Between checks only the single
//! one-shot timer sleeps; nothing runs at rest.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use decibell_model::live::calls::CallStatus;
use decibell_model::live::e2ee::E2eeStatus;
use decibell_model::stores::community::ChannelKind;
use decibell_model::stores::permissions::{has_bits, perm};
use decibell_model::stores::update::{UpdateChannel, UpdateMode, UpdateStatus, UpdateStore};
use decibell_model::{ChannelId, Model, ServerId};
use decibell_release::apply::{Failed, Staged, VoiceRejoin};
use decibell_release::update::{self, Channel, Mode, Schedule, Settings, Status, TimerFired, Updater};
use decibell_settings::{SettingsHooks, UpdateHooks};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, Placed, Placement, motion, title_tooltip};
use futures::StreamExt as _;
use gpui::{
    Animation, AnimationExt as _, AnyElement, AnyView, AnyWindowHandle, App, ClickEvent, Context, Entity, Global,
    IntoElement, MouseButton, Render, SharedString, Subscription, Task, Window, div, prelude::*, px,
};

/// Restart was asked for: after the event loop, start again to apply.
static RESTART: AtomicBool = AtomicBool::new(false);

pub fn update_dir(profile: &Path) -> PathBuf {
    profile.join("update")
}

struct Installed {
    updater: Updater,
    store: Entity<UpdateStore>,
    /// The profile's update directory (`failed.json`).
    dir: PathBuf,
    /// The single pending automatic-check timer (replacing it cancels the previous one).
    timer: Option<Task<()>>,
    /// When the automatic checks run: the timer's deadline, the checks under way and ended, wakes.
    schedule: Schedule,
    _wake: Subscription,
}

impl Global for Installed {}

fn model_channel(channel: Channel) -> UpdateChannel {
    match channel {
        Channel::Stable => UpdateChannel::Stable,
        Channel::Beta => UpdateChannel::Beta,
    }
}

fn release_channel(channel: UpdateChannel) -> Channel {
    match channel {
        UpdateChannel::Stable => Channel::Stable,
        UpdateChannel::Beta => Channel::Beta,
    }
}

fn model_mode(mode: Mode) -> UpdateMode {
    match mode {
        Mode::SelfUpdate => UpdateMode::SelfUpdate,
        Mode::NotifyOnly => UpdateMode::NotifyOnly,
        Mode::Disabled => UpdateMode::Disabled,
    }
}

fn model_status(status: Status) -> UpdateStatus {
    match status {
        Status::Idle => UpdateStatus::Idle,
        Status::Checking => UpdateStatus::Checking,
        Status::NotAvailable { checked_at } => UpdateStatus::NotAvailable { checked_at },
        Status::Available { version } => UpdateStatus::Available { version: version.into() },
        Status::Downloading { pct, version } => UpdateStatus::Downloading { pct, version: version.into() },
        Status::Downloaded { version } => UpdateStatus::Downloaded { version: version.into() },
        Status::Error { message } => UpdateStatus::Error { message: message.into() },
    }
}

/// Wires the updater to the model and Settings, and schedules the first check after `window`'s
/// first frame. `trial`: this start supervises nothing but was started on trial by the previous
/// version, which waits for the first frame to be on screen; once accepted, OS autostart sync is
/// enabled if `enable_autostart_on_trial` is true.
pub fn install(
    model: &Model,
    profile: &Path,
    trial: Option<String>,
    enable_autostart_on_trial: bool,
    window: AnyWindowHandle,
    cx: &mut App,
) {
    let default_channel = decibell_release::version::Version::parse(crate::VERSION)
        .map(|v| Channel::default_for_version(&v))
        .unwrap_or(Channel::Stable);
    let channel = model
        .settings
        .read(cx)
        .get()
        .update_channel
        .as_deref()
        .and_then(Channel::parse)
        .unwrap_or(default_channel);
    let updater = Updater::new(Settings::for_profile_channel(profile, channel));
    let mode = updater.mode();
    log::info!("[update] mode={mode:?}, channel={channel:?}, version={}", crate::VERSION);
    let dir = update_dir(profile);
    // A version that didn't start: said in About beside the status (which the first check goes on
    // to fill) until About has shown it once.
    let notice = Failed::read(&dir).filter(|f| !f.shown).map(|failed| {
        SharedString::from(format!("Version {} didn't start ({}), so {} was kept.", failed.version, failed.reason, crate::VERSION))
    });
    let store = model.update.clone();
    marker(&UpdateStatus::Idle);
    if let Some(notice) = &notice {
        notice_marker(notice);
    }
    store.update(cx, |u, cx| {
        u.set(UpdateStatus::Idle, model_mode(mode), crate::VERSION.into(), cx);
        u.set_channel(model_channel(channel), cx);
        u.set_failed_notice(notice, cx);
    });
    let wake = cx.on_system_wake(on_wake);
    let schedule = Schedule::new(recheck_every(), wake_check_delay());
    let now_secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let pending_rejoin = VoiceRejoin::take(&dir, now_secs);
    cx.set_global(Installed { updater, store, dir, timer: None, schedule, _wake: wake });
    SettingsHooks::set_update_hooks(Rc::new(Hooks), cx);
    cx.on_action(|_: &decibell_shell::RestartToUpdate, cx| quit_and_install(cx));
    if let Some(rejoin) = pending_rejoin {
        schedule_voice_rejoin(model, rejoin, cx);
    }

    let _ = window.update(cx, |_, window, _| {
        after_first_frame(window, 0, move |cx| {
            if let Some(pipe) = &trial {
                decibell_release::apply::report_started(pipe);
                if enable_autostart_on_trial {
                    decibell_platform::enable_autostart(cx);
                }
            }
            if mode != Mode::Disabled {
                let should_arm = cx.try_global::<Installed>().is_some_and(|i| {
                    i.timer.is_none() && !i.schedule.has_checked() && !i.updater.busy()
                });
                if should_arm {
                    arm(first_check_delay(), cx);
                }
            }
        })
    });
}

/// Runs `then` once the window's first frame was presented (a next-frame callback after a
/// present, as `crate::video` and the perf marker do).
fn after_first_frame(window: &Window, attempt: u32, then: impl FnOnce(&mut App) + 'static) {
    window.on_next_frame(move |window, cx| {
        if window.frames_presented() == 0 && attempt < 8 {
            after_first_frame(window, attempt + 1, then);
            return;
        }
        then(cx);
    });
}

fn first_check_delay() -> Duration {
    // The release tests (packaging/tests) don't wait 5 s per run.
    #[cfg(feature = "dev")]
    if let Some(ms) = std::env::var("DECIBELL_TEST_UPDATE_DELAY_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    update::FIRST_CHECK_DELAY
}

/// The owner's interval (a24 (9)): `RECHECK_EVERY` is `Some` by his decision, checked at compile time.
const EVERY: Duration = match update::RECHECK_EVERY {
    Some(every) => every,
    None => panic!("a24 (9): the update check repeats while the client runs"),
};

fn recheck_every() -> Duration {
    #[cfg(feature = "dev")]
    if let Some(ms) = std::env::var("DECIBELL_TEST_UPDATE_RECHECK_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    EVERY
}

fn wake_check_delay() -> Duration {
    #[cfg(feature = "dev")]
    if let Some(ms) = std::env::var("DECIBELL_TEST_UPDATE_WAKE_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    update::WAKE_CHECK_DELAY
}

/// Development builds under the release tests: each state on stdout, for the test to follow.
fn marker(status: &UpdateStatus) {
    #[cfg(feature = "dev")]
    if std::env::var_os("DECIBELL_TEST_UPDATE_ORIGIN").is_some() {
        println!("decibell: update {status:?}");
    }
    #[cfg(not(feature = "dev"))]
    let _ = status;
}

/// Development builds under the release tests: each arming of the automatic-check timer (its own
/// prefix, so that the states the tests follow stay as they were).
fn timer_marker(after: Duration) {
    #[cfg(feature = "dev")]
    if std::env::var_os("DECIBELL_TEST_UPDATE_ORIGIN").is_some() {
        println!("decibell: update-timer {} ms", after.as_millis());
    }
    #[cfg(not(feature = "dev"))]
    let _ = after;
}

/// Development builds under the release tests: the failed-start notice and its being seen.
fn notice_marker(text: &str) {
    #[cfg(feature = "dev")]
    if std::env::var_os("DECIBELL_TEST_UPDATE_ORIGIN").is_some() {
        println!("decibell: update notice {text:?}");
    }
    #[cfg(not(feature = "dev"))]
    let _ = text;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Origin {
    Timer,
    User,
}

/// The single one-shot timer: a check `after` from now (replaces and cancels any pending timer).
fn arm(after: Duration, cx: &mut App) {
    if !cx.has_global::<Installed>() {
        return;
    }
    timer_marker(after);
    let timer = cx.background_executor().timer(after);
    let task = cx.spawn(async move |cx| {
        timer.await;
        cx.update(timed_check);
    });
    let installed = cx.global_mut::<Installed>();
    installed.schedule.armed(SystemTime::now(), after);
    installed.timer = Some(task);
}

/// The timer fired: check for updates (even when a download already waits for Restart, so a newer
/// release in the same channel supersedes it cleanly) unless the machine slept through the
/// deadline (the check waits for the network: [`Schedule::timer_fired`]).
fn timed_check(cx: &mut App) {
    if !cx.has_global::<Installed>() {
        return;
    }
    match cx.global_mut::<Installed>().schedule.timer_fired(SystemTime::now()) {
        TimerFired::Check => check_from(Origin::Timer, cx),
        TimerFired::Rearm(after) => {
            log::info!("[update] the timer fired long past its deadline (asleep): checking in {} s", after.as_secs());
            arm(after, cx)
        }
    }
}

/// System wake (and `dev.rs`'s `update-wake`): re-arm the single timer from the wall-clock time
/// the last check ended, since Linux's monotonic timer doesn't advance while suspended; the check
/// that wake concerns gets one retry if it fails ([`Schedule::woke`], [`Schedule::check_ended`]).
pub(crate) fn on_wake(cx: &mut App) {
    let Some(installed) = cx.try_global::<Installed>() else { return };
    if installed.updater.mode() == Mode::Disabled {
        return;
    }
    match cx.global_mut::<Installed>().schedule.woke(SystemTime::now()) {
        Some(after) => {
            log::info!("[update] woke: the next automatic check in {} s", after.as_secs());
            arm(after, cx);
        }
        None => log::info!("[update] woke during a check: if it fails, it is tried once more after the wake delay"),
    }
}

/// "Check now": a check unless one runs; its states go to the store as they come.
fn check(cx: &mut App) {
    check_from(Origin::User, cx);
}

/// What a check's state does to the store: `None` leaves what it shows. An automatic check doesn't
/// replace a result already shown with "Checking…" (About would flicker on every check), keeps an
/// already-downloaded update steady while silently downloading a newer one in the background, and
/// its error doesn't hide an update already found (rule 6: the error is only logged). The person's
/// own check shows everything, and so does the first check after the start (About shows nothing yet).
fn shown(origin: Origin, previous: &UpdateStatus, status: UpdateStatus) -> Option<UpdateStatus> {
    if origin == Origin::User {
        return Some(status);
    }
    let downloaded = matches!(previous, UpdateStatus::Downloaded { .. });
    let found = downloaded || matches!(previous, UpdateStatus::Available { .. });
    let settled = found || matches!(previous, UpdateStatus::NotAvailable { .. } | UpdateStatus::Error { .. });
    match status {
        UpdateStatus::Checking if settled => None,
        // Keep the "Update ready" UI steady while a background check fetches a newer version;
        // transition only once the newer version is verified and staged (and skip no-op repeats).
        UpdateStatus::Available { .. } | UpdateStatus::Downloading { .. } if downloaded => None,
        UpdateStatus::Downloaded { .. } if &status == previous => None,
        UpdateStatus::Error { message } if found => {
            log::warn!("[update] scheduled check failed: {message}");
            None
        }
        other => Some(other),
    }
}

fn check_from(origin: Origin, cx: &mut App) {
    let Some(installed) = cx.try_global::<Installed>() else { return };
    let previous = installed.store.read(cx).status.clone();
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<Status>();
    let started = installed.updater.check(Box::new(move |status| {
        let _ = tx.unbounded_send(status);
    }));
    if !started {
        // A timed check behind one under way: that one arms the timer when it ends. One whose
        // thread could not start: the timer goes again, so the checks don't stop.
        let busy = installed.updater.busy();
        if origin == Origin::Timer
            && let Some(after) = installed.schedule.check_refused(busy)
        {
            log::warn!("[update] the scheduled check could not start");
            arm(after, cx);
        }
        return;
    }
    log::info!("[update] checking ({})", if origin == Origin::Timer { "automatic" } else { "asked" });
    let store = installed.store.clone();
    let updater = installed.updater.clone();
    let installed = cx.global_mut::<Installed>();
    installed.timer = None;
    installed.schedule.check_started(SystemTime::now());
    cx.spawn(async move |cx| {
        let mut failed = false;
        while let Some(status) = rx.next().await {
            failed = matches!(status, Status::Error { .. });
            let Some(status) = shown(origin, &previous, model_status(status)) else { continue };
            marker(&status);
            let notes = updater.notes().map(SharedString::from);
            cx.update(|cx| {
                store.update(cx, |u, cx| {
                    let (mode, version) = (u.mode, u.current_version.clone());
                    u.set(status, mode, version, cx);
                    u.set_notes(notes, cx);
                })
            });
        }
        // The check is over (the updater dropped its end).
        cx.update(|cx| {
            if cx.has_global::<Installed>() {
                let after = cx.global_mut::<Installed>().schedule.check_ended(SystemTime::now(), failed);
                log::info!("[update] the check {}; the next automatic one in {} s", if failed { "failed" } else { "ended" }, after.as_secs());
                arm(after, cx);
            }
        });
    })
    .detach();
}

/// Wait up to this long after an update restart for sign-in, E2EE keys, and the target
/// community connection to settle before giving up on automatic voice rejoin.
const VOICE_REJOIN_TIMEOUT: Duration = Duration::from_secs(60);

struct PendingVoiceRejoin {
    target: VoiceRejoin,
    _subs: Vec<Subscription>,
    _timeout: Task<()>,
}

impl Global for PendingVoiceRejoin {}

/// Persist the currently connected voice channel (if any) right before restarting for an update.
fn save_voice_rejoin(cx: &App) {
    let Some(installed) = cx.try_global::<Installed>() else { return };
    let dir = &installed.dir;
    let Some(model) = cx.try_global::<Model>() else {
        VoiceRejoin::clear(dir);
        return;
    };
    let uid = model.auth.read(cx).uid;
    let (connected, muted, deafened) = {
        let s = model.live.voice.session.read(cx);
        (s.connected(), s.muted, s.deafened)
    };
    let Some((server, channel)) = connected else {
        VoiceRejoin::clear(dir);
        return;
    };
    let server_id = server.wire();
    if uid <= 0 || server_id.is_empty() || channel.is_empty() {
        VoiceRejoin::clear(dir);
        return;
    }
    let saved_at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    log::info!(
        "[update] saving voice rejoin for server={} channel={} (muted={}, deafened={})",
        server_id,
        channel,
        muted,
        deafened
    );
    VoiceRejoin {
        uid,
        server_id,
        channel_id: channel.to_string(),
        muted,
        deafened,
        mic_persisted: true,
        saved_at,
    }
    .write(dir);
}

/// Watch startup stores and automatically reconnect to `rejoin`'s voice channel and open that
/// server + voice view as soon as sign-in, E2EE keys, and the community connection are ready.
fn schedule_voice_rejoin(model: &Model, target: VoiceRejoin, cx: &mut App) {
    log::info!(
        "[update] armed voice rejoin for server={} channel={}",
        target.server_id,
        target.channel_id
    );
    let subs = vec![
        cx.observe(&model.auth, |_, cx| try_voice_rejoin(cx)),
        cx.observe(&model.connections, |_, cx| try_voice_rejoin(cx)),
        cx.observe(&model.live.e2ee, |_, cx| try_voice_rejoin(cx)),
        cx.observe(&model.live.voice.session, |_, cx| try_voice_rejoin(cx)),
        cx.observe(&model.live.calls, |_, cx| try_voice_rejoin(cx)),
    ];
    let timeout = cx.spawn(async move |cx| {
        cx.background_executor().timer(VOICE_REJOIN_TIMEOUT).await;
        cx.update(|cx| {
            if cx.try_global::<PendingVoiceRejoin>().is_some() {
                log::info!("[update] voice rejoin timed out; giving up");
                cx.remove_global::<PendingVoiceRejoin>();
            }
        });
    });
    cx.set_global(PendingVoiceRejoin { target, _subs: subs, _timeout: timeout });
    try_voice_rejoin(cx);
}

fn try_voice_rejoin(cx: &mut App) {
    let Some(target) = cx.try_global::<PendingVoiceRejoin>().map(|p| p.target.clone()) else {
        return;
    };
    let Some(model) = cx.try_global::<Model>().cloned() else {
        cx.remove_global::<PendingVoiceRejoin>();
        return;
    };
    let in_voice_or_call = {
        let s = model.live.voice.session.read(cx);
        s.connected().is_some()
            || s.call_peer.is_some()
            || model.live.calls.read(cx).status != CallStatus::Idle
    };
    if in_voice_or_call {
        log::info!("[update] cancelling voice rejoin: already in voice or a call");
        cx.remove_global::<PendingVoiceRejoin>();
        return;
    }
    let uid = model.auth.read(cx).uid;
    if uid == 0 {
        return;
    }
    if uid != target.uid {
        log::info!("[update] cancelling voice rejoin: signed in as a different account");
        cx.remove_global::<PendingVoiceRejoin>();
        return;
    }
    match model.live.e2ee.read(cx).status {
        E2eeStatus::Ready => {}
        E2eeStatus::NotSetUp => {
            log::info!("[update] cancelling voice rejoin: E2EE is not set up");
            cx.remove_global::<PendingVoiceRejoin>();
            return;
        }
        E2eeStatus::Unavailable | E2eeStatus::Locked => return,
    }
    let server = ServerId::from_wire(&target.server_id);
    if server.is_none() || !model.connections.read(cx).is_connected(server) {
        return;
    }
    let channel_id = ChannelId::from(target.channel_id.clone());
    let channel = model
        .community(server, cx)
        .and_then(|c| c.channels.read(cx).get(&channel_id).cloned());
    let Some(channel) = channel else {
        log::info!(
            "[update] cancelling voice rejoin: channel {} no longer exists on server {}",
            target.channel_id,
            target.server_id
        );
        cx.remove_global::<PendingVoiceRejoin>();
        return;
    };
    if channel.kind != ChannelKind::Voice {
        log::info!("[update] cancelling voice rejoin: channel {} is not a voice channel", target.channel_id);
        cx.remove_global::<PendingVoiceRejoin>();
        return;
    }
    if channel.my_permissions != 0 && !has_bits(channel.my_permissions, perm::CONNECT_VOICE) {
        log::info!("[update] cancelling voice rejoin: missing CONNECT_VOICE permission on {}", target.channel_id);
        cx.remove_global::<PendingVoiceRejoin>();
        return;
    }

    cx.remove_global::<PendingVoiceRejoin>();
    let muted = target.muted;
    let deafened = target.deafened;
    let mic_persisted = target.mic_persisted;
    let (cur_muted, cur_deafened) = {
        let s = model.live.voice.session.read(cx);
        (s.muted, s.deafened)
    };
    let legacy_deafen = !mic_persisted && deafened && !cur_deafened;
    let legacy_mute = !mic_persisted && !deafened && muted && !cur_muted;
    cx.defer(move |cx| {
        log::info!(
            "[update] rejoining voice channel {} on server {} (muted={}, deafened={}, mic_persisted={})",
            channel_id,
            server.wire(),
            cur_muted || legacy_mute || legacy_deafen,
            cur_deafened || legacy_deafen,
            mic_persisted,
        );
        if legacy_deafen || legacy_mute {
            // Upgrading from a build that didn't persist self mute/deafen in config.json:
            // apply and await the saved mic state before joining so the join packet carries it.
            cx.spawn(async move |cx| {
                if legacy_deafen {
                    let _ = decibell_core::api::voice::set_voice_deafen(
                        decibell_core::api::voice::SetVoiceDeafenArgs { deafened: true },
                    )
                    .await;
                } else if legacy_mute {
                    let _ = decibell_core::api::voice::set_voice_mute(
                        decibell_core::api::voice::SetVoiceMuteArgs { muted: true },
                    )
                    .await;
                }
                cx.update(|cx| {
                    decibell_model::actions::servers::open_server(server, cx);
                    decibell_model::actions::voice::click_voice_channel(server, channel_id, cx);
                });
            })
            .detach();
        } else {
            decibell_model::actions::servers::open_server(server, cx);
            decibell_model::actions::voice::click_voice_channel(server, channel_id, cx);
        }
    });
}

/// `quitAndInstall()`: only a self-updating install with a download ready. It quits as
/// `app.quit()` does, through `before-quit`: while files upload the quit guard asks first, and
/// "Keep uploading" calls the restart off.
fn quit_and_install(cx: &mut App) {
    let Some(installed) = cx.try_global::<Installed>() else { return };
    let ready = matches!(installed.store.read(cx).status, UpdateStatus::Downloaded { .. });
    if installed.updater.mode() != Mode::SelfUpdate || !ready {
        return;
    }
    let restart = |cx: &mut App| {
        log::info!("[update] restarting to apply the update");
        save_voice_rejoin(cx);
        RESTART.store(true, Ordering::Release);
    };
    match decibell_platform::quit_guard(cx) {
        Some(guard) => guard.update(cx, |g, cx| g.quit_app(restart, cx)),
        None => {
            restart(cx);
            cx.quit();
        }
    }
}

pub(crate) fn open_release_page(cx: &mut App) {
    if let Some(installed) = cx.try_global::<Installed>() {
        let page: SharedString = installed.updater.release_page().into();
        decibell_ui::open_external(&page, cx);
    }
}

fn set_channel(channel: UpdateChannel, cx: &mut App) {
    if let Some(model) = cx.try_global::<Model>().cloned() {
        model.settings.update(cx, |s, cx| {
            s.change(|v| v.update_channel = Some(channel.as_setting().to_string()), cx);
        });
        model.update.update(cx, |u, cx| u.set_channel(channel, cx));
    }
    let changed = cx
        .try_global::<Installed>()
        .is_some_and(|i| i.updater.set_channel(release_channel(channel)));
    if changed {
        log::info!("[update] switched channel to {:?}; checking", channel);
        check(cx);
    }
}

struct Hooks;

impl UpdateHooks for Hooks {
    fn check(&self, cx: &mut App) {
        check(cx);
    }

    fn quit_and_install(&self, cx: &mut App) {
        quit_and_install(cx);
    }

    fn open_release_page(&self, cx: &mut App) {
        open_release_page(cx);
    }

    fn set_channel(&self, channel: UpdateChannel, cx: &mut App) {
        set_channel(channel, cx);
    }

    /// About showed the failed-start notice: it was read, so the next start won't show it again
    /// (this run keeps it on screen).
    fn failed_notice_seen(&self, cx: &mut App) {
        let Some(installed) = cx.try_global::<Installed>() else { return };
        if let Some(failed) = Failed::read(&installed.dir).filter(|f| !f.shown) {
            Failed { shown: true, ..failed }.write(&installed.dir);
            #[cfg(feature = "dev")]
            if std::env::var_os("DECIBELL_TEST_UPDATE_ORIGIN").is_some() {
                println!("decibell: update notice seen");
            }
        }
    }
}

/// Cached title-bar update button view (lives alongside Transfers in `Root`).
#[derive(Default)]
struct TitleButtonSlot {
    view: Option<Entity<UpdateTitleButton>>,
}

impl Global for TitleButtonSlot {}

/// Top-bar update icon button next to the Downloads button.
///
/// Hidden while idle/up to date. When an auto-downloaded update is ready, displays an accented
/// restart-to-update icon button plus a dismissible tooltip-like callout anchored below it.
pub fn title_bar_button(cx: &mut App) -> Option<AnyView> {
    if !cx.has_global::<Model>() {
        return None;
    }
    if let Some(view) = cx.try_global::<TitleButtonSlot>().and_then(|s| s.view.clone()) {
        return Some(view.into());
    }
    let view = cx.new(UpdateTitleButton::new);
    cx.default_global::<TitleButtonSlot>().view = Some(view.clone());
    Some(view.into())
}

struct UpdateTitleButton {
    in_fullscreen: bool,
    callout_shown: bool,
    callout_gen: u64,
    _subs: Vec<Subscription>,
}

impl UpdateTitleButton {
    fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let in_fullscreen = model.live.voice.watching.read(cx).fullscreen;
        let subs = vec![
            cx.observe(&model.update, |_, _, cx| cx.notify()),
            cx.observe(&model.live.voice.watching, |this, w, cx| {
                let fs = w.read(cx).fullscreen;
                if this.in_fullscreen != fs {
                    this.in_fullscreen = fs;
                    cx.notify();
                }
            }),
        ];
        Self { in_fullscreen, callout_shown: false, callout_gen: 0, _subs: subs }
    }
}

impl Render for UpdateTitleButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(model) = cx.try_global::<Model>().cloned() else {
            return div().into_any_element();
        };
        let (status, mode, dismissed) = {
            let u = model.update.read(cx);
            (u.status.clone(), u.mode, u.callout_dismissed_version.clone())
        };
        let (version, self_update) = match (status, mode) {
            (UpdateStatus::Downloaded { version }, UpdateMode::SelfUpdate) => (version, true),
            (UpdateStatus::Available { version }, UpdateMode::NotifyOnly) => (version, false),
            _ => {
                self.callout_shown = false;
                return div().into_any_element();
            }
        };

        let theme = cx.theme();
        let accent_fg = if self_update { theme.color_success } else { theme.color_accent_bright };
        let hover_bg = theme.color_surface_active;
        let tip = if self_update {
            format!("Update ready (Decibell {version}) — click to restart")
        } else {
            format!("Decibell {version} is available — click to open release page")
        };
        let icon = if self_update {
            IconName::SettingsRefresh
        } else {
            IconName::ContentTransfersArrow
        };

        let show_callout = self_update && dismissed.as_ref() != Some(&version) && !self.in_fullscreen;
        if show_callout && !self.callout_shown {
            self.callout_gen = self.callout_gen.wrapping_add(1);
        }
        self.callout_shown = show_callout;

        let callout: Option<AnyElement> = show_callout.then(|| {
            let dismiss_version = version.clone();
            let dismiss_model = model.clone();
            let card_border = motion::mix(theme.color_border, theme.color_text_bright, 0.08);
            let restart_fg = motion::mix(theme.color_success, theme.color_text_bright, 0.28);
            let restart_idle = theme.color_success.opacity(0.16);
            let restart_hover = theme.color_success.opacity(0.25);

            let card = div()
                .id("update-titlebar-callout")
                .occlude()
                .relative()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(10.))
                .rounded(px(11.))
                .border_1()
                .border_color(card_border)
                .bg(theme.color_bg_secondary)
                .shadow(theme.shadow_modal.clone())
                .pl(px(10.))
                .pr(px(8.))
                .py(px(8.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex_none()
                        .size(px(28.))
                        .rounded(px(8.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(theme.color_success.opacity(0.12))
                        .border_1()
                        .border_color(theme.color_success.opacity(0.24))
                        .child(Icon::new(IconName::SettingsRefresh).size(px(13.)).color(theme.color_success)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .pr(px(4.))
                        .gap(px(1.))
                        .child(
                            Label::new("Update ready")
                                .font(FontRole::Sans)
                                .size(12.5)
                                .weight(600.)
                                .color(theme.color_text_bright)
                                .nowrap(),
                        )
                        .child(
                            Label::new(SharedString::from(format!("Decibell {version}")))
                                .font(FontRole::Sans)
                                .size(11.)
                                .color(theme.color_text_secondary)
                                .nowrap(),
                        ),
                )
                .child(
                    div()
                        .id("update-callout-restart")
                        .flex_none()
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(px(7.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(restart_idle)
                        .border_1()
                        .border_color(theme.color_success.opacity(0.34))
                        .cursor_pointer()
                        .hover(move |s| s.bg(restart_hover))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(|_: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            window.dispatch_action(Box::new(decibell_shell::RestartToUpdate), cx);
                        })
                        .child(
                            Label::new("Restart")
                                .font(FontRole::Sans)
                                .size(11.5)
                                .weight(600.)
                                .color(restart_fg)
                                .nowrap(),
                        ),
                )
                .child(
                    div()
                        .id("update-callout-dismiss")
                        .group("update-callout-dismiss")
                        .flex_none()
                        .size(px(24.))
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.color_surface_hover))
                        .tooltip(title_tooltip("Dismiss"))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            dismiss_model
                                .update
                                .update(cx, |u, cx| u.dismiss_callout(dismiss_version.clone(), cx));
                        })
                        .child(
                            Icon::new(IconName::SettingsX)
                                .size(px(11.))
                                .color(theme.color_text_muted)
                                .group_hover("update-callout-dismiss", theme.color_text_primary),
                        ),
                );

            let card: AnyElement = if !cx.reduce_motion() {
                card.with_animation(
                    ("update-callout-enter", self.callout_gen),
                    Animation::new(Duration::from_millis(190)).with_easing(motion::POP.easing()),
                    |card, t| card.opacity(t).top(px(-7. * (1. - t))),
                )
                .into_any_element()
            } else {
                card.into_any_element()
            };

            decibell_ui::layer(2, Placed::new(Placement::Attached { above: false, gap: px(7.) }).child(card))
                .into_any_element()
        });

        div()
            .id("update-titlebar-button")
            .group("update-titlebar-button")
            .relative()
            .h_full()
            .w_11()
            .flex()
            .items_center()
            .justify_center()
            .hover(move |s| s.bg(hover_bg))
            .cursor_pointer()
            .tooltip(title_tooltip(tip))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                // Prevent the title bar drag handler from grabbing presses on this button.
                cx.stop_propagation();
            })
            .on_click(move |_: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if self_update {
                    window.dispatch_action(Box::new(decibell_shell::RestartToUpdate), cx);
                } else {
                    open_release_page(cx);
                }
            })
            .child(
                Icon::new(icon)
                    .size(px(14.))
                    .color(theme.color_text_secondary)
                    .group_hover("update-titlebar-button", theme.color_text_primary),
            )
            .child(
                div()
                    .absolute()
                    .right(px(9.))
                    .top(px(5.))
                    .size(px(10.))
                    .rounded_full()
                    .border_2()
                    .border_color(theme.color_bg_titlebar)
                    .bg(accent_fg),
            )
            .children(callout)
            .into_any_element()
    }
}

/// A staged, verified update to apply at this start (self-updating installs only).
/// Before applying, checks the active channel feed for an even newer release so restarts and fresh
/// launches jump straight to the latest version in that channel instead of stepping through an
/// older staged download first.
pub fn staged_to_apply(profile: &Path) -> Option<Staged> {
    if update::mode() != Mode::SelfUpdate {
        return None;
    }
    let dir = update_dir(profile);
    let staged = Staged::read(&dir)?;
    if Failed::is(&dir, &staged.version) {
        Staged::clear(&dir);
        return None;
    }
    if !staged.verify(&dir) {
        log::warn!("[update] the staged {} no longer matches its checksum; dropped", staged.version);
        Staged::clear(&dir);
        return None;
    }
    let channel = decibell_release::version::Version::parse(crate::VERSION)
        .map(|v| Channel::for_profile(profile, &v))
        .unwrap_or(Channel::Stable);
    let settings = Settings::for_profile_channel(profile, channel);
    let staged = update::refresh_staged(&settings, staged);
    if !staged.verify(&dir) {
        log::warn!("[update] the staged {} no longer matches its checksum; dropped", staged.version);
        Staged::clear(&dir);
        return None;
    }
    Some(staged)
}

/// This start's own arguments, for the version that replaces it (its links, `--theme`, …).
pub fn trial_args() -> Vec<OsString> {
    std::env::args_os()
        .skip(1)
        .filter(|a| {
            let s = a.to_string_lossy();
            a != "--apply-update" && !s.starts_with("--update-trial=") && !s.starts_with("-psn_")
        })
        .collect()
}

/// `--apply-update`: the instance that asked for the restart is closing; wait (up to 10 s) until it
/// lets go of the profile's lock.
pub fn wait_for_profile(profile: &Path) {
    let Ok(paths) = decibell_platform::instance::Paths::for_profile(profile) else { return };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let free = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&paths.lock)
            .map(|file| file.try_lock().is_ok())
            .unwrap_or(true);
        if free || Instant::now() > deadline {
            return;
        }
        // A short wait at a restart, not a timer at rest.
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// After the event loop: Restart was pressed, so this version starts again to apply the update,
/// with `--apply-update` and nothing else: this start's own arguments (a `decibell://` link it was
/// opened with, a `--hotkey`) were for this start, and electron-updater restarts with none.
pub fn relaunch_if_requested() {
    if !RESTART.load(Ordering::Acquire) {
        return;
    }
    // An AppImage restarts from its file (the running executable lives in its mount).
    let exe = std::env::var_os("APPIMAGE").map(PathBuf::from).filter(|p| p.is_file()).or_else(|| std::env::current_exe().ok());
    let Some(exe) = exe else { return };
    #[cfg(feature = "dev")]
    if std::env::var_os("DECIBELL_TEST_UPDATE_ORIGIN").is_some() {
        println!("decibell: update relaunch {:?}", [decibell_release::apply::APPLY_ARG]);
    }
    match std::process::Command::new(&exe).arg(decibell_release::apply::APPLY_ARG).spawn() {
        Ok(_) => log::info!("[update] started {} to apply the update", exe.display()),
        Err(e) => log::error!("[update] couldn't start {} again: {e}", exe.display()),
    }
}

/// `--create-shortcut <path>`: the installer's Start menu shortcut with the app's AppUserModelID.
pub fn create_shortcut(link: &str) -> ExitCode {
    #[cfg(windows)]
    {
        let Ok(exe) = std::env::current_exe() else { return ExitCode::from(1) };
        match decibell_release::win::create_shortcut(Path::new(link), &exe, decibell_release::APP_USER_MODEL_ID, "Decibell") {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("decibell: --create-shortcut {link}: {e}");
                ExitCode::from(1)
            }
        }
    }
    #[cfg(not(windows))]
    {
        eprintln!("decibell: --create-shortcut ({link}) is the Windows installer's");
        ExitCode::from(2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn available() -> UpdateStatus {
        UpdateStatus::Available { version: "9.9.9".into() }
    }

    fn error() -> UpdateStatus {
        UpdateStatus::Error { message: "the update feed: connection refused".into() }
    }

    /// Rule 6 (a24 (9)): an automatic check that fails leaves an update already found on screen
    /// (notify-only's "available", self-update's "downloaded"); the person's own check, or an
    /// automatic one with nothing found before, shows its error.
    #[test]
    fn a_timed_checks_error_keeps_the_update_already_found() {
        let downloaded = UpdateStatus::Downloaded { version: "9.9.9".into() };
        assert_eq!(shown(Origin::Timer, &available(), error()), None);
        assert_eq!(shown(Origin::Timer, &downloaded, error()), None);
        assert_eq!(shown(Origin::User, &available(), error()), Some(error()));
        let up_to_date = UpdateStatus::NotAvailable { checked_at: 1 };
        assert_eq!(shown(Origin::Timer, &up_to_date, error()), Some(error()));
        assert_eq!(shown(Origin::Timer, &UpdateStatus::Idle, error()), Some(error()));
        // What the check finds still shows: a newer version, or that there is none.
        let newer = UpdateStatus::Available { version: "9.9.10".into() };
        assert_eq!(shown(Origin::Timer, &available(), newer.clone()), Some(newer));
        let checked = UpdateStatus::NotAvailable { checked_at: 2 };
        assert_eq!(shown(Origin::Timer, &up_to_date, checked.clone()), Some(checked));
    }

    /// An automatic check doesn't put "Checking…" over a result About already shows (no flicker
    /// every 6 hours); the first check after the start and the person's own checks do show it.
    #[test]
    fn a_timed_check_doesnt_replace_a_shown_result_with_checking() {
        for previous in [UpdateStatus::NotAvailable { checked_at: 1 }, available(), error(), UpdateStatus::Downloaded { version: "9.9.9".into() }] {
            assert_eq!(shown(Origin::Timer, &previous, UpdateStatus::Checking), None, "{previous:?}");
            assert_eq!(shown(Origin::User, &previous, UpdateStatus::Checking), Some(UpdateStatus::Checking), "{previous:?}");
        }
        assert_eq!(shown(Origin::Timer, &UpdateStatus::Idle, UpdateStatus::Checking), Some(UpdateStatus::Checking));
        // A download the check starts shows its progress when nothing is downloaded yet.
        let downloading = UpdateStatus::Downloading { pct: 10., version: "9.9.10".into() };
        assert_eq!(shown(Origin::Timer, &UpdateStatus::NotAvailable { checked_at: 1 }, downloading.clone()), Some(downloading.clone()));
        // While a downloaded update already waits for Restart, a background upgrade stays steady
        // during Available/Downloading and switches cleanly once the newer version is Downloaded.
        let downloaded = UpdateStatus::Downloaded { version: "9.9.9".into() };
        assert_eq!(shown(Origin::Timer, &downloaded, UpdateStatus::Available { version: "9.9.10".into() }), None);
        assert_eq!(shown(Origin::Timer, &downloaded, downloading), None);
        assert_eq!(shown(Origin::Timer, &downloaded, downloaded.clone()), None);
        let newer_downloaded = UpdateStatus::Downloaded { version: "9.9.10".into() };
        assert_eq!(shown(Origin::Timer, &downloaded, newer_downloaded.clone()), Some(newer_downloaded));
    }
}
