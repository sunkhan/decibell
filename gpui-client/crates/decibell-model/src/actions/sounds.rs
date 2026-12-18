//! Notification & interface sound settings (Settings → Sounds):
//! master notification volume, per-sound enable/disable, custom file overrides,
//! and one-shot preview cues.

use decibell_core::config::AppSettings;
use gpui::App;

use crate::Model;
use crate::live::Sound;

fn model(cx: &App) -> Option<Model> {
    cx.try_global::<Model>().cloned()
}

/// Whether `sound` is currently enabled in `settings`.
/// Push-to-talk cues also respect the legacy `ptt_sounds_enabled` switch on Settings → Audio.
pub fn is_sound_enabled(settings: &AppSettings, sound: Sound) -> bool {
    if matches!(sound, Sound::PttActivate | Sound::PttDeactivate) && !settings.ptt_sounds_enabled {
        return false;
    }
    !settings.disabled_sounds.iter().any(|id| id == sound.id())
}

/// Custom file path configured for `sound`, if any (empty strings count as default).
pub fn custom_sound_path(settings: &AppSettings, sound: Sound) -> Option<&str> {
    settings.custom_sounds.get(sound.id()).map(String::as_str).filter(|p| !p.is_empty())
}

/// Master notification & interface sound volume (`0.0..=2.0`, saved in 1% steps).
pub fn set_notification_volume(volume: f64, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let volume = if volume.is_finite() { (volume.clamp(0.0, 2.0) * 100.0).round() / 100.0 } else { 1.0 };
    model.settings.update(cx, |s, cx| s.change(|c| c.notification_volume = volume, cx));
}

/// Enable or disable an individual sound cue.
pub fn set_sound_enabled(sound: Sound, enabled: bool, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let id = sound.id();
    model.settings.update(cx, |s, cx| {
        s.change(
            |c| {
                if enabled {
                    c.disabled_sounds.retain(|x| x != id);
                    // Enabling a PTT sound when the master PTT switch in Audio was off turns it back on
                    // while preserving the other PTT sound's off state if it was off too.
                    if matches!(sound, Sound::PttActivate | Sound::PttDeactivate) && !c.ptt_sounds_enabled {
                        let other = match sound {
                            Sound::PttActivate => Sound::PttDeactivate.id(),
                            Sound::PttDeactivate => Sound::PttActivate.id(),
                            _ => unreachable!(),
                        };
                        if !c.disabled_sounds.iter().any(|x| x == other) {
                            c.disabled_sounds.push(other.to_string());
                        }
                        c.ptt_sounds_enabled = true;
                    }
                } else if !c.disabled_sounds.iter().any(|x| x == id) {
                    c.disabled_sounds.push(id.to_string());
                }
            },
            cx,
        );
    });
}

/// Set or clear (`None`) a custom audio file path for `sound`.
pub fn set_custom_sound(sound: Sound, path: Option<String>, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    let id = sound.id().to_string();
    model.settings.update(cx, |s, cx| {
        s.change(
            |c| match path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
                Some(p) => {
                    c.custom_sounds.insert(id.clone(), p.to_string());
                }
                None => {
                    c.custom_sounds.remove(&id);
                }
            },
            cx,
        );
    });
}

/// Restore every sound to enabled, built-in default, and 100% volume.
pub fn reset_all_sounds(cx: &mut App) {
    let Some(model) = model(cx) else { return };
    model.settings.update(cx, |s, cx| {
        s.change(
            |c| {
                c.notification_volume = 1.0;
                c.disabled_sounds.clear();
                c.custom_sounds.clear();
                c.ptt_sounds_enabled = true;
            },
            cx,
        );
    });
}

/// Play a one-shot preview of `sound` at the current notification volume (even if disabled).
pub fn preview_sound(sound: Sound, cx: &mut App) {
    let Some(model) = model(cx) else { return };
    model.live.cues.update(cx, |c, cx| c.preview(sound, cx));
}
