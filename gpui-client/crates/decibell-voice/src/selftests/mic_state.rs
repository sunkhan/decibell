//! The microphone shown muted is the microphone not sent (audit 2: the core kept mute and deafen
//! three times over, and some orders showed the user muted while the microphone went out; the
//! fix is `decibell_core::media::mic_state`).
//!
//! `voice-mic-state`: this app as `perf3` in Lounge, its microphone the monitor of a null sink the
//! check plays a speech-like 500 Hz tone into, sent with the processing off and the gate always
//! open (nothing but the mute holds it back); a headless `perf4` listens on a sink of its own,
//! read by `parec`. The same sequence of mute and deafen changes, once by clicks on the user
//! panel's buttons and once by the hotkeys (the core's hotkey event, as a bound key's listener
//! sends it): mute; deafen; the mute button while deafened (it undeafens and unmutes: two core
//! calls in no fixed order); mute; deafen twice at once (two toggles before the first answer, as
//! a double press or two devices make them); undeafen (the mute chosen before comes back);
//! unmute; a double deafen; undeafen (unmuted again). After every step the panel shows what the user's rules say, and
//! perf4 hears the tone exactly while the panel shows the microphone on.

use decibell_core::hotkeys::Action;
use decibell_harness::test_signals::{self, Player};

use super::tones::{join_with_mic, mic_sink, use_mic};
use super::*;

const EAR_ENV: &str = "DECIBELL_TEST_EAR_SINK";
const TONE_HZ: f32 = 500.;
/// The tone as perf4 hears it while our microphone is on (−12 dBFS played, the gate open, no
/// processing) is far above this; while it's off, nothing of it arrives.
const HEARD_DB: f32 = -40.;

const ABOUT: &str = "the microphone shown muted is the microphone not sent: our microphone a speech-like 500 Hz tone, sent unprocessed with the gate open; perf4 listening on a sink of its own. Mute, deafen, the mute button while deafened, mute, a double deafen, undeafen, unmute, a double deafen, undeafen: by the user panel's buttons, then by the hotkeys. After each, the panel shows what the rules say and perf4 hears the tone exactly while the panel shows the microphone on";

pub(super) fn tests() -> Vec<SelfTest> {
    vec![SelfTest { name: "voice-mic-state", about: ABOUT, run: |cx| Box::pin(parent_mic_state(cx)) }]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![SelfTest { name: "voice-mic-state", about: "(in the app) mute and deafen against what perf4 hears", run: |cx| Box::pin(check_mic_state(cx)) }]
}

async fn parent_mic_state(cx: TestCx) -> Result<()> {
    if !test_signals::tools_present() {
        cx.log("SKIP: pw-play or parec is missing (the test's sounds and level reads need them)");
        return Ok(());
    }
    let ear = match test_audio::NullSink::load("-ear") {
        Ok(sink) => sink,
        Err(e) => {
            cx.log(format_args!("SKIP: no null sink ({e:#})"));
            return Ok(());
        }
    };
    let extra = vec![(EAR_ENV.to_string(), ear.name().to_string())];
    let result = super::tones::parent_with_mic(cx, "voice-mic-state", ACCOUNT, extra).await;
    drop(ear);
    result
}

/// A change of the user's: a button of the user panel, or its hotkey.
#[derive(Clone, Copy, Debug)]
enum Press {
    Mute,
    Deafen,
    /// The deafen button twice before the first answer came back.
    DeafenTwice,
}

/// What the user's rules say a press makes of (chosen mute, deafened), from what the panel shows.
fn after(press: Press, (chosen, deafened): (bool, bool)) -> (bool, bool) {
    match press {
        // The mute button while deafened undeafens and unmutes (Discord's rule).
        Press::Mute if deafened => (false, false),
        Press::Mute => (!chosen, false),
        Press::Deafen => (chosen, !deafened),
        // Both toggles read "not deafened": deafen, twice.
        Press::DeafenTwice => (chosen, true),
    }
}

/// The panel's state: (muted as shown, deafened).
fn shown(cx: &mut App) -> (bool, bool) {
    let s = model(cx).live.voice.session.read(cx);
    (s.muted, s.deafened)
}

async fn press(cx: &TestCx, how: &str, p: Press) -> Result<()> {
    match (how, p) {
        ("the panel", Press::Mute) => click_probe(cx, "user-panel-mute").await?,
        ("the panel", Press::Deafen) => click_probe(cx, "user-panel-deafen").await?,
        ("the panel", Press::DeafenTwice) => {
            // Two clicks inside one frame: the second toggle reads the state the first one saw.
            cx.update(|_, cx| {
                actions::voice::toggle_deafen(cx);
                actions::voice::toggle_deafen(cx);
            })?;
        }
        (_, Press::Mute) => super::hotkey(cx, Action::ToggleMute)?,
        (_, Press::Deafen) => super::hotkey(cx, Action::ToggleDeafen)?,
        (_, Press::DeafenTwice) => {
            super::hotkey(cx, Action::ToggleDeafen)?;
            super::hotkey(cx, Action::ToggleDeafen)?;
        }
    }
    park_pointer(cx)?;
    Ok(())
}

/// perf4's ear: the tone's level (dBFS) over 1.2 s.
async fn heard(cx: &TestCx, ear: &str) -> Result<f32> {
    let rec = super::studio_flows::listen(cx, ear, 1.2).await?;
    Ok(test_signals::db(test_signals::tone_power(&rec.left, TONE_HZ)))
}

async fn check_mic_state(cx: TestCx) -> Result<()> {
    let (Some(mic), Ok(ear)) = (mic_sink(), std::env::var(EAR_ENV)) else {
        cx.log("SKIP: the test's sinks aren't here (no pactl)");
        return Ok(());
    };
    ready(&cx).await?;
    use_mic(&cx, &mic)?;
    // Nothing but the mute holds the tone back: no processing, no voice detector, the gate's
    // threshold at its floor ("always open").
    cx.update(|_, cx| {
        actions::voice::set_auto_sensitivity(false, cx);
        actions::voice::set_noise_suppression_level(0, cx);
        actions::voice::set_agc_enabled(false, cx);
        actions::voice::set_voice_threshold(-60., cx);
    })?;
    join_with_mic(&cx, LOUNGE, &mic).await?;
    let peer = Peer::start(&steps(&[
        "audio-devices", &ear, "voice-join", "Lounge", "wait", "mls", "ready", "undeafen", "print", "joined", "wait-file", "@cue:quit",
        "voice-leave", "logout",
    ]))?;
    peer.wait_line(&cx, "MARK joined", Duration::from_secs(60)).await?;
    let peer_uid = account_uid(PEER)?;
    wait_for(&cx, Duration::from_secs(10), "perf4 in Lounge", move |cx| in_channel(cx, LOUNGE, peer_uid)).await?;
    let dir = Profile::new("mic-state")?;
    let wav = dir.0.join("talk.wav");
    test_signals::write_wav(&wav, 1, &test_signals::speechlike_sine(TONE_HZ, 0.25, 300.))?;
    let _talk = Player::start(&wav, &mic, "mic-state")?;
    super::studio_flows::unmuted_not_deafened(&cx).await?;
    cx.sleep(Duration::from_millis(800)).await;
    let level = heard(&cx, &ear).await?;
    cx.log(format_args!("unmuted at the start: perf4 hears the tone at {level:.1} dBFS"));
    ensure!(level > HEARD_DB, "unmuted, perf4 doesn't hear our microphone ({level:.1} dBFS at {TONE_HZ} Hz)");

    let sequence = [
        Press::Mute,
        Press::Deafen,
        Press::Mute,
        Press::Mute,
        Press::DeafenTwice,
        Press::Deafen,
        Press::Mute,
        // Unmuted, a double deafen, then undeafen: the old engine kept "muted" from the second
        // deafen for the undeafen while the pipeline sent the microphone.
        Press::DeafenTwice,
        Press::Deafen,
    ];
    let mut problems = Vec::new();
    for how in ["the panel", "the hotkeys"] {
        // From unmuted, not deafened.
        let mut rules = (false, false);
        ensure!(cx.update(|_, cx| shown(cx))? == rules, "{how}: not unmuted and undeafened at the start");
        for (i, &p) in sequence.iter().enumerate() {
            rules = after(p, rules);
            let want = (rules.0 || rules.1, rules.1);
            press(&cx, how, p).await?;
            let what = format!("{how}, step {} ({p:?})", i + 1);
            if wait_for(&cx, Duration::from_secs(5), &what, move |cx| shown(cx) == want).await.is_err() {
                problems.push(format!("{what}: the panel shows {:?}, the rules say {want:?}", cx.update(|_, cx| shown(cx))?));
            }
            cx.sleep(Duration::from_millis(700)).await;
            let (muted, deafened) = cx.update(|_, cx| shown(cx))?;
            let level = heard(&cx, &ear).await?;
            let on_air = level > HEARD_DB;
            cx.log(format_args!(
                "{what}: the panel shows {}{}; perf4 hears {level:.1} dBFS at {TONE_HZ} Hz",
                if muted { "muted" } else { "unmuted" },
                if deafened { ", deafened" } else { "" }
            ));
            if on_air == muted {
                problems.push(format!(
                    "{what}: the panel shows the microphone {} and perf4 {} it ({level:.1} dBFS)",
                    if muted { "off" } else { "on" },
                    if on_air { "hears" } else { "doesn't hear" }
                ));
            }
        }
        ensure!(rules == (false, false), "the sequence doesn't end where it started");
    }
    peer.cue("quit")?;
    leave(&cx).await?;
    ensure!(problems.is_empty(), "what the panel showed and what was sent disagree: {}", problems.join("; "));
    Ok(())
}
