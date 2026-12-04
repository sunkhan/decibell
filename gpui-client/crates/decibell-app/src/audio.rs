//! The app's audio glue: the interface sounds and the microphone test, both the core's
//! (`decibell_core::api::audio`). The client has no audio layer of its own.
//!
//! **Sounds** (`utils/sounds.ts`). The model says what should sound (`model.live.cues`: a
//! [`Cue`] per `playSound` / `loopSound` / `stopRing` of the renderer); [`install`] subscribes
//! and hands each to the core: `Cue::Play` → `play_sound`, `Cue::StartRing` → `start_ring` with
//! `call_ring.wav`, `Cue::StopRing` → `stop_ring`. While a voice session or a call has an output
//! stream the core mixes the sound into it (it plays on the voice output device); otherwise it
//! opens a stream **on that same device, Settings → Audio's output** (owner, 2026-11-26: sounds
//! use the voice output device everywhere, never the separate stream-output one; the renderer's
//! `AudioContext` played on the OS default), which closes by itself a quarter of a second after
//! the last sound. Nothing of ours runs between sounds: no thread, no timer, no open stream.
//! The 0.1–0.2 s the stream takes to open before a sound outside voice is accepted for now
//! (owner, same day).
//!
//! The WAVs are the renderer's (`assets/sounds/`, embedded here: 368 KB). One is parsed the
//! first time it is played and kept. The two 44.1 kHz files (the ring, the call's end) are
//! resampled to the usual device rate on a background thread before their first play, so the
//! UI thread never runs the resampler; the ring starts when that is done, unless it was
//! stopped meanwhile.
//!
//! **Never audible in tests** ([`CueOutput`]). Under `--check` (a self-test's signed-in child)
//! the player hands the core nothing, so a voice self-test, whose session's output stream is on
//! the desktop's real device, stays silent. A self-test that is about sound makes a PipeWire
//! null sink, names it in `DECIBELL_CUE_SINK` and saves it as the output device: sounds then
//! play only while the saved output device is that sink (in voice the core plays them on the
//! voice output, which is the saved one), and the microphone test opens only that sink's
//! monitor. The same sink stands in for the OS default output in the echo canceller's
//! system-wide reference (`audio::set_default_output_override`), so a voice session in a test
//! never records the desktop's real output device. Development builds (`dev-local`, debug)
//! honour the variable outside tests too (`off`: no sounds, for measurements); a shipped build
//! ignores it.
//!
//! **The microphone test** of Settings → Audio is `decibell_settings::CoreMicTest`, installed
//! here once the core runs.

use std::cell::Cell;
use std::rc::Rc;

use decibell_core::api::audio;
use decibell_model::Model;
use decibell_model::live::{Cue, Sound};
use decibell_settings::{CoreMicTest, LevelSink, MicTest, MicTestError, Processing, SettingsHooks};
use gpui::App;

/// The variable that names the sink sounds may play on in tests and development builds.
pub const CUE_SINK_ENV: &str = "DECIBELL_CUE_SINK";

/// The rate the sounds are prepared for before their first play (PipeWire's and WASAPI's
/// usual mix rate; the core resamples by itself for a device at another).
const USUAL_DEVICE_RATE: u32 = 48_000;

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

    /// The device to hand the core with a sound (`Some(None)`: the OS default), or `None`
    /// when the sound must not play. `saved_output` is Settings → Audio's output device, the one
    /// voice plays on (`None`: "Default"): **sounds play there, in voice and out of it** (owner,
    /// 2026-11-26; never the separate stream-output device). The Electron client's sounds go to
    /// the OS default whatever the setting says (`docs/electron-quirks.md`).
    fn device<'a>(&'a self, saved_output: Option<&'a str>) -> Option<Option<&'a str>> {
        match self {
            CueOutput::System => Some(saved_output),
            CueOutput::Silent => None,
            CueOutput::Sink(name) => (saved_output == Some(name.as_str())).then_some(Some(name.as_str())),
        }
    }
}

const SOUNDS: usize = 14;

/// Synthesize a subtle, crisp ~34 ms Hann-windowed chirp for Push-to-Talk /
/// Push-to-Mute press & release at 48 kHz mono (ready immediately, zero resampling).
fn synthesize_ptt_cue(activate: bool) -> audio::Sound {
    let rate = USUAL_DEVICE_RATE;
    let len = (rate as usize * 34) / 1000; // 34 ms
    let (f0, f1, amp) = if activate {
        (680.0_f64, 960.0_f64, 0.16_f64)
    } else {
        (880.0_f64, 580.0_f64, 0.13_f64)
    };
    let mut pcm = Vec::with_capacity(len);
    let mut phase = 0.0_f64;
    for i in 0..len {
        let u = i as f64 / (len - 1).max(1) as f64;
        let freq = f0 + (f1 - f0) * u;
        phase += 2.0 * std::f64::consts::PI * freq / rate as f64;
        // Smooth raised-cosine envelope (fast 4 ms attack, gentle tail).
        let env = 0.5 * (1.0 - (2.0 * std::f64::consts::PI * u).cos());
        let sample = (phase.sin() * 0.8 + (phase * 2.0).sin() * 0.2) * env * amp;
        pcm.push((sample * 32767.0).clamp(-32768.0, 32767.0) as i16);
    }
    audio::Sound::from_pcm(pcm, rate)
}

/// Embedded WAV bytes for file-backed UI sounds (`None` for synthesized cues).
fn wav_bytes(sound: Sound) -> Option<&'static [u8]> {
    macro_rules! file {
        ($name:literal) => {
            Some(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/sounds/", $name, ".wav")))
        };
    }
    match sound {
        Sound::Mute => file!("mute"),
        Sound::Unmute => file!("unmute"),
        Sound::Deafen => file!("deafen"),
        Sound::Undeafen => file!("undeafen"),
        Sound::UserJoin => file!("user_join"),
        Sound::UserLeave => file!("user_leave"),
        Sound::StreamStart => file!("stream_start"),
        Sound::StreamStop => file!("stream_stop"),
        Sound::Connect => file!("connect"),
        Sound::Disconnect => file!("disconnect"),
        Sound::CallRing => file!("call_ring"),
        Sound::CallEnd => file!("call_end"),
        Sound::PttActivate | Sound::PttDeactivate => None,
    }
}

/// Load a UI sound (WAV asset or synthesized PTT/PTM cue).
fn load_ui_sound(sound: Sound) -> Result<audio::Sound, String> {
    match sound {
        Sound::PttActivate => Ok(synthesize_ptt_cue(true)),
        Sound::PttDeactivate => Ok(synthesize_ptt_cue(false)),
        _ => audio::load_sound(wav_bytes(sound).expect("file-backed sound")).map_err(|e| e.to_string()),
    }
}

/// A sound once it was first asked for.
enum Loaded {
    /// The file didn't parse (logged once).
    Failed,
    Ready {
        pcm: audio::Sound,
        /// At the usual device rate already: playing it is only a hand-off to the callback.
        prepared: Rc<Cell<bool>>,
    },
}

struct Player {
    output: CueOutput,
    model: Model,
    sounds: [Option<Loaded>; SOUNDS],
    /// The ring wanted now (0: none): a ring whose sound was still being prepared starts
    /// only if it is still the one wanted.
    ring: Rc<Cell<u64>>,
    rings: u64,
}

impl Player {
    fn handle(&mut self, cue: Cue, cx: &mut App) {
        match cue {
            Cue::Play(sound) => self.play(sound, None, cx),
            Cue::StartRing => {
                self.rings += 1;
                self.ring.set(self.rings);
                self.play(Sound::CallRing, Some(self.rings), cx);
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
    fn play(&mut self, sound: Sound, ring: Option<u64>, cx: &mut App) {
        let saved_output = self.model.settings.read(cx).get().output_device.as_deref();
        let Some(device) = self.output.device(saved_output) else {
            log::debug!("[cues] {sound:?} not played ({:?})", self.output);
            return;
        };
        let device = device.map(str::to_string);
        let slot = self.sounds[sound as usize].get_or_insert_with(|| match load_ui_sound(sound) {
            Ok(pcm) => Loaded::Ready { prepared: Rc::new(Cell::new(pcm.rate() == USUAL_DEVICE_RATE)), pcm },
            Err(e) => {
                log::error!("[cues] {} did not load: {e}", sound.asset());
                Loaded::Failed
            }
        });
        let Loaded::Ready { pcm, prepared } = slot else { return };
        let wanted = self.ring.clone();
        let start = move |pcm: &audio::Sound| match ring {
            None => audio::play_sound(pcm, device.as_deref()),
            Some(ring) if wanted.get() == ring => audio::start_ring(pcm, device.as_deref()),
            Some(_) => {}
        };
        if prepared.get() {
            start(pcm);
            return;
        }
        // Its first play: resample off the UI thread (the core keeps the result), then play.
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

    // What the running test reports, as the core's own test does (audit 2, C-36: without these the
    // trait's defaults said "closed" and "not clipping" whatever the core measured, so a self-test
    // never saw the Clipping badge or the gate's Active badge in the mic test).
    fn gate_open(&self) -> bool {
        CoreMicTest.gate_open()
    }

    fn clipping(&self) -> bool {
        CoreMicTest.clipping()
    }
}

/// Wire the sounds and the microphone test to the core. Called once, with the core started
/// (screens and the self-tests' own window have no core and get neither).
pub fn install(model: &Model, output: CueOutput, cx: &mut App) {
    match &output {
        CueOutput::System => SettingsHooks::set_mic_test(Rc::new(CoreMicTest), cx),
        CueOutput::Sink(sink) => {
            // Echo cancellation's system-wide reference captures the OS default output (a
            // second stage does whenever voice plays elsewhere): here that is the test's sink,
            // never the desktop's real output device (audit 2, C-15).
            audio::set_default_output_override(Some(sink.clone()));
            SettingsHooks::set_mic_test(Rc::new(TestInputMicTest { input: format!("{sink}.monitor") }), cx)
        }
        // No sound in or out: the tab keeps `UnavailableMicTest`.
        CueOutput::Silent => {}
    }
    log::debug!("[cues] output: {output:?}");
    let mut player =
        Player { output, model: model.clone(), sounds: [const { None }; SOUNDS], ring: Rc::new(Cell::new(0)), rings: 0 };
    cx.subscribe(&model.live.cues, move |_, cue: &Cue, cx| player.handle(*cue, cx)).detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Sound; SOUNDS] = [
        Sound::Mute,
        Sound::Unmute,
        Sound::Deafen,
        Sound::Undeafen,
        Sound::UserJoin,
        Sound::UserLeave,
        Sound::StreamStart,
        Sound::StreamStop,
        Sound::Connect,
        Sound::Disconnect,
        Sound::CallRing,
        Sound::CallEnd,
        Sound::PttActivate,
        Sound::PttDeactivate,
    ];

    #[test]
    fn every_sound_is_its_own_file_and_loads() {
        let mut seen = [false; SOUNDS];
        for sound in ALL {
            assert!(!std::mem::replace(&mut seen[sound as usize], true), "{sound:?} shares an index");
            if let Some(bytes) = wav_bytes(sound) {
                // The embedded bytes are the file `Sound::asset()` names.
                let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets").join(sound.asset());
                assert_eq!(std::fs::read(&path).unwrap(), bytes, "{}", path.display());
            }
            let pcm = load_ui_sound(sound).unwrap_or_else(|e| panic!("{sound:?}: {e}"));
            assert!(!pcm.is_empty() && matches!(pcm.rate(), 44_100 | 48_000), "{sound:?}");
        }
    }

    #[test]
    fn a_test_never_plays_on_the_real_output() {
        // A self-test's check: silent, unless it named a sink.
        assert_eq!(CueOutput::choose(true, true, None), CueOutput::Silent);
        assert_eq!(CueOutput::choose(true, false, None), CueOutput::Silent);
        assert_eq!(CueOutput::choose(true, true, Some("")), CueOutput::Silent);
        assert_eq!(CueOutput::choose(true, false, Some("null-1")), CueOutput::Sink("null-1".into()));
        // The app: the system's output; the variable counts in development builds only.
        assert_eq!(CueOutput::choose(false, false, None), CueOutput::System);
        assert_eq!(CueOutput::choose(false, false, Some("null-1")), CueOutput::System);
        assert_eq!(CueOutput::choose(false, false, Some("off")), CueOutput::System);
        assert_eq!(CueOutput::choose(false, true, Some("null-1")), CueOutput::Sink("null-1".into()));
        assert_eq!(CueOutput::choose(false, true, Some("off")), CueOutput::Silent);

        assert_eq!(CueOutput::Silent.device(Some("null-1")), None);
        // The app: the voice output device of the settings; "Default" is the OS default.
        assert_eq!(CueOutput::System.device(Some("speakers")), Some(Some("speakers")));
        assert_eq!(CueOutput::System.device(None), Some(None));
        // The sink only while a voice session would play on it too.
        let sink = CueOutput::Sink("null-1".into());
        assert_eq!(sink.device(Some("null-1")), Some(Some("null-1")));
        assert_eq!(sink.device(Some("speakers")), None);
        assert_eq!(sink.device(None), None);
    }

    #[test]
    fn a_test_microphone_is_the_sinks_monitor_only() {
        let test = TestInputMicTest { input: "null-1.monitor".into() };
        let sink: LevelSink = std::sync::Arc::new(|_| {});
        // Refused before the core is asked (there is none in a unit test).
        assert!(matches!(test.start(None, Processing::default(), sink.clone()), Err(MicTestError::Failed(_))));
        assert!(matches!(test.start(Some("alsa_input.usb-mic"), Processing::default(), sink), Err(MicTestError::Failed(_))));
    }
}
