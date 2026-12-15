use crate::cache::LruCache;
use crate::metadata::MediaMetadata;
use crate::scanner::MediaEntry;
use slint::Image;
use std::collections::HashSet;
use std::sync::Arc;

use super::{
    MAX_CACHED_PAGES, MAX_EXIF_CACHE, MAX_SINGLE_UI_THUMB_BYTES, MAX_UI_THUMBS, PAGE_SIZE,
    ui_thumb_budget_bytes,
};

#[inline]
fn image_pixel_bytes(img: &Image) -> usize {
    let sz = img.size();
    (sz.width as usize)
        .saturating_mul(sz.height as usize)
        .saturating_mul(4)
        .max(1)
}

pub(super) struct UiThumbLru {
    inner: LruCache<u128, Image>,
}

impl UiThumbLru {
    pub(super) fn for_thumb_size(thumb_max_size: u32) -> Self {
        Self::with_limits(MAX_UI_THUMBS, ui_thumb_budget_bytes(thumb_max_size))
    }

    pub(super) fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            inner: LruCache::with_limits(max_entries, max_bytes, MAX_SINGLE_UI_THUMB_BYTES),
        }
    }

    pub(super) fn reset_for_thumb_size(&mut self, thumb_max_size: u32) {
        self.inner = LruCache::with_limits(
            MAX_UI_THUMBS,
            ui_thumb_budget_bytes(thumb_max_size),
            MAX_SINGLE_UI_THUMB_BYTES,
        );
    }

    #[inline]
    pub(super) fn contains(&self, key: u128) -> bool {
        self.inner.contains_key(&key)
    }

    #[inline]
    pub(super) fn get(&mut self, key: u128) -> Option<Image> {
        self.inner.get_cloned(&key)
    }

    pub(super) fn insert(&mut self, key: u128, img: Image) {
        let weight = image_pixel_bytes(&img);
        self.inner.insert_weighted(key, img, weight);
    }

    pub(super) fn clear(&mut self) {
        self.inner.clear();
    }
}

pub(super) struct PageLru {
    inner: LruCache<usize, Vec<Arc<MediaEntry>>>,
    pub(super) in_flight: HashSet<usize>,
}

impl PageLru {
    pub(super) fn new() -> Self {
        Self {
            inner: LruCache::with_capacity(MAX_CACHED_PAGES),
            in_flight: HashSet::new(),
        }
    }

    pub(super) fn clear(&mut self) {
        self.inner.clear();
        self.in_flight.clear();
    }

    #[inline]
    pub(super) fn contains_page(&self, page: usize) -> bool {
        self.inner.contains_key(&page)
    }

    pub(super) fn iter_pages(&self) -> impl Iterator<Item = (&usize, &Vec<Arc<MediaEntry>>)> {
        self.inner.iter()
    }

    pub(super) fn get_item(&self, idx: usize) -> Option<&Arc<MediaEntry>> {
        let page = idx / PAGE_SIZE;
        let local = idx % PAGE_SIZE;
        self.inner.peek(&page)?.get(local)
    }

    pub(super) fn get_item_touch(&mut self, idx: usize) -> Option<Arc<MediaEntry>> {
        let page = idx / PAGE_SIZE;
        let local = idx % PAGE_SIZE;
        self.inner
            .get_and_touch(&page, |items| items.get(local).cloned())?
    }

    pub(super) fn insert(&mut self, page: usize, items: Vec<MediaEntry>) {
        self.in_flight.remove(&page);
        let wrapped: Vec<Arc<MediaEntry>> = items.into_iter().map(Arc::new).collect();
        self.inner.insert(page, wrapped);
    }
}

pub(super) struct ExifLru {
    inner: LruCache<String, MediaMetadata>,
}

impl ExifLru {
    pub(super) fn new() -> Self {
        Self {
            inner: LruCache::with_capacity(MAX_EXIF_CACHE),
        }
    }

    pub(super) fn get(&mut self, key: &str) -> Option<MediaMetadata> {
        self.inner.get_cloned(key)
    }

    pub(super) fn insert(&mut self, key: String, val: MediaMetadata) {
        self.inner.insert(key, val);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_entry(name: &str) -> MediaEntry {
        MediaEntry {
            library_id: 1,
            name: name.to_string(),
            path: format!("C:\\{name}"),
            relative_path: format!("lib:1/{name}"),
            parent_folder: "lib:1".to_string(),
            mime_type: "image/jpeg".to_string(),
            media_type: "image".to_string(),
            size: 100,
            last_modified: 1000,
            width: 100,
            height: 100,
            duration_ms: 0,
        }
    }

    fn dummy_meta(size: u64) -> MediaMetadata {
        MediaMetadata {
            size,
            width: Some(100),
            height: Some(100),
            duration_ms: None,
            video_codec: None,
            date_taken: None,
            camera_make: None,
            camera_model: None,
            lens: None,
            iso: None,
            aperture: None,
            shutter_speed: None,
            focal_length: None,
        }
    }

    #[test]
    fn page_lru_evicts_least_recently_used_and_preserves_touched() {
        let mut lru = PageLru::new();
        for p in 0..MAX_CACHED_PAGES {
            lru.insert(p, vec![dummy_entry(&format!("p{p}.jpg"))]);
        }
        // Touch page 0 so page 1 becomes the oldest
        assert!(lru.get_item_touch(0).is_some());
        // Insert one more page -> page 1 evicted, page 0 kept
        lru.insert(MAX_CACHED_PAGES, vec![dummy_entry("extra.jpg")]);
        assert!(lru.get_item(0).is_some());
        assert!(lru.get_item(PAGE_SIZE).is_none());
        assert!(lru.get_item(MAX_CACHED_PAGES * PAGE_SIZE).is_some());
    }

    #[test]
    fn exif_lru_respects_capacity_and_compaction() {
        let mut lru = ExifLru::new();
        for i in 0..MAX_EXIF_CACHE {
            lru.insert(format!("k{i}"), dummy_meta(i as u64));
        }
        // Repeatedly touch k0 to trigger compaction
        for _ in 0..(MAX_EXIF_CACHE * 5) {
            assert_eq!(lru.get("k0").unwrap().size, 0);
        }
        // Insert new entry -> k1 should be evicted, k0 kept
        lru.insert("new".to_string(), dummy_meta(999));
        assert!(lru.get("k0").is_some());
        assert!(lru.get("k1").is_none());
        assert_eq!(lru.get("new").unwrap().size, 999);
    }

    #[test]
    fn ui_thumb_lru_evicts_by_vram_byte_budget() {
        let make_img = |w: u32, h: u32| -> Image {
            Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h))
        };
        // Budget for exactly three 100x100 RGBA thumbnails (3 * 40,000 = 120,000 bytes)
        let mut lru = UiThumbLru::with_limits(100, 3 * 100 * 100 * 4);
        lru.insert(1, make_img(100, 100));
        lru.insert(2, make_img(100, 100));
        lru.insert(3, make_img(100, 100));
        // Touch key 1 so key 2 becomes LRU
        assert!(lru.get(1).is_some());

        // Inserting key 4 exceeds 120,000 bytes -> evicts key 2
        lru.insert(4, make_img(100, 100));
        assert!(lru.contains(1));
        assert!(!lru.contains(2));
        assert!(lru.contains(3));
        assert!(lru.contains(4));

        // Inserting a larger 140x140 image (78,400 bytes) evicts the two oldest (3 and 1)
        // while keeping the most recent (4: 40,000 bytes, total 118,400 <= 120,000 bytes).
        lru.insert(5, make_img(140, 140));
        assert!(lru.contains(5));
        assert!(lru.contains(4));
        assert!(!lru.contains(3));
        assert!(!lru.contains(1));
    }

    #[test]
    fn ui_thumb_budget_scales_with_thumb_quality() {
        assert_eq!(ui_thumb_budget_bytes(300), 96 * 1024 * 1024);
        assert_eq!(ui_thumb_budget_bytes(400), 96 * 1024 * 1024);
        assert_eq!(ui_thumb_budget_bytes(500), 160 * 1024 * 1024);
        assert_eq!(ui_thumb_budget_bytes(600), 224 * 1024 * 1024);

        let mut lru = UiThumbLru::for_thumb_size(400);
        let img = Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(32, 32));
        lru.insert(42, img);
        assert!(lru.contains(42));
        lru.reset_for_thumb_size(600);
        assert!(!lru.contains(42));
    }
}
