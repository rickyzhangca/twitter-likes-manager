//! Bounded image cache: archived photos are full-size originals, so keeping
//! every decoded image alive while scrolling 16k likes would exhaust memory.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::Arc;

use gpui_kit::{
    App, AppContext as _, Entity, ImageCache, ImageCacheError, ImageCacheItem, RenderImage,
    Resource, Window,
};

pub struct LruImageCache {
    items: HashMap<u64, (ImageCacheItem, u64)>,
    clock: u64,
    capacity: usize,
}

impl LruImageCache {
    pub fn new(capacity: usize, cx: &mut App) -> Entity<Self> {
        cx.new(|_| Self {
            items: HashMap::new(),
            clock: 0,
            capacity,
        })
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

        self.clock += 1;
        let clock = self.clock;
        let entry = self
            .items
            .entry(key)
            .or_insert_with(|| (ImageCacheItem::new(resource, cx), clock));
        entry.1 = clock;
        let result = entry.0.use_image(window);

        while self.items.len() > self.capacity {
            let Some(oldest) = self
                .items
                .iter()
                .filter(|(other, _)| **other != key)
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
