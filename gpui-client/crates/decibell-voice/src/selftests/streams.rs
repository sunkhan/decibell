//! Go Live and stream sound end to end (PARITY 8.1, 8.3): this app as `perf3`, headless peers as
//! `perf4` (a streamer) and `alice` (Daily Gaming's owner: a throwaway channel's overwrite, server
//! mute). Every sound plays only on null sinks the parent made, and every level is read from a
//! sink's monitor by `parec` (routing and levels, never quality).
//!
//! - `voice-stream-gate`: a throwaway voice channel whose @everyone overwrite denies STREAM: no
//!   share button in the dock or the empty room, and the copy doesn't offer it; the overwrite
//!   cleared, both come back while we're there; denied again with the Go Live dialog open, the
//!   dialog stays (the renderer's `showPicker`) and Go Live is refused by the community with its
//!   toast. The channel is deleted by the parent whatever happened.
//! - `voice-golive-sources`: the in-app source grid (`DECIBELL_GO_LIVE_SOURCES=fixture`, the
//!   Windows grid's platform-neutral code): Go Live does nothing until a source is picked; a screen,
//!   then a window on the Windows tab, picked by a click; Go Live then starts (the fake portal).
//! - `voice-stream-audio`: perf4 streams a recording with a 440 Hz tone; watched, it is heard on
//!   the voice output, not before, and not after unwatching; the stream volume's track and its mute
//!   change the level; the separate stream output puts it on that sink alone and follows the option
//!   and the device; server-muted by alice, perf4's stream keeps its sound (owner decision).
//! - `voice-stream-sound`: our Go Live with sound (the fake portal, the core's PipeWire tap): two
//!   test tones of the parent's (`tonealpha`, `tonebeta`, on a null sink) are listed (the second
//!   once it starts, by the 2 s refresh), never Decibell itself; Only these / All except / All
//!   apps, ticks in the dialog and in the live popover, reach the tap (links into its capture sink
//!   read from the PipeWire graph; the captured level for one ticked tone); a ticked app that
//!   stops stays listed as not running.

use std::time::{Duration, Instant};

use decibell_model::live::voice::VideoCodec;
use decibell_model::live::voice::go_live::{STREAM_PRESETS, StreamAudioMode, StreamSettings};
use decibell_model::live::voice::streams::OwnStreamPhase;
use decibell_model::stores::permissions::perm;

use super::*;

/// The throwaway channel's name prefix: the parent deletes every channel starting with it.
const GATE_PREFIX: &str = "st-nostream";
const GATE_ENV: &str = "DECIBELL_TEST_GATE_CHANNEL";
/// The parent's tone players (`voice-stream-sound`): their control files and identities.
const TONES_ENV: &str = "DECIBELL_TEST_TONES";
const TONE_A: &str = "tonealpha";
const TONE_B: &str = "tonebeta";

pub(super) fn tests() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-stream-gate", about: about("voice-stream-gate"), run: |cx| Box::pin(parent_stream_gate(cx)) },
        SelfTest {
            name: "voice-golive-sources",
            about: about("voice-golive-sources"),
            run: |cx| Box::pin(parent_golive_env(cx, "voice-golive-sources", vec![("DECIBELL_GO_LIVE_SOURCES".into(), "fixture".into())])),
        },
        SelfTest { name: "voice-stream-audio", about: about("voice-stream-audio"), run: |cx| Box::pin(parent_stream_audio(cx)) },
        SelfTest { name: "voice-stream-sound", about: about("voice-stream-sound"), run: |cx| Box::pin(parent_stream_sound(cx)) },
    ]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-stream-gate", about: "(in the app) STREAM denied in a voice channel", run: |cx| Box::pin(check_stream_gate(cx)) },
        SelfTest { name: "voice-golive-sources", about: "(in the app) the in-app source grid", run: |cx| Box::pin(check_golive_sources(cx)) },
        SelfTest { name: "voice-stream-audio", about: "(in the app) a watched stream's sound", run: |cx| Box::pin(check_stream_audio(cx)) },
        SelfTest { name: "voice-stream-sound", about: "(in the app) our stream's sound by app", run: |cx| Box::pin(check_stream_sound(cx)) },
    ]
}

// ── shared ──────────────────────────────────────────────────────────────────────────────

/// One `decibell-headless` script as `account` (no encryption step) run to its end: the parent's
/// cleanups.
async fn headless_once(cx: &TestCx, account: &str, list: &[&str]) -> Result<()> {
    let mut script = steps(list);
    script.push("logout".into());
    let peer = Peer::start_plain(account, &script)?;
    peer.wait_line(cx, "DONE", Duration::from_secs(90)).await?;
    Ok(())
}

/// What plays on `sink` over `seconds`, read from its monitor by `parec` (a process of ours): the
/// smallest of its 100 ms windows' peaks (a steady tone keeps every window up, a short sound
/// doesn't) and the loudest sample. The first 300 ms (the recorder starting) are dropped.
///
/// The recording is read as it comes ([`super::tones::Recorder`]: a thread drains parec's pipe), never
/// only after parec is stopped: a pipe holds 64 KiB, and only 8 KiB once the user's processes hold
/// more than `fs.pipe-user-pages-soft` pages of pipes (2026-12-05: a game under Wine held ~1,200), when
/// parec stalls after 3,840 samples and the test read "parec read only 3840 samples".
pub(super) async fn monitor_level(cx: &TestCx, sink: &str, seconds: f64) -> Result<(f32, f32)> {
    let recorder = super::tones::Recorder::start(sink)?;
    cx.sleep(Duration::from_secs_f64(seconds + 0.3)).await;
    let samples: Vec<f32> = recorder.finish().into_iter().map(f32::abs).collect();
    let skip = (48_000. * 0.3) as usize;
    ensure!(samples.len() > skip + 4_800, "parec read only {} samples from {sink}.monitor", samples.len());
    let kept = &samples[skip..];
    let peak = kept.iter().copied().fold(0f32, f32::max);
    let floor = kept.chunks(4_800).filter(|w| w.len() == 4_800).map(|w| w.iter().copied().fold(0f32, f32::max)).fold(f32::MAX, f32::min);
    Ok((floor, peak))
}

/// A steady sound on `sink` (every 100 ms window above `min`): its windows' smallest peak.
pub(super) async fn heard(cx: &TestCx, sink: &str, what: &str, min: f32) -> Result<f32> {
    let (floor, peak) = monitor_level(cx, sink, 1.).await?;
    ensure!(floor > min, "{what}: {sink} isn't playing the tone (windows' smallest peak {floor:.4}, loudest {peak:.4})");
    Ok(floor)
}

/// Nothing on `sink` (no sample above 0.005).
async fn quiet(cx: &TestCx, sink: &str, what: &str) -> Result<()> {
    let (_, peak) = monitor_level(cx, sink, 1.).await?;
    ensure!(peak < 0.005, "{what}: {sink} plays something (peak {peak:.4})");
    Ok(())
}

/// The Go Live parents' tools and stack, or a SKIP.
async fn golive_ready(cx: &TestCx) -> Result<bool> {
    let have = |program: &str, args: &[&str]| {
        Command::new(program).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    };
    for (program, args, what) in [
        ("python3", &["-I", "-c", "import dbus, gi"][..], "python3 with dbus-python and PyGObject"),
        ("gst-inspect-1.0", &["pipewiresink"][..], "GStreamer's pipewiresink"),
        ("pw-cli", &["--version"][..], "pw-cli"),
        ("dbus-daemon", &["--version"][..], "dbus-daemon"),
        ("parec", &["--version"][..], "parec"),
        ("pw-play", &["--version"][..], "pw-play"),
    ] {
        if !have(program, args) {
            cx.log(format_args!("SKIP: {what} is missing (the fake portal, the test source or the level reads need it)"));
            return Ok(false);
        }
    }
    if stack()?.is_none() {
        cx.log("SKIP: the local stack is down (tools/dev/local-stack.sh up)");
        return Ok(false);
    }
    Ok(true)
}

/// [`parent_golive`] with more of the child's environment.
async fn parent_golive_env(cx: TestCx, name: &'static str, extra: Vec<(String, String)>) -> Result<()> {
    if !golive_ready(&cx).await? {
        return Ok(());
    }
    let rig = GoLiveRig::start()?;
    cx.log(format_args!("rig: a private bus, the test pattern as PipeWire node {}, the fake portal", rig.node));
    let mut env = rig.env();
    env.extend(extra);
    let result = parent_env(cx.clone(), name, ACCOUNT, env).await;
    for line in rig.portal_log().lines() {
        cx.log(format_args!("│ {line}"));
    }
    drop(rig);
    cx.log("rig stopped (portal, test source, bus)");
    result
}

/// Data saver (720p30: what the test pattern is), Auto, sound as `share_audio`.
fn stream_for_test_pattern(share_audio: bool, cx: &TestCx) -> Result<()> {
    let saver = STREAM_PRESETS.iter().find(|p| p.id == "saver").context("no Data saver preset")?;
    cx.update(move |_, cx| {
        actions::voice::update_stream_settings(
            |s| {
                s.share_audio = share_audio;
                s.enforced_codec = VideoCodec::Unknown;
                s.audio_mode = StreamAudioMode::All;
                s.audio_apps.clear();
                s.apply_preset(saver);
            },
            cx,
        )
    })
}

async fn software_caps_loaded(cx: &TestCx) -> Result<()> {
    cx.update(|_, cx| crate::codecs::ensure_caps(cx))?;
    wait_for(cx, Duration::from_secs(30), "the encoder caps", |cx| {
        let e = crate::codecs::Encoders::global(cx);
        let e = e.read(cx);
        e.loaded && !e.caps.is_empty()
    })
    .await?;
    Ok(())
}

async fn open_go_live(cx: &TestCx) -> Result<()> {
    draw_pending(cx)?;
    click_probe(cx, "dock-share").await?;
    wait_for(cx, Duration::from_secs(5), "the Go Live dialog", |_| probes::flag_set("go-live-open")).await?;
    settle_drawn(cx).await?;
    Ok(())
}

async fn go_live_now(cx: &TestCx) -> Result<()> {
    click_probe(cx, "go-live-start").await?;
    wait_for(cx, Duration::from_secs(30), "the stream to go live", |cx| {
        let o = model(cx).live.voice.own_stream.read(cx);
        o.is_live() || (o.phase == OwnStreamPhase::Idle && o.error.is_some())
    })
    .await?;
    let error = cx.update(|_, cx| model(cx).live.voice.own_stream.read(cx).error.clone())?;
    ensure!(cx.update(|_, cx| model(cx).live.voice.own_stream.read(cx).is_live())?, "Go Live failed: {error:?}");
    // The dialog closes once live and takes every click until it has faded out.
    wait_for(cx, Duration::from_secs(5), "the dialog to close once live", |_| !probes::flag_set("go-live-open")).await?;
    cx.sleep(Duration::from_millis(400)).await;
    Ok(())
}

async fn stop_sharing(cx: &TestCx) -> Result<()> {
    draw_pending(cx)?;
    click_probe(cx, "dock-share").await?;
    wait_for(cx, Duration::from_secs(10), "the stream to stop", |cx| model(cx).live.voice.own_stream.read(cx).phase == OwnStreamPhase::Idle).await?;
    Ok(())
}

// ── voice-stream-gate ───────────────────────────────────────────────────────────────────

async fn parent_stream_gate(cx: TestCx) -> Result<()> {
    if !golive_ready(&cx).await? {
        return Ok(());
    }
    let gate = format!("{GATE_PREFIX}-{}", std::process::id());
    let result = parent_golive_env(cx.clone(), "voice-stream-gate", vec![(GATE_ENV.into(), gate.clone())]).await;
    // Whatever happened: no throwaway channel stays (none left is fine).
    match headless_once(&cx, "alice", &["channel-delete-prefix", GATE_PREFIX]).await {
        Ok(()) => cx.log(format_args!("cleanup: no channel named {GATE_PREFIX}… is left in Daily Gaming")),
        Err(e) => cx.log(format_args!("cleanup of {gate} failed: {e:#}")),
    }
    result
}

fn channel_named(cx: &App, name: &str) -> Option<String> {
    model(cx)
        .community(daily_gaming(), cx)
        .and_then(|c| c.channels.read(cx).list().iter().find(|c| *c.name == *name).map(|c| c.id.to_string()))
}

fn alone_copy() -> String {
    probes::text_of("voice-alone-copy").map(|t| t.to_string()).unwrap_or_default()
}

/// Our share entry points as drawn now: the dock's button and the empty room's (each forgotten,
/// then the window drawn: a probe keeps its last bounds after its element went).
async fn share_buttons_drawn(cx: &TestCx) -> Result<(bool, bool)> {
    probes::forget("dock-share");
    probes::forget("alone-share");
    draw_pending(cx)?;
    settle_drawn(cx).await?;
    Ok((probes::bounds("dock-share").is_some(), probes::bounds("alone-share").is_some()))
}

async fn check_stream_gate(cx: TestCx) -> Result<()> {
    let gate = std::env::var(GATE_ENV).context("no gate channel's name")?;
    ready(&cx).await?;
    software_caps_loaded(&cx).await?;
    let start = cx.update(|_, cx| StreamSettings::of(model(cx).settings.read(cx).get()))?;
    stream_for_test_pattern(false, &cx)?;
    let alice = Peer::start_plain(
        "alice",
        &steps(&[
            "channel-create", &gate, "voice", "channel-everyone", &gate, "0", "4096", "print", "gated",
            "wait-file", "@cue:open", "channel-everyone", &gate, "0", "0", "print", "open",
            "wait-file", "@cue:deny", "channel-everyone", &gate, "0", "4096", "print", "denied",
            "wait-file", "@cue:quit", "logout",
        ]),
    )?;
    alice.wait_line(&cx, "MARK gated", Duration::from_secs(60)).await?;
    let name = gate.clone();
    wait_for(&cx, Duration::from_secs(15), "the throwaway channel in our list", move |cx| channel_named(cx, &name).is_some()).await?;
    let id = cx.update(|_, cx| channel_named(cx, &gate))?.context("the channel went")?;
    let can_stream = {
        let id = id.clone();
        move |cx: &mut App| model(cx).channel_permission(daily_gaming(), &id, perm::STREAM, cx)
    };
    wait_for(&cx, Duration::from_secs(10), "STREAM denied to us there", {
        let can = can_stream.clone();
        move |cx| !can(cx)
    })
    .await?;
    cx.log(format_args!("{gate} ({id}): @everyone denied STREAM, so are we"));

    // 1. Denied: no way to go live, and the empty room doesn't offer it. (Joined from the sidebar
    //    when the new channel is in view there, else as its click would.)
    if wait_probe(&cx, &format!("voice:{id}")).await.is_ok() {
        join(&cx, &id).await?;
    } else {
        let channel = decibell_model::ChannelId::from(id.as_str());
        cx.update(move |_, cx| actions::voice::join_voice_channel(daily_gaming(), channel, cx).detach())?;
        let ch = id.clone();
        wait_for(&cx, Duration::from_secs(20), "the voice session with MLS ready", move |cx| {
            let s = model(cx).live.voice.session.read(cx);
            s.is_connected_to(daily_gaming(), &ch) && s.e2ee.as_ref().is_some_and(|e| e.phase == VoiceE2eePhase::Ready)
        })
        .await?;
        cx.log(format_args!("{id} isn't in the sidebar's view: joined as its click does"));
    }
    let (dock, alone) = share_buttons_drawn(&cx).await?;
    let copy = alone_copy();
    cx.log(format_args!("in {gate}: dock share button {dock}, empty room's Share screen {alone}; the copy reads {copy:?}"));
    ensure!(!dock && !alone, "a share button is drawn without STREAM (dock {dock}, empty room {alone})");
    ensure!(!copy.is_empty() && !copy.to_lowercase().contains("share your screen"), "the empty room's copy offers sharing: {copy:?}");

    // 2. Allowed while we're there: both come back, the copy offers it.
    alice.cue("open")?;
    alice.wait_line(&cx, "MARK open", Duration::from_secs(20)).await?;
    wait_for(&cx, Duration::from_secs(10), "STREAM granted", {
        let can = can_stream.clone();
        move |cx| can(cx)
    })
    .await?;
    wait_probe(&cx, "dock-share").await?;
    wait_probe(&cx, "alone-share").await?;
    wait_for(&cx, Duration::from_secs(5), "the copy offering a share", |_| alone_copy().to_lowercase().contains("share your screen")).await?;
    settle_drawn(&cx).await?;
    let dock_with_share = wait_probe(&cx, "voice-dock").await?.size.width;
    cx.log(format_args!("the overwrite cleared: both share buttons are back, the copy reads {:?}", alone_copy()));

    // 3. Denied again with the dialog open: the dialog stays (the renderer's picker isn't gated),
    //    the dock's button goes, and Go Live is refused by the community with its toast.
    open_go_live(&cx).await?;
    alice.cue("deny")?;
    alice.wait_line(&cx, "MARK denied", Duration::from_secs(20)).await?;
    wait_for(&cx, Duration::from_secs(10), "STREAM denied again", {
        let can = can_stream.clone();
        move |cx| !can(cx)
    })
    .await?;
    let (dock, _) = share_buttons_drawn(&cx).await?;
    ensure!(!dock, "the dock's share button stayed without STREAM");
    // Fail-safe beside the forgotten probe: the dock is drawn narrower (its share button gone).
    let dock_now = wait_probe(&cx, "voice-dock").await?.size.width;
    ensure!(dock_now < dock_with_share, "the dock is {dock_now:?} wide, as with its share button ({dock_with_share:?})");
    ensure!(probes::flag_set("go-live-open"), "the Go Live dialog closed when STREAM was taken away (the renderer keeps it open)");
    cx.log("denied with the dialog open: the dialog stays, the dock's share button went");
    let toasts_before = cx.update(|_, cx| model(cx).toasts.read(cx).toasts().len())?;
    go_live_now(&cx).await?;
    let refusal = "You don't have permission to stream here.";
    let t = wait_for(&cx, Duration::from_secs(10), "the community's refusal toast", move |cx| {
        model(cx).toasts.read(cx).toasts().iter().any(|t| t.title.as_ref() == refusal)
    })
    .await?;
    cx.log(format_args!("Go Live: refused by the community, toast {refusal:?} {} ms after the start ({toasts_before} toasts before)", t.as_millis()));
    // As in the renderer, our side runs until stopped: the dock's button is Stop sharing.
    stop_sharing(&cx).await?;
    cx.log("Stop sharing ended our side");
    leave(&cx).await?;
    alice.cue("quit")?;
    cx.update(move |_, cx| actions::voice::update_stream_settings(|s| *s = start.clone(), cx))?;
    Ok(())
}

// ── voice-golive-sources ────────────────────────────────────────────────────────────────

async fn check_golive_sources(cx: TestCx) -> Result<()> {
    ready(&cx).await?;
    join(&cx, LOUNGE).await?;
    software_caps_loaded(&cx).await?;
    let start = cx.update(|_, cx| StreamSettings::of(model(cx).settings.read(cx).get()))?;
    stream_for_test_pattern(false, &cx)?;
    let picked = |cx: &mut App| model(cx).live.voice.own_stream.read(cx).source_id.clone();
    ensure!(cx.update(|_, cx| picked(cx))?.is_none(), "a source is picked before the dialog opened");
    open_go_live(&cx).await?;
    wait_probe(&cx, "source:screen:0:0").await?;
    // Nothing picked: Go Live does nothing.
    click_probe(&cx, "go-live-start").await?;
    cx.sleep(Duration::from_millis(600)).await;
    let phase = cx.update(|_, cx| model(cx).live.voice.own_stream.read(cx).phase.clone())?;
    ensure!(phase == OwnStreamPhase::Idle, "Go Live started with no source picked ({phase:?})");
    cx.log("the grid lists the screens; Go Live does nothing until one is picked");
    // A screen, then a window on the Windows tab.
    click_probe(&cx, "source:screen:1:0").await?;
    wait_for(&cx, Duration::from_secs(3), "Screen 2 picked", move |cx| picked(cx).as_deref() == Some("screen:1:0")).await?;
    wait_probe(&cx, "go-live-picked").await?;
    cx.log("Screen 2 clicked: picked, its summary shows");
    click_probe(&cx, "source-tab:Windows").await?;
    wait_probe(&cx, "source:window:1003:0").await?;
    settle_drawn(&cx).await?;
    click_probe(&cx, "source:window:1003:0").await?;
    wait_for(&cx, Duration::from_secs(3), "the Inbox window picked", move |cx| picked(cx).as_deref() == Some("window:1003:0")).await?;
    cx.log("the Windows tab, then Inbox clicked: picked");
    // Go Live now starts (on Linux the portal picks what is captured: the fake one's test pattern).
    settle_drawn(&cx).await?;
    go_live_now(&cx).await?;
    cx.log("Go Live with a window picked: live");
    stop_sharing(&cx).await?;
    leave(&cx).await?;
    cx.update(move |_, cx| actions::voice::update_stream_settings(|s| *s = start.clone(), cx))?;
    Ok(())
}

// ── voice-stream-audio ──────────────────────────────────────────────────────────────────

async fn parent_stream_audio(cx: TestCx) -> Result<()> {
    if Command::new("parec").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_err() {
        cx.log("SKIP: parec is missing (the level reads need it)");
        return Ok(());
    }
    let second = match test_audio::NullSink::load("-stream") {
        Ok(sink) => sink,
        Err(e) => {
            cx.log(format_args!("SKIP: no second null sink ({e:#})"));
            return Ok(());
        }
    };
    let extra = vec![(SECOND_SINK_ENV.to_string(), second.name().to_string())];
    let result = parent_env(cx.clone(), "voice-stream-audio", ACCOUNT, extra).await;
    drop(second);
    if result.is_err() && stack()?.is_some() {
        // perf4's server mute is kept on the member: never leave it on.
        match headless_once(&cx, "alice", &["voice-mod", PEER, "server_unmute"]).await {
            Ok(()) => cx.log("cleanup: perf4 is not server-muted"),
            Err(e) => cx.log(format_args!("cleanup (perf4's server mute) failed: {e:#}")),
        }
    }
    result
}

/// The focused stream's overlays shown (the pointer moved over the video), then a click at `at`.
async fn overlay_click(cx: &TestCx, at: impl Fn() -> Result<gpui::Point<Pixels>>) -> Result<()> {
    let video = wait_probe(cx, "focus-video").await?;
    cx.mouse_move(video.center())?;
    cx.sleep(Duration::from_millis(400)).await;
    settle_drawn(cx).await?;
    cx.click(at()?)?;
    cx.mouse_move(video.center())?;
    Ok(())
}

async fn check_stream_audio(cx: TestCx) -> Result<()> {
    let (Some(first), Ok(second)) = (test_sink(), std::env::var(SECOND_SINK_ENV)) else {
        cx.log("SKIP: the two test sinks aren't here (no pactl)");
        return Ok(());
    };
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    ready(&cx).await?;
    // Muted, not deafened: a viewer as anyone (deafening is the voices', not this test's).
    super::set_voice_state(&cx, true, false).await?;
    join(&cx, LOUNGE).await?;
    let peer_uid = account_uid(PEER)?;
    let path = file.display().to_string();
    let peer = Peer::start(&steps(&[
        "voice-join", "Lounge", "wait", "mls", "ready", "stream-file-tone", &path, "440", "print", "streaming",
        "wait-file", "@cue:stop", "stream-stop", "voice-leave", "logout",
    ]))?;
    peer.wait_line(&cx, "MARK streaming", Duration::from_secs(60)).await?;
    wait_probe(&cx, &format!("stream-tile:{peer_uid}")).await?;
    let has_audio = cx.update(move |_, cx| {
        model(cx).live.voice.streams.read(cx).session(Some(&(daily_gaming(), decibell_model::ChannelId::from(LOUNGE))), false).iter().any(|s| s.owner_uid == peer_uid && s.has_audio)
    })?;
    ensure!(has_audio, "perf4's stream isn't announced with sound");
    // perf4's join and stream sounds play out first.
    cx.sleep(Duration::from_millis(1500)).await;
    quiet(&cx, &first, "perf4 streams, not watched").await?;
    quiet(&cx, &second, "perf4 streams, not watched").await?;
    cx.log("perf4 streams with sound: nothing is heard while we don't watch");

    // Watched: heard on the voice output (the separate stream output is off).
    click_probe(&cx, &format!("stream-tile:{peer_uid}")).await?;
    wait_for(&cx, Duration::from_secs(15), "the first picture", move |cx| {
        crate::video_events::StreamStates::global(cx).read(cx).get(peer_uid).picture.is_some()
    })
    .await?;
    cx.sleep(Duration::from_millis(1200)).await;
    let full = heard(&cx, &first, "watching", 0.05).await?;
    quiet(&cx, &second, "watching, one output").await?;
    cx.log(format_args!("watched: the tone plays on the voice output {first} (level {full:.3}), not on {second}"));

    // The stream volume: its track at a quarter, its mute, back.
    let track = || probes::bounds("focus-volume:track").context("the stream volume's track isn't drawn (a stream with sound)");
    let at = |fraction: f32| {
        move || -> Result<gpui::Point<Pixels>> {
            let b = track()?;
            Ok(point(b.left() + gpui::px(7. + fraction * (84. - 14.)), b.center().y))
        }
    };
    overlay_click(&cx, at(0.25)).await?;
    wait_for(&cx, Duration::from_secs(3), "the stream gain at 25 %", |_| crate::focus::stream_gain_sent() == Some(0.25)).await?;
    cx.sleep(Duration::from_millis(400)).await;
    let quarter = heard(&cx, &first, "the volume at 25 %", 0.005).await?;
    let ratio = quarter / full;
    cx.log(format_args!("the volume's track at 25 %: level {quarter:.3}, {ratio:.2} of full"));
    ensure!((0.15..=0.4).contains(&ratio), "at 25 % the tone plays at {ratio:.2} of its full level");
    let mute = || probes::bounds("focus-volume:mute").map(|b| b.center()).context("the stream volume's mute isn't drawn");
    overlay_click(&cx, mute).await?;
    wait_for(&cx, Duration::from_secs(3), "the stream gain muted", |_| crate::focus::stream_gain_sent() == Some(0.)).await?;
    cx.sleep(Duration::from_millis(400)).await;
    quiet(&cx, &first, "the stream volume muted").await?;
    overlay_click(&cx, mute).await?;
    wait_for(&cx, Duration::from_secs(3), "the stream gain back at 25 %", |_| crate::focus::stream_gain_sent() == Some(0.25)).await?;
    cx.log("the volume's mute: silent; unmuted: back to 25 %");
    overlay_click(&cx, at(1.)).await?;
    wait_for(&cx, Duration::from_secs(3), "the stream gain at 100 %", |_| crate::focus::stream_gain_sent() == Some(1.)).await?;
    cx.sleep(Duration::from_millis(400)).await;
    park_pointer(&cx)?;

    // The separate stream output: there alone, following the option and the device.
    let first_mon = format!("{first}.monitor");
    let s2 = second.clone();
    cx.update(move |_, cx| {
        actions::voice::set_stream_output_device(Some(s2), cx);
        actions::voice::set_separate_stream_output(true, cx);
    })?;
    wait_streams(&cx, "the separate stream output on", &[&first, &second], &[&first_mon]).await?;
    cx.sleep(Duration::from_millis(600)).await;
    heard(&cx, &second, "on the stream output", 0.05).await?;
    quiet(&cx, &first, "on the stream output").await?;
    cx.log(format_args!("separate stream output on: the tone moved to {second}, the voice output is silent"));
    let s1 = first.clone();
    cx.update(move |_, cx| actions::voice::set_stream_output_device(Some(s1), cx))?;
    wait_streams(&cx, "the stream output on the voice output's sink", &[&first], &[&first_mon]).await?;
    cx.sleep(Duration::from_millis(600)).await;
    heard(&cx, &first, "the stream output device changed", 0.05).await?;
    quiet(&cx, &second, "the stream output device changed").await?;
    cx.log(format_args!("its device changed to {first}: the tone followed, {second} is silent"));
    let s2 = second.clone();
    cx.update(move |_, cx| actions::voice::set_stream_output_device(Some(s2), cx))?;
    wait_streams(&cx, "the stream output back on the second sink", &[&first, &second], &[&first_mon]).await?;
    cx.update(|_, cx| actions::voice::set_separate_stream_output(false, cx))?;
    wait_streams(&cx, "the separate stream output off", &[&first], &[&first_mon]).await?;
    cx.sleep(Duration::from_millis(600)).await;
    heard(&cx, &first, "the separate stream output off", 0.05).await?;
    quiet(&cx, &second, "the separate stream output off").await?;
    cx.log("off again: back on the voice output");

    // Server-muted by the owner, perf4's stream keeps its sound (owner decision).
    let alice = Peer::start_plain("alice", &steps(&["voice-mod", PEER, "server_mute", "print", "muted", "wait-file", "@cue:unmute", "voice-mod", PEER, "server_unmute", "print", "unmuted", "logout"]))?;
    alice.wait_line(&cx, "MARK muted", Duration::from_secs(60)).await?;
    let lounge = (daily_gaming(), decibell_model::ChannelId::from(LOUNGE));
    let key = lounge.clone();
    wait_for(&cx, Duration::from_secs(10), "perf4 server-muted in our roster", move |cx| {
        model(cx).live.voice.rosters.read(cx).channel(&key).is_some_and(|c| c.state(peer_uid).server_muted)
    })
    .await?;
    let unmute = async {
        cx.sleep(Duration::from_millis(500)).await;
        heard(&cx, &first, "perf4 server-muted", 0.05).await?;
        cx.log("perf4 server-muted by alice: its stream's sound plays on");
        anyhow::Ok(())
    }
    .await;
    alice.cue("unmute")?;
    alice.wait_line(&cx, "MARK unmuted", Duration::from_secs(20)).await?;
    let key = lounge.clone();
    wait_for(&cx, Duration::from_secs(10), "perf4 server-unmuted", move |cx| {
        model(cx).live.voice.rosters.read(cx).channel(&key).is_some_and(|c| !c.state(peer_uid).server_muted)
    })
    .await?;
    unmute?;

    // Unwatched: silent.
    cx.update(move |_, cx| actions::voice::stop_watching_stream(peer_uid, cx))?;
    cx.sleep(Duration::from_millis(1500)).await;
    quiet(&cx, &first, "unwatched").await?;
    quiet(&cx, &second, "unwatched").await?;
    cx.log("stopped watching: silent on both sinks");
    peer.cue("stop")?;
    let _ = peer.wait_line(&cx, "STREAM-STOPPED", Duration::from_secs(15)).await;
    leave(&cx).await?;
    Ok(())
}

// ── voice-stream-sound ──────────────────────────────────────────────────────────────────

/// A test tone that only this test plays: `pw-play` of a sine (a WAV this test writes, 4 minutes)
/// into the test's own null sink, its PipeWire node named as an app of its own
/// (`application.process.binary`, the identity the core's tap matches), killed by its pid.
/// (GStreamer's live `pipewiresink` was tried first: while it ran, new capture streams timed out.)
fn tone_player(dir: &std::path::Path, sink: &str, identity: &str, freq: u32) -> Result<Child> {
    const RATE: u32 = 16_000;
    let wav = dir.join(format!("{identity}.wav"));
    let samples = RATE * 240;
    let mut bytes = Vec::with_capacity(44 + samples as usize * 2);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + samples * 2).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(samples * 2).to_le_bytes());
    let step = std::f64::consts::TAU * freq as f64 / RATE as f64;
    for i in 0..samples {
        bytes.extend_from_slice(&((0.3 * 32767. * (step * i as f64).sin()) as i16).to_le_bytes());
    }
    std::fs::write(&wav, bytes)?;
    let props = format!("{{ application.process.binary = \"{identity}\", application.name = \"{identity}\", node.name = \"r2-{identity}-{}\" }}", std::process::id());
    Command::new("pw-play")
        .args(["--target", sink, "-P", &props])
        .arg(&wav)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting a test tone (pw-play)")
}

/// The module ids of the core's tap sinks (`decibell_capture`) now.
fn capture_modules() -> Vec<u32> {
    let Ok(out) = Command::new("pactl").args(["list", "short", "modules"]).output() else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains("module-null-sink") && l.contains("sink_name=decibell_capture"))
        .filter_map(|l| l.split_whitespace().next()?.parse().ok())
        .collect()
}

async fn parent_stream_sound(cx: TestCx) -> Result<()> {
    if !cfg!(target_os = "linux") {
        cx.log("SKIP: stream sound by app is the PipeWire tap's here (Windows: the owner's checks)");
        return Ok(());
    }
    if !golive_ready(&cx).await? {
        return Ok(());
    }
    let tones = match test_audio::NullSink::load("-tones") {
        Ok(sink) => sink,
        Err(e) => {
            cx.log(format_args!("SKIP: no null sink for the tones ({e:#})"));
            return Ok(());
        }
    };
    let control = Profile::new("stream-sound-tones")?;
    let before = capture_modules();
    // The tones are this process's (never the app's: the tap leaves the app's own process tree out).
    let sink = tones.name().to_string();
    let mut alpha = Some(tone_player(&control.0, &sink, TONE_A, 440)?);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let keeper = {
        let (dir, sink, stop) = (control.0.clone(), sink.clone(), stop.clone());
        std::thread::Builder::new().name("stream-sound-tones".into()).spawn(move || {
            let mut beta: Option<Child> = None;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if beta.is_none() && dir.join("start-b").exists() {
                    beta = tone_player(&dir, &sink, TONE_B, 1000).ok();
                }
                if let Some(mut a) = alpha.take_if(|_| dir.join("stop-a").exists()) {
                    let _ = a.kill();
                    let _ = a.wait();
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            for mut child in [alpha, beta].into_iter().flatten() {
                let _ = child.kill();
                let _ = child.wait();
            }
        })?
    };
    let extra = vec![(TONES_ENV.to_string(), control.0.display().to_string())];
    let result = parent_golive_env(cx.clone(), "voice-stream-sound", extra).await;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = keeper.join();
    drop(tones);
    // The app removes its tap's sink when the stream ends; one left by an app that didn't get
    // that far (and that wasn't there before) is removed here.
    for module in capture_modules().into_iter().filter(|m| !before.contains(m)) {
        let _ = Command::new("pactl").args(["unload-module", &module.to_string()]).status();
        cx.log(format_args!("cleanup: the tap's sink (module {module}) the app left was removed"));
    }
    cx.log("tones stopped, their sink unloaded");
    result
}

/// Which apps the tap links into its capture sink now, by identity, and whether a node of this
/// process is among them (read from the PipeWire graph, as the core's reconcile does).
#[cfg(target_os = "linux")]
fn tapped() -> Result<(std::collections::BTreeSet<String>, bool)> {
    use decibell_core::media::capture_audio_pipewire::{capture_sink_node_id, parse_app_nodes, parse_tap_links};
    let out = Command::new("pw-dump").output().context("pw-dump")?;
    let dump: serde_json::Value = serde_json::from_slice(&out.stdout).context("pw-dump's output")?;
    let Some(sink) = capture_sink_node_id(&dump) else { return Ok(Default::default()) };
    let nodes = parse_app_nodes(&dump);
    let me = std::process::id();
    let mut apps = std::collections::BTreeSet::new();
    let mut ours = false;
    for link in parse_tap_links(&dump, sink as u32) {
        if let Some(node) = nodes.iter().find(|n| n.node_id == link.out_node_id) {
            ours |= node.pid == Some(me);
            apps.insert(node.identity.clone());
        }
    }
    Ok((apps, ours))
}

#[cfg(not(target_os = "linux"))]
fn tapped() -> Result<(std::collections::BTreeSet<String>, bool)> {
    bail!("the PipeWire tap is Linux's")
}

/// The tap links exactly these of our two tones. Nothing else of the desktop: under `--check` the
/// app's tap takes only this test's processes (`set_stream_tap_scope`), and the parent's guard fails
/// the test on a link from anywhere else.
async fn wait_tapped(cx: &TestCx, what: &str, alpha: bool, beta: bool) -> Result<Duration> {
    let started = Instant::now();
    loop {
        let (apps, ours) = tapped()?;
        ensure!(!ours, "{what}: the tap links a node of Decibell's own process");
        if apps.contains(TONE_A) == alpha && apps.contains(TONE_B) == beta {
            return Ok(started.elapsed());
        }
        ensure!(started.elapsed() < Duration::from_secs(6), "{what}: the tap links {apps:?}, wanted {TONE_A} {alpha}, {TONE_B} {beta}");
        cx.sleep(Duration::from_millis(200)).await;
    }
}

/// Brings `key` into view inside `container` (a scroll box's visible bounds, or a card whose
/// content scrolls; absent: taken as in view) by wheel notches over it, then clicks it.
async fn click_in(cx: &TestCx, key: &str, container: &str) -> Result<()> {
    settle_drawn(cx).await?;
    let mut target = wait_probe(cx, key).await?;
    let mut notches = 0;
    while let Some(within) = probes::bounds(container) {
        if target.top() >= within.top() && target.bottom() <= within.bottom() {
            break;
        }
        ensure!(notches < 40, "{key} at {target:?} never scrolled into {container} at {within:?}");
        let dy = if target.bottom() > within.bottom() { gpui::px(-32.) } else { gpui::px(32.) };
        let at = within.center();
        cx.update(move |window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                    position: at,
                    delta: gpui::ScrollDelta::Pixels(point(gpui::px(0.), dy)),
                    modifiers: gpui::Modifiers::default(),
                    touch_phase: gpui::TouchPhase::Moved,
                    source: Default::default(),
                }),
                cx,
            )
        })?;
        settle_drawn(cx).await?;
        target = probes::bounds(key).context("the probe vanished")?;
        notches += 1;
    }
    cx.click(target.center())?;
    park_pointer(cx)
}

fn audio_settings(cx: &mut App) -> (StreamAudioMode, Vec<String>) {
    let s = StreamSettings::of(model(cx).settings.read(cx).get());
    (s.audio_mode, s.audio_apps)
}

async fn check_stream_sound(cx: TestCx) -> Result<()> {
    let control = PathBuf::from(std::env::var(TONES_ENV).context("no tone control directory")?);
    // Any tap sink of another client already here (none, normally) is not ours to wait for.
    let modules_before = capture_modules();
    ready(&cx).await?;
    join(&cx, LOUNGE).await?;
    software_caps_loaded(&cx).await?;
    let start = cx.update(|_, cx| StreamSettings::of(model(cx).settings.read(cx).get()))?;
    stream_for_test_pattern(false, &cx)?;
    open_go_live(&cx).await?;
    // Share sound: the app picker shows, in All apps.
    click_in(&cx, "go-live-sound", "go-live-options").await?;
    wait_for(&cx, Duration::from_secs(3), "Share sound on", |cx| StreamSettings::of(model(cx).settings.read(cx).get()).share_audio).await?;
    wait_probe(&cx, "stream-audio-mode:1").await?;
    // Only these: the apps with sound as rows (the first tone already plays), no tick yet.
    click_in(&cx, "stream-audio-mode:1", "go-live-options").await?;
    wait_for(&cx, Duration::from_secs(3), "Only these", |cx| audio_settings(cx).0 == StreamAudioMode::Selected).await?;
    wait_probe(&cx, &format!("stream-audio-app:{TONE_A}")).await?;
    let hint = probes::text_of("stream-audio-hint").map(|t| t.to_string()).unwrap_or_default();
    ensure!(hint.starts_with("Tick the apps viewers should hear"), "Only these with nothing ticked says {hint:?}");
    let listed: Vec<String> = cx.update(|_, cx| model(cx).live.voice.stream_audio_apps.read(cx).apps.iter().map(|a| a.id.to_string()).collect())?;
    ensure!(!listed.iter().any(|id| id == "decibell"), "the list offers Decibell itself: {listed:?}");
    cx.log(format_args!("Only these: {TONE_A} listed ({} apps with sound), Decibell not; the hint reads {hint:?}", listed.len()));
    // The second tone starts while the dialog shows: the list's refresh finds it.
    std::fs::write(control.join("start-b"), b"")?;
    let t = Instant::now();
    wait_probe(&cx, &format!("stream-audio-app:{TONE_B}")).await?;
    cx.log(format_args!("{TONE_B} started with the dialog open: listed {} ms later (the 2 s refresh)", t.elapsed().as_millis()));
    ensure!(t.elapsed() < crate::go_live::APPS_POLL + Duration::from_millis(2500), "the list took {:?} to show a new app", t.elapsed());
    click_in(&cx, &format!("stream-audio-app:{TONE_A}"), "stream-audio-apps").await?;
    wait_for(&cx, Duration::from_secs(3), "the tick saved", |cx| audio_settings(cx).1 == [TONE_A]).await?;

    // Live with only the first tone: the tap links it alone; its capture sink hears it.
    settle_drawn(&cx).await?;
    go_live_now(&cx).await?;
    let has_audio = cx.update(|_, cx| model(cx).live.voice.own_stream.read(cx).live().is_some_and(|l| l.has_audio))?;
    ensure!(has_audio, "our stream isn't announced with sound");
    let t = wait_tapped(&cx, "live, Only these: alpha", true, false).await?;
    let (floor, _) = monitor_level(&cx, "decibell_capture", 1.).await?;
    ensure!(floor > 0.05, "the tap's capture sink doesn't hear the ticked tone (level {floor:.4})");
    cx.log(format_args!("live in Only these ({TONE_A}): the tap links {TONE_A} alone ({} ms), its capture hears it at {floor:.3}", t.as_millis()));

    // Changed while live, in the dock's stream-sound popover.
    click_probe(&cx, "dock-stream-audio").await?;
    wait_probe(&cx, "stream-audio").await?;
    click_in(&cx, &format!("stream-audio-app:{TONE_B}"), "stream-audio-apps").await?;
    let t = wait_tapped(&cx, "both ticked", true, true).await?;
    cx.log(format_args!("the popover: {TONE_B} ticked while live, linked {} ms later", t.as_millis()));
    click_in(&cx, "stream-audio-mode:2", "stream-audio").await?;
    let t = wait_tapped(&cx, "All except both", false, false).await?;
    cx.log(format_args!("All except (both ticked): neither tone is linked ({} ms)", t.as_millis()));
    click_in(&cx, &format!("stream-audio-app:{TONE_B}"), "stream-audio-apps").await?;
    let t = wait_tapped(&cx, "All except alpha", false, true).await?;
    cx.log(format_args!("All except {TONE_A}: {TONE_B} linked, {TONE_A} not ({} ms)", t.as_millis()));
    click_in(&cx, "stream-audio-mode:0", "stream-audio").await?;
    let t = wait_tapped(&cx, "All apps", true, true).await?;
    cx.log(format_args!("All apps: both tones linked, nothing of Decibell's ({} ms)", t.as_millis()));
    click_in(&cx, "stream-audio-mode:1", "stream-audio").await?;
    let t = wait_tapped(&cx, "Only these again", true, false).await?;
    let (mode, apps) = cx.update(|_, cx| audio_settings(cx))?;
    ensure!(mode == StreamAudioMode::Selected && apps == [TONE_A], "the popover's changes saved {mode:?} {apps:?}");
    cx.log(format_args!("Only these again: {TONE_A} alone ({} ms); saved {mode:?} {apps:?}", t.as_millis()));
    // The ticked tone stops: it stays, as not running.
    std::fs::write(control.join("stop-a"), b"")?;
    let t = Instant::now();
    wait_probe(&cx, &format!("stream-audio-gone:{TONE_A}")).await?;
    cx.log(format_args!("{TONE_A} stopped: listed as not running {} ms later, still ticked", t.elapsed().as_millis()));
    cx.update(|_, cx| crate::state::VoiceUi::global(cx).update(cx, |u, cx| u.close_popover(cx)))?;
    cx.sleep(Duration::from_millis(300)).await;
    stop_sharing(&cx).await?;
    wait_for(&cx, Duration::from_secs(5), "the tap's sink removed", move |_| capture_modules() == modules_before).await?;
    cx.log("stopped: the tap's capture sink is gone");
    leave(&cx).await?;
    cx.update(move |_, cx| actions::voice::update_stream_settings(|s| *s = start.clone(), cx))?;
    Ok(())
}
