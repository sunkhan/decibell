//! The shared image cache in the real window (audit 2: D-25, A-6, A-7, B-10): each self-test opens
//! a window of its own with a fixture view and the process's shared cache, real platform, real
//! frame loop.
//!
//! - `image-cache-rest`: a view draws more pictures than the 24 MiB budget holds at once (110
//!   avatar-sized pictures, 27.5 MiB) beside a cached pane with a picture of its own. Once decoded,
//!   nothing draws and nothing decodes at rest (each finished decode used to evict a picture drawn
//!   earlier in the same frame: a decode / draw loop that never rested); every picture stays
//!   resident while drawn, the cache over budget for as long as they are; when the view lets them
//!   go the cache trims back to its budget without a frame, and the pane keeps its picture.
//! - `avatar-letter-while-decoding`: a loaded avatar shows its letter in the frames GPUI spends
//!   decoding the picture (its first show, and again after the cache dropped it), never an empty
//!   spot (`UserAvatar`'s probe keeps what each render drew, in order: sampling the last one after
//!   each frame missed the letter when two frames came between two samples, audit 2, L-8).

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use decibell_common::{UserAvatar, shared_image_cache};
use decibell_harness::{SelfTest, TestCx, probes};
use decibell_model::Model;
use decibell_ui::ActiveTheme as _;
use gpui::{
    AnyView, AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, Image, ImageFormat, ImageSource, IntoElement,
    Render, StyleRefinement, TitlebarOptions, Window, WindowBounds, WindowOptions, div, img, prelude::*, px, size,
};

pub fn selftests() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: "image-cache-rest",
            about: "110 avatar-sized pictures (27.5 MiB) in one view beside a cached pane: decoded once, then 0 frames and 0 decodes at rest, all resident while drawn; let go, the cache trims to its 24 MiB at rest and the pane keeps its picture",
            run: |cx| Box::pin(cache_rest(cx)),
        },
        SelfTest {
            name: "avatar-letter-while-decoding",
            about: "a loaded avatar draws its letter while GPUI decodes its picture (first show, and after the cache dropped it), then the picture: no frame with an empty spot",
            run: |cx| Box::pin(letter_while_decoding(cx)),
        },
    ]
}

/// A distinct 256 x 256 PNG (an avatar's decoded size: 256 KiB).
fn picture_png(seed: u32) -> Arc<Image> {
    let pixels = image::RgbaImage::from_fn(256, 256, |x, y| {
        image::Rgba([(x + seed * 7) as u8, (y + seed * 13) as u8, (seed * 29) as u8, 0xff])
    });
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(pixels)
        .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
        .expect("encoding a PNG in memory");
    Arc::new(Image::from_bytes(ImageFormat::Png, bytes))
}

fn avatar_jpeg(seed: u8) -> Vec<u8> {
    let pixels = image::RgbImage::from_fn(256, 256, |x, y| image::Rgb([seed, (x / 2) as u8, (y / 2) as u8]));
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgb8(pixels)
        .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Jpeg)
        .expect("encoding a JPEG in memory");
    bytes
}

/// The window's content under a plain themed root.
struct Root {
    content: AnyView,
}

impl Render for Root {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().bg(cx.theme().color_bg_primary).child(self.content.clone())
    }
}

fn open(cx: &TestCx, build: impl FnOnce(&mut Window, &mut App) -> AnyView + 'static) -> Result<TestCx> {
    let handle = cx.app().update(|cx| -> Result<AnyWindowHandle> {
        let bounds = Bounds::centered(None, decibell_ui::outer_window_size(size(px(1280.), px(800.))), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some("Decibell image cache test".into()), appears_transparent: true, traffic_light_position: None }),
            app_id: Some("decibell".into()),
            ..Default::default()
        };
        let window = cx.open_window(options, |window, cx| {
            let content = build(window, cx);
            cx.new(|_| Root { content })
        })?;
        Ok(window.into())
    })?;
    Ok(TestCx::new(cx.app().clone(), handle))
}

fn close(cx: &TestCx) {
    let _ = cx.update(|window, _| window.remove_window());
}

// ── image-cache-rest ────────────────────────────────────────────────────────────────────────

struct Pane {
    picture: Arc<Image>,
}

impl Render for Pane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cache = shared_image_cache(cx);
        div().size(px(64.)).child(img(ImageSource::Image(self.picture.clone())).image_cache(&cache).size(px(64.)))
    }
}

/// A member list's worth of pictures, 32 px each.
struct Wall {
    pane: Entity<Pane>,
    pictures: Vec<Arc<Image>>,
}

impl Render for Wall {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cache = shared_image_cache(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child(div().size(px(64.)).child(self.pane.clone().cached(StyleRefinement::default().size_full())))
            .child(div().flex().flex_wrap().gap_1().children(
                self.pictures.iter().cloned().map(|p| img(ImageSource::Image(p)).image_cache(&cache).size(px(32.))),
            ))
    }
}

fn cache_state(cx: &TestCx) -> Result<(usize, usize, u64)> {
    cx.update(|_, cx| {
        let cache = shared_image_cache(cx);
        let cache = cache.read(cx);
        (cache.total_bytes(), cache.byte_budget(), cache.decodes_started())
    })
}

async fn cache_rest(cx: TestCx) -> Result<()> {
    let pane_picture = picture_png(1_000);
    let pane_for_view = pane_picture.clone();
    let wall = std::rc::Rc::new(std::cell::RefCell::new(None::<Entity<Wall>>));
    let wall_slot = wall.clone();
    let window = open(&cx, move |_, cx| {
        let pane = cx.new(|_| Pane { picture: pane_for_view });
        let view = cx.new(|_| Wall { pane, pictures: Vec::new() });
        *wall_slot.borrow_mut() = Some(view.clone());
        view.into()
    })?;
    let wall = wall.borrow().clone().context("no wall")?;
    let result = async {
        window.settle().await?;
        let budget = cache_state(&window)?.1;
        let pictures: Vec<_> = (0..110).map(picture_png).collect();
        let needed = 110 * 256 * 256 * 4;
        ensure!(needed > budget, "the fixture must draw more than the budget ({needed} against {budget})");
        let (_, _, decodes_before) = cache_state(&window)?;
        window.update(|_, cx| {
            wall.update(cx, |wall, cx| {
                wall.pictures = pictures.clone();
                cx.notify();
            })
        })?;
        // Every picture decoded (and drawn): at most 10 s.
        let started = Instant::now();
        loop {
            let missing = window.update(|_, cx| {
                let cache = shared_image_cache(cx);
                let cache = cache.read(cx);
                pictures.iter().filter(|p| cache.decoded(p).is_none()).count()
            })?;
            if missing == 0 {
                break;
            }
            if started.elapsed() > Duration::from_secs(10) {
                let (bytes, _, decodes) = cache_state(&window)?;
                bail!("{missing} of 110 pictures still not resident after 10 s ({bytes} bytes cached, {} decodes so far: a decode loop)", decodes - decodes_before);
            }
            window.sleep(Duration::from_millis(20)).await;
        }
        // At rest: no frame, no decode. The desktop may disturb a try (focus, the pointer): three
        // tries, as the kit's idle checks do.
        let mut last = String::new();
        let mut rested = false;
        for _ in 0..3 {
            let before = window.settle().await.context("the view never came to rest")?;
            let (_, _, decodes) = cache_state(&window)?;
            let disturbed = window.watched_sleep(Duration::from_millis(1500)).await?;
            let frames = window.frames()?.since(before);
            let new_decodes = cache_state(&window)?.2 - decodes;
            last = format!("{} drawn, {} presented, {new_decodes} decodes in 1.5 s at rest", frames.drawn, frames.presented);
            if frames.drawn == 0 && new_decodes == 0 {
                rested = true;
                break;
            }
            if disturbed.is_none() || new_decodes > 0 {
                bail!("not at rest: {last}");
            }
        }
        if !rested {
            return Err(decibell_harness::inconclusive(format!("every try disturbed by the desktop ({last})")));
        }
        let (bytes, budget, decodes) = cache_state(&window)?;
        window.log(format_args!(
            "110 pictures + the pane's: {} decodes, {bytes} bytes cached against {budget}; {last}",
            decodes - decodes_before
        ));
        ensure!(decodes - decodes_before == 110, "each picture decoded once, not {}", decodes - decodes_before);
        ensure!(bytes > budget, "what is on screen needs more than the budget: the cache holds it ({bytes} bytes)");
        let pane_kept = window.update(|_, cx| shared_image_cache(cx).read(cx).decoded(&pane_picture).is_some())?;
        ensure!(pane_kept, "the cached pane's picture was dropped while it is drawn");

        // Let go: the cache trims back at rest, without a frame of its own.
        window.update(|_, cx| {
            wall.update(cx, |wall, cx| {
                wall.pictures.clear();
                cx.notify();
            })
        })?;
        let before = window.settle().await?;
        window.sleep(Duration::from_millis(200)).await;
        let (bytes, budget, _) = cache_state(&window)?;
        let frames = window.frames()?.since(before);
        let pane_kept = window.update(|_, cx| shared_image_cache(cx).read(cx).decoded(&pane_picture).is_some())?;
        window.log(format_args!("let go: {bytes} bytes cached against {budget}; {} frames drawn since", frames.drawn));
        ensure!(bytes <= budget, "the cache did not trim back to its budget ({bytes} bytes)");
        ensure!(pane_kept, "the pane's picture went with the others");
        ensure!(frames.drawn == 0, "trimming drew {} frames", frames.drawn);
        Ok(())
    }
    .await;
    close(&window);
    result
}

// ── avatar-letter-while-decoding ────────────────────────────────────────────────────────────

const FIXTURE_UID: i64 = 990_001;

struct AvatarFixture {
    shown: bool,
    _observe: gpui::Subscription,
}

impl Render for AvatarFixture {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().p_4().children(self.shown.then(|| UserAvatar::new(FIXTURE_UID, "Zed", 80.)))
    }
}

/// The faces the avatar's renders drew since the last call (every render, in order: the probe
/// keeps each one), until one drew the picture. A render draws the picture only once the cache
/// has it decoded (`UserAvatar`: `ready`), so none of these is an empty spot; checked again here
/// when the picture shows.
async fn faces_until_picture(cx: &TestCx, image: &Arc<Image>) -> Result<Vec<String>> {
    let key = format!("user-avatar:{FIXTURE_UID}");
    let mut faces = Vec::new();
    let started = Instant::now();
    loop {
        cx.sleep(Duration::from_millis(2)).await;
        faces.extend(probes::take_history(&key).into_iter().map(|f| f.to_string()));
        if faces.iter().any(|f| f == "picture") {
            let decoded = cx.update(|_, cx| shared_image_cache(cx).read(cx).decoded(image).is_some())?;
            ensure!(decoded, "the avatar drew its picture with no decoded copy in the cache: {faces:?}");
            return Ok(faces);
        }
        if started.elapsed() > Duration::from_secs(5) {
            bail!("the picture never showed in 5 s (faces drawn: {faces:?})");
        }
    }
}

/// Forget the renders so far (the next [`faces_until_picture`] starts from here).
fn forget_faces() {
    probes::take_history(&format!("user-avatar:{FIXTURE_UID}"));
}

async fn letter_while_decoding(cx: TestCx) -> Result<()> {
    probes::enable_for_selftest();
    let model = cx.update(|_, cx| Model::global(cx).clone())?;
    let fixture = std::rc::Rc::new(std::cell::RefCell::new(None::<Entity<AvatarFixture>>));
    let slot = fixture.clone();
    let avatars = model.live.presence.avatars.clone();
    let window = open(&cx, move |_, cx| {
        let view = cx.new(|cx| AvatarFixture { shown: true, _observe: cx.observe(&avatars, |_, _, cx| cx.notify()) });
        *slot.borrow_mut() = Some(view.clone());
        view.into()
    })?;
    let fixture = fixture.borrow().clone().context("no fixture")?;
    let result = async {
        window.settle().await?;
        // The picture arrives (as a finished fetch leaves it).
        let version = format!("fixture-{}", std::process::id());
        forget_faces();
        window.update(|_, cx| {
            model.live.presence.avatars.update(cx, |a, cx| a.set_loaded_for_fixture(FIXTURE_UID, version.into(), avatar_jpeg(200), cx))
        })?;
        let image = window
            .update(|_, cx| model.live.presence.avatars.read(cx).image(FIXTURE_UID).cloned())?
            .context("the fixture picture is not loaded")?;
        let first = faces_until_picture(&window, &image).await?;
        window.log(format_args!("first show: {first:?}"));
        ensure!(first.first().map(String::as_str) == Some("letter"), "the first frame after the picture arrived drew {first:?}, not the letter");

        // Hidden, its picture dropped by the cache (nothing draws it), then shown again: decoded again.
        window.update(|_, cx| {
            fixture.update(cx, |f, cx| {
                f.shown = false;
                cx.notify();
            })
        })?;
        window.settle().await?;
        window.update(|_, cx| decibell_common::evict_cached_image(&image, cx))?;
        window.settle().await?;
        let dropped = window.update(|_, cx| !shared_image_cache(cx).read(cx).contains_image(&image))?;
        ensure!(dropped, "a picture nothing draws stayed after it was let go");
        forget_faces();
        window.update(|_, cx| {
            fixture.update(cx, |f, cx| {
                f.shown = true;
                cx.notify();
            })
        })?;
        let again = faces_until_picture(&window, &image).await?;
        window.log(format_args!("after the cache dropped it: {again:?}"));
        ensure!(again.first().map(String::as_str) == Some("letter"), "the first frame after it showed again drew {again:?}, not the letter");
        Ok(())
    }
    .await;
    close(&window);
    // Leave the model as found.
    let _ = cx.update(|_, cx| model.live.presence.avatars.update(cx, |a, cx| a.clear(cx)));
    result
}

