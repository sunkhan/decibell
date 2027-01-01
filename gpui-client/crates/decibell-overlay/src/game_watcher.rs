//! Event-driven game detection for keeping passive overlay HUDs hidden on the desktop.
//!
//! - **Windows**: installs a zero-polling `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` hook on a
//!   dedicated message-pump thread. Whenever the active window changes, it checks only that
//!   single foreground PID against `decibell-core`'s game matcher (Steam library, bundled
//!   `games_db`, and user `registered_games`). Our own process PID is ignored so unlocking
//!   `EditCanvasView` over a game never flips `game_active` to `false`.
//! - **macOS**: observes `NSWorkspace.sharedWorkspace.notificationCenter` for
//!   `NSWorkspaceDidActivateApplicationNotification` (zero polling, zero threads) with an
//!   immediate initial check via `frontmostApplication()`. Ignores our own PID so unlocking
//!   `EditCanvasView` never clears `game_active`.
//! - **Wayland / Linux**: runs a lightweight 5-second `GameDetector` task only while enabled,
//!   independently of public Activity Presence settings or Invisible status.

use std::sync::{Arc, Mutex};

use decibell_core::activity::games::{ProcessInfo, match_process};
use decibell_core::activity::games_db::normalize_exe_key;
use decibell_core::activity::steam::SteamIndex;
use decibell_core::config::RegisteredGame;
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::{App, Entity, Task};

use crate::state::OverlayRuntimeState;

/// Pure helper matching an executable path against user overrides, Steam games, and `games_db`.
pub(crate) fn process_matches_game(
    exe_path: &str,
    registered: &[RegisteredGame],
    steam: &SteamIndex,
) -> bool {
    let base_name = exe_path.rsplit(['/', '\\']).next().unwrap_or(exe_path);
    let exe_key = normalize_exe_key(base_name);
    if exe_key.is_empty() {
        return false;
    }
    let info = ProcessInfo {
        pid: 1,
        exe_key,
        exe_path: exe_path.to_string(),
        display_hint: String::new(),
        steam_app_id: None,
        has_visible_window: true,
    };
    match_process(&info, registered, steam).is_some()
}

/// Pure helper matching macOS executable and `.app` bundle paths against game rules.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) fn macos_paths_match_game(
    exe_path: Option<&str>,
    bundle_path: Option<&str>,
    registered: &[RegisteredGame],
    steam: &SteamIndex,
) -> bool {
    if let Some(exe) = exe_path
        && !exe.is_empty()
        && process_matches_game(exe, registered, steam)
    {
        return true;
    }
    if let Some(bundle) = bundle_path
        && !bundle.is_empty()
    {
        if process_matches_game(bundle, registered, steam) {
            return true;
        }
        let trimmed = bundle.trim_end_matches('/');
        if trimmed.len() > 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".app") {
            let without_app = &trimmed[..trimmed.len() - 4];
            if process_matches_game(without_app, registered, steam) {
                return true;
            }
        }
    }
    false
}

/// Active game watcher owned by [`crate::OverlayManager`]. Dropping it unhooks/stops cleanly.
pub struct GameWatcher {
    registered: Arc<Mutex<Vec<RegisteredGame>>>,
    inner: PlatformWatcher,
    _forward_task: Task<()>,
}

impl GameWatcher {
    /// Starts watching for a detected active game and forwards changes to `runtime`.
    pub fn start(
        initial_registered: Vec<RegisteredGame>,
        runtime: Entity<OverlayRuntimeState>,
        cx: &mut App,
    ) -> Self {
        let registered = Arc::new(Mutex::new(initial_registered));
        let (tx, mut rx) = mpsc::unbounded::<bool>();
        let inner = PlatformWatcher::start(registered.clone(), tx, cx);

        let rt = runtime.clone();
        let forward_task = cx.spawn(async move |cx| {
            while let Some(active) = rx.next().await {
                let mut latest = active;
                while let Ok(next) = rx.try_recv() {
                    latest = next;
                }
                let _ = rt.update(cx, |state, cx| state.set_game_active(latest, cx));
            }
        });

        Self {
            registered,
            inner,
            _forward_task: forward_task,
        }
    }

    /// Updates user `registered_games` overrides and immediately re-evaluates.
    pub fn update_registered_games(&self, games: Vec<RegisteredGame>) {
        if let Ok(mut guard) = self.registered.lock() {
            *guard = games;
        }
        self.inner.recheck();
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use decibell_core::activity::steam::SteamIndex;
    use decibell_core::config::RegisteredGame;
    use futures::channel::mpsc;
    use gpui::App;
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
    use windows::Win32::System::Threading::{
        GetCurrentThreadId, OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
    use windows::Win32::UI::WindowsAndMessaging::{
        EVENT_SYSTEM_FOREGROUND, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, MSG,
        PostThreadMessageW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_QUIT,
    };
    use windows::core::PWSTR;

    use super::process_matches_game;

    const WM_APP_RECHECK: u32 = WM_APP + 1;
    const PID_CACHE_LIMIT: usize = 256;

    struct HookState {
        registered: Arc<Mutex<Vec<RegisteredGame>>>,
        steam: SteamIndex,
        pid_cache: HashMap<u32, String>,
        last_sent: Option<bool>,
        tx: mpsc::UnboundedSender<bool>,
    }

    impl HookState {
        fn evaluate_hwnd(&mut self, hwnd: HWND) {
            if hwnd.is_invalid() {
                self.send(false);
                return;
            }
            let mut pid: u32 = 0;
            unsafe {
                let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            if pid == std::process::id() {
                // Keep previous state when our own overlay/main window takes focus.
                return;
            }
            if pid <= 4 {
                self.send(false);
                return;
            }

            let exe_path = if let Some(cached) = self.pid_cache.get(&pid) {
                cached.clone()
            } else {
                let path = query_process_image_path(pid).unwrap_or_default();
                if self.pid_cache.len() >= PID_CACHE_LIMIT {
                    self.pid_cache.clear();
                }
                self.pid_cache.insert(pid, path.clone());
                path
            };

            if exe_path.is_empty() {
                self.send(false);
                return;
            }

            self.steam.refresh_if_needed();
            let reg = self
                .registered
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let is_game = process_matches_game(&exe_path, &reg, &self.steam);
            self.send(is_game);
        }

        fn send(&mut self, active: bool) {
            if self.last_sent != Some(active) {
                self.last_sent = Some(active);
                let _ = self.tx.unbounded_send(active);
            }
        }
    }

    thread_local! {
        static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
    }

    unsafe extern "system" fn foreground_hook_proc(
        _hook: HWINEVENTHOOK,
        event: u32,
        hwnd: HWND,
        _id_object: i32,
        _id_child: i32,
        _event_thread: u32,
        _event_time: u32,
    ) {
        if event != EVENT_SYSTEM_FOREGROUND {
            return;
        }
        HOOK_STATE.with(|slot| {
            if let Ok(mut borrow) = slot.try_borrow_mut()
                && let Some(state) = borrow.as_mut()
            {
                state.evaluate_hwnd(hwnd);
            }
        });
    }

    fn query_process_image_path(pid: u32) -> Option<String> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
        let mut buf = vec![0u16; 512];
        let mut len = buf.len() as u32;
        let ok = unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok()
        };
        unsafe {
            let _ = CloseHandle(handle);
        }
        if !ok || len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }

    pub struct PlatformWatcher {
        thread_id: Arc<AtomicU32>,
        stop: Arc<AtomicBool>,
    }

    impl PlatformWatcher {
        pub fn start(
            registered: Arc<Mutex<Vec<RegisteredGame>>>,
            tx: mpsc::UnboundedSender<bool>,
            _cx: &mut App,
        ) -> Self {
            let thread_id = Arc::new(AtomicU32::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let tid_for_thread = thread_id.clone();
            let stop_for_thread = stop.clone();

            let _ = thread::Builder::new()
                .name("decibell-overlay-fg".to_string())
                .spawn(move || {
                    let tid = unsafe { GetCurrentThreadId() };
                    tid_for_thread.store(tid, Ordering::Release);
                    if stop_for_thread.load(Ordering::Acquire) {
                        return;
                    }

                    let mut steam = SteamIndex::new();
                    steam.refresh_if_needed();

                    HOOK_STATE.with(|slot| {
                        *slot.borrow_mut() = Some(HookState {
                            registered,
                            steam,
                            pid_cache: HashMap::new(),
                            last_sent: None,
                            tx,
                        });
                    });

                    // Evaluate the current foreground window immediately on startup.
                    let initial_hwnd = unsafe { GetForegroundWindow() };
                    HOOK_STATE.with(|slot| {
                        if let Ok(mut borrow) = slot.try_borrow_mut()
                            && let Some(state) = borrow.as_mut()
                        {
                            state.evaluate_hwnd(initial_hwnd);
                        }
                    });

                    let hook = unsafe {
                        SetWinEventHook(
                            EVENT_SYSTEM_FOREGROUND,
                            EVENT_SYSTEM_FOREGROUND,
                            None,
                            Some(foreground_hook_proc),
                            0,
                            0,
                            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                        )
                    };

                    if !stop_for_thread.load(Ordering::Acquire) && !hook.is_invalid() {
                        let mut msg = MSG::default();
                        while unsafe { GetMessageW(&mut msg, None, 0, 0).as_bool() } {
                            if stop_for_thread.load(Ordering::Acquire) {
                                break;
                            }
                            if msg.message == WM_APP_RECHECK {
                                let fg = unsafe { GetForegroundWindow() };
                                HOOK_STATE.with(|slot| {
                                    if let Ok(mut borrow) = slot.try_borrow_mut()
                                        && let Some(state) = borrow.as_mut()
                                    {
                                        state.pid_cache.clear();
                                        state.evaluate_hwnd(fg);
                                    }
                                });
                            }
                        }
                    }

                    if !hook.is_invalid() {
                        unsafe {
                            let _ = UnhookWinEvent(hook);
                        }
                    }
                    HOOK_STATE.with(|slot| {
                        *slot.borrow_mut() = None;
                    });
                });

            Self { thread_id, stop }
        }

        pub fn recheck(&self) {
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_APP_RECHECK, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    impl Drop for PlatformWatcher {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::sync::{Arc, Mutex};

    use decibell_core::activity::steam::SteamIndex;
    use decibell_core::config::RegisteredGame;
    use futures::channel::mpsc;
    use gpui::App;
    use objc2::rc::Retained;
    use objc2::{AnyThread, DefinedClass, define_class, msg_send, sel};
    use objc2_app_kit::{NSWorkspace, NSWorkspaceDidActivateApplicationNotification};
    use objc2_foundation::{NSNotification, NSObject, NSObjectProtocol};

    use super::macos_paths_match_game;

    struct WatcherState {
        registered: Arc<Mutex<Vec<RegisteredGame>>>,
        steam: SteamIndex,
        last_sent: Option<bool>,
        tx: mpsc::UnboundedSender<bool>,
    }

    impl WatcherState {
        fn send(&mut self, active: bool) {
            if self.last_sent != Some(active) {
                self.last_sent = Some(active);
                let _ = self.tx.unbounded_send(active);
            }
        }

        fn evaluate_frontmost(&mut self) {
            let Some(app) = NSWorkspace::sharedWorkspace().frontmostApplication() else {
                self.send(false);
                return;
            };
            let pid = app.processIdentifier();
            if pid == std::process::id() as i32 {
                // Keep previous state when our own overlay/main window takes focus.
                return;
            }
            if pid <= 0 {
                self.send(false);
                return;
            }

            let exe_path = app
                .executableURL()
                .and_then(|url| url.path())
                .map(|p| p.to_string());
            let bundle_path = app
                .bundleURL()
                .and_then(|url| url.path())
                .map(|p| p.to_string());

            if exe_path.is_none() && bundle_path.is_none() {
                self.send(false);
                return;
            }

            self.steam.refresh_if_needed();
            let reg = self
                .registered
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let is_game = macos_paths_match_game(
                exe_path.as_deref(),
                bundle_path.as_deref(),
                &reg,
                &self.steam,
            );
            self.send(is_game);
        }
    }

    struct ObserverIvars {
        state: Arc<Mutex<WatcherState>>,
    }

    define_class!(
        // SAFETY: `NSObject` has no subclassing requirements and `WorkspaceObserver`
        // does not implement `Drop`.
        #[unsafe(super(NSObject))]
        #[ivars = ObserverIvars]
        struct WorkspaceObserver;

        unsafe impl NSObjectProtocol for WorkspaceObserver {}

        impl WorkspaceObserver {
            #[unsafe(method(didActivateApplication:))]
            fn did_activate_application(&self, _note: &NSNotification) {
                if let Ok(mut state) = self.ivars().state.lock() {
                    state.evaluate_frontmost();
                }
            }
        }
    );

    impl WorkspaceObserver {
        fn new(state: Arc<Mutex<WatcherState>>) -> Retained<Self> {
            let this = Self::alloc().set_ivars(ObserverIvars { state });
            // SAFETY: `NSObject`'s `init` is its designated initializer.
            unsafe { msg_send![super(this), init] }
        }
    }

    pub struct PlatformWatcher {
        state: Arc<Mutex<WatcherState>>,
        observer: Retained<WorkspaceObserver>,
    }

    impl PlatformWatcher {
        pub fn start(
            registered: Arc<Mutex<Vec<RegisteredGame>>>,
            tx: mpsc::UnboundedSender<bool>,
            _cx: &mut App,
        ) -> Self {
            let mut steam = SteamIndex::new();
            steam.refresh_if_needed();
            let state = Arc::new(Mutex::new(WatcherState {
                registered,
                steam,
                last_sent: None,
                tx,
            }));

            // Evaluate the current frontmost application immediately on startup.
            if let Ok(mut s) = state.lock() {
                s.evaluate_frontmost();
            }

            let observer = WorkspaceObserver::new(state.clone());
            let center = NSWorkspace::sharedWorkspace().notificationCenter();
            // SAFETY: `observer` implements `didActivateApplication:` and stays alive
            // until unregistered in `PlatformWatcher::drop`.
            unsafe {
                center.addObserver_selector_name_object(
                    &observer,
                    sel!(didActivateApplication:),
                    Some(NSWorkspaceDidActivateApplicationNotification),
                    None,
                );
            }

            Self { state, observer }
        }

        pub fn recheck(&self) {
            if let Ok(mut s) = self.state.lock() {
                s.evaluate_frontmost();
            }
        }
    }

    impl Drop for PlatformWatcher {
        fn drop(&mut self) {
            let center = NSWorkspace::sharedWorkspace().notificationCenter();
            // SAFETY: `self.observer` was registered on `center` in `start` and is still valid.
            unsafe { center.removeObserver(&self.observer) };
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use decibell_core::activity::games::GameDetector;
    use decibell_core::config::RegisteredGame;
    use futures::StreamExt as _;
    use futures::channel::mpsc;
    use gpui::{App, AppContext as _, Task};

    const POLL_INTERVAL: Duration = Duration::from_secs(5);

    pub struct PlatformWatcher {
        wake_tx: mpsc::UnboundedSender<()>,
        _task: Task<()>,
    }

    impl PlatformWatcher {
        pub fn start(
            registered: Arc<Mutex<Vec<RegisteredGame>>>,
            tx: mpsc::UnboundedSender<bool>,
            cx: &mut App,
        ) -> Self {
            let (wake_tx, mut wake_rx) = mpsc::unbounded::<()>();
            let task = cx.spawn(async move |cx| {
                let mut detector = GameDetector::new();
                let mut last_sent: Option<bool> = None;
                loop {
                    let reg = registered
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    let active = cx
                        .background_spawn(async move {
                            let active = detector.poll(&reg).is_some();
                            (detector, active)
                        })
                        .await;
                    detector = active.0;
                    if last_sent != Some(active.1) {
                        last_sent = Some(active.1);
                        let _ = tx.unbounded_send(active.1);
                    }
                    let timer = cx.background_executor().timer(POLL_INTERVAL);
                    futures::select! {
                        _ = futures::FutureExt::fuse(timer) => {}
                        msg = wake_rx.next() => {
                            if msg.is_none() {
                                break;
                            }
                            while wake_rx.try_recv().is_ok() {}
                        }
                    }
                }
            });

            Self {
                wake_tx,
                _task: task,
            }
        }

        pub fn recheck(&self) {
            let _ = self.wake_tx.unbounded_send(());
        }
    }
}

use platform::PlatformWatcher;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_games_and_respects_registered_overrides_and_non_games() {
        let steam = SteamIndex::new();
        let none = Vec::new();

        // Non-game desktop / shell / browser / editor processes do not trigger the overlay.
        assert!(!process_matches_game(r"C:\Windows\explorer.exe", &none, &steam));
        assert!(!process_matches_game(r"C:\Program Files\Google\Chrome\Application\chrome.exe", &none, &steam));
        assert!(!process_matches_game(r"C:\Users\me\AppData\Local\Programs\Microsoft VS Code\Code.exe", &none, &steam));

        // Known PC games from games_db trigger the overlay.
        assert!(process_matches_game(r"C:\Games\dota2\game\bin\win64\dota2.exe", &none, &steam));
        assert!(process_matches_game(r"C:\Games\cs2\cs2.exe", &none, &steam));

        // Custom registered game enables detection.
        let custom = vec![RegisteredGame {
            exe_key: "myindiegame".into(),
            display_name: "My Indie Game".into(),
            hidden: false,
            icon: String::new(),
        }];
        assert!(!process_matches_game(r"C:\Games\myindiegame.exe", &none, &steam));
        assert!(process_matches_game(r"C:\Games\myindiegame.exe", &custom, &steam));

        // Hidden override suppresses detection even for known games.
        let hidden = vec![RegisteredGame {
            exe_key: "dota2".into(),
            display_name: "Dota 2".into(),
            hidden: true,
            icon: String::new(),
        }];
        assert!(!process_matches_game(r"C:\Games\dota2\dota2.exe", &hidden, &steam));

        // macOS executable and `.app` bundle path matching.
        assert!(macos_paths_match_game(
            Some("/Users/me/Library/Application Support/Steam/steamapps/common/dota 2 beta/game/bin/osx64/dota2"),
            Some("/Users/me/Library/Application Support/Steam/steamapps/common/dota 2 beta/game/bin/osx64/dota2.app"),
            &none,
            &steam,
        ));
        assert!(macos_paths_match_game(
            Some("/Applications/League of Legends.app/Contents/MacOS/RiotClientStub"),
            Some("/Applications/League of Legends.app"),
            &none,
            &steam,
        ));
        assert!(!macos_paths_match_game(
            Some("/Applications/Safari.app/Contents/MacOS/Safari"),
            Some("/Applications/Safari.app"),
            &none,
            &steam,
        ));
    }
}
