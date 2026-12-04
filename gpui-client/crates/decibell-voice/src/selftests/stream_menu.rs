//! A watched stream's menu and bars, by clicks and by keys (audit 2, D-5 / A-12, D-7; PARITY 8.4,
//! 3.7): this app as `perf3`, `perf4` streaming a recording with a 440 Hz tone. What a row does is
//! read where the engine gets it: the stream gain handed to the core (`focus::stream_gain_sent`; the
//! core has no getter), the level of the tone on the parent's null sink (read from its monitor by
//! `parec`) where a level is the point, the ducking switch and amount in the core's own log (read by
//! the parent).
//!
//! - `voice-stream-menu`: a right click on a watched tile opens the menu; Mute stream silences the
//!   tone and Unmute brings it back; the volume slider at a quarter plays it at about a quarter;
//!   Reset puts it back at full; "Duck when others speak" and its amount reach the engine; Stop
//!   watching ends the watch. Focused, a right click on the stream opens the same menu; its Mute and
//!   the focused view's bottom-right volume drive the one gain; Escape closes the menu and leaves
//!   the stream focused; its Stop watching ends the watch.
//! - `voice-stream-menu-keys`: Tab reaches the watched tile; the context-menu key opens the menu
//!   with its first row focused; ↓ / ↑ / Home / End move over the rows and the sliders (wrapping),
//!   ← / → move a slider, Enter / Space press a row, Escape closes it and gives the focus back to the
//!   tile; Shift+F10 opens it too. Focused, Tab reaches the stream's video, and the same keys work
//!   there; Escape with the menu open closes only the menu.
//! - `voice-fullscreen-bar`: fullscreen, the bar's mute and deafen reach the session, its volume
//!   drives the gain (a quarter plays a quarter, its mute silences), Exit leaves fullscreen with the
//!   stream still focused, Stop watching ends the watch and fullscreen.
//! - `call-stream-menu`: in a DM call perf4 shares; a right click on the call's focused stream opens
//!   the menu; Mute stream silences it; the call dock's volume drives the same gain and the menu
//!   shows it; the context-menu key on the stream's video opens the menu, Escape closes it; Stop
//!   watching ends the watch.

use std::time::Duration;

use super::*;
use crate::state::{PanelPopover, VoiceUi};

pub(super) fn tests() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: "voice-stream-menu",
            about: "(audit 2, D-5 / A-12; PARITY 8.4) perf4 streams a recording with a 440 Hz tone, levels read from the null sink's monitor: a right click on the watched tile opens the stream menu; Mute stream silences the tone, Unmute brings it back; the volume slider at 25 % plays it at about a quarter; Reset puts it at 100 %; \"Duck when others speak\" and its amount reach the engine (its log); Stop watching ends the watch; focused, a right click on the stream opens it, its Mute and the focused view's bottom-right volume drive the one gain, Escape closes only the menu, Stop watching ends the watch",
            run: |cx| {
                Box::pin(parent_env_log(cx, "voice-stream-menu", ACCOUNT, vec![("DECIBELL_LOG".into(), "info".into())], |lines| {
                    let n = engine_log_follows(lines)?;
                    Ok(format!("the engine's log: each of the {n} ducking changes made in the menu reached it"))
                }))
            },
        },
        SelfTest {
            name: "voice-stream-menu-keys",
            about: "(audit 2, D-7; PARITY 8.4) the stream menu from the keyboard: Tab reaches the watched tile, the context-menu key opens the menu with its first row focused; ↓ / ↑ / Home / End move over the rows and sliders (wrapping), ← / → move a slider, Enter / Space press a row, Escape closes it and the tile has the focus again; Shift+F10 opens it too; focused, Tab reaches the stream's video and the same keys work there; Escape with the menu open closes only the menu",
            run: |cx| Box::pin(parent(cx, "voice-stream-menu-keys")),
        },
        SelfTest {
            name: "voice-fullscreen-bar",
            about: "(audit 2, D-5; PARITY 8.4) a focused stream in fullscreen (perf4's recording with a 440 Hz tone): the bar's mute and deafen reach the session; its volume at 25 % plays the tone at about a quarter, its mute silences it; Exit leaves fullscreen with the stream focused; Stop watching ends the watch and fullscreen",
            run: |cx| Box::pin(parent(cx, "voice-fullscreen-bar")),
        },
        SelfTest {
            name: "call-stream-menu",
            about: "(audit 2, A-12, D-7; PARITY 3.7) in a DM call perf4 shares a recording with a 440 Hz tone: a right click on the focused stream opens the stream menu; Mute stream silences the tone; the call dock's volume drives the same gain and the menu shows it; the context-menu key on the stream's video opens the menu and Escape closes it; Stop watching ends the watch",
            run: |cx| Box::pin(parent(cx, "call-stream-menu")),
        },
    ]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-stream-menu", about: "(in the app) the stream menu by clicks", run: |cx| Box::pin(check_stream_menu(cx)) },
        SelfTest { name: "voice-stream-menu-keys", about: "(in the app) the stream menu by keys", run: |cx| Box::pin(check_stream_menu_keys(cx)) },
        SelfTest { name: "voice-fullscreen-bar", about: "(in the app) the fullscreen bar", run: |cx| Box::pin(check_fullscreen_bar(cx)) },
        SelfTest { name: "call-stream-menu", about: "(in the app) a call's stream menu", run: |cx| Box::pin(check_call_stream_menu(cx)) },
    ]
}

// ── shared ──────────────────────────────────────────────────────────────────────────────

/// What the check logs around a setting it changes and what the engine must log for it: a
/// `selftest-mark: engine change` before the change, then `selftest-mark: engine expects <line>`
/// once the setting is known. Each expected line must be in the log after its change mark (the
/// engine may log before the check knows the value, or after the next change has started: its
/// thread takes the setting at its next 20 ms tick); the checks make each change's line differ
/// from the others'. Returns how many.
pub(super) fn engine_log_follows(lines: &[String]) -> Result<usize> {
    const CHANGE: &str = "selftest-mark: engine change";
    const EXPECTS: &str = "selftest-mark: engine expects ";
    let changes: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| l.contains(CHANGE)).map(|(i, _)| i).collect();
    let mut checked = 0;
    for (at, line) in lines.iter().enumerate() {
        let Some(want) = line.split_once(EXPECTS).map(|(_, w)| w.trim()) else { continue };
        let from = changes.iter().rev().find(|&&c| c < at).copied().context("an expectation without its change mark")?;
        ensure!(lines[from..].iter().any(|l| l.contains(want) && !l.contains("selftest-mark")), "the engine never logged {want:?} after its change");
        checked += 1;
    }
    ensure!(checked > 0, "the child's log has no engine expectation");
    Ok(checked)
}

/// Muted and no longer deafened: a listener. [`ready`] mutes and deafens and the core takes the
/// two without being waited for, so the undeafen waits until both have landed (one sent beside
/// them can land first and be undone), then until it has landed itself; the undeafen brings back
/// the mute from before the deafen, which is none when the deafen landed first: muted again then.
pub(super) async fn listen_only(cx: &TestCx) -> Result<()> {
    let state = |cx: &mut App| {
        let s = model(cx).live.voice.session.read(cx);
        (s.muted, s.deafened)
    };
    wait_for(cx, Duration::from_secs(5), "ready's mute and deafen", move |cx| state(cx) == (true, true)).await?;
    cx.update(|_, cx| actions::voice::set_deafen(false, cx))?;
    wait_for(cx, Duration::from_secs(5), "no longer deafened", move |cx| !state(cx).1).await?;
    if !cx.update(move |_, cx| state(cx).0)? {
        cx.update(|_, cx| actions::voice::set_mute(true, cx))?;
    }
    wait_for(cx, Duration::from_secs(5), "muted, not deafened", move |cx| state(cx) == (true, false)).await?;
    Ok(())
}

/// The stream ducking as saved, logged as the line the engine prints when it gets it.
pub(super) fn expect_ducking(cx: &TestCx) -> Result<(bool, u8)> {
    let (enabled, amount) = cx.update(|_, cx| {
        let s = model(cx).settings.read(cx).get().clone();
        (s.stream_ducking_enabled, s.stream_ducking_amount.min(100))
    })?;
    log::warn!("selftest-mark: engine expects [pipeline] Stream ducking enabled={enabled} amount={amount}%");
    Ok((enabled, amount))
}

/// The stream gain last handed to the core.
fn gain() -> Option<f64> {
    crate::focus::stream_gain_sent()
}

pub(super) async fn gain_reaches(cx: &TestCx, want: f64, what: &str) -> Result<()> {
    wait_for(cx, Duration::from_secs(3), what, move |_| gain().is_some_and(|g| (g - want).abs() < 1e-6))
        .await
        .with_context(|| format!("the gain handed to the core is {:?}", gain()))?;
    Ok(())
}

/// The one stream volume (0–100) every surface shows.
fn ui_volume(cx: &mut App) -> u8 {
    VoiceUi::global(cx).read(cx).stream_gain.volume
}

fn menu_open(cx: &mut App) -> bool {
    matches!(VoiceUi::global(cx).read(cx).popover, Some(PanelPopover::StreamMenu { .. }))
}

const MENU_PROBES: [&str; 6] =
    ["stream-menu:mute", "stream-menu:volume", "stream-menu:volume-reset", "stream-menu:ducking", "stream-menu:ducking-amount", "stream-menu:stop"];

/// Forgets the menu's rows (a probe keeps its last bounds after its element went).
fn forget_menu() {
    for key in MENU_PROBES {
        probes::forget(key);
    }
}

/// The open menu drawn and settled (its 150 ms drop-in over): a click reaches its rows.
async fn menu_drawn(cx: &TestCx) -> Result<()> {
    wait_for(cx, Duration::from_secs(3), "the stream menu", menu_open).await?;
    wait_probe(cx, "stream-menu:stop").await?;
    cx.sleep(Duration::from_millis(250)).await;
    draw_pending(cx)
}

/// A right click at `at`, and the stream menu drawn.
async fn right_click_menu(cx: &TestCx, at: gpui::Point<Pixels>) -> Result<()> {
    forget_menu();
    draw_pending(cx)?;
    right_click(cx, at)?;
    menu_drawn(cx).await
}

/// A click on one of the open menu's rows (as drawn now).
async fn menu_click(cx: &TestCx, key: &str) -> Result<()> {
    draw_pending(cx)?;
    let row = wait_probe(cx, key).await?;
    cx.click(row.center())
}

/// Where a slider's thumb sits at `fraction` on a track laid out at `bounds` (the thumb stays
/// inside the track: the run is the track minus the 14 px thumb).
fn slider_at(bounds: Bounds<Pixels>, fraction: f32) -> gpui::Point<Pixels> {
    point(bounds.left() + gpui::px(7. + fraction * (f32::from(bounds.size.width) - 14.)), bounds.center().y)
}

/// Nothing plays on `sink` (no sample above 0.005).
pub(super) async fn silent(cx: &TestCx, sink: &str, what: &str) -> Result<()> {
    let (_, peak) = streams_flows::monitor_level(cx, sink, 1.).await?;
    ensure!(peak < 0.005, "{what}: {sink} plays something (peak {peak:.4})");
    Ok(())
}

/// The tone's level now against `full`: within `range` of it.
async fn level_ratio(cx: &TestCx, sink: &str, full: f32, range: std::ops::RangeInclusive<f32>, what: &str) -> Result<f32> {
    cx.sleep(Duration::from_millis(400)).await;
    let level = streams_flows::heard(cx, sink, what, 0.005).await?;
    let ratio = level / full;
    ensure!(range.contains(&ratio), "{what}: the tone plays at {ratio:.2} of its full level ({level:.3} against {full:.3})");
    Ok(ratio)
}

/// perf4 in Lounge streaming the recording with a 440 Hz tone until cued `stop`.
fn tone_streamer(path: &str) -> Result<Peer> {
    Peer::start(&steps(&[
        "voice-join", "Lounge", "wait", "mls", "ready", "stream-file-tone", path, "440", "print", "streaming", "wait-file", "@cue:stop", "stream-stop",
        "voice-leave", "logout",
    ]))
}

fn watching_state(cx: &mut App) -> (Vec<Uid>, Option<Uid>, bool) {
    let w = model(cx).live.voice.watching.read(cx);
    (w.list().to_vec(), w.focused, w.fullscreen)
}

/// Watching `uid` from its tile in the grid (a click focuses it), its first picture shown.
async fn watch_from_tile(cx: &TestCx, uid: Uid) -> Result<()> {
    draw_pending(cx)?;
    click_probe(cx, &format!("stream-tile:{uid}")).await?;
    wait_for(cx, Duration::from_secs(15), "the first picture", move |cx| {
        crate::video_events::StreamStates::global(cx).read(cx).get(uid).picture.is_some() && watching_state(cx).1 == Some(uid)
    })
    .await?;
    Ok(())
}

/// The focused stream's overlays up (the pointer moved over the video), drawn.
async fn overlays_up(cx: &TestCx, video: &str, flag: &'static str) -> Result<()> {
    let at = wait_probe(cx, video).await?.center();
    cx.mouse_move(at)?;
    wait_for(cx, Duration::from_secs(2), "the overlays", move |_| probes::flag_set(flag)).await?;
    cx.sleep(Duration::from_millis(300)).await;
    draw_pending(cx)
}

/// Runs `body` with the window's focus held (an open menu closes when the window isn't active,
/// and other windows share the desktop), then lets it go whatever happened.
async fn holding_focus(cx: &TestCx, body: impl AsyncFnOnce(&TestCx) -> Result<()>) -> Result<()> {
    cx.update(|_, cx| decibell_harness::focus::hold_window_focus(Some(true), cx))?;
    let result = body(cx).await;
    cx.update(|_, cx| decibell_harness::focus::hold_window_focus(None, cx))?;
    result
}

// ── voice-stream-menu ───────────────────────────────────────────────────────────────────

async fn check_stream_menu(cx: TestCx) -> Result<()> {
    let Some(sink) = test_sink() else {
        cx.log("SKIP: no null sink (pactl): the levels can't be read");
        return Ok(());
    };
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    ready(&cx).await?;
    listen_only(&cx).await?;
    join(&cx, LOUNGE).await?;
    let perf4 = account_uid(PEER)?;
    let peer = tone_streamer(&file.display().to_string())?;
    peer.wait_line(&cx, "MARK streaming", Duration::from_secs(60)).await?;
    wait_probe(&cx, &format!("stream-tile:{perf4}")).await?;
    holding_focus(&cx, async |cx| stream_menu_flow(cx, perf4, &sink).await).await?;
    peer.cue("stop")?;
    let _ = peer.wait_line(&cx, "STREAM-STOPPED", Duration::from_secs(15)).await;
    leave(&cx).await
}

async fn stream_menu_flow(cx: &TestCx, perf4: Uid, sink: &str) -> Result<()> {
    // Watched (a click on the tile focuses it), then back to the grid: a watched tile.
    watch_from_tile(cx, perf4).await?;
    cx.sleep(Duration::from_millis(1200)).await;
    let full = streams_flows::heard(cx, sink, "watching", 0.05).await?;
    cx.log(format_args!("watched: the tone plays at {full:.3}"));
    draw_pending(cx)?;
    cx.keystroke("escape")?;
    wait_for(cx, Duration::from_secs(5), "back to the grid, still watching", move |cx| watching_state(cx) == (vec![perf4], None, false)).await?;
    cx.sleep(Duration::from_millis(400)).await;

    // A right click on the watched tile: the menu, with every row for a stream with sound.
    let tile = wait_probe(cx, &format!("stream-tile:{perf4}")).await?;
    right_click_menu(cx, tile.center()).await?;
    for key in ["stream-menu:mute", "stream-menu:volume", "stream-menu:volume-reset", "stream-menu:ducking", "stream-menu:stop"] {
        wait_probe(cx, key).await.with_context(|| format!("{key} isn't drawn in the menu"))?;
    }
    ensure!(probes::bounds("stream-menu:ducking-amount").is_none(), "the ducking amount is drawn while ducking is off");
    cx.log("a right click on the watched tile: the menu with Mute stream, the volume and Reset, Duck when others speak, Stop watching");

    // Mute stream: the gain at 0, nothing heard, the menu stays open; again: back at full.
    menu_click(cx, "stream-menu:mute").await?;
    gain_reaches(cx, 0., "Mute stream to set the gain to 0").await?;
    ensure!(cx.update(|_, cx| ui_volume(cx))? == 0, "the stream volume isn't 0 after Mute stream");
    cx.sleep(Duration::from_millis(400)).await;
    silent(cx, sink, "Mute stream").await?;
    ensure!(cx.update(|_, cx| menu_open(cx))?, "Mute stream closed the menu");
    menu_click(cx, "stream-menu:mute").await?;
    gain_reaches(cx, 1., "Unmute stream to put the gain back at 1").await?;
    level_ratio(cx, sink, full, 0.8..=1.25, "Unmute stream").await?;
    cx.log("Mute stream: gain 0, silent, the menu stays; Unmute stream: gain 1, the tone at full level");

    // The volume slider at a quarter, then Reset.
    let track = wait_probe(cx, "stream-menu:volume").await?;
    draw_pending(cx)?;
    cx.click(slider_at(track, 0.25))?;
    wait_for(cx, Duration::from_secs(3), "the slider at about 25 %", |cx| (23..=27).contains(&ui_volume(cx))).await?;
    let v = cx.update(|_, cx| ui_volume(cx))?;
    gain_reaches(cx, v as f64 / 100., "the slider's value handed to the core").await?;
    let ratio = level_ratio(cx, sink, full, 0.15..=0.4, "the menu's volume at a quarter").await?;
    cx.log(format_args!("the menu's volume slider at {v} %: gain {:.2}, the tone at {ratio:.2} of full", v as f64 / 100.));
    menu_click(cx, "stream-menu:volume-reset").await?;
    gain_reaches(cx, 1., "Reset to put the gain at 1").await?;
    level_ratio(cx, sink, full, 0.8..=1.25, "Reset").await?;
    cx.log("Reset: gain 1, the tone at full level");

    // Duck when others speak, its amount, off again: each reaches the engine (its log).
    log::warn!("selftest-mark: engine change");
    menu_click(cx, "stream-menu:ducking").await?;
    wait_for(cx, Duration::from_secs(3), "ducking on", |cx| model(cx).settings.read(cx).get().stream_ducking_enabled).await?;
    expect_ducking(cx)?;
    let amount = wait_probe(cx, "stream-menu:ducking-amount").await?;
    cx.sleep(Duration::from_millis(200)).await;
    log::warn!("selftest-mark: engine change");
    draw_pending(cx)?;
    cx.click(slider_at(amount, 0.3))?;
    wait_for(cx, Duration::from_secs(3), "the ducking amount at about 30 %", |cx| (28..=32).contains(&model(cx).settings.read(cx).get().stream_ducking_amount)).await?;
    let (_, set) = expect_ducking(cx)?;
    log::warn!("selftest-mark: engine change");
    menu_click(cx, "stream-menu:ducking").await?;
    wait_for(cx, Duration::from_secs(3), "ducking off", |cx| !model(cx).settings.read(cx).get().stream_ducking_enabled).await?;
    expect_ducking(cx)?;
    log::warn!("selftest-mark: engine change");
    cx.update(|_, cx| actions::voice::set_stream_ducking_amount(50, cx))?;
    wait_for(cx, Duration::from_secs(3), "the amount back at 50 %", |cx| model(cx).settings.read(cx).get().stream_ducking_amount == 50).await?;
    expect_ducking(cx)?;
    cx.log(format_args!("Duck when others speak: on (its amount shown), the amount slider at {set} %, off (saved; the engine's log is read by the parent)"));

    // Stop watching: the watch ends, the menu closes, silence.
    menu_click(cx, "stream-menu:stop").await?;
    wait_for(cx, Duration::from_secs(5), "the watch to end", move |cx| !watching_state(cx).0.contains(&perf4) && !menu_open(cx)).await?;
    cx.sleep(Duration::from_millis(600)).await;
    silent(cx, sink, "Stop watching from the menu").await?;
    cx.log("Stop watching: the watch ended, the menu closed, silent");

    // Focused: a right click on the stream opens the same menu.
    cx.sleep(Duration::from_millis(400)).await;
    watch_from_tile(cx, perf4).await?;
    cx.sleep(Duration::from_millis(800)).await;
    let video = wait_probe(cx, "focus-video").await?;
    right_click_menu(cx, video.center()).await?;
    menu_click(cx, "stream-menu:mute").await?;
    gain_reaches(cx, 0., "the focused stream's Mute stream").await?;
    menu_click(cx, "stream-menu:mute").await?;
    gain_reaches(cx, 1., "the focused stream's Unmute stream").await?;
    // Escape closes the menu only: the stream stays focused.
    draw_pending(cx)?;
    cx.keystroke("escape")?;
    wait_for(cx, Duration::from_secs(3), "Escape to close the menu", |cx| !menu_open(cx)).await?;
    cx.sleep(Duration::from_millis(300)).await;
    ensure!(cx.update(|_, cx| watching_state(cx))? == (vec![perf4], Some(perf4), false), "Escape on the menu left the focused stream");
    cx.log("focused: a right click on the stream opens the menu; Mute / Unmute work; Escape closes the menu only");

    // The focused view's bottom-right volume and the menu's are one gain.
    overlays_up(cx, "focus-video", "focus-overlay").await?;
    let track = wait_probe(cx, "focus-volume:track").await?;
    cx.click(slider_at(track, 0.5))?;
    wait_for(cx, Duration::from_secs(3), "the focused view's volume at about 50 %", |cx| (47..=53).contains(&ui_volume(cx))).await?;
    let v = cx.update(|_, cx| ui_volume(cx))?;
    gain_reaches(cx, v as f64 / 100., "the focused view's volume handed to the core").await?;
    let ratio = level_ratio(cx, sink, full, 0.35..=0.65, "the focused view's volume at a half").await?;
    let video = wait_probe(cx, "focus-video").await?;
    right_click_menu(cx, video.center()).await?;
    let menu_v = cx.update(|_, cx| ui_volume(cx))?;
    ensure!(menu_v == v, "the menu opened on volume {menu_v} after the focused view's {v}");
    cx.log(format_args!("the focused view's volume at {v} %: gain {:.2}, the tone at {ratio:.2} of full; the menu opens on the same {v} %", v as f64 / 100.));
    menu_click(cx, "stream-menu:volume-reset").await?;
    gain_reaches(cx, 1., "Reset from the focused stream's menu").await?;

    // Its Stop watching: the watch ends and the grid shows again.
    menu_click(cx, "stream-menu:stop").await?;
    wait_for(cx, Duration::from_secs(5), "the focused stream's watch to end", move |cx| watching_state(cx) == (Vec::new(), None, false) && !menu_open(cx)).await?;
    cx.log("the focused stream's Stop watching: the watch ended, back to the grid");
    Ok(())
}

// ── voice-stream-menu-keys ──────────────────────────────────────────────────────────────

fn menu_row(cx: &TestCx) -> Result<Option<&'static str>> {
    cx.update(|window, _| crate::menus::focused_stream_menu_row(window))
}

/// A key pressed and released, then the frame it led to drawn (the next key reaches it).
async fn key(cx: &TestCx, keystroke: &'static str) -> Result<()> {
    cx.press(keystroke)?;
    cx.sleep(Duration::from_millis(60)).await;
    draw_pending(cx)
}

/// After `keystroke`, the menu's focus is on `row`.
async fn key_to(cx: &TestCx, keystroke: &'static str, row: &'static str) -> Result<()> {
    key(cx, keystroke).await?;
    let started = Instant::now();
    loop {
        let now = menu_row(cx)?;
        if now == Some(row) {
            return Ok(());
        }
        ensure!(started.elapsed() < Duration::from_secs(2), "{keystroke}: the menu's focus is on {now:?}, not {row}");
        cx.sleep(Duration::from_millis(30)).await;
    }
}

/// Tab pressed until `reached` says the focus got where it should (at most 80 presses).
async fn tab_until(cx: &TestCx, what: &str, reached: impl Fn(&gpui::Window) -> bool) -> Result<usize> {
    cx.mouse_move(point(gpui::px(1.), gpui::px(300.)))?;
    for presses in 1..=80 {
        cx.press("tab")?;
        cx.sleep(Duration::from_millis(30)).await;
        if cx.update(|window, _| reached(window))? {
            // Drawn focused: its key listeners are this frame's. (Not "until nothing draws": a
            // call's stage redraws its duration every second.)
            cx.sleep(Duration::from_millis(150)).await;
            draw_pending(cx)?;
            return Ok(presses);
        }
    }
    bail!("80 Tab presses never reached {what}")
}

/// The menu key opens the stream menu with its first row (Mute stream) focused.
async fn menu_key_opens(cx: &TestCx, keystroke: &'static str) -> Result<()> {
    forget_menu();
    cx.press(keystroke)?;
    menu_drawn(cx).await.with_context(|| format!("{keystroke} didn't open the stream menu"))?;
    let started = Instant::now();
    while menu_row(cx)? != Some("mute") {
        ensure!(started.elapsed() < Duration::from_secs(2), "{keystroke}: the menu opened with {:?} focused, not Mute stream", menu_row(cx)?);
        cx.sleep(Duration::from_millis(30)).await;
    }
    Ok(())
}

async fn check_stream_menu_keys(cx: TestCx) -> Result<()> {
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    ready(&cx).await?;
    listen_only(&cx).await?;
    join(&cx, LOUNGE).await?;
    let perf4 = account_uid(PEER)?;
    let peer = tone_streamer(&file.display().to_string())?;
    peer.wait_line(&cx, "MARK streaming", Duration::from_secs(60)).await?;
    wait_probe(&cx, &format!("stream-tile:{perf4}")).await?;
    holding_focus(&cx, async |cx| keys_flow(cx, perf4).await).await?;
    cx.update(|_, cx| {
        actions::voice::set_stream_ducking_enabled(false, cx);
        actions::voice::set_stream_ducking_amount(50, cx);
    })?;
    peer.cue("stop")?;
    let _ = peer.wait_line(&cx, "STREAM-STOPPED", Duration::from_secs(15)).await;
    leave(&cx).await
}

async fn keys_flow(cx: &TestCx, perf4: Uid) -> Result<()> {
    watch_from_tile(cx, perf4).await?;
    draw_pending(cx)?;
    cx.keystroke("escape")?;
    wait_for(cx, Duration::from_secs(5), "back to the grid, still watching", move |cx| watching_state(cx) == (vec![perf4], None, false)).await?;
    cx.sleep(Duration::from_millis(400)).await;

    // Tab to the watched tile; the context-menu key opens the menu, Mute stream focused.
    let presses = tab_until(cx, "perf4's watched tile", |window| crate::tiles::focused_stream_tile(window) == Some(perf4)).await?;
    menu_key_opens(cx, "menu").await?;
    cx.log(format_args!("Tab reached the watched tile after {presses} presses; the context-menu key opened the menu, Mute stream focused"));

    // ↓ over the rows and sliders; ← / → move a slider; Enter / Space press a row.
    key_to(cx, "down", "volume").await?;
    let before = cx.update(|_, cx| ui_volume(cx))?;
    key(cx, "left").await?;
    wait_for(cx, Duration::from_secs(2), "← to move the volume slider", move |cx| ui_volume(cx) == before.saturating_sub(1)).await?;
    gain_reaches(cx, (before - 1) as f64 / 100., "the volume moved by ←").await?;
    ensure!(menu_row(cx)? == Some("volume"), "← moved the focus off the slider");
    key_to(cx, "down", "reset").await?;
    key(cx, "enter").await?;
    gain_reaches(cx, 1., "Enter on Reset").await?;
    key_to(cx, "down", "duck").await?;
    key(cx, "space").await?;
    wait_for(cx, Duration::from_secs(3), "Space on Duck when others speak", |cx| model(cx).settings.read(cx).get().stream_ducking_enabled).await?;
    // Its amount slider comes into the order after it.
    key_to(cx, "down", "amount").await?;
    let amount = cx.update(|_, cx| model(cx).settings.read(cx).get().stream_ducking_amount)?;
    key(cx, "right").await?;
    wait_for(cx, Duration::from_secs(2), "→ to move the ducking amount", move |cx| model(cx).settings.read(cx).get().stream_ducking_amount == amount + 1).await?;
    key_to(cx, "down", "stop").await?;
    key_to(cx, "down", "mute").await?;
    key_to(cx, "up", "stop").await?;
    key_to(cx, "home", "mute").await?;
    key_to(cx, "end", "stop").await?;
    key_to(cx, "up", "amount").await?;
    key_to(cx, "up", "duck").await?;
    key(cx, "enter").await?;
    wait_for(cx, Duration::from_secs(3), "Enter on Duck when others speak", |cx| !model(cx).settings.read(cx).get().stream_ducking_enabled).await?;
    key_to(cx, "up", "reset").await?;
    key_to(cx, "up", "volume").await?;
    key_to(cx, "up", "mute").await?;
    key(cx, "enter").await?;
    gain_reaches(cx, 0., "Enter on Mute stream").await?;
    key(cx, "space").await?;
    gain_reaches(cx, 1., "Space on Unmute stream").await?;
    cx.log("↓ / ↑ / Home / End over Mute, the volume, Reset, Duck, its amount, Stop (wrapping); ← / → moved the sliders; Enter / Space pressed Reset, Duck and Mute");

    // Escape closes it and gives the focus back to the tile; Shift+F10 opens it again.
    key(cx, "escape").await?;
    wait_for(cx, Duration::from_secs(3), "Escape to close the menu", |cx| !menu_open(cx)).await?;
    cx.sleep(Duration::from_millis(100)).await;
    let back = cx.update(|window, _| crate::tiles::focused_stream_tile(window))?;
    ensure!(back == Some(perf4), "after Escape the focus is on {back:?}'s tile, not perf4's");
    settle_drawn(cx).await?;
    menu_key_opens(cx, "shift-f10").await?;
    key(cx, "escape").await?;
    wait_for(cx, Duration::from_secs(3), "Escape to close the menu", |cx| !menu_open(cx)).await?;
    ensure!(cx.update(|_, cx| watching_state(cx))? == (vec![perf4], None, false), "the keys changed the watch");
    cx.log("Escape closed the menu and the tile had the focus again; Shift+F10 opened it too");

    // Focused: Enter on the tile focuses the stream; Tab reaches its video; the same keys.
    settle_drawn(cx).await?;
    key(cx, "enter").await?;
    wait_for(cx, Duration::from_secs(5), "Enter on the watched tile to focus it", move |cx| watching_state(cx).1 == Some(perf4)).await?;
    cx.sleep(Duration::from_millis(600)).await;
    let presses = tab_until(cx, "the focused stream's video", |window| crate::focus::focused_stage_stream(window) == Some(perf4)).await?;
    menu_key_opens(cx, "menu").await?;
    key(cx, "enter").await?;
    gain_reaches(cx, 0., "Enter on the focused stream's Mute stream").await?;
    key(cx, "enter").await?;
    gain_reaches(cx, 1., "Enter on its Unmute stream").await?;
    key_to(cx, "end", "stop").await?;
    key(cx, "escape").await?;
    wait_for(cx, Duration::from_secs(3), "Escape to close the focused stream's menu", |cx| !menu_open(cx)).await?;
    cx.sleep(Duration::from_millis(300)).await;
    ensure!(cx.update(|_, cx| watching_state(cx))? == (vec![perf4], Some(perf4), false), "Escape on the menu left the focused stream");
    let back = cx.update(|window, _| crate::focus::focused_stage_stream(window))?;
    ensure!(back == Some(perf4), "after Escape the focus isn't on the stream's video ({back:?})");
    settle_drawn(cx).await?;
    menu_key_opens(cx, "shift-f10").await?;
    key(cx, "escape").await?;
    wait_for(cx, Duration::from_secs(3), "Escape to close the menu", |cx| !menu_open(cx)).await?;
    cx.log(format_args!(
        "focused: Tab reached the stream's video after {presses} presses; the context-menu key and Shift+F10 open the menu there; Enter pressed Mute / Unmute; Escape closed only the menu"
    ));
    // Escape again (the menu closed): back to the grid, as before.
    settle_drawn(cx).await?;
    cx.keystroke("escape")?;
    wait_for(cx, Duration::from_secs(5), "back to the grid", move |cx| watching_state(cx).1.is_none()).await?;
    cx.update(move |_, cx| actions::voice::stop_watching_stream(perf4, cx))?;
    Ok(())
}

// ── voice-fullscreen-bar ────────────────────────────────────────────────────────────────

async fn check_fullscreen_bar(cx: TestCx) -> Result<()> {
    let Some(sink) = test_sink() else {
        cx.log("SKIP: no null sink (pactl): the levels can't be read");
        return Ok(());
    };
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    ready(&cx).await?;
    listen_only(&cx).await?;
    join(&cx, LOUNGE).await?;
    let perf4 = account_uid(PEER)?;
    let peer = tone_streamer(&file.display().to_string())?;
    peer.wait_line(&cx, "MARK streaming", Duration::from_secs(60)).await?;
    wait_probe(&cx, &format!("stream-tile:{perf4}")).await?;
    holding_focus(&cx, async |cx| fullscreen_flow(cx, perf4, &sink).await).await?;
    cx.update(|_, cx| VoiceUi::global(cx).update(cx, |u, cx| u.set_stream_volume(100, cx)))?;
    peer.cue("stop")?;
    let _ = peer.wait_line(&cx, "STREAM-STOPPED", Duration::from_secs(15)).await;
    leave(&cx).await
}

/// A click on one of the fullscreen bar's controls, its overlays up first.
async fn bar_click(cx: &TestCx, key: &str) -> Result<()> {
    overlays_up(cx, "focus-video", "focus-overlay").await?;
    let at = wait_probe(cx, key).await?.center();
    cx.click(at)?;
    // Back over the video's middle (the bar keeps the overlays up while the pointer moves).
    let video = wait_probe(cx, "focus-video").await?.center();
    cx.mouse_move(video)
}

fn session(cx: &mut App) -> (bool, bool) {
    let s = model(cx).live.voice.session.read(cx);
    (s.muted, s.deafened)
}

async fn enter_fullscreen(cx: &TestCx, perf4: Uid) -> Result<()> {
    overlays_up(cx, "focus-video", "focus-overlay").await?;
    click_probe(cx, "focus-fullscreen").await?;
    wait_for(cx, Duration::from_secs(5), "fullscreen", move |cx| watching_state(cx) == (vec![perf4], Some(perf4), true)).await?;
    cx.sleep(Duration::from_millis(600)).await;
    Ok(())
}

async fn fullscreen_flow(cx: &TestCx, perf4: Uid, sink: &str) -> Result<()> {
    watch_from_tile(cx, perf4).await?;
    cx.sleep(Duration::from_millis(1200)).await;
    let full = streams_flows::heard(cx, sink, "watching", 0.05).await?;
    enter_fullscreen(cx, perf4).await?;
    for key in ["fs-mute", "fs-deafen", "fs-volume:track", "fs-volume:mute", "fs-stop-watching", "fs-exit"] {
        probes::forget(key);
    }
    overlays_up(cx, "focus-video", "focus-overlay").await?;
    for key in ["fs-mute", "fs-deafen", "fs-volume:track", "fs-volume:mute", "fs-stop-watching", "fs-exit"] {
        wait_probe(cx, key).await.with_context(|| format!("{key} isn't drawn on the fullscreen bar"))?;
    }
    cx.log(format_args!("fullscreen (the tone at {full:.3}): the bar shows mute, deafen, the volume, Stop watching, Exit"));

    // Mute (we start muted) and deafen reach the session, both ways.
    let start = cx.update(|_, cx| session(cx))?;
    ensure!(start == (true, false), "the session starts {start:?}, not muted and undeafened");
    bar_click(cx, "fs-mute").await?;
    wait_for(cx, Duration::from_secs(5), "the bar's mute to unmute", |cx| session(cx) == (false, false)).await?;
    bar_click(cx, "fs-mute").await?;
    wait_for(cx, Duration::from_secs(5), "the bar's mute to mute", |cx| session(cx) == (true, false)).await?;
    bar_click(cx, "fs-deafen").await?;
    wait_for(cx, Duration::from_secs(5), "the bar's deafen", |cx| session(cx).1).await?;
    bar_click(cx, "fs-deafen").await?;
    wait_for(cx, Duration::from_secs(5), "the bar's undeafen", |cx| session(cx) == (true, false)).await?;
    cx.log("the bar's mute: unmuted, muted again; its deafen: deafened, undeafened (the session)");

    // Its volume: a quarter plays a quarter; its mute silences; again back to the quarter.
    overlays_up(cx, "focus-video", "focus-overlay").await?;
    let track = wait_probe(cx, "fs-volume:track").await?;
    cx.click(slider_at(track, 0.25))?;
    wait_for(cx, Duration::from_secs(3), "the bar's volume at about 25 %", |cx| (23..=27).contains(&ui_volume(cx))).await?;
    let v = cx.update(|_, cx| ui_volume(cx))?;
    gain_reaches(cx, v as f64 / 100., "the bar's volume handed to the core").await?;
    let ratio = level_ratio(cx, sink, full, 0.15..=0.4, "the bar's volume at a quarter").await?;
    bar_click(cx, "fs-volume:mute").await?;
    gain_reaches(cx, 0., "the bar's volume mute").await?;
    cx.sleep(Duration::from_millis(400)).await;
    silent(cx, sink, "the bar's volume muted").await?;
    bar_click(cx, "fs-volume:mute").await?;
    gain_reaches(cx, v as f64 / 100., "the bar's volume unmuted").await?;
    ensure!(cx.update(|_, cx| watching_state(cx))? == (vec![perf4], Some(perf4), true), "the volume left fullscreen");
    cx.log(format_args!("the bar's volume at {v} %: the tone at {ratio:.2} of full; its mute silent; unmuted, back at {v} %"));

    // Exit: fullscreen left, still focused.
    bar_click(cx, "fs-exit").await?;
    wait_for(cx, Duration::from_secs(5), "Exit to leave fullscreen", move |cx| watching_state(cx) == (vec![perf4], Some(perf4), false)).await?;
    cx.log("Exit: fullscreen left, the stream still focused");

    // Stop watching: the watch and fullscreen end.
    cx.sleep(Duration::from_millis(400)).await;
    enter_fullscreen(cx, perf4).await?;
    bar_click(cx, "fs-stop-watching").await?;
    wait_for(cx, Duration::from_secs(5), "Stop watching to end the watch and fullscreen", |cx| watching_state(cx) == (Vec::new(), None, false)).await?;
    cx.sleep(Duration::from_millis(600)).await;
    silent(cx, sink, "the bar's Stop watching").await?;
    cx.log("Stop watching: the watch and fullscreen ended, silent");
    Ok(())
}

// ── call-stream-menu ────────────────────────────────────────────────────────────────────

async fn check_call_stream_menu(cx: TestCx) -> Result<()> {
    if !calls_flows::connects(&cx) {
        return Ok(());
    }
    let Some(sink) = test_sink() else { return Ok(()) };
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    ready(&cx).await?;
    listen_only(&cx).await?;
    let perf4 = account_uid(PEER)?;
    let path = file.display().to_string();
    // perf4 shares once this side is in the call too (`call-share`'s reason).
    let peer = Peer::start(&calls_flows::on_sink(steps(&[
        "print", "ready-for-call", "wait-file", "@cue:call", "call", ACCOUNT, "wait", "call", "active", "print", "connected", "wait-file", "@cue:share",
        "stream-file-tone", &path, "440", "print", "streaming", "wait-file", "@cue:hangup", "hangup", "wait", "call", "idle", "print", "ended", "logout",
    ])))?;
    peer.wait_line(&cx, "MARK ready-for-call", Duration::from_secs(60)).await?;
    peer.cue("call")?;
    wait_for(&cx, Duration::from_secs(20), "the incoming card", |cx| calls_flows::call_status(cx) == CallStatus::Incoming).await?;
    click_probe(&cx, "call-accept").await?;
    wait_for(&cx, Duration::from_secs(20), "the call to connect", |cx| calls_flows::call_status(cx) == CallStatus::Active).await?;
    peer.wait_line(&cx, "MARK connected", Duration::from_secs(10)).await?;
    session_on_test_sink(&cx, "in the call").await?;
    peer.cue("share")?;
    peer.wait_line(&cx, "MARK streaming", Duration::from_secs(20)).await?;
    wait_probe(&cx, &format!("stream-tile:{perf4}")).await?;
    let result = holding_focus(&cx, async |cx| call_menu_flow(cx, perf4, &sink).await).await;
    cx.update(|_, cx| VoiceUi::global(cx).update(cx, |u, cx| u.set_stream_volume(100, cx)))?;
    peer.cue("hangup")?;
    let ended = peer.wait_line(&cx, "MARK ended", Duration::from_secs(20)).await;
    result?;
    ended?;
    wait_for(&cx, Duration::from_secs(10), "the call to end here", |cx| calls_flows::call_status(cx) != CallStatus::Active).await?;
    Ok(())
}

async fn call_menu_flow(cx: &TestCx, perf4: Uid, sink: &str) -> Result<()> {
    // Watched: the tile's click; the stream takes the stage.
    click_probe(cx, &format!("stream-tile:{perf4}")).await?;
    wait_for(cx, Duration::from_secs(15), "the first picture", move |cx| {
        crate::video_events::StreamStates::global(cx).read(cx).get(perf4).picture.is_some() && watching_state(cx).1 == Some(perf4)
    })
    .await?;
    cx.sleep(Duration::from_millis(1200)).await;
    let full = streams_flows::heard(cx, sink, "watching the call's stream", 0.05).await?;
    cx.log(format_args!("perf4 shares in the call with a tone: watched, the tone at {full:.3}"));

    // A right click on the focused stream: the menu; Mute stream silences, Unmute brings it back.
    let video = wait_probe(cx, "call-video").await?;
    right_click_menu(cx, video.center()).await?;
    for key in ["stream-menu:mute", "stream-menu:volume", "stream-menu:ducking", "stream-menu:stop"] {
        wait_probe(cx, key).await.with_context(|| format!("{key} isn't drawn in the call's stream menu"))?;
    }
    menu_click(cx, "stream-menu:mute").await?;
    gain_reaches(cx, 0., "the call's Mute stream").await?;
    cx.sleep(Duration::from_millis(400)).await;
    silent(cx, sink, "the call's Mute stream").await?;
    menu_click(cx, "stream-menu:mute").await?;
    gain_reaches(cx, 1., "the call's Unmute stream").await?;
    level_ratio(cx, sink, full, 0.8..=1.25, "the call's Unmute stream").await?;
    draw_pending(cx)?;
    cx.keystroke("escape")?;
    wait_for(cx, Duration::from_secs(3), "Escape to close the menu", |cx| !menu_open(cx)).await?;
    cx.log("a right click on the call's stream: the menu; Mute stream silent, Unmute at full; Escape closed it");

    // The call dock's volume drives the same gain, and the menu opens on it.
    overlays_up(cx, "call-video", "call-overlay").await?;
    let track = wait_probe(cx, "call-volume:track").await?;
    cx.click(slider_at(track, 0.25))?;
    wait_for(cx, Duration::from_secs(3), "the dock's volume at about 25 %", |cx| (23..=27).contains(&ui_volume(cx))).await?;
    let v = cx.update(|_, cx| ui_volume(cx))?;
    gain_reaches(cx, v as f64 / 100., "the dock's volume handed to the core").await?;
    let ratio = level_ratio(cx, sink, full, 0.15..=0.4, "the call dock's volume at a quarter").await?;
    let video = wait_probe(cx, "call-video").await?;
    right_click_menu(cx, video.center()).await?;
    ensure!(cx.update(|_, cx| ui_volume(cx))? == v, "the menu opened on another volume than the dock's");
    menu_click(cx, "stream-menu:volume-reset").await?;
    gain_reaches(cx, 1., "Reset in the call's menu").await?;
    draw_pending(cx)?;
    cx.keystroke("escape")?;
    wait_for(cx, Duration::from_secs(3), "Escape to close the menu", |cx| !menu_open(cx)).await?;
    cx.log(format_args!("the call dock's volume at {v} %: gain {:.2}, the tone at {ratio:.2} of full; the menu showed it; its Reset: gain 1", v as f64 / 100.));

    // The keyboard: Tab to the stream's video, the context-menu key, Escape.
    cx.sleep(Duration::from_millis(300)).await;
    draw_pending(cx)?;
    let presses = tab_until(cx, "the call's stream video", |window| crate::focus::focused_stage_stream(window) == Some(perf4)).await?;
    menu_key_opens(cx, "menu").await?;
    key(cx, "escape").await?;
    wait_for(cx, Duration::from_secs(3), "Escape to close the menu", |cx| !menu_open(cx)).await?;
    ensure!(watching_state_call(cx)? == Some(perf4), "Escape on the call's menu left the focused stream");
    cx.log(format_args!("Tab reached the call's stream after {presses} presses; the context-menu key opened the menu (Mute stream focused); Escape closed it"));

    // Stop watching from the menu.
    let video = wait_probe(cx, "call-video").await?;
    right_click_menu(cx, video.center()).await?;
    menu_click(cx, "stream-menu:stop").await?;
    wait_for(cx, Duration::from_secs(5), "the call's watch to end", move |cx| !watching_state(cx).0.contains(&perf4) && !menu_open(cx)).await?;
    cx.sleep(Duration::from_millis(600)).await;
    silent(cx, sink, "the call's Stop watching").await?;
    cx.log("the call's Stop watching: the watch ended, silent");
    Ok(())
}

fn watching_state_call(cx: &TestCx) -> Result<Option<Uid>> {
    cx.update(|_, cx| watching_state(cx).1)
}
