//! Central's link cut and back while the app is in a voice channel, watching a stream (audit 2,
//! A-20; PARITY 1.3, 4.3, 7.1). The app (`perf3`) reaches central through a loopback proxy of the
//! parent's (`decibell_harness::proxy`); the stack itself, its central and its communities, are
//! never stopped or restarted. A headless `perf4` reaches central directly and streams a recording
//! with a 440 Hz tone into Lounge.
//!
//! - `voice-central-resume`: in Lounge, watching perf4's stream with its sound (on the parent's
//!   null sink); the proxy cuts central's link ("Connection lost. Reconnecting..."), then lets it
//!   back, twice in a row: the app signs in again by its resume token. After each: still in Lounge
//!   (our session and the server's roster), the same community session (no new community
//!   sign-in), the stream's pictures still arriving and presented, its sound (MLS-sealed audio
//!   through the same relay) still playing on the sink, no join / leave / stream sound, no toast.
//!   Before the fix (audit 2, A-20) the first resume failed it: out of Lounge on the server, a new
//!   community session, the stream and its sound gone, nothing said.
//! - `voice-central-resume-stream`: we stream (the software encoder on the fake portal's test
//!   pattern) and perf4 counts the frames it gets (`stream-watch`); central cut and back twice:
//!   still live on the same community session, perf4 keeps getting frames.
//! - `call-central-resume`: in a DM call with perf4 (P2P over loopback, on the parent's null sink),
//!   central's link cut and back: the call stays connected through the cut and the resume, and
//!   perf4's hang-up afterwards reaches the app through central (its call registry moved the call
//!   to the app's new connection): "Call ended".

use std::sync::Arc;

use decibell_harness::proxy::{self, Proxy};
use decibell_model::stores::connections::CentralStatus;

use super::*;

/// The directory through which the check asks the parent to cut and restore its proxy.
const CONTROL_ENV: &str = "DECIBELL_TEST_PROXY_CONTROL";

pub(super) fn tests() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: "voice-central-resume",
            about: about("voice-central-resume"),
            run: |cx| Box::pin(parent_central_resume(cx, "voice-central-resume")),
        },
        SelfTest {
            name: "call-central-resume",
            about: about("call-central-resume"),
            run: |cx| Box::pin(parent_central_resume(cx, "call-central-resume")),
        },
        SelfTest {
            name: "voice-central-resume-stream",
            about: about("voice-central-resume-stream"),
            run: |cx| Box::pin(parent_central_resume_golive(cx)),
        },
    ]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: "voice-central-resume",
            about: "(in the app) central's link cut and back while in voice, watching a stream",
            run: |cx| Box::pin(check_central_resume(cx)),
        },
        SelfTest {
            name: "call-central-resume",
            about: "(in the app) central's link cut and back during a DM call",
            run: |cx| Box::pin(check_call_central_resume(cx)),
        },
        SelfTest {
            name: "voice-central-resume-stream",
            about: "(in the app) central's link cut and back while we stream",
            run: |cx| Box::pin(check_central_resume_stream(cx)),
        },
    ]
}

/// [`parent_central_resume`] with the Go Live rig (a private bus, the fake ScreenCast portal, the
/// test pattern), as `voice-log-out-stream` streams.
async fn parent_central_resume_golive(cx: TestCx) -> Result<()> {
    let have = |program: &str, args: &[&str]| {
        Command::new(program).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    };
    for (program, args, what) in [
        ("python3", &["-I", "-c", "import dbus, gi"][..], "python3 with dbus-python and PyGObject"),
        ("gst-inspect-1.0", &["pipewiresink"][..], "GStreamer's pipewiresink"),
        ("pw-cli", &["--version"][..], "pw-cli"),
        ("dbus-daemon", &["--version"][..], "dbus-daemon"),
    ] {
        if !have(program, args) {
            cx.log(format_args!("SKIP: {what} is missing (the fake portal and the test source need it)"));
            return Ok(());
        }
    }
    let Some(stack) = stack()? else {
        cx.log("SKIP: the local stack is down (tools/dev/local-stack.sh up)");
        return Ok(());
    };
    let rig = GoLiveRig::start()?;
    cx.log(format_args!("rig: a private bus, the test pattern as PipeWire node {}, the fake portal", rig.node));
    let proxy = Arc::new(Proxy::start(&stack.central)?);
    let control = Profile::new("voice-central-resume-stream-control")?;
    let listener = proxy.listen_for_cuts(&control.0)?;
    cx.log(format_args!("the app reaches central through the test's proxy {} (the stack's central {} is never touched)", proxy.addr, stack.central));
    let mut env = rig.env();
    env.extend([
        ("DECIBELL_CENTRAL".to_string(), proxy.addr.clone()),
        (PEER_CENTRAL_ENV.to_string(), stack.central.clone()),
        (CONTROL_ENV.to_string(), control.0.display().to_string()),
    ]);
    let result = parent_env(cx.clone(), "voice-central-resume-stream", ACCOUNT, env).await;
    drop(listener);
    for line in rig.portal_log().lines() {
        cx.log(format_args!("│ {line}"));
    }
    drop(rig);
    cx.log(format_args!("rig stopped; {} connection(s) went through the proxy", proxy.accepted()));
    result
}

async fn parent_central_resume(cx: TestCx, name: &'static str) -> Result<()> {
    if Command::new("parec").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_err() {
        cx.log("SKIP: parec is missing (the level reads need it)");
        return Ok(());
    }
    let Some(stack) = stack()? else {
        cx.log("SKIP: the local stack is down (tools/dev/local-stack.sh up)");
        return Ok(());
    };
    let proxy = Arc::new(Proxy::start(&stack.central)?);
    let control = Profile::new(&format!("{name}-control"))?;
    let listener = proxy.listen_for_cuts(&control.0)?;
    cx.log(format_args!("the app reaches central through the test's proxy {} (the stack's central {} is never touched)", proxy.addr, stack.central));
    let extra = vec![
        ("DECIBELL_CENTRAL".to_string(), proxy.addr.clone()),
        (PEER_CENTRAL_ENV.to_string(), stack.central.clone()),
        (CONTROL_ENV.to_string(), control.0.display().to_string()),
    ];
    let result = parent_env(cx.clone(), name, ACCOUNT, extra).await;
    drop(listener);
    cx.log(format_args!("{} connection(s) went through the proxy", proxy.accepted()));
    result
}

/// Toasts shown from now on (titles), whatever their lifetime.
struct ToastLog {
    seen: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    _sub: gpui::Subscription,
}

impl ToastLog {
    fn start(cx: &TestCx) -> Result<ToastLog> {
        cx.update(|_, cx| {
            let toasts = model(cx).toasts.clone();
            let mut last = toasts.read(cx).toasts().iter().map(|t| t.id).max().unwrap_or(0);
            let seen: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
            let log = seen.clone();
            let sub = cx.observe(&toasts, move |toasts, cx| {
                for t in toasts.read(cx).toasts().iter().filter(|t| t.id > last) {
                    log.borrow_mut().push(format!("{}: {}", t.title, t.body.as_deref().unwrap_or("")));
                }
                last = toasts.read(cx).toasts().iter().map(|t| t.id).max().unwrap_or(last).max(last);
            });
            ToastLog { seen, _sub: sub }
        })
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.seen.borrow_mut())
    }
}

/// The parent answered a request to its proxy.
async fn ask_parent(cx: &TestCx, control: &std::path::Path, what: &str) -> Result<()> {
    let answer = proxy::request(control, what)?;
    wait_for(cx, Duration::from_secs(10), &format!("the parent's proxy to {what}"), move |_| answer.exists()).await?;
    Ok(())
}

async fn check_central_resume(cx: TestCx) -> Result<()> {
    let Some(sink) = test_sink() else {
        cx.log("SKIP: no test sink (no pactl)");
        return Ok(());
    };
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    let control = PathBuf::from(std::env::var(CONTROL_ENV).context("the parent's proxy control directory")?);
    ready(&cx).await?;
    // Muted, not deafened: the stream's sound plays on the test sink.
    cx.update(|_, cx| actions::voice::set_deafen(false, cx))?;
    join(&cx, LOUNGE).await?;
    let me = me(&cx)?;
    let peer_uid = account_uid(PEER)?;
    let path = file.display().to_string();
    let peer = Peer::start(&steps(&[
        "voice-join", "Lounge", "wait", "mls", "ready", "stream-file-tone", &path, "440", "print", "streaming",
        "wait-file", "@cue:stop", "stream-stop", "voice-leave", "logout",
    ]))?;
    peer.wait_line(&cx, "MARK streaming", Duration::from_secs(60)).await?;
    click_probe(&cx, &format!("stream-tile:{peer_uid}")).await?;
    wait_for(&cx, Duration::from_secs(15), "the first picture", move |cx| {
        crate::video_events::StreamStates::global(cx).read(cx).get(peer_uid).picture.is_some()
    })
    .await?;
    cx.sleep(Duration::from_millis(1200)).await;
    let level = streams_flows::heard(&cx, &sink, "watching, before the cut", 0.05).await?;
    cx.log(format_args!("in Lounge, watching perf4's stream; its tone plays on {sink} (level {level:.3})"));

    // Twice in a row (a second resume finds the communities as the first left them).
    for round in 1..=2 {
        resume_in_voice(&cx, &control, &sink, me, peer_uid, round).await?;
    }
    cx.log("two resumes in a row left voice, the community session, the watched stream and its sound as they were");

    peer.cue("stop")?;
    let _ = peer.wait_line(&cx, "STREAM-STOPPED", Duration::from_secs(15)).await;
    leave(&cx).await?;
    Ok(())
}

/// One cut and resume of central's link while in Lounge watching perf4's stream with its sound:
/// afterwards still in Lounge on the same community session, the stream and its sound coming, no
/// join / leave / stream sound, no toast.
async fn resume_in_voice(cx: &TestCx, control: &std::path::Path, sink: &str, me: Uid, peer_uid: Uid, round: u32) -> Result<()> {
    // What a new community sign-in or a drop out of voice would change.
    let community_epoch = cx.update(|_, cx| model(cx).chat.channels.read(cx).resync_epoch(daily_gaming()))?;
    let lounge = |cx: &App| {
        let key = (daily_gaming(), decibell_model::ChannelId::from(LOUNGE));
        let mut uids: Vec<Uid> = model(cx).live.voice.rosters.read(cx).roster(&key).to_vec();
        uids.sort_unstable();
        uids
    };
    let roster_before = cx.update(move |_, cx| lounge(cx))?;
    // Everyone seen in Lounge meanwhile: the stack is shared, and someone else's join or leave
    // plays its sound too.
    let seen: std::rc::Rc<std::cell::RefCell<std::collections::BTreeSet<Uid>>> = Default::default();
    let _seen_sub = cx.update({
        let seen = seen.clone();
        move |_, cx| {
            let rosters = model(cx).live.voice.rosters.clone();
            cx.observe(&rosters, move |_, cx| seen.borrow_mut().extend(lounge(cx)))
        }
    })?;
    let cues = CueLog::start(cx)?;
    let toasts = ToastLog::start(cx)?;
    let t = cut_and_resume(cx, control, Duration::from_secs(2), async |_| Ok(())).await?;
    cx.log(format_args!("resume {round}: signed in again {} ms after the restore", t.as_millis()));
    // An auto-rejoin started by that sign-in (a community reconnected) has played out by now.
    cx.sleep(Duration::from_secs(5)).await;

    // What is true now, all of it logged before any verdict.
    let (session_in_lounge, on_roster, e2ee_phase, connected) = cx.update(move |_, cx| {
        let on_roster = in_channel(cx, LOUNGE, me);
        let m = model(cx);
        let s = m.live.voice.session.read(cx);
        (
            s.is_connected_to(daily_gaming(), LOUNGE),
            on_roster,
            s.e2ee.as_ref().map(|e| e.phase),
            m.connections.read(cx).is_connected(daily_gaming()),
        )
    })?;
    let community_epoch_now = cx.update(|_, cx| model(cx).chat.channels.read(cx).resync_epoch(daily_gaming()))?;
    let hub = cx.update(|_, cx| decibell_video::VideoHub::global(cx))?;
    let stream = hub.stream(&peer_uid.to_string());
    let a = stream.stats();
    cx.sleep(Duration::from_secs(2)).await;
    let b = stream.stats();
    let (received, presented) = (b.received.saturating_sub(a.received), b.presented.saturating_sub(a.presented));
    let watching = cx.update(move |_, cx| model(cx).live.voice.watching.read(cx).is_watching(peer_uid))?;
    let (floor, peak) = streams_flows::monitor_level(cx, sink, 1.).await?;
    let heard_cues = join_leave_cues(&cues);
    let shown = toasts.take();
    let roster_after = cx.update(move |_, cx| lounge(cx))?;
    let strangers: Vec<Uid> = seen.borrow().iter().copied().filter(|u| *u != me && *u != peer_uid).collect();
    cx.log(format_args!("Lounge's roster before the cut {roster_before:?}, after the resume {roster_after:?}; others seen there meanwhile {strangers:?}"));
    ensure!(roster_after.contains(&me) && roster_after.contains(&peer_uid), "Lounge's roster lost us or perf4: {roster_after:?}");
    // Another user of the shared stack coming or going plays its sound: only ours and perf4's count.
    let heard_cues: Vec<Cue> = if strangers.is_empty() {
        heard_cues
    } else {
        heard_cues.into_iter().filter(|c| matches!(c, Cue::Play(Sound::Connect | Sound::Disconnect | Sound::StreamStart | Sound::StreamStop))).collect()
    };
    cx.log(format_args!(
        "after resume {round}: our session in Lounge {session_in_lounge}, us on Lounge's roster {on_roster}, MLS {e2ee_phase:?}; \
         Daily Gaming connected {connected}, its sign-ins {community_epoch} → {community_epoch_now}; watching {watching}, \
         the stream's last 2 s: {received} frames received, {presented} presented; the tone on {sink}: windows' smallest peak \
         {floor:.3}, loudest {peak:.3}; join / leave / stream sounds {heard_cues:?}; toasts {shown:?}"
    ));

    ensure!(session_in_lounge && on_roster, "resume {round} took us out of Lounge (our session there {session_in_lounge}, on the server's roster {on_roster})");
    ensure!(
        community_epoch_now == community_epoch,
        "central's sign-in signed Daily Gaming in again ({community_epoch} → {community_epoch_now}): a new community session"
    );
    ensure!(connected, "Daily Gaming isn't connected after resume {round}");
    ensure!(e2ee_phase == Some(VoiceE2eePhase::Ready), "the voice channel's encryption is {e2ee_phase:?}, not Ready");
    ensure!(watching && received > 0 && presented > 0, "the watched stream stopped (watching {watching}, {received} received / {presented} presented in 2 s)");
    ensure!(floor > 0.05, "the stream's sound stopped on {sink} (windows' smallest peak {floor:.3}, loudest {peak:.3})");
    ensure!(heard_cues.is_empty(), "resume {round} played {heard_cues:?}");
    ensure!(shown.is_empty(), "resume {round} showed toasts: {shown:?}");
    Ok(())
}

/// The join / leave / stream sounds among what played.
fn join_leave_cues(cues: &CueLog) -> Vec<Cue> {
    cues.take()
        .into_iter()
        .filter(|c| {
            matches!(
                c,
                Cue::Play(Sound::Connect | Sound::Disconnect | Sound::UserJoin | Sound::UserLeave | Sound::StreamStart | Sound::StreamStop)
            )
        })
        .collect()
}

/// Cut central's link through the parent's proxy and wait for the banner; `hold` later, restore
/// it and wait for the resume's sign-in. Returns how long the sign-in took after the restore.
async fn cut_and_resume(cx: &TestCx, control: &std::path::Path, hold: Duration, during: impl AsyncFnOnce(&TestCx) -> Result<()>) -> Result<Duration> {
    let dm_epoch = cx.update(|_, cx| model(cx).dm.list.read(cx).resync_epoch())?;
    ask_parent(cx, control, "cut").await?;
    wait_for(cx, Duration::from_secs(60), "the \"Reconnecting\" banner", |cx| {
        model(cx).connections.read(cx).central == CentralStatus::Reconnecting
    })
    .await?;
    cx.log("central's link cut by the proxy: the banner shows");
    cx.sleep(hold).await;
    during(cx).await?;
    ask_parent(cx, control, "restore").await?;
    wait_for(cx, Duration::from_secs(90), "the resume's sign-in", move |cx| {
        model(cx).connections.read(cx).central == CentralStatus::Connected && model(cx).dm.list.read(cx).resync_epoch() > dm_epoch
    })
    .await
}

async fn check_call_central_resume(cx: TestCx) -> Result<()> {
    if !calls_flows::connects(&cx) {
        return Ok(());
    }
    let control = PathBuf::from(std::env::var(CONTROL_ENV).context("the parent's proxy control directory")?);
    ready(&cx).await?;
    let perf4 = account_uid(PEER)?;
    let peer = Peer::start(&calls_flows::on_sink(steps(&[
        "print", "ready-for-call", "wait", "call", "incoming", "answer", "wait", "call", "active", "print", "connected",
        "wait-file", "@cue:hangup", "hangup", "wait", "call", "idle", "print", "ended", "logout",
    ])))?;
    peer.wait_line(&cx, "MARK ready-for-call", Duration::from_secs(60)).await?;
    calls_flows::conversation_with(&cx, perf4, PEER).await?;
    click_probe(&cx, "dm-call").await?;
    wait_for(&cx, Duration::from_secs(30), "the call to connect", |cx| calls_flows::call_status(cx) == CallStatus::Active).await?;
    peer.wait_line(&cx, "MARK connected", Duration::from_secs(10)).await?;
    let call_id = cx.update(|_, cx| model(cx).live.calls.read(cx).call_id.clone())?;
    cx.log(format_args!("in a call with perf4 (P2P over loopback), call {call_id:?}"));
    let toasts = ToastLog::start(&cx)?;
    let t = cut_and_resume(&cx, &control, Duration::from_secs(3), async |cx| {
        let status = cx.update(|_, cx| calls_flows::call_status(cx))?;
        ensure!(status == CallStatus::Active, "the call ended while central was cut off ({status:?})");
        cx.log("3 s without central: the call is still connected");
        Ok(())
    })
    .await?;
    cx.log(format_args!("central back: signed in again {} ms after the restore", t.as_millis()));
    cx.sleep(Duration::from_secs(3)).await;
    let (status, id_now) = cx.update(|_, cx| (calls_flows::call_status(cx), model(cx).live.calls.read(cx).call_id.clone()))?;
    ensure!(status == CallStatus::Active && id_now == call_id, "after the resume the call is {status:?} (call {id_now:?})");
    cx.log("after the resume: still in the same call");
    // perf4 hangs up: central carries it to our new connection.
    peer.cue("hangup")?;
    wait_for(&cx, Duration::from_secs(15), "perf4's hang-up to end the call here", |cx| calls_flows::call_status(cx) == CallStatus::Idle).await?;
    peer.wait_line(&cx, "MARK ended", Duration::from_secs(10)).await?;
    let reason = cx.update(|_, cx| calls_flows::end_reason(cx))?;
    ensure!(reason.as_deref() == Some("Call ended"), "perf4's hang-up ended the call here as {reason:?}");
    let shown = toasts.take();
    ensure!(shown.is_empty(), "the cut showed toasts: {shown:?}");
    cx.log("perf4 hung up after the resume: \"Call ended\" here (central moved the call to our new connection); no toast");
    Ok(())
}

/// We stream (the software encoder on the fake portal's test pattern) to perf4, which counts the
/// frames it gets opened; central's link is cut and back twice: the stream stays live, the same
/// community session carries it, and perf4 keeps getting frames.
async fn check_central_resume_stream(cx: TestCx) -> Result<()> {
    use decibell_model::live::voice::VideoCodec;
    use decibell_model::live::voice::go_live::STREAM_PRESETS;
    use decibell_model::live::voice::streams::OwnStreamPhase;
    let control = PathBuf::from(std::env::var(CONTROL_ENV).context("the parent's proxy control directory")?);
    ready(&cx).await?;
    join(&cx, LOUNGE).await?;
    let me = me(&cx)?;
    let peer = Peer::start(&steps(&[
        "voice-join", "Lounge", "wait", "mls", "ready", "print", "joined", "wait", "stream", ACCOUNT, "any", "stream-watch", ACCOUNT,
        "wait", "stream-frames", "30", "print", "watching",
        "wait-file", "@cue:after-1", "stream-frames-reset", "wait", "stream-frames", "30", "print", "still-watching-1",
        "wait-file", "@cue:after-2", "stream-frames-reset", "wait", "stream-frames", "30", "print", "still-watching-2",
        "wait-file", "@cue:quit", "voice-leave", "logout",
    ]))?;
    peer.wait_line(&cx, "MARK joined", Duration::from_secs(60)).await?;
    cx.update(|_, cx| crate::codecs::ensure_caps(cx))?;
    wait_for(&cx, Duration::from_secs(30), "the encoder caps", |cx| {
        let e = crate::codecs::Encoders::global(cx);
        let e = e.read(cx);
        e.loaded && !e.caps.is_empty()
    })
    .await?;
    // Data saver (720p30, what the test pattern is), no sound, Auto.
    let saver = STREAM_PRESETS.iter().find(|p| p.id == "saver").context("no Data saver preset")?;
    cx.update(move |_, cx| {
        actions::voice::update_stream_settings(
            |s| {
                s.share_audio = false;
                s.enforced_codec = VideoCodec::Unknown;
                s.apply_preset(saver);
            },
            cx,
        )
    })?;
    click_probe(&cx, "dock-share").await?;
    wait_for(&cx, Duration::from_secs(5), "the Go Live dialog", |_| probes::flag_set("go-live-open")).await?;
    click_probe(&cx, "go-live-start").await?;
    wait_for(&cx, Duration::from_secs(30), "the stream to go live", |cx| {
        let o = model(cx).live.voice.own_stream.read(cx);
        o.is_live() || (o.phase == OwnStreamPhase::Idle && o.error.is_some())
    })
    .await?;
    let error = cx.update(|_, cx| model(cx).live.voice.own_stream.read(cx).error.clone())?;
    ensure!(cx.update(|_, cx| model(cx).live.voice.own_stream.read(cx).is_live())?, "Go Live failed: {error:?}");
    wait_for(&cx, Duration::from_secs(5), "the dialog to close once live", |_| !probes::flag_set("go-live-open")).await?;
    peer.wait_line(&cx, "MARK watching", Duration::from_secs(30)).await?;
    cx.log("streaming in Lounge: perf4 watches and gets our frames");
    for round in 1..=2u32 {
        let community_epoch = cx.update(|_, cx| model(cx).chat.channels.read(cx).resync_epoch(daily_gaming()))?;
        let cues = CueLog::start(&cx)?;
        let toasts = ToastLog::start(&cx)?;
        let t = cut_and_resume(&cx, &control, Duration::from_secs(3), async |cx| {
            ensure!(cx.update(|_, cx| model(cx).live.voice.own_stream.read(cx).is_live())?, "the stream ended while central was cut off");
            Ok(())
        })
        .await?;
        cx.sleep(Duration::from_secs(3)).await;
        let (live, in_lounge, epoch_now) = cx.update(move |_, cx| {
            let on_roster = in_channel(cx, LOUNGE, me);
            let m = model(cx);
            (
                m.live.voice.own_stream.read(cx).is_live(),
                on_roster && m.live.voice.session.read(cx).is_connected_to(daily_gaming(), LOUNGE),
                m.chat.channels.read(cx).resync_epoch(daily_gaming()),
            )
        })?;
        peer.cue(&format!("after-{round}"))?;
        let got = peer.wait_line(&cx, &format!("MARK still-watching-{round}"), Duration::from_secs(15)).await;
        let heard = join_leave_cues(&cues);
        let shown = toasts.take();
        cx.log(format_args!(
            "resume {round} ({} ms after the restore): still live {live}, in Lounge {in_lounge}, Daily Gaming's sign-ins {community_epoch} → {epoch_now}, perf4 got 30 more frames {}; sounds {heard:?}; toasts {shown:?}",
            t.as_millis(),
            got.is_ok()
        ));
        ensure!(live && in_lounge, "resume {round}: live {live}, in Lounge {in_lounge}");
        ensure!(epoch_now == community_epoch, "resume {round} signed Daily Gaming in again ({community_epoch} → {epoch_now})");
        got.context("perf4 stopped getting our stream's frames")?;
        ensure!(heard.is_empty() && shown.is_empty(), "resume {round}: sounds {heard:?}, toasts {shown:?}");
    }
    cx.log("two resumes while streaming: the stream stayed live on the same community session and perf4 kept getting its frames");
    peer.cue("quit")?;
    cx.update(|_, cx| actions::voice::stop_stream(cx))?;
    wait_for(&cx, Duration::from_secs(10), "the stream to stop", |cx| !model(cx).live.voice.own_stream.read(cx).is_live()).await?;
    leave(&cx).await?;
    Ok(())
}
