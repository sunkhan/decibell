//! Global hotkeys: keybinds that work while Decibell isn't focused.
//! Design: docs/superpowers/specs/2026-10-10-global-hotkeys-design.md.
//!
//! One listener per platform feeds `dispatch`. None of them receives a
//! stream of what's typed; each learns when a bound combo fires:
//! - Linux Wayland: the GlobalShortcuts portal (`portal.rs`); the desktop
//!   matches keys and reports only our shortcuts. Falls back to the X11
//!   listener through XWayland when the desktop has no such portal;
//! - Linux X11: passive grabs on exactly the bound combos; a held combo's
//!   release is polled — from the pointer query, or for an ordinary key
//!   from the keymap, which X only gives whole (`x11.rs`);
//! - Windows: the state of the bound keys only, polled (`windows.rs`);
//! - macOS: Carbon HIToolbox `RegisterEventHotKey` on eligible bound combos
//!   (`macos.rs`), with focused fallback for mouse / bare typing / modifier-only
//!   bindings (no `CGEventTap` or global keyboard hook).
//!
//! `dispatch` drives push-to-talk / push-to-mute straight into the voice
//! gate and tells the renderer about every transition (`hotkey_action`),
//! which runs the press actions (mute, deafen, leave, answer, decline).

pub mod keys;
#[cfg(target_os = "macos")]
mod macos;
pub mod matcher;
#[cfg(target_os = "linux")]
mod portal;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};

use crate::media::voice_gate;
use matcher::{Fired, Matcher};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    ToggleMute,
    ToggleDeafen,
    PushToTalk,
    PushToMute,
    PushToWhisper,
    LeaveVoice,
    AnswerCall,
    DeclineCall,
    RevokeRemoteControl,
    ToggleOverlayLock,
    HoldOverlayInteract,
    ToggleOverlayVisible,
    SaveClip,
    FrequencyUp,
    FrequencyDown,
}

impl Action {
    pub fn parse(s: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(s.to_string())).ok()
    }

    /// Held actions have a release; the rest fire on press only.
    pub fn is_hold(self) -> bool {
        matches!(
            self,
            Action::PushToTalk
                | Action::PushToMute
                | Action::PushToWhisper
                | Action::HoldOverlayInteract
        )
    }

    /// Shown in the desktop's shortcut settings (portal description).
    pub fn label(self) -> &'static str {
        match self {
            Action::ToggleMute => "Toggle mute",
            Action::ToggleDeafen => "Toggle deafen",
            Action::PushToTalk => "Push to talk",
            Action::PushToMute => "Push to mute",
            Action::PushToWhisper => "Push to whisper",
            Action::LeaveVoice => "Leave voice / hang up",
            Action::AnswerCall => "Answer call",
            Action::DeclineCall => "Decline call",
            Action::RevokeRemoteControl => "Stop remote control",
            Action::ToggleOverlayLock => "Toggle overlay interaction",
            Action::HoldOverlayInteract => "Hold to interact with overlay",
            Action::ToggleOverlayVisible => "Toggle overlay visibility",
            Action::SaveClip => "Save clip",
            Action::FrequencyUp => "Next frequency",
            Action::FrequencyDown => "Previous frequency",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub id: String,
    pub action: Action,
    /// DOM `KeyboardEvent.code`s, generic modifiers, `Mouse3..5`.
    pub keys: Vec<String>,
}

/// What the Keybinds tab shows about the listener on this machine.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// "portal" | "x11" | "xwayland" | "windows" | "macos" | "none"
    pub backend: &'static str,
    /// "idle" (no bindings) | "starting" | "active" | "error"
    pub state: &'static str,
    pub detail: Option<String>,
    /// The listener sees mouse buttons.
    pub mouse: bool,
    /// The listener misses keys while Decibell itself is focused; the
    /// renderer should match window key events and inject them.
    pub focused_fallback: bool,
    /// Portal v2: `hotkeys_open_system_settings` opens the desktop's editor.
    pub can_configure: bool,
    /// Binding id → the trigger the desktop actually assigned (portal).
    pub triggers: HashMap<String, String>,
    /// Binding ids the listener couldn't register (X11: another app
    /// already grabs that combo).
    pub failed: Vec<String>,
    /// Windows: binding ids registered as system hotkeys (their combo no longer
    /// reaches other apps); the rest are polled and still do.
    pub registered: Vec<String>,
}

fn initial_backend() -> &'static str {
    #[cfg(target_os = "linux")]
    return linux_backend().name();
    #[cfg(target_os = "windows")]
    return "windows";
    #[cfg(target_os = "macos")]
    return "macos";
    #[allow(unreachable_code)]
    "none"
}

impl Status {
    fn initial() -> Self {
        let backend = initial_backend();
        Status {
            backend,
            state: "idle",
            detail: None,
            mouse: matches!(backend, "x11" | "windows"),
            focused_fallback: matches!(backend, "macos" | "none"),
            can_configure: false,
            triggers: HashMap::new(),
            failed: Vec::new(),
            registered: Vec::new(),
        }
    }
}

struct Hub {
    bindings: Vec<Binding>,
    paused: bool,
    /// Held sources per hold action (binding ids, or "cli").
    held: HashMap<Action, HashSet<String>>,
    status: Status,
}

fn hub() -> MutexGuard<'static, Hub> {
    static HUB: OnceLock<Mutex<Hub>> = OnceLock::new();
    HUB.get_or_init(|| {
        Mutex::new(Hub {
            bindings: Vec::new(),
            paused: false,
            held: HashMap::new(),
            status: Status::initial(),
        })
    })
    .lock()
    .unwrap_or_else(|e| e.into_inner())
}

fn matcher() -> MutexGuard<'static, Matcher> {
    static MATCHER: OnceLock<Mutex<Matcher>> = OnceLock::new();
    MATCHER
        .get_or_init(|| Mutex::new(Matcher::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// The CLI (`decibell --hotkey=…`) source. Survives rebinding and pause
/// so a compositor's key-up still lands.
pub const CLI_SOURCE: &str = "cli";

/// One press / release from any source. `source` identifies what is held
/// (binding id, or `CLI_SOURCE`) so two bindings for the same hold action
/// don't release each other.
pub fn dispatch(source: &str, action: Action, pressed: bool) {
    let transition = {
        let mut h = hub();
        if pressed && h.paused {
            return;
        }
        if action.is_hold() {
            let set = h.held.entry(action).or_default();
            let before = !set.is_empty();
            if pressed {
                set.insert(source.to_string());
            } else {
                set.remove(source);
            }
            let after = !set.is_empty();
            if before == after {
                return;
            }
            match action {
                Action::PushToTalk => voice_gate::set_ptt_held(after),
                Action::PushToMute => voice_gate::set_ptm_held(after),
                Action::PushToWhisper => voice_gate::set_whisper_held(after),
                _ => {}
            }
            (action, after)
        } else if pressed {
            if action == Action::RevokeRemoteControl {
                crate::remote_input::host_revoke_all("hotkey_revoked");
            }
            (action, true)
        } else {
            return;
        }
    };
    crate::events::emit_hotkey_action(transition.0, transition.1);
}

fn fire(fired: Vec<Fired>) {
    for f in fired {
        dispatch(&f.id, f.action, f.pressed);
    }
}

/// A raw key / button transition from a matcher-based listener.
#[allow(dead_code)] // the Windows poller's
pub(crate) fn raw_key(key: &'static str, down: bool) {
    let fired = matcher().key(key, down);
    fire(fired);
}

/// Release everything held through bindings (not the CLI).
pub(crate) fn release_all_bindings() {
    let released = matcher().release_all();
    fire(released);
    let held: Vec<(Action, String)> = hub()
        .held
        .iter()
        .flat_map(|(a, set)| set.iter().map(move |s| (*a, s.clone())))
        .filter(|(_, s)| s != CLI_SOURCE)
        .collect();
    for (action, source) in held {
        dispatch(&source, action, false);
    }
}

pub fn configure(bindings: Vec<Binding>) {
    set_bindings(&bindings);
    apply_backend(&bindings);
}

/// Hub + matcher half of `configure`; the backend is applied after.
fn set_bindings(bindings: &[Binding]) {
    release_all_bindings();
    let released = matcher().set_bindings(bindings);
    fire(released);
    hub().bindings = bindings.to_vec();
}

pub fn set_paused(paused: bool) {
    hub().paused = paused;
    if paused {
        release_all_bindings();
    }
    // System hotkeys would keep the recorder from seeing a bound combo: drop them while recording.
    #[cfg(target_os = "windows")]
    windows::set_paused(paused);
    #[cfg(target_os = "macos")]
    macos::set_paused(paused);
}

pub fn status() -> Status {
    hub().status.clone()
}

pub(crate) fn update_status(f: impl FnOnce(&mut Status)) {
    let snapshot = {
        let mut h = hub();
        f(&mut h.status);
        h.status.clone()
    };
    crate::events::emit_hotkeys_status(&snapshot);
}

/// The current bindings, for listeners that (re)build their watch list.
#[allow(dead_code)] // unused on macOS
pub(crate) fn bindings() -> Vec<Binding> {
    hub().bindings.clone()
}

/// Open the desktop's own shortcut editor (portal v2).
pub fn open_system_settings() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        portal::open_settings()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("No system shortcut editor on this platform".into())
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinuxBackend {
    Portal,
    X11,
    None,
}

#[cfg(target_os = "linux")]
impl LinuxBackend {
    fn name(self) -> &'static str {
        match self {
            LinuxBackend::Portal => "portal",
            LinuxBackend::X11 => "x11",
            LinuxBackend::None => "none",
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_backend() -> LinuxBackend {
    let set = |v: &str| std::env::var_os(v).is_some_and(|s| !s.is_empty());
    if set("WAYLAND_DISPLAY") {
        LinuxBackend::Portal
    } else if set("DISPLAY") {
        LinuxBackend::X11
    } else {
        LinuxBackend::None
    }
}

fn apply_backend(bindings: &[Binding]) {
    #[cfg(target_os = "linux")]
    match linux_backend() {
        LinuxBackend::Portal => portal::apply(bindings),
        LinuxBackend::X11 => x11::apply(bindings, false),
        LinuxBackend::None => {}
    }
    #[cfg(target_os = "windows")]
    windows::apply(bindings);
    #[cfg(target_os = "macos")]
    macos::apply(bindings);
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    let _ = bindings;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{testing, CoreEvent};

    /// The `hotkey_action`s among `events`, as (action, pressed).
    fn fired(events: Vec<CoreEvent>) -> Vec<(Action, bool)> {
        events
            .into_iter()
            .filter_map(|e| match e {
                CoreEvent::HotkeyAction(p) => Some((p.action, p.pressed)),
                _ => None,
            })
            .collect()
    }

    /// The hub tells the UI about a press action's press only; its release
    /// is nobody's business.
    #[test]
    fn a_press_action_reaches_the_ui_once() {
        testing::install_recording_sink();
        let _ = testing::take_own_events();
        dispatch("press-test", Action::ToggleDeafen, true);
        dispatch("press-test", Action::ToggleDeafen, false);
        assert_eq!(fired(testing::take_own_events()), vec![(Action::ToggleDeafen, true)]);
    }

    /// The X11 listener end to end against a disposable X server with
    /// XTEST (e.g. `Xvfb :97`), driven by synthetic input:
    /// `DECIBELL_X11_TEST_DISPLAY=:97 cargo test --lib x11_listener -- --ignored`.
    /// Never point it at a real session: it grabs keys there.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a disposable X server with XTEST (Xvfb)"]
    fn x11_listener_end_to_end() {
        use std::time::Duration;
        use x11rb::connection::Connection;
        use x11rb::protocol::xtest::ConnectionExt as _;

        let display = std::env::var("DECIBELL_X11_TEST_DISPLAY").expect("DECIBELL_X11_TEST_DISPLAY");
        std::env::set_var("DISPLAY", &display);
        let (conn, screen) = x11rb::connect(Some(&display)).expect("test X server");
        let root = conn.setup().roots[screen].root;
        // xproto event codes for XTEST: 2/3 key press/release, 4/5 button.
        let fake = |kind: u8, detail: u8| {
            conn.xtest_fake_input(kind, detail, 0, root, 0, 0, 0).unwrap();
            conn.flush().unwrap();
            std::thread::sleep(Duration::from_millis(60));
        };
        let fake_now = |kind: u8, detail: u8| {
            conn.xtest_fake_input(kind, detail, 0, root, 0, 0, 0).unwrap();
        };
        let settle = || std::thread::sleep(Duration::from_millis(150));
        // Every `hotkey_action` since the last call: the listener emits from
        // its own thread.
        testing::install_recording_sink();
        let take = || fired(testing::take_events(|e| matches!(e, CoreEvent::HotkeyAction(_))));
        const CONTROL_L: u8 = 37;
        const SHIFT_L: u8 = 50;
        const KEY_M: u8 = 58;
        const KEY_A: u8 = 38;
        const KEY_B: u8 = 56;
        const KEY_S: u8 = 39;
        const SPACE: u8 = 65;

        let bindings = vec![
            Binding { id: "mute".into(), action: Action::ToggleMute, keys: vec!["Control".into(), "KeyM".into()] },
            Binding { id: "ptt".into(), action: Action::PushToTalk, keys: vec!["Mouse4".into()] },
            Binding { id: "ptm".into(), action: Action::PushToMute, keys: vec!["KeyB".into()] },
        ];
        let keymap_reads = || x11::KEYMAP_QUERIES.load(std::sync::atomic::Ordering::Relaxed);
        set_bindings(&bindings);
        x11::apply(&bindings, false);
        settle();
        assert_eq!(status().state, "active", "{:?}", status().detail);
        assert!(status().failed.is_empty());
        take();
        let reads_at_start = keymap_reads();

        // Ctrl+M fires toggle mute once, auto-repeat-free.
        fake(2, CONTROL_L);
        fake(2, KEY_M);
        fake(3, KEY_M);
        fake(3, CONTROL_L);
        settle();
        assert_eq!(take(), vec![(Action::ToggleMute, true)]);

        // Exact modifiers: Ctrl+Shift+M is not Ctrl+M; M alone isn't either.
        fake(2, CONTROL_L);
        fake(2, SHIFT_L);
        fake(2, KEY_M);
        fake(3, KEY_M);
        fake(3, SHIFT_L);
        fake(3, CONTROL_L);
        fake(2, KEY_M);
        fake(3, KEY_M);
        settle();
        assert_eq!(take(), vec![]);

        // Push to talk on a side button: press and release both arrive,
        // and the voice gate sees the hold.
        fake(4, 8);
        settle();
        assert_eq!(take(), vec![(Action::PushToTalk, true)]);
        assert!(hub().held.get(&Action::PushToTalk).is_some_and(|s| !s.is_empty()));
        fake(5, 8);
        settle();
        assert_eq!(take(), vec![(Action::PushToTalk, false)]);

        // A tap faster than the 10 ms sampling still counts once.
        fake(2, CONTROL_L);
        fake_now(2, KEY_M);
        fake_now(3, KEY_M);
        conn.flush().unwrap();
        settle();
        fake(3, CONTROL_L);
        settle();
        assert_eq!(take(), vec![(Action::ToggleMute, true)]);

        // Typing unbound keys — idle, and while mouse push-to-talk is held —
        // fires nothing.
        for kc in [KEY_A, KEY_S, SPACE] {
            fake(2, kc);
            fake(3, kc);
        }
        fake(4, 8);
        for kc in [KEY_A, KEY_S, SPACE] {
            fake(2, kc);
            fake(3, kc);
        }
        fake(5, 8);
        settle();
        assert_eq!(take(), vec![(Action::PushToTalk, true), (Action::PushToTalk, false)]);
        // Toggles and a mouse hold never read the keyboard's state.
        assert_eq!(keymap_reads(), reads_at_start, "keymap read outside a key hold");

        // A hold on an ordinary key: the keymap is read while it's down
        // (X has no single-key question), and only then.
        fake(2, KEY_B);
        for kc in [KEY_A, KEY_S] {
            fake(2, kc);
            fake(3, kc);
        }
        fake(3, KEY_B);
        settle();
        assert_eq!(take(), vec![(Action::PushToMute, true), (Action::PushToMute, false)]);
        let during_hold = keymap_reads();
        assert!(during_hold > reads_at_start);
        fake(2, KEY_A);
        fake(3, KEY_A);
        settle();
        assert_eq!(keymap_reads(), during_hold, "keymap read after the hold ended");

        // Unbinding drops every grab and ends the listener thread.
        set_bindings(&[]);
        x11::apply(&[], false);
        settle();
        fake(2, CONTROL_L);
        fake(2, KEY_M);
        fake(3, KEY_M);
        fake(3, CONTROL_L);
        settle();
        assert_eq!(take(), vec![]);
        assert_eq!(status().state, "idle");
    }

    #[test]
    fn action_names_round_trip() {
        for a in [
            Action::ToggleMute,
            Action::ToggleDeafen,
            Action::PushToTalk,
            Action::PushToMute,
            Action::PushToWhisper,
            Action::LeaveVoice,
            Action::AnswerCall,
            Action::DeclineCall,
            Action::RevokeRemoteControl,
            Action::ToggleOverlayLock,
            Action::HoldOverlayInteract,
            Action::ToggleOverlayVisible,
            Action::SaveClip,
            Action::FrequencyUp,
            Action::FrequencyDown,
        ] {
            let name = serde_json::to_value(a).unwrap();
            assert_eq!(Action::parse(name.as_str().unwrap()), Some(a));
        }
        assert_eq!(Action::parse("toggle_mute"), Some(Action::ToggleMute));
        assert_eq!(Action::parse("toggle_overlay_lock"), Some(Action::ToggleOverlayLock));
        assert_eq!(Action::parse("hold_overlay_interact"), Some(Action::HoldOverlayInteract));
        assert_eq!(Action::parse("toggle_overlay_visible"), Some(Action::ToggleOverlayVisible));
        assert!(!Action::ToggleOverlayLock.is_hold());
        assert!(Action::HoldOverlayInteract.is_hold());
        assert!(!Action::ToggleOverlayVisible.is_hold());
        assert_eq!(Action::ToggleOverlayLock.label(), "Toggle overlay interaction");
        assert_eq!(Action::HoldOverlayInteract.label(), "Hold to interact with overlay");
        assert_eq!(Action::ToggleOverlayVisible.label(), "Toggle overlay visibility");
        assert_eq!(Action::parse("launch_rockets"), None);
    }
}
