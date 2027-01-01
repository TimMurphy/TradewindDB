//! Pages that have been read, and may be needed again.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use super::pager::{Page, PageNo};

/// The number of a page, and its version, which is the commit that wrote it, or 0 if it is
/// from the main file.
pub type PageKey = (PageNo, u64);

type Pages = HashMap<PageKey, Arc<Page>, BuildHasherDefault<PageHasher>>;

/// The pages that have been used recently, up to a certain number.
///
/// There are two parts. Whatever is used goes to the young one. Once that has half of the
/// pages, it becomes the old one, and what was in that one and hasn't been used since is
/// forgotten.
pub struct Cache {
    young: Pages,
    old: Pages,
    /// The most pages for each part.
    half: usize,
}

impl Cache {
    pub fn new(pages: usize) -> Cache {
        Cache {
            young: Pages::default(),
            old: Pages::default(),
            half: (pages / 2).max(1),
        }
    }

    /// Sets how many pages to keep, from the next one on that is added.
    pub fn set_pages(&mut self, pages: usize) {
        self.half = (pages / 2).max(1);
    }

    /// The page, if it is here, which counts as using it.
    pub fn use_page(&mut self, key: &PageKey) -> Option<&Arc<Page>> {
        if !self.young.contains_key(key) {
            let page = self.old.remove(key)?;
            self.insert(*key, page);
        }
        self.young.get(key)
    }

    pub fn insert(&mut self, key: PageKey, page: Arc<Page>) {
        if self.young.len() >= self.half {
            self.old = std::mem::take(&mut self.young);
        }
        self.old.remove(&key);
        self.young.insert(key, page);
    }

    pub fn remove(&mut self, key: &PageKey) -> Option<Arc<Page>> {
        self.young.remove(key).or_else(|| self.old.remove(key))
    }

    /// Forgets the pages that came from the main file.
    pub fn forget_main(&mut self) {
        for part in [&mut self.young, &mut self.old] {
            part.retain(|&(_, version), _| version != 0);
        }
    }

    pub fn clear(&mut self) {
        self.young.clear();
        self.old.clear();
    }
}

/// Spreads the numbers of pages well enough, and takes much less time than the standard
/// library's, which would also withstand keys chosen to collide.
#[derive(Default)]
pub struct PageHasher(u64);

impl Hasher for PageHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }

    fn write_u32(&mut self, number: u32) {
        self.write_u64(u64::from(number));
    }

    fn write_u64(&mut self, number: u64) {
        self.0 = (self.0.rotate_left(5) ^ number).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    /// The map goes by both the highest bits and the lowest, and only the highest are good.
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }
}

#[cfg(test)]
mod tests {
    use super::super::pager::PAGE_SIZE;
    use super::*;

    fn found(cache: &mut Cache, key: &PageKey) -> bool {
        cache.use_page(key).is_some()
    }

    fn page(content: u8) -> Arc<Page> {
        Arc::new([content; PAGE_SIZE])
    }

    #[test]
    fn what_is_used_stays() {
        let mut cache = Cache::new(10);
        cache.insert((1, 0), page(1));
        for no in 2..100 {
            cache.insert((no, 0), page(no as u8));
            assert_eq!(cache.use_page(&(1, 0)).unwrap()[0], 1);
            assert!(cache.young.len() + cache.old.len() <= 10);
        }
        assert!(found(&mut cache, &(99, 0)) && !found(&mut cache, &(50, 0)));
    }

    #[test]
    fn pages_are_found_in_both_parts() {
        let mut cache = Cache::new(4);
        for no in 1..=4 {
            cache.insert((no, u64::from(no % 2)), page(no as u8));
        }
        assert_eq!((cache.young.len(), cache.old.len()), (2, 2));
        assert_eq!(cache.remove(&(1, 1)).unwrap()[0], 1);
        assert_eq!(cache.remove(&(3, 1)).unwrap()[0], 3);
        assert!(cache.remove(&(1, 1)).is_none());
        cache.insert((1, 1), page(5));
        cache.forget_main();
        assert!(
            !found(&mut cache, &(2, 0))
                && !found(&mut cache, &(4, 0))
                && found(&mut cache, &(1, 1))
        );
        cache.clear();
        assert!(!found(&mut cache, &(1, 1)));
    }

    /// The old content mustn't come back after the new one has been forgotten.
    #[test]
    fn a_page_is_only_there_once() {
        let mut cache = Cache::new(4);
        for no in 1..=3 {
            cache.insert((no, 0), page(0));
        }
        cache.insert((1, 0), page(1));
        cache.remove(&(1, 0));
        assert!(!found(&mut cache, &(1, 0)));
    }
}
