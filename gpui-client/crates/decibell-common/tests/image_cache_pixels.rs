//! The shared image cache in pixels (audit 2: D-25, A-6, B-10), through GPUI's real renderer,
//! headless: a pane shown through `cached` is replayed from its last paint without rendering, so
//! the sprite it replays points at the atlas tile its picture had then. When the cache freed that
//! tile (another view releasing the same picture by content, or the cache going over its budget
//! while the pane wasn't rendering), the next upload took the region and the pane showed another
//! picture's pixels (or none) until it rendered again. Each test reads the pane's pixels back.
//!
//! Needs a GPU (or a software Vulkan / GL driver): without one the test says so and passes.

#![cfg(any(target_os = "linux", target_os = "freebsd"))]

use std::sync::Arc;

use decibell_common::BoundedImageCache;
use gpui::{
    AnyWindowHandle, AppContext as _, Context, Entity, HeadlessAppContext, Image, ImageFormat, ImageSource,
    IntoElement, Render, StyleRefinement, Window, div, img, prelude::*, px, size,
};

/// Solid pictures, 32 x 32 (4 KiB decoded each).
const SIDE: u32 = 32;
const PICTURE_BYTES: usize = (SIDE * SIDE * 4) as usize;
const RED: [u8; 3] = [230, 30, 30];
const GREEN: [u8; 3] = [30, 200, 60];
const BLUE: [u8; 3] = [40, 60, 230];
const YELLOW: [u8; 3] = [240, 220, 20];
const MAGENTA: [u8; 3] = [220, 40, 220];

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

fn chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// An uncompressed RGBA PNG of one colour.
fn solid_png(rgb: [u8; 3]) -> Vec<u8> {
    // Each row: filter type 0 (none), then the pixels.
    let row: Vec<u8> = std::iter::once(0).chain((0..SIDE).flat_map(|_| [rgb[0], rgb[1], rgb[2], 0xff])).collect();
    let raw = row.repeat(SIDE as usize);
    let len = raw.len() as u16;
    let mut zlib = vec![0x78, 0x01, 0x01];
    zlib.extend_from_slice(&len.to_le_bytes());
    zlib.extend_from_slice(&(!len).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&SIDE.to_be_bytes());
    ihdr.extend_from_slice(&SIDE.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, *b"IHDR", &ihdr);
    chunk(&mut out, *b"IDAT", &zlib);
    chunk(&mut out, *b"IEND", &[]);
    out
}

fn picture(rgb: [u8; 3]) -> Arc<Image> {
    Arc::new(Image::from_bytes(ImageFormat::Png, solid_png(rgb)))
}

/// The pane: one picture at its top-left, drawn through the cache; counts its renders.
struct Pane {
    cache: Entity<BoundedImageCache>,
    picture: Option<Arc<Image>>,
    renders: usize,
}

impl Render for Pane {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let cache = self.cache.clone();
        div()
            .size(px(SIDE as f32))
            .children(self.picture.clone().map(|p| img(ImageSource::Image(p)).image_cache(&cache).size(px(SIDE as f32))))
    }
}

/// Another view, drawing a row of pictures through the same cache.
struct Gallery {
    cache: Entity<BoundedImageCache>,
    pictures: Vec<Arc<Image>>,
}

impl Render for Gallery {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let cache = self.cache.clone();
        div().flex().gap(px(8.)).children(
            self.pictures.iter().cloned().map(move |p| img(ImageSource::Image(p)).image_cache(&cache).size(px(SIDE as f32))),
        )
    }
}

struct Root {
    pane: Entity<Pane>,
    gallery: Entity<Gallery>,
}

impl Render for Root {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .bg(gpui::black())
            .child(div().absolute().top(px(0.)).left(px(0.)).size(px(SIDE as f32)).child(self.pane.clone().cached(StyleRefinement::default().size_full())))
            .child(div().absolute().top(px(100.)).left(px(0.)).child(self.gallery.clone()))
    }
}

struct Fixture {
    cx: HeadlessAppContext,
    window: AnyWindowHandle,
    cache: Entity<BoundedImageCache>,
    pane: Entity<Pane>,
    gallery: Entity<Gallery>,
}

impl Fixture {
    /// `None` when this machine has no headless renderer.
    fn new(budget: usize, pane_picture: Arc<Image>) -> Option<Self> {
        let platform = Arc::new(gpui_wgpu::CosmicTextSystem::new_without_system_fonts("Decibell Inter"));
        let mut cx = HeadlessAppContext::with_platform(platform, Arc::new(decibell_ui::Assets), gpui_platform::current_headless_renderer);
        let cache = cx.update(|cx| BoundedImageCache::with_byte_budget(400, budget, cx));
        let (pane, gallery) = cx.update(|cx| {
            (
                cx.new(|_| Pane { cache: cache.clone(), picture: Some(pane_picture), renders: 0 }),
                cx.new(|_| Gallery { cache: cache.clone(), pictures: Vec::new() }),
            )
        });
        let (p, g) = (pane.clone(), gallery.clone());
        let window = match cx.open_window(size(px(400.), px(300.)), move |_, cx| cx.new(|_| Root { pane: p, gallery: g })) {
            Ok(window) => window.into(),
            Err(error) => {
                eprintln!("skipped: no headless renderer here ({error:#})");
                return None;
            }
        };
        cx.run_until_parked();
        Some(Self { cx, window, cache, pane, gallery })
    }

    fn show_in_gallery(&mut self, pictures: Vec<Arc<Image>>) {
        self.cx.update(|cx| {
            self.gallery.update(cx, |g, cx| {
                g.pictures = pictures;
                cx.notify();
            })
        });
        self.cx.run_until_parked();
    }

    fn pane_renders(&mut self) -> usize {
        self.cx.update(|cx| self.pane.read(cx).renders)
    }

    /// The colour at the middle of the pane's picture; `None` when the renderer can't draw here.
    fn pane_pixel(&mut self) -> Option<[u8; 3]> {
        let image = match self.cx.capture_screenshot(self.window) {
            Ok(image) => image,
            Err(error) => {
                eprintln!("skipped: the headless renderer cannot draw here ({error:#})");
                return None;
            }
        };
        let scale = self.cx.update_window(self.window, |_, window, _| window.scale_factor()).expect("the window");
        let at = (SIDE as f32 / 2. * scale) as u32;
        let p = image.get_pixel(at, at).0;
        Some([p[0], p[1], p[2]])
    }
}

fn near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(x, y)| (*x as i16 - y as i16).abs() <= 6)
}

/// A-6 (b) / D-25: the cache goes over its budget while the pane isn't rendering.
#[test]
fn a_cached_pane_shows_its_own_picture_while_another_view_fills_the_cache() {
    // Room for one and a half pictures: each picture the gallery shows next goes over the budget.
    let Some(mut f) = Fixture::new(PICTURE_BYTES * 3 / 2, picture(RED)) else { return };
    let Some(first) = f.pane_pixel() else { return };
    assert!(near(first, RED), "the pane's picture at first: {first:?}");
    let renders = f.pane_renders();

    // The gallery shows one picture after another; each is a new upload, which takes any atlas
    // region freed before it.
    let colours = [GREEN, BLUE, YELLOW, MAGENTA, [20, 200, 200], [120, 120, 120], [250, 250, 250], [90, 40, 10]];
    let mut wrong = None;
    for (step, colour) in colours.into_iter().enumerate() {
        f.show_in_gallery(vec![picture(colour)]);
        let shown = f.pane_pixel().expect("drawn before");
        if !near(shown, RED) && wrong.is_none() {
            wrong = Some((step, shown, colour));
        }
    }
    let (bytes, budget, pane_cached) =
        f.cx.update(|cx| (f.cache.read(cx).total_bytes(), f.cache.read(cx).byte_budget(), f.cache.read(cx).len()));
    println!(
        "after the gallery's {} pictures: {bytes} bytes in {pane_cached} entries against {budget}; the pane: {wrong:?}",
        colours.len()
    );
    // GPUI's atlas (etagere's bucketed allocator) reuses a freed region only once its whole bucket,
    // or its whole texture, is free: the gallery's own picture going too (its owner releasing it,
    // as a replaced stream poster is) frees the texture, and the next upload starts it again at
    // the region the pane's sprite points at.
    let last = f.cx.update(|cx| f.gallery.read(cx).pictures.clone());
    f.show_in_gallery(Vec::new());
    f.cx.update(|cx| {
        f.cache.update(cx, |cache, cx| {
            for p in &last {
                cache.remove_image(p, cx);
            }
        })
    });
    f.cx.run_until_parked();
    f.show_in_gallery(vec![picture(YELLOW)]);
    let shown = f.pane_pixel().expect("drawn before");
    if !near(shown, RED) && wrong.is_none() {
        wrong = Some((colours.len(), shown, YELLOW));
    }
    assert_eq!(f.pane_renders(), renders, "the pane was replayed, not rendered");
    if let Some((step, shown, colour)) = wrong {
        panic!(
            "the replayed pane showed {shown:?} instead of its picture {RED:?} after the gallery's picture {} ({colour:?})",
            step + 1
        );
    }
    let bytes = f.cx.update(|cx| f.cache.read(cx).total_bytes());
    assert!(bytes <= budget + PICTURE_BYTES, "{bytes} bytes: the cache keeps the pane's picture and the gallery's, nothing more");
}

/// A-6 (a): another view lets go of the same picture (the same bytes: one cache entry).
#[test]
fn a_cached_pane_shows_its_picture_after_another_view_released_the_same_bytes() {
    let Some(mut f) = Fixture::new(1 << 20, picture(RED)) else { return };
    let Some(first) = f.pane_pixel() else { return };
    assert!(near(first, RED), "the pane's picture at first: {first:?}");
    let renders = f.pane_renders();

    // Settings → Account closing, say: its own copy of the same picture.
    let copy = picture(RED);
    f.cx.update(|cx| f.cache.update(cx, |cache, cx| cache.remove_image(&copy, cx)));
    f.cx.run_until_parked();
    // Something else is uploaded next.
    f.show_in_gallery(vec![picture(GREEN), picture(BLUE)]);

    assert_eq!(f.pane_renders(), renders, "the pane was replayed, not rendered");
    let shown = f.pane_pixel().expect("drawn before");
    println!("the pane's pixel after another view released its picture: {shown:?} (its picture: {RED:?})");
    assert!(near(shown, RED), "the replayed pane shows {shown:?}, not its picture {RED:?}");
}
