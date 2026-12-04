//! Our microphone's mute and deafen, through the real control path (audit 2,
//! the mic-live-while-shown-muted race): a P2P voice engine on loopback UDP,
//! its microphone the monitor of a null sink of the test's, its output another
//! (nothing heard, no desktop device opened), processing off and the threshold
//! at its floor so an unmuted pipeline sends every frame. Every ordering of
//! mute, unmute, deafen and undeafen of length up to four, from a reset state:
//! after each step what the core reports as muted must be what the pipeline
//! does (a voice frame on the wire while it reports muted fails), and it must be
//! what the user's rules say (deafening mutes; undeafening restores the mute the
//! user last chose, before or during the deafen).

use std::net::UdpSocket;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::media_socket::MediaSocket;
use super::mic_state::MicState;
use super::packet::{AUDIO_HEADER_SIZE, PACKET_TYPE_AUDIO};
use super::pipeline::{FLAG_MUTED, FLAG_SILENCE};
use super::test_sink::TestSink;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Mute,
    Unmute,
    Deafen,
    Undeafen,
}

const OPS: [Op; 4] = [Op::Mute, Op::Unmute, Op::Deafen, Op::Undeafen];

/// The user's rules, written here from FEATURES.md 7.2 / the user panel: the
/// mute the user chose is kept whatever happens; deafened, the microphone is off
/// too; undeafening brings back the chosen mute.
#[derive(Clone, Copy, Debug, Default)]
struct Rules {
    chosen_mute: bool,
    deafened: bool,
}

impl Rules {
    fn apply(&mut self, op: Op) {
        match op {
            Op::Mute => self.chosen_mute = true,
            Op::Unmute => self.chosen_mute = false,
            Op::Deafen => self.deafened = true,
            Op::Undeafen => self.deafened = false,
        }
    }
    fn muted(&self) -> bool {
        self.chosen_mute || self.deafened
    }
}

/// The core's state with a running engine, and what the engine sends.
struct Rig {
    state: crate::state::AppState,
    /// A voice session takes the microphone from a mic test: the mic test's
    /// own tests wait while this engine runs.
    _one: std::sync::MutexGuard<'static, ()>,
    wire: UdpSocket,
    _mic: TestSink,
    _out: TestSink,
    _rt: tokio::runtime::Runtime,
}

impl Rig {
    fn start() -> Option<Rig> {
        let one = super::mic_test::tests::ONE.lock().unwrap_or_else(|e| e.into_inner());
        let mic = TestSink::load("mic")?;
        let out = TestSink::load("out")?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let _in_rt = rt.enter();
        let wire = UdpSocket::bind("127.0.0.1:0").unwrap();
        let voice = UdpSocket::bind("127.0.0.1:0").unwrap();
        voice.connect(wire.local_addr().unwrap()).unwrap();
        let media = UdpSocket::bind("127.0.0.1:0").unwrap();
        media.connect(wire.local_addr().unwrap()).unwrap();
        let engine = super::VoiceEngine::start_p2p(
            Arc::new(MediaSocket::plain(voice, "7")),
            Arc::new(MediaSocket::plain(media, "7")),
            "7".into(),
            64_000,
            Some(format!("{}.monitor", mic.name())),
            Some(out.name().to_string()),
            false,
        )
        .expect("a P2P engine on the test's sinks");
        // No processing (so no voice detector), the threshold at its floor:
        // unmuted, every frame of the silent microphone goes out as voice.
        engine.set_noise_suppression_level(0);
        engine.set_agc_enabled(false);
        engine.set_aec_enabled(false);
        engine.set_auto_sensitivity(false);
        engine.set_voice_threshold(-96.0);
        wire.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
        let mut state = crate::state::AppState::default();
        state.voice_engine = Some(engine);
        Some(Rig { state, _one: one, wire, _mic: mic, _out: out, _rt: rt })
    }

    /// One of the user's changes, as the core's `set_voice_mute` /
    /// `set_voice_deafen` make it; what it then reports as muted.
    fn apply(&mut self, op: Op) -> bool {
        change(&mut self.state, op).muted()
    }

    /// What the pipeline sends over `window` once it has taken the change (its
    /// loop runs every 5 ms): (voice frames, frames flagged muted, frames).
    fn sending(&self, window: Duration) -> (usize, usize, usize) {
        std::thread::sleep(Duration::from_millis(15));
        let mut buf = [0u8; 2048];
        // What left before: dropped.
        while self.wire.recv(&mut buf).is_ok() {}
        let (mut voice, mut muted, mut all) = (0, 0, 0);
        let until = Instant::now() + window;
        while Instant::now() < until {
            let Ok(n) = self.wire.recv(&mut buf) else { continue };
            if n <= AUDIO_HEADER_SIZE || buf[0] != PACKET_TYPE_AUDIO {
                continue;
            }
            let flags = buf[AUDIO_HEADER_SIZE];
            all += 1;
            voice += (flags & FLAG_SILENCE == 0) as usize;
            muted += (flags & FLAG_MUTED != 0) as usize;
        }
        (voice, muted, all)
    }
}

/// The core's change (`api::voice::change_mic`) for `op`.
fn change(state: &mut crate::state::AppState, op: Op) -> MicState {
    crate::api::voice::change_mic(state, |m| match op {
        Op::Mute => m.set_mute(true),
        Op::Unmute => m.set_mute(false),
        Op::Deafen => m.set_deafen(true),
        Op::Undeafen => m.set_deafen(false),
    })
}

/// Every ordering of the four changes, of length one to four.
fn orderings() -> Vec<Vec<Op>> {
    let mut all: Vec<Vec<Op>> = vec![vec![]];
    let mut last: Vec<Vec<Op>> = vec![vec![]];
    for _ in 0..4 {
        last = last.iter().flat_map(|s| OPS.iter().map(move |&op| [s.clone(), vec![op]].concat())).collect();
        all.extend(last.iter().cloned());
    }
    all.retain(|s| !s.is_empty());
    all
}

/// Without an engine (between sessions) the record follows the same rules,
/// and the next engine is handed it (`join_voice_channel`, the call's start).
#[test]
fn without_an_engine_the_record_follows_the_rules() {
    for seq in orderings() {
        let mut state = crate::state::AppState::default();
        let mut rules = Rules::default();
        for &op in &seq {
            rules.apply(op);
            let mic = change(&mut state, op);
            assert_eq!((mic.muted(), mic.deafened()), (rules.muted(), rules.deafened), "{seq:?}");
            assert_eq!(mic.muted_before_deafen(), rules.chosen_mute, "{seq:?}");
        }
        // What a client or a saved state hands back gives the same record.
        let mic = state.voice_mic;
        assert_eq!(MicState::from_parts(mic.muted(), mic.deafened(), mic.muted_before_deafen()), mic, "{seq:?}");
    }
}

#[test]
fn what_the_core_reports_as_muted_is_what_the_pipeline_does() {
    let Some(mut rig) = Rig::start() else { return };
    // The engine opened, the microphone running: voice goes out.
    let deadline = Instant::now() + Duration::from_secs(10);
    while rig.sending(Duration::from_millis(60)).0 == 0 {
        assert!(Instant::now() < deadline, "the unmuted engine never sent its microphone");
    }
    let mut failures = Vec::new();
    let mut steps = 0;
    for seq in orderings() {
        // From the reset state: neither muted nor deafened.
        rig.apply(Op::Undeafen);
        rig.apply(Op::Unmute);
        let mut rules = Rules::default();
        for (i, &op) in seq.iter().enumerate() {
            rules.apply(op);
            let reported = rig.apply(op);
            let (voice, flagged, all) = rig.sending(Duration::from_millis(30));
            steps += 1;
            let what = format!("{:?} (after step {})", seq, i + 1);
            if reported != rules.muted() {
                failures.push(format!("{what}: reported {}, the user's rules say {}", muted_text(reported), muted_text(rules.muted())));
            }
            if reported && voice > 0 {
                failures.push(format!("{what}: reported muted, {voice} voice frames went out"));
            }
            if !reported && voice == 0 {
                failures.push(format!("{what}: reported unmuted, no voice went out ({all} frames, {flagged} flagged muted)"));
            }
            if failures.len() >= 12 {
                break;
            }
        }
        if failures.len() >= 12 {
            break;
        }
    }
    println!("{steps} steps of every ordering of up to four changes: {} disagreements", failures.len());
    assert!(failures.is_empty(), "{} disagreements, the first:\n{}", failures.len(), failures.join("\n"));
}

fn muted_text(m: bool) -> &'static str {
    if m { "muted" } else { "unmuted" }
}
