//! The page cache: a clock-evicting map of page number to shared bytes,
//! bounded by `PRAGMA cache_size`.

use std::{
    collections::hash_map::Entry,
    hash::{BuildHasherDefault, Hasher},
};

use super::{PageData, Pager};

/// A small, fast hasher for page numbers.
///
/// Page numbers are dense sequential integers, so a multiplicative mix is
/// enough to spread them across hash buckets. Keeping the cache maps on this
/// hasher avoids the cost of the default `SipHash` on every page lookup.
#[derive(Default)]
pub(super) struct PageHasher(u64);

impl Hasher for PageHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = hash;
    }

    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.0 = u64::from(value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = value
            .wrapping_add(0x9e37_79b9_7f4a_7c15)
            .wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
}

/// Page number keyed map using [`PageHasher`].
pub(super) type PageMap<V> = std::collections::HashMap<u32, V, BuildHasherDefault<PageHasher>>;

/// The number of pages the cache makes room for when it is created.
///
/// The reference build allocates this many pages up front, so the first
/// reads of a database do not have to grow the cache.
pub const PCACHE_INIT_PAGES: usize = 20;

/// Number of consecutive pages read ahead for an isolated page miss.
const READAHEAD_INITIAL_PAGES: usize = 16;

/// Maximum number of consecutive pages read from the database file in one
/// positioned read once the access pattern looks sequential.
const READAHEAD_PAGES: usize = 64;

impl Pager {
    /// Marks a cached page as recently used.
    pub(super) fn touch_cached(&mut self, page_number: u32) {
        if let Some(referenced) = self.cache_ref.get_mut(&page_number) {
            *referenced = true;
        }
    }

    /// Number of consecutive pages to read ahead on a file cache miss.
    ///
    /// The window starts small so an isolated read does not pull in a whole
    /// region, and grows once the preceding page is already cached, which
    /// is what a sequential scan looks like. The window is bounded by the
    /// cache limit so read-ahead never loads more pages than the cache can
    /// hold.
    pub(super) fn readahead_pages(&self, page_number: u32) -> u32 {
        let preferred = if page_number > 1 && self.cache.contains_key(&(page_number - 1)) {
            READAHEAD_PAGES
        } else {
            READAHEAD_INITIAL_PAGES
        };
        self.cache_limit_pages().clamp(1, preferred) as u32
    }

    /// Adds a page to the cache and evicts clean pages beyond the limit.
    pub(super) fn insert_cached(&mut self, page_number: u32, data: PageData) {
        match self.cache.entry(page_number) {
            Entry::Occupied(mut e) => {
                e.insert(data);
                if let Some(referenced) = self.cache_ref.get_mut(&page_number) {
                    *referenced = true;
                } else {
                    self.cache_ref.insert(page_number, true);
                }
                // Existing cached page: size/peak/ring unchanged, so no eviction.
            }
            Entry::Vacant(e) => {
                e.insert(data);
                self.cache_ref.insert(page_number, true);
                self.cache_ring.push_back(page_number);
                self.cache_peak_pages = self.cache_peak_pages.max(self.cache.len() as i64);
                self.evict_to_limit();
            }
        }
    }

    /// The page cache limit from `PRAGMA cache_size`.
    ///
    /// A non-negative value is a page count; a negative value is KiB of
    /// cache, like SQLite. The default is SQLite's -2000 (2000 KiB). A
    /// negative value too small to hold a page yields a limit of zero, which
    /// is valid: the cache then keeps only pages that cannot be evicted
    /// (dirty ones).
    fn cache_limit_pages(&self) -> usize {
        let configured = self.cache_size.or_else(|| {
            let dcs = self.header.default_cache_size as i32;
            (dcs != 0).then_some(i64::from(dcs))
        });
        let value = configured.unwrap_or(-2000);
        let pages = if value >= 0 {
            value
        } else {
            value
                .saturating_neg()
                .saturating_mul(1024)
                .checked_div(i64::from(self.header.page_size.max(1)))
                .unwrap_or(0)
        };
        usize::try_from(pages).unwrap_or(usize::MAX)
    }

    /// Evicts clean pages until the cache fits its limit.
    ///
    /// The pager core calls this again whenever pages become evictable
    /// (after a commit clears the dirty set or a savepoint rollback restores
    /// one).
    pub(super) fn evict_to_limit(&mut self) {
        let limit = self.cache_limit_pages();
        while self.cache.len() > limit {
            if !self.evict_one() {
                break;
            }
        }
    }

    /// Evicts one clean page with the clock algorithm. Returns whether a
    /// page was evicted.
    fn evict_one(&mut self) -> bool {
        // Two passes are enough: the first clears reference bits, the
        // second evicts a clean page. Dirty pages are always skipped.
        let mut budget = self.cache_ring.len().saturating_mul(2).max(1);
        while budget > 0 {
            budget -= 1;
            let Some(page_number) = self.cache_ring.pop_front() else {
                return false;
            };
            // The ring and the cache are kept in step: every insert adds one
            // ring entry only for a new page, and every eviction removes both.
            // Looking the page up once in `cache_ref` avoids the extra
            // membership probe the old code did per clock step.
            let mut reference = match self.cache_ref.entry(page_number) {
                Entry::Occupied(entry) => entry,
                Entry::Vacant(_) => {
                    // Defensive path for a ring entry whose reference bit is
                    // gone: keep the dirty-page rule and evict clean bytes.
                    if self.dirty.contains(&page_number) {
                        self.cache_ring.push_back(page_number);
                        continue;
                    }
                    if self.cache.remove(&page_number).is_some() {
                        return true;
                    }
                    continue;
                }
            };
            if *reference.get() {
                *reference.get_mut() = false;
                self.cache_ring.push_back(page_number);
                continue;
            }
            if self.dirty.contains(&page_number) {
                // Never evict an uncommitted page: the journal may not hold
                // it yet. Clean pages named by a savepoint snapshot are safe
                // to evict: the snapshot owns its own handle to the bytes.
                self.cache_ring.push_back(page_number);
                continue;
            }
            self.cache.remove(&page_number);
            reference.remove();
            return true;
        }
        false
    }

    /// Rebuilds the clock ring after the cache was replaced wholesale.
    pub(super) fn reset_cache_ring(&mut self) {
        self.cache_ring.clear();
        self.cache_ref.clear();
        let mut pages: Vec<u32> = self.cache.keys().copied().collect();
        pages.sort_unstable();
        self.cache_ring.reserve(pages.len());
        self.cache_ref.reserve(pages.len());
        for page_number in pages {
            self.cache_ref.insert(page_number, true);
            self.cache_ring.push_back(page_number);
        }
    }

    /// Number of pages currently held in the page cache.
    #[cfg(test)]
    pub(super) fn cached_page_count(&self) -> usize {
        self.cache.len()
    }

    /// `PRAGMA cache_size` override for this connection.
    #[must_use]
    pub fn cache_size(&self) -> Option<i64> {
        self.cache_size
    }

    /// Sets `PRAGMA cache_size`.
    pub fn set_cache_size(&mut self, value: i64) {
        self.cache_size = Some(value);
        self.evict_to_limit();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// An empty pager whose cache behaves like a file database's: pages are
    /// clean and evictable. Clearing `dirty` is only sound because these
    /// tests never commit or read through the file.
    fn empty_pager(limit: i64) -> Pager {
        let mut pager = Pager::open_memory().unwrap();
        pager.dirty.clear();
        pager.cache.clear();
        pager.cache_ring.clear();
        pager.cache_ref.clear();
        pager.set_cache_size(limit);
        pager
    }

    fn assert_cache_invariants(pager: &Pager, contents: &BTreeMap<u32, Vec<u8>>, step: u32) {
        let limit = pager.cache_limit_pages();
        let cached = pager.cached_page_count();
        let dirty = pager.dirty.len();
        // Over the limit only when every remaining page is unevictable.
        assert!(
            cached <= limit.max(dirty),
            "step {step}: {cached} cached pages exceed max(limit {limit}, dirty {dirty})"
        );
        if cached > limit {
            assert_eq!(
                cached, dirty,
                "step {step}: clean pages survived over the limit"
            );
        }
        for (&page, data) in &pager.cache {
            assert_eq!(
                data.as_slice(),
                contents.get(&page).unwrap().as_slice(),
                "step {step}: page {page} has stale bytes"
            );
        }
        for &page in &pager.dirty {
            assert!(
                pager.cache.contains_key(&page),
                "step {step}: dirty page {page} was evicted"
            );
        }
        let mut ring: Vec<u32> = pager.cache_ring.iter().copied().collect();
        let mut sorted_ring = ring.clone();
        sorted_ring.sort_unstable();
        let mut keys: Vec<u32> = pager.cache.keys().copied().collect();
        keys.sort_unstable();
        assert_eq!(sorted_ring, keys, "step {step}: ring and cache disagree");
        ring.sort_unstable();
        ring.dedup();
        assert_eq!(
            ring.len(),
            pager.cache_ring.len(),
            "step {step}: the ring handed out a page twice"
        );
        assert_eq!(
            pager.cache_ref.len(),
            pager.cache.len(),
            "step {step}: reference bits and cache disagree"
        );
        for page in pager.cache.keys() {
            assert!(
                pager.cache_ref.contains_key(page),
                "step {step}: page {page} has no reference bit"
            );
        }
    }

    #[test]
    fn positive_cache_size_is_a_page_count() {
        let mut pager = empty_pager(7);
        assert_eq!(pager.cache_limit_pages(), 7);
        pager.set_cache_size(1);
        assert_eq!(pager.cache_limit_pages(), 1);
    }

    #[test]
    fn zero_cache_size_keeps_no_clean_pages() {
        let mut pager = empty_pager(0);
        assert_eq!(pager.cache_limit_pages(), 0);
        pager.insert_cached(2, PageData::from_owned(vec![2]));
        assert_eq!(pager.cached_page_count(), 0);
    }

    #[test]
    fn negative_cache_size_is_kib() {
        // 16 KiB of 4 KiB pages is four pages.
        let mut pager = empty_pager(-16);
        assert_eq!(pager.cache_limit_pages(), 4);
        // 3 KiB cannot hold a whole 4 KiB page.
        pager.set_cache_size(-3);
        assert_eq!(pager.cache_limit_pages(), 0);
        // The default is -2000 KiB: 500 pages of 4 KiB.
        pager.cache_size = None;
        assert_eq!(pager.cache_limit_pages(), 500);
    }

    #[test]
    fn negative_limit_follows_the_page_size() {
        let mut pager = empty_pager(-4);
        assert_eq!(pager.cache_limit_pages(), 1); // 4 KiB of 4 KiB pages
        pager.header.page_size = 1024;
        assert_eq!(pager.cache_limit_pages(), 4); // 4 KiB of 1 KiB pages
    }

    #[test]
    fn shrinking_the_limit_evicts_clean_pages_immediately() {
        let mut pager = empty_pager(8);
        for page in 1..=8 {
            pager.insert_cached(page, PageData::from_owned(vec![page as u8]));
        }
        assert_eq!(pager.cached_page_count(), 8);
        pager.set_cache_size(3);
        assert_eq!(pager.cached_page_count(), 3);
    }

    #[test]
    fn shrinking_the_limit_keeps_dirty_pages() {
        let mut pager = empty_pager(8);
        for page in 1..=5 {
            pager.dirty.insert(page);
            pager.insert_cached(page, PageData::from_owned(vec![page as u8]));
        }
        pager.set_cache_size(1);
        assert_eq!(pager.cached_page_count(), 5);
        for page in 1..=5 {
            assert!(pager.cache.contains_key(&page));
        }
    }

    #[test]
    fn reinserting_a_page_keeps_a_single_ring_entry() {
        let mut pager = empty_pager(8);
        pager.insert_cached(2, PageData::from_owned(vec![1]));
        pager.insert_cached(2, PageData::from_owned(vec![2]));
        assert_eq!(
            pager.cache_ring.iter().filter(|&&page| page == 2).count(),
            1
        );
        assert_eq!(pager.cache.get(&2).unwrap().as_slice(), &[2]);
        assert_eq!(pager.cache_ref.len(), 1);
    }

    #[test]
    fn dirty_pages_survive_pressure_but_clean_pages_do_not() {
        let mut pager = empty_pager(1);
        pager.dirty.insert(1);
        pager.insert_cached(1, PageData::from_owned(vec![1]));
        for page in 2..=32 {
            pager.insert_cached(page, PageData::from_owned(vec![page as u8]));
        }
        assert!(pager.cache.contains_key(&1));
        assert_eq!(pager.cached_page_count(), 1);
    }

    #[test]
    fn a_touched_page_gets_a_second_chance() {
        let mut pager = empty_pager(2);
        pager.insert_cached(1, PageData::from_owned(vec![1]));
        pager.insert_cached(2, PageData::from_owned(vec![2]));
        // Both pages already had their reference bit cleared by an earlier
        // clock pass; touching page 1 gives only it a second chance.
        pager.cache_ref.insert(1, false);
        pager.cache_ref.insert(2, false);
        pager.touch_cached(1);
        pager.insert_cached(3, PageData::from_owned(vec![3]));
        assert!(pager.cache.contains_key(&1));
        assert!(pager.cache.contains_key(&3));
        assert!(!pager.cache.contains_key(&2));
    }

    #[test]
    fn reset_rebuilds_the_ring_from_the_replaced_cache() {
        let mut pager = empty_pager(4);
        for page in [3, 1, 2, 1, 3] {
            pager.insert_cached(page, PageData::from_owned(vec![page as u8]));
        }
        // Wholesale replacement, as a savepoint rollback does.
        pager.cache = pager
            .cache
            .iter()
            .filter(|(page, _)| **page != 2)
            .map(|(page, data)| (*page, data.clone()))
            .collect();
        pager.reset_cache_ring();
        let mut ring: Vec<u32> = pager.cache_ring.iter().copied().collect();
        ring.sort_unstable();
        assert_eq!(ring, vec![1, 3]);
        assert_eq!(pager.cache_ref.len(), 2);
        assert!(pager.cache_ref.values().all(|&referenced| referenced));
    }

    /// A tiny deterministic generator, so the model test never depends on
    /// time or on hash iteration order.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut state = self.0;
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            self.0 = state;
            state
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }
    }

    #[test]
    fn cache_matches_a_model_under_random_operations() {
        let mut pager = empty_pager(4);
        let mut rng = Rng(0x5eed_1234_abcd_0001);
        let mut contents: BTreeMap<u32, Vec<u8>> = BTreeMap::new();

        for step in 0..2_000u32 {
            match rng.below(10) {
                // A page read: insert clean bytes.
                0..=5 => {
                    let page = 1 + rng.below(24) as u32;
                    let data = vec![(rng.next() & 0xff) as u8; 8];
                    contents.insert(page, data.clone());
                    pager.insert_cached(page, PageData::from_owned(data));
                }
                // A page write: the page becomes dirty before insertion.
                6..=7 => {
                    let page = 1 + rng.below(24) as u32;
                    let data = vec![(rng.next() & 0xff) as u8; 8];
                    contents.insert(page, data.clone());
                    pager.dirty.insert(page);
                    pager.insert_cached(page, PageData::from_owned(data));
                }
                // A cache size change, including zero and negative values.
                8 => {
                    let value = rng.below(16) as i64 - 4;
                    pager.set_cache_size(value);
                }
                // A wholesale ring rebuild.
                9 if rng.below(4) == 0 => pager.reset_cache_ring(),
                // A read hit.
                _ => {
                    let page = 1 + rng.below(24) as u32;
                    if pager.cache.contains_key(&page) {
                        pager.touch_cached(page);
                    }
                }
            }
            assert_cache_invariants(&pager, &contents, step);
        }
    }
}
