//! `FIFOCache` - matches C# Neo.IO.Caching.FIFOCache exactly

use super::cache::Cache;
use core::hash::Hash;

/// FIFO cache matching C# `FIFOCache`<`TKey`, `TValue`>.
#[derive(Debug)]
pub struct FIFOCache<TKey, TValue>
where
    TKey: Eq + Hash + Clone,
    TValue: Clone,
{
    inner: Cache<TKey, TValue>,
}

impl<TKey, TValue> FIFOCache<TKey, TValue>
where
    TKey: Eq + Hash + Clone,
    TValue: Clone,
{
    /// Creates a new FIFO cache with the specified max capacity.
    pub fn new(
        max_capacity: usize,
        key_selector: impl Fn(&TValue) -> TKey + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Cache::new(max_capacity, key_selector),
        }
    }
}

impl_cache_wrapper_deref! {
    impl<TKey, TValue> for FIFOCache<TKey, TValue>
    where {
        TKey: Eq + Hash + Clone,
        TValue: Clone,
    }
    => Cache<TKey, TValue>
}
