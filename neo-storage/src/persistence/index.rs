use serde::{Deserialize, Serialize};

/// Defines a keyed multi-map index backed by `$map`.
///
/// Every index type stores the same `key -> Vec<value>` shape and shares every
/// operation; only the backing map and the reported [`IndexType`] differ, so the
/// implementation is written once here.
macro_rules! define_index {
    (
        $(#[$meta:meta])*
        $name:ident, $map:ident, $index_type:expr, $($key_bound:tt)+
    ) => {
        $(#[$meta])*
        #[derive(Debug)]
        pub struct $name<K, V>
        where
            K: $($key_bound)+,
            V: Clone,
        {
            name: String,
            data: $map<K, Vec<V>>,
            #[allow(dead_code)]
            config: IndexConfig,
            stats: IndexStats,
            unique: bool,
        }

        impl<K, V> $name<K, V>
        where
            K: $($key_bound)+,
            V: Clone + PartialEq,
        {
            /// Creates a non-unique index named `name`.
            pub fn new(name: String) -> Self {
                Self::with_config(IndexConfig {
                    name,
                    index_type: $index_type,
                    unique: false,
                    case_sensitive: true,
                })
            }

            /// Creates an index from `config`.
            pub fn with_config(config: IndexConfig) -> Self {
                let unique = config.unique;
                Self {
                    name: config.name.clone(),
                    data: $map::new(),
                    unique,
                    config,
                    stats: IndexStats::default(),
                }
            }

            /// Adds `value` under `key`; fails when a unique index already has `key`.
            pub fn insert(&mut self, key: K, value: V) -> Result<(), String> {
                let key_overhead = std::mem::size_of::<K>() + std::mem::size_of::<Vec<V>>();
                let value_size = std::mem::size_of::<V>();
                if self.unique {
                    if self.data.contains_key(&key) {
                        return Err(format!("Duplicate key in unique index: {:?}", self.name));
                    }
                    self.data.insert(key, vec![value]);
                    self.stats.memory_usage = self
                        .stats
                        .memory_usage
                        .saturating_add(key_overhead + value_size);
                } else {
                    let values = self.data.entry(key).or_default();
                    let is_new = values.is_empty();
                    values.push(value);
                    let delta = if is_new {
                        key_overhead + value_size
                    } else {
                        value_size
                    };
                    self.stats.memory_usage = self.stats.memory_usage.saturating_add(delta);
                }
                self.stats.inserts += 1;
                self.stats.entries = self.data.len();
                Ok(())
            }

            /// Returns the values stored under `key`.
            pub fn get(&mut self, key: &K) -> Option<Vec<V>> {
                self.stats.lookups += 1;
                self.data.get(key).cloned()
            }

            /// Removes `value` from `key`, or every value under `key` when
            /// `value` is `None`. Returns whether anything was removed.
            pub fn remove(&mut self, key: &K, value: Option<&V>) -> bool {
                let key_overhead = std::mem::size_of::<K>() + std::mem::size_of::<Vec<V>>();
                let value_size = std::mem::size_of::<V>();
                let freed_bytes = if let Some(values) = self.data.get_mut(key) {
                    if let Some(target_value) = value {
                        if let Some(pos) = values.iter().position(|v| v == target_value) {
                            values.remove(pos);
                            if values.is_empty() {
                                self.data.remove(key);
                                Some(key_overhead + value_size)
                            } else {
                                Some(value_size)
                            }
                        } else {
                            None
                        }
                    } else {
                        let count = values.len();
                        self.data.remove(key);
                        Some(key_overhead + count.saturating_mul(value_size))
                    }
                } else {
                    None
                };

                if let Some(freed) = freed_bytes {
                    self.stats.deletes += 1;
                    self.stats.entries = self.data.len();
                    self.stats.memory_usage = self.stats.memory_usage.saturating_sub(freed);
                    true
                } else {
                    false
                }
            }

            /// Removes every entry.
            pub fn clear(&mut self) {
                self.data.clear();
                self.stats.entries = 0;
                self.stats.memory_usage = 0;
            }

            /// Returns the counters collected so far.
            pub fn stats(&self) -> &IndexStats {
                &self.stats
            }

            /// Returns the number of distinct keys.
            pub fn len(&self) -> usize {
                self.data.len()
            }

            /// Returns whether the index holds no key.
            pub fn is_empty(&self) -> bool {
                self.data.is_empty()
            }
        }
    };
}

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

/// Index configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexConfig {
    /// Human-readable name of the index.
    pub name: String,
    /// Underlying index data structure type.
    pub index_type: IndexType,
    /// Whether keys in the index must map to at most one value.
    pub unique: bool,
    /// Whether string key comparisons are case-sensitive.
    pub case_sensitive: bool,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            name: "default".to_string(),
            index_type: IndexType::BTree,
            unique: false,
            case_sensitive: true,
        }
    }
}

/// Index type enumeration
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexType {
    /// Ordered B-tree index supporting range queries.
    BTree,
    /// Hash-map index supporting exact key lookups.
    Hash,
    /// Composite multi-key index.
    Composite,
}

/// Index statistics
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexStats {
    /// Current number of distinct keys stored in the index.
    pub entries: usize,
    /// Cumulative number of lookup operations performed.
    pub lookups: u64,
    /// Cumulative number of insert operations performed.
    pub inserts: u64,
    /// Cumulative number of delete operations performed.
    pub deletes: u64,
    /// Estimated memory usage in bytes.
    pub memory_usage: usize,
}

define_index!(
    /// Ordered index implementation; supports range scans.
    BTreeIndex,
    BTreeMap,
    IndexType::BTree,
    Clone + Ord
);

define_index!(
    /// Hash index implementation; supports exact lookups only.
    HashIndex,
    HashMap,
    IndexType::Hash,
    Clone + Eq + Hash
);

impl<K, V> BTreeIndex<K, V>
where
    K: Clone + Ord,
    V: Clone + PartialEq,
{
    /// Returns every key in `start..=end` with its values, in key order.
    pub fn range(&mut self, start: &K, end: &K) -> Vec<(K, Vec<V>)> {
        self.stats.lookups += 1;
        if start > end {
            return Vec::new();
        }
        self.data
            .range(start..=end)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}
