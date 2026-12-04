//! Go Live's layouts at the window sizes that switch them (audit 2, D-1; PARITY 8.2), read from the
//! drawn bounds: in a wide window the options (sound, cursor, Advanced) sit in a panel of their own
//! beside the dialog, tops level; in a narrow one they are stacked in the dialog's body, which
//! scrolls; at the 800 × 600 minimum nothing is clipped: the dialog and every part of it are inside
//! the window, its header and footer stay put while the body scrolls, and the last option scrolls
//! into view above the footer. The dialog stays open while the window changes size, and the layout
//! follows it.
//!
//! - `voice-golive-layout`: the system picker's dialog (Linux, macOS): beside at 1280 × 800 (the
//!   panel goes beside it from 880 px), stacked at 800 × 600, beside again at 1280 × 800.
//! - `voice-golive-layout-grid`: the in-app source grid's dialog (Windows; here on the grid's
//!   fixture, `DECIBELL_GO_LIVE_SOURCES=fixture`): beside at 1400 × 900 (from 1184 px), one card with
//!   the grid beside a settings column at 1100 × 800 (from 1024 px), stacked at 800 × 600.

use std::time::Duration;

use super::*;

pub(super) fn tests() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: "voice-golive-layout",
            about: "(audit 2, D-1; PARITY 8.2) the Go Live dialog (the system picker's) read from its drawn bounds: at 1280 × 800 the options panel beside it, tops level, the options in it; at the 800 × 600 minimum stacked in the dialog's body, nothing clipped (inside the window, header and footer in place, the last option scrolls into view above the footer); at 1280 × 800 again beside it",
            run: |cx| Box::pin(parent(cx, "voice-golive-layout")),
        },
        SelfTest {
            name: "voice-golive-layout-grid",
            about: "(audit 2, D-1; PARITY 8.2) the Go Live dialog with the in-app source grid (Windows' layout, on the grid's fixture) read from its drawn bounds: at 1400 × 900 the options panel beside it; at 1100 × 800 one card with the grid beside its settings column; at the 800 × 600 minimum stacked, nothing clipped",
            run: |cx| Box::pin(parent_env(cx, "voice-golive-layout-grid", ACCOUNT, vec![("DECIBELL_GO_LIVE_SOURCES".into(), "fixture".into())])),
        },
    ]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "voice-golive-layout", about: "(in the app) Go Live's layouts", run: |cx| Box::pin(check_layout(cx, false)) },
        SelfTest { name: "voice-golive-layout-grid", about: "(in the app) Go Live's layouts with the source grid", run: |cx| Box::pin(check_layout(cx, true)) },
    ]
}

/// What the dialog draws, as probed.
const PARTS: [&str; 7] = ["go-live-card", "go-live-options", "go-live-close", "go-live-start", "go-live-sound", "go-live-advanced", "go-live-settings"];

fn inside(inner: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
    let slack = gpui::px(0.5);
    inner.left() >= outer.left() - slack && inner.right() <= outer.right() + slack && inner.top() >= outer.top() - slack && inner.bottom() <= outer.bottom() + slack
}

fn window_bounds(cx: &TestCx) -> Result<Bounds<Pixels>> {
    cx.update(|window, cx| decibell_ui::visible_window_bounds(window, cx))
}

/// The window asked for `w` × `h`, the dialog drawn at the size it took (every part's probe
/// forgotten first: a probe keeps the bounds of its last drawing): the visible bounds, once they
/// have stopped changing. (A client-decorated window's surface may hold a margin: the visible part
/// is what the layout reads, so it is what is checked and logged.)
async fn resize(cx: &TestCx, w: f32, h: f32) -> Result<Bounds<Pixels>> {
    for key in PARTS {
        probes::forget(key);
    }
    cx.update(move |window, _| window.resize(gpui::size(gpui::px(w), gpui::px(h))))?;
    let started = Instant::now();
    let mut last = window_bounds(cx)?;
    let mut steady_since = Instant::now();
    loop {
        cx.sleep(Duration::from_millis(100)).await;
        draw_pending(cx)?;
        let v = window_bounds(cx)?;
        if v != last {
            last = v;
            steady_since = Instant::now();
        } else if steady_since.elapsed() >= Duration::from_millis(400) && probes::bounds("go-live-card").is_some() {
            let near = (f32::from(v.size.width) - w).abs() <= 64. && (f32::from(v.size.height) - h).abs() <= 64.;
            ensure!(near, "the window was asked for {w} × {h} and shows {:?}", v.size);
            settle_drawn(cx).await?;
            return Ok(v);
        }
        ensure!(started.elapsed() < Duration::from_secs(8), "the window never settled at {w} × {h} (it shows {:?}; the dialog drawn: {})", v.size, probes::bounds("go-live-card").is_some());
    }
}

/// The options panel beside the dialog: on its right, tops level, both whole in the window, the
/// options (sound, Advanced) in the panel and not in the dialog.
fn beside(window: Bounds<Pixels>, what: &str) -> Result<String> {
    let card = probes::bounds("go-live-card").context("the dialog isn't drawn")?;
    let panel = probes::bounds("go-live-options").with_context(|| format!("{what}: no options panel beside the dialog (dialog {card:?})"))?;
    ensure!(panel.left() >= card.right(), "{what}: the panel ({panel:?}) isn't on the dialog's right ({card:?})");
    ensure!((panel.left() - card.right()) <= gpui::px(16.), "{what}: the panel sits {:?} from the dialog", panel.left() - card.right());
    ensure!((panel.top() - card.top()).abs() <= gpui::px(1.), "{what}: the panel's top {:?} isn't level with the dialog's {:?}", panel.top(), card.top());
    for (name, b) in [("the dialog", card), ("the panel", panel)] {
        ensure!(inside(b, window), "{what}: {name} ({b:?}) goes past the window ({window:?})");
    }
    for key in ["go-live-sound", "go-live-advanced"] {
        let b = probes::bounds(key).with_context(|| format!("{what}: {key} isn't drawn"))?;
        ensure!(inside(b, panel), "{what}: {key} ({b:?}) isn't in the panel ({panel:?})");
    }
    for key in ["go-live-close", "go-live-start"] {
        let b = probes::bounds(key).with_context(|| format!("{what}: {key} isn't drawn"))?;
        ensure!(inside(b, card), "{what}: {key} ({b:?}) isn't in the dialog ({card:?})");
    }
    Ok(format!("dialog {:.0} × {:.0}, panel {:.0} × {:.0} beside it", f32::from(card.size.width), f32::from(card.size.height), f32::from(panel.size.width), f32::from(panel.size.height)))
}

/// One card (no panel), whole in the window; its header and footer drawn in it; each of `keys` in
/// it, wheeled into view in `scroller` (the body, or the grid layout's settings column) above the
/// footer; the header and footer didn't move meanwhile.
async fn one_card(cx: &TestCx, window: Bounds<Pixels>, scroller: &str, keys: &[&str], what: &str) -> Result<String> {
    ensure!(probes::bounds("go-live-options").is_none(), "{what}: the options panel is still drawn beside the dialog");
    let card = probes::bounds("go-live-card").context("the dialog isn't drawn")?;
    ensure!(inside(card, window), "{what}: the dialog ({card:?}) goes past the window ({window:?})");
    let close = probes::bounds("go-live-close").context("the dialog's ✕ isn't drawn")?;
    let start = probes::bounds("go-live-start").context("Go Live isn't drawn")?;
    for (name, b) in [("its ✕", close), ("Go Live", start)] {
        ensure!(inside(b, card), "{what}: {name} ({b:?}) isn't whole in the dialog ({card:?})");
    }
    let area = probes::bounds(scroller).with_context(|| format!("{what}: {scroller} isn't drawn"))?;
    // What the options must reach: inside the dialog, between the header and the footer.
    let top = close.bottom();
    let bottom = start.top() - gpui::px(14.);
    let mut wheels = 0;
    for key in keys {
        loop {
            let b = probes::bounds(key).with_context(|| format!("{what}: {key} isn't drawn"))?;
            ensure!(b.left() >= card.left() && b.right() <= card.right() + gpui::px(0.5), "{what}: {key} ({b:?}) is cut at the dialog's sides ({card:?})");
            if b.top() >= top && b.bottom() <= bottom {
                break;
            }
            ensure!(wheels < 30, "{what}: {key} ({b:?}) never scrolled into view between the header ({top:?}) and the footer ({bottom:?})");
            let dy = if b.bottom() > bottom { gpui::px(-120.) } else { gpui::px(120.) };
            let at = area.center();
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
            wheels += 1;
        }
    }
    let (close2, start2) = (probes::bounds("go-live-close").context("✕")?, probes::bounds("go-live-start").context("Go Live")?);
    ensure!(close2 == close && start2 == start, "{what}: the header or the footer moved while the body scrolled ({close:?} → {close2:?}, {start:?} → {start2:?})");
    Ok(format!(
        "one dialog {:.0} × {:.0} in the {:.0} × {:.0} window, the options in it ({wheels} wheel step(s) to the last), header and footer in place",
        f32::from(card.size.width),
        f32::from(card.size.height),
        f32::from(window.size.width),
        f32::from(window.size.height)
    ))
}

async fn check_layout(cx: TestCx, grid: bool) -> Result<()> {
    ensure!(crate::sources::supported() == grid, "the source grid is {}supported here", if crate::sources::supported() { "" } else { "not " });
    ready(&cx).await?;
    join(&cx, LOUNGE).await?;
    let (wide_w, wide_h) = if grid { (1400., 900.) } else { (1280., 800.) };
    resize_only(&cx, wide_w, wide_h).await?;
    click_probe(&cx, "dock-share").await?;
    wait_for(&cx, Duration::from_secs(5), "the Go Live dialog", |_| probes::flag_set("go-live-open")).await?;
    close_toasts(&cx)?;
    let result = async {
        let window = resize(&cx, wide_w, wide_h).await?;
        let said = beside(window, &format!("{wide_w} × {wide_h}"))?;
        cx.log(format_args!("{wide_w} × {wide_h} (visible {:.0} × {:.0}): {said}", f32::from(window.size.width), f32::from(window.size.height)));
        if grid {
            let window = resize(&cx, 1100., 800.).await?;
            let settings = probes::bounds("go-live-settings").context("1100 × 800: the settings column beside the grid isn't drawn")?;
            let card = probes::bounds("go-live-card").context("the dialog")?;
            ensure!(inside(settings, card), "1100 × 800: the settings column ({settings:?}) isn't in the dialog ({card:?})");
            ensure!(settings.right() >= card.right() - gpui::px(2.), "1100 × 800: the settings column isn't at the dialog's right ({settings:?} in {card:?})");
            let said = one_card(&cx, window, "go-live-settings", &["go-live-sound", "go-live-advanced"], "1100 × 800").await?;
            cx.log(format_args!("1100 × 800: the grid beside a {:.0} px settings column; {said}", f32::from(settings.size.width)));
        }
        let window = resize(&cx, 800., 600.).await?;
        let said = one_card(&cx, window, "go-live-card", &["go-live-sound", "go-live-advanced"], "800 × 600").await?;
        cx.log(format_args!("800 × 600: {said}"));
        let window = resize(&cx, wide_w, wide_h).await?;
        let said = beside(window, &format!("{wide_w} × {wide_h} again"))?;
        cx.log(format_args!("{wide_w} × {wide_h} again: {said}"));
        anyhow::Ok(())
    }
    .await;
    click_probe(&cx, "go-live-close").await?;
    wait_for(&cx, Duration::from_secs(5), "the dialog to close", |_| !probes::flag_set("go-live-open")).await?;
    result?;
    leave(&cx).await
}

/// The window at `w` × `h` (before the dialog opens).
async fn resize_only(cx: &TestCx, w: f32, h: f32) -> Result<()> {
    cx.update(move |window, _| window.resize(gpui::size(gpui::px(w), gpui::px(h))))?;
    cx.sleep(Duration::from_millis(500)).await;
    draw_pending(cx)
}
