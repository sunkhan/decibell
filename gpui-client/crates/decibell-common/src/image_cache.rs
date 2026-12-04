//! Bounded GPU + CPU image cache for avatars, server pictures, and stream posters.
//!
//! GPUI's default global image cache retains every decoded `RenderImage` in `App::loading_assets`
//! and in the GPU sprite atlas forever. Views that draw user avatars (`UserAvatar`, `MessageList`),
//! server pictures (`ServerBar`, `BrowseView`, `OverviewTab`), or stream posters (`StreamTile`,
//! `ProfilePopup`) route their images through [`shared_image_cache`] so evicted or replaced entries
//! release both their CPU `RenderImage` and their GPU sprite atlas tiles via `cx.drop_image`.
//!
//! **What is on screen is never freed** (audit 2: D-25, A-6, B-10). One entry serves every element
//! that draws the same picture (entries are keyed by content), and GPUI replays a cached view's last
//! paint without rendering it, so without calling [`BoundedImageCache::load`]: the sprite it
//! replays points at the atlas tile its picture had then. So an entry counts its *users*, not its
//! loads: each element that loads it keeps a [`Use`] in its own element state (keyed by the
//! element's path and the picture), which GPUI carries from frame to frame exactly while that
//! element is drawn, rendered or replayed, and drops at the end of the first frame drawn without
//! it (`Window::draw`: `Frame::finish` keeps the states the frame accessed, replays included, and
//! the rest go with the previous frame). An entry with a user is never evicted and its tile never
//! dropped: when what is on screen needs more than the budget, the cache is over it for as long as
//! that lasts, and trims back once those pictures leave (a `Use` that lets go of the last user of
//! an entry schedules the trim, so it happens at rest too, without a frame). Recency orders only
//! what nothing draws. A view that lets go of a picture ([`BoundedImageCache::remove_image`])
//! gives up only its own claim: the entry goes as soon as nothing draws it, never under a pane
//! that still does.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, AsyncApp, ElementId, Entity, Global, Image, ImageCache, ImageCacheError, ImageCacheItem,
    RenderImage, Resource, SharedString, WeakEntity, Window, hash,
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

impl CacheKey {
    /// Where an element keeps its [`Use`] of this entry: an id pushed on the element's own path.
    fn use_id(self) -> ElementId {
        match self {
            CacheKey::Resource(hash) => ElementId::NamedInteger(SharedString::new_static("image-cache-use-resource"), hash),
            CacheKey::Image(id) => ElementId::NamedInteger(SharedString::new_static("image-cache-use"), id),
        }
    }
}

/// Who uses an entry: the drawn elements holding a [`Use`] of it, and whether a view let go of
/// it while something still drew it ([`BoundedImageCache::remove_image`]).
#[derive(Default)]
struct Users {
    count: Cell<u32>,
    released: Cell<bool>,
}

struct CacheEntry {
    item: ImageCacheItem,
    used: u64,
    bytes: usize,
    accounted: bool,
    users: Rc<Users>,
}

/// What the cache shares with the [`Use`]s it hands out: whether it is over its bounds, and how
/// to schedule a trim from a `Use`'s drop (which has no `App`: it runs while the window draws).
struct Trim {
    over: Cell<bool>,
    scheduled: Cell<bool>,
    app: AsyncApp,
    cache: WeakEntity<BoundedImageCache>,
}

impl Trim {
    fn schedule(&self) {
        if self.scheduled.replace(true) {
            return;
        }
        let cache = self.cache.clone();
        self.app
            .spawn(async move |cx| {
                let _ = cache.update(cx, |cache, cx| cache.trim(cx));
            })
            .detach();
    }
}

/// One drawn element's claim on an entry, kept in that element's state while it is drawn.
struct Use {
    users: Rc<Users>,
    trim: Rc<Trim>,
}

impl Use {
    fn new(users: Rc<Users>, trim: Rc<Trim>) -> Self {
        users.count.set(users.count.get() + 1);
        Self { users, trim }
    }
}

impl Drop for Use {
    fn drop(&mut self) {
        let left = self.users.count.get().saturating_sub(1);
        self.users.count.set(left);
        // The last user went: the entry can go if a view let go of it or the cache is over its
        // bounds. Nothing else is scheduled (no work while pictures merely come and go).
        if left == 0 && (self.users.released.get() || self.trim.over.get()) {
            self.trim.schedule();
        }
    }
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
/// and the GPU sprite atlas across all windows, and never what a drawn element uses (module doc).
pub struct BoundedImageCache {
    capacity: usize,
    byte_budget: usize,
    total_bytes: usize,
    clock: u64,
    entries: HashMap<CacheKey, CacheEntry>,
    order: BTreeMap<u64, CacheKey>,
    pending: Vec<CacheKey>,
    /// Entries a view let go of while something still drew them.
    released: usize,
    decodes: u64,
    trim: Rc<Trim>,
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
        let app = cx.to_async();
        let entity = cx.new(|cx| Self {
            capacity,
            byte_budget,
            total_bytes: 0,
            clock: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
            pending: Vec::new(),
            released: 0,
            decodes: 0,
            trim: Rc::new(Trim { over: Cell::new(false), scheduled: Cell::new(false), app, cache: cx.weak_entity() }),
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

    /// Loads `key` for the element being drawn (this frame's request_layout, prepaint or paint)
    /// and records that element as a user of it before anything is evicted.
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
            // Drawn again after a view let go of it: someone still wants it.
            if entry.users.released.replace(false) {
                self.released -= 1;
            }
            let users = entry.users.clone();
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
            self.hold(key, &users, window);
            if !self.pending.is_empty() || newly_decoded {
                self.sync_pending_bytes();
                self.evict(cx);
            }
            return result;
        }

        let item = make_item(cx);
        self.decodes += 1;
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
        let users = Rc::new(Users::default());
        self.entries.insert(key, CacheEntry { item, used: tick, bytes, accounted, users: users.clone() });
        self.order.insert(tick, key);
        self.hold(key, &users, window);
        self.sync_pending_bytes();
        self.evict(cx);
        result
    }

    /// Keeps the drawn element's [`Use`] of `key` in its element state (made the first time; one
    /// of an entry that was replaced since is swapped for one of the current entry).
    fn hold(&self, key: CacheKey, users: &Rc<Users>, window: &mut Window) {
        let trim = &self.trim;
        window.with_global_id(key.use_id(), |id, window| {
            window.with_element_state::<Use, _>(id, |held, _| {
                let held = match held {
                    Some(held) if Rc::ptr_eq(&held.users, users) => held,
                    _ => Use::new(users.clone(), trim.clone()),
                };
                ((), held)
            })
        });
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

    fn over(&self) -> bool {
        self.entries.len() > self.capacity || self.total_bytes > self.byte_budget
    }

    /// Drops what nothing draws: entries a view let go of, then the least recently loaded until
    /// the cache is within its bounds. An entry an element uses (this frame or the last one drawn)
    /// stays, whatever the bounds say.
    fn evict(&mut self, cx: &mut App) {
        let mut dropped = Vec::new();
        if self.over() || self.released > 0 {
            let oldest_first: Vec<(u64, CacheKey)> = self.order.iter().map(|(tick, key)| (*tick, *key)).collect();
            for (tick, key) in oldest_first {
                let over = self.over();
                if !over && self.released == 0 {
                    break;
                }
                let Some(entry) = self.entries.get(&key) else {
                    continue;
                };
                if entry.users.count.get() > 0 || !(over || entry.users.released.get()) {
                    continue;
                }
                self.order.remove(&tick);
                if let Some(entry) = self.entries.remove(&key) {
                    self.forget(key, entry, &mut dropped);
                }
            }
        }
        self.trim.over.set(self.over());
        self.drop_later(dropped, cx);
    }

    /// The scheduled trim (a [`Use`] let go of the last user of an entry).
    fn trim(&mut self, cx: &mut App) {
        self.trim.scheduled.set(false);
        self.sync_pending_bytes();
        self.evict(cx);
    }

    /// Takes a removed entry off the books; its decoded picture goes into `dropped`.
    fn forget(&mut self, key: CacheKey, entry: CacheEntry, dropped: &mut Vec<Arc<RenderImage>>) {
        self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
        if !entry.accounted {
            self.pending.retain(|k| *k != key);
        }
        if entry.users.released.get() {
            self.released -= 1;
        }
        if let Some(Ok(image)) = entry.item.get() {
            dropped.push(image);
        }
    }

    fn drop_later(&self, dropped: Vec<Arc<RenderImage>>, cx: &mut App) {
        if !dropped.is_empty() {
            // After the frame being drawn (if any), across all windows. Nothing dropped is used by
            // an element of that frame or of the last frame drawn.
            cx.defer(move |cx| {
                for image in dropped {
                    cx.drop_image(image, None);
                }
            });
        }
    }

    /// `image`'s holder lets go of it: dropped at once (CPU copy and atlas tile, across all
    /// windows) if nothing draws it, else as soon as nothing does. Also clears it from GPUI's
    /// asset cache if anything ever loaded it directly.
    pub fn remove_image(&mut self, image: &Arc<Image>, cx: &mut App) {
        let key = CacheKey::Image(image.id());
        if let Some(entry) = self.entries.get(&key) {
            if entry.users.count.get() > 0 {
                // Another pane (or this view's own last frame) still draws it.
                if !entry.users.released.replace(true) {
                    self.released += 1;
                }
            } else if let Some(entry) = self.entries.remove(&key) {
                self.order.remove(&entry.used);
                let mut dropped = Vec::new();
                self.forget(key, entry, &mut dropped);
                self.drop_later(dropped, cx);
            }
        }
        image.clone().remove_asset(cx);
    }

    pub fn clear(&mut self, window: &mut Window, cx: &mut App) {
        self.order.clear();
        self.pending.clear();
        self.total_bytes = 0;
        self.released = 0;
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

    /// The decoded picture of `image`, if it is cached and its decode has finished.
    pub fn decoded(&self, image: &Arc<Image>) -> Option<Arc<RenderImage>> {
        self.entries.get(&CacheKey::Image(image.id())).and_then(|entry| entry.item.get()).and_then(Result::ok)
    }

    /// How many decodes this cache has started (one per entry it created): a count that moves
    /// while nothing changes on screen is a decode loop.
    pub fn decodes_started(&self) -> u64 {
        self.decodes
    }

    /// How many entries a drawn element uses (the last frame drawn, or the one being drawn).
    pub fn in_use(&self) -> usize {
        self.entries.values().filter(|entry| entry.users.count.get() > 0).count()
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

/// Lets go of `image` in [`shared_image_cache`] (if initialized): dropped with its GPU atlas tile
/// across all windows once nothing draws it ([`BoundedImageCache::remove_image`]), and removed
/// from GPUI's global asset table as belt-and-suspenders.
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
        renders: usize,
    }

    impl GalleryView {
        fn new(cache: Entity<BoundedImageCache>, images: Vec<Arc<Image>>) -> Self {
            Self { cache, images, direct_load: None, last_loaded: None, unbounded_asset: None, renders: 0 }
        }
    }

    /// A pane that draws one picture, shown through `cached`: GPUI replays its last paint while
    /// it is clean, without rendering it (so without calling the cache's `load`).
    struct PaneView {
        cache: Entity<BoundedImageCache>,
        image: Option<Arc<Image>>,
        renders: usize,
    }

    impl Render for PaneView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders += 1;
            let cache = self.cache.clone();
            div()
                .size(px(40.))
                .children(self.image.clone().map(|image| img(ImageSource::Image(image)).image_cache(&cache).size(px(32.))))
        }
    }

    /// The pane (cached) beside a gallery (rendered whenever it is notified).
    struct TwoPanes {
        pane: Entity<PaneView>,
        gallery: Entity<GalleryView>,
    }

    impl Render for TwoPanes {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(div().size(px(40.)).child(self.pane.clone().cached(gpui::StyleRefinement::default().size_full())))
                .child(self.gallery.clone())
        }
    }

    fn two_panes(
        cx: &mut TestAppContext,
        cache: &Entity<BoundedImageCache>,
        pane_image: Arc<Image>,
    ) -> (gpui::WindowHandle<TwoPanes>, Entity<PaneView>, Entity<GalleryView>) {
        let (pane, gallery) = cx.update(|cx| {
            (
                cx.new(|_| PaneView { cache: cache.clone(), image: Some(pane_image), renders: 0 }),
                cx.new(|_| GalleryView::new(cache.clone(), Vec::new())),
            )
        });
        let (p, g) = (pane.clone(), gallery.clone());
        let window = cx.add_window(move |_, _| TwoPanes { pane: p, gallery: g });
        cx.run_until_parked();
        (window, pane, gallery)
    }

    fn in_atlas<V: 'static>(cx: &mut TestAppContext, window: gpui::WindowHandle<V>, image: &RenderImage) -> bool {
        window.update(cx, |_, window, _| window.has_image_atlas_entry(image)).unwrap()
    }

    /// Steps the executor until it parks, at most `ticks` steps: whether it parked.
    fn settle(cx: &mut TestAppContext, ticks: usize) -> bool {
        for _ in 0..ticks {
            if !cx.executor().tick() {
                return true;
            }
        }
        false
    }

    impl Render for GalleryView {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.renders += 1;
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

        // Replacing uid 7's poster in `Thumbnails::set` lets go of `poster1` in `shared_image_cache`.
        // The view's last frame still draws it (the view hasn't rendered since), so it stays until
        // the view draws without it, and goes then, without waiting for the budget.
        thumbs.update(cx, |t, cx| t.set(7, poster2_bytes, cx));
        let poster2 = thumbs.read_with(cx, |t, _| t.get(7).expect("poster2").image.clone());
        cx.run_until_parked();
        cx.read(|app| assert!(cache.read(app).contains_image(&poster1), "still drawn: kept"));
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.run_until_parked();
        cx.read(|app| {
            let c = cache.read(app);
            assert!(!c.contains_image(&poster1), "replaced poster must go once nothing draws it");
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
            .update(cx, |view, _, cx| {
                view.images.clear();
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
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

    /// D-25 / B-10 / A-6 (c): one view draws more than the budget. Each finished decode used to
    /// evict a picture drawn earlier in the same frame, whose next render decoded it again: the
    /// view never came to rest.
    #[gpui::test]
    fn a_view_that_draws_more_than_the_budget_comes_to_rest(cx: &mut TestAppContext) {
        // Four 16x16 pictures (1 KiB each decoded) in one view, against a 2.5 KiB budget.
        let images: Vec<_> = (0..4).map(|i| test_png(16, 16, 60 + i)).collect();
        let cache = cx.update(|cx| BoundedImageCache::with_byte_budget(400, 2500, cx));
        let (cache_for_view, images_for_view) = (cache.clone(), images.clone());
        let window = cx.add_window(move |_, _| GalleryView::new(cache_for_view, images_for_view));
        let parked = settle(cx, 20_000);
        let (renders, decodes) = (
            window.read_with(cx, |view, _| view.renders).unwrap(),
            cache.read_with(cx, |cache, _| cache.decodes_started()),
        );
        assert!(parked, "the view never came to rest: {renders} renders and {decodes} decodes so far");
        assert_eq!(decodes, 4, "every picture decoded once");
        // A frame drawn at rest (a refresh) draws them all again without a decode.
        window.update(cx, |_, window, _| window.refresh()).unwrap();
        assert!(settle(cx, 20_000), "a refresh at rest started a loop");
        let rendered = cache.read_with(cx, |cache, _| images.iter().map(|i| cache.decoded(i)).collect::<Vec<_>>());
        for (i, render) in rendered.iter().enumerate() {
            let render = render.as_ref().unwrap_or_else(|| panic!("picture {i} isn't resident while it is drawn"));
            assert!(in_atlas(cx, window, render), "picture {i} has no atlas tile while it is drawn");
        }
        cache.read_with(cx, |cache, _| {
            assert_eq!(cache.total_bytes(), 4 * 1024, "over budget while what is drawn needs more");
            assert_eq!(cache.decodes_started(), 4, "a refresh draws them without decoding again");
        });
    }

    /// A-6 (b): a cached pane is replayed without calling `load`, so its picture's recency stood
    /// still while another view filled the cache: the picture was evicted and its atlas tile freed
    /// under the pane, which kept drawing that tile.
    #[gpui::test]
    fn a_cached_pane_keeps_its_tile_while_another_view_fills_the_cache(cx: &mut TestAppContext) {
        let shown = test_png(16, 16, 1);
        let cache = cx.update(|cx| BoundedImageCache::with_byte_budget(400, 2500, cx));
        let (window, pane, gallery) = two_panes(cx, &cache, shown.clone());
        let render = cache.read_with(cx, |c, _| c.decoded(&shown)).expect("the pane's picture is decoded");
        let pane_renders = pane.read_with(cx, |p, _| p.renders);
        assert!(in_atlas(cx, window, &render));

        // The gallery draws two more: 3 KiB against 2.5 KiB.
        let (b, c) = (test_png(16, 16, 2), test_png(16, 16, 3));
        gallery.update(cx, |g, cx| {
            g.images = vec![b.clone(), c.clone()];
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(pane.read_with(cx, |p, _| p.renders), pane_renders, "the pane was replayed, not rendered");
        assert!(in_atlas(cx, window, &render), "the replayed pane's picture lost its atlas tile");
        assert!(cache.read_with(cx, |c, _| c.contains_image(&shown)));

        // When the gallery lets its two go, the cache trims back to its budget.
        gallery.update(cx, |g, cx| {
            g.images.clear();
            cx.notify();
        });
        cx.run_until_parked();
        cache.read_with(cx, |c, _| {
            assert!(c.total_bytes() <= c.byte_budget(), "{} bytes left over a {} budget", c.total_bytes(), c.byte_budget());
            assert!(c.contains_image(&shown), "the pane still draws its picture");
        });
        assert!(in_atlas(cx, window, &render));
    }

    /// A-6 (a): a view that lets go of a picture (by content: the same bytes another pane draws)
    /// freed the other pane's atlas tile under it.
    #[gpui::test]
    fn releasing_a_picture_another_pane_draws_keeps_its_tile(cx: &mut TestAppContext) {
        let bytes = png_bytes(16, 16, 7);
        let drawn = Arc::new(Image::from_bytes(ImageFormat::Png, bytes.clone()));
        let released = Arc::new(Image::from_bytes(ImageFormat::Png, bytes));
        assert_eq!(drawn.id(), released.id(), "the same picture by content");
        let cache = cx.update(|cx| BoundedImageCache::with_byte_budget(400, 1 << 20, cx));
        let (window, pane, _gallery) = two_panes(cx, &cache, drawn.clone());
        let render = cache.read_with(cx, |c, _| c.decoded(&drawn)).expect("decoded");
        let pane_renders = pane.read_with(cx, |p, _| p.renders);

        // Another view (Settings → Account closing, say) lets go of its copy.
        cache.update(cx, |c, cx| c.remove_image(&released, cx));
        cx.run_until_parked();
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.run_until_parked();
        assert_eq!(pane.read_with(cx, |p, _| p.renders), pane_renders, "the pane was replayed, not rendered");
        assert!(in_atlas(cx, window, &render), "the pane's picture lost its atlas tile");
        assert!(cache.read_with(cx, |c, _| c.contains_image(&drawn)));

        // Once the pane stops drawing it too, the released picture goes at once (not by budget).
        pane.update(cx, |p, cx| {
            p.image = None;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(!cache.read_with(cx, |c, _| c.contains_image(&drawn)), "released and drawn by nobody: dropped");
        assert!(!in_atlas(cx, window, &render), "its atlas tile is freed");
    }
}
