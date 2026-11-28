//! `content-viewer-tools`: the image viewer's controls on Daily Gaming `#clips`' gallery (the
//! local stack, `perf2`): the gallery is exactly the clicked message's pictures; the fly-in and
//! the fly-out end with nothing drawn; End / Home; + / − / 0; the wheel zooms toward the pointer
//! (the picture's point under it stays there); R and the rotate button turn it a quarter; a press
//! on the minimap brings that point of the picture to the stage's centre; Ctrl+S and the save
//! button save the file the community stores (into the profile's download folder); on a link
//! picture, Open in browser asks for the page (recorded by the test, never opened).

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use decibell_harness::TestCx;
use decibell_model::live::transfers::DownloadState;
use gpui::{Modifiers, point, px};

use crate::selftests::{daily_gaming, model, open_channel, rest, wait_for};

fn view(cx: &TestCx) -> Result<(f32, f32, f32, i32)> {
    cx.update(|_, cx| crate::viewer::current_view(cx))?.context("the viewer isn't open")
}

/// Waits for the view to stop moving (a tween, a glide) and the frames to stop.
async fn still(cx: &TestCx) -> Result<()> {
    let mut trail = Vec::new();
    for _ in 0..60 {
        cx.settle().await?;
        let now = cx.update(|_, cx| (crate::viewer::current_picture_bounds(cx), crate::viewer::current_view(cx)))?;
        if now.0.is_some() && trail.last() == Some(&now) {
            return Ok(());
        }
        trail.push(now);
        cx.sleep(Duration::from_millis(40)).await;
    }
    trail.dedup();
    anyhow::bail!("the viewer never came to rest: {:?}", &trail[trail.len().saturating_sub(4)..])
}

/// Frames drawn over `span` with the pointer parked: 0 for a still viewer.
async fn drawn_over(cx: &TestCx, span: Duration) -> Result<u64> {
    let before = cx.frames()?;
    cx.sleep(span).await;
    Ok(cx.frames()?.since(before).drawn)
}

async fn press_probe(cx: &TestCx, key: &str) -> Result<()> {
    let k = key.to_string();
    wait_for(cx, Duration::from_secs(5), &format!("{key} on screen"), move |_| decibell_harness::probes::bounds(&k).is_some()).await?;
    let at = decibell_harness::probes::bounds(key).context("probe vanished")?.center();
    cx.mouse_move(at)?;
    cx.sleep(Duration::from_millis(60)).await;
    cx.click(at)
}

/// The community's stored file of attachment `id` in `#clips`.
fn stored(id: i64, filename: &str) -> PathBuf {
    let dev = std::env::var_os("DECIBELL_DEV_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache/decibell-dev"));
    dev.join(format!("run/communities/gaming/attachments/clips/{id}_{filename}"))
}

pub(crate) async fn check_viewer_tools(cx: TestCx) -> Result<()> {
    let (_, list) = open_channel(&cx, "clips").await?;
    rest(&cx, &list).await?;
    let gallery = cx.update(|_, cx| {
        list.update(cx, |l, cx| {
            let ids: Vec<i64> = l.row_tops(cx).into_iter().map(|(id, _, _)| id).collect();
            ids.into_iter().filter_map(|id| l.row(id)).map(|(m, _)| m).rfind(|m| m.attachments.iter().filter(|a| a.kind == decibell_attachments::AttachmentKind::Image).count() >= 2)
        })
    })?;
    let gallery = gallery.context("no gallery loaded in #clips")?;
    let gid = gallery.id;
    if !cx.update(|_, cx| list.read(cx).visible_ids().contains(&gid))? {
        cx.update(|_, cx| list.update(cx, |l, cx| l.jump_to_message(gid, cx)))?;
        rest(&cx, &list).await?;
    }
    // The message's pictures in position order: the gallery the viewer must hold, no more.
    let mut pictures: Vec<_> = gallery.attachments.iter().filter(|a| a.kind == decibell_attachments::AttachmentKind::Image && a.purged_at == 0).cloned().collect();
    pictures.sort_by_key(|a| a.position);
    let second = pictures.get(1).map(|a| a.id).context("a gallery of one")?;
    wait_for(&cx, Duration::from_secs(10), "the gallery's second tile", move |_| crate::probes::tile(second).is_some()).await?;
    let park = cx.update(|window, _| point(window.viewport_size().width - px(30.), px(70.)))?;
    let tile = crate::probes::tile(second).context("tile")?;
    cx.click(tile.center())?;
    wait_for(&cx, Duration::from_secs(5), "the viewer to open", |cx| model(cx).chat.viewer.read(cx).is_open()).await?;
    cx.mouse_move(park)?;
    still(&cx).await?;
    let (items, index) = cx.update(|_, cx| {
        let v = model(cx).chat.viewer.read(cx);
        (v.items.iter().filter_map(|i| i.attachment_id).collect::<Vec<_>>(), v.index)
    })?;
    let want: Vec<i64> = pictures.iter().map(|a| a.id).collect();
    ensure!(items == want && index == 1, "the viewer holds {items:?} at {index}, the clicked message's pictures are {want:?} (the second clicked)");
    let drawn = drawn_over(&cx, Duration::from_secs(1)).await?;
    cx.log(format_args!("opened on the second of the message's {} pictures, exactly them; 1 s after the fly-in: {drawn} frames", want.len()));
    ensure!(drawn == 0, "the viewer drew {drawn} frames at rest after the fly-in");

    // End / Home.
    cx.keystroke("end")?;
    still(&cx).await?;
    ensure!(cx.update(|_, cx| model(cx).chat.viewer.read(cx).index)? == want.len() - 1, "End: not the last picture");
    cx.keystroke("home")?;
    still(&cx).await?;
    ensure!(cx.update(|_, cx| model(cx).chat.viewer.read(cx).index)? == 0, "Home: not the first picture");
    // + / − / 0.
    let (fit, ..) = view(&cx)?;
    cx.keystroke("+")?;
    still(&cx).await?;
    let (bigger, ..) = view(&cx)?;
    cx.keystroke("-")?;
    still(&cx).await?;
    let (back, ..) = view(&cx)?;
    cx.keystroke("+")?;
    cx.keystroke("+")?;
    still(&cx).await?;
    cx.keystroke("0")?;
    still(&cx).await?;
    let (zero, x, y, _) = view(&cx)?;
    cx.log(format_args!("End / Home step to the ends; zoom {fit:.3} → + {bigger:.3} → − {back:.3}; + + then 0 → {zero:.3} at ({x}, {y})"));
    ensure!(bigger > fit + 1e-3 && (back - fit).abs() < 1e-3 && (zero - fit).abs() < 1e-3 && x == 0. && y == 0., "+ / − / 0 didn't zoom in, out and back to fit");

    // The wheel zooms toward the pointer where the picture overflows the stage (`zoomAt`; on an
    // axis where it fits it stays centred, `clampView`): from actual size, a small step off-centre
    // keeps the picture's point under the pointer.
    cx.keystroke("1")?;
    still(&cx).await?;
    let stage = cx.update(|_, cx| crate::viewer::current_stage(cx))?.context("the stage")?;
    let before = cx.update(|_, cx| crate::viewer::current_picture_bounds(cx))?.context("the picture")?;
    ensure!(before.size.width > stage.size.width && before.size.height > stage.size.height, "actual size doesn't overflow the stage: {before:?} in {stage:?}");
    let at = point(stage.center().x + px(90.), stage.center().y - px(50.));
    cx.mouse_move(at)?;
    cx.update(|window, cx| {
        window.dispatch_event(
            gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                position: at,
                delta: gpui::ScrollDelta::Pixels(point(px(0.), px(30.))),
                modifiers: Modifiers::default(),
                touch_phase: gpui::TouchPhase::Moved,
                source: Default::default(),
            }),
            cx,
        )
    })?;
    still(&cx).await?;
    let after = cx.update(|_, cx| crate::viewer::current_picture_bounds(cx))?.context("the picture")?;
    let fraction = |b: gpui::Bounds<gpui::Pixels>| (f32::from(at.x - b.left()) / f32::from(b.size.width), f32::from(at.y - b.top()) / f32::from(b.size.height));
    let (f0, f1) = (fraction(before), fraction(after));
    cx.log(format_args!("the wheel off-centre at actual size: {:.0} → {:.0} px wide, the pointer at ({:.4}, {:.4}) of the picture before, ({:.4}, {:.4}) after", f32::from(before.size.width), f32::from(after.size.width), f0.0, f0.1, f1.0, f1.1));
    ensure!(after.size.width > before.size.width + px(1.) && (f0.0 - f1.0).abs() < 0.002 && (f0.1 - f1.1).abs() < 0.002, "the wheel didn't zoom toward the pointer: {f0:?} → {f1:?}");
    cx.keystroke("0")?;
    still(&cx).await?;

    // R, then the rotate button: a quarter each, back to fit.
    cx.keystroke("r")?;
    still(&cx).await.context("after R")?;
    let (_, _, _, r1) = view(&cx)?;
    press_probe(&cx, "viewer-rotate").await?;
    // A tool's press is the tool's: the viewer stays open (the stage under it never sees it).
    cx.sleep(Duration::from_millis(100)).await;
    ensure!(cx.update(|_, cx| model(cx).chat.viewer.read(cx).is_open())?, "a press on the rotate button closed the viewer");
    cx.mouse_move(park)?;
    still(&cx).await.context("after the rotate button")?;
    let (_, _, _, r2) = view(&cx)?;
    ensure!(r1 == 90 && r2 == 180, "R then the rotate button: {r1}°, {r2}°");
    cx.keystroke("r")?;
    cx.keystroke("r")?;
    still(&cx).await.context("after R R")?;
    cx.log("R and the rotate button turned it a quarter each");

    // The minimap (at actual size): a press brings that point of the picture to the centre.
    cx.keystroke("1")?;
    still(&cx).await.context("at actual size for the minimap")?;
    let map = {
        wait_for(&cx, Duration::from_secs(3), "the minimap", |_| decibell_harness::probes::bounds("viewer-minimap").is_some()).await?;
        decibell_harness::probes::bounds("viewer-minimap").context("minimap")?
    };
    // Inside what the clamp lets the centre show at actual size (the picture always covers the
    // stage where it overflows, `clampView`): a point a little left of and below the middle.
    let (u0, v0) = (0.45, 0.55);
    let at = |u: f32, v: f32| point(map.left() + map.size.width * u, map.top() + map.size.height * v);
    let centre_of = |cx: &TestCx| -> Result<(f32, f32)> {
        let (picture, stage) = cx.update(|_, cx| (crate::viewer::current_picture_bounds(cx), crate::viewer::current_stage(cx)))?;
        let (picture, stage) = (picture.context("the picture")?, stage.context("the stage")?);
        let centre = stage.center();
        Ok((f32::from(centre.x - picture.left()) / f32::from(picture.size.width), f32::from(centre.y - picture.top()) / f32::from(picture.size.height)))
    };
    cx.mouse_move(at(u0, v0))?;
    cx.sleep(Duration::from_millis(60)).await;
    cx.mouse_down(at(u0, v0), 1, Modifiers::default())?;
    still(&cx).await.context("after the minimap's press")?;
    let (u, v) = centre_of(&cx)?;
    cx.log(format_args!("a press at the minimap's ({u0}, {v0}): the stage's centre is now at ({u:.3}, {v:.3}) of the picture"));
    ensure!((u - u0).abs() < 0.01 && (v - v0).abs() < 0.01, "the minimap's press: the centre shows ({u}, {v}) of the picture");
    // Held and dragged: the view follows (the renderer's pointer capture), then let go.
    let (u1, v1) = (0.56, 0.47);
    for step in 1..=5 {
        let t = step as f32 / 5.;
        cx.mouse_drag(at(u0 + (u1 - u0) * t, v0 + (v1 - v0) * t))?;
        cx.sleep(Duration::from_millis(20)).await;
    }
    cx.mouse_up(at(u1, v1))?;
    cx.mouse_move(park)?;
    still(&cx).await.context("after the minimap's drag")?;
    let (u, v) = centre_of(&cx)?;
    cx.log(format_args!("dragged in the minimap to ({u1}, {v1}): the centre at ({u:.3}, {v:.3}); still open: {}", cx.update(|_, cx| model(cx).chat.viewer.read(cx).is_open())?));
    ensure!((u - u1).abs() < 0.01 && (v - v1).abs() < 0.01, "the minimap's drag: the centre shows ({u}, {v}) of the picture");
    ensure!(cx.update(|_, cx| model(cx).chat.viewer.read(cx).is_open())?, "the minimap's drag closed the viewer");
    cx.keystroke("0")?;
    still(&cx).await?;

    // Ctrl+S and the save button: the picture as the community stores it, in the download folder.
    let folder = PathBuf::from(std::env::var_os("DECIBELL_USER_DATA_DIR").context("no profile")?).join("viewer-saves");
    std::fs::create_dir_all(&folder)?;
    let f = folder.to_string_lossy().into_owned();
    cx.update(move |_, cx| actions_dir(f, cx))?;
    let first = pictures.first().context("no picture")?.clone();
    let first_id = first.id;
    let reference = std::fs::read(stored(first.id, &first.filename)).with_context(|| format!("the community's stored {}", first.filename))?;
    let rows = |cx: &gpui::App| model(cx).live.transfers.read(cx).downloads().iter().filter(|d| d.attachment_id == first_id).cloned().collect::<Vec<_>>();
    cx.keystroke("ctrl-s")?;
    wait_for(&cx, Duration::from_secs(20), "Ctrl+S's download", move |cx| rows(cx).iter().any(|d| d.state == DownloadState::Done)).await?;
    press_probe(&cx, "viewer-save").await?;
    cx.mouse_move(park)?;
    wait_for(&cx, Duration::from_secs(20), "the save button's download", move |cx| rows(cx).iter().filter(|d| d.state == DownloadState::Done).count() == 2).await?;
    let saved: Vec<PathBuf> = std::fs::read_dir(&folder)?.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    ensure!(saved.len() == 2 && saved.iter().all(|p| std::fs::read(p).is_ok_and(|b| b == reference)), "the saved files {saved:?} aren't the stored picture");
    cx.log(format_args!("Ctrl+S and the save button: {} and {}, each the {} bytes the community stores", saved[0].display(), saved[1].display(), reference.len()));
    let ids: Vec<String> = cx.update(|_, cx| rows(cx).into_iter().map(|d| d.id).collect())?;
    for path in &saved {
        std::fs::remove_file(path)?;
    }
    cx.update(|_, cx| {
        if let Some(control) = model(cx).live.transfers.read(cx).control() {
            control.remove(&ids);
        }
    })?;
    let _ = std::fs::remove_dir(&folder);

    // The fly-out: closed, nothing drawn after.
    cx.keystroke("escape")?;
    wait_for(&cx, Duration::from_secs(3), "the viewer to close", |cx| !model(cx).chat.viewer.read(cx).is_open()).await?;
    cx.mouse_move(park)?;
    for _ in 0..50 {
        cx.settle().await?;
        if cx.update(|_, cx| crate::viewer::current_view(cx).is_none())? {
            break;
        }
        cx.sleep(Duration::from_millis(40)).await;
    }
    let drawn = drawn_over(&cx, Duration::from_secs(1)).await?;
    cx.log(format_args!("closed with Esc; 1 s after the fly-out: {drawn} frames"));
    ensure!(drawn == 0, "the window drew {drawn} frames at rest after the fly-out");

    // A link picture: Open in browser asks for its page (recorded, not opened).
    let opened: std::rc::Rc<std::cell::RefCell<Vec<String>>> = std::rc::Rc::default();
    let record = opened.clone();
    cx.update(move |_, cx| cx.set_global(decibell_ui::ExternalOpener(std::rc::Rc::new(move |url: &str, _: &mut gpui::App| record.borrow_mut().push(url.to_string())))))?;
    let message = cx.update(|_, cx| list.read(cx).row(gid).map(|(m, _)| m))?.context("the gallery's row")?;
    let list_id = list.entity_id();
    cx.update(move |window, cx| {
        let size = window.viewport_size();
        crate::viewer::open_link(
            crate::viewer::LinkOpen {
                key: "link:test".into(),
                url: "https://example.invalid/picture.png".into(),
                page_url: "https://example.invalid/page".into(),
                filename: "picture.png".into(),
                size: (640, 360),
                server: Some(daily_gaming()),
                message,
                bounds: gpui::Bounds::new(point(size.width / 2. - px(80.), size.height / 2. - px(45.)), gpui::size(px(160.), px(90.))),
                list: list_id,
            },
            cx,
        )
    })?;
    wait_for(&cx, Duration::from_secs(5), "the viewer on the link picture", |cx| model(cx).chat.viewer.read(cx).is_open()).await?;
    still(&cx).await?;
    press_probe(&cx, "viewer-open").await?;
    let asked = opened.borrow().clone();
    ensure!(asked == ["https://example.invalid/page"], "Open in browser asked for {asked:?}");
    cx.log("a link picture: Open in browser asked for its page (recorded)");
    cx.keystroke("escape")?;
    wait_for(&cx, Duration::from_secs(3), "the viewer to close", |cx| !model(cx).chat.viewer.read(cx).is_open()).await?;
    Ok(())
}

fn actions_dir(folder: String, cx: &mut gpui::App) {
    decibell_model::actions::transfers::set_download_dir(folder, cx);
}
