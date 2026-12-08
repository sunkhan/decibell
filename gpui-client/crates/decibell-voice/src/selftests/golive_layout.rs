//! Go Live's single-card modal layout across window sizes: Launch view (compact prompt or
//! Windows source grid) and Stream settings sub-view stay wholly inside the window with fixed
//! header/footer and scrollable settings body at both large and 800 × 600 minimum sizes.

use std::time::Duration;

use super::*;

pub(super) fn tests() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: "voice-golive-layout",
            about: "the Go Live dialog (system picker): Launch view and Stream settings sub-view fit inside 1280 × 800 and 800 × 600 with nothing clipped",
            run: |cx| Box::pin(parent(cx, "voice-golive-layout")),
        },
        SelfTest {
            name: "voice-golive-layout-grid",
            about: "the Go Live dialog with the in-app source grid (Windows fixture): Launch grid and Stream settings sub-view fit inside 1400 × 900 and 800 × 600",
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

const PARTS: [&str; 9] = [
    "go-live-card",
    "go-live-close",
    "go-live-start",
    "go-live-open-settings",
    "go-live-back",
    "go-live-sound",
    "go-live-advanced",
    "go-live-advanced-panel",
    "go-live-settings",
];

fn inside(inner: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
    let slack = gpui::px(0.5);
    inner.left() >= outer.left() - slack
        && inner.right() <= outer.right() + slack
        && inner.top() >= outer.top() - slack
        && inner.bottom() <= outer.bottom() + slack
}

fn window_bounds(cx: &TestCx) -> Result<Bounds<Pixels>> {
    cx.update(|window, cx| decibell_ui::visible_window_bounds(window, cx))
}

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
        ensure!(
            started.elapsed() < Duration::from_secs(8),
            "the window never settled at {w} × {h} (it shows {:?}; the dialog drawn: {})",
            v.size,
            probes::bounds("go-live-card").is_some()
        );
    }
}

fn verify_launch(window: Bounds<Pixels>, grid: bool, what: &str) -> Result<String> {
    let card = probes::bounds("go-live-card").context("the dialog isn't drawn")?;
    ensure!(inside(card, window), "{what}: the dialog ({card:?}) goes past the window ({window:?})");
    let close = probes::bounds("go-live-close").context("the dialog's ✕ isn't drawn")?;
    let settings = probes::bounds("go-live-open-settings").context("Settings button isn't drawn")?;
    ensure!(inside(close, card) && inside(settings, card), "{what}: header/footer controls clipped");
    if !grid {
        let start = probes::bounds("go-live-start").context("Go Live isn't drawn")?;
        ensure!(inside(start, card), "{what}: Go Live ({start:?}) isn't inside the dialog ({card:?})");
    }
    Ok(format!("launch {:.0} × {:.0}", f32::from(card.size.width), f32::from(card.size.height)))
}

async fn verify_settings(cx: &TestCx, window: Bounds<Pixels>, what: &str) -> Result<String> {
    let card = probes::bounds("go-live-card").context("the settings card isn't drawn")?;
    ensure!(inside(card, window), "{what}: settings card ({card:?}) goes past window ({window:?})");
    let close = probes::bounds("go-live-close").context("✕ isn't drawn")?;
    let back = probes::bounds("go-live-back").context("Back isn't drawn")?;
    ensure!(inside(close, card) && inside(back, card), "{what}: settings header clipped");
    let area = probes::bounds("go-live-settings").context("settings body isn't drawn")?;
    for key in ["go-live-sound", "go-live-advanced"] {
        let mut wheels = 0;
        loop {
            let b = probes::bounds(key).with_context(|| format!("{what}: {key} isn't drawn"))?;
            if b.top() >= area.top() && b.bottom() <= area.bottom() + gpui::px(1.) {
                break;
            }
            ensure!(wheels < 20, "{what}: {key} never scrolled into view");
            let dy = if b.bottom() > area.bottom() { gpui::px(-120.) } else { gpui::px(120.) };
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
    Ok(format!("settings {:.0} × {:.0}", f32::from(card.size.width), f32::from(card.size.height)))
}

async fn check_layout(cx: TestCx, grid: bool) -> Result<()> {
    ensure!(crate::sources::supported() == grid, "the source grid is {}supported here", if crate::sources::supported() { "" } else { "not " });
    ready(&cx).await?;
    cx.update(|_, cx| actions::voice::update_stream_settings(|st| st.advanced_open = false, cx))?;
    join(&cx, LOUNGE).await?;
    let (wide_w, wide_h) = if grid { (1400., 900.) } else { (1280., 800.) };
    resize_only(&cx, wide_w, wide_h).await?;
    click_probe(&cx, "dock-share").await?;
    wait_for(&cx, Duration::from_secs(5), "the Go Live dialog", |_| probes::flag_set("go-live-open")).await?;
    close_toasts(&cx)?;
    let result = async {
        let window = resize(&cx, wide_w, wide_h).await?;
        cx.log(format_args!("{wide_w} × {wide_h}: {}", verify_launch(window, grid, "wide launch")?));
        click_probe(&cx, "go-live-open-settings").await?;
        wait_probe(&cx, "go-live-sound").await?;
        cx.sleep(Duration::from_millis(320)).await;
        settle_drawn(&cx).await?;
        cx.log(format_args!("{wide_w} × {wide_h}: {}", verify_settings(&cx, window, "wide settings").await?));
        let collapsed_w = f32::from(probes::bounds("go-live-card").context("collapsed settings card")?.size.width);
        click_probe(&cx, "go-live-advanced").await?;
        wait_probe(&cx, "go-live-advanced-panel").await?;
        cx.sleep(Duration::from_millis(320)).await;
        settle_drawn(&cx).await?;
        let expanded_card = probes::bounds("go-live-card").context("expanded settings card")?;
        let adv_panel = probes::bounds("go-live-advanced-panel").context("advanced panel")?;
        let left_area = probes::bounds("go-live-settings").context("settings body")?;
        ensure!(
            f32::from(expanded_card.size.width) > collapsed_w + 100.,
            "wide advanced: card should extend horizontally ({collapsed_w:.0} -> {:.0})",
            f32::from(expanded_card.size.width)
        );
        ensure!(adv_panel.left() >= left_area.right() - gpui::px(1.), "wide advanced: panel should sit to the right of settings");
        ensure!(inside(expanded_card, window) && inside(adv_panel, expanded_card), "wide advanced: overflows window/card");
        cx.log(format_args!(
            "{wide_w} × {wide_h}: advanced {:.0} × {:.0}",
            f32::from(expanded_card.size.width),
            f32::from(expanded_card.size.height)
        ));
        let narrow = resize(&cx, 800., 600.).await?;
        cx.log(format_args!("800 × 600: {}", verify_settings(&cx, narrow, "narrow settings + advanced").await?));
        click_probe(&cx, "go-live-advanced").await?;
        cx.sleep(Duration::from_millis(320)).await;
        settle_drawn(&cx).await?;
        cx.log(format_args!("800 × 600: {}", verify_settings(&cx, narrow, "narrow settings").await?));
        click_probe(&cx, "go-live-back").await?;
        wait_probe(&cx, "go-live-open-settings").await?;
        cx.sleep(Duration::from_millis(320)).await;
        settle_drawn(&cx).await?;
        cx.log(format_args!("800 × 600: {}", verify_launch(narrow, grid, "narrow launch")?));
        anyhow::Ok(())
    }
    .await;
    click_probe(&cx, "go-live-close").await?;
    wait_for(&cx, Duration::from_secs(5), "the dialog to close", |_| !probes::flag_set("go-live-open")).await?;
    result?;
    leave(&cx).await
}

async fn resize_only(cx: &TestCx, w: f32, h: f32) -> Result<()> {
    cx.update(move |window, _| window.resize(gpui::size(gpui::px(w), gpui::px(h))))?;
    let started = Instant::now();
    loop {
        cx.sleep(Duration::from_millis(80)).await;
        let v = window_bounds(cx)?;
        if (f32::from(v.size.width) - w).abs() <= 64. && (f32::from(v.size.height) - h).abs() <= 64. {
            return Ok(());
        }
        ensure!(started.elapsed() < Duration::from_secs(5), "the window didn't reach {w} × {h} (at {:?})", v.size);
    }
}
