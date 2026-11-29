//! Bounded GPU image cache for avatars and server pictures.
//!
//! GPUI's default global image cache retains every decoded `RenderImage` in the GPU sprite atlas
//! forever. Views that draw user avatars (`UserAvatar`) or server pictures (`ServerBar`,
//! `BrowseView`) route their `img(...)` elements through [`shared_image_cache`] so evicted entries
//! release their atlas tiles via `cx.drop_image`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Entity, Global, ImageCache, ImageCacheError, ImageCacheItem, RenderImage, Resource, Window,
    hash,
};

/// Default maximum number of decoded images kept resident in the shared cache.
/// Matches `avatars::MAX_LOADED` (400) so on-screen avatars and server pictures stay resident
/// without letting the GPU sprite atlas grow unboundedly.
pub const DEFAULT_IMAGE_CACHE_CAPACITY: usize = 400;

struct CacheEntry {
    item: ImageCacheItem,
    used: u64,
}

/// An LRU-bounded [`gpui::ImageCache`] that drops evicted textures from the GPU sprite atlas.
pub struct BoundedImageCache {
    capacity: usize,
    clock: u64,
    entries: HashMap<u64, CacheEntry>,
    order: BTreeMap<u64, u64>,
}

impl BoundedImageCache {
    /// Creates a bounded image cache holding at most `capacity` (minimum 1) decoded images.
    pub fn new(capacity: usize, cx: &mut App) -> Entity<Self> {
        let capacity = capacity.max(1);
        let entity = cx.new(|_| Self {
            capacity,
            clock: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        });
        cx.observe_release(&entity, |cache, cx| {
            cache.order.clear();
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
        let key = hash(resource);
        self.clock += 1;
        let tick = self.clock;
        if let Some(entry) = self.entries.get_mut(&key) {
            self.order.remove(&entry.used);
            entry.used = tick;
            self.order.insert(tick, key);
            return entry.item.use_image(window);
        }

        let item = ImageCacheItem::new(resource, cx);
        let result = item.use_image(window);
        self.entries.insert(key, CacheEntry { item, used: tick });
        self.order.insert(tick, key);
        self.evict(cx);
        result
    }

    fn evict(&mut self, cx: &mut App) {
        let mut dropped = Vec::new();
        while self.entries.len() > self.capacity {
            let Some((_, oldest_key)) = self.order.pop_first() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest_key)
                && let Some(Ok(image)) = entry.item.get()
            {
                dropped.push(image);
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

    pub fn clear(&mut self, window: &mut Window, cx: &mut App) {
        self.order.clear();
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
}

struct SharedImageCache(Entity<BoundedImageCache>);

impl Global for SharedImageCache {}

/// Returns the process-wide bounded image cache for avatars and server pictures,
/// creating it on first use.
pub fn shared_image_cache(cx: &mut App) -> Entity<BoundedImageCache> {
    if let Some(global) = cx.try_global::<SharedImageCache>() {
        return global.0.clone();
    }
    let cache = BoundedImageCache::new(DEFAULT_IMAGE_CACHE_CAPACITY, cx);
    cx.set_global(SharedImageCache(cache.clone()));
    cache
}
