//! Shared page cache with CLOCK replacement.
//!
//! Entries are immutable page *versions* keyed by `(page id, version)`, where
//! version is the global WAL frame number that produced the image, or 0 for
//! the image stored in the main database file. Because versions never
//! change, readers can share them freely through `Arc` without latches.
//!
//! "Pinning" is the `Arc` reference count: evicting an entry only drops the
//! cache's reference, so a page still being read stays alive until the
//! reader is done with it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::page::{Page, PageId};

pub type CacheKey = (PageId, u64);

struct Slot {
    key: CacheKey,
    page: Arc<Page>,
    referenced: bool,
}

struct Inner {
    capacity: usize,
    slots: Vec<Option<Slot>>,
    map: HashMap<CacheKey, usize>,
    hand: usize,
    hits: u64,
    misses: u64,
}

pub struct PageCache {
    inner: Mutex<Inner>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
    pub capacity: usize,
}

impl PageCache {
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(8);
        PageCache {
            inner: Mutex::new(Inner {
                capacity,
                slots: Vec::with_capacity(capacity),
                map: HashMap::with_capacity(capacity),
                hand: 0,
                hits: 0,
                misses: 0,
            }),
        }
    }

    pub fn get(&self, key: CacheKey) -> Option<Arc<Page>> {
        let mut c = crate::db::lock(&self.inner);
        match c.map.get(&key).copied() {
            Some(i) => {
                c.hits += 1;
                let slot = c.slots[i].as_mut().expect("mapped slot is occupied");
                slot.referenced = true;
                Some(slot.page.clone())
            }
            None => {
                c.misses += 1;
                None
            }
        }
    }

    pub fn insert(&self, key: CacheKey, page: Arc<Page>) {
        let mut c = crate::db::lock(&self.inner);
        if let Some(&i) = c.map.get(&key) {
            c.slots[i] = Some(Slot {
                key,
                page,
                referenced: true,
            });
            return;
        }
        let slot = Slot {
            key,
            page,
            referenced: false,
        };
        if c.slots.len() < c.capacity {
            let i = c.slots.len();
            c.slots.push(Some(slot));
            c.map.insert(key, i);
            return;
        }
        // CLOCK: sweep the hand, giving referenced pages a second chance.
        loop {
            let i = c.hand;
            c.hand = (c.hand + 1) % c.capacity;
            match c.slots[i].as_mut() {
                None => {
                    c.slots[i] = Some(slot);
                    c.map.insert(key, i);
                    return;
                }
                Some(s) if s.referenced => s.referenced = false,
                Some(s) => {
                    let old = s.key;
                    c.map.remove(&old);
                    c.slots[i] = Some(slot);
                    c.map.insert(key, i);
                    return;
                }
            }
        }
    }

    pub fn invalidate(&self, key: CacheKey) {
        let mut c = crate::db::lock(&self.inner);
        if let Some(i) = c.map.remove(&key) {
            c.slots[i] = None;
        }
    }

    /// A thread panicked while changing the cache.
    pub fn is_poisoned(&self) -> bool {
        self.inner.is_poisoned()
    }

    pub fn stats(&self) -> CacheStats {
        let c = crate::db::lock(&self.inner);
        CacheStats {
            hits: c.hits,
            misses: c.misses,
            entries: c.map.len(),
            capacity: c.capacity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_keeps_hot_page_through_a_scan() {
        let cache = PageCache::new(8);
        let hot = (1, 0);
        cache.insert(hot, Arc::new(Page::new()));
        for i in 0..100u32 {
            // touch the hot page between every scanned page
            assert!(cache.get(hot).is_some(), "hot page evicted at step {i}");
            cache.insert((1000 + i, 0), Arc::new(Page::new()));
        }
    }

    #[test]
    fn evicted_page_stays_alive_while_referenced() {
        let cache = PageCache::new(8);
        cache.insert((1, 0), Arc::new(Page::new()));
        let held = cache.get((1, 0)).unwrap();
        for i in 0..64u32 {
            cache.insert((100 + i, 0), Arc::new(Page::new()));
        }
        assert_eq!(held.as_bytes().len(), crate::page::PAGE_SIZE);
    }
}
