use super::data_cache::{
    DataCacheConfig, DataCacheResult, PersistenceDataCache, PrefetchConfig, StoreFindFn, StoreGetFn,
};
use super::seek_direction::SeekDirection;
use crate::types::{StorageItem, StorageKey};
use std::collections::BTreeMap;
use std::sync::Arc;
use thiserror::Error;

/// Immutable storage state copied away from a live store.
#[derive(Clone, Debug)]
pub struct DetachedSnapshot {
    entries: Arc<BTreeMap<Vec<u8>, DetachedValue>>,
    encoded_bytes: usize,
}

#[derive(Clone, Debug)]
struct DetachedValue {
    bytes: Vec<u8>,
    constant: bool,
}

/// One bounded entry used to construct a detached snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetachedSnapshotEntry {
    /// Serialized storage key bytes.
    pub key: Vec<u8>,
    /// Serialized storage value bytes.
    pub value: Vec<u8>,
    /// Whether the storage item is marked constant.
    pub constant: bool,
}

/// Snapshot export limits enforced before any detached state is allocated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetachedSnapshotLimits {
    /// Maximum number of entries allowed in the snapshot.
    pub max_entries: usize,
    /// Maximum total encoded byte size allowed across all entries.
    pub max_bytes: usize,
}

/// Errors returned while constructing detached state.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum DetachedSnapshotError {
    /// Snapshot limits specified a zero entry or byte bound.
    #[error("detached snapshot limits must be non-zero")]
    InvalidLimits,
    /// An entry contained a storage key shorter than the minimum contract prefix.
    #[error("detached snapshot contains an invalid storage key")]
    InvalidKey,
    /// Two entries in the input shared the same storage key.
    #[error("detached snapshot contains a duplicate storage key")]
    DuplicateKey,
    /// Snapshot entries exceeded the configured count or byte limit.
    #[error("detached snapshot exceeds its entry or byte limit")]
    LimitExceeded,
}

impl DetachedSnapshot {
    /// Copies entries into an immutable snapshot with no live-store handle or commit API.
    pub fn try_from_entries(
        entries: impl IntoIterator<Item = DetachedSnapshotEntry>,
        limits: DetachedSnapshotLimits,
    ) -> Result<Self, DetachedSnapshotError> {
        if limits.max_entries == 0 || limits.max_bytes == 0 {
            return Err(DetachedSnapshotError::InvalidLimits);
        }
        let mut detached = BTreeMap::new();
        let mut encoded_bytes = 0usize;
        for entry in entries {
            if entry.key.len() < 4 {
                return Err(DetachedSnapshotError::InvalidKey);
            }
            if detached.len() >= limits.max_entries {
                return Err(DetachedSnapshotError::LimitExceeded);
            }
            encoded_bytes = encoded_bytes
                .checked_add(entry.key.len())
                .and_then(|size| size.checked_add(entry.value.len()))
                .and_then(|size| size.checked_add(1))
                .ok_or(DetachedSnapshotError::LimitExceeded)?;
            if encoded_bytes > limits.max_bytes {
                return Err(DetachedSnapshotError::LimitExceeded);
            }
            if detached
                .insert(
                    entry.key,
                    DetachedValue {
                        bytes: entry.value,
                        constant: entry.constant,
                    },
                )
                .is_some()
            {
                return Err(DetachedSnapshotError::DuplicateKey);
            }
        }
        Ok(Self {
            entries: Arc::new(detached),
            encoded_bytes,
        })
    }

    /// Returns the number of entries in the snapshot.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the snapshot contains no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the total encoded byte count tracked across all snapshot entries.
    #[must_use]
    pub const fn encoded_bytes(&self) -> usize {
        self.encoded_bytes
    }

    /// Returns a detached value without exposing mutable state.
    #[must_use]
    pub fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.entries.get(key).map(|value| value.bytes.clone())
    }

    /// Creates a disposable writable overlay whose backing data is detached memory only.
    #[must_use]
    pub fn disposable_overlay(&self) -> DisposableOverlay {
        let get_entries = Arc::clone(&self.entries);
        let find_entries = Arc::clone(&self.entries);
        let store_get: Arc<StoreGetFn> = Arc::new(move |key: &StorageKey| {
            key.with_serialized_bytes(|raw| get_entries.get(raw).map(detached_storage_item))
        });
        let store_find: Arc<StoreFindFn> = Arc::new(move |prefix, direction| {
            let mut values = if let Some(prefix_bytes) =
                prefix.map(|key| key.as_bytes().into_owned())
            {
                find_entries
                    .range::<[u8], _>((
                        std::ops::Bound::Included(prefix_bytes.as_slice()),
                        std::ops::Bound::Unbounded,
                    ))
                    .take_while(|(key, _)| key.starts_with(&prefix_bytes))
                    .map(|(key, value)| (StorageKey::from_bytes(key), detached_storage_item(value)))
                    .collect::<Vec<_>>()
            } else {
                find_entries
                    .iter()
                    .map(|(key, value)| (StorageKey::from_bytes(key), detached_storage_item(value)))
                    .collect::<Vec<_>>()
            };
            if direction == SeekDirection::Backward {
                values.reverse();
            }
            values
        });
        let config = DataCacheConfig {
            enable_read_cache: false,
            prefetch: PrefetchConfig::disabled(),
            track_reads_in_write_cache: false,
            ..DataCacheConfig::default()
        };
        DisposableOverlay {
            cache: Arc::new(PersistenceDataCache::new_with_config(
                false,
                Some(store_get),
                Some(store_find),
                config,
            )),
        }
    }
}

fn detached_storage_item(value: &DetachedValue) -> StorageItem {
    if value.constant {
        StorageItem::constant(value.bytes.clone())
    } else {
        StorageItem::from_bytes(value.bytes.clone())
    }
}

/// Writable in-memory overlay that cannot reach or commit a live store.
#[derive(Debug)]
pub struct DisposableOverlay {
    cache: Arc<PersistenceDataCache>,
}

impl DisposableOverlay {
    /// Reads through the detached backing state and this disposable overlay.
    #[must_use]
    pub fn get(&self, key: &StorageKey) -> Option<StorageItem> {
        self.cache.get(key)
    }

    /// Adds or replaces an overlay value without exposing a commit-capable cache handle.
    pub fn upsert(&self, key: StorageKey, value: StorageItem) -> DataCacheResult {
        if self.cache.get(&key).is_some() {
            self.cache.try_update(key, value)
        } else {
            self.cache.try_add(key, value)
        }
    }

    /// Returns detached and overlaid values in deterministic seek order.
    #[must_use]
    pub fn find(
        &self,
        prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Vec<(StorageKey, StorageItem)> {
        self.cache.find(prefix, direction).collect()
    }

    /// Returns the number of pending modifications staged in this overlay.
    #[must_use]
    pub fn modified_count(&self) -> usize {
        self.cache.pending_change_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(max_entries: usize, max_bytes: usize) -> DetachedSnapshotLimits {
        DetachedSnapshotLimits {
            max_entries,
            max_bytes,
        }
    }

    fn entry(key: Vec<u8>, value: Vec<u8>) -> DetachedSnapshotEntry {
        DetachedSnapshotEntry {
            key,
            value,
            constant: false,
        }
    }

    #[test]
    fn overlay_mutation_never_changes_detached_snapshot() {
        let key = StorageKey::new(7, vec![1, 2, 3]).to_array();
        let snapshot =
            DetachedSnapshot::try_from_entries([entry(key.clone(), vec![4, 5])], limits(2, 64))
                .unwrap();
        let overlay = snapshot.disposable_overlay();
        overlay
            .upsert(
                StorageKey::from_bytes(&key),
                StorageItem::from_bytes(vec![9]),
            )
            .unwrap();
        assert_eq!(snapshot.get(&key), Some(vec![4, 5]));
        assert_eq!(
            overlay.get(&StorageKey::from_bytes(&key)).unwrap().value(),
            &[9]
        );
        assert_eq!(overlay.modified_count(), 1);
        assert_eq!(snapshot.get(&key), Some(vec![4, 5]));
    }

    #[test]
    fn snapshot_limits_and_duplicates_fail_closed() {
        let duplicate = entry(vec![0, 0, 0, 0], vec![1]);
        assert_eq!(
            DetachedSnapshot::try_from_entries([duplicate.clone(), duplicate], limits(2, 32),)
                .unwrap_err(),
            DetachedSnapshotError::DuplicateKey
        );
        assert_eq!(
            DetachedSnapshot::try_from_entries([entry(vec![0, 0, 0, 0], vec![1])], limits(0, 32),)
                .unwrap_err(),
            DetachedSnapshotError::InvalidLimits
        );
        assert_eq!(
            DetachedSnapshot::try_from_entries([entry(vec![0, 0, 0], vec![1])], limits(1, 32),)
                .unwrap_err(),
            DetachedSnapshotError::InvalidKey
        );
        assert_eq!(
            DetachedSnapshot::try_from_entries(
                [
                    entry(vec![0, 0, 0, 0], vec![1]),
                    entry(vec![0, 0, 0, 1], vec![2]),
                ],
                limits(1, 32),
            )
            .unwrap_err(),
            DetachedSnapshotError::LimitExceeded
        );
        assert_eq!(
            DetachedSnapshot::try_from_entries([entry(vec![0, 0, 0, 0], vec![1])], limits(1, 5),)
                .unwrap_err(),
            DetachedSnapshotError::LimitExceeded
        );
    }

    #[test]
    fn detached_values_preserve_constants_and_seek_order() {
        let first = StorageKey::new(9, vec![1]).to_array();
        let second = StorageKey::new(9, vec![2]).to_array();
        let snapshot = DetachedSnapshot::try_from_entries(
            [
                DetachedSnapshotEntry {
                    key: second.clone(),
                    value: vec![20],
                    constant: true,
                },
                entry(first.clone(), vec![10]),
            ],
            limits(2, 64),
        )
        .unwrap();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot.encoded_bytes(), 14);

        let overlay = snapshot.disposable_overlay();
        let constant = overlay.get(&StorageKey::from_bytes(&second)).unwrap();
        assert!(constant.is_constant());
        let backward = overlay
            .find(None, SeekDirection::Backward)
            .into_iter()
            .map(|(key, _)| key.to_array())
            .collect::<Vec<_>>();
        assert_eq!(backward, vec![second, first]);
    }
}
