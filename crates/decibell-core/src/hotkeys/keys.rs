//! Physical key identity. Bindings name keys by DOM `KeyboardEvent.code`
//! (layout-independent, recorded in the renderer); the listeners see
//! evdev codes (X11 keycode - 8), Windows set-1 scancodes, or macOS
//! Carbon virtual keycodes (`kVK_*`). `KEYS` is generated from Chromium's
//! `ui/events/keycodes/dom/dom_code_data.inc` (columns: code, evdev, win,
//! mac; `0xe0xx` = E0-extended, 0 = none for evdev/win, `0xffff` = none
//! for mac since `0x00` is `KeyA`) so all four spellings agree with what
//! Chromium itself reports.

const NO_MAC_KEY: u16 = 0xffff;

/// (DOM code, evdev code, Windows scancode, macOS virtual keycode)
const KEYS: &[(&str, u16, u16, u16)] = &[
    ("KeyA", 30, 0x001e, 0x00),
    ("KeyB", 48, 0x0030, 0x0b),
    ("KeyC", 46, 0x002e, 0x08),
    ("KeyD", 32, 0x0020, 0x02),
    ("KeyE", 18, 0x0012, 0x0e),
    ("KeyF", 33, 0x0021, 0x03),
    ("KeyG", 34, 0x0022, 0x05),
    ("KeyH", 35, 0x0023, 0x04),
    ("KeyI", 23, 0x0017, 0x22),
    ("KeyJ", 36, 0x0024, 0x26),
    ("KeyK", 37, 0x0025, 0x28),
    ("KeyL", 38, 0x0026, 0x25),
    ("KeyM", 50, 0x0032, 0x2e),
    ("KeyN", 49, 0x0031, 0x2d),
    ("KeyO", 24, 0x0018, 0x1f),
    ("KeyP", 25, 0x0019, 0x23),
    ("KeyQ", 16, 0x0010, 0x0c),
    ("KeyR", 19, 0x0013, 0x0f),
    ("KeyS", 31, 0x001f, 0x01),
    ("KeyT", 20, 0x0014, 0x11),
    ("KeyU", 22, 0x0016, 0x20),
    ("KeyV", 47, 0x002f, 0x09),
    ("KeyW", 17, 0x0011, 0x0d),
    ("KeyX", 45, 0x002d, 0x07),
    ("KeyY", 21, 0x0015, 0x10),
    ("KeyZ", 44, 0x002c, 0x06),
    ("Digit1", 2, 0x0002, 0x12),
    ("Digit2", 3, 0x0003, 0x13),
    ("Digit3", 4, 0x0004, 0x14),
    ("Digit4", 5, 0x0005, 0x15),
    ("Digit5", 6, 0x0006, 0x17),
    ("Digit6", 7, 0x0007, 0x16),
    ("Digit7", 8, 0x0008, 0x1a),
    ("Digit8", 9, 0x0009, 0x1c),
    ("Digit9", 10, 0x000a, 0x19),
    ("Digit0", 11, 0x000b, 0x1d),
    ("Enter", 28, 0x001c, 0x24),
    ("Escape", 1, 0x0001, 0x35),
    ("Backspace", 14, 0x000e, 0x33),
    ("Tab", 15, 0x000f, 0x30),
    ("Space", 57, 0x0039, 0x31),
    ("Minus", 12, 0x000c, 0x1b),
    ("Equal", 13, 0x000d, 0x18),
    ("BracketLeft", 26, 0x001a, 0x21),
    ("BracketRight", 27, 0x001b, 0x1e),
    ("Backslash", 43, 0x002b, 0x2a),
    ("Semicolon", 39, 0x0027, 0x29),
    ("Quote", 40, 0x0028, 0x27),
    ("Backquote", 41, 0x0029, 0x32),
    ("Comma", 51, 0x0033, 0x2b),
    ("Period", 52, 0x0034, 0x2f),
    ("Slash", 53, 0x0035, 0x2c),
    ("CapsLock", 58, 0x003a, 0x39),
    ("F1", 59, 0x003b, 0x7a),
    ("F2", 60, 0x003c, 0x78),
    ("F3", 61, 0x003d, 0x63),
    ("F4", 62, 0x003e, 0x76),
    ("F5", 63, 0x003f, 0x60),
    ("F6", 64, 0x0040, 0x61),
    ("F7", 65, 0x0041, 0x62),
    ("F8", 66, 0x0042, 0x64),
    ("F9", 67, 0x0043, 0x65),
    ("F10", 68, 0x0044, 0x6d),
    ("F11", 87, 0x0057, 0x67),
    ("F12", 88, 0x0058, 0x6f),
    ("PrintScreen", 99, 0xe037, NO_MAC_KEY),
    ("ScrollLock", 70, 0x0046, NO_MAC_KEY),
    ("Pause", 119, 0x0045, NO_MAC_KEY),
    ("Insert", 110, 0xe052, 0x72),
    ("Home", 102, 0xe047, 0x73),
    ("PageUp", 104, 0xe049, 0x74),
    ("Delete", 111, 0xe053, 0x75),
    ("End", 107, 0xe04f, 0x77),
    ("PageDown", 109, 0xe051, 0x79),
    ("ArrowRight", 106, 0xe04d, 0x7c),
    ("ArrowLeft", 105, 0xe04b, 0x7b),
    ("ArrowDown", 108, 0xe050, 0x7d),
    ("ArrowUp", 103, 0xe048, 0x7e),
    ("NumLock", 69, 0xe045, 0x47),
    ("NumpadDivide", 98, 0xe035, 0x4b),
    ("NumpadMultiply", 55, 0x0037, 0x43),
    ("NumpadSubtract", 74, 0x004a, 0x4e),
    ("NumpadAdd", 78, 0x004e, 0x45),
    ("NumpadEnter", 96, 0xe01c, 0x4c),
    ("Numpad1", 79, 0x004f, 0x53),
    ("Numpad2", 80, 0x0050, 0x54),
    ("Numpad3", 81, 0x0051, 0x55),
    ("Numpad4", 75, 0x004b, 0x56),
    ("Numpad5", 76, 0x004c, 0x57),
    ("Numpad6", 77, 0x004d, 0x58),
    ("Numpad7", 71, 0x0047, 0x59),
    ("Numpad8", 72, 0x0048, 0x5b),
    ("Numpad9", 73, 0x0049, 0x5c),
    ("Numpad0", 82, 0x0052, 0x52),
    ("NumpadDecimal", 83, 0x0053, 0x41),
    ("IntlBackslash", 86, 0x0056, 0x0a),
    ("ContextMenu", 127, 0xe05d, 0x6e),
    ("Power", 116, 0xe05e, NO_MAC_KEY),
    ("NumpadEqual", 117, 0x0059, 0x51),
    ("F13", 183, 0x0064, 0x69),
    ("F14", 184, 0x0065, 0x6b),
    ("F15", 185, 0x0066, 0x71),
    ("F16", 186, 0x0067, 0x6a),
    ("F17", 187, 0x0068, 0x40),
    ("F18", 188, 0x0069, 0x4f),
    ("F19", 189, 0x006a, 0x50),
    ("F20", 190, 0x006b, 0x5a),
    ("F21", 191, 0x006c, NO_MAC_KEY),
    ("F22", 192, 0x006d, NO_MAC_KEY),
    ("F23", 193, 0x006e, NO_MAC_KEY),
    ("F24", 194, 0x0076, NO_MAC_KEY),
    ("Open", 134, 0x0000, NO_MAC_KEY),
    ("Help", 138, 0xe03b, NO_MAC_KEY),
    ("Select", 132, 0x0000, NO_MAC_KEY),
    ("Again", 129, 0x0000, NO_MAC_KEY),
    ("Undo", 131, 0xe008, NO_MAC_KEY),
    ("Cut", 137, 0xe017, NO_MAC_KEY),
    ("Copy", 133, 0xe018, NO_MAC_KEY),
    ("Paste", 135, 0xe00a, NO_MAC_KEY),
    ("Find", 136, 0x0000, NO_MAC_KEY),
    ("AudioVolumeMute", 113, 0xe020, 0x4a),
    ("AudioVolumeUp", 115, 0xe030, 0x48),
    ("AudioVolumeDown", 114, 0xe02e, 0x49),
    ("NumpadComma", 121, 0x007e, 0x5f),
    ("IntlRo", 89, 0x0073, 0x5e),
    ("KanaMode", 93, 0x0070, NO_MAC_KEY),
    ("IntlYen", 124, 0x007d, 0x5d),
    ("Convert", 92, 0x0079, NO_MAC_KEY),
    ("NonConvert", 94, 0x007b, NO_MAC_KEY),
    ("Lang1", 122, 0x0072, 0x68),
    ("Lang2", 123, 0x0071, 0x66),
    ("Lang3", 90, 0x0078, NO_MAC_KEY),
    ("Lang4", 91, 0x0077, NO_MAC_KEY),
    ("Lang5", 85, 0x0000, NO_MAC_KEY),
    ("NumpadParenLeft", 179, 0x0000, NO_MAC_KEY),
    ("NumpadParenRight", 180, 0x0000, NO_MAC_KEY),
    ("ControlLeft", 29, 0x001d, 0x3b),
    ("ShiftLeft", 42, 0x002a, 0x38),
    ("AltLeft", 56, 0x0038, 0x3a),
    ("MetaLeft", 125, 0xe05b, 0x37),
    ("ControlRight", 97, 0xe01d, 0x3e),
    ("ShiftRight", 54, 0x0036, 0x3c),
    ("AltRight", 100, 0xe038, 0x3d),
    ("MetaRight", 126, 0xe05c, 0x36),
    ("BrightnessUp", 225, 0x0000, NO_MAC_KEY),
    ("BrightnessDown", 224, 0x0000, NO_MAC_KEY),
    ("MediaPlay", 207, 0x0000, NO_MAC_KEY),
    ("MediaPause", 201, 0x0000, NO_MAC_KEY),
    ("MediaRecord", 167, 0x0000, NO_MAC_KEY),
    ("MediaFastForward", 208, 0x0000, NO_MAC_KEY),
    ("MediaRewind", 168, 0x0000, NO_MAC_KEY),
    ("MediaTrackNext", 163, 0xe019, NO_MAC_KEY),
    ("MediaTrackPrevious", 165, 0xe010, NO_MAC_KEY),
    ("MediaStop", 166, 0xe024, NO_MAC_KEY),
    ("Eject", 161, 0xe02c, NO_MAC_KEY),
    ("MediaPlayPause", 164, 0xe022, NO_MAC_KEY),
    ("MediaSelect", 171, 0xe06d, NO_MAC_KEY),
    ("LaunchMail", 155, 0xe06c, NO_MAC_KEY),
    ("LaunchApp2", 140, 0xe021, NO_MAC_KEY),
    ("LaunchApp1", 144, 0xe06b, NO_MAC_KEY),
    ("LaunchControlPanel", 579, 0x0000, NO_MAC_KEY),
    ("SelectTask", 580, 0x0000, NO_MAC_KEY),
    ("LaunchScreenSaver", 581, 0x0000, NO_MAC_KEY),
    ("LaunchAssistant", 583, 0x0000, NO_MAC_KEY),
    ("BrowserSearch", 217, 0xe065, NO_MAC_KEY),
    ("BrowserHome", 172, 0xe032, NO_MAC_KEY),
    ("BrowserBack", 158, 0xe06a, NO_MAC_KEY),
    ("BrowserForward", 159, 0xe069, NO_MAC_KEY),
    ("BrowserStop", 128, 0xe068, NO_MAC_KEY),
    ("BrowserRefresh", 173, 0xe067, NO_MAC_KEY),
    ("BrowserFavorites", 156, 0xe066, NO_MAC_KEY),
    ("ZoomToggle", 372, 0x0000, NO_MAC_KEY),
    ("MailReply", 232, 0x0000, NO_MAC_KEY),
    ("MailForward", 233, 0x0000, NO_MAC_KEY),
    ("MailSend", 231, 0x0000, NO_MAC_KEY),
    ("KeyboardLayoutSelect", 584, 0x0000, NO_MAC_KEY),
    ("ShowAllWindows", 120, 0x0000, NO_MAC_KEY),
];

pub const MOUSE_MIDDLE: &str = "Mouse3";
pub const MOUSE_BACK: &str = "Mouse4";
pub const MOUSE_FORWARD: &str = "Mouse5";

pub fn is_mouse(key: &str) -> bool {
    matches!(key, MOUSE_MIDDLE | MOUSE_BACK | MOUSE_FORWARD)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Modifier {
    Control,
    Shift,
    Alt,
    Meta,
}

impl Modifier {
    pub const ALL: [Modifier; 4] = [Modifier::Control, Modifier::Shift, Modifier::Alt, Modifier::Meta];

    fn bit(self) -> u8 {
        match self {
            Modifier::Control => 1,
            Modifier::Shift => 2,
            Modifier::Alt => 4,
            Modifier::Meta => 8,
        }
    }

    /// The portal's (XDG shortcuts spec) modifier spelling.
    fn portal_name(self) -> &'static str {
        match self {
            Modifier::Control => "CTRL",
            Modifier::Shift => "SHIFT",
            Modifier::Alt => "ALT",
            Modifier::Meta => "LOGO",
        }
    }
}

/// Windows set-1 scancode (`0xe0xx` = extended) for an evdev keycode.
pub fn evdev_to_win_scancode(evdev: u16) -> Option<u16> {
    if evdev == 0 {
        return None;
    }
    KEYS.iter()
        .find(|&&(_, e, _, _)| e == evdev)
        .and_then(|&(_, _, w, _)| (w != 0).then_some(w))
}

/// Generic modifier names a binding may use (either side matches).
pub fn generic_modifier(key: &str) -> Option<Modifier> {
    match key {
        "Control" => Some(Modifier::Control),
        "Shift" => Some(Modifier::Shift),
        "Alt" => Some(Modifier::Alt),
        "Meta" => Some(Modifier::Meta),
        _ => None,
    }
}

/// The modifier a physical (sided) key belongs to.
pub fn sided_modifier(key: &str) -> Option<Modifier> {
    match key {
        "ControlLeft" | "ControlRight" => Some(Modifier::Control),
        "ShiftLeft" | "ShiftRight" => Some(Modifier::Shift),
        "AltLeft" | "AltRight" => Some(Modifier::Alt),
        "MetaLeft" | "MetaRight" => Some(Modifier::Meta),
        _ => None,
    }
}

/// Bitset of modifiers, for the exact-modifier check on press actions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods(u8);

impl Mods {
    pub fn insert(&mut self, m: Modifier) {
        self.0 |= m.bit();
    }
}

/// Every physical modifier key. The Windows poller watches these alongside
/// the bound keys when a press binding needs its modifiers to match exactly.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const SIDED_MODIFIERS: [&str; 8] = [
    "ControlLeft",
    "ControlRight",
    "ShiftLeft",
    "ShiftRight",
    "AltLeft",
    "AltRight",
    "MetaLeft",
    "MetaRight",
];

/// evdev code of a key (X11 keycode = this + 8).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn evdev_code(key: &str) -> Option<u16> {
    KEYS.iter().find(|k| k.0 == key).map(|k| k.1).filter(|&c| c != 0)
}

/// Windows set-1 scancode of a key (`0xe0xx` = extended).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn win_scancode(key: &str) -> Option<u16> {
    KEYS.iter().find(|k| k.0 == key).map(|k| k.2).filter(|&c| c != 0)
}

/// macOS Carbon / AppKit virtual keycode (`kVK_*`, where `0x00` is `KeyA`).
pub fn macos_keycode(key: &str) -> Option<u16> {
    KEYS.iter().find(|k| k.0 == key).map(|k| k.3).filter(|&c| c != NO_MAC_KEY)
}

/// Windows virtual-key codes that don't depend on the keyboard layout.
/// Character keys (letters, digits, punctuation) return None: their VK
/// comes from `MapVirtualKey(scancode)` under the active layout.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn win_fixed_vk(key: &str) -> Option<u16> {
    if let Some(n) = key.strip_prefix('F').and_then(|n| n.parse::<u16>().ok()) {
        return (1..=24).contains(&n).then(|| 0x70 + n - 1);
    }
    if let Some(n) = key.strip_prefix("Numpad").and_then(|n| n.parse::<u16>().ok()) {
        return (n <= 9).then(|| 0x60 + n);
    }
    Some(match key {
        MOUSE_MIDDLE => 0x04,
        MOUSE_BACK => 0x05,
        MOUSE_FORWARD => 0x06,
        "ShiftLeft" => 0xa0,
        "ShiftRight" => 0xa1,
        "ControlLeft" => 0xa2,
        "ControlRight" => 0xa3,
        "AltLeft" => 0xa4,
        "AltRight" => 0xa5,
        "MetaLeft" => 0x5b,
        "MetaRight" => 0x5c,
        "Backspace" => 0x08,
        "Tab" => 0x09,
        // Windows has one VK for both Enters.
        "Enter" | "NumpadEnter" => 0x0d,
        "Pause" => 0x13,
        "CapsLock" => 0x14,
        "Escape" => 0x1b,
        "Space" => 0x20,
        "PageUp" => 0x21,
        "PageDown" => 0x22,
        "End" => 0x23,
        "Home" => 0x24,
        "ArrowLeft" => 0x25,
        "ArrowUp" => 0x26,
        "ArrowRight" => 0x27,
        "ArrowDown" => 0x28,
        "PrintScreen" => 0x2c,
        "Insert" => 0x2d,
        "Delete" => 0x2e,
        "ContextMenu" => 0x5d,
        "NumpadMultiply" => 0x6a,
        "NumpadAdd" => 0x6b,
        "NumpadSubtract" => 0x6d,
        "NumpadDecimal" => 0x6e,
        "NumpadDivide" => 0x6f,
        "NumLock" => 0x90,
        "ScrollLock" => 0x91,
        "AudioVolumeMute" => 0xad,
        "AudioVolumeDown" => 0xae,
        "AudioVolumeUp" => 0xaf,
        "MediaTrackNext" => 0xb0,
        "MediaTrackPrevious" => 0xb1,
        "MediaStop" => 0xb2,
        "MediaPlayPause" => 0xb3,
        _ => return None,
    })
}

/// Canonical `&'static str` for a key a binding names, so the listener
/// side can compare by value without allocating. None for unknown keys.
pub fn intern(key: &str) -> Option<&'static str> {
    if let Some(k) = KEYS.iter().find(|k| k.0 == key) {
        return Some(k.0);
    }
    [MOUSE_MIDDLE, MOUSE_BACK, MOUSE_FORWARD, "Control", "Shift", "Alt", "Meta"]
        .into_iter()
        .find(|k| *k == key)
}

/// XKB keysym name (US layout) for the portal's `preferred_trigger`.
fn keysym_name(code: &str) -> Option<&'static str> {
    const LETTERS: [&str; 26] = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r",
        "s", "t", "u", "v", "w", "x", "y", "z",
    ];
    const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    const KP_DIGITS: [&str; 10] = [
        "KP_0", "KP_1", "KP_2", "KP_3", "KP_4", "KP_5", "KP_6", "KP_7", "KP_8", "KP_9",
    ];
    const F_KEYS: [&str; 24] = [
        "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "F13", "F14",
        "F15", "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
    ];
    if let Some(c) = code.strip_prefix("Key") {
        let b = c.as_bytes();
        if b.len() == 1 && b[0].is_ascii_uppercase() {
            return Some(LETTERS[(b[0] - b'A') as usize]);
        }
    }
    if let Some(d) = code.strip_prefix("Digit").and_then(|d| d.parse::<usize>().ok()) {
        return DIGITS.get(d).copied();
    }
    if let Some(d) = code.strip_prefix("Numpad").and_then(|d| d.parse::<usize>().ok()) {
        return KP_DIGITS.get(d).copied();
    }
    if let Some(n) = code.strip_prefix('F').and_then(|n| n.parse::<usize>().ok()) {
        return n.checked_sub(1).and_then(|i| F_KEYS.get(i)).copied();
    }
    Some(match code {
        "Space" => "space",
        "Enter" => "Return",
        "Escape" => "Escape",
        "Backspace" => "BackSpace",
        "Tab" => "Tab",
        "Minus" => "minus",
        "Equal" => "equal",
        "BracketLeft" => "bracketleft",
        "BracketRight" => "bracketright",
        "Backslash" => "backslash",
        "Semicolon" => "semicolon",
        "Quote" => "apostrophe",
        "Backquote" => "grave",
        "Comma" => "comma",
        "Period" => "period",
        "Slash" => "slash",
        "IntlBackslash" => "less",
        "CapsLock" => "Caps_Lock",
        "PrintScreen" => "Print",
        "ScrollLock" => "Scroll_Lock",
        "Pause" => "Pause",
        "Insert" => "Insert",
        "Home" => "Home",
        "PageUp" => "Prior",
        "Delete" => "Delete",
        "End" => "End",
        "PageDown" => "Next",
        "ArrowRight" => "Right",
        "ArrowLeft" => "Left",
        "ArrowDown" => "Down",
        "ArrowUp" => "Up",
        "NumLock" => "Num_Lock",
        "NumpadDivide" => "KP_Divide",
        "NumpadMultiply" => "KP_Multiply",
        "NumpadSubtract" => "KP_Subtract",
        "NumpadAdd" => "KP_Add",
        "NumpadEnter" => "KP_Enter",
        "NumpadDecimal" => "KP_Decimal",
        "ContextMenu" => "Menu",
        "MediaPlayPause" => "XF86AudioPlay",
        "MediaStop" => "XF86AudioStop",
        "MediaTrackNext" => "XF86AudioNext",
        "MediaTrackPrevious" => "XF86AudioPrev",
        "AudioVolumeMute" => "XF86AudioMute",
        "AudioVolumeUp" => "XF86AudioRaiseVolume",
        "AudioVolumeDown" => "XF86AudioLowerVolume",
        _ => return None,
    })
}

/// `CTRL+SHIFT+m`-style trigger for the GlobalShortcuts portal. None when
/// the combo can't be one (mouse buttons, modifier-only, unmapped key);
/// the desktop then asks the user to pick the key.
pub fn portal_trigger(keys: &[String]) -> Option<String> {
    let mut mods = Mods::default();
    let mut main: Option<&'static str> = None;
    for k in keys {
        if let Some(m) = generic_modifier(k).or_else(|| sided_modifier(k)) {
            mods.insert(m);
        } else if main.is_some() {
            return None;
        } else {
            main = Some(keysym_name(k)?);
        }
    }
    let main = main?;
    let mut out = String::new();
    for m in Modifier::ALL {
        if mods.0 & m.bit() != 0 {
            out.push_str(m.portal_name());
            out.push('+');
        }
    }
    out.push_str(main);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(k: &[&str]) -> Vec<String> {
        k.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn evdev_and_scancode_spellings_agree() {
        assert_eq!(evdev_code("KeyM"), Some(50));
        assert_eq!(win_scancode("KeyM"), Some(0x32));
        assert_eq!(macos_keycode("KeyA"), Some(0x00));
        assert_eq!(macos_keycode("KeyM"), Some(0x2e));
        assert_eq!(evdev_code("ControlRight"), Some(97));
        assert_eq!(win_scancode("ControlRight"), Some(0xe01d));
        assert_eq!(macos_keycode("ControlRight"), Some(0x3e));
        assert_eq!(win_scancode("NumLock"), Some(0xe045));
        assert_eq!(evdev_code("F13"), Some(183));
        assert_eq!(macos_keycode("F13"), Some(0x69));
        assert_eq!(evdev_code("Mouse4"), None);
        assert_eq!(macos_keycode("Mouse4"), None);
        for m in SIDED_MODIFIERS {
            assert!(
                evdev_code(m).is_some() && win_fixed_vk(m).is_some() && macos_keycode(m).is_some(),
                "{}",
                m
            );
        }
    }

    #[test]
    fn fixed_virtual_keys() {
        assert_eq!(win_fixed_vk("F1"), Some(0x70));
        assert_eq!(win_fixed_vk("F24"), Some(0x87));
        assert_eq!(win_fixed_vk("F25"), None);
        assert_eq!(win_fixed_vk("Numpad7"), Some(0x67));
        assert_eq!(win_fixed_vk("Mouse5"), Some(0x06));
        assert_eq!(win_fixed_vk("ControlRight"), Some(0xa3));
        // Layout-dependent: resolved through the scancode at runtime.
        assert_eq!(win_fixed_vk("KeyQ"), None);
        assert_eq!(win_fixed_vk("Backquote"), None);
        assert!(win_scancode("KeyQ").is_some() && win_scancode("Backquote").is_some());
    }

    #[test]
    fn no_duplicate_codes() {
        for (i, a) in KEYS.iter().enumerate() {
            for b in &KEYS[i + 1..] {
                assert_ne!(a.0, b.0, "dup code");
                assert!(a.1 == 0 || a.1 != b.1, "dup evdev {} {} {}", a.1, a.0, b.0);
                assert!(a.2 == 0 || a.2 != b.2, "dup scancode {:x} {} {}", a.2, a.0, b.0);
                assert!(a.3 == NO_MAC_KEY || a.3 != b.3, "dup macos {:x} {} {}", a.3, a.0, b.0);
            }
        }
    }

    #[test]
    fn portal_triggers() {
        assert_eq!(portal_trigger(&keys(&["Control", "Shift", "KeyM"])).as_deref(), Some("CTRL+SHIFT+m"));
        assert_eq!(portal_trigger(&keys(&["Meta", "F13"])).as_deref(), Some("LOGO+F13"));
        assert_eq!(portal_trigger(&keys(&["Backquote"])).as_deref(), Some("grave"));
        assert_eq!(portal_trigger(&keys(&["Numpad5"])).as_deref(), Some("KP_5"));
        assert_eq!(portal_trigger(&keys(&["Mouse4"])), None);
        assert_eq!(portal_trigger(&keys(&["ControlRight"])), None);
        assert_eq!(portal_trigger(&keys(&["KeyA", "KeyB"])), None);
    }

    #[test]
    fn intern_knows_generic_and_mouse_names() {
        assert_eq!(intern("Control"), Some("Control"));
        assert_eq!(intern("Mouse4"), Some("Mouse4"));
        assert_eq!(intern("KeyQ"), Some("KeyQ"));
        assert_eq!(intern("Nope"), None);
    }
}
