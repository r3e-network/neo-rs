//! `RelayCache` - aligns with C# Neo.IO.Caching.RelayCache

use super::fifo_cache::FIFOCache;
use core::hash::Hash;

/// Trait representing inventory payloads that expose a hash suitable for use as a cache key.
pub trait InventoryHash<TKey>
where
    TKey: Clone + Eq + Hash,
{
    /// Returns the hash associated with the inventory item (matches C# `Inventory.Hash`).
    fn inventory_hash(&self) -> &TKey;
}

/// FIFO cache specialising in inventory payloads, keyed by their hash.
#[derive(Debug)]
pub struct RelayCache<TKey, TInventory>
where
    TKey: Clone + Eq + Hash,
    TInventory: InventoryHash<TKey> + Clone,
{
    inner: FIFOCache<TKey, TInventory>,
}

impl<TKey, TInventory> RelayCache<TKey, TInventory>
where
    TKey: Clone + Eq + Hash,
    TInventory: InventoryHash<TKey> + Clone,
{
    /// Creates a new relay cache with the specified capacity.
    #[must_use]
    pub fn new(max_capacity: usize) -> Self {
        Self {
            inner: FIFOCache::new(max_capacity, |item: &TInventory| {
                item.inventory_hash().clone()
            }),
        }
    }
}

impl_cache_wrapper_deref! {
    impl<TKey, TInventory> for RelayCache<TKey, TInventory>
    where {
        TKey: Clone + Eq + Hash,
        TInventory: InventoryHash<TKey> + Clone,
    }
    => FIFOCache<TKey, TInventory>
}
