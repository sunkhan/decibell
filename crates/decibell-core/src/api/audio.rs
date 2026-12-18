//! Audio a client asks for outside the voice path's own flow: interface
//! sounds (join / leave, mute, the call ring, …), the microphone test of
//! Settings → Audio, and watching the audio devices.
//!
//! For a client with no audio layer of its own (the native client). The
//! Electron addon exports none of this: its renderer plays its sounds through
//! Web Audio, tests the mic with `getUserMedia` and listens to `devicechange`.

use crate::api::CoreError;
use crate::media::cue;

pub use crate::media::audio_device::DEFAULT_COMMUNICATIONS_DEVICE;
pub use crate::media::cue::Sound;
pub use crate::media::default_device_watch::{followed_default_role, DefaultRole};

/// Load an interface sound from a WAVE file's bytes (16-bit PCM, mono or
/// stereo: the renderer's `assets/sounds/*.wav`). Keep the result; playing
/// it is then only a hand-off to the audio callback.
pub fn load_sound(wav: &[u8]) -> Result<Sound, CoreError> {
    Sound::from_wav(wav).map_err(CoreError::other)
}

/// Play `sound` once, at unity gain, over whatever else is playing (sounds
/// overlap, as the renderer's do). While a voice session or a call has an
/// output stream the sound is mixed into it (it plays on the voice output
/// device); otherwise a short-lived stream opens on `device` (None: the OS
/// default output, where the renderer's sounds play) and closes by itself.
/// Returns at once; never fails (a sound that can't play is logged).
pub fn play_sound(sound: &Sound, device: Option<&str>) {
    cue::play(sound, device);
}

/// Play `sound` once scaled by `volume` (`0.0..=2.0`, where `1.0` is unity gain).
pub fn play_sound_with_volume(sound: &Sound, device: Option<&str>, volume: f32) {
    cue::play_with_gain(sound, device, volume);
}

/// Loop `sound` (the ringtone / ringback) until [`stop_ring`]. Looped by the
/// audio callback: no timer per repeat. Replaces a ring already playing.
pub fn start_ring(sound: &Sound, device: Option<&str>) {
    cue::start_ring(sound, device);
}

/// Loop `sound` until [`stop_ring`], scaled by `volume` (`0.0..=2.0`).
pub fn start_ring_with_volume(sound: &Sound, device: Option<&str>, volume: f32) {
    cue::start_ring_with_gain(sound, device, volume);
}

/// Stop the ring (a 5 ms fade). Idempotent.
pub fn stop_ring() {
    cue::stop_ring();
}

// ── Self-tests ──────────────────────────────────────────────────────────────

/// Self-tests and development builds only: make `sink` (a PipeWire / PulseAudio
/// null sink the test made) stand in for "the OS default output" wherever the
/// echo canceller would capture it. Echo cancellation's system-wide reference
/// captures the OS default output (and, with voice on another device, a second
/// stage does), so a test whose voice output is pinned to its null sink would
/// otherwise record the desktop's real output device. Set before any voice
/// session or mic test starts; `None` restores the OS default. A shipped client
/// never calls this.
pub fn set_default_output_override(sink: Option<String>) {
    crate::media::aec_loopback::set_default_output_override(sink);
}

/// Self-tests only: the stream-audio tap links only apps of `root_pid`'s
/// process tree (the test's own tones), whatever the share mode says. In
/// "All apps" and "All except" it links every app on the desktop otherwise,
/// the owner's music and browser included. Linux (the PipeWire tap); a no-op
/// elsewhere. A shipped client never calls this.
pub fn set_stream_tap_scope(root_pid: Option<u32>) {
    #[cfg(target_os = "linux")]
    crate::media::capture_audio_pipewire::set_tap_scope(root_pid);
    #[cfg(not(target_os = "linux"))]
    let _ = root_pid;
}

// ── The microphone test outside voice ───────────────────────────────────────

pub use crate::media::mic_test::{LevelSink as MicLevelSink, Processing as MicProcessing};

/// Start the microphone test: capture `device` (None: the OS default input,
/// as a voice session opens it) through the voice path's own capture and
/// processing, with no output stream, and report its level to `level` (RMS
/// dB of the processed signal, -96 = silence, about 16 times a second, from
/// the test's thread) until [`stop_mic_test`]. Returns at once: the device
/// opens on the test's thread, and one that can't be opened is logged and
/// reports nothing (the renderer's test did the same when `getUserMedia`
/// failed). Refused while a voice session or call holds the microphone (the
/// session's `voice_input_level` is the meter then); a session that starts
/// ends a running test. A second start replaces the first.
pub fn start_mic_test(device: Option<String>, processing: MicProcessing, level: MicLevelSink) -> Result<(), CoreError> {
    crate::media::mic_test::start(device, processing, level).map_err(CoreError::other)
}

/// Stop the microphone test and close the device (the OS's microphone
/// indicator goes out). Idempotent; no thread is left behind.
pub fn stop_mic_test() {
    crate::media::mic_test::stop();
}

pub fn mic_test_running() -> bool {
    crate::media::mic_test::is_running()
}

/// Whether the running mic test's transmit gate is currently open (transmitting).
pub fn mic_test_gate_open() -> bool {
    crate::media::mic_test::gate_open()
}

/// Whether the running mic test's microphone input is currently clipping at 0 dBFS.
pub fn mic_test_clipping() -> bool {
    crate::media::mic_test::clipping()
}

// ── Device changes ──────────────────────────────────────────────────────────

/// Start (true) or stop (false) watching the audio devices: while watched,
/// `CoreEvent::AudioDevicesChanged` is emitted when a capture or playback
/// device appears or disappears or a default device changes, from the
/// platform's notifications (PipeWire's registry, `IMMNotificationClient`,
/// CoreAudio listeners), never by polling. Ref-counted: each `true` is undone
/// by one `false`; the listener thread exists only in between. Returns
/// whether notifications are running.
pub fn watch_devices(watch: bool) -> bool {
    if watch {
        crate::media::device_watch::subscribe()
    } else {
        crate::media::device_watch::unsubscribe();
        false
    }
}

/// RAII handle for watching OS default output changes (Windows / macOS).
/// Dropping it stops the watcher thread.
pub struct DefaultOutputWatch(
    #[allow(dead_code)] Option<crate::media::default_device_watch::DefaultDeviceWatch>,
);

/// Watch OS default output changes and invoke `on_change(role)` whenever the
/// default output for `role` becomes a different device (or returns after being
/// unplugged). Returns `None` on Linux (where PipeWire / PulseAudio reroute
/// unpinned streams automatically) or if the watcher could not be started.
pub fn watch_default_output(
    on_change: impl Fn(DefaultRole) + Send + Sync + 'static,
) -> Option<DefaultOutputWatch> {
    let watch = crate::media::default_device_watch::DefaultDeviceWatch::start_with(
        move |input, role| {
            if !input {
                on_change(role);
            }
            true
        },
    )?;
    Some(DefaultOutputWatch(Some(watch)))
}
