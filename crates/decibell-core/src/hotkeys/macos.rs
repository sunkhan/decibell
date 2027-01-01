//! macOS: Carbon HIToolbox bound-keys-only global hotkeys (`RegisterEventHotKey`).
//!
//! **Bound-keys-only guarantee** (standing decision, `CLAUDE.md`):
//! - NEVER installs a `CGEventTap`, NSEvent global monitor, or any keyboard hook.
//! - Uses only Carbon's `InstallApplicationEventHandler` (`kEventHotKeyPressed` /
//!   `kEventHotKeyReleased`) + `RegisterEventHotKey` with signature `'DCBL'` on
//!   explicitly bound shortcuts. macOS delivers events ONLY for those exact combos,
//!   requiring zero Accessibility or Input Monitoring TCC permissions and zero
//!   background threads or polling timers.
//!
//! **Eligibility & focused-fallback rules**:
//! - Both **press actions** (mute, deafen, leave, answer, decline, overlay toggles,
//!   save clip, etc.) AND **hold actions** (push-to-talk, push-to-mute, push-to-whisper,
//!   hold-to-interact) register globally via Carbon when eligible (`kEventHotKeyPressed`
//!   + `kEventHotKeyReleased`).
//! - A combo is eligible for Carbon global registration when it has a single non-modifier
//!   main key with a known macOS virtual keycode, uses only generic modifiers
//!   (`Meta` -> `cmdKey`, `Shift` -> `shiftKey`, `Alt` -> `optionKey`, `Control` ->
//!   `controlKey`), and either includes a command modifier (`Meta` / `Control` / `Alt`)
//!   OR uses a key that types nothing (`F1`–`F20`, `Pause`, `ScrollLock`, media / volume /
//!   browser / launch keys).
//! - **Ineligible combos** — bare typing keys (`KeyV`, `Space`, `Enter`), Shift-only
//!   typing keys (`Shift+KeyM`), mouse buttons (`Mouse3`..`Mouse5`), modifier-only
//!   combos (`ControlRight`, `Control+Shift`), sided modifiers, or multi-key combos —
//!   are NEVER registered globally (they would swallow normal typing in other apps or
//!   cannot be represented by Carbon). Because `Status.focused_fallback` is `true`, the
//!   GPUI window still matches and injects them while Decibell itself is focused.
//! - Pausing hotkeys (while recording a keybind in Settings) drops every Carbon
//!   registration so the recorder sees the keys, then restores them on resume.

#![cfg(target_os = "macos")]

use std::sync::{Mutex, MutexGuard, OnceLock};

use super::{keys, update_status, Action, Binding};

/// Carbon HIToolbox modifier masks (`<HIToolbox/Events.h>`).
pub(crate) const MOD_CMD: u32 = 1 << 8; // cmdKey
pub(crate) const MOD_SHIFT: u32 = 1 << 9; // shiftKey
pub(crate) const MOD_OPTION: u32 = 1 << 11; // optionKey
pub(crate) const MOD_CONTROL: u32 = 1 << 12; // controlKey

#[repr(C)]
struct DecibellHotkeySpec {
    slot_id: u32,
    keycode: u32,
    modifiers: u32,
}

extern "C" {
    fn decibell_macos_hotkeys_set(
        generation: u64,
        specs: *const DecibellHotkeySpec,
        count: usize,
        event_cb: extern "C" fn(slot_id: u32, pressed: bool),
        apply_cb: extern "C" fn(generation: u64, results: *const bool, count: usize),
    );
}

/// One binding eligible for Carbon `RegisterEventHotKey`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Registration {
    id: String,
    action: Action,
    mods: u32,
    keycode: u32,
}

struct State {
    bindings: Vec<Binding>,
    paused: bool,
    generation: u64,
    /// Monotonically increasing non-zero Carbon `EventHotKeyID.id` counter so stale events from
    /// an earlier generation arriving before `dispatch_async` completes can never alias new slots.
    next_slot_id: u32,
    /// Slot table for `generation`: `(slot_id, binding_id, action)`.
    slots: Vec<(u32, String, Action)>,
    has_bindings: bool,
    ineligible_ids: Vec<String>,
}

fn state() -> MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE
        .get_or_init(|| {
            Mutex::new(State {
                bindings: Vec::new(),
                paused: false,
                generation: 0,
                next_slot_id: 1,
                slots: Vec::new(),
                has_bindings: false,
                ineligible_ids: Vec::new(),
            })
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub fn apply(bindings: &[Binding]) {
    let payload = {
        let mut st = state();
        st.bindings = bindings.to_vec();
        prepare_reconcile(&mut st)
    };
    dispatch_to_carbon(payload);
}

/// Called by `super::set_paused` while Settings records a keybind.
pub fn set_paused(paused: bool) {
    let payload = {
        let mut st = state();
        if st.paused == paused {
            return;
        }
        st.paused = paused;
        prepare_reconcile(&mut st)
    };
    dispatch_to_carbon(payload);
}

struct ReconcilePayload {
    generation: u64,
    specs: Vec<DecibellHotkeySpec>,
}

fn prepare_reconcile(st: &mut State) -> ReconcilePayload {
    st.generation = st.generation.wrapping_add(1);
    let (regs, ineligible) = plan(&st.bindings, |k| keys::macos_keycode(k).map(u32::from));
    let wanted = if st.paused { Vec::new() } else { regs };

    st.slots.clear();
    let mut specs = Vec::with_capacity(wanted.len());
    for r in wanted {
        let slot_id = st.next_slot_id;
        st.next_slot_id = st.next_slot_id.wrapping_add(1);
        if st.next_slot_id == 0 {
            st.next_slot_id = 1;
        }
        st.slots.push((slot_id, r.id, r.action));
        specs.push(DecibellHotkeySpec {
            slot_id,
            keycode: r.keycode,
            modifiers: r.mods,
        });
    }
    st.has_bindings = !st.bindings.is_empty();
    st.ineligible_ids = ineligible.into_iter().map(|b| b.id).collect();

    ReconcilePayload {
        generation: st.generation,
        specs,
    }
}

fn dispatch_to_carbon(payload: ReconcilePayload) {
    let ptr = if payload.specs.is_empty() {
        std::ptr::null()
    } else {
        payload.specs.as_ptr()
    };
    // SAFETY: `decibell_macos_hotkeys_set` copies `specs` synchronously before returning
    // (or applying inline on the main thread), and our callbacks are static `extern "C"` fns.
    unsafe {
        decibell_macos_hotkeys_set(
            payload.generation,
            ptr,
            payload.specs.len(),
            on_hotkey_event,
            on_apply_complete,
        );
    }
}

extern "C" fn on_hotkey_event(slot_id: u32, pressed: bool) {
    let hit = {
        let st = state();
        if st.paused {
            return;
        }
        st.slots
            .iter()
            .find(|(id, _, _)| *id == slot_id)
            .map(|(_, binding_id, action)| (binding_id.clone(), *action))
    };
    if let Some((id, action)) = hit {
        super::dispatch(&id, action, pressed);
    }
}

extern "C" fn on_apply_complete(generation: u64, results: *const bool, count: usize) {
    let outcome = {
        let st = state();
        if st.generation != generation {
            return;
        }
        let res_slice: &[bool] = if count > 0 && !results.is_null() {
            // SAFETY: shim guarantees `results` points to `count` valid `bool`s for this call.
            unsafe { std::slice::from_raw_parts(results, count) }
        } else {
            &[]
        };

        let mut registered = Vec::new();
        let mut failed = Vec::new();
        for (idx, (_, id, _)) in st.slots.iter().enumerate() {
            if res_slice.get(idx).copied().unwrap_or(false) {
                registered.push(id.clone());
            } else {
                failed.push(id.clone());
            }
        }
        (st.has_bindings, st.paused, registered, failed, st.ineligible_ids.len())
    };

    let (has_bindings, paused, registered, failed, ineligible_count) = outcome;
    let detail = if paused {
        None
    } else {
        match (failed.len(), ineligible_count) {
            (0, 0) => None,
            (f, 0) => Some(format!(
                "{f} combo(s) could not be registered globally (already used by macOS or another app)"
            )),
            (0, i) => Some(format!(
                "{i} binding(s) only work while Decibell is focused (use Cmd/Ctrl/Option + key or an F-key for global hotkeys)"
            )),
            (f, i) => Some(format!(
                "{f} combo(s) conflict with macOS or another app; {i} binding(s) only work while Decibell is focused"
            )),
        }
    };

    update_status(|s| {
        s.state = if has_bindings { "active" } else { "idle" };
        s.detail = detail;
        s.failed = failed;
        s.registered = registered;
    });
}

/// Split `bindings` into Carbon-eligible global registrations and focused-fallback-only bindings.
fn plan(
    bindings: &[Binding],
    keycode_of: impl Fn(&str) -> Option<u32>,
) -> (Vec<Registration>, Vec<Binding>) {
    let mut regs = Vec::new();
    let mut ineligible = Vec::new();
    for b in bindings {
        match registration(b, &keycode_of) {
            Some((mods, keycode)) => regs.push(Registration {
                id: b.id.clone(),
                action: b.action,
                mods,
                keycode,
            }),
            None => ineligible.push(b.clone()),
        }
    }
    (regs, ineligible)
}

/// Carbon `(modifiers, virtual_keycode)` for a binding (both press and hold actions),
/// or `None` when it must remain focused-fallback-only: mouse buttons, modifier-only
/// and sided-modifier combos, two non-modifier keys, unmapped keys, and typing keys
/// without Cmd / Option / Control.
fn registration(b: &Binding, keycode_of: &impl Fn(&str) -> Option<u32>) -> Option<(u32, u32)> {
    let mut mods = 0u32;
    let mut main: Option<&str> = None;
    for k in &b.keys {
        if keys::is_mouse(k) || keys::sided_modifier(k).is_some() {
            return None;
        }
        if let Some(m) = keys::generic_modifier(k) {
            mods |= match m {
                keys::Modifier::Meta => MOD_CMD,
                keys::Modifier::Shift => MOD_SHIFT,
                keys::Modifier::Alt => MOD_OPTION,
                keys::Modifier::Control => MOD_CONTROL,
            };
            continue;
        }
        if main.replace(k.as_str()).is_some() {
            return None;
        }
    }
    let main = main?;
    let command = mods & (MOD_CMD | MOD_OPTION | MOD_CONTROL) != 0;
    if !command && !types_nothing(main) {
        return None;
    }
    Some((mods, keycode_of(main)?))
}

/// Keys that type nothing and that a bare (or Shift-only) binding can safely claim globally:
/// F1–F24, Pause, Scroll Lock, media / volume / browser / launch keys.
/// Everything else bound bare or with Shift alone stays focused-fallback-only so normal
/// typing in other apps is never hijacked.
fn types_nothing(key: &str) -> bool {
    key.strip_prefix('F')
        .is_some_and(|n| n.parse::<u8>().is_ok_and(|n| (1..=24).contains(&n)))
        || matches!(key, "Pause" | "ScrollLock")
        || ["Media", "AudioVolume", "Browser", "Launch"]
            .iter()
            .any(|p| key.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(id: &str, action: Action, keys: &[&str]) -> Binding {
        Binding {
            id: id.into(),
            action,
            keys: keys.iter().map(|k| k.to_string()).collect(),
        }
    }

    fn real_kc(k: &str) -> Option<u32> {
        keys::macos_keycode(k).map(u32::from)
    }

    #[test]
    fn eligible_press_and_hold_combos_with_command_modifiers_register() {
        // Modifier bit mapping: Meta -> cmdKey, Shift -> shiftKey, Alt -> optionKey, Control -> controlKey.
        assert_eq!(
            registration(&b("a", Action::ToggleMute, &["Meta", "KeyM"]), &real_kc),
            Some((MOD_CMD, 0x2e))
        );
        assert_eq!(
            registration(
                &b("b", Action::ToggleDeafen, &["Control", "Shift", "KeyD"]),
                &real_kc
            ),
            Some((MOD_CONTROL | MOD_SHIFT, 0x02))
        );
        assert_eq!(
            registration(&b("c", Action::LeaveVoice, &["Alt", "Meta", "KeyA"]), &real_kc),
            Some((MOD_OPTION | MOD_CMD, 0x00))
        );
        // Eligible hold actions (PTT / PTM / Whisper / Overlay) also register via Carbon!
        assert_eq!(
            registration(&b("ptt", Action::PushToTalk, &["Control", "KeyV"]), &real_kc),
            Some((MOD_CONTROL, 0x09))
        );
        assert_eq!(
            registration(&b("ptm", Action::PushToMute, &["Alt", "KeyB"]), &real_kc),
            Some((MOD_OPTION, 0x0b))
        );
        assert_eq!(
            registration(
                &b("wh", Action::PushToWhisper, &["Meta", "Shift", "KeyW"]),
                &real_kc
            ),
            Some((MOD_CMD | MOD_SHIFT, 0x0d))
        );
        assert_eq!(
            registration(
                &b("ov", Action::HoldOverlayInteract, &["Control", "F13"]),
                &real_kc
            ),
            Some((MOD_CONTROL, 0x69))
        );
    }

    #[test]
    fn bare_and_shift_only_typing_keys_are_rejected() {
        assert_eq!(registration(&b("a", Action::ToggleMute, &["KeyM"]), &real_kc), None);
        assert_eq!(
            registration(&b("b", Action::ToggleMute, &["Shift", "KeyM"]), &real_kc),
            None
        );
        assert_eq!(registration(&b("c", Action::PushToTalk, &["KeyV"]), &real_kc), None);
        assert_eq!(
            registration(&b("d", Action::PushToTalk, &["Shift", "Space"]), &real_kc),
            None
        );
        assert_eq!(registration(&b("e", Action::ToggleMute, &["Space"]), &real_kc), None);
        assert_eq!(registration(&b("f", Action::ToggleMute, &["Enter"]), &real_kc), None);
    }

    #[test]
    fn f_keys_register_bare_or_with_shift() {
        assert_eq!(
            registration(&b("a", Action::ToggleMute, &["F13"]), &real_kc),
            Some((0, 0x69))
        );
        assert_eq!(
            registration(&b("b", Action::PushToTalk, &["F19"]), &real_kc),
            Some((0, 0x50))
        );
        assert_eq!(
            registration(&b("c", Action::ToggleDeafen, &["Shift", "F5"]), &real_kc),
            Some((MOD_SHIFT, 0x60))
        );
        assert_eq!(
            registration(&b("d", Action::ToggleMute, &["AudioVolumeMute"]), &real_kc),
            Some((0, 0x4a))
        );
        // F21+ have no macOS virtual keycode in keys::KEYS.
        assert_eq!(registration(&b("e", Action::ToggleMute, &["F21"]), &real_kc), None);
        assert_eq!(registration(&b("f", Action::ToggleMute, &["F25"]), &real_kc), None);
    }

    #[test]
    fn mouse_buttons_modifier_only_sided_modifiers_and_multi_key_are_rejected() {
        assert_eq!(registration(&b("a", Action::PushToTalk, &["Mouse4"]), &real_kc), None);
        assert_eq!(registration(&b("b", Action::ToggleMute, &["Mouse5"]), &real_kc), None);
        assert_eq!(
            registration(&b("c", Action::ToggleMute, &["Control", "Mouse3"]), &real_kc),
            None
        );
        assert_eq!(
            registration(&b("d", Action::PushToTalk, &["ControlRight"]), &real_kc),
            None
        );
        assert_eq!(
            registration(&b("e", Action::ToggleMute, &["ControlLeft", "KeyM"]), &real_kc),
            None
        );
        assert_eq!(
            registration(&b("f", Action::ToggleMute, &["Control", "Shift"]), &real_kc),
            None
        );
        assert_eq!(
            registration(&b("g", Action::ToggleMute, &["Control", "KeyA", "KeyB"]), &real_kc),
            None
        );
        assert_eq!(registration(&b("h", Action::ToggleMute, &[]), &real_kc), None);
    }

    #[test]
    fn plan_splits_eligible_and_ineligible_bindings() {
        let all = vec![
            b("mute", Action::ToggleMute, &["Meta", "Shift", "KeyM"]),
            b("ptt_ok", Action::PushToTalk, &["F13"]),
            b("ptt_mouse", Action::PushToTalk, &["Mouse4"]),
            b("bare_typing", Action::LeaveVoice, &["KeyL"]),
            b("shift_typing", Action::ToggleDeafen, &["Shift", "KeyD"]),
        ];
        let (regs, ineligible) = plan(&all, real_kc);
        assert_eq!(
            regs.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["mute", "ptt_ok"]
        );
        assert_eq!(
            ineligible.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            ["ptt_mouse", "bare_typing", "shift_typing"]
        );
    }
}
