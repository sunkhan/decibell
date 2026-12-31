//! Settings-related commands.

#[cfg(not(target_os = "linux"))]
use cpal::traits::{DeviceTrait, HostTrait};

use crate::api::CoreError;

/// Read the persisted config blob from disk. Returns
/// `{ saved_username, settings }` as a JSON value so the renderer can
/// hydrate its zustand stores without us having to re-declare the
/// whole AppSettings shape as a #[cfg_attr(feature = "napi", napi_derive::napi(object))] mirror (it has a
/// HashMap field which napi(object) doesn't support natively).
/// The saved password never leaves native: `saved_username` set means
/// "call `auto_login`".
pub async fn load_config() -> Result<serde_json::Value, CoreError> {
    crate::rt::run(async move {
        let loaded = crate::config::load().map_err(CoreError::other)?;
        crate::media::clip::recorder().apply_settings(loaded.settings.clips.clone());
        let mic = crate::media::mic_state::MicState::from_parts(
            loaded.settings.self_muted,
            loaded.settings.self_deafened,
            loaded.settings.self_muted,
        );
        {
            let state_arc = crate::state::shared();
            let mut s = state_arc.lock().await;
            if s.voice_engine.is_none() && s.active_call.is_none() {
                s.voice_mic = mic;
            }
        }
        serde_json::to_value(loaded.public())
            .map_err(|e| CoreError::other(format!("Serialize config: {}", e)))
    })
    .await
}

/// Persist a complete AppSettings blob to disk, preserving any
/// existing credentials. Renderer is the source of truth for the
/// settings shape; native just deserializes via serde and writes.
/// Mirrors tauri-client's save_settings: settings come from the
/// renderer as an object, we round-trip through serde_json::Value
/// into AppSettings.
pub async fn save_settings(settings: serde_json::Value) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let mut app_settings: crate::config::AppSettings = serde_json::from_value(settings)
            .map_err(|e| CoreError::invalid(format!("Invalid settings: {}", e)))?;
        crate::media::clip::recorder().apply_settings(app_settings.clips.clone());
        // Preserve core-owned fields (codec toggles owned by `set_codec_settings`,
        // and self mute/deafen owned by `set_voice_mute`/`set_voice_deafen`/`set_voice_mic`)
        // atomically under `SAVE_LOCK` so a routine settings save never clobbers them.
        crate::config::update_settings(|existing| {
            app_settings.use_av1 = existing.use_av1;
            app_settings.use_h265 = existing.use_h265;
            app_settings.self_muted = existing.self_muted;
            app_settings.self_deafened = existing.self_deafened;
            *existing = app_settings;
            true
        })
        .map_err(CoreError::other)
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetDmPrivacyArgs {
    pub friends_only: bool,
}

/// Tell the central server whether to deliver DMs from non-friends.
/// Mirrors the tauri command of the same name (defined there in
/// commands/messaging.rs). Lives in settings.rs here because the DM
/// command surface hasn't ported yet — when it does, this can move.
pub async fn set_dm_privacy(args: SetDmPrivacyArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        use crate::net::connection::build_packet;
        use crate::net::proto::{packet, DmPrivacySetting};

        let state_arc = crate::state::shared();
        let (write_tx, data) = {
            let s = state_arc.lock().await;
            let token = s.token.clone();
            let central = s
                .central
                .as_ref()
                .ok_or_else(|| CoreError::other("Not connected to central server"))?;
            let tx = central
                .connection_write_tx()
                .ok_or_else(|| CoreError::other("Central connection lost"))?;
            let pkt = build_packet(
                packet::Type::DmPrivacy,
                packet::Payload::DmPrivacy(DmPrivacySetting {
                    friends_only: args.friends_only,
                }),
                token.as_deref(),
            );
            (tx, pkt)
        };

        match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(CoreError::other("Connection closed")),
            Err(_) => Err(CoreError::other("Send timed out")),
        }
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct AudioDevice {
    pub name: String,
    pub label: String,
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct AudioDeviceList {
    pub inputs: Vec<AudioDevice>,
    pub outputs: Vec<AudioDevice>,
}

pub async fn list_audio_devices() -> Result<AudioDeviceList, CoreError> {
    crate::rt::run(async move {
        #[cfg(target_os = "linux")]
        {
            // pactl enumeration spawns two blocking child processes; run it on the
            // blocking pool so it never stalls a tokio worker (hit at login and on
            // every Settings → Audio open).
            crate::rt::spawn_blocking(list_audio_devices_pactl)
                .await
                .map_err(|e| CoreError::other(format!("device enumeration failed: {}", e)))
        }

        #[cfg(not(target_os = "linux"))]
        {
            let host = cpal::default_host();

            let inputs: Vec<AudioDevice> = host
                .input_devices()
                .map_err(|e| CoreError::other(format!("Failed to list input devices: {}", e)))?
                .filter_map(|d| {
                    d.name().ok().map(|name| AudioDevice {
                        name: name.clone(),
                        label: name,
                    })
                })
                .collect();

            let outputs: Vec<AudioDevice> = host
                .output_devices()
                .map_err(|e| CoreError::other(format!("Failed to list output devices: {}", e)))?
                .filter_map(|d| {
                    d.name().ok().map(|name| AudioDevice {
                        name: name.clone(),
                        label: name,
                    })
                })
                .collect();

            Ok(AudioDeviceList { inputs, outputs })
        }
    })
    .await
}

/// Linux: enumerate audio devices via `pactl` so PipeWire/PulseAudio
/// devices show up with their friendly descriptions — same list as
/// Chromium-based apps (Vesktop / Discord). Falls back silently to an
/// empty list when pactl isn't available.
#[cfg(target_os = "linux")]
fn list_audio_devices_pactl() -> AudioDeviceList {
    fn parse_pactl_devices(kind: &str) -> Vec<AudioDevice> {
        let output = match std::process::Command::new("pactl")
            .args(["list", kind])
            .output()
        {
            Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
            Err(_) => return Vec::new(),
        };

        let mut devices = Vec::new();
        let mut current_name: Option<String> = None;
        let mut current_desc: Option<String> = None;

        for line in output.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("Name: ") {
                if let (Some(name), Some(desc)) = (current_name.take(), current_desc.take()) {
                    devices.push(AudioDevice { name, label: desc });
                }
                current_name = Some(trimmed.strip_prefix("Name: ").unwrap().to_string());
                current_desc = None;
            } else if trimmed.starts_with("Description: ") {
                current_desc = Some(trimmed.strip_prefix("Description: ").unwrap().to_string());
            }
        }
        if let (Some(name), Some(desc)) = (current_name, current_desc) {
            devices.push(AudioDevice { name, label: desc });
        }
        devices
    }

    let outputs = parse_pactl_devices("sinks");
    let inputs: Vec<AudioDevice> = parse_pactl_devices("sources")
        .into_iter()
        .filter(|d| !d.name.ends_with(".monitor"))
        .collect();

    AudioDeviceList { inputs, outputs }
}
