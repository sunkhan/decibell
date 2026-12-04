//! `voice-privacy-code` (PARITY 7.17, audit 2 C-39): the voice header's Encrypted badge as `perf3`
//! sees it in Lounge, with a headless `perf4` coming and going:
//!
//! - once the MLS group is ready the badge's tooltip (hovered as a person would) reads the epoch, the
//!   members and "Privacy code:" with 20 digits in four groups of five;
//! - perf4 joining moves the epoch and the code; at the same epoch perf4's client shows the same code
//!   (its model, dumped by the headless client);
//! - a click on the badge puts the code on the clipboard (the desktop's clipboard is saved first and
//!   put back after) and toasts "Voice privacy code copied — Compare … with everyone in the channel.";
//! - perf4 leaving moves the epoch and the code again.
//!
//! The periodic update (every 15–17 minutes) is the core's unit test: nothing here waits for it.

use gpui::{ClipboardItem, SharedString};

use super::*;

pub(super) fn tests() -> Vec<SelfTest> {
    vec![SelfTest {
        name: "voice-privacy-code",
        about: "(PARITY 7.17) in Lounge: the Encrypted badge's tooltip reads the 20-digit privacy code once ready; perf4 joining changes it and perf4's client shows the same code at the same epoch; a click copies it (the clipboard saved and put back) with its toast; perf4 leaving changes it again",
        run: |cx| Box::pin(parent(cx, "voice-privacy-code")),
    }]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![SelfTest { name: "voice-privacy-code", about: "(in the app) the voice privacy code", run: |cx| Box::pin(check_privacy_code(cx)) }]
}

/// The clipboard as it was, put back when dropped (a test that copies must not keep the owner's).
struct ClipboardGuard {
    cx: gpui::AsyncApp,
    saved: Option<ClipboardItem>,
}

impl ClipboardGuard {
    fn take(cx: &TestCx) -> Result<ClipboardGuard> {
        let saved = cx.update(|_, cx| cx.read_from_clipboard())?;
        Ok(ClipboardGuard { cx: cx.app().clone(), saved })
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        let saved = self.saved.take().unwrap_or_else(|| ClipboardItem::new_string(String::new()));
        self.cx.update(|cx| cx.write_to_clipboard(saved));
    }
}

/// Four groups of five digits, a space between.
fn is_code(code: &str) -> bool {
    let groups: Vec<&str> = code.split(' ').collect();
    groups.len() == 4 && groups.iter().all(|g| g.len() == 5 && g.bytes().all(|b| b.is_ascii_digit()))
}

/// The group as our model has it: (epoch, members, code), once ready.
fn group(cx: &mut App) -> Option<(u64, u32, String)> {
    let s = model(cx).live.voice.session.read(cx);
    s.e2ee.as_ref().filter(|e| e.phase == VoiceE2eePhase::Ready).map(|e| (e.epoch, e.members, e.privacy_code.to_string()))
}

/// What a `title=` tooltip says when the pointer rests on `key`'s element.
pub(super) async fn tooltip_of(cx: &TestCx, key: &str) -> Result<String> {
    probes::text(decibell_ui::TITLE_TOOLTIP_PROBE, &SharedString::default());
    draw_pending(cx)?;
    let at = wait_probe(cx, key).await?;
    cx.mouse_move(at.center())?;
    wait_for(cx, Duration::from_secs(3), &format!("{key}'s tooltip"), |_| {
        probes::text_of(decibell_ui::TITLE_TOOLTIP_PROBE).is_some_and(|t| !t.is_empty())
    })
    .await?;
    let text = probes::text_of(decibell_ui::TITLE_TOOLTIP_PROBE).map(|t| t.to_string()).unwrap_or_default();
    park_pointer(cx)?;
    Ok(text)
}

/// The badge's tooltip names this group's epoch, members and code.
async fn tooltip_reads(cx: &TestCx, (epoch, members, code): &(u64, u32, String)) -> Result<String> {
    let tip = tooltip_of(cx, "voice-e2ee-badge").await?;
    let grouped = decibell_model::regional::Regional::get().group(*members as u64);
    let want = format!("End-to-end encrypted (MLS epoch {epoch}, {grouped} members) · Privacy code: {code} — click to copy");
    ensure!(tip == want, "the badge's tooltip reads {tip:?}, not {want:?}");
    Ok(tip)
}

/// perf4's group as its client has it now: (epoch, code) from its `dump voice`.
async fn peer_group(cx: &TestCx, peer: &Peer, cue: &str) -> Result<(u64, String)> {
    peer.cue(cue)?;
    let line = peer.wait_line(cx, "DUMP voice", Duration::from_secs(15)).await?;
    let json: serde_json::Value = serde_json::from_str(line.trim_start_matches("DUMP voice").trim()).context("perf4's dump")?;
    let e2ee = &json["e2ee"];
    ensure!(e2ee["phase"].as_str() == Some("ready"), "perf4's group isn't ready: {e2ee}");
    Ok((e2ee["epoch"].as_u64().context("no epoch")?, e2ee["privacy_code"].as_str().context("no code")?.to_string()))
}

/// Waits until our group settled (the same for 1 s) on something `accept` takes.
async fn settled(cx: &TestCx, what: &str, accept: impl Fn(&(u64, u32, String)) -> bool) -> Result<(u64, u32, String)> {
    let started = Instant::now();
    let mut last: Option<((u64, u32, String), Instant)> = None;
    loop {
        let now = cx.update(|_, cx| group(cx))?;
        match (&now, &last) {
            (Some(g), Some((l, since))) if g == l => {
                if accept(g) && since.elapsed() >= Duration::from_secs(1) {
                    return Ok(g.clone());
                }
            }
            (Some(g), _) => last = Some((g.clone(), Instant::now())),
            (None, _) => last = None,
        }
        ensure!(started.elapsed() < Duration::from_secs(20), "{what}: the group never settled (last {now:?})");
        cx.sleep(Duration::from_millis(50)).await;
    }
}

async fn check_privacy_code(cx: TestCx) -> Result<()> {
    ready(&cx).await?;
    cx.update(|_, cx| actions::voice::set_aec_enabled(false, cx))?;
    join(&cx, LOUNGE).await?;
    let me = me(&cx)?;

    // Alone, once ready: the code in the badge's tooltip.
    let alone = settled(&cx, "alone in Lounge", |(_, members, code)| *members == 1 && !code.is_empty()).await?;
    ensure!(is_code(&alone.2), "the privacy code {:?} isn't four groups of five digits", alone.2);
    let tip = tooltip_reads(&cx, &alone).await?;
    cx.log(format_args!("alone, epoch {}: the badge's tooltip reads {tip:?}", alone.0));

    // perf4 joins: a new epoch and code, and perf4 shows the same at the same epoch.
    let peer = Peer::start(&steps(&[
        "voice-join", "Lounge", "wait", "mls", "ready", "print", "joined",
        "wait-file", "@cue:dump1", "dump", "voice", "wait-file", "@cue:dump2", "dump", "voice",
        "wait-file", "@cue:dump3", "dump", "voice",
        "wait-file", "@cue:leave", "voice-leave", "print", "left", "wait-file", "@cue:quit", "logout",
    ]))?;
    let peer_uid = account_uid(PEER)?;
    peer.wait_line(&cx, "MARK joined", Duration::from_secs(60)).await?;
    wait_for(&cx, Duration::from_secs(10), "perf4 in Lounge", move |cx| in_channel(cx, LOUNGE, peer_uid) && in_channel(cx, LOUNGE, me)).await?;
    let mut both = None;
    let mut asked = 0;
    for cue in ["dump1", "dump2", "dump3"] {
        asked += 1;
        let ours = settled(&cx, "with perf4", |(epoch, members, _)| *members == 2 && *epoch > alone.0).await?;
        let theirs = peer_group(&cx, &peer, cue).await?;
        if theirs.0 == ours.0 {
            ensure!(theirs.1 == ours.2, "at epoch {} we show {:?} and perf4 shows {:?}", ours.0, ours.2, theirs.1);
            both = Some(ours);
            break;
        }
        cx.log(format_args!("perf4 at epoch {}, we at {}: asked again", theirs.0, ours.0));
        cx.sleep(Duration::from_millis(800)).await;
    }
    let both = both.context("perf4 and we were never at the same epoch in three looks")?;
    ensure!(is_code(&both.2) && both.2 != alone.2, "perf4's join didn't change the code ({:?} → {:?})", alone.2, both.2);
    let tip = tooltip_reads(&cx, &both).await?;
    cx.log(format_args!("perf4 joined: epoch {} → {}, the code {:?} → {:?}, the same in perf4's client; the tooltip reads {tip:?}", alone.0, both.0, alone.2, both.2));

    // A click copies it, with its toast. The desktop's clipboard is put back after. Wayland takes a
    // selection only from the window with the keyboard focus, so a try is made while the window is
    // the active one; one the desktop took the focus away from is made again (three at most).
    {
        let _clipboard = ClipboardGuard::take(&cx)?;
        let detail = format!("Compare {} with everyone in the channel.", both.2);
        let mut last = String::new();
        let mut copied = false;
        for attempt in 1..=3 {
            let active = wait_for(&cx, Duration::from_secs(20), "the window to be the active one", |cx| {
                cx.active_window().is_some()
            })
            .await
            .is_ok()
                && cx.update(|window, _| window.is_window_active())?;
            close_toasts(&cx)?;
            click_probe(&cx, "voice-e2ee-badge").await?;
            let want = detail.clone();
            wait_for(&cx, Duration::from_secs(3), "the \"Voice privacy code copied\" toast comparing the code", move |cx| {
                model(cx).toasts.read(cx).toasts().iter().any(|t| t.title.as_ref() == "Voice privacy code copied" && t.body.as_deref() == Some(want.as_str()))
            })
            .await?;
            let code = both.2.clone();
            let landed = wait_for(&cx, Duration::from_secs(3), "the code on the clipboard", move |cx| {
                cx.read_from_clipboard().and_then(|c| c.text()).as_deref() == Some(code.as_str())
            })
            .await;
            let still = cx.update(|window, _| window.is_window_active())?;
            match landed {
                Ok(_) => {
                    copied = true;
                    break;
                }
                Err(e) if active && still => {
                    let held = cx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()))?;
                    return Err(e.context(format!("the window active, the clipboard holds {held:?}")));
                }
                Err(_) => {
                    last = format!("try {attempt}: the toast came, the window not the desktop's active one (active before the click {active}, after {still})");
                    cx.log(&last);
                }
            }
        }
        if !copied {
            return Err(decibell_harness::inconclusive(format_args!("the copy never landed: Wayland refuses a selection from an inactive window ({last})")));
        }
        cx.log("a click on the badge copied the code and toasted \"Voice privacy code copied\" with it (the clipboard is put back now)");
        close_toasts(&cx)?;
    }

    // perf4 leaves: another epoch, another code (its script first runs the looks it wasn't asked for).
    for cue in ["dump1", "dump2", "dump3"].into_iter().skip(asked) {
        peer.cue(cue)?;
    }
    peer.cue("leave")?;
    peer.wait_line(&cx, "MARK left", Duration::from_secs(20)).await?;
    let after = settled(&cx, "after perf4 left", |(epoch, members, _)| *members == 1 && *epoch > both.0).await?;
    ensure!(is_code(&after.2) && after.2 != both.2, "perf4's leave didn't change the code ({:?} → {:?})", both.2, after.2);
    let tip = tooltip_reads(&cx, &after).await?;
    cx.log(format_args!("perf4 left: epoch {} → {}, the code {:?} → {:?}; the tooltip reads {tip:?}", both.0, after.0, both.2, after.2));
    peer.cue("quit")?;
    leave(&cx).await?;
    Ok(())
}
