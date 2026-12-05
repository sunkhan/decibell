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

// ── content-viewer-too-large ────────────────────────────────────────────────────────────────

/// A PNG of a few dozen bytes whose `IHDR` claims `w × h` (its CRC right, its pixels a 1 × 1
/// picture's): a header over the caps, as a 108 MP photo's is, at a test's cost.
fn png_claiming(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::new();
    image::RgbImage::from_pixel(1, 1, image::Rgb([90, 120, 150])).write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).expect("a PNG");
    out[16..20].copy_from_slice(&w.to_be_bytes());
    out[20..24].copy_from_slice(&h.to_be_bytes());
    let mut crc = !0u32;
    for &b in &out[12..29] {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    out[29..33].copy_from_slice(&(!crc).to_be_bytes());
    out
}

/// A real picture for the thumbnails (what the sender's client made them from).
fn thumbnail_source() -> Vec<u8> {
    let img = image::RgbImage::from_fn(1400, 1400, |x, y| {
        let ring = (((x as f32 - 700.).hypot(y as f32 - 700.) / 70.) as u32 % 2) as u8;
        image::Rgb([(x * 255 / 1400) as u8, (y * 255 / 1400) as u8, 60 + ring * 150])
    });
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).expect("a PNG");
    out
}

const DECLARED_NAME: &str = "selftest-too-large.png";
const LYING_NAME: &str = "selftest-says-small.png";

fn fetches_of(source: &crate::pictures::Source, cx: &gpui::App) -> usize {
    cx.try_global::<crate::pictures::FetchLog>().map_or(0, |log| log.sources.borrow().iter().filter(|s| *s == source).count())
}

/// Owner decision a14 (2026-12-05), as `perf2` in Daily Gaming `#off-topic` (the local stack):
/// one message with two pictures whose original is a few dozen bytes of PNG claiming 9000 × 9000
/// (67 MP over the cap), each with real thumbnails: the first declares 9000 × 9000, the second
/// declares 1400 × 1400 and its header says otherwise. For each, in the viewer: the header says
/// "Too large to show at full size" with "Save original", no Retry and no "Loading original"; the
/// stage shows the thumbnail; the first's original is never fetched before Save, the second's once
/// (its header refused) and never again; zoom to actual size and past it, and Rotate, fetch and
/// decode nothing; Copy image says "Too large to copy; save it instead" and copies nothing; Save
/// original and Ctrl+S write the original byte for byte. The message is deleted again.
pub(crate) async fn check_viewer_too_large(cx: TestCx) -> Result<()> {
    use crate::pictures::FetchLog;
    use decibell_attachments::upload::{PreparedUpload, UploadSource};
    let (channel, list) = open_channel(&cx, "off-topic").await?;
    rest(&cx, &list).await?;
    cx.update(|_, cx| {
        cx.set_global(FetchLog::default());
        cx.set_global(crate::actions::ClipboardSink { capture: true, ..Default::default() });
    })?;
    for key in ["viewer-retry", "viewer-loading", "viewer-too-large", "viewer-save-original"] {
        decibell_harness::probes::forget(key);
    }
    // The two pictures: thumbnails made by the client's own uploader from a real picture, the
    // original swapped for the header that claims 9000 × 9000.
    let original = png_claiming(9000, 9000);
    let service = cx.update(|_, cx| model(cx).chat.composer.read(cx).service().clone())?;
    let prepare = cx.update(|_, cx| service.prepare(UploadSource::Memory { name: "thumbs.png".into(), mime: "image/png".into(), data: bytes::Bytes::from(thumbnail_source()) }, cx))?;
    let made = prepare.await.map_err(|e| anyhow::anyhow!("preparing the thumbnails: {e}"))?;
    ensure!(made.thumbnails.len() == 3 && !made.placeholder.is_empty(), "the uploader made {} thumbnails", made.thumbnails.len());
    let picture = |name: &str, (width, height): (u32, u32)| PreparedUpload {
        source: UploadSource::Memory { name: name.into(), mime: "image/png".into(), data: bytes::Bytes::from(original.clone()) },
        name: name.into(),
        size: original.len() as u64,
        width,
        height,
        ..made.clone()
    };
    let (declared, lying) = (picture(DECLARED_NAME, (9000, 9000)), picture(LYING_NAME, (1400, 1400)));
    let newest = cx.update(|_, cx| list.read(cx).visible_ids().last().copied().unwrap_or(0))?;
    let ch = channel.clone();
    cx.update(move |_, cx| -> Result<()> {
        model(cx).chat.composer.update(cx, |c, cx| -> Result<()> {
            c.add(daily_gaming(), ch.clone(), declared, false, cx).map_err(|e| anyhow::anyhow!(e))?;
            c.add(daily_gaming(), ch, lying, false, cx).map_err(|e| anyhow::anyhow!(e))?;
            Ok(())
        })
    })??;
    cx.update(|_, cx| decibell_model::actions::chat::send_message(daily_gaming(), channel.clone(), "", 0, cx))?;
    let l = list.clone();
    let find = move |cx: &gpui::App| {
        let l = l.read(cx);
        l.visible_ids().into_iter().filter(|id| *id > newest).find_map(|id| l.row(id).map(|(m, _)| m).filter(|m| m.attachments.iter().any(|a| &*a.filename == DECLARED_NAME)))
    };
    let f = find.clone();
    wait_for(&cx, Duration::from_secs(30), "the message's echo", move |cx| f(cx).is_some()).await?;
    let message = cx.update(move |_, cx| find(cx))?.context("the message")?;
    cx.log(format_args!("posted message {} with {} pictures, each original {} bytes claiming 9000 × 9000", message.id, message.attachments.len(), original.len()));
    let result = too_large_checks(&cx, &list, &message, &original).await;
    // Deleted whatever happened.
    cx.update(|_, cx| {
        model(cx).chat.viewer.update(cx, |v, cx| v.close(cx));
        decibell_model::actions::chat::delete_message(daily_gaming(), channel.clone(), message.id, cx)
    })?;
    let (l, id) = (list.clone(), message.id);
    wait_for(&cx, Duration::from_secs(15), "the message to go", move |cx| l.read(cx).row(id).is_none()).await?;
    cx.log(format_args!("deleted message {}", message.id));
    result
}

async fn too_large_checks(cx: &TestCx, list: &gpui::Entity<decibell_chat::MessageList>, message: &decibell_model::chat::Message, original: &[u8]) -> Result<()> {
    use crate::pictures::{Pictures, Source};
    // By name: the two uploads run side by side, and the message orders them as they ended.
    let named = |name: &str| message.attachments.iter().find(|a| &*a.filename == name).cloned();
    let (a, b) = (named(DECLARED_NAME).context("no declared picture")?, named(LYING_NAME).context("no lying picture")?);
    ensure!((a.width, a.height) == (9000, 9000) && (b.width, b.height) == (1400, 1400), "the message's pictures: {a:?} / {b:?}");
    let server = daily_gaming().wire();
    let original_of = |id: i64| Source::Attachment { server: server.clone().into(), id, thumb: 0 };
    let (orig_a, orig_b) = (original_of(a.id), original_of(b.id));
    if !cx.update(|_, cx| list.read(cx).visible_ids().contains(&message.id))? {
        cx.update(|_, cx| list.update(cx, |l, cx| l.jump_to_message(message.id, cx)))?;
        rest(cx, list).await?;
    }
    let a_id = a.id;
    wait_for(cx, Duration::from_secs(10), "the first picture's tile", move |_| crate::probes::tile(a_id).is_some()).await?;
    let park = cx.update(|window, _| point(window.viewport_size().width - px(30.), px(70.)))?;
    let tile = crate::probes::tile(a.id).context("tile")?;
    cx.click(tile.center())?;
    wait_for(cx, Duration::from_secs(5), "the viewer to open", |cx| model(cx).chat.viewer.read(cx).is_open()).await?;
    cx.mouse_move(park)?;
    still(cx).await?;

    // ── The first: declared over the caps. ──
    let shows = |what: &'static str| async move {
        let message = crate::viewer::TOO_LARGE_MESSAGE;
        wait_for(cx, Duration::from_secs(10), &format!("{what}: the too-large line and the thumbnail"), move |cx| {
            decibell_harness::probes::text_of("viewer-too-large").as_deref() == Some(message)
                && decibell_harness::probes::bounds("viewer-save-original").is_some()
                && crate::viewer::current_stage_picture(cx) == Some("preview")
        })
        .await?;
        // Past the 400 ms after which "Loading original" would show: neither it nor Retry was drawn.
        cx.sleep(Duration::from_millis(700)).await;
        cx.settle().await?;
        let (retry, loading) = (decibell_harness::probes::bounds("viewer-retry"), decibell_harness::probes::bounds("viewer-loading"));
        ensure!(retry.is_none() && loading.is_none(), "{what}: Retry drawn at {retry:?}, Loading original at {loading:?}");
        anyhow::Ok(())
    };
    shows("declared 9000 × 9000").await?;
    let fetched_a = cx.update(|_, cx| fetches_of(&orig_a, cx))?;
    // Its neighbour declares 1400 × 1400: its original is fetched ahead of a step, and its header
    // refused (the pipeline's probe).
    let ob = orig_b.clone();
    wait_for(cx, Duration::from_secs(10), "the second picture's original refused by its header", move |cx| Pictures::global(cx).is_some_and(|p| p.read(cx).is_too_large(&ob))).await?;
    cx.log(format_args!(
        "the first: \"{}\" and Save original, the thumbnail on the stage, no Retry, no spinner; its original fetched {fetched_a} times; the second's refused by its header after {} fetch",
        crate::viewer::TOO_LARGE_MESSAGE,
        cx.update(|_, cx| fetches_of(&orig_b, cx))?
    ));
    ensure!(fetched_a == 0, "the original declared too large was fetched {fetched_a} times");
    zoom_and_turn(cx, "the first", &[&orig_a, &orig_b], park).await?;
    copy_refused(cx, "the first").await?;

    // Save original: what the Save tool does, the file as stored.
    let folder = PathBuf::from(std::env::var_os("DECIBELL_USER_DATA_DIR").context("no profile")?).join("viewer-too-large-saves");
    std::fs::create_dir_all(&folder)?;
    let f = folder.to_string_lossy().into_owned();
    cx.update(move |_, cx| actions_dir(f, cx))?;
    let (ids, b_id) = ([a.id, b.id], b.id);
    let rows = move |cx: &gpui::App| model(cx).live.transfers.read(cx).downloads().iter().filter(|d| ids.contains(&d.attachment_id)).cloned().collect::<Vec<_>>();
    press_probe(cx, "viewer-save-original").await?;
    cx.mouse_move(park)?;
    wait_for(cx, Duration::from_secs(20), "Save original's download", move |cx| rows(cx).iter().any(|d| d.attachment_id == a_id && d.state == DownloadState::Done)).await?;
    ensure!(cx.update(|_, cx| model(cx).chat.viewer.read(cx).is_open())?, "Save original closed the viewer");
    ensure!(cx.update(|_, cx| fetches_of(&orig_a, cx))? == 0, "the original was fetched for viewing after all");

    // ── The second: declares 1400 × 1400, its header says 9000 × 9000. ──
    decibell_harness::probes::forget("viewer-too-large");
    decibell_harness::probes::forget("viewer-save-original");
    let (index, at_b) = cx.update(move |_, cx| {
        let v = model(cx).chat.viewer.read(cx);
        (v.index, v.items.iter().position(|i| i.attachment_id == Some(b_id)))
    })?;
    let at_b = at_b.context("the second picture isn't in the viewer's gallery")?;
    cx.keystroke(if at_b > index { "right" } else { "left" })?;
    still(cx).await?;
    ensure!(cx.update(|_, cx| model(cx).chat.viewer.read(cx).index)? == at_b, "not on the second picture");
    shows("declared 1400 × 1400, 9000 × 9000 by its header").await?;
    zoom_and_turn(cx, "the second", &[&orig_a, &orig_b], park).await?;
    let fetched_b = cx.update(|_, cx| fetches_of(&orig_b, cx))?;
    ensure!(fetched_b == 1, "the second's original was fetched {fetched_b} times (once, for its header)");
    copy_refused(cx, "the second").await?;
    cx.keystroke("ctrl-s")?;
    wait_for(cx, Duration::from_secs(20), "Ctrl+S's download", move |cx| rows(cx).iter().any(|d| d.attachment_id == b_id && d.state == DownloadState::Done)).await?;

    // Both saved files are the original, byte for byte.
    let saved: Vec<PathBuf> = std::fs::read_dir(&folder)?.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    let same = saved.iter().filter(|p| std::fs::read(p).is_ok_and(|bytes| bytes == original)).count();
    cx.log(format_args!("Save original and Ctrl+S: {} files, {same} of them the {} bytes sent", saved.len(), original.len()));
    let remove: Vec<String> = cx.update(move |_, cx| rows(cx).into_iter().map(|d| d.id).collect())?;
    for path in &saved {
        std::fs::remove_file(path)?;
    }
    let _ = std::fs::remove_dir(&folder);
    cx.update(|_, cx| {
        if let Some(control) = model(cx).live.transfers.read(cx).control() {
            control.remove(&remove);
        }
    })?;
    ensure!(saved.len() == 2 && same == 2, "the saved files {saved:?} aren't the original");
    cx.keystroke("escape")?;
    wait_for(cx, Duration::from_secs(3), "the viewer to close", |cx| !model(cx).chat.viewer.read(cx).is_open()).await?;
    Ok(())
}

/// Zoomed to actual size and past it (a picture 9000 px wide: far past its thumbnail), panned,
/// turned twice by R and once by the button: the thumbnail is magnified and turned, and nothing
/// is fetched or decoded (no detail render, no full decode), and the viewer rests (no frame drawn).
async fn zoom_and_turn(cx: &TestCx, what: &str, originals: &[&crate::pictures::Source], park: gpui::Point<gpui::Pixels>) -> Result<()> {
    use crate::pictures::Pictures;
    let count = |cx: &TestCx| -> Result<(Vec<usize>, u64, usize)> {
        cx.update(|_, cx| {
            let fetched = originals.iter().map(|s| fetches_of(s, cx)).collect();
            let log = cx.try_global::<crate::pictures::FetchLog>().map_or(0, |l| l.sources.borrow().len());
            (fetched, Pictures::global(cx).map_or(0, |p| p.read(cx).stats.decoded), log)
        })
    };
    let before = count(cx)?;
    let (fit, ..) = view(cx)?;
    cx.keystroke("1")?;
    still(cx).await?;
    cx.keystroke("+")?;
    cx.keystroke("+")?;
    still(cx).await?;
    let (zoomed, ..) = view(cx)?;
    // A drag pans the magnified thumbnail.
    let stage = cx.update(|_, cx| crate::viewer::current_stage(cx))?.context("the stage")?;
    let centre = stage.center();
    cx.mouse_down(centre, 1, Modifiers::default())?;
    for step in 1..=6 {
        cx.mouse_drag(point(centre.x - px(25. * step as f32), centre.y - px(10. * step as f32)))?;
    }
    cx.mouse_up(point(centre.x - px(150.), centre.y - px(60.)))?;
    cx.mouse_move(park)?;
    still(cx).await?;
    let (_, px_, py_, _) = view(cx)?;
    cx.keystroke("r")?;
    still(cx).await?;
    press_probe(cx, "viewer-rotate").await?;
    cx.mouse_move(park)?;
    still(cx).await?;
    let (_, _, _, rot) = view(cx)?;
    let renders = cx.update(|_, cx| crate::viewer::current_renders(cx))?.context("the viewer")?;
    let shown = cx.update(|_, cx| crate::viewer::current_stage_picture(cx))?;
    let drawn = drawn_over(cx, Duration::from_secs(1)).await?;
    let after = count(cx)?;
    cx.log(format_args!(
        "{what}: zoom {fit:.3} → {zoomed:.2}, panned to ({px_:.0}, {py_:.0}), turned to {rot}°: the stage shows the {}, renders (detail, detail job, full decode, turned) {renders:?}; originals fetched {:?} → {:?}, decodes {} → {}, fetches {} → {}; {drawn} frames in 1 s at rest",
        shown.unwrap_or("?"),
        before.0,
        after.0,
        before.1,
        after.1,
        before.2,
        after.2
    ));
    ensure!(zoomed > 0.9 && zoomed > fit * 2. && rot == 180, "{what}: zoom {zoomed} from {fit}, turned {rot}°");
    ensure!(shown == Some("preview"), "{what}: the stage shows {shown:?}");
    ensure!(!renders.0 && !renders.1 && !renders.2 && renders.3, "{what}: renders {renders:?} (a detail or full decode of the original, or no turned thumbnail)");
    ensure!(after == before, "{what}: zoom and rotate fetched or decoded: {before:?} → {after:?}");
    ensure!(drawn == 0, "{what}: {drawn} frames at rest");
    // Back to fit, unturned.
    cx.keystroke("r")?;
    cx.keystroke("r")?;
    cx.keystroke("0")?;
    still(cx).await?;
    Ok(())
}

/// Copy image (Ctrl+C) on a picture too large to show: the toast, nothing on the clipboard.
async fn copy_refused(cx: &TestCx, what: &str) -> Result<()> {
    let refused = |cx: &gpui::App| {
        model(cx).toasts.read(cx).toasts().iter().filter(|t| &*t.title == "Copy failed" && t.body.as_deref() == Some(crate::actions::TOO_LARGE_TO_COPY)).count()
    };
    let before = cx.update(|_, cx| refused(cx))?;
    cx.keystroke("ctrl-c")?;
    wait_for(cx, Duration::from_secs(10), &format!("{what}: Copy image's toast"), move |cx| refused(cx) > before).await?;
    let copied = cx.update(|_, cx| cx.try_global::<crate::actions::ClipboardSink>().map_or(0, |s| s.captured.borrow().len()))?;
    let wrong = cx.update(|_, cx| model(cx).toasts.read(cx).toasts().iter().any(|t| t.body.as_deref() == Some("Not an image")))?;
    cx.log(format_args!("{what}: Copy image said \"Copy failed: {}\"; {copied} items on the clipboard", crate::actions::TOO_LARGE_TO_COPY));
    ensure!(copied == 0 && !wrong, "{what}: {copied} items copied, \"Not an image\" shown: {wrong}");
    Ok(())
}
