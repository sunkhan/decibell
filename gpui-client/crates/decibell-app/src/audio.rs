//! The app's audio glue: the interface sounds and the microphone test, both the core's
//! (`decibell_core::api::audio`). The client has no audio layer of its own.
//!
//! **Sounds** (`gpui-client/assets/sounds/`). The model says what should sound
//! (`model.live.cues`: a [`Cue`] for play, preview, ring start/stop); [`install`] subscribes
//! and hands each to the core scaled by `settings.notification_volume`:
//! `Cue::Play` → `play_sound_with_volume` (when enabled), `Cue::Preview` → one-shot preview
//! even if toggled off, `Cue::StartRing` → `start_ring_with_volume` with `Sound::CallRing`,
//! `Cue::StopRing` → `stop_ring`.
//!
//! All 20 built-in Velvet Rhodes WAVs are embedded at 48 kHz mono 16-bit PCM (zero resampling
//! on PipeWire/WASAPI). Any cue can also be overridden with a custom audio file (WAV, MP3,
//! OGG, Opus, FLAC, M4A, AAC), decoded off the UI thread via `decibell-media` and cached by path.
//!
//! **Never audible in tests** ([`CueOutput`]). Under `--check` (a self-test's signed-in child)
//! the player hands the core nothing, so a voice self-test stays silent unless `DECIBELL_CUE_SINK`
//! pins a null sink.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use decibell_core::api::audio;
use decibell_model::Model;
use decibell_model::actions::sounds::{custom_sound_path, is_sound_enabled};
use decibell_model::live::{Cue, Sound};
use decibell_settings::{CoreMicTest, LevelSink, MicTest, MicTestError, Processing, SettingsHooks};
use gpui::App;

/// The variable that names the sink sounds may play on in tests and development builds.
pub const CUE_SINK_ENV: &str = "DECIBELL_CUE_SINK";

/// The rate built-in and decoded custom sounds target (PipeWire's and WASAPI's usual mix rate;
/// the core resamples by itself for a device at another).
const USUAL_DEVICE_RATE: u32 = 48_000;

/// Maximum duration decoded from a user-selected custom sound file (15 seconds).
const MAX_CUSTOM_SOUND_SECS: f32 = 15.0;

/// Where the interface sounds go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CueOutput {
    /// The shipped behaviour: the voice output device of the settings, in voice and out of it.
    System,
    /// Tests: this sink only, and only while it is also the saved output device.
    Sink(String),
    /// Nothing is handed to the core.
    Silent,
}

impl CueOutput {
    /// `test_mode`: the app runs a self-test's check (`--check`).
    pub fn from_env(test_mode: bool) -> Self {
        let dev_build = cfg!(any(feature = "dev-local", debug_assertions));
        Self::choose(test_mode, dev_build, std::env::var(CUE_SINK_ENV).ok().as_deref())
    }

    fn choose(test_mode: bool, dev_build: bool, sink: Option<&str>) -> Self {
        let sink = sink.filter(|s| !s.is_empty() && (test_mode || dev_build));
        match sink {
            Some("off") => CueOutput::Silent,
            Some(name) => CueOutput::Sink(name.to_string()),
            None if test_mode => CueOutput::Silent,
            None => CueOutput::System,
        }
    }

    fn device<'a>(&'a self, saved_output: Option<&'a str>) -> Option<Option<&'a str>> {
        match self {
            CueOutput::System => Some(saved_output),
            CueOutput::Silent => None,
            CueOutput::Sink(name) => (saved_output == Some(name.as_str())).then_some(Some(name.as_str())),
        }
    }
}

const SOUNDS: usize = Sound::COUNT;

/// Embedded WAV bytes for every built-in Velvet Rhodes sound.
fn wav_bytes(sound: Sound) -> &'static [u8] {
    macro_rules! file {
        ($name:literal) => {
            include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/sounds/", $name, ".wav"))
        };
    }
    match sound {
        Sound::Message => file!("message"),
        Sound::Mention => file!("mention"),
        Sound::Dm => file!("dm"),
        Sound::Connect => file!("connect"),
        Sound::Disconnect => file!("disconnect"),
        Sound::UserJoin => file!("user_join"),
        Sound::UserLeave => file!("user_leave"),
        Sound::VoiceMoved => file!("voice_moved"),
        Sound::Mute => file!("mute"),
        Sound::Unmute => file!("unmute"),
        Sound::Deafen => file!("deafen"),
        Sound::Undeafen => file!("undeafen"),
        Sound::PttActivate => file!("ptt_activate"),
        Sound::PttDeactivate => file!("ptt_deactivate"),
        Sound::WhisperActivate => file!("whisper_activate"),
        Sound::WhisperDeactivate => file!("whisper_deactivate"),
        Sound::FrequencySwitch => file!("frequency_switch"),
        Sound::StreamStart => file!("stream_start"),
        Sound::StreamStop => file!("stream_stop"),
        Sound::CallRing => file!("call_ring"),
        Sound::CallEnd => file!("call_end"),
    }
}

/// Load a built-in Velvet Rhodes sound.
fn load_builtin_sound(sound: Sound) -> Result<audio::Sound, String> {
    audio::load_sound(wav_bytes(sound)).map_err(|e| e.to_string())
}

/// Decode a custom sound file (WAV fast-path for 16-bit PCM WAV <= 15s, else FFmpeg via
/// `decibell-media` for MP3, OGG, Opus, FLAC, M4A, AAC, 24-bit/float WAV, etc.).
/// Blocking: always run off the UI thread.
pub fn load_custom_sound(path: &Path) -> Result<audio::Sound, String> {
    if !path.is_file() {
        return Err("File does not exist".into());
    }
    // Fast path for small standard 16-bit PCM WAV files (avoids FFmpeg setup overhead).
    if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("wav"))
        && let Ok(meta) = std::fs::metadata(path)
        && meta.len() <= 8 * 1024 * 1024
        && let Ok(bytes) = std::fs::read(path)
        && let Ok(sound) = audio::load_sound(&bytes)
        && (sound.len() as f32 / sound.rate().max(1) as f32) <= MAX_CUSTOM_SOUND_SECS
    {
        sound.at_rate(USUAL_DEVICE_RATE);
        return Ok(sound);
    }
    let pcm = decibell_media::decode_audio_file(path, USUAL_DEVICE_RATE, MAX_CUSTOM_SOUND_SECS)
        .map_err(|e| e.to_string())?;
    Ok(audio::Sound::from_pcm(pcm, USUAL_DEVICE_RATE))
}

/// Cached built-in sound once parsed.
enum Loaded {
    Failed,
    Ready {
        pcm: audio::Sound,
        prepared: Rc<Cell<bool>>,
    },
}

/// Cached custom sound keyed by file path (shared across background decode tasks).
#[derive(Default)]
struct CustomSlot {
    path: Option<String>,
    sound: Option<audio::Sound>,
}

struct Player {
    output: CueOutput,
    model: Model,
    builtins: [Option<Loaded>; SOUNDS],
    customs: [Rc<RefCell<CustomSlot>>; SOUNDS],
    /// The ring wanted now (0: none): a ring whose sound was still loading starts
    /// only if it is still the one wanted.
    ring: Rc<Cell<u64>>,
    rings: u64,
}

impl Player {
    fn handle(&mut self, cue: Cue, cx: &mut App) {
        match cue {
            Cue::Play(sound) => self.play(sound, None, false, cx),
            Cue::Preview(sound) => self.play(sound, None, true, cx),
            Cue::StartRing => {
                let enabled = is_sound_enabled(self.model.settings.read(cx).get(), Sound::CallRing);
                if !enabled {
                    return;
                }
                self.rings += 1;
                self.ring.set(self.rings);
                self.play(Sound::CallRing, Some(self.rings), false, cx);
            }
            Cue::StopRing => {
                self.ring.set(0);
                if self.output != CueOutput::Silent {
                    audio::stop_ring();
                }
            }
            // The taskbar flash is `decibell_platform::attention`'s, which answers the same cue
            // (only while the window isn't active): nothing to play here.
            Cue::Flash => {}
        }
    }

    /// Play `sound` once, or loop it as ring number `ring`.
    /// When `preview` is true, plays even if the sound is individually turned off in settings.
    fn play(&mut self, sound: Sound, ring: Option<u64>, preview: bool, cx: &mut App) {
        let (saved_output, volume, enabled, custom_path) = {
            let settings = self.model.settings.read(cx);
            let s = settings.get();
            (
                s.output_device.clone(),
                (s.notification_volume as f32).clamp(0.0, 2.0),
                is_sound_enabled(s, sound),
                custom_sound_path(s, sound).map(str::to_string),
            )
        };
        if !preview && !enabled {
            log::debug!("[cues] {sound:?} disabled in settings");
            return;
        }
        if volume <= 0.001 {
            log::debug!("[cues] {sound:?} muted (notification_volume = {volume})");
            return;
        }
        let Some(device) = self.output.device(saved_output.as_deref()) else {
            log::debug!("[cues] {sound:?} not played ({:?})", self.output);
            return;
        };
        let device = device.map(str::to_string);
        let wanted = self.ring.clone();
        let start = move |pcm: &audio::Sound| match ring {
            None => audio::play_sound_with_volume(pcm, device.as_deref(), volume),
            Some(ring) if wanted.get() == ring => audio::start_ring_with_volume(pcm, device.as_deref(), volume),
            Some(_) => {}
        };

        // Custom file override: check path-keyed cache, else decode off the UI thread with
        // automatic fallback to the built-in sound if the custom file is missing/corrupt.
        if let Some(path) = custom_path {
            let slot = self.customs[sound as usize].clone();
            if let Some(cached) = {
                let g = slot.borrow();
                (g.path.as_deref() == Some(path.as_str())).then(|| g.sound.clone()).flatten()
            } {
                start(&cached);
                return;
            }
            let fallback = self.ensure_builtin(sound);
            let path_for_task = path.clone();
            cx.spawn(async move |cx| {
                let decoded = cx
                    .background_executor()
                    .spawn(async move { load_custom_sound(Path::new(&path_for_task)) })
                    .await;
                match decoded {
                    Ok(pcm) => {
                        {
                            let mut g = slot.borrow_mut();
                            g.path = Some(path);
                            g.sound = Some(pcm.clone());
                        }
                        start(&pcm);
                    }
                    Err(e) => {
                        log::warn!("[cues] custom sound for {sound:?} ({path}) failed to load: {e}; using default");
                        if let Some(pcm) = fallback {
                            start(&pcm);
                        }
                    }
                }
            })
            .detach();
            return;
        }

        // Clear any stale custom cache if the user reset back to default.
        {
            let mut g = self.customs[sound as usize].borrow_mut();
            if g.path.is_some() {
                g.path = None;
                g.sound = None;
            }
        }

        let slot = self.builtins[sound as usize].get_or_insert_with(|| match load_builtin_sound(sound) {
            Ok(pcm) => Loaded::Ready { prepared: Rc::new(Cell::new(pcm.rate() == USUAL_DEVICE_RATE)), pcm },
            Err(e) => {
                log::error!("[cues] {} did not load: {e}", sound.asset());
                Loaded::Failed
            }
        });
        let Loaded::Ready { pcm, prepared } = slot else { return };
        if prepared.get() {
            start(pcm);
            return;
        }
        let (pcm, prepared) = (pcm.clone(), prepared.clone());
        cx.spawn(async move |cx| {
            let resampling = pcm.clone();
            cx.background_executor()
                .spawn(async move {
                    resampling.at_rate(USUAL_DEVICE_RATE);
                })
                .await;
            prepared.set(true);
            start(&pcm);
        })
        .detach();
    }

    fn ensure_builtin(&mut self, sound: Sound) -> Option<audio::Sound> {
        let slot = self.builtins[sound as usize].get_or_insert_with(|| match load_builtin_sound(sound) {
            Ok(pcm) => Loaded::Ready { prepared: Rc::new(Cell::new(pcm.rate() == USUAL_DEVICE_RATE)), pcm },
            Err(e) => {
                log::error!("[cues] {} did not load: {e}", sound.asset());
                Loaded::Failed
            }
        });
        match slot {
            Loaded::Ready { pcm, .. } => Some(pcm.clone()),
            Loaded::Failed => None,
        }
    }
}

/// The microphone test of a self-test: only the test sink's monitor is ever opened.
struct TestInputMicTest {
    input: String,
}

impl MicTest for TestInputMicTest {
    fn start(&self, device: Option<&str>, processing: Processing, level: LevelSink) -> Result<(), MicTestError> {
        if device != Some(self.input.as_str()) {
            return Err(MicTestError::Failed(format!(
                "a test opens only {} (asked for {device:?}): the real microphone stays closed",
                self.input
            )));
        }
        CoreMicTest.start(device, processing, level)
    }

    fn stop(&self) {
        CoreMicTest.stop();
    }

    fn gate_open(&self) -> bool {
        CoreMicTest.gate_open()
    }

    fn clipping(&self) -> bool {
        CoreMicTest.clipping()
    }
}

/// Wire the sounds, custom sound validator, and the microphone test to the core. Called once,
/// with the core started (screens and the self-tests' own window have no core and get neither).
pub fn install(model: &Model, output: CueOutput, cx: &mut App) {
    match &output {
        CueOutput::System => SettingsHooks::set_mic_test(Rc::new(CoreMicTest), cx),
        CueOutput::Sink(sink) => {
            audio::set_default_output_override(Some(sink.clone()));
            SettingsHooks::set_mic_test(Rc::new(TestInputMicTest { input: format!("{sink}.monitor") }), cx)
        }
        CueOutput::Silent => {}
    }
    SettingsHooks::set_sound_validator(
        Arc::new(|path: &Path| load_custom_sound(path).map(|_| ())),
        cx,
    );
    log::debug!("[cues] output: {output:?}");
    let mut player = Player {
        output,
        model: model.clone(),
        builtins: [const { None }; SOUNDS],
        customs: std::array::from_fn(|_| Rc::new(RefCell::new(CustomSlot::default()))),
        ring: Rc::new(Cell::new(0)),
        rings: 0,
    };
    cx.subscribe(&model.live.cues, move |_, cue: &Cue, cx| player.handle(*cue, cx)).detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sound_is_its_own_file_and_loads() {
        let mut seen = [false; SOUNDS];
        for sound in Sound::ALL {
            assert!(!std::mem::replace(&mut seen[sound as usize], true), "{sound:?} shares an index");
            let bytes = wav_bytes(sound);
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets").join(sound.asset());
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "{}", path.display());
            let pcm = load_builtin_sound(sound).unwrap_or_else(|e| panic!("{sound:?}: {e}"));
            assert!(!pcm.is_empty() && pcm.rate() == USUAL_DEVICE_RATE, "{sound:?}");
        }
    }

    #[test]
    fn a_test_never_plays_on_the_real_output() {
        assert_eq!(CueOutput::choose(true, true, None), CueOutput::Silent);
        assert_eq!(CueOutput::choose(true, false, None), CueOutput::Silent);
        assert_eq!(CueOutput::choose(true, true, Some("")), CueOutput::Silent);
        assert_eq!(CueOutput::choose(true, false, Some("null-1")), CueOutput::Sink("null-1".into()));
        assert_eq!(CueOutput::choose(false, false, None), CueOutput::System);
        assert_eq!(CueOutput::choose(false, false, Some("null-1")), CueOutput::System);
        assert_eq!(CueOutput::choose(false, false, Some("off")), CueOutput::System);
        assert_eq!(CueOutput::choose(false, true, Some("null-1")), CueOutput::Sink("null-1".into()));
        assert_eq!(CueOutput::choose(false, true, Some("off")), CueOutput::Silent);

        assert_eq!(CueOutput::Silent.device(Some("null-1")), None);
        assert_eq!(CueOutput::System.device(Some("speakers")), Some(Some("speakers")));
        assert_eq!(CueOutput::System.device(None), Some(None));
        let sink = CueOutput::Sink("null-1".into());
        assert_eq!(sink.device(Some("null-1")), Some(Some("null-1")));
        assert_eq!(sink.device(Some("speakers")), None);
        assert_eq!(sink.device(None), None);
    }

    #[test]
    fn a_test_microphone_is_the_sinks_monitor_only() {
        let test = TestInputMicTest { input: "null-1.monitor".into() };
        let sink: LevelSink = std::sync::Arc::new(|_| {});
        assert!(matches!(test.start(None, Processing::default(), sink.clone()), Err(MicTestError::Failed(_))));
        assert!(matches!(test.start(Some("alsa_input.usb-mic"), Processing::default(), sink), Err(MicTestError::Failed(_))));
    }
}
