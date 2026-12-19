use crate::codec::IoResult;
use core::hash::Hash;
use core::num::NonZeroUsize;
use lru::LruCache;

/// Capacity-bounded entries shared by the FIFO and the LRU cache.
///
/// Both policies keep the same map type. They differ only in whether a lookup
/// promotes the entry to most-recently-used, and each cache states that by the
/// method it calls: `peek`/`contains`/`insert_if_absent` leave the recency
/// order untouched, `get`/`touch`/`insert_or_touch` promote the entry.
pub(crate) struct BoundedEntries<TKey, TValue>
where
    TKey: Eq + Hash,
{
    /// `None` when the capacity is zero, which keeps no entry at all.
    entries: Option<LruCache<TKey, TValue>>,
}

impl<TKey, TValue> BoundedEntries<TKey, TValue>
where
    TKey: Eq + Hash,
{
    pub(crate) fn new(max_capacity: usize) -> Self {
        Self {
            entries: NonZeroUsize::new(max_capacity).map(LruCache::new),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.as_ref().map_or(0, LruCache::len)
    }

    pub(crate) fn clear(&mut self) {
        if let Some(entries) = self.entries.as_mut() {
            entries.clear();
        }
    }

    pub(crate) fn contains(&self, key: &TKey) -> bool {
        self.entries
            .as_ref()
            .is_some_and(|entries| entries.contains(key))
    }

    pub(crate) fn remove(&mut self, key: &TKey) -> bool {
        self.entries
            .as_mut()
            .is_some_and(|entries| entries.pop(key).is_some())
    }

    /// Returns the value under `key` without changing the recency order.
    pub(crate) fn peek_cloned(&self, key: &TKey) -> Option<TValue>
    where
        TValue: Clone,
    {
        self.entries
            .as_ref()
            .and_then(|entries| entries.peek(key).cloned())
    }

    /// Returns the value under `key`, promoting it to most-recently-used.
    pub(crate) fn get_cloned(&mut self, key: &TKey) -> Option<TValue>
    where
        TValue: Clone,
    {
        self.entries
            .as_mut()
            .and_then(|entries| entries.get(key).cloned())
    }

    /// Promotes `key` to most-recently-used; returns whether it is present.
    pub(crate) fn touch(&mut self, key: &TKey) -> bool {
        self.entries
            .as_mut()
            .is_some_and(|entries| entries.get(key).is_some())
    }

    /// Adds `key` when absent and leaves a present entry where it is.
    pub(crate) fn insert_if_absent(&mut self, key: TKey, value: TValue) {
        self.insert_when(key, value, false);
    }

    /// Adds `key` when absent and promotes a present entry.
    pub(crate) fn insert_or_touch(&mut self, key: TKey, value: TValue) {
        self.insert_when(key, value, true);
    }

    /// Adds `key` when absent; `promote` decides whether a present entry is
    /// moved to most-recently-used.
    fn insert_when(&mut self, key: TKey, value: TValue, promote: bool) {
        let Some(entries) = self.entries.as_mut() else {
            return;
        };

        let present = if promote {
            entries.get(&key).is_some()
        } else {
            entries.contains(&key)
        };
        if present {
            return;
        }

        entries.put(key, value);
    }

    /// Copies the values, oldest first, into `destination` from `start_index`.
    pub(crate) fn copy_to(&self, destination: &mut [TValue], start_index: usize) -> IoResult<()>
    where
        TValue: Clone,
    {
        check_copy_range("copy_to", start_index, self.len(), destination.len())?;

        if let Some(entries) = self.entries.as_ref() {
            for (offset, value) in entries
                .iter()
                .rev()
                .map(|(_, value)| value.clone())
                .enumerate()
            {
                destination[start_index + offset] = value;
            }
        }

        Ok(())
    }

    /// Returns the values, oldest first.
    pub(crate) fn values(&self) -> Vec<TValue>
    where
        TValue: Clone,
    {
        let Some(entries) = self.entries.as_ref() else {
            return Vec::new();
        };
        entries
            .iter()
            .rev()
            .map(|(_, value)| value.clone())
            .collect()
    }
}

pub(crate) fn check_copy_range(
    context: &'static str,
    start_index: usize,
    count: usize,
    destination_len: usize,
) -> IoResult<()> {
    if start_index > destination_len {
        return Err(crate::codec::IoError::InvalidData {
            context: context.to_string(),
            value: format!(
                "start_index ({start_index}) exceeds destination length ({destination_len})"
            ),
        });
    }

    let end_index =
        start_index
            .checked_add(count)
            .ok_or_else(|| crate::codec::IoError::InvalidData {
                context: context.to_string(),
                value: format!("start_index ({start_index}) + count ({count}) overflows"),
            })?;
    if end_index > destination_len {
        return Err(crate::codec::IoError::InvalidData {
            context: context.to_string(),
            value: format!(
                "start_index ({start_index}) + count ({count}) > destination length ({destination_len})"
            ),
        });
    }

    Ok(())
}
