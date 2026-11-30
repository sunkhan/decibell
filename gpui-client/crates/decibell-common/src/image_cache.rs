//! Bounded GPU + CPU image cache for avatars, server pictures, and stream posters.
//!
//! GPUI's default global image cache retains every decoded `RenderImage` in `App::loading_assets`
//! and in the GPU sprite atlas forever. Views that draw user avatars (`UserAvatar`, `MessageList`),
//! server pictures (`ServerBar`, `BrowseView`, `OverviewTab`), or stream posters (`StreamTile`,
//! `ProfilePopup`) route their images through [`shared_image_cache`] so evicted or replaced entries
//! release both their CPU `RenderImage` and their GPU sprite atlas tiles via `cx.drop_image`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Entity, Global, Image, ImageCache, ImageCacheError, ImageCacheItem, RenderImage, Resource,
    Window, hash,
};

/// Default maximum number of decoded images kept resident in the shared cache.
/// Matches `avatars::MAX_LOADED` (400) so on-screen avatars and server pictures stay resident
/// without letting the GPU sprite atlas grow unboundedly.
pub const DEFAULT_IMAGE_CACHE_CAPACITY: usize = 400;

/// Default maximum decoded BGRA8 bytes (`24 MiB`) kept across all cached images.
pub const DEFAULT_IMAGE_CACHE_BYTES: usize = 24 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CacheKey {
    Resource(u64),
    Image(u64),
}

struct CacheEntry {
    item: ImageCacheItem,
    used: u64,
    bytes: usize,
    accounted: bool,
}

fn render_image_bytes(img: &RenderImage) -> usize {
    (0..img.frame_count())
        .map(|i| {
            let size = img.size(i);
            (size.width.0.max(0) as usize)
                .saturating_mul(size.height.0.max(0) as usize)
                .saturating_mul(4)
        })
        .fold(0usize, usize::saturating_add)
}

/// An LRU- and byte-bounded [`gpui::ImageCache`] that drops evicted textures from both CPU memory
/// and the GPU sprite atlas across all windows.
pub struct BoundedImageCache {
    capacity: usize,
    byte_budget: usize,
    total_bytes: usize,
    clock: u64,
    entries: HashMap<CacheKey, CacheEntry>,
    order: BTreeMap<u64, CacheKey>,
    pending: Vec<CacheKey>,
}

impl BoundedImageCache {
    /// Creates a bounded image cache holding at most `capacity` (minimum 1) decoded images
    /// and [`DEFAULT_IMAGE_CACHE_BYTES`] of decoded BGRA8 pixel data.
    pub fn new(capacity: usize, cx: &mut App) -> Entity<Self> {
        Self::with_byte_budget(capacity, DEFAULT_IMAGE_CACHE_BYTES, cx)
    }

    /// Creates a bounded image cache with explicit entry-count and decoded-byte budgets.
    pub fn with_byte_budget(capacity: usize, byte_budget: usize, cx: &mut App) -> Entity<Self> {
        let capacity = capacity.max(1);
        let entity = cx.new(|_| Self {
            capacity,
            byte_budget,
            total_bytes: 0,
            clock: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
            pending: Vec::new(),
        });
        cx.observe_release(&entity, |cache, cx| {
            cache.order.clear();
            cache.pending.clear();
            cache.total_bytes = 0;
            for (_, entry) in cache.entries.drain() {
                if let Some(Ok(image)) = entry.item.get() {
                    cx.drop_image(image, None);
                }
            }
        })
        .detach();
        entity
    }

    pub fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let key = CacheKey::Resource(hash(resource));
        self.load_entry(key, |cx| ImageCacheItem::new(resource, cx), window, cx)
    }

    pub fn load_image(
        &mut self,
        image: &Arc<Image>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let key = CacheKey::Image(image.id());
        self.load_entry(key, |cx| ImageCacheItem::from_image(image, cx), window, cx)
    }

    fn load_entry(
        &mut self,
        key: CacheKey,
        make_item: impl FnOnce(&mut App) -> ImageCacheItem,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.clock += 1;
        let tick = self.clock;
        if let Some(entry) = self.entries.get_mut(&key) {
            self.order.remove(&entry.used);
            entry.used = tick;
            self.order.insert(tick, key);
            let result = entry.item.use_image(window);
            let newly_decoded = !entry.accounted && result.is_some();
            if newly_decoded {
                if let Some(Ok(render)) = &result {
                    let bytes = render_image_bytes(render);
                    entry.bytes = bytes;
                    self.total_bytes = self.total_bytes.saturating_add(bytes);
                }
                entry.accounted = true;
            }
            if !self.pending.is_empty() || newly_decoded {
                self.sync_pending_bytes();
                self.evict(cx);
            }
            return result;
        }

        let item = make_item(cx);
        let result = item.use_image(window);
        let (bytes, accounted) = match &result {
            Some(Ok(render)) => {
                let b = render_image_bytes(render);
                self.total_bytes = self.total_bytes.saturating_add(b);
                (b, true)
            }
            Some(Err(_)) => (0, true),
            None => {
                self.pending.push(key);
                (0, false)
            }
        };
        self.entries.insert(key, CacheEntry { item, used: tick, bytes, accounted });
        self.order.insert(tick, key);
        self.sync_pending_bytes();
        self.evict(cx);
        result
    }

    /// Accounts for decoded BGRA8 bytes of any background loads that completed since insertion.
    fn sync_pending_bytes(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let entries = &mut self.entries;
        let total_bytes = &mut self.total_bytes;
        self.pending.retain(|key| {
            let Some(entry) = entries.get_mut(key) else {
                return false;
            };
            if entry.accounted {
                return false;
            }
            match entry.item.get() {
                None => true,
                Some(Ok(render)) => {
                    let bytes = render_image_bytes(&render);
                    entry.bytes = bytes;
                    entry.accounted = true;
                    *total_bytes = total_bytes.saturating_add(bytes);
                    false
                }
                Some(Err(_)) => {
                    entry.accounted = true;
                    false
                }
            }
        });
    }

    fn evict(&mut self, cx: &mut App) {
        let mut dropped = Vec::new();
        while self.entries.len() > self.capacity
            || (self.total_bytes > self.byte_budget && self.entries.len() > 1)
        {
            let Some((_, oldest_key)) = self.order.pop_first() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
                if let Some(Ok(image)) = entry.item.get() {
                    dropped.push(image);
                }
            }
        }
        if !dropped.is_empty() {
            // Defer so an image painted earlier in the current frame is dropped from the atlas
            // after the frame finishes (and across all windows).
            cx.defer(move |cx| {
                for image in dropped {
                    cx.drop_image(image, None);
                }
            });
        }
    }

    /// Immediately removes `image` from this cache, schedules its GPU sprite atlas tile for drop
    /// across all windows, and clears it from GPUI's asset cache if anything ever loaded it directly.
    pub fn remove_image(&mut self, image: &Arc<Image>, cx: &mut App) {
        let key = CacheKey::Image(image.id());
        if let Some(entry) = self.entries.remove(&key) {
            self.order.remove(&entry.used);
            self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            if !entry.accounted {
                self.pending.retain(|k| *k != key);
            }
            if let Some(Ok(render)) = entry.item.get() {
                cx.defer(move |cx| {
                    cx.drop_image(render, None);
                });
            }
        }
        image.clone().remove_asset(cx);
    }

    pub fn clear(&mut self, window: &mut Window, cx: &mut App) {
        self.order.clear();
        self.pending.clear();
        self.total_bytes = 0;
        for (_, entry) in self.entries.drain() {
            if let Some(Ok(image)) = entry.item.get() {
                cx.drop_image(image, Some(window));
            }
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn byte_budget(&self) -> usize {
        self.byte_budget
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn contains_image(&self, image: &Arc<Image>) -> bool {
        self.entries.contains_key(&CacheKey::Image(image.id()))
    }
}

impl ImageCache for BoundedImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        BoundedImageCache::load(self, resource, window, cx)
    }

    fn load_image(
        &mut self,
        image: &Arc<Image>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        BoundedImageCache::load_image(self, image, window, cx)
    }
}

struct SharedImageCache(Entity<BoundedImageCache>);

impl Global for SharedImageCache {}

/// Returns the process-wide bounded image cache for avatars, server pictures, and stream posters,
/// creating it on first use and registering the model's poster eviction hook.
pub fn shared_image_cache(cx: &mut App) -> Entity<BoundedImageCache> {
    if let Some(global) = cx.try_global::<SharedImageCache>() {
        return global.0.clone();
    }
    let cache = BoundedImageCache::new(DEFAULT_IMAGE_CACHE_CAPACITY, cx);
    cx.set_global(SharedImageCache(cache.clone()));
    cx.set_global(decibell_model::live::voice::streams::ImageEvictor(evict_cached_image));
    cache
}

/// Evicts `image` from [`shared_image_cache`] (if initialized), dropping its GPU atlas tile across
/// all windows, and removes it from GPUI's global asset table as belt-and-suspenders.
pub fn evict_cached_image(image: &Arc<Image>, cx: &mut App) {
    if let Some(cache) = cx.try_global::<SharedImageCache>().map(|g| g.0.clone()) {
        cache.update(cx, |cache, cx| cache.remove_image(image, cx));
    } else {
        image.clone().remove_asset(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use decibell_model::live::voice::streams::Thumbnails;
    use gpui::{Context, ImageFormat, ImageSource, IntoElement, Render, TestAppContext, div, img, prelude::*, px};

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
        let mut a = 1u32;
        let mut b = 0u32;
        for &byte in bytes {
            a = (a + u32::from(byte)) % 65_521;
            b = (b + a) % 65_521;
        }
        (b << 16) | a
    }

    fn push_png_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let crc_start = out.len();
        out.extend_from_slice(&kind);
        out.extend_from_slice(data);
        let crc = crc32(&out[crc_start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    /// Generates a valid uncompressed RGBA8 PNG of `width x height` (`<= 64x64`).
    fn png_bytes(width: u32, height: u32, seed: u8) -> Vec<u8> {
        let mut raw = Vec::with_capacity((height as usize) * (1 + (width as usize) * 4));
        for y in 0..height {
            raw.push(0); // filter: None
            for x in 0..width {
                raw.push(seed.wrapping_add(x as u8));
                raw.push(seed.wrapping_add(y as u8));
                raw.push(seed);
                raw.push(0xff);
            }
        }
        assert!(raw.len() <= u16::MAX as usize);
        let len = raw.len() as u16;
        let nlen = !len;
        let mut zlib = Vec::with_capacity(2 + 5 + raw.len() + 4);
        zlib.extend_from_slice(&[0x78, 0x01, 0x01]);
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&nlen.to_le_bytes());
        zlib.extend_from_slice(&raw);
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);

        let mut out = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
        push_png_chunk(&mut out, *b"IHDR", &ihdr);
        push_png_chunk(&mut out, *b"IDAT", &zlib);
        push_png_chunk(&mut out, *b"IEND", &[]);
        out
    }

    fn test_png(width: u32, height: u32, seed: u8) -> Arc<Image> {
        Arc::new(Image::from_bytes(ImageFormat::Png, png_bytes(width, height, seed)))
    }

    /// Generates a valid 1x1 baseline grayscale JPEG (decoded BGRA8 = 4 bytes) tagged with `seed`.
    fn jpeg_bytes(seed: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(140);
        out.extend_from_slice(&[0xff, 0xd8]); // SOI
        out.extend_from_slice(&[0xff, 0xfe, 0x00, 0x03, seed]); // COM
        out.extend_from_slice(&[0xff, 0xdb, 0x00, 0x43, 0x00]); // DQT 0
        out.extend_from_slice(&[1u8; 64]);
        out.extend_from_slice(&[0xff, 0xc0, 0x00, 0x0b, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00]); // SOF0 1x1
        out.extend_from_slice(&[0xff, 0xc4, 0x00, 0x14, 0x00, 1]); // DHT DC 0
        out.extend_from_slice(&[0u8; 15]);
        out.push(0x00);
        out.extend_from_slice(&[0xff, 0xc4, 0x00, 0x14, 0x10, 1]); // DHT AC 0
        out.extend_from_slice(&[0u8; 15]);
        out.push(0x00);
        out.extend_from_slice(&[0xff, 0xda, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3f, 0x00]); // SOS
        out.push(0x3f); // DC diff=0 ('0'), AC EOB ('0'), 1-bit padding
        out.extend_from_slice(&[0xff, 0xd9]); // EOI
        out
    }

    struct GalleryView {
        cache: Entity<BoundedImageCache>,
        images: Vec<Arc<Image>>,
        direct_load: Option<Arc<Image>>,
        last_loaded: Option<Arc<RenderImage>>,
        unbounded_asset: Option<Arc<Image>>,
    }

    impl GalleryView {
        fn new(cache: Entity<BoundedImageCache>, images: Vec<Arc<Image>>) -> Self {
            Self { cache, images, direct_load: None, last_loaded: None, unbounded_asset: None }
        }
    }

    impl Render for GalleryView {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            if let Some(image) = self.direct_load.clone() {
                self.last_loaded = self
                    .cache
                    .update(cx, |c, cx| c.load_image(&image, window, cx))
                    .and_then(Result::ok);
            }
            if let Some(asset) = self.unbounded_asset.clone() {
                let _ = asset.use_render_image(window, cx);
            }
            let cache = self.cache.clone();
            div().size(px(200.)).children(self.images.iter().cloned().map(move |image| {
                img(ImageSource::Image(image)).image_cache(&cache).size(px(32.))
            }))
        }
    }

    #[gpui::test]
    fn load_image_caches_without_polluting_app_loading_assets(cx: &mut TestAppContext) {
        let image = test_png(16, 16, 1);
        let cache = cx.update(|cx| BoundedImageCache::new(8, cx));
        let image_for_view = image.clone();
        let cache_for_view = cache.clone();
        let window = cx.add_window(|_, _| {
            let mut v = GalleryView::new(cache_for_view, Vec::new());
            v.direct_load = Some(image_for_view);
            v
        });
        cx.run_until_parked();

        let first = window
            .read_with(cx, |view, _| view.last_loaded.clone())
            .unwrap()
            .expect("decoded RenderImage");
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.run_until_parked();
        let second = window
            .read_with(cx, |view, _| view.last_loaded.clone())
            .unwrap()
            .expect("cached RenderImage");
        assert!(Arc::ptr_eq(&first, &second), "subsequent loads must reuse the cached RenderImage");

        cx.read(|app| {
            assert!(!image.is_asset_cached(app), "ImageSource::Image must not leak into App::loading_assets");
            let c = cache.read(app);
            assert_eq!(c.len(), 1);
            assert!(c.contains_image(&image));
            assert_eq!(c.total_bytes(), 16 * 16 * 4);
        });
    }

    #[gpui::test]
    fn byte_budget_evicts_oldest_decoded_images_below_capacity(cx: &mut TestAppContext) {
        // Each 16x16 BGRA8 image is 1024 bytes; budget 2500 fits at most 2 images even though
        // entry capacity is 400.
        let img1 = test_png(16, 16, 10);
        let img2 = test_png(16, 16, 20);
        let img3 = test_png(16, 16, 30);
        let cache = cx.update(|cx| BoundedImageCache::with_byte_budget(400, 2500, cx));
        let cache_for_view = cache.clone();
        let window = cx.add_window(|_, _| GalleryView::new(cache_for_view, vec![img1.clone()]));
        cx.run_until_parked();

        window
            .update(cx, |view, _, cx| {
                view.images = vec![img2.clone()];
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();

        cx.read(|app| {
            let c = cache.read(app);
            assert_eq!(c.len(), 2);
            assert_eq!(c.total_bytes(), 2048);
            assert!(c.contains_image(&img1) && c.contains_image(&img2));
        });

        // Touch img1 during render so img2 becomes the LRU entry, then load img3 (total 3072 > 2500).
        window
            .update(cx, |view, _, cx| {
                view.images = vec![img1.clone()];
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                view.images = vec![img3.clone()];
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();

        cx.read(|app| {
            let c = cache.read(app);
            assert_eq!(c.len(), 2, "byte budget must evict oldest entry even when len < capacity");
            assert_eq!(c.total_bytes(), 2048);
            assert!(c.contains_image(&img1), "recently touched img1 must stay");
            assert!(!c.contains_image(&img2), "LRU img2 must be evicted");
            assert!(c.contains_image(&img3), "newly loaded img3 must stay");
        });
    }

    #[gpui::test]
    fn single_oversized_image_stays_resident_until_replaced(cx: &mut TestAppContext) {
        // 32x32 BGRA8 = 4096 bytes > 1024-byte budget; len > 1 guard keeps the single active image.
        let large = test_png(32, 32, 1);
        let small = test_png(8, 8, 2);
        let cache = cx.update(|cx| BoundedImageCache::with_byte_budget(400, 1024, cx));
        let cache_for_view = cache.clone();
        let window = cx.add_window(|_, _| GalleryView::new(cache_for_view, vec![large.clone()]));
        cx.run_until_parked();

        cx.read(|app| {
            let c = cache.read(app);
            assert_eq!(c.len(), 1);
            assert!(c.contains_image(&large));
            assert_eq!(c.total_bytes(), 32 * 32 * 4);
        });

        window
            .update(cx, |view, _, cx| {
                view.images = vec![small.clone()];
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();

        cx.read(|app| {
            let c = cache.read(app);
            assert_eq!(c.len(), 1);
            assert!(!c.contains_image(&large));
            assert!(c.contains_image(&small));
            assert_eq!(c.total_bytes(), 8 * 8 * 4);
        });
    }

    #[gpui::test]
    fn remove_image_and_thumbnails_evict_shared_cache_and_direct_assets(cx: &mut TestAppContext) {
        let poster1_bytes = jpeg_bytes(41);
        let poster2_bytes = jpeg_bytes(42);
        let direct = test_png(8, 8, 99);

        let (cache, thumbs) = cx.update(|cx| (shared_image_cache(cx), cx.new(|_| Thumbnails::default())));
        thumbs.update(cx, |t, cx| t.set(7, poster1_bytes, cx));
        let poster1 = thumbs.read_with(cx, |t, _| t.get(7).expect("poster1").image.clone());

        let cached_png = test_png(16, 16, 55);
        let cache_for_view = cache.clone();
        let png_for_view = cached_png.clone();
        let poster1_for_view = poster1.clone();
        let direct_for_view = direct.clone();
        let window = cx.add_window(|_, _| {
            let mut v = GalleryView::new(cache_for_view, vec![png_for_view, poster1_for_view]);
            v.unbounded_asset = Some(direct_for_view);
            v
        });
        cx.run_until_parked();

        cx.read(|app| {
            let c = cache.read(app);
            assert!(c.contains_image(&cached_png));
            assert!(c.contains_image(&poster1));
            assert_eq!(c.total_bytes(), 16 * 16 * 4 + 4);
            assert!(direct.is_asset_cached(app));
        });

        // Stop re-drawing poster1 + direct before evicting them so a re-render doesn't reload them.
        window
            .update(cx, |view, _, _| {
                view.images = vec![cached_png.clone()];
                view.unbounded_asset = None;
            })
            .unwrap();

        // Replacing uid 7's poster in `Thumbnails::set` must immediately evict `poster1` from `shared_image_cache`.
        thumbs.update(cx, |t, cx| t.set(7, poster2_bytes, cx));
        let poster2 = thumbs.read_with(cx, |t, _| t.get(7).expect("poster2").image.clone());
        cx.run_until_parked();
        cx.read(|app| {
            let c = cache.read(app);
            assert!(!c.contains_image(&poster1), "replaced poster must be evicted immediately");
            assert_eq!(c.total_bytes(), 16 * 16 * 4);
        });

        // Draw `poster2`, then clear `Thumbnails` and verify `poster2` is evicted immediately too.
        window
            .update(cx, |view, _, cx| {
                view.images = vec![cached_png.clone(), poster2.clone()];
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        cx.read(|app| {
            let c = cache.read(app);
            assert!(c.contains_image(&poster2));
            assert_eq!(c.total_bytes(), 16 * 16 * 4 + 4);
        });

        window
            .update(cx, |view, _, _| {
                view.images.clear();
            })
            .unwrap();
        thumbs.update(cx, |t, cx| t.clear(cx));
        cx.update(|cx| {
            evict_cached_image(&cached_png, cx);
            evict_cached_image(&direct, cx);
        });
        cx.run_until_parked();

        cx.read(|app| {
            let c = cache.read(app);
            assert!(c.is_empty());
            assert_eq!(c.total_bytes(), 0);
            assert!(!direct.is_asset_cached(app), "evict_cached_image must also clear App::loading_assets");
        });
    }
}
