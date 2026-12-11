//! Activity Presence supervisor & arbiter ("Playing {game}", "Listening to {track}",
//! external Rich Presence IPC).
//!
//! Architecture:
//! - Three independent sources feed a single deterministic arbiter:
//!     `IPC (Native or Discord-compat) > Game Detection > Music / Media`
//! - Master toggle (`activity_enabled`) and `Invisible` status immediately clear activity
//!   and shut down scanners/watchers so zero timers or listeners run while disabled.
//! - Deduplicated sends to Central (`SET_ACTIVITY_REQ`) only fire when the resolved
//!   `Option<UserActivity>` actually changes.

pub mod games;
pub mod games_db;
#[cfg(target_os = "linux")]
mod games_linux;
#[cfg(target_os = "windows")]
mod games_win;
pub mod ipc;
pub mod media;
#[cfg(target_os = "linux")]
mod media_linux;
#[cfg(target_os = "windows")]
mod media_win;
pub mod steam;

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::config::{AppSettings, RegisteredGame};
use crate::net::proto::UserActivity;

use self::games::GameDetector;
use self::ipc::{spawn_ipc_listener, IpcProtocol};
use self::media::{spawn_media_watcher, MediaSnapshot};

/// One currently running non-system application returned for Settings → Activity's "Add Game" picker.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningApp {
    pub exe_key: String,
    pub display_name: String,
    pub exe_path: String,
    pub already_detected: bool,
}

/// Runtime snapshot of the user's activity presence settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityConfig {
    pub enabled: bool,
    pub games_enabled: bool,
    pub media_enabled: bool,
    pub ipc_enabled: bool,
    pub discord_ipc_compat: bool,
    pub media_allow_browsers: bool,
    pub registered_games: Vec<RegisteredGame>,
}

impl Default for ActivityConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            games_enabled: true,
            media_enabled: true,
            ipc_enabled: true,
            discord_ipc_compat: false,
            media_allow_browsers: false,
            registered_games: Vec::new(),
        }
    }
}

impl ActivityConfig {
    pub fn from_settings(s: &AppSettings) -> Self {
        Self {
            enabled: s.activity_enabled,
            games_enabled: s.activity_games_enabled,
            media_enabled: s.activity_media_enabled,
            ipc_enabled: s.activity_ipc_enabled,
            discord_ipc_compat: s.activity_discord_ipc_compat,
            media_allow_browsers: s.activity_media_allow_browsers,
            registered_games: s.registered_games.clone(),
        }
    }
}

/// Pure priority arbiter: `Native IPC > Discord IPC > Game > Media`.
#[derive(Default, Debug, Clone)]
pub struct ActivityArbiter {
    pub native_ipc: Option<UserActivity>,
    pub discord_ipc: Option<UserActivity>,
    pub game: Option<UserActivity>,
    pub media: Option<MediaSnapshot>,
}

impl ActivityArbiter {
    pub fn resolve(&self, cfg: &ActivityConfig, hidden: bool) -> Option<UserActivity> {
        if !cfg.enabled || hidden {
            return None;
        }
        if cfg.ipc_enabled {
            if let Some(act) = &self.native_ipc {
                return Some(act.clone());
            }
            if cfg.discord_ipc_compat {
                if let Some(act) = &self.discord_ipc {
                    return Some(act.clone());
                }
            }
        }
        if cfg.games_enabled {
            if let Some(act) = &self.game {
                return Some(act.clone());
            }
        }
        if cfg.media_enabled {
            if let Some(snap) = &self.media {
                if let Some(act) = snap.to_activity(cfg.media_allow_browsers) {
                    return Some(act);
                }
            }
        }
        None
    }
}

pub(crate) fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Clone, PartialEq, Eq)]
struct SupervisorState {
    signed_in: bool,
    hidden: bool,
    config: ActivityConfig,
}

struct SupervisorSlot {
    tx: watch::Sender<SupervisorState>,
    task: Option<JoinHandle<()>>,
}

static SUPERVISOR: OnceLock<Mutex<SupervisorSlot>> = OnceLock::new();

fn slot() -> &'static Mutex<SupervisorSlot> {
    SUPERVISOR.get_or_init(|| {
        let initial = SupervisorState {
            signed_in: false,
            hidden: crate::presence::hidden(),
            config: ActivityConfig::default(),
        };
        let (tx, _rx) = watch::channel(initial);
        Mutex::new(SupervisorSlot { tx, task: None })
    })
}

/// Start (or wake) the activity supervisor after central sign-in.
/// Loads saved `AppSettings` on first start if `configure` wasn't called yet.
pub fn start_signed_in() {
    let loaded = crate::config::load()
        .map(|c| ActivityConfig::from_settings(&c.settings))
        .unwrap_or_default();
    let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    let mut next = guard.tx.borrow().clone();
    next.signed_in = true;
    next.hidden = crate::presence::hidden();
    if next.config == ActivityConfig::default() && loaded != ActivityConfig::default() {
        next.config = loaded;
    }
    let _ = guard.tx.send(next);
    if guard.task.as_ref().is_none_or(|t| t.is_finished()) {
        let rx = guard.tx.subscribe();
        guard.task = Some(crate::rt::spawn(run_supervisor(rx)));
    }
}

/// Stop all scanners, watchers, and IPC listeners (logout / shutdown).
pub fn stop() {
    let task = {
        let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
        let mut next = guard.tx.borrow().clone();
        next.signed_in = false;
        let _ = guard.tx.send(next);
        guard.task.take()
    };
    if let Some(t) = task {
        t.abort();
    }
}

/// Apply updated activity settings immediately (called when Settings → Activity changes).
pub fn configure(config: ActivityConfig) {
    let guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    let mut next = guard.tx.borrow().clone();
    if next.config == config {
        return;
    }
    next.config = config;
    let _ = guard.tx.send(next);
}

/// Notify the supervisor that our Invisible visibility flag changed.
pub fn set_hidden(hidden: bool) {
    let guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    let mut next = guard.tx.borrow().clone();
    if next.hidden == hidden {
        return;
    }
    next.hidden = hidden;
    let _ = guard.tx.send(next);
}

/// Return current running non-system apps using the active `registered_games` config.
pub fn list_running_apps_snapshot() -> Vec<RunningApp> {
    let registered = slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .tx
        .borrow()
        .config
        .registered_games
        .clone();
    games::list_running_apps(&registered)
}

async fn run_supervisor(mut state_rx: watch::Receiver<SupervisorState>) {
    let mut arbiter = ActivityArbiter::default();
    let mut game_task: Option<JoinHandle<()>> = None;
    let mut media_task: Option<JoinHandle<()>> = None;
    let mut native_ipc_task: Option<JoinHandle<()>> = None;
    let mut discord_ipc_task: Option<JoinHandle<()>> = None;

    let (game_tx, mut game_rx) = tokio::sync::mpsc::unbounded_channel::<Option<UserActivity>>();
    let (media_tx, mut media_rx) = tokio::sync::mpsc::unbounded_channel::<Option<MediaSnapshot>>();
    let (native_tx, mut native_rx) = tokio::sync::mpsc::unbounded_channel::<Option<UserActivity>>();
    let (discord_tx, mut discord_rx) = tokio::sync::mpsc::unbounded_channel::<Option<UserActivity>>();

    let mut games_registered_tx: Option<watch::Sender<Vec<RegisteredGame>>> = None;

    let apply_state = |st: &SupervisorState,
                           arbiter: &mut ActivityArbiter,
                           game_task: &mut Option<JoinHandle<()>>,
                           games_registered_tx: &mut Option<watch::Sender<Vec<RegisteredGame>>>,
                           media_task: &mut Option<JoinHandle<()>>,
                           native_ipc_task: &mut Option<JoinHandle<()>>,
                           discord_ipc_task: &mut Option<JoinHandle<()>>| {
        let active = st.signed_in && st.config.enabled && !st.hidden;

        // 1. Game scanner (5 s PID-cached loop, spawned only while active & enabled).
        let want_games = active && st.config.games_enabled;
        if want_games {
            if let Some(reg_tx) = games_registered_tx.as_ref() {
                if *reg_tx.borrow() != st.config.registered_games {
                    let _ = reg_tx.send(st.config.registered_games.clone());
                }
            } else {
                let (reg_tx, reg_rx) = watch::channel(st.config.registered_games.clone());
                *games_registered_tx = Some(reg_tx);
                *game_task = Some(spawn_game_loop(reg_rx, game_tx.clone()));
            }
        } else {
            if let Some(t) = game_task.take() {
                t.abort();
            }
            *games_registered_tx = None;
            arbiter.game = None;
        }

        // 2. Event-driven OS media watcher (SMTC / MPRIS2).
        let want_media = active && st.config.media_enabled;
        if want_media {
            if media_task.is_none() {
                *media_task = Some(spawn_media_watcher(media_tx.clone()));
            }
        } else {
            if let Some(t) = media_task.take() {
                t.abort();
            }
            arbiter.media = None;
        }

        // 3. Decibell native IPC listener.
        let want_native_ipc = active && st.config.ipc_enabled;
        if want_native_ipc {
            if native_ipc_task.is_none() {
                *native_ipc_task = Some(spawn_ipc_listener(
                    IpcProtocol::DecibellNative,
                    native_tx.clone(),
                ));
            }
        } else {
            if let Some(t) = native_ipc_task.take() {
                t.abort();
            }
            arbiter.native_ipc = None;
        }

        // 4. Opt-in Discord-compatible IPC listener.
        let want_discord_ipc = active && st.config.ipc_enabled && st.config.discord_ipc_compat;
        if want_discord_ipc {
            if discord_ipc_task.is_none() {
                *discord_ipc_task = Some(spawn_ipc_listener(
                    IpcProtocol::DiscordCompat,
                    discord_tx.clone(),
                ));
            }
        } else {
            if let Some(t) = discord_ipc_task.take() {
                t.abort();
            }
            arbiter.discord_ipc = None;
        }
    };

    // Initial reconciliation on startup.
    let mut cur = state_rx.borrow().clone();
    apply_state(
        &cur,
        &mut arbiter,
        &mut game_task,
        &mut games_registered_tx,
        &mut media_task,
        &mut native_ipc_task,
        &mut discord_ipc_task,
    );
    publish_if_changed(&arbiter, &cur).await;

    loop {
        tokio::select! {
            changed = state_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                cur = state_rx.borrow().clone();
                if !cur.signed_in {
                    break;
                }
                apply_state(
                    &cur,
                    &mut arbiter,
                    &mut game_task,
                    &mut games_registered_tx,
                    &mut media_task,
                    &mut native_ipc_task,
                    &mut discord_ipc_task,
                );
                publish_if_changed(&arbiter, &cur).await;
            }
            Some(act) = game_rx.recv() => {
                arbiter.game = act;
                publish_if_changed(&arbiter, &cur).await;
            }
            Some(snap) = media_rx.recv() => {
                arbiter.media = snap;
                publish_if_changed(&arbiter, &cur).await;
            }
            Some(act) = native_rx.recv() => {
                arbiter.native_ipc = act;
                publish_if_changed(&arbiter, &cur).await;
            }
            Some(act) = discord_rx.recv() => {
                arbiter.discord_ipc = act;
                publish_if_changed(&arbiter, &cur).await;
            }
        }
    }

    if let Some(t) = game_task.take() {
        t.abort();
    }
    if let Some(t) = media_task.take() {
        t.abort();
    }
    if let Some(t) = native_ipc_task.take() {
        t.abort();
    }
    if let Some(t) = discord_ipc_task.take() {
        t.abort();
    }
}

async fn publish_if_changed(arbiter: &ActivityArbiter, st: &SupervisorState) {
    if !st.signed_in {
        return;
    }
    let next = arbiter.resolve(&st.config, st.hidden);
    crate::api::presence::send_activity_to_central(next).await;
}

fn spawn_game_loop(
    mut reg_rx: watch::Receiver<Vec<RegisteredGame>>,
    tx: tokio::sync::mpsc::UnboundedSender<Option<UserActivity>>,
) -> JoinHandle<()> {
    crate::rt::spawn(async move {
        let mut detector = Some(GameDetector::new());
        let mut last: Option<UserActivity> = None;

        loop {
            let registered = reg_rx.borrow().clone();
            let det = detector.take().unwrap_or_default();
            let result = crate::rt::spawn_blocking(move || {
                let mut det = det;
                let act = det.poll(&registered);
                (det, act)
            })
            .await;

            match result {
                Ok((det, act)) => {
                    detector = Some(det);
                    if act != last {
                        last = act.clone();
                        if tx.send(act).is_err() {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }

            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                res = reg_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::proto::ActivityType;

    fn sample(kind: ActivityType, name: &str) -> UserActivity {
        UserActivity {
            r#type: kind as i32,
            name: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn arbiter_prioritizes_ipc_over_game_over_media_and_respects_privacy() {
        let mut arbiter = ActivityArbiter {
            native_ipc: Some(sample(ActivityType::ActivityPlaying, "Zed")),
            discord_ipc: Some(sample(ActivityType::ActivityPlaying, "Blender")),
            game: Some(sample(ActivityType::ActivityPlaying, "ELDEN RING")),
            media: Some(MediaSnapshot {
                source_id: "spotify.exe".into(),
                player_name: "Spotify".into(),
                title: "Time".into(),
                artist: "Pink Floyd".into(),
                album: String::new(),
                is_playing: true,
                started_at: 100,
                ends_at: 200,
            }),
        };
        let mut cfg = ActivityConfig {
            discord_ipc_compat: true,
            ..Default::default()
        };

        // Native IPC wins over everything.
        assert_eq!(arbiter.resolve(&cfg, false).unwrap().name, "Zed");
        // Invisible hides everything.
        assert!(arbiter.resolve(&cfg, true).is_none());
        // Master toggle off hides everything.
        cfg.enabled = false;
        assert!(arbiter.resolve(&cfg, false).is_none());
        cfg.enabled = true;

        // Without native IPC, Discord IPC wins when compat is enabled.
        arbiter.native_ipc = None;
        assert_eq!(arbiter.resolve(&cfg, false).unwrap().name, "Blender");

        // With compat off, Game wins over Media.
        cfg.discord_ipc_compat = false;
        assert_eq!(arbiter.resolve(&cfg, false).unwrap().name, "ELDEN RING");

        // Without game (or games disabled), Media wins.
        cfg.games_enabled = false;
        let media = arbiter.resolve(&cfg, false).unwrap();
        assert_eq!(media.name, "Spotify");
        assert_eq!(media.details, "Time");
    }
}
