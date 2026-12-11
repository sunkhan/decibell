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
pub mod icon;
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
    /// Returns all active activities in strict precedence order (`Native IPC > Discord IPC > Game > Media`),
    /// deduplicated case-insensitively by activity name so an IPC-enhanced game is not listed twice.
    pub fn resolve_all(&self, cfg: &ActivityConfig, hidden: bool) -> Vec<UserActivity> {
        if !cfg.enabled || hidden {
            return Vec::new();
        }
        let mut out: Vec<UserActivity> = Vec::new();
        let mut push_unique = |act: UserActivity| {
            let key = act.name.trim().to_ascii_lowercase();
            if key.is_empty() {
                return;
            }
            if !out.iter().any(|existing| existing.name.trim().to_ascii_lowercase() == key) {
                out.push(act);
            }
        };
        if cfg.ipc_enabled {
            if let Some(act) = &self.native_ipc {
                push_unique(act.clone());
            }
            if cfg.discord_ipc_compat {
                if let Some(act) = &self.discord_ipc {
                    push_unique(act.clone());
                }
            }
        }
        if cfg.games_enabled {
            if let Some(act) = &self.game {
                push_unique(act.clone());
            }
        }
        if cfg.media_enabled {
            if let Some(snap) = &self.media {
                if let Some(act) = snap.to_activity(cfg.media_allow_browsers) {
                    push_unique(act);
                }
            }
        }
        out
    }

    pub fn resolve(&self, cfg: &ActivityConfig, hidden: bool) -> Option<UserActivity> {
        self.resolve_all(cfg, hidden).into_iter().next()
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
    /// Keeps at least one receiver alive so `watch::Sender::send` never drops updates
    /// before `run_supervisor` subscribes (or after `stop()`).
    _keep_alive: watch::Receiver<SupervisorState>,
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
        let (tx, keep_alive) = watch::channel(initial);
        Mutex::new(SupervisorSlot {
            tx,
            _keep_alive: keep_alive,
            task: None,
        })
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
    guard.tx.send_replace(next);
    if guard.task.as_ref().is_none_or(|t| t.is_finished()) {
        log::info!("[activity] starting activity supervisor");
        let rx = guard.tx.subscribe();
        guard.task = Some(crate::rt::spawn(run_supervisor(rx)));
    } else {
        log::info!("[activity] waking activity supervisor after sign-in");
    }
}

/// Stop all scanners, watchers, and IPC listeners (logout / shutdown).
pub fn stop() {
    let task = {
        let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
        let mut next = guard.tx.borrow().clone();
        next.signed_in = false;
        guard.tx.send_replace(next);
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
    guard.tx.send_replace(next);
}

/// Notify the supervisor that our Invisible visibility flag changed.
pub fn set_hidden(hidden: bool) {
    let guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    let mut next = guard.tx.borrow().clone();
    if next.hidden == hidden {
        return;
    }
    next.hidden = hidden;
    guard.tx.send_replace(next);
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
    let next = arbiter.resolve_all(&st.config, st.hidden);
    crate::api::presence::send_activities_to_central(next).await;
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
                        match &act {
                            Some(a) => log::info!("[activity/games] detected {} ({})", a.name, a.app_id),
                            None => log::info!("[activity/games] game closed"),
                        }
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

        // With compat off, Game wins over Media, and resolve_all returns both in order.
        cfg.discord_ipc_compat = false;
        assert_eq!(arbiter.resolve(&cfg, false).unwrap().name, "ELDEN RING");
        let all = arbiter.resolve_all(&cfg, false);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].name, "ELDEN RING");
        assert_eq!(all[1].name, "Spotify");

        // Without game (or games disabled), Media wins.
        cfg.games_enabled = false;
        let media = arbiter.resolve(&cfg, false).unwrap();
        assert_eq!(media.name, "Spotify");
        assert_eq!(media.details, "Time");
    }

    #[tokio::test]
    async fn supervisor_detects_registered_process_and_emits_local_activity() {
        crate::state::init();
        crate::state::set_boot(crate::state::BootConfig {
            user_data_dir: std::env::temp_dir().join("decibell-activity-test"),
            app_version: "0.0.0-test".into(),
            e2ee_local_key: None,
        });
        crate::events::testing::install_recording_sink();
        crate::presence::reset();
        let _ = crate::events::testing::take_events(|e| {
            matches!(e, crate::events::CoreEvent::LocalActivityChanged(_))
        });

        // Register the test binary itself so GameDetector MUST match it on any OS
        // (custom overrides rank above any real Steam/DB game running on the host).
        let self_exe = std::env::current_exe().unwrap();
        let self_key = games_db::normalize_exe_key(&self_exe.to_string_lossy());

        configure(ActivityConfig {
            registered_games: vec![RegisteredGame {
                exe_key: self_key.clone(),
                display_name: "Self Test Game".into(),
                hidden: false,
            }],
            ..Default::default()
        });
        start_signed_in();

        let mut got = None;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let evts = crate::events::testing::take_events(|e| {
                matches!(e, crate::events::CoreEvent::LocalActivityChanged(_))
            });
            for e in evts {
                if let crate::events::CoreEvent::LocalActivityChanged(p) = e {
                    if let Some(a) = p.activity {
                        got = Some(a);
                        break;
                    }
                }
            }
            if got.is_some() {
                break;
            }
        }
        stop();
        assert_eq!(got.as_ref().map(|a| a.name.as_str()), Some("Self Test Game"));
    }
}
