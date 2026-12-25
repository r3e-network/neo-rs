use neo_primitives::codec::IoResult;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::Header;
use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::collections::VecDeque;

/// Maximum number of verified headers retained in [`HeaderCache`].
pub const MAX_HEADERS: usize = 50_000;

/// Lightweight snapshot of the cached chain tip used to verify its successor
/// without cloning the full cached [`Header`].
pub(crate) struct HeaderCacheTip {
    pub(crate) version: u32,
    pub(crate) index: u32,
    pub(crate) timestamp: u64,
    pub(crate) next_consensus: UInt160,
    pub(crate) hash: IoResult<UInt256>,
}

/// Thread-safe bounded FIFO cache of recently verified block headers.
#[derive(Debug, Default)]
pub struct HeaderCache {
    headers: RwLock<VecDeque<Header>>,
}

impl HeaderCache {
    /// Creates an empty header cache that grows on demand up to [`MAX_HEADERS`].
    pub fn new() -> Self {
        Self {
            headers: RwLock::new(VecDeque::new()),
        }
    }

    /// Returns the number of headers currently retained in the cache.
    #[inline]
    pub fn count(&self) -> usize {
        self.read().len()
    }

    /// Returns `true` if the cache has reached [`MAX_HEADERS`].
    #[inline]
    pub fn full(&self) -> bool {
        self.count() >= MAX_HEADERS
    }

    /// Returns the most recently added header, if any.
    #[inline]
    pub fn last(&self) -> Option<Header> {
        self.read().back().cloned()
    }

    /// Returns a lightweight snapshot of the most recently added header, if any.
    #[inline]
    pub(crate) fn last_tip(&self) -> Option<HeaderCacheTip> {
        let headers = self.read();
        let last = headers.back()?;
        Some(HeaderCacheTip {
            version: last.version(),
            index: last.index(),
            timestamp: last.timestamp(),
            next_consensus: *last.next_consensus(),
            hash: last.try_hash(),
        })
    }

    /// Returns the newest cached index without cloning the header's witness.
    #[inline]
    pub fn last_index(&self) -> Option<u32> {
        self.read().back().map(Header::index)
    }

    /// Returns the block index of the oldest cached header, if any.
    #[inline]
    pub fn first_index(&self) -> Option<u32> {
        self.read()
            .front()
            .map(neo_protocol::payloads::Header::index)
    }

    /// Returns an iterator over a snapshot of the currently cached headers.
    pub fn iter(&self) -> HeaderCacheIter {
        let snapshot = self.read().iter().cloned().collect::<Vec<_>>();
        HeaderCacheIter {
            inner: snapshot.into_iter(),
        }
    }

    /// Returns the cached header at block `index`, if retained.
    #[inline]
    pub fn get(&self, index: u32) -> Option<Header> {
        let headers = self.read();
        let first = headers.front()?;
        if index < first.index() {
            return None;
        }
        let offset = index.checked_sub(first.index())? as usize;
        headers.get(offset).cloned()
    }

    /// Appends `header` to the cache, returning `false` if the cache is full or non-contiguous.
    pub fn add(&self, header: Header) -> bool {
        let mut headers = self.write();
        if headers.len() >= MAX_HEADERS {
            return false;
        }
        if let Some(last) = headers.back()
            && header.index() != last.index().saturating_add(1)
        {
            return false;
        }
        headers.push_back(header);
        true
    }

    /// Appends `header` only when it extends the cached chain tip.
    ///
    /// Unlike [`Self::add`], this also checks that `header.prev_hash()` is the
    /// hash of the cached tip, so a header verified against the cache can be
    /// retained without risking a fork or gap in the cached chain.
    pub fn add_linked(&self, header: Header) -> bool {
        let mut headers = self.write();
        if headers.len() >= MAX_HEADERS {
            return false;
        }
        if let Some(last) = headers.back() {
            if header.index() != last.index().saturating_add(1) {
                return false;
            }
            match last.try_hash() {
                Ok(last_hash) if last_hash == *header.prev_hash() => {}
                _ => return false,
            }
        }
        headers.push_back(header);
        true
    }

    /// Removes and returns the oldest header from the cache, if any.
    pub fn try_remove_first(&self) -> Option<Header> {
        self.write().pop_front()
    }

    /// Removes all cached headers up to and including `up_to_index`, returning the number removed.
    pub fn remove_up_to(&self, up_to_index: u32) -> usize {
        let mut headers = self.write();
        let mut removed = 0;
        while let Some(front) = headers.front() {
            if front.index() > up_to_index {
                break;
            }
            headers.pop_front();
            removed += 1;
        }
        removed
    }

    /// Clears all cached headers and optionally seeds the cache with `tip`.
    pub fn reset_to_tip(&self, tip: Option<Header>) {
        let mut headers = self.write();
        headers.clear();
        if let Some(header) = tip {
            headers.push_back(header);
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, VecDeque<Header>> {
        self.headers.read()
    }

    fn write(&self) -> RwLockWriteGuard<'_, VecDeque<Header>> {
        self.headers.write()
    }
}

/// Owned iterator over a snapshot of headers from [`HeaderCache`].
#[derive(Debug)]
pub struct HeaderCacheIter {
    inner: std::vec::IntoIter<Header>,
}

impl Iterator for HeaderCacheIter {
    type Item = Header;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}

impl ExactSizeIterator for HeaderCacheIter {
    fn len(&self) -> usize {
        self.inner.len()
    }
}

impl IntoIterator for &HeaderCache {
    type Item = Header;
    type IntoIter = HeaderCacheIter;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl FromIterator<Header> for HeaderCache {
    fn from_iter<T: IntoIterator<Item = Header>>(iter: T) -> Self {
        let mut headers = VecDeque::new();
        for header in iter {
            if headers.len() >= MAX_HEADERS {
                headers.pop_front();
            }
            headers.push_back(header);
        }
        Self {
            headers: RwLock::new(headers),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_header(index: u32) -> Header {
        let mut header = Header::new();
        header.set_index(index);
        header
    }

    #[test]
    fn last_index_matches_the_cached_header_after_changes() {
        let cache = HeaderCache::new();
        assert_eq!(cache.last_index(), None);
        assert!(cache.add(make_header(0)));
        assert!(cache.add(make_header(1)));
        assert_eq!(cache.last_index(), Some(1));
        assert_eq!(cache.remove_up_to(1), 2);
        assert_eq!(cache.last_index(), None);

        let mut tip = make_header(u32::MAX);
        tip.witness = neo_protocol::witness::Witness::new_with_scripts(vec![1; 330], vec![2; 252]);
        cache.reset_to_tip(Some(tip));
        assert_eq!(cache.last_index(), Some(u32::MAX));
        assert_eq!(
            cache.last_index(),
            cache.last().map(|header| header.index())
        );
        cache.reset_to_tip(None);
        assert_eq!(cache.last_index(), None);

        // FromIterator accepts sparse snapshots. Do not infer the tip from count.
        let sparse: HeaderCache = [make_header(10), make_header(23)].into_iter().collect();
        assert_eq!(sparse.last_index(), Some(23));
    }

    #[test]
    fn refuses_to_add_when_full() {
        let cache = HeaderCache::new();
        for index in 0..(MAX_HEADERS as u32) {
            assert!(cache.add(make_header(index)));
        }
        assert!(cache.full());
        assert_eq!(cache.last().unwrap().index(), (MAX_HEADERS - 1) as u32);
        assert!(!cache.add(make_header(MAX_HEADERS as u32)));
        assert_eq!(cache.count(), MAX_HEADERS);
        assert!(cache.get(MAX_HEADERS as u32).is_none());
    }

    #[test]
    fn remove_up_to_discards_lower_indices() {
        let cache = HeaderCache::new();
        for index in 0..5 {
            cache.add(make_header(index));
        }
        let removed = cache.remove_up_to(2);
        assert_eq!(removed, 3);
        assert_eq!(cache.first_index(), Some(3));
    }

    #[test]
    fn rejects_non_contiguous_header() {
        let cache = HeaderCache::new();
        assert!(cache.add(make_header(0)));
        assert!(!cache.add(make_header(2)));
        assert!(!cache.add(make_header(0)));
        assert_eq!(cache.count(), 1);
    }

    #[test]
    fn add_linked_requires_the_cached_tip_as_parent() {
        let cache = HeaderCache::new();
        assert!(cache.add_linked(make_header(0)));

        let mut linked = make_header(1);
        linked.set_prev_hash(cache.last().unwrap().hash());
        assert!(cache.add_linked(linked.clone()));
        assert_eq!(cache.count(), 2);

        let mut wrong_parent = make_header(2);
        wrong_parent.set_prev_hash(neo_primitives::UInt256::zero());
        assert!(!cache.add_linked(wrong_parent));

        let mut gap = make_header(4);
        gap.set_prev_hash(linked.hash());
        assert!(!cache.add_linked(gap));
        assert_eq!(cache.count(), 2);
    }
}
