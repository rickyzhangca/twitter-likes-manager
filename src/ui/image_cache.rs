//! Bounded image cache: archived photos are full-size originals, so keeping
//! every decoded image alive while scrolling 16k likes would exhaust memory.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::Arc;

use gpui_kit::{
    App, AppContext as _, Entity, ImageCache, ImageCacheError, ImageCacheItem, RenderImage,
    Resource, Window,
};

/// Least-recently-used by frame: an image drawn in the current frame is never
/// evicted, so a screen showing more images than `capacity` (the grid view)
/// grows the cache instead of evicting images that are still loading.
pub struct LruImageCache {
    items: HashMap<u64, (ImageCacheItem, u64)>,
    frame: u64,
    capacity: usize,
}

impl LruImageCache {
    pub fn new(capacity: usize, cx: &mut App) -> Entity<Self> {
        cx.new(|_| Self {
            items: HashMap::new(),
            frame: 1,
            capacity,
        })
    }

    /// Call once per window render, before any image is drawn.
    pub fn begin_frame(&mut self) {
        self.frame += 1;
    }
}

impl ImageCache for LruImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let mut hasher = DefaultHasher::new();
        resource.hash(&mut hasher);
        let key = hasher.finish();

        let frame = self.frame;
        let entry = self
            .items
            .entry(key)
            .or_insert_with(|| (ImageCacheItem::new(resource, cx), frame));
        entry.1 = frame;
        let result = entry.0.use_image(window);

        while self.items.len() > self.capacity {
            let Some(oldest) = self
                .items
                .iter()
                .filter(|(_, (_, used))| *used < frame)
                .min_by_key(|(_, (_, used))| *used)
                .map(|(other, _)| *other)
            else {
                break;
            };
            if let Some((item, _)) = self.items.remove(&oldest)
                && let Some(Ok(image)) = item.get()
            {
                cx.drop_image(image, Some(window));
            }
        }

        result
    }
}
