//! What keeps a voice session from sounding (audit 2: C-16, C-17), on the local stack:
//!
//! - `voice-no-speak` (PARITY 7.8, 7.14): a throwaway voice channel whose @everyone overwrite denies
//!   SPEAK (made by alice, headless; deleted by the parent whatever happens). In it the user panel's
//!   mute button is drawn blocked and its tooltip says "You can't speak in this channel", the roster
//!   has us suppressed, and the "You're muted" bubble stays hidden though the core hears us talk
//!   while muted (a tone into the null-sink microphone). The overwrite cleared while we're there:
//!   the mute button is ours again and the bubble shows.
//! - `voice-no-keys` (PARITY 7.9): perf3 on a fresh profile, its identity locked (the passphrase
//!   dialog that opens at sign-in dismissed): a click on Lounge toasts "Unlock encryption to join
//!   voice", opens the dialog and joins nothing (no session, not in the roster, no stream of ours on
//!   the sound server); the passphrase typed into the dialog unlocks, and Lounge then joins. In it a
//!   headless perf4 streams a recording whose sound is sent unsealed: watched, its picture plays and
//!   its sound is never heard; the same stream with sealed sound is. Then `voice-no-keys-setup`,
//!   erin (no keys at all): the click toasts "Set up encryption to join voice", opens the dialog in
//!   setup and joins nothing; dismissed, no keys are made.

use decibell_model::stores::permissions::perm;

use super::privacy_code_flows::tooltip_of;
use super::tones::{self, Tone, join_with_mic, mic_sink, muted_not_deafened, parent_with_mic, use_mic};
use super::*;

/// The throwaway channel's name prefix: the parent deletes every channel starting with it.
const NO_SPEAK_PREFIX: &str = "st-nospeak";
const NO_SPEAK_ENV: &str = "DECIBELL_TEST_NO_SPEAK_CHANNEL";

pub(super) fn tests() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: "voice-no-speak",
            about: "(PARITY 7.8, 7.14) a throwaway voice channel denying SPEAK to @everyone (alice's; deleted by the parent): the user panel's mute button drawn blocked, \"You can't speak in this channel\", us suppressed in the roster, and no \"You're muted\" bubble though the core hears us talk while muted; SPEAK given back while we're there: the button is ours again and the bubble shows",
            run: |cx| Box::pin(parent_no_speak(cx)),
        },
        SelfTest {
            name: "voice-fullscreen-bubble",
            about: "(PARITY 7.14, 8.4) perf4 streams a recording in a throwaway voice channel denying SPEAK to @everyone (alice's; deleted by the parent); watched in fullscreen, a tone into the null-sink microphone while muted: without SPEAK neither the bar nor the user panel draws the \"You're muted\" bubble; SPEAK given back: the bubble over the bar's mute button, a click on it unmutes once and it goes",
            run: |cx| Box::pin(parent_fs_bubble(cx)),
        },
        SelfTest {
            name: "voice-no-keys",
            about: "(PARITY 7.9) a locked identity (perf3, fresh profile): a click on Lounge toasts, opens the unlock dialog and joins nothing (no session, no roster entry, no stream of ours); unlocked in the dialog, Lounge joins; perf4's stream with unsealed sound plays its picture and never its sound, sealed it is heard; erin (no keys): the setup dialog, nothing joined, no keys made",
            run: |cx| Box::pin(parent_no_keys(cx)),
        },
    ]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-no-speak", about: "(in the app) a voice channel without SPEAK", run: |cx| Box::pin(check_no_speak(cx)) },
        SelfTest { name: "voice-fullscreen-bubble", about: "(in the app) the fullscreen bar's \"You're muted\" bubble", run: |cx| Box::pin(check_fs_bubble(cx)) },
        SelfTest { name: "voice-no-keys", about: "(in the app) no keys, no voice; plaintext ignored", run: |cx| Box::pin(check_no_keys(cx)) },
        SelfTest { name: "voice-no-keys-setup", about: "(in the app) no keys at all, no voice", run: |cx| Box::pin(check_no_keys_setup(cx)) },
    ]
}

/// One `decibell-headless` script as `account` (no encryption step) run to its end.
async fn headless_once(cx: &TestCx, account: &str, list: &[&str]) -> Result<()> {
    let mut script = steps(list);
    script.push("logout".into());
    let peer = Peer::start_plain(account, &script)?;
    peer.wait_line(cx, "DONE", Duration::from_secs(90)).await?;
    Ok(())
}

fn channel_named(cx: &App, name: &str) -> Option<String> {
    model(cx)
        .community(daily_gaming(), cx)
        .and_then(|c| c.channels.read(cx).list().iter().find(|c| *c.name == *name).map(|c| c.id.to_string()))
}

// ── voice-no-speak ──────────────────────────────────────────────────────────────────────

async fn parent_no_speak(cx: TestCx) -> Result<()> {
    if stack()?.is_none() || headless_exe().is_none() {
        // `parent_env` says which.
        return parent_with_mic(cx, "voice-no-speak", ACCOUNT, Vec::new()).await;
    }
    let channel = format!("{NO_SPEAK_PREFIX}-{}", std::process::id());
    let result = parent_with_mic(cx.clone(), "voice-no-speak", ACCOUNT, vec![(NO_SPEAK_ENV.into(), channel.clone())]).await;
    match headless_once(&cx, "alice", &["channel-delete-prefix", NO_SPEAK_PREFIX]).await {
        Ok(()) => cx.log(format_args!("cleanup: no channel named {NO_SPEAK_PREFIX}… is left in Daily Gaming")),
        Err(e) => cx.log(format_args!("cleanup of {channel} failed: {e:#}")),
    }
    result
}

async fn check_no_speak(cx: TestCx) -> Result<()> {
    let name = std::env::var(NO_SPEAK_ENV).context("no throwaway channel's name")?;
    let Some(mic) = mic_sink() else {
        cx.log("SKIP: no microphone sink (no pactl)");
        return Ok(());
    };
    ready(&cx).await?;
    use_mic(&cx, &mic)?;
    let speak = perm::SPEAK.to_string();
    let alice = Peer::start_plain(
        "alice",
        &steps(&[
            "channel-create", &name, "voice", "channel-everyone", &name, "0", &speak, "print", "denied",
            "wait-file", "@cue:allow", "channel-everyone", &name, "0", "0", "print", "allowed",
            "wait-file", "@cue:quit", "logout",
        ]),
    )?;
    alice.wait_line(&cx, "MARK denied", Duration::from_secs(60)).await?;
    let n = name.clone();
    wait_for(&cx, Duration::from_secs(15), "the throwaway channel in our list", move |cx| channel_named(cx, &n).is_some()).await?;
    let id = cx.update(|_, cx| channel_named(cx, &name))?.context("the channel went")?;
    let can_speak = {
        let id = id.clone();
        move |cx: &mut App| model(cx).channel_permission(daily_gaming(), &id, perm::SPEAK, cx)
    };
    wait_for(&cx, Duration::from_secs(10), "SPEAK denied to us there", {
        let can = can_speak.clone();
        move |cx| !can(cx)
    })
    .await?;
    cx.log(format_args!("{name} ({id}): @everyone denied SPEAK, so are we"));

    // In it (from the sidebar when it is in view there, else as its click would).
    if wait_probe(&cx, &format!("voice:{id}")).await.is_ok() {
        join_with_mic(&cx, &id, &mic).await?;
    } else {
        let channel = decibell_model::ChannelId::from(id.as_str());
        cx.update(move |_, cx| actions::voice::join_voice_channel(daily_gaming(), channel, cx).detach())?;
        let ch = id.clone();
        wait_for(&cx, Duration::from_secs(20), "the voice session with MLS ready", move |cx| {
            let s = model(cx).live.voice.session.read(cx);
            s.is_connected_to(daily_gaming(), &ch) && s.e2ee.as_ref().is_some_and(|e| e.phase == VoiceE2eePhase::Ready)
        })
        .await?;
        tones::session_on_mic(&cx, "in the voice session", &mic).await?;
        cx.log(format_args!("{id} isn't in the sidebar's view: joined as its click does"));
    }
    let me = me(&cx)?;
    // Muted (ready's), not deafened: the detector listens.
    muted_not_deafened(&cx).await?;

    // 1. Blocked: the panel's button, its tooltip, the roster.
    wait_drawn(&cx, "the mute button drawn blocked", || probes::flag_set("user-panel-speak-blocked")).await?;
    let tip = tooltip_of(&cx, "user-panel-mute").await?;
    ensure!(tip == "You can't speak in this channel", "the blocked mute button's tooltip reads {tip:?}");
    let key = (daily_gaming(), decibell_model::ChannelId::from(id.as_str()));
    let suppressed = {
        let key = key.clone();
        move |cx: &mut App| model(cx).live.voice.rosters.read(cx).channel(&key).is_some_and(|c| c.state(me).suppressed)
    };
    wait_for(&cx, Duration::from_secs(5), "us suppressed in the roster", suppressed.clone()).await?;
    cx.log(format_args!("without SPEAK: the mute button is drawn blocked, its tooltip {tip:?}; the roster has us suppressed"));

    // 2. Talking while muted: the core hears it, the panel shows no bubble.
    let tone = Tone::play(&mic, 440., 0.3, 3.)?;
    let heard = wait_for(&cx, Duration::from_secs(3), "the core to hear muted speech", |cx| model(cx).live.voice.session.read(cx).muted_speaking).await?;
    while tone.elapsed() < Duration::from_millis(2800) {
        draw_pending(&cx)?;
        ensure!(!probes::flag_set("user-panel-muted-speaking"), "the \"You're muted\" bubble is drawn without SPEAK");
        cx.sleep(Duration::from_millis(50)).await;
    }
    drop(tone);
    cx.log(format_args!("talking while muted: the core heard it after {} ms, the panel drew no bubble (no SPEAK)", heard.as_millis()));

    // 3. SPEAK given back while we're there: the button is ours, the bubble shows.
    alice.cue("allow")?;
    alice.wait_line(&cx, "MARK allowed", Duration::from_secs(20)).await?;
    wait_for(&cx, Duration::from_secs(10), "SPEAK granted", move |cx| can_speak(cx)).await?;
    wait_drawn(&cx, "the mute button no longer blocked", || !probes::flag_set("user-panel-speak-blocked")).await?;
    let tip = tooltip_of(&cx, "user-panel-mute").await?;
    ensure!(tip == "Unmute", "with SPEAK back the mute button's tooltip reads {tip:?}");
    wait_for(&cx, Duration::from_secs(10), "us no longer suppressed in the roster", move |cx| !suppressed(cx)).await?;
    // The detector's quiet time (it showed for the core above): unmuted and muted again clears it.
    cx.update(|_, cx| actions::voice::set_mute(false, cx))?;
    wait_for(&cx, Duration::from_secs(5), "unmuted", |cx| !model(cx).live.voice.session.read(cx).muted).await?;
    cx.sleep(Duration::from_millis(300)).await;
    cx.update(|_, cx| actions::voice::set_mute(true, cx))?;
    wait_for(&cx, Duration::from_secs(5), "muted", |cx| model(cx).live.voice.session.read(cx).muted).await?;
    let tone = Tone::play(&mic, 440., 0.3, 3.)?;
    wait_for(&cx, Duration::from_secs(3), "the core to hear muted speech again", |cx| model(cx).live.voice.session.read(cx).muted_speaking).await?;
    wait_drawn(&cx, "the bubble with SPEAK", || probes::flag_set("user-panel-muted-speaking")).await?;
    drop(tone);
    cx.log(format_args!("SPEAK given back: the mute button's tooltip {tip:?}, not suppressed, and talking while muted draws the bubble"));
    leave(&cx).await?;
    alice.cue("quit")?;
    Ok(())
}

// ── voice-fullscreen-bubble ─────────────────────────────────────────────────────────────

async fn parent_fs_bubble(cx: TestCx) -> Result<()> {
    if stack()?.is_none() || headless_exe().is_none() {
        // `parent_env` says which.
        return parent_with_mic(cx, "voice-fullscreen-bubble", ACCOUNT, Vec::new()).await;
    }
    let channel = format!("{NO_SPEAK_PREFIX}-fs-{}", std::process::id());
    let result = parent_with_mic(cx.clone(), "voice-fullscreen-bubble", ACCOUNT, vec![(NO_SPEAK_ENV.into(), channel.clone())]).await;
    match headless_once(&cx, "alice", &["channel-delete-prefix", NO_SPEAK_PREFIX]).await {
        Ok(()) => cx.log(format_args!("cleanup: no channel named {NO_SPEAK_PREFIX}… is left in Daily Gaming")),
        Err(e) => cx.log(format_args!("cleanup of {channel} failed: {e:#}")),
    }
    result
}

/// The fullscreen bar drew its bubble in the frame just drawn (its probe forgotten first).
async fn fs_bubble_drawn(cx: &TestCx, what: &str) -> Result<gpui::Bounds<gpui::Pixels>> {
    probes::forget("fs-muted-speaking");
    super::stream_menu::overlays_up(cx, "focus-video", "focus-overlay").await?;
    wait_for(cx, Duration::from_secs(2), what, |_| probes::bounds("fs-muted-speaking").is_some()).await?;
    probes::bounds("fs-muted-speaking").context("the bubble went")
}

async fn check_fs_bubble(cx: TestCx) -> Result<()> {
    let name = std::env::var(NO_SPEAK_ENV).context("no throwaway channel's name")?;
    let Some(mic) = mic_sink() else {
        cx.log("SKIP: no microphone sink (no pactl)");
        return Ok(());
    };
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    ready(&cx).await?;
    use_mic(&cx, &mic)?;
    let speak = perm::SPEAK.to_string();
    let alice = Peer::start_plain(
        "alice",
        &steps(&[
            "channel-create", &name, "voice", "channel-everyone", &name, "0", &speak, "print", "denied",
            "wait-file", "@cue:allow", "channel-everyone", &name, "0", "0", "print", "allowed",
            "wait-file", "@cue:quit", "logout",
        ]),
    )?;
    alice.wait_line(&cx, "MARK denied", Duration::from_secs(60)).await?;
    let n = name.clone();
    wait_for(&cx, Duration::from_secs(15), "the throwaway channel in our list", move |cx| channel_named(cx, &n).is_some()).await?;
    let id = cx.update(|_, cx| channel_named(cx, &name))?.context("the channel went")?;
    let can_speak = {
        let id = id.clone();
        move |cx: &mut App| model(cx).channel_permission(daily_gaming(), &id, perm::SPEAK, cx)
    };
    wait_for(&cx, Duration::from_secs(10), "SPEAK denied to us there", {
        let can = can_speak.clone();
        move |cx| !can(cx)
    })
    .await?;
    // perf4 streams a recording there (STREAM is @everyone's; a stream's sound doesn't need SPEAK).
    let perf4 = account_uid(PEER)?;
    let path = file.display().to_string();
    let peer = Peer::start(&steps(&[
        "voice-join", &name, "wait", "mls", "ready", "stream-file-tone", &path, "440", "print", "streaming", "wait-file", "@cue:stop", "stream-stop",
        "voice-leave", "logout",
    ]))?;
    // In it ourselves by the sidebar's click (which opens the voice view), muted, not deafened: the
    // detector listens.
    join_with_mic(&cx, &id, &mic).await?;
    muted_not_deafened(&cx).await?;
    peer.wait_line(&cx, "MARK streaming", Duration::from_secs(60)).await?;
    wait_probe(&cx, &format!("stream-tile:{perf4}")).await?;
    let result = super::stream_menu::holding_focus(&cx, async |cx| {
        super::stream_menu::watch_from_tile(cx, perf4).await?;
        super::stream_menu::enter_fullscreen(cx, perf4).await?;
        cx.log(format_args!("{name}: SPEAK denied to @everyone; perf4's stream watched in fullscreen, us muted"));

        // 1. Without SPEAK (decision a4): the core hears us talk while muted, neither the bar nor
        //    the user panel draws the bubble (overlays kept up so the bar is drawn).
        let tone = Tone::play(&mic, 440., 0.3, 3.)?;
        let heard = wait_for(cx, Duration::from_secs(3), "the core to hear muted speech", |cx| model(cx).live.voice.session.read(cx).muted_speaking).await?;
        super::stream_menu::overlays_up(cx, "focus-video", "focus-overlay").await?;
        loop {
            draw_pending(cx)?;
            ensure!(
                !probes::flag_set("fs-muted-speaking-shown"),
                "the fullscreen bar's \"You're muted\" bubble is drawn without SPEAK"
            );
            ensure!(
                !probes::flag_set("user-panel-muted-speaking"),
                "the user panel's \"You're muted\" bubble is drawn without SPEAK"
            );
            if tone.elapsed() >= Duration::from_millis(2800) {
                break;
            }
            cx.sleep(Duration::from_millis(50)).await;
        }
        drop(tone);
        cx.log(format_args!(
            "without SPEAK, talking while muted (heard after {} ms): neither the fullscreen bar nor the user panel drew the bubble",
            heard.as_millis()
        ));

        // 2. SPEAK given back; the detector's quiet time cleared (unmuted and muted again).
        alice.cue("allow")?;
        alice.wait_line(cx, "MARK allowed", Duration::from_secs(20)).await?;
        wait_for(cx, Duration::from_secs(10), "SPEAK granted", move |cx| can_speak(cx)).await?;
        cx.update(|_, cx| actions::voice::set_mute(false, cx))?;
        wait_for(cx, Duration::from_secs(5), "unmuted", |cx| !model(cx).live.voice.session.read(cx).muted).await?;
        cx.sleep(Duration::from_millis(300)).await;
        cx.update(|_, cx| actions::voice::set_mute(true, cx))?;
        wait_for(cx, Duration::from_secs(5), "muted", |cx| model(cx).live.voice.session.read(cx).muted).await?;
        let changes = decibell_model::live::voice::session::VoiceSession::self_state_changes();
        let tone = Tone::play(&mic, 440., 0.3, 3.)?;
        let heard = wait_for(cx, Duration::from_secs(3), "the core to hear muted speech again", |cx| model(cx).live.voice.session.read(cx).muted_speaking).await?;
        let bubble = fs_bubble_drawn(cx, "with SPEAK: the bar's bubble").await?;
        let mute = wait_probe(cx, "fs-mute").await?;
        ensure!(
            bubble.bottom() <= mute.top() + gpui::px(1.) && (bubble.center().x - mute.center().x).abs() <= gpui::px(2.),
            "the bubble at {bubble:?} isn't over the bar's mute button at {mute:?}"
        );
        cx.log(format_args!("with SPEAK, talking while muted (heard after {} ms): the bubble over the bar's mute button ({bubble:?} over {mute:?})", heard.as_millis()));
        // 3. A click on it unmutes, once (not unmuted and muted again by the button under it).
        cx.click(bubble.center())?;
        wait_for(cx, Duration::from_secs(5), "the bubble's click to unmute", |cx| {
            let s = model(cx).live.voice.session.read(cx);
            (s.muted, s.deafened) == (false, false)
        })
        .await?;
        cx.sleep(Duration::from_millis(500)).await;
        let state = cx.update(|_, cx| {
            let s = model(cx).live.voice.session.read(cx);
            (s.muted, s.deafened, s.muted_speaking)
        })?;
        let flips = decibell_model::live::voice::session::VoiceSession::self_state_changes() - changes;
        drop(tone);
        ensure!(state == (false, false, false), "after the bubble's click: muted {}, deafened {}, the bubble's flag {}", state.0, state.1, state.2);
        ensure!(flips == 1, "the bubble's click changed the shown state {flips} times (one unmute expected)");
        probes::forget("fs-muted-speaking");
        super::stream_menu::overlays_up(cx, "focus-video", "focus-overlay").await?;
        ensure!(probes::bounds("fs-muted-speaking").is_none(), "the bubble is still drawn after the click");
        cx.log("a click on the bar's bubble unmuted (one change), and the bubble went");
        Ok(())
    })
    .await;
    peer.cue("stop")?;
    let _ = peer.wait_line(&cx, "STREAM-STOPPED", Duration::from_secs(15)).await;
    leave(&cx).await?;
    alice.cue("quit")?;
    result
}

// ── voice-no-keys ───────────────────────────────────────────────────────────────────────

async fn parent_no_keys(cx: TestCx) -> Result<()> {
    parent_env(cx.clone(), "voice-no-keys", ACCOUNT, Vec::new()).await?;
    // An account without keys, which this test must never give any.
    parent_env(cx, "voice-no-keys-setup", "erin", Vec::new()).await
}

/// Signed in and Daily Gaming open, the identity left as it is (no unlock, no setup); the devices
/// are the parent's sink, muted and deafened. The passphrase dialog the sign-in opens for a locked
/// identity is dismissed (Escape), as a person not unlocking now would.
async fn ready_without_keys(cx: &TestCx, want: E2eeStatus) -> Result<()> {
    wait_for(cx, Duration::from_secs(30), "the sign-in", |cx| model(cx).auth.read(cx).is_authenticated).await?;
    wait_for(cx, Duration::from_secs(30), "Daily Gaming to connect", |cx| model(cx).connections.read(cx).is_connected(daily_gaming())).await?;
    wait_for(cx, Duration::from_secs(30), "the identity's status", |cx| model(cx).live.e2ee.read(cx).status != E2eeStatus::Unavailable).await?;
    let status = cx.update(|_, cx| model(cx).live.e2ee.read(cx).status)?;
    ensure!(status == want, "the identity is {status:?} here, the test needs {want:?}");
    if let Some(sink) = test_sink() {
        cx.update(move |_, cx| {
            actions::voice::set_input_device(Some(format!("{sink}.monitor")), cx);
            actions::voice::set_output_device(Some(sink), cx);
        })?;
    }
    cx.update(|_, cx| actions::voice::set_aec_enabled(false, cx))?;
    super::mute_then_deafen(cx).await?;
    if want == E2eeStatus::Locked {
        wait_for(cx, Duration::from_secs(10), "the sign-in's unlock dialog", |cx| model(cx).live.e2ee.read(cx).passphrase.is_some()).await?;
        cx.sleep(Duration::from_millis(400)).await;
        draw_pending(cx)?;
        cx.keystroke("escape")?;
        wait_for(cx, Duration::from_secs(5), "Escape to dismiss the dialog", |cx| model(cx).live.e2ee.read(cx).passphrase.is_none()).await?;
        cx.log("the unlock dialog the sign-in opened: dismissed by Escape");
    }
    cx.sleep(Duration::from_millis(400)).await;
    let opened = |cx: &mut App| {
        let m = model(cx);
        m.nav.read(cx).active_server == Some(daily_gaming()) && m.community(daily_gaming(), cx).is_some_and(|c| !c.channels.read(cx).list().is_empty())
    };
    let started = Instant::now();
    loop {
        click_probe(cx, "server-tile:1").await?;
        if wait_for(cx, Duration::from_secs(1), "Daily Gaming's channels", opened).await.is_ok() {
            return Ok(());
        }
        ensure!(started.elapsed() < Duration::from_secs(15), "timed out after 15 s waiting for Daily Gaming's channels");
    }
}

/// A click on Lounge without keys: the toast, the dialog in `mode`, and for 2 s no session, no
/// roster entry, no stream of ours.
async fn refused_join(cx: &TestCx, mode: PassphraseMode, toast: &'static str) -> Result<()> {
    let me = me(cx)?;
    close_toasts(cx)?;
    click_sidebar_row(cx, &format!("voice:{LOUNGE}")).await?;
    wait_for(cx, Duration::from_secs(3), &format!("the toast {toast:?}"), move |cx| {
        model(cx).toasts.read(cx).toasts().iter().any(|t| t.title.as_ref() == toast)
    })
    .await?;
    wait_for(cx, Duration::from_secs(3), "the passphrase dialog", move |cx| {
        model(cx).live.e2ee.read(cx).passphrase.as_ref().is_some_and(|f| f.mode == mode)
    })
    .await?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(2) {
        let (session, listed) = cx.update(move |_, cx| (model(cx).live.voice.session.read(cx).media_session_active(), in_channel(cx, LOUNGE, me)))?;
        ensure!(!session && !listed, "a click on Lounge without keys joined something (session {session}, in the roster {listed})");
        let streams = test_audio::streams_of(std::process::id())?;
        ensure!(streams.sinks.is_empty() && streams.sources.is_empty(), "a stream of ours is open without keys: {streams:?}");
        cx.sleep(Duration::from_millis(100)).await;
    }
    cx.log(format_args!("a click on Lounge: {toast:?}, the dialog ({mode:?}); for 2 s no session, no roster entry, no stream of ours"));
    Ok(())
}

/// What plays on the parent's sink over a second: the smallest of its 100 ms windows' peaks and the
/// loudest sample (a steady tone keeps every window up).
async fn sink_level(cx: &TestCx, sink: &str) -> Result<(f32, f32)> {
    let rec = tones::Recorder::start(sink)?;
    cx.sleep(Duration::from_millis(1300)).await;
    let samples = rec.finish();
    let skip = tones::RATE * 3 / 10;
    ensure!(samples.len() > skip + 4_800, "parec read only {} samples from {sink}.monitor", samples.len());
    let kept = &samples[skip..];
    let peak = kept.iter().fold(0f32, |m, s| m.max(s.abs()));
    let floor = kept.as_chunks::<4_800>().0.iter().map(|w| w.iter().fold(0f32, |m, s| m.max(s.abs()))).fold(f32::MAX, f32::min);
    Ok((floor, peak))
}

/// perf4's stream watched (a click on its tile), its first picture shown.
async fn watch_peer(cx: &TestCx, peer_uid: Uid) -> Result<()> {
    wait_probe(cx, &format!("stream-tile:{peer_uid}")).await?;
    draw_pending(cx)?;
    click_probe(cx, &format!("stream-tile:{peer_uid}")).await?;
    wait_for(cx, Duration::from_secs(15), "perf4's first picture", move |cx| {
        crate::video_events::StreamStates::global(cx).read(cx).get(peer_uid).picture.is_some()
    })
    .await?;
    Ok(())
}

async fn check_no_keys(cx: TestCx) -> Result<()> {
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    let Some(out) = test_sink() else {
        cx.log("SKIP: no test sink (no pactl): the stream's sound can't be read");
        return Ok(());
    };
    ready_without_keys(&cx, E2eeStatus::Locked).await?;

    // 1. Locked: nothing joins.
    refused_join(&cx, PassphraseMode::Unlock, "Unlock encryption to join voice").await?;

    // 2. Unlocked in the dialog (the passphrase typed into its focused field, Enter): Lounge joins.
    cx.sleep(Duration::from_millis(400)).await;
    draw_pending(&cx)?;
    cx.type_text(PASSPHRASE)?;
    cx.press("enter")?;
    wait_for(&cx, Duration::from_secs(30), "the identity unlocked", |cx| model(cx).live.e2ee.read(cx).status == E2eeStatus::Ready).await?;
    wait_for(&cx, Duration::from_secs(10), "the dialog to close", |cx| model(cx).live.e2ee.read(cx).passphrase.is_none()).await?;
    cx.sleep(Duration::from_millis(400)).await;
    cx.log("the passphrase typed into the dialog unlocked the identity");
    close_toasts(&cx)?;
    join(&cx, LOUNGE).await?;
    cx.log("unlocked, a click on Lounge joins it (MLS ready)");

    // 3. Plaintext media is ignored: perf4's stream with its sound unsealed plays its picture,
    //    never its sound; the same stream sealed is heard. Muted, not deafened: a viewer as anyone.
    super::set_voice_state(&cx, true, false).await?;
    let peer_uid = account_uid(PEER)?;
    let path = file.display().to_string();
    let peer = Peer::start(&steps(&[
        "voice-join", "Lounge", "wait", "mls", "ready", "stream-file-tone-plain", &path, "440", "print", "plain",
        "wait-file", "@cue:sealed", "stream-stop", "stream-file-tone", &path, "440", "print", "sealed",
        "wait-file", "@cue:quit", "stream-stop", "voice-leave", "logout",
    ]))?;
    peer.wait_line(&cx, "MARK plain", Duration::from_secs(60)).await?;
    watch_peer(&cx, peer_uid).await?;
    // The stream's start sound and the watch's have played out.
    cx.sleep(Duration::from_millis(1500)).await;
    let (floor, peak) = sink_level(&cx, &out).await?;
    let pictures = cx.update(move |_, cx| crate::video_events::StreamStates::global(cx).read(cx).get(peer_uid).picture.is_some())?;
    cx.log(format_args!("perf4's stream, sound unsealed: picture {pictures}, the output's level {floor:.4} (loudest {peak:.4})"));
    ensure!(pictures, "perf4's stream shows no picture");
    ensure!(peak < 0.005, "perf4's unsealed stream sound was played (loudest {peak:.4})");

    peer.cue("sealed")?;
    peer.wait_line(&cx, "MARK sealed", Duration::from_secs(30)).await?;
    // The restarted stream is a new one: watched again.
    wait_for(&cx, Duration::from_secs(10), "the first stream to end here", move |cx| !model(cx).live.voice.watching.read(cx).is_watching(peer_uid)).await.ok();
    cx.sleep(Duration::from_millis(500)).await;
    watch_peer(&cx, peer_uid).await?;
    cx.sleep(Duration::from_millis(1500)).await;
    let (floor, peak) = sink_level(&cx, &out).await?;
    cx.log(format_args!("the same stream, sound sealed: the output's level {floor:.4} (loudest {peak:.4})"));
    ensure!(floor > 0.02, "perf4's sealed stream sound isn't heard (windows' smallest peak {floor:.4}, loudest {peak:.4}): the check above proves nothing");
    peer.cue("quit")?;
    leave(&cx).await?;
    Ok(())
}

async fn check_no_keys_setup(cx: TestCx) -> Result<()> {
    ready_without_keys(&cx, E2eeStatus::NotSetUp).await?;
    refused_join(&cx, PassphraseMode::Setup, "Set up encryption to join voice").await?;
    // Dismissed: nothing is made.
    cx.sleep(Duration::from_millis(400)).await;
    draw_pending(&cx)?;
    cx.keystroke("escape")?;
    wait_for(&cx, Duration::from_secs(5), "Escape to dismiss the setup dialog", |cx| model(cx).live.e2ee.read(cx).passphrase.is_none()).await?;
    cx.sleep(Duration::from_secs(1)).await;
    let status = cx.update(|_, cx| model(cx).live.e2ee.read(cx).status)?;
    ensure!(status == E2eeStatus::NotSetUp, "after dismissing the setup dialog the identity is {status:?}");
    ensure!(!cx.update(|_, cx| model(cx).live.voice.session.read(cx).media_session_active())?, "a session started");
    cx.log("dismissed: still no keys, no session");
    Ok(())
}
